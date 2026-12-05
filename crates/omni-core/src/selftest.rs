//! Start-up self-test (plan P6.2).
//!
//! Every one of these failures used to surface as a *job* failure, minutes or
//! hours later, attributed to whatever link happened to be at the front of the
//! queue. A missing `bmxtranswrap.exe` is not a problem with that journalist's
//! YouTube URL, but that is what the MCR panel showed — and it showed it once
//! per job, so the pattern was buried rather than obvious.
//!
//! Checking at start-up moves every one of them to a single line in the log and
//! a single amber panel, before the first job is leased.
//!
//! **Nothing here blocks start-up.** A station with no LLM configured, or with
//! a watchfolder that is temporarily unreachable because the file server is
//! rebooting, must still come up: the queue accepts work, the panel says what
//! is wrong, and jobs fail with a specific reason instead of the daemon simply
//! not being there. Refusing to start is the one outcome an operator cannot
//! diagnose from the MCR desk.

use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::health::{checks, Check, Health, HealthState};
use crate::process::{self, RunOpts};

/// A tool the pipeline cannot work without.
const REQUIRED_TOOLS: &[(&str, &str)] = &[
    ("ffmpeg", "-version"),
    ("ffprobe", "-version"),
    ("bmxtranswrap", "--help"),
    ("yt-dlp", "--version"),
];

/// Result of probing one binary.
#[derive(Debug, Clone)]
pub struct ToolReport {
    pub name: String,
    pub present: bool,
    pub version: Option<String>,
    pub path: Option<PathBuf>,
}

/// Run every tool with a version flag and report what is actually there.
///
/// Existence on disk is not the check that matters: a 0-byte file left by a
/// failed download exists, and a binary built for the wrong architecture
/// exists. Running it is what proves it works.
pub async fn probe_tools(bin_dir: &Path) -> Vec<ToolReport> {
    let mut reports = Vec::new();

    for (name, flag) in REQUIRED_TOOLS {
        let path = if *name == "yt-dlp" {
            crate::dependencies::ytdl_exe_in(bin_dir)
        } else {
            bin_dir.join(format!("{name}.exe"))
        };
        if !path.exists() {
            reports.push(ToolReport {
                name: name.to_string(),
                present: false,
                version: None,
                path: None,
            });
            continue;
        }

        let version = probe_one(&path, &[flag]).await;
        reports.push(ToolReport {
            name: name.to_string(),
            present: version.is_some(),
            version,
            path: Some(path),
        });
    }

    reports
}

/// Run one binary with a version flag; `Some(first line)` when it answered.
///
/// The check is "did it produce its own output", not "did it exit zero":
/// `bmxtranswrap --help` exits non-zero by design. A binary that cannot start
/// produces neither.
pub async fn probe_one(path: &Path, args: &[&str]) -> Option<String> {
    // `RunOpts::new` discards stdout by default — it is built for the pipeline,
    // where a tool's stdout is either noise or streamed line by line. Version
    // banners go to stdout, so without this every probe reads as empty and
    // every tool is reported missing.
    let mut opts = RunOpts::new(Duration::from_secs(5));
    opts.stdout = crate::process::StdoutMode::Capture;

    let args: Vec<String> = args.iter().map(|a| a.to_string()).collect();
    let out = process::run(path, &args, opts).await.ok()?;

    // ffmpeg writes its banner to stdout; some builds and some tools write to
    // stderr. Take whichever spoke.
    let text = if out.stdout.trim().is_empty() {
        out.stderr_tail
    } else {
        out.stdout
    };
    let first = text.lines().next().unwrap_or("").trim().to_string();
    if first.is_empty() {
        None
    } else {
        Some(first)
    }
}

