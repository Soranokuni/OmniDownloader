//! Setup lets the tray icons go before it replaces or removes the program
//! (P18.1). Every signed-in session may run `omni-ingest.exe tray`, which
//! maps the executable: Windows then refuses to replace or delete it.
//!
//! Setup creates and signals [`TRAY_QUIT_EVENT`] ([`signal_trays`]); each
//! tray looks for it every few seconds and closes itself. Setup waits up to
//! [`TRAY_EXIT_WAIT`] for them ([`release_trays`]); a tray still running then
//! is ended by process id, and only a process whose image is the install
//! folder's executable and whose command line is the `tray` subcommand
//! ([`trays_of`], pure and tested). Never by image name: the service runs the
//! same executable, and a development daemon runs one from `target\release`.

use std::path::{Path, PathBuf};
use std::time::Duration;

/// One tray per user session.
pub const TRAY_MUTEX: &str = "Local\\OmniIngestTray";

/// Signalled while Setup replaces or removes the program: every tray closes.
pub const TRAY_QUIT_EVENT: &str = "Global\\OmniIngestTrayQuit";

/// The subcommand of the tray.
pub const TRAY_ARG: &str = "tray";

/// How long Setup waits for the trays to close themselves.
pub const TRAY_EXIT_WAIT: Duration = Duration::from_secs(10);

/// A process as Setup sees it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcessInfo {
    pub pid: u32,
    /// The full path of its executable.
    pub image: PathBuf,
    pub command_line: String,
}

/// `line` cut into arguments the way Windows programs read them: spaces
/// separate, double quotes group (and are dropped).
pub fn split_command_line(line: &str) -> Vec<String> {
    let mut args = Vec::new();
    let mut current = String::new();
    let mut quoted = false;
    let mut any = false;
    for c in line.chars() {
        match c {
            '"' => {
                quoted = !quoted;
                any = true;
            }
            c if c.is_whitespace() && !quoted => {
                if any {
                    args.push(std::mem::take(&mut current));
                    any = false;
                }
            }
            c => {
                current.push(c);
                any = true;
            }
        }
    }
    if any {
        args.push(current);
    }
    args
}

/// Whether `line` runs the `tray` subcommand: its first argument after the
/// program that is not an option (or an option's value) is `tray`.
pub fn is_tray_command_line(line: &str) -> bool {
    let args = split_command_line(line);
    let mut rest = args.iter().skip(1);
    while let Some(a) = rest.next() {
        match a.as_str() {
            // The global options that take a value (see `Cli` in main.rs).
            "--config" | "-c" | "--root" => {
                rest.next();
            }
            a if a.starts_with('-') => {}
            a => return a == TRAY_ARG,
        }
    }
    false
}

