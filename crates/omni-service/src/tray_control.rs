//! Every signed-in user may start and stop the service (P18.1, owner
//! 2026-12-09): the tray icon of each session (`omni-ingest tray`) starts,
//! stops and restarts it without a UAC prompt. The installer adds one
//! access-control entry for Interactive Users (`IU`) to the service's DACL:
//! start, stop, query status, interrogate and read control, nothing more.
//! [`dacl_allowing_interactive_control`] builds the new DACL from the old one
//! (pure, tested); [`allow_interactive_control`] reads, rewrites and writes it
//! (Windows only, at install and upgrade; never in tests). The service's
//! deletion at uninstall takes the DACL with it.

use anyhow::Result;

use crate::self_control::plain_allow;

/// SERVICE_START (`RP`), SERVICE_STOP (`WP`), SERVICE_QUERY_STATUS (`LC`),
/// SERVICE_INTERROGATE (`LO`) and READ_CONTROL (`RC`), in SDDL.
pub const TRAY_CONTROL_RIGHTS: &str = "RPWPLCLORC";

/// The entry this module adds.
pub const TRAY_CONTROL_ACE: &str = "(A;;RPWPLCLORC;;;IU)";

/// The same rights as an access mask.
const TRAY_CONTROL_MASK: u32 = 0x0010 | 0x0020 | 0x0004 | 0x0080 | 0x0002_0000;

/// Whether `ace` already gives Interactive Users at least the tray's rights:
/// a plain allow entry (no flags, no object types) for `IU` whose rights,
/// in whatever order Windows writes them back, hold every one of ours.
fn grants_tray_control(ace: &str) -> bool {
    matches!(plain_allow(ace), Some((mask, "IU")) if mask & TRAY_CONTROL_MASK == TRAY_CONTROL_MASK)
}

/// `dacl` (an SDDL string holding a `D:` part, as Windows gives a service's
/// DACL) with [`TRAY_CONTROL_ACE`] added at the end, unless an entry already
/// grants it. Every other entry, the DACL's flags and a SACL part are kept as
/// they are, in their order. Running it twice gives the same string.
pub fn dacl_allowing_interactive_control(dacl: &str) -> Result<String> {
    let parts = crate::self_control::dacl_parts(dacl)?;
    if parts.aces.iter().any(|a| grants_tray_control(a)) {
        return Ok(dacl.to_string());
    }
    let mut out: Vec<&str> = parts.aces;
    out.push(TRAY_CONTROL_ACE);
    Ok(format!("{}{}{}{}", parts.head, parts.flags, out.concat(), parts.tail))
}

#[cfg(windows)]
mod os {
    use super::*;
    use anyhow::Context;
    use windows::core::{PCWSTR, PWSTR};
    use windows::Win32::Foundation::{LocalFree, HLOCAL};
    use windows::Win32::Security::Authorization::{
        ConvertSecurityDescriptorToStringSecurityDescriptorW, ConvertStringSecurityDescriptorToSecurityDescriptorW,
        SDDL_REVISION_1,
    };
    use windows::Win32::Security::{DACL_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR};
    use windows::Win32::System::Services::{
        CloseServiceHandle, OpenSCManagerW, OpenServiceW, QueryServiceObjectSecurity, SetServiceObjectSecurity,
        SC_MANAGER_CONNECT,
    };

    const READ_CONTROL: u32 = 0x0002_0000;
    const WRITE_DAC: u32 = 0x0004_0000;

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    pub fn allow(service: &str) -> Result<()> {
        let name = wide(service);
        // SAFETY: handles are closed on every path; buffers outlive the calls.
        unsafe {
            let scm = OpenSCManagerW(PCWSTR::null(), PCWSTR::null(), SC_MANAGER_CONNECT).context("Opening the Service Manager")?;
            let svc = match OpenServiceW(scm, PCWSTR(name.as_ptr()), READ_CONTROL | WRITE_DAC) {
                Ok(s) => s,
                Err(e) => {
                    let _ = CloseServiceHandle(scm);
                    return Err(e).context("Opening the service to let signed-in users start and stop it");
                }
            };
            let result = (|| -> Result<()> {
                let mut needed = 0u32;
                let _ = QueryServiceObjectSecurity(svc, DACL_SECURITY_INFORMATION.0, PSECURITY_DESCRIPTOR::default(), 0, &mut needed);
                let mut buf = vec![0u8; needed.max(1) as usize];
                QueryServiceObjectSecurity(svc, DACL_SECURITY_INFORMATION.0, PSECURITY_DESCRIPTOR(buf.as_mut_ptr().cast()), needed, &mut needed)
                    .context("Reading the service's permissions")?;
                let mut text = PWSTR::null();
                ConvertSecurityDescriptorToStringSecurityDescriptorW(
                    PSECURITY_DESCRIPTOR(buf.as_mut_ptr().cast()),
                    SDDL_REVISION_1,
                    DACL_SECURITY_INFORMATION,
                    &mut text,
                    None,
                )
                .context("Reading the service's permissions as text")?;
                let old = text.to_string().unwrap_or_default();
                let _ = LocalFree(HLOCAL(text.0.cast()));
                let new = dacl_allowing_interactive_control(&old)?;
                if new == old {
                    return Ok(());
                }
                let new = wide(&new);
                let mut sd = PSECURITY_DESCRIPTOR::default();
                ConvertStringSecurityDescriptorToSecurityDescriptorW(PCWSTR(new.as_ptr()), SDDL_REVISION_1, &mut sd, None)
                    .context("Building the service's new permissions")?;
                let set = SetServiceObjectSecurity(svc, DACL_SECURITY_INFORMATION, sd).context("Writing the service's permissions");
                let _ = LocalFree(HLOCAL(sd.0));
                set
            })();
            let _ = CloseServiceHandle(svc);
            let _ = CloseServiceHandle(scm);
            result
        }
    }
}