/// Can we actually write to the watchfolder?
///
/// Existence and even `is_dir` are not enough: the interesting failure is a
/// share the service account can list but not write to, which is precisely what
/// running as LocalSystem against a UNC path produces (defect W-13). That
/// failure otherwise appears at the very end of the pipeline, after a correct
/// MXF has been produced, and reads as a delivery bug.
pub fn probe_watchfolder(watchfolder: &Path) -> Result<(), String> {
    // A mapped drive letter or a relative path is refused before anything is
    // written: the service cannot see the former, and the latter means nothing.
    if let Some(problem) = crate::paths::watchfolder_problem(&watchfolder.to_string_lossy()) {
        return Err(problem);
    }
    if !watchfolder.exists() {
        // Try to create it: a first run on a local folder should not need the
        // operator to mkdir by hand.
        if let Err(e) = std::fs::create_dir_all(watchfolder) {
            return Err(format!("{} cannot be created: {e}", watchfolder.display()));
        }
    }
    if !watchfolder.is_dir() {
        return Err(format!("{} is not a directory", watchfolder.display()));
    }

    // A uniquely named probe, so two daemons (or a test) cannot collide, and a
    // dot prefix so a watchfolder scanner ignores it even in the window before
    // it is removed.
    let probe = watchfolder.join(format!(".omni-probe-{}.tmp", std::process::id()));
    match std::fs::write(&probe, b"omni") {
        Ok(()) => {
            let _ = std::fs::remove_file(&probe);
            Ok(())
        }
        Err(e) => Err(format!(
            "{} is not writable by this account: {e}",
            watchfolder.display()
        )),
    }
}

/// Whether the watchfolder answers now (P11.2a), shared by the share watch,
/// the deliveries and the worker loop: while it is false, no job whose video
/// waits for the watchfolder is leased. Clones share one flag.
#[derive(Debug, Clone)]
pub struct WatchfolderState(std::sync::Arc<std::sync::atomic::AtomicBool>);

impl WatchfolderState {
    pub fn new(reachable: bool) -> Self {
        Self(std::sync::Arc::new(std::sync::atomic::AtomicBool::new(reachable)))
    }

    pub fn reachable(&self) -> bool {
        self.0.load(std::sync::atomic::Ordering::SeqCst)
    }

    pub fn set(&self, reachable: bool) {
        self.0.store(reachable, std::sync::atomic::Ordering::SeqCst);
    }
}

impl Default for WatchfolderState {
    fn default() -> Self {
        Self::new(true)
    }
}

/// How often the running daemon probes the watchfolder (P11.2a).
pub const WATCHFOLDER_PROBE_EVERY: Duration = Duration::from_secs(30);
/// A probe that has not answered by then counts as not reachable.
pub const WATCHFOLDER_PROBE_TIMEOUT: Duration = Duration::from_secs(15);

/// What the running daemon's share watch looks at (P11.2a). While the
/// watchfolder answers it only reads (nothing is written into the
/// watchfolder); once it does not, only a passing write probe reopens it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShareCheck {
    /// `metadata` of the watchfolder: it is a directory.
    Read,
    /// [`probe_watchfolder`]: a probe file is written and removed.
    Write,
}

impl ShareCheck {
    /// The check for the flag as it is now.
    pub fn for_state(reachable: bool) -> Self {
        if reachable {
            Self::Read
        } else {
            Self::Write
        }
    }

    /// Run it (blocking file I/O: a UNC path can hang).
    pub fn run(self, watchfolder: &Path) -> Result<(), String> {
        match self {
            Self::Read => read_watchfolder(watchfolder),
            Self::Write => probe_watchfolder(watchfolder),
        }
    }
}

/// The read-only look of the share watch: the watchfolder is a directory
/// that answers. Writes nothing.
pub fn read_watchfolder(watchfolder: &Path) -> Result<(), String> {
    match std::fs::metadata(watchfolder) {
        Ok(m) if m.is_dir() => Ok(()),
        Ok(_) => Err(format!("{} is not a directory", watchfolder.display())),
        Err(e) => Err(format!("{} cannot be read: {e}", watchfolder.display())),
    }
}

/// The `watchfolder` line and the flag for one `check` of `watchfolder`:
/// `Some(result)` of the check, `None` when it did not answer in time. A
/// passing read keeps the line the last passing write probe set ("writable").
/// Pure.
pub fn watchfolder_verdict(watchfolder: &Path, check: ShareCheck, probe: Option<&Result<(), String>>) -> (bool, Check) {
    let down = |detail: &str| {
        Check::down(format!(
            "{} is not reachable; finished videos are waiting: {detail}",
            watchfolder.display()
        ))
    };
    let what = match check {
        ShareCheck::Read => "the read check",
        ShareCheck::Write => "the write probe",
    };
    match probe {
        Some(Ok(())) => (true, Check::ok("writable")),
        Some(Err(detail)) => (false, down(detail)),
        None => (false, down(&format!("{what} did not answer within {} s", WATCHFOLDER_PROBE_TIMEOUT.as_secs()))),
    }
}