/// Two paths name the same file: compared without case, `\\?\` and `/` read as Windows writes them.
fn same_file(a: &Path, b: &Path) -> bool {
    let norm = |p: &Path| {
        let s = p.to_string_lossy().replace('/', "\\");
        s.strip_prefix(r"\\?\").unwrap_or(&s).trim_end_matches('\\').to_lowercase()
    };
    norm(a) == norm(b)
}

/// The process ids among `processes` that are trays of `exe`: the image is
/// `exe` itself (full path) and the command line is the `tray` subcommand.
pub fn trays_of(exe: &Path, processes: &[ProcessInfo]) -> Vec<u32> {
    processes
        .iter()
        .filter(|p| same_file(&p.image, exe) && is_tray_command_line(&p.command_line))
        .map(|p| p.pid)
        .collect()
}

#[cfg(windows)]
mod os {
    use super::*;
    use anyhow::{Context, Result};
    use windows::core::{PCWSTR, PWSTR};
    use windows::Wdk::System::Threading::{NtQueryInformationProcess, ProcessCommandLineInformation};
    use windows::Win32::Foundation::{CloseHandle, LocalFree, HANDLE, HLOCAL, UNICODE_STRING, WAIT_OBJECT_0};
    use windows::Win32::Security::Authorization::{ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1};
    use windows::Win32::Security::{PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES};
    use windows::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W, TH32CS_SNAPPROCESS,
    };
    use windows::Win32::System::Threading::{
        CreateEventW, OpenProcess, QueryFullProcessImageNameW, SetEvent, TerminateProcess, WaitForSingleObject,
        PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE, PROCESS_TERMINATE,
    };

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    /// SYSTEM and Administrators everything; every signed-in user only
    /// SYNCHRONIZE (wait on it), never the right to set or reset it.
    const EVENT_SDDL: &str = "D:(A;;GA;;;SY)(A;;GA;;;BA)(A;;0x00100000;;;AU)";

    pub struct Event(HANDLE);

    // SAFETY: an event handle may be used and closed from any thread.
    unsafe impl Send for Event {}

    impl Drop for Event {
        fn drop(&mut self) {
            // SAFETY: our own handle, closed once. The last handle closed ends the event.
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }

    pub fn signal() -> Result<Event> {
        let sddl = wide(EVENT_SDDL);
        let name = wide(TRAY_QUIT_EVENT);
        // SAFETY: the descriptor is freed after the call; the strings outlive it.
        unsafe {
            let mut sd = PSECURITY_DESCRIPTOR::default();
            ConvertStringSecurityDescriptorToSecurityDescriptorW(PCWSTR(sddl.as_ptr()), SDDL_REVISION_1, &mut sd, None)
                .context("Building the permissions of the tray's quit signal")?;
            let attributes = SECURITY_ATTRIBUTES {
                nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
                lpSecurityDescriptor: sd.0,
                bInheritHandle: false.into(),
            };
            let created = CreateEventW(Some(&attributes), true, false, PCWSTR(name.as_ptr()));
            let _ = LocalFree(HLOCAL(sd.0));
            let event = Event(created.context("Creating the tray's quit signal")?);
            SetEvent(event.0).context("Setting the tray's quit signal")?;
            Ok(event)
        }
    }

    /// The image path and command line of an open process.
    fn describe(process: HANDLE) -> Option<(PathBuf, String)> {
        // SAFETY: buffers of the sizes passed; the command-line buffer is u64
        // so the UNICODE_STRING at its start is aligned.
        unsafe {
            let mut path = vec![0u16; 32_768];
            let mut len = path.len() as u32;
            QueryFullProcessImageNameW(process, PROCESS_NAME_WIN32, PWSTR(path.as_mut_ptr()), &mut len).ok()?;
            let image = PathBuf::from(String::from_utf16_lossy(&path[..len as usize]));
            let mut needed = 0u32;
            let _ = NtQueryInformationProcess(process, ProcessCommandLineInformation, std::ptr::null_mut(), 0, &mut needed);
            if needed == 0 {
                return None;
            }
            let mut buf = vec![0u64; (needed as usize).div_ceil(8)];
            let status = NtQueryInformationProcess(
                process,
                ProcessCommandLineInformation,
                buf.as_mut_ptr().cast(),
                (buf.len() * 8) as u32,
                &mut needed,
            );
            if status.is_err() {
                return None;
            }
            let us = &*(buf.as_ptr() as *const UNICODE_STRING);
            if us.Buffer.is_null() {
                return Some((image, String::new()));
            }
            let chars = std::slice::from_raw_parts(us.Buffer.0, us.Length as usize / 2);
            Some((image, String::from_utf16_lossy(chars)))
        }
    }

    /// Every running process whose executable has the file name of `exe`,
    /// with its full image path and command line (those it may not read are left out).
    pub fn processes_named_like(exe: &Path) -> Vec<ProcessInfo> {
        let Some(file) = exe.file_name().map(|f| f.to_string_lossy().to_lowercase()) else { return Vec::new() };
        let mut out = Vec::new();
        // SAFETY: the snapshot and every process handle are closed here.
        unsafe {
            let Ok(snap) = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) else { return out };
            let mut entry = PROCESSENTRY32W { dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32, ..Default::default() };
            let mut more = Process32FirstW(snap, &mut entry).is_ok();
            while more {
                let end = entry.szExeFile.iter().position(|&c| c == 0).unwrap_or(entry.szExeFile.len());
                let name = String::from_utf16_lossy(&entry.szExeFile[..end]).to_lowercase();
                if name == file {
                    if let Ok(h) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, entry.th32ProcessID) {
                        if let Some((image, command_line)) = describe(h) {
                            out.push(ProcessInfo { pid: entry.th32ProcessID, image, command_line });
                        }
                        let _ = CloseHandle(h);
                    }
                }
                more = Process32NextW(snap, &mut entry).is_ok();
            }
            let _ = CloseHandle(snap);
        }
        out
    }

    /// End the tray `pid` of `exe`, checked again on the handle it is ended
    /// through (a process id can be reused). Whether it was ended.
    pub fn end_tray(exe: &Path, pid: u32) -> bool {
        // SAFETY: the handle is closed on every path.
        unsafe {
            let Ok(h) = OpenProcess(PROCESS_TERMINATE | PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE, false, pid) else {
                return false;
            };
            let still_tray = describe(h)
                .is_some_and(|(image, command_line)| !trays_of(exe, &[ProcessInfo { pid, image, command_line }]).is_empty());
            let ended = still_tray && TerminateProcess(h, 1).is_ok() && WaitForSingleObject(h, 5_000) == WAIT_OBJECT_0;
            let _ = CloseHandle(h);
            ended
        }
    }
}

/// Held while Setup works: the trays' quit signal stays set until it is dropped.
pub struct TrayQuit {
    #[cfg(windows)]
    _event: os::Event,
}

impl std::fmt::Debug for TrayQuit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("TrayQuit")
    }
}

/// Create and set the trays' quit signal (administrator only: it is in the
/// `Global\` namespace). Dropping the returned value closes it.
pub fn signal_trays() -> anyhow::Result<TrayQuit> {
    #[cfg(windows)]
    return Ok(TrayQuit { _event: os::signal()? });
    #[cfg(not(windows))]
    anyhow::bail!("the tray runs on Windows only")
}

