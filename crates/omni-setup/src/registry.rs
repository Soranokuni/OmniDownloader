//! The Apps & Features entry: `HKLM\SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall\OmniIngest`.

use std::path::Path;

pub const UNINSTALL_KEY: &str = r"SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall\OmniIngest";

/// The stub's name in the install folder.
pub const SETUP_EXE: &str = "OmniIngest-Setup.exe";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RegValue {
    Sz(String),
    Dword(u32),
}

/// The values of the entry for an installation in `dir`, in the order written.
pub fn uninstall_values(dir: &Path, version: &str, install_date: &str) -> Vec<(&'static str, RegValue)> {
    let setup = format!("\"{}\"", dir.join(SETUP_EXE).display());
    let sz = |s: String| RegValue::Sz(s);
    vec![
        ("DisplayName", sz("OmniIngest".into())),
        ("DisplayVersion", sz(version.into())),
        ("Publisher", sz("OmniIngest".into())),
        ("InstallLocation", sz(dir.display().to_string())),
        ("DisplayIcon", sz(dir.join("omni-ingest.exe").display().to_string())),
        ("UninstallString", sz(format!("{setup} /uninstall"))),
        ("QuietUninstallString", sz(format!("{setup} /uninstall /quiet"))),
        ("ModifyPath", sz(format!("{setup} /change-account"))),
        ("NoRepair", RegValue::Dword(1)),
        ("InstallDate", sz(install_date.into())),
    ]
}

/// The key whose values Windows starts at every user's sign-in (P18.1).
pub const RUN_KEY: &str = r"SOFTWARE\Microsoft\Windows\CurrentVersion\Run";

/// The value of [`RUN_KEY`] that starts the tray icon.
pub const RUN_VALUE: &str = "OmniIngestTray";

/// Setup's switch that only starts the tray icon of its own folder (P18.1).
pub const START_TRAY: &str = "--start-tray";

/// The command Windows runs at sign-in for an installation in `dir`. With
/// Setup's stub in the folder (`setup_present`): `"<dir>\OmniIngest-Setup.exe"
/// --start-tray`, a windowed program, so no console window flashes; it starts
/// `omni-ingest.exe tray` detached. Without: `"<dir>\omni-ingest.exe" tray`.
pub fn tray_command(dir: &Path, setup_present: bool) -> String {
    if setup_present {
        format!("\"{}\" {START_TRAY}", dir.join(SETUP_EXE).display())
    } else {
        format!("\"{}\" {}", dir.join("omni-ingest.exe").display(), omni_service::tray_quit::TRAY_ARG)
    }
}

/// Whether the sign-in command `value` belongs to the installation in `dir`.
pub fn tray_command_is_in(value: &str, dir: &Path, same: &dyn Fn(&Path, &Path) -> bool) -> bool {
    omni_service::exe_of_service_command(value).parent().is_some_and(|d| same(d, dir))
}

/// The installation folder a sign-in command (either form) starts the tray of.
pub fn tray_folder(value: &str) -> Option<std::path::PathBuf> {
    omni_service::exe_of_service_command(value).parent().filter(|d| !d.as_os_str().is_empty()).map(Path::to_path_buf)
}

/// Start the tray icon of the installation in `dir` at every user's sign-in.
pub fn write_run_value(dir: &Path) -> anyhow::Result<()> {
    sys::write_value(RUN_KEY, RUN_VALUE, &tray_command(dir, dir.join(SETUP_EXE).is_file()))
}

/// The tray's command line at sign-in; `None` when there is none.
pub fn read_run_value() -> Option<String> {
    sys::read(RUN_KEY, RUN_VALUE)
}

/// Remove the tray's start at sign-in; a missing value is fine.
pub fn remove_run_value() -> anyhow::Result<()> {
    sys::delete_value(RUN_KEY, RUN_VALUE)
}