/// Record one check of the running daemon's share watch: the flag, and the
/// `watchfolder` line with `set_if_changed` (it runs every 30 s). Returns
/// whether the watchfolder answers.
pub fn record_watchfolder(
    health: &HealthState,
    state: &WatchfolderState,
    watchfolder: &Path,
    check: ShareCheck,
    probe: Option<&Result<(), String>>,
) -> bool {
    // A read that passed while the flag went down meanwhile (a delivery found the
    // share unreachable) proves nothing: only a passing write probe reopens it.
    if check == ShareCheck::Read && !state.reachable() && matches!(probe, Some(Ok(()))) {
        return false;
    }
    let (reachable, line) = watchfolder_verdict(watchfolder, check, probe);
    state.set(reachable);
    health.set_if_changed(checks::WATCHFOLDER, line);
    reachable
}

/// Free and total bytes on the volume holding `path`.
pub fn disk_space(path: &Path) -> Option<(u64, u64)> {
    #[cfg(windows)]
    {
        use std::ffi::OsStr;
        use std::os::windows::ffi::OsStrExt;

        // GetDiskFreeSpaceExW accepts a directory; walk up to one that exists,
        // because the watchfolder may not have been created yet.
        let mut probe = path.to_path_buf();
        while !probe.exists() {
            match probe.parent() {
                Some(p) if p != probe => probe = p.to_path_buf(),
                _ => return None,
            }
        }

        let wide: Vec<u16> = OsStr::new(&probe)
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();

        unsafe {
            extern "system" {
                fn GetDiskFreeSpaceExW(
                    lpDirectoryName: *const u16,
                    lpFreeBytesAvailableToCaller: *mut u64,
                    lpTotalNumberOfBytes: *mut u64,
                    lpTotalNumberOfFreeBytes: *mut u64,
                ) -> i32;
            }
            let (mut free, mut total, mut total_free) = (0u64, 0u64, 0u64);
            if GetDiskFreeSpaceExW(wide.as_ptr(), &mut free, &mut total, &mut total_free) != 0 {
                return Some((free, total));
            }
        }
        None
    }
    #[cfg(not(windows))]
    {
        let _ = path;
        None
    }
}

/// Run blocking file I/O that may touch a share (P17.12) on the blocking pool,
/// for at most `limit`: "Blocking work … goes through `spawn_blocking`; never
/// `block_on` inside an async context." `None` when it did not answer in time
/// or panicked. A blocking task cannot be cancelled: one that ran out of time
/// keeps running to its end on the blocking pool, and its result is dropped
/// then (so anything it holds, such as a staging claim, is released only at
/// that moment).
pub async fn on_blocking_thread<T: Send + 'static>(
    limit: Duration,
    f: impl FnOnce() -> T + Send + 'static,
) -> Option<T> {
    match tokio::time::timeout(limit, tokio::task::spawn_blocking(f)).await {
        Ok(Ok(value)) => Some(value),
        Ok(Err(join)) => {
            tracing::warn!("A blocking file check panicked: {join}");
            None
        }
        Err(_) => None,
    }
}

pub const BYTES_PER_GB: f64 = 1024.0 * 1024.0 * 1024.0;

/// Minimum free space before the panel goes amber.
///
/// A single 30-minute XDCAM clip is roughly 11 GB at 50 Mbps, and a job needs
/// the source, the intermediate and the output at once. Twenty gigabytes is
/// about two jobs of headroom — enough warning to act, not so much that it
/// cries wolf on a working machine.
pub const LOW_DISK_GB: f64 = 20.0;

/// Run the whole self-test and record the results.
pub async fn run(
    health: &HealthState,
    bin_dir: &Path,
    watchfolder: &Path,
    temp_dir: &Path,
) -> Health {
    // ---- tools ----
    let tools = probe_tools(bin_dir).await;
    let missing: Vec<&str> = tools
        .iter()
        .filter(|t| !t.present)
        .map(|t| t.name.as_str())
        .collect();

    if missing.is_empty() {
        health.set(
            checks::TOOLS,
            Check::ok(format!("{} tools present", tools.len())),
        );
    } else {
        // Down, not degraded: without these, every single job fails at the
        // same step, and the newsroom needs to know that before it sends a
        // rundown rather than after.
        health.set(
            checks::TOOLS,
            Check::down(format!(
                "missing or unusable: {} (expected in {})",
                missing.join(", "),
                bin_dir.display()
            )),
        );
    }

    // ---- watchfolder ----
    // On the blocking pool, for at most 15 s: the watchfolder is usually a share (P17.20).
    let answered = record_start_up_watchfolder(health, watchfolder, WATCHFOLDER_PROBE_TIMEOUT, probe_watchfolder).await;

    // ---- disk ----
    // One call each, bounded the same way; a share that did not answer the probe
    // is not asked again. `None` is unknown.
    let temp = temp_dir.to_path_buf();
    let temp_free = on_blocking_thread(WATCHFOLDER_PROBE_TIMEOUT, move || disk_space(&temp).map(|(free, _)| free))
        .await
        .flatten();
    let watchfolder_free = if answered {
        let wf = watchfolder.to_path_buf();
        on_blocking_thread(WATCHFOLDER_PROBE_TIMEOUT, move || disk_space(&wf).map(|(free, _)| free))
            .await
            .flatten()
    } else {
        None
    };
    record_disks(health, temp_free, watchfolder_free);

    health.overall()
}