/// What [`release_trays`] did.
#[derive(Debug)]
pub struct TrayRelease {
    /// The quit signal, set until this is dropped; `None` when it could not be created.
    pub quit: Option<TrayQuit>,
    /// The trays still running after the wait, ended by process id.
    pub ended: Vec<u32>,
    /// The trays that could not be ended.
    pub left: Vec<u32>,
}

/// Before Setup replaces or removes `exe`: tell every tray of it to close,
/// wait up to `wait` for them, then end those still running, by process id.
pub fn release_trays(exe: &Path, wait: Duration) -> TrayRelease {
    let quit = match signal_trays() {
        Ok(q) => Some(q),
        Err(e) => {
            tracing::info!("The tray icons were not told to close ({e:#}); those still running are ended");
            None
        }
    };
    #[cfg(windows)]
    {
        let deadline = std::time::Instant::now() + if quit.is_some() { wait } else { Duration::ZERO };
        let mut running = trays_of(exe, &os::processes_named_like(exe));
        while !running.is_empty() && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(250));
            running = trays_of(exe, &os::processes_named_like(exe));
        }
        let (ended, left): (Vec<u32>, Vec<u32>) = running.into_iter().partition(|&pid| os::end_tray(exe, pid));
        if !ended.is_empty() {
            tracing::info!("Ended {} tray icon process(es) of {} that did not close", ended.len(), exe.display());
        }
        if !left.is_empty() {
            tracing::warn!("{} tray icon process(es) of {} could not be ended", left.len(), exe.display());
        }
        TrayRelease { quit, ended, left }
    }
    #[cfg(not(windows))]
    {
        let _ = (exe, wait);
        TrayRelease { quit, ended: Vec::new(), left: Vec::new() }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(pid: u32, image: &str, command_line: &str) -> ProcessInfo {
        ProcessInfo { pid, image: PathBuf::from(image), command_line: command_line.into() }
    }

    #[test]
    fn only_the_install_folder_s_tray_is_picked() {
        let exe = Path::new(r"C:\Program Files\OmniIngest\omni-ingest.exe");
        let procs = [
            // The service: same executable, never a tray.
            p(10, r"C:\Program Files\OmniIngest\omni-ingest.exe", r#""C:\Program Files\OmniIngest\omni-ingest.exe" run-service"#),
            // A tray of this installation, in two sessions, quoted and as Explorer may write it.
            p(11, r"C:\Program Files\OmniIngest\omni-ingest.exe", r#""C:\Program Files\OmniIngest\omni-ingest.exe" tray"#),
            p(12, r"c:\program files\omniingest\OMNI-INGEST.EXE", r#""c:\program files\omniingest\OMNI-INGEST.EXE"  tray "#),
            // A development daemon and a development tray: another folder.
            p(13, r"D:\OmniDownloader\target\release\omni-ingest.exe", r"D:\OmniDownloader\target\release\omni-ingest.exe run"),
            p(14, r"D:\OmniDownloader\target\release\omni-ingest.exe", r"D:\OmniDownloader\target\release\omni-ingest.exe tray"),
            // The console daemon and a status query of the installation.
            p(15, r"C:\Program Files\OmniIngest\omni-ingest.exe", r#""C:\Program Files\OmniIngest\omni-ingest.exe" run --config tray"#),
            p(16, r"C:\Program Files\OmniIngest\omni-ingest.exe", r#""C:\Program Files\OmniIngest\omni-ingest.exe" service status"#),
            // Another program whose file name happens to match is not the image.
            p(17, r"C:\Program Files\OmniIngest\tools\omni-ingest.exe", r"omni-ingest.exe tray"),
        ];
        assert_eq!(trays_of(exe, &procs), [11, 12]);
    }

    #[test]
    fn the_tray_subcommand_is_read_past_the_global_options() {
        assert!(is_tray_command_line(r#""C:\Omni\omni-ingest.exe" tray"#));
        assert!(is_tray_command_line(r#""C:\Omni\omni-ingest.exe" --config "C:\cfg\x.json" tray"#));
        assert!(is_tray_command_line(r"C:\Omni\omni-ingest.exe --root=C:\Omni tray"));
        assert!(!is_tray_command_line(r#""C:\Omni\omni-ingest.exe" --config tray run"#), "tray is the config's value");
        assert!(!is_tray_command_line(r#""C:\Omni\omni-ingest.exe" run-service"#));
        assert!(!is_tray_command_line(r#""C:\Omni\omni-ingest.exe""#));
        assert!(!is_tray_command_line(r#""C:\Omni\omni-ingest.exe" TRAY"#), "clap is case-sensitive");
        assert_eq!(split_command_line(r#""C:\Program Files\a.exe"  x "" "y z""#), [r"C:\Program Files\a.exe", "x", "", "y z"]);
    }
}