/// Write (replace) the entry. Administrator only.
pub fn write_entry(values: &[(&'static str, RegValue)]) -> anyhow::Result<()> {
    sys::write(values)
}

/// Remove the entry; a missing one is fine.
pub fn remove_entry() -> anyhow::Result<()> {
    sys::remove()
}

/// The entry's `InstallLocation`; `None` when the entry or the value is missing.
pub fn read_install_location() -> Option<std::path::PathBuf> {
    sys::read(UNINSTALL_KEY, "InstallLocation").map(std::path::PathBuf::from)
}

/// The entry's `DisplayVersion` (the version Setup installed); `None` when missing.
pub fn read_display_version() -> Option<String> {
    sys::read(UNINSTALL_KEY, "DisplayVersion")
}

#[cfg(windows)]
mod sys {
    use super::{RegValue, UNINSTALL_KEY};
    use anyhow::{Context, Result};
    use windows::core::{PCWSTR, PWSTR};
    use windows::Win32::Foundation::ERROR_FILE_NOT_FOUND;
    use windows::Win32::System::Registry::{
        RegCloseKey, RegCreateKeyExW, RegDeleteTreeW, RegSetValueExW, HKEY, HKEY_LOCAL_MACHINE, KEY_WOW64_64KEY,
        KEY_WRITE, REG_DWORD, REG_OPTION_NON_VOLATILE, REG_SZ,
    };

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    pub fn write(values: &[(&'static str, RegValue)]) -> Result<()> {
        let path = wide(UNINSTALL_KEY);
        unsafe {
            let mut key = HKEY::default();
            RegCreateKeyExW(
                HKEY_LOCAL_MACHINE,
                PCWSTR(path.as_ptr()),
                0,
                PWSTR::null(),
                REG_OPTION_NON_VOLATILE,
                KEY_WRITE | KEY_WOW64_64KEY,
                None,
                &mut key,
                None,
            )
            .ok()
            .context("Cannot create the Apps & Features entry (needs administrator)")?;
            let mut result = Ok(());
            for (name, value) in values {
                let n = wide(name);
                let rc = match value {
                    RegValue::Sz(s) => {
                        let w = wide(s);
                        let bytes = std::slice::from_raw_parts(w.as_ptr() as *const u8, w.len() * 2);
                        RegSetValueExW(key, PCWSTR(n.as_ptr()), 0, REG_SZ, Some(bytes))
                    }
                    RegValue::Dword(d) => RegSetValueExW(key, PCWSTR(n.as_ptr()), 0, REG_DWORD, Some(&d.to_ne_bytes())),
                };
                if let Err(e) = rc.ok() {
                    result = Err(anyhow::Error::new(e).context(format!("Cannot write {name} in the Apps & Features entry")));
                    break;
                }
            }
            let _ = RegCloseKey(key);
            result
        }
    }

    /// Write the string `data` as `name` in `HKLM\<key>` (64-bit view).
    pub fn write_value(key_path: &str, name: &str, data: &str) -> Result<()> {
        let path = wide(key_path);
        let n = wide(name);
        let w = wide(data);
        // SAFETY: the strings outlive the calls; the key is closed once.
        unsafe {
            let mut key = HKEY::default();
            RegCreateKeyExW(
                HKEY_LOCAL_MACHINE,
                PCWSTR(path.as_ptr()),
                0,
                PWSTR::null(),
                REG_OPTION_NON_VOLATILE,
                KEY_WRITE | KEY_WOW64_64KEY,
                None,
                &mut key,
                None,
            )
            .ok()
            .with_context(|| format!("Cannot open HKLM\\{key_path} (needs administrator)"))?;
            let bytes = std::slice::from_raw_parts(w.as_ptr() as *const u8, w.len() * 2);
            let rc = RegSetValueExW(key, PCWSTR(n.as_ptr()), 0, REG_SZ, Some(bytes));
            let _ = RegCloseKey(key);
            rc.ok().with_context(|| format!("Cannot write {name} in HKLM\\{key_path}"))
        }
    }

    /// Delete `name` from `HKLM\<key>` (64-bit view); a missing one is fine.
    pub fn delete_value(key_path: &str, name: &str) -> Result<()> {
        use windows::Win32::System::Registry::{RegDeleteValueW, RegOpenKeyExW, KEY_SET_VALUE};
        let path = wide(key_path);
        let n = wide(name);
        // SAFETY: the strings outlive the calls; the key is closed once.
        unsafe {
            let mut key = HKEY::default();
            let rc = RegOpenKeyExW(HKEY_LOCAL_MACHINE, PCWSTR(path.as_ptr()), 0, KEY_SET_VALUE | KEY_WOW64_64KEY, &mut key);
            if rc == ERROR_FILE_NOT_FOUND {
                return Ok(());
            }
            rc.ok().with_context(|| format!("Cannot open HKLM\\{key_path}"))?;
            let rc = RegDeleteValueW(key, PCWSTR(n.as_ptr()));
            let _ = RegCloseKey(key);
            if rc == ERROR_FILE_NOT_FOUND {
                return Ok(());
            }
            rc.ok().with_context(|| format!("Cannot remove {name} from HKLM\\{key_path}"))
        }
    }

    pub fn read(key_path: &str, value: &str) -> Option<String> {
        use windows::Win32::System::Registry::{RegGetValueW, RRF_RT_REG_SZ, RRF_SUBKEY_WOW6464KEY};
        let path = wide(key_path);
        let name = wide(value);
        let mut buf = vec![0u16; 1024];
        let mut bytes = (buf.len() * 2) as u32;
        // SAFETY: the buffer and its size in bytes are passed together.
        let rc = unsafe {
            RegGetValueW(
                HKEY_LOCAL_MACHINE,
                PCWSTR(path.as_ptr()),
                PCWSTR(name.as_ptr()),
                RRF_RT_REG_SZ | RRF_SUBKEY_WOW6464KEY,
                None,
                Some(buf.as_mut_ptr() as *mut std::ffi::c_void),
                Some(&mut bytes),
            )
        };
        if rc.is_err() {
            return None;
        }
        let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
        let s = String::from_utf16_lossy(&buf[..end]);
        (!s.trim().is_empty()).then_some(s)
    }

    pub fn remove() -> Result<()> {
        let path = wide(UNINSTALL_KEY);
        let rc = unsafe { RegDeleteTreeW(HKEY_LOCAL_MACHINE, PCWSTR(path.as_ptr())) };
        if rc == ERROR_FILE_NOT_FOUND {
            return Ok(());
        }
        rc.ok().context("Cannot remove the Apps & Features entry")
    }
}

#[cfg(not(windows))]
mod sys {
    use super::RegValue;

    pub fn write(_values: &[(&'static str, RegValue)]) -> anyhow::Result<()> {
        Ok(())
    }

    pub fn remove() -> anyhow::Result<()> {
        Ok(())
    }

    pub fn read(_key: &str, _value: &str) -> Option<String> {
        None
    }

    pub fn write_value(_key: &str, _name: &str, _data: &str) -> anyhow::Result<()> {
        Ok(())
    }

    pub fn delete_value(_key: &str, _name: &str) -> anyhow::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_apps_and_features_entry_is_exactly_this() {
        let dir = Path::new(r"C:\Program Files\Omni Ingest");
        let got = uninstall_values(dir, "1.0.0", "20261117");
        let sz = |s: &str| RegValue::Sz(s.to_string());
        let want = vec![
            ("DisplayName", sz("OmniIngest")),
            ("DisplayVersion", sz("1.0.0")),
            ("Publisher", sz("OmniIngest")),
            ("InstallLocation", sz(r"C:\Program Files\Omni Ingest")),
            ("DisplayIcon", sz(r"C:\Program Files\Omni Ingest\omni-ingest.exe")),
            ("UninstallString", sz(r#""C:\Program Files\Omni Ingest\OmniIngest-Setup.exe" /uninstall"#)),
            ("QuietUninstallString", sz(r#""C:\Program Files\Omni Ingest\OmniIngest-Setup.exe" /uninstall /quiet"#)),
            ("ModifyPath", sz(r#""C:\Program Files\Omni Ingest\OmniIngest-Setup.exe" /change-account"#)),
            ("NoRepair", RegValue::Dword(1)),
            ("InstallDate", sz("20261117")),
        ];
        assert_eq!(got, want);
        assert!(got.iter().all(|(n, _)| *n != "NoModify"));
    }

    /// P18.1: the sign-in start of the tray is the quoted executable and `tray`,
    /// so a folder with spaces is one path; it reads back as that folder's.
    #[test]
    fn the_tray_starts_at_sign_in_with_the_quoted_executable_and_tray() {
        assert_eq!(tray_command(Path::new(r"C:\OmniIngest"), false), r#""C:\OmniIngest\omni-ingest.exe" tray"#);
        let spaced = Path::new(r"C:\Program Files\Omni Ingest");
        let command = tray_command(spaced, false);
        assert_eq!(command, r#""C:\Program Files\Omni Ingest\omni-ingest.exe" tray"#);
        assert!(omni_service::tray_quit::is_tray_command_line(&command));
        assert_eq!(RUN_KEY, r"SOFTWARE\Microsoft\Windows\CurrentVersion\Run");
        assert_eq!(RUN_VALUE, "OmniIngestTray");
        let same = |a: &Path, b: &Path| a.to_string_lossy().eq_ignore_ascii_case(&b.to_string_lossy());
        assert!(tray_command_is_in(&command, spaced, &same));
        assert!(!tray_command_is_in(&command, Path::new(r"C:\Program Files"), &same));
        assert!(!tray_command_is_in(&tray_command(Path::new(r"D:\Other"), false), spaced, &same));
        // With Setup's stub in the folder: the windowed Setup starts it (no console flash).
        let via_setup = tray_command(spaced, true);
        assert_eq!(via_setup, r#""C:\Program Files\Omni Ingest\OmniIngest-Setup.exe" --start-tray"#);
        assert_eq!(tray_folder(&via_setup), Some(spaced.to_path_buf()));
        assert_eq!(tray_folder(&command), Some(spaced.to_path_buf()));
        assert!(tray_command_is_in(&via_setup, spaced, &same));
        assert_eq!(
            tray_command(Path::new(r"C:\OmniIngest"), true),
            r#""C:\OmniIngest\OmniIngest-Setup.exe" --start-tray"#
        );
    }
}