/// The start-up `watchfolder` line (P17.20): `probe` runs on the blocking pool
/// for at most `limit`; one that did not answer in time is Down and keeps
/// running to its end there. Returns whether the probe answered, whatever its
/// verdict.
pub async fn record_start_up_watchfolder(
    health: &HealthState,
    watchfolder: &Path,
    limit: Duration,
    probe: fn(&Path) -> Result<(), String>,
) -> bool {
    let wf = watchfolder.to_path_buf();
    match on_blocking_thread(limit, move || probe(&wf)).await {
        Some(Ok(())) => {
            health.set(checks::WATCHFOLDER, Check::ok("writable"));
            true
        }
        Some(Err(detail)) => {
            health.set(checks::WATCHFOLDER, Check::down(detail));
            true
        }
        None => {
            health.set(
                checks::WATCHFOLDER,
                Check::down(format!("{} did not answer within {} s", watchfolder.display(), limit.as_secs())),
            );
            false
        }
    }
}

/// The `accounts` check: amber while the first-run Admin / Admin still logs
/// in, so the reminder to replace it is on every desk until someone does.
/// Gone (not merely OK) once it does not: there is nothing to report then.
/// Asked at start-up and after every password or account change. Returns
/// whether the default account still logs in, so the caller needs no second
/// Argon2 check.
pub fn check_default_admin(repo: &crate::repository::Repository, health: &HealthState) -> bool {
    let live = repo.default_admin_still_works();
    if live {
        health.set_if_changed(
            checks::ACCOUNTS,
            Check::degraded(
                "Ο αρχικός λογαριασμός Admin / Admin είναι ακόμη ενεργός: συνδεθείτε στον ίδιο τον server \
                 (http://127.0.0.1:<θύρα>/admin, π.χ. :8080) και αλλάξτε τον κωδικό του.",
            ),
        );
    } else {
        health.remove(checks::ACCOUNTS);
    }
    live
}

/// Below this, no new job starts (plan P1.4): one more 50 Mbps file could
/// fill the disk mid-write, and a full system disk takes the database and
/// the logs down with it.
pub const STOP_DISK_GB: f64 = 5.0;

/// Free space on the temp and watchfolder volumes, read now, recorded as the
/// `disk` check by [`record_disks`]. Not used by the daemon: start-up reads
/// each figure on the blocking pool under a limit ([`run`], P17.20), and the
/// running daemon records the [`crate::disk_watch::DiskWatch`] figures (P17.12).
pub fn check_disks(health: &HealthState, watchfolder: &Path, temp_dir: &Path) -> bool {
    record_disks(
        health,
        disk_space(temp_dir).map(|(free, _)| free),
        disk_space(watchfolder).map(|(free, _)| free),
    )
}

/// Record the free bytes of the temp and watchfolder volumes (`None`:
/// unknown) as the `disk` check: amber under [`LOW_DISK_GB`], red under
/// [`STOP_DISK_GB`]. Returns whether there is room to start a job; unknown
/// never stops one. Called before every lease; `set_if_changed`, so a steady
/// state does not churn. Reads no disk.
pub fn record_disks(health: &HealthState, temp_free: Option<u64>, watchfolder_free: Option<u64>) -> bool {
    let mut detail = Vec::new();
    let mut state = Health::Ok;
    for (label, free) in [("temp", temp_free), ("watchfolder", watchfolder_free)] {
        if let Some(free) = free {
            let free_gb = free as f64 / BYTES_PER_GB;
            // Whole GB, so the detail (and the check) changes when it matters.
            detail.push(format!("{label}: {free_gb:.0} GB free"));
            if free_gb < STOP_DISK_GB {
                state = state.worse(Health::Down);
            } else if free_gb < LOW_DISK_GB {
                state = state.worse(Health::Degraded);
            }
        }
    }
    let detail = if detail.is_empty() { "free space unknown".to_string() } else { detail.join(", ") };
    health.set_if_changed(
        checks::DISK,
        match state {
            Health::Ok => Check::ok(detail),
            Health::Degraded => Check::degraded(format!("low free space — {detail}")),
            Health::Down => Check::down(format!(
                "almost full — {detail}; no new job starts below {STOP_DISK_GB:.0} GB"
            )),
        },
    );
    state != Health::Down
}