/// Let every signed-in user start, stop and query the service `service`
/// (P18.1). Called by the installer after the service is registered or
/// refreshed; a refusal is a line in the install report, never a failure.
pub fn allow_interactive_control(service: &str) -> Result<()> {
    #[cfg(windows)]
    return os::allow(service);
    #[cfg(not(windows))]
    {
        let _ = service;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The DACL Windows gives a new service (as `sc sdshow` prints it).
    const DEFAULT: &str = "D:(A;;CCLCSWRPWPDTLOCRRC;;;SY)(A;;CCDCLCSWRPWPDTLOCRSDRCWDWO;;;BA)(A;;CCLCSWLOCRRC;;;IU)(A;;CCLCSWLOCRRC;;;SU)";

    #[test]
    fn the_default_service_dacl_gains_exactly_the_interactive_users_entry() {
        let out = dacl_allowing_interactive_control(DEFAULT).unwrap();
        assert_eq!(out, format!("{DEFAULT}(A;;RPWPLCLORC;;;IU)"));
        assert_eq!(TRAY_CONTROL_ACE, "(A;;RPWPLCLORC;;;IU)", "start, stop, query, interrogate, read control: nothing more");
        assert_eq!(crate::self_control::rights_mask(TRAY_CONTROL_RIGHTS), Some(TRAY_CONTROL_MASK));
    }

    #[test]
    fn a_dacl_that_already_has_the_entry_is_unchanged() {
        let once = dacl_allowing_interactive_control(DEFAULT).unwrap();
        assert_eq!(dacl_allowing_interactive_control(&once).unwrap(), once, "twice is once");
        // Windows writes the rights back in its own order: still ours.
        let read_back = format!("{DEFAULT}(A;;LCRPWPLORC;;;IU)");
        assert_eq!(dacl_allowing_interactive_control(&read_back).unwrap(), read_back);
        let hex = format!("{DEFAULT}(A;;0x200b4;;;IU)");
        assert_eq!(dacl_allowing_interactive_control(&hex).unwrap(), hex);
    }

    #[test]
    fn the_other_entries_their_order_the_flags_and_a_sacl_are_kept() {
        let with = "O:SYD:P(D;;WP;;;S-1-5-21-100-200-300-1001)(A;;CCLCSWRPWPDTLOCRRC;;;SY)(A;;RPWPLC;;;S-1-5-80-1-2-3-4-5)S:(AU;FA;CCDCLCSWRPWPDTLOCRSDRCWDWO;;;WD)";
        let out = dacl_allowing_interactive_control(with).unwrap();
        assert_eq!(
            out,
            "O:SYD:P(D;;WP;;;S-1-5-21-100-200-300-1001)(A;;CCLCSWRPWPDTLOCRRC;;;SY)(A;;RPWPLC;;;S-1-5-80-1-2-3-4-5)(A;;RPWPLCLORC;;;IU)S:(AU;FA;CCDCLCSWRPWPDTLOCRSDRCWDWO;;;WD)"
        );
        // The service account's own restart entry (P13.2) is never taken for ours,
        // and ours is never taken for that one.
        assert!(!grants_tray_control("(A;;RPWPLC;;;S-1-5-80-1-2-3-4-5)"));
        let self_control = crate::self_control::dacl_granting_self_control(&out, "S-1-5-80-1-2-3-4-5").unwrap();
        assert!(self_control.contains(TRAY_CONTROL_ACE), "{self_control}");
        assert!(dacl_allowing_interactive_control("O:SY").is_err(), "no DACL");
        assert!(dacl_allowing_interactive_control("D:(A;;CC;;;SY").is_err());
    }

    #[test]
    fn only_a_plain_allow_entry_for_interactive_users_with_every_right_counts() {
        assert!(!grants_tray_control("(A;;CCLCSWLOCRRC;;;IU)"), "the default IU entry cannot start or stop");
        assert!(!grants_tray_control("(D;;RPWPLCLORC;;;IU)"), "a deny entry");
        assert!(!grants_tray_control("(A;;RPWPLCLORC;;;AU)"), "another group");
        assert!(!grants_tray_control("(A;CI;RPWPLCLORC;;;IU)"), "inherit flags");
        assert!(!grants_tray_control("(A;;RPWPXX;;;IU)"), "an unknown right");
        assert!(grants_tray_control("(A;;CCLCSWRPWPDTLOCRRC;;;IU)"), "more than ours");
    }
}
