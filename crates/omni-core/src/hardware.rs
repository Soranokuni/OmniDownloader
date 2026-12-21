//! What this PC is, in names (P22.6): the speed test's result belongs to one
//! set of them and is measured again when they change.

/// The processor's name; empty when Windows does not say.
pub fn cpu_name() -> String {
    read_string(r"HARDWARE\DESCRIPTION\System\CentralProcessor\0", "ProcessorNameString").unwrap_or_default()
}

/// A text value under HKEY_LOCAL_MACHINE, trimmed; `None` when there is none.
#[cfg(windows)]
fn read_string(path: &str, name: &str) -> Option<String> {
    use windows::core::PCWSTR;
    use windows::Win32::System::Registry::{RegGetValueW, HKEY_LOCAL_MACHINE, RRF_RT_REG_SZ};
    let wide = |s: &str| s.encode_utf16().chain(std::iter::once(0)).collect::<Vec<u16>>();
    let (path, name) = (wide(path), wide(name));
    let mut buf = [0u16; 512];
    let mut bytes = std::mem::size_of_val(&buf) as u32;
    // SAFETY: both names are NUL-terminated and live for the call; `bytes` is
    // the size of `buf`, and RRF_RT_REG_SZ returns text with its NUL.
    let rc = unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            PCWSTR(path.as_ptr()),
            PCWSTR(name.as_ptr()),
            RRF_RT_REG_SZ,
            None,
            Some(buf.as_mut_ptr().cast()),
            Some(&mut bytes),
        )
    };
    if rc.is_err() {
        return None;
    }
    let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    Some(String::from_utf16_lossy(&buf[..len]).trim().to_string()).filter(|s| !s.is_empty())
}

#[cfg(not(windows))]
fn read_string(_path: &str, _name: &str) -> Option<String> {
    None
}

#[cfg(test)]
mod tests {
    #[cfg(windows)]
    #[test]
    fn this_pc_has_a_processor_name_and_a_missing_value_is_none() {
        assert!(!super::cpu_name().is_empty());
        assert_eq!(super::read_string(r"HARDWARE\DESCRIPTION\System\no-such-key", "x"), None);
    }
}