/// The `archive` check (plan P1.7): amber when the archive was refused for
/// overlapping the watchfolder, or, when it sits on a volume of its own
/// (`separate`: not temp's, not the watchfolder's), when that volume is
/// under [`LOW_DISK_GB`]. Never red: a full archive disk costs old sources,
/// not jobs. Gone when there is nothing to report. `archive_free` is the free
/// bytes of the archive's volume.
pub fn check_archive(
    health: &HealthState,
    archive: &crate::archive::ArchiveSettings,
    separate: bool,
    archive_free: Option<u64>,
) {
    if archive.conflict {
        health.set_if_changed(
            checks::ARCHIVE,
            Check::degraded(format!(
                "Ο φάκελος αρχειοθέτησης ({}) και ο φάκελος παράδοσης περιέχει ο ένας τον άλλον:                  η αρχειοθέτηση είναι απενεργοποιημένη. Ορίστε άλλον φάκελο στο archive.path.",
                archive.root.display()
            )),
        );
        return;
    }
    match archive_free {
        Some(free) if separate && (archive.enabled || archive.root.is_dir()) => {
            let free_gb = free as f64 / BYTES_PER_GB;
            let detail = format!("δίσκος αρχειοθέτησης: {free_gb:.0} GB ελεύθερα");
            health.set_if_changed(
                checks::ARCHIVE,
                if free_gb < LOW_DISK_GB {
                    Check::degraded(format!("λίγος χώρος — {detail}; οι παλαιότερες ημέρες διαγράφονται πρώτες"))
                } else {
                    Check::ok(detail)
                },
            );
        }
        _ => health.remove(checks::ARCHIVE),
    }
}

/// Bytes a finished file takes per second of programme: 50 Mbps video, eight
/// 24-bit 48 kHz PCM tracks (9.2 Mbps) and MXF overhead. Measured: a 60 s
/// clip is 450 MB.
pub const MXF_BYTES_PER_SEC: f64 = 7.5e6;

/// What a job of `duration_secs` needs free before its transcode: on the
/// temp volume the intermediate and the rewrapped file at once (the
/// intermediate is deleted after the rewrap), on the watchfolder volume the
/// delivered file. Each with a 2 GB margin for everything else writing.
pub fn space_needed(duration_secs: f64) -> (u64, u64) {
    let file = (duration_secs.max(0.0) * MXF_BYTES_PER_SEC) as u64;
    const MARGIN: u64 = 2 * 1024 * 1024 * 1024;
    (2 * file + MARGIN, file + MARGIN)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn a_clip_needs_room_for_two_copies_in_temp_and_one_in_the_watchfolder() {
        // P1.4: 60 s measured at 450 MB; temp holds the intermediate and
        // the rewrapped file at once, the watchfolder the delivered one.
        let gb = |b: u64| b as f64 / 1_073_741_824.0;
        let (temp, watch) = space_needed(60.0);
        assert!((gb(temp) - (0.838 + 2.0)).abs() < 0.01, "{}", gb(temp));
        assert!((gb(watch) - (0.419 + 2.0)).abs() < 0.01, "{}", gb(watch));
        // A 30-minute programme: ~25 GB of temp at the peak.
        assert!((gb(space_needed(1800.0).0) - 27.1).abs() < 0.2);
        assert_eq!(space_needed(-5.0), space_needed(0.0), "an unknown duration is not negative space");
    }

    #[test]
    fn the_disk_check_lets_jobs_start_when_there_is_room() {
        let d = TempDir::new().unwrap();
        let health = HealthState::new();
        // The test machine's disk has more than 5 GB free.
        assert!(check_disks(&health, d.path(), d.path()));
        let c = health.get(checks::DISK).expect("recorded");
        assert!(c.detail.unwrap_or_default().contains("temp:"));
    }

    /// P17.12: the worker loop records the sampler's figures; nothing here asks a volume.
    #[test]
    fn record_disks_reads_figures_not_the_disk() {
        use crate::health::Health;
        let gb = |n: f64| (n * BYTES_PER_GB) as u64;
        let health = HealthState::new();
        assert!(!record_disks(&health, Some(gb(3.0)), Some(gb(100.0))), "under 5 GB no job starts");
        let c = health.get(checks::DISK).unwrap();
        assert_eq!(c.state, Health::Down);
        assert_eq!(c.detail.as_deref(), Some("almost full — temp: 3 GB free, watchfolder: 100 GB free; no new job starts below 5 GB"));
        assert!(record_disks(&health, Some(gb(10.0)), Some(gb(100.0))));
        assert_eq!(health.get(checks::DISK).unwrap().state, Health::Degraded);
        assert!(record_disks(&health, Some(gb(100.0)), Some(gb(10.0))));
        assert_eq!(health.get(checks::DISK).unwrap().state, Health::Degraded, "the watchfolder counts too");
        // A share that hangs is unknown, and unknown never stops a job.
        assert!(record_disks(&health, None, None));
        let c = health.get(checks::DISK).unwrap();
        assert_eq!((c.state, c.detail.as_deref()), (Health::Ok, Some("free space unknown")));
        assert!(record_disks(&health, Some(gb(50.0)), None));
        assert_eq!(health.get(checks::DISK).unwrap().detail.as_deref(), Some("temp: 50 GB free"));
    }

    #[test]
    fn the_archive_volume_is_its_own_amber_line_only_when_it_is_separate_and_low() {
        use crate::archive::ArchiveSettings;
        use crate::health::Health;
        let gb = |n: f64| (n * BYTES_PER_GB) as u64;
        let a = ArchiveSettings::new(std::path::PathBuf::from("archive"), 14);
        let health = HealthState::new();
        check_archive(&health, &a, true, Some(gb(100.0)));
        assert_eq!(health.get(checks::ARCHIVE).unwrap().state, Health::Ok);
        check_archive(&health, &a, true, Some(gb(3.0)));
        assert_eq!(health.get(checks::ARCHIVE).unwrap().state, Health::Degraded, "low archive volume is amber, never red");
        // Same volume as temp: the disk check covers it, no line of its own.
        check_archive(&health, &a, false, Some(gb(3.0)));
        assert!(health.get(checks::ARCHIVE).is_none());
        // Refused for overlapping the watchfolder: amber whatever the space.
        let mut bad = a.clone();
        bad.conflict = true;
        check_archive(&health, &bad, false, Some(gb(500.0)));
        assert_eq!(health.get(checks::ARCHIVE).unwrap().state, Health::Degraded);
    }

    #[test]
    fn a_writable_directory_passes_and_leaves_nothing_behind() {
        let dir = TempDir::new().unwrap();
        assert!(probe_watchfolder(dir.path()).is_ok());

        // A probe file left behind would be ingested by the watchfolder
        // scanner as if it were an asset.
        let leftovers: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .filter_map(|e| e.ok())
            .collect();
        assert!(leftovers.is_empty(), "probe file was left behind");
    }

    #[test]
    fn a_missing_watchfolder_is_created_rather_than_failed() {
        // First run against a local path: the operator should not have to
        // mkdir by hand.
        let dir = TempDir::new().unwrap();
        let target = dir.path().join("watch").join("nested");
        assert!(probe_watchfolder(&target).is_ok());
        assert!(target.is_dir());
    }

    #[test]
    fn a_relative_path_is_refused_before_anything_is_created() {
        let err = probe_watchfolder(Path::new("omni-p220-relative-watch")).unwrap_err();
        assert!(err.contains("relative path"), "{err}");
        assert!(!Path::new("omni-p220-relative-watch").exists());
    }

    #[test]
    fn a_path_that_is_a_file_is_reported_not_silently_accepted() {
        let dir = TempDir::new().unwrap();
        let file = dir.path().join("not-a-dir");
        std::fs::write(&file, b"x").unwrap();

        let err = probe_watchfolder(&file).unwrap_err();
        assert!(err.contains("not a directory"), "{err}");
    }

    /// P11.2a: the share watch. A probe that answers opens the lease gate; an
    /// error or no answer in 15 s closes it and says that videos wait.
    #[test]
    fn the_share_watch_turns_each_check_into_the_flag_and_the_line_in_both_modes() {
        use crate::health::Health;
        let wf = Path::new(r"\\fileserver\dalet\watch");
        for check in [ShareCheck::Read, ShareCheck::Write] {
            let (ok, c) = watchfolder_verdict(wf, check, Some(&Ok(())));
            assert!(ok, "{check:?}");
            assert_eq!((c.state, c.detail.as_deref()), (Health::Ok, Some("writable")), "{check:?}");

            let (ok, c) = watchfolder_verdict(wf, check, Some(&Err("Access is denied. (os error 5)".into())));
            assert!(!ok, "{check:?}");
            assert_eq!(c.state, Health::Down);
            assert_eq!(
                c.detail.as_deref(),
                Some(r"\\fileserver\dalet\watch is not reachable; finished videos are waiting: Access is denied. (os error 5)")
            );

            let (ok, c) = watchfolder_verdict(wf, check, None);
            assert!(!ok, "{check:?}: a check that did not answer counts as not reachable");
            assert_eq!(c.state, Health::Down);
            assert!(c.detail.unwrap().ends_with("did not answer within 15 s"));
        }
        let (_, c) = watchfolder_verdict(wf, ShareCheck::Read, None);
        assert!(c.detail.unwrap().contains("the read check"));
    }

    /// C of P11.2a: while the share answers the watch only reads, and writes
    /// nothing into the watchfolder; only while it does not is the write probe run.
    #[test]
    fn the_share_watch_reads_while_the_share_answers_and_writes_only_while_it_does_not() {
        assert_eq!(ShareCheck::for_state(true), ShareCheck::Read);
        assert_eq!(ShareCheck::for_state(false), ShareCheck::Write);

        let dir = TempDir::new().unwrap();
        let wf = dir.path().join("watch");
        std::fs::create_dir_all(&wf).unwrap();
        assert!(ShareCheck::Read.run(&wf).is_ok());
        assert!(std::fs::read_dir(&wf).unwrap().next().is_none(), "the read check left something");

        // A watchfolder that is gone: the read fails and creates nothing (the write probe would create it).
        let gone = dir.path().join("gone");
        assert!(ShareCheck::Read.run(&gone).unwrap_err().contains("cannot be read"));
        assert!(!gone.exists(), "the read check created the folder");
        let file = dir.path().join("file");
        std::fs::write(&file, b"x").unwrap();
        assert!(ShareCheck::Read.run(&file).unwrap_err().contains("not a directory"));
        assert!(ShareCheck::Write.run(&gone).is_ok() && gone.is_dir());
    }

    #[test]
    fn the_share_watch_sets_the_flag_and_keeps_the_line_when_nothing_changed() {
        use crate::health::Health;
        let wf = Path::new(r"\\fileserver\dalet\watch");
        let (health, state) = (HealthState::new(), WatchfolderState::new(true));
        let shared = state.clone();

        assert!(!record_watchfolder(&health, &state, wf, ShareCheck::Read, None));
        assert!(!shared.reachable(), "a clone shares the flag the worker loop reads");
        assert_eq!(health.get(checks::WATCHFOLDER).unwrap().state, Health::Down);
        // Down: a passing read (one that started before) does not reopen it; a write probe does.
        assert!(!record_watchfolder(&health, &state, wf, ShareCheck::Read, Some(&Ok(()))));
        assert!(!shared.reachable());
        assert_eq!(health.get(checks::WATCHFOLDER).unwrap().state, Health::Down);

        assert!(record_watchfolder(&health, &state, wf, ShareCheck::Write, Some(&Ok(()))));
        assert!(shared.reachable());
        let first = health.get(checks::WATCHFOLDER).unwrap().last_ok;
        std::thread::sleep(Duration::from_millis(5));
        record_watchfolder(&health, &state, wf, ShareCheck::Read, Some(&Ok(())));
        // set_if_changed: a steady state every 30 s does not churn "last worked at".
        assert_eq!(health.get(checks::WATCHFOLDER).unwrap().last_ok, first);
        assert!(WatchfolderState::default().reachable());
    }

    #[tokio::test]
    async fn a_missing_tool_is_reported_as_absent_rather_than_assumed_present() {
        let dir = TempDir::new().unwrap();
        let reports = probe_tools(dir.path()).await;
        assert_eq!(reports.len(), REQUIRED_TOOLS.len());
        assert!(reports.iter().all(|r| !r.present));
        assert!(reports.iter().all(|r| r.version.is_none()));
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn a_binary_that_answers_is_detected_with_its_first_line() {
        // The check the missing-tool tests cannot make: that a *working*
        // binary is recognised. Without it, `probe_one` returning None for
        // everything looks exactly like a machine with no tools installed --
        // which is precisely the bug this test was written for, where
        // `RunOpts::new` discarded stdout and every probe read as empty.
        let version = probe_one(
            std::path::Path::new(r"C:\Windows\System32\cmd.exe"),
            &["/c", "echo", "omni-probe-ok"],
        )
        .await;

        assert_eq!(
            version.as_deref(),
            Some("omni-probe-ok"),
            "a binary that produced output on stdout was not detected"
        );
    }

    #[tokio::test]
    async fn an_empty_file_with_the_right_name_does_not_count_as_a_tool() {
        // The failure this catches: a truncated or interrupted download leaves
        // a file that `exists()` happily confirms. Only running it proves
        // anything.
        let dir = TempDir::new().unwrap();
        std::fs::write(dir.path().join("ffmpeg.exe"), b"").unwrap();

        let reports = probe_tools(dir.path()).await;
        let ffmpeg = reports.iter().find(|r| r.name == "ffmpeg").unwrap();
        assert!(!ffmpeg.present, "a 0-byte file was treated as a working tool");
    }

    #[tokio::test]
    async fn a_station_with_nothing_installed_reports_down_but_still_returns() {
        // The whole point: the self-test describes the machine, it does not
        // refuse to let it start.
        let dir = TempDir::new().unwrap();
        let health = HealthState::new();

        let verdict = run(
            &health,
            &dir.path().join("bin"),
            &dir.path().join("watch"),
            dir.path(),
        )
        .await;

        assert_eq!(verdict, Health::Down);
        assert_eq!(health.get(checks::TOOLS).unwrap().state, Health::Down);
        // The watchfolder was created, so that check passes even here.
        assert_eq!(health.get(checks::WATCHFOLDER).unwrap().state, Health::Ok);
    }

    /// P17.12b: a share that hangs holds up neither the caller beyond the
    /// limit nor the async thread it runs on.
    #[tokio::test(flavor = "current_thread")]
    async fn a_bounded_blocking_call_leaves_the_async_thread_free() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::Arc;

        let flag = Arc::new(AtomicBool::new(false));
        let set = flag.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(10)).await;
            set.store(true, Ordering::SeqCst);
        });

        let started = std::time::Instant::now();
        let hung = on_blocking_thread(Duration::from_millis(300), || {
            std::thread::sleep(Duration::from_secs(2));
            1
        })
        .await;
        assert_eq!(hung, None, "a call that ran out of time gave an answer");
        assert!(started.elapsed() < Duration::from_millis(1500), "waited {:?}", started.elapsed());
        assert!(flag.load(Ordering::SeqCst), "the async thread was blocked while the call ran");

        assert_eq!(on_blocking_thread(Duration::from_secs(1), || 7).await, Some(7));
    }

    /// P17.20: the start-up watchfolder probe is cut at its limit, and a share
    /// that hangs is Down with the reason instead of holding start-up.
    #[tokio::test(flavor = "current_thread")]
    async fn a_start_up_probe_that_hangs_is_cut_at_its_limit() {
        use crate::health::Health;
        let wf = Path::new(r"\\fileserver\dalet\watch");
        let health = HealthState::new();

        fn hangs(_: &Path) -> Result<(), String> {
            std::thread::sleep(Duration::from_secs(3));
            Ok(())
        }
        let started = std::time::Instant::now();
        assert!(!record_start_up_watchfolder(&health, wf, Duration::from_millis(200), hangs).await, "a probe that hung answered");
        assert!(started.elapsed() < Duration::from_millis(1500), "waited {:?}", started.elapsed());
        let c = health.get(checks::WATCHFOLDER).unwrap();
        assert_eq!(c.state, Health::Down);
        assert!(c.detail.unwrap_or_default().contains("did not answer within"));

        fn refused(_: &Path) -> Result<(), String> {
            Err("x".into())
        }
        assert!(record_start_up_watchfolder(&health, wf, Duration::from_secs(1), refused).await, "an error is an answer");
        let c = health.get(checks::WATCHFOLDER).unwrap();
        assert_eq!((c.state, c.detail.as_deref()), (Health::Down, Some("x")));

        fn writable(_: &Path) -> Result<(), String> {
            Ok(())
        }
        assert!(record_start_up_watchfolder(&health, wf, Duration::from_secs(1), writable).await);
        let c = health.get(checks::WATCHFOLDER).unwrap();
        assert_eq!((c.state, c.detail.as_deref()), (Health::Ok, Some("writable")));
    }
}
