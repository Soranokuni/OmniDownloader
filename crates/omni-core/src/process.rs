//! External-tool runner with timeouts and process-tree kill (plan P0.6, defect D-03).
//!
//! Every external tool (yt-dlp, ffmpeg, ffprobe, bmxtranswrap) goes through
//! [`run`]. Three properties matter for a daemon that feeds live playout:
//!
//! * **Timeouts.** A hung yt-dlp against a dead CDN otherwise holds a worker
//!   permit forever; with `max_concurrent_jobs=2` two such hangs stop ingest
//!   for the whole newsroom with no error anywhere.
//! * **Process-tree kill.** Killing yt-dlp does not kill the ffmpeg it spawned
//!   to mux fragments. On Windows the only reliable way to take the whole tree
//!   down is a Job Object with `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`: when our
//!   handle to the job closes — including when this process is itself killed —
//!   the kernel terminates every process in it.
//! * **A stderr tail on failure.** Error classification (plan P1.9) reads the
//!   last few KB of stderr; the MCR operator sees it in the job drawer.
//!
//! No console window is ever created: the service has no desktop, and under
//! `run` mode a flashing window per job is unacceptable on an MCR workstation.

use std::path::Path;
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{anyhow, Context, Result};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncReadExt, BufReader};
use tokio::process::Command;
use tokio_util::sync::CancellationToken;

/// Maximum bytes of stderr retained for error classification and the MCR drawer.
pub const DEFAULT_STDERR_TAIL_BYTES: usize = 8192;

/// The longest line handed to a [`StdoutMode::Lines`] callback, in bytes. The
/// rest of a longer line is read and dropped up to its `\n`, so a tool that
/// never writes a newline cannot grow memory without bound (P17.13).
pub const LINE_CAP: usize = 64 * 1024;

/// What to do with the child's stdout.
pub enum StdoutMode {
    /// Discard it (ffprobe callers that only need the exit code).
    Ignore,
    /// Accumulate the whole stream — for tools whose stdout is the result
    /// (ffprobe JSON, `yt-dlp --dump-json`). Lossily decoded; no limit.
    Capture,
    /// Deliver line by line, for progress parsing, lossily decoded, at most
    /// [`LINE_CAP`] bytes each. The callback must not block.
    Lines(Box<dyn FnMut(&str) + Send>),
}

/// Runner options. Construct with [`RunOpts::new`] and adjust.
pub struct RunOpts {
    /// Hard wall-clock limit. On expiry the whole process tree is killed and
    /// [`RunOutcome::timed_out`] is set.
    pub timeout: Duration,
    pub stdout: StdoutMode,
    /// How many trailing bytes of stderr to keep.
    pub stderr_tail_bytes: usize,
    /// Kill children of the child too. Always wanted for yt-dlp and ffmpeg.
    pub kill_tree: bool,
    /// Cooperative cancellation (MCR "Cancel" button, lease lost to the reaper).
    pub cancel: Option<CancellationToken>,
    /// Working directory for the child.
    pub current_dir: Option<std::path::PathBuf>,
    /// Run at below-normal CPU priority (background work next to a live ingest).
    pub below_normal: bool,
    /// Killed like a timeout when neither stdout nor stderr completes a line
    /// for this long. Every line on either stream resets it (P17.14).
    pub idle_timeout: Option<Duration>,
    /// With an idle limit: growth of the files directly in this folder counts
    /// as activity too, sampled at most every 30 s off the async threads. For
    /// yt-dlp on its ffmpeg route, which prints nothing until the end.
    pub activity_dir: Option<std::path::PathBuf>,
    /// Environment variables the child does not inherit (P18.9: `NO_PROXY`,
    /// which would let a tool bypass its egress proxy).
    pub env_remove: Vec<String>,
    /// The logical processors the child and everything it starts may use, one
    /// bit each (P22.6, [`cpu_affinity_for`]). `None`: no limit. Windows only.
    pub cpu_affinity: Option<u64>,
}

impl RunOpts {
    pub fn new(timeout: Duration) -> Self {
        Self {
            timeout,
            stdout: StdoutMode::Ignore,
            stderr_tail_bytes: DEFAULT_STDERR_TAIL_BYTES,
            kill_tree: true,
            cancel: None,
            current_dir: None,
            below_normal: false,
            idle_timeout: None,
            activity_dir: None,
            env_remove: Vec::new(),
            cpu_affinity: None,
        }
    }

    /// See [`RunOpts::idle_timeout`].
    pub fn with_idle_timeout(mut self, d: Duration) -> Self {
        self.idle_timeout = Some(d);
        self
    }

    /// See [`RunOpts::activity_dir`].
    pub fn with_activity_dir<P: AsRef<Path>>(mut self, dir: P) -> Self {
        self.activity_dir = Some(dir.as_ref().to_path_buf());
        self
    }

    pub fn capture_stdout(mut self) -> Self {
        self.stdout = StdoutMode::Capture;
        self
    }

    pub fn on_stdout_line<F: FnMut(&str) + Send + 'static>(mut self, f: F) -> Self {
        self.stdout = StdoutMode::Lines(Box::new(f));
        self
    }

    pub fn with_cancel(mut self, token: CancellationToken) -> Self {
        self.cancel = Some(token);
        self
    }

    /// Lower the child's CPU priority so it never competes with a transcode.
    /// Windows only; a no-op elsewhere.
    pub fn below_normal_priority(mut self) -> Self {
        self.below_normal = true;
        self
    }

    /// See [`RunOpts::cpu_affinity`].
    pub fn with_cpu_affinity(mut self, mask: Option<u64>) -> Self {
        self.cpu_affinity = mask;
        self
    }

    pub fn with_current_dir<P: AsRef<Path>>(mut self, dir: P) -> Self {
        self.current_dir = Some(dir.as_ref().to_path_buf());
        self
    }

    /// See [`RunOpts::env_remove`].
    pub fn without_env<S: AsRef<str>>(mut self, names: &[S]) -> Self {
        self.env_remove.extend(names.iter().map(|n| n.as_ref().to_string()));
        self
    }
}

/// Result of a completed, timed-out or cancelled run.
#[derive(Debug, Clone)]
pub struct RunOutcome {
    pub exit_code: Option<i32>,
    pub success: bool,
    pub elapsed: Duration,
    /// Everything captured when [`StdoutMode::Capture`] was used, else empty.
    pub stdout: String,
    /// Last `stderr_tail_bytes` bytes of stderr, read as bytes and lossily
    /// decoded at the end.
    pub stderr_tail: String,
    pub timed_out: bool,
    pub cancelled: bool,
    /// The idle limit fired: no line on either stream for that long. Then
    /// `timed_out` is set too, so every `timed_out` check still holds.
    pub stalled: bool,
}

impl RunOutcome {
    /// Turn a non-zero exit into an error carrying the stderr tail, so callers
    /// can `?` without losing the reason the tool failed.
    pub fn ok_or_err(self, tool: &str) -> Result<RunOutcome> {
        if self.success {
            return Ok(self);
        }
        if self.stalled {
            return Err(anyhow!(
                "{tool} stopped producing output and was killed after {:.0}s; process tree killed. stderr tail: {}",
                self.elapsed.as_secs_f64(),
                trim_for_message(&self.stderr_tail)
            ));
        }
        if self.timed_out {
            return Err(anyhow!(
                "{tool} timed out after {:.0}s; process tree killed. stderr tail: {}",
                self.elapsed.as_secs_f64(),
                trim_for_message(&self.stderr_tail)
            ));
        }
        if self.cancelled {
            return Err(anyhow!("{tool} was cancelled"));
        }
        Err(anyhow!(
            "{tool} exited with code {:?}. stderr tail: {}",
            self.exit_code,
            trim_for_message(&self.stderr_tail)
        ))
    }
}

fn trim_for_message(s: &str) -> String {
    let t = s.trim();
    if t.is_empty() {
        "(empty)".to_string()
    } else if t.len() > 1200 {
        // Forward to the next character boundary: Greek file names and
        // metadata are normal in a tool's stderr, and a cut inside a
        // character panics (P11.8).
        let mut start = t.len() - 1200;
        while !t.is_char_boundary(start) {
            start += 1;
        }
        format!("…{}", &t[start..])
    } else {
        t.to_string()
    }
}

/// Spawn `program` with `args` and wait for it under the given options.
///
/// Returns `Err` only when the process could not be spawned at all; a tool that
/// ran and failed comes back as a `RunOutcome` with `success == false`, because
/// callers classify those into error codes (plan P1.9).
pub async fn run<S, I>(program: &Path, args: I, opts: RunOpts) -> Result<RunOutcome>
where
    I: IntoIterator<Item = S>,
    S: AsRef<std::ffi::OsStr>,
{
    let RunOpts {
        timeout,
        mut stdout,
        stderr_tail_bytes,
        kill_tree,
        cancel,
        current_dir,
        below_normal,
        idle_timeout,
        activity_dir,
        env_remove,
        cpu_affinity,
    } = opts;

    let started = Instant::now();
    // Milliseconds since `started` of the last line either stream completed
    // (0 at spawn): what the idle limit measures from (P17.14).
    let activity = Arc::new(AtomicU64::new(0));
    let stamp = {
        let activity = activity.clone();
        move || activity.store(started.elapsed().as_millis() as u64, Ordering::Relaxed)
    };
    let stamp_err = stamp.clone();

    let mut cmd = Command::new(program);
    cmd.args(args);
    cmd.stdin(Stdio::null());
    cmd.stdout(Stdio::piped());
    cmd.stderr(Stdio::piped());
    // Without this, a dropped future leaves the tool running and holding the
    // temp directory open, so cleanup fails and the next attempt collides.
    cmd.kill_on_drop(true);
    if let Some(dir) = &current_dir {
        cmd.current_dir(dir);
    }
    for name in &env_remove {
        cmd.env_remove(name);
    }

    #[cfg(windows)]
    let (mut child, _job) = {
        // With a CPU limit the child starts suspended and is resumed inside
        // its limited job; without one, or when that fails, it starts as always.
        let limited = match cpu_affinity {
            Some(mask) => spawn_limited(&mut cmd, program, kill_tree, below_normal, mask)?,
            None => None,
        };
        match limited {
            Some((child, job)) => (child, Some(job)),
            None => {
                // Deliberately *not* CREATE_BREAKAWAY_FROM_JOB: when our own process is
                // already inside a job without JOB_OBJECT_LIMIT_BREAKAWAY_OK (a CI
                // agent, a terminal that groups its children, the SCM in some
                // configurations) the flag makes CreateProcess fail outright with
                // ERROR_ACCESS_DENIED. Windows 8 and later nest job objects, so a plain
                // spawn can still be assigned to our kill-on-close job below. Under the
                // daemon that job nests inside the daemon's own job ([`contain_children`],
                // P17.18): the daemon's job allows breakaway for the restart helper only
                // by flag; everything else stays in.
                cmd.creation_flags(creation_flags(below_normal));
                let child = cmd
                    .spawn()
                    .with_context(|| format!("Failed to spawn {:?}", program))?;
                // Assign to a kill-on-close job object before the child does any real work.
                let job = if kill_tree {
                    child.id().and_then(|pid| win_job::JobHandle::assign(pid).ok())
                } else {
                    None
                };
                (child, job)
            }
        }
    };
    #[cfg(not(windows))]
    let mut child = {
        let _ = (kill_tree, below_normal, cpu_affinity);
        cmd.spawn()
            .with_context(|| format!("Failed to spawn {:?}", program))?
    };

    let child_stdout = child.stdout.take();
    let child_stderr = child.stderr.take();

    // Both drains read bytes, never `read_line` into a `String`: tokio's
    // `read_line` fails with `InvalidData` on a line that is not UTF-8 (a
    // cp1253 tag from ffmpeg, a Greek title from yt-dlp), the drain then
    // stopped, the pipe closed and every later line was lost (P17.13). Do not
    // bring it back. Decoding is lossy and happens only at the end.

    // Drain stderr into a bounded tail. Draining matters on its own: a tool
    // whose pipe buffer fills blocks forever, which looks exactly like a hang.
    // The tail is raw chunks, not lines, so a `\r`-only stream cannot grow
    // past 2 × the tail + 8 KiB; compaction is amortised so a large tail
    // (imagehash's 4 MiB) is not moved on every read.
    let stderr_task = tokio::spawn(async move {
        let mut tail: Vec<u8> = Vec::with_capacity(stderr_tail_bytes.min(16384));
        if let Some(mut err) = child_stderr {
            let mut buf = [0u8; 8192];
            loop {
                match err.read(&mut buf).await {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        // A `\n` or `\r` ends a line on stderr (yt-dlp, ffmpeg's stats).
                        if buf[..n].iter().any(|&b| b == b'\n' || b == b'\r') {
                            stamp_err();
                        }
                        tail.extend_from_slice(&buf[..n]);
                        if tail.len() > 2 * stderr_tail_bytes + 8192 {
                            tail.drain(..tail.len() - stderr_tail_bytes);
                        }
                    }
                }
            }
        }
        if tail.len() > stderr_tail_bytes {
            tail.drain(..tail.len() - stderr_tail_bytes);
        }
        String::from_utf8_lossy(&tail).into_owned()
    });

    let stdout_task = tokio::spawn(async move {
        let Some(mut out) = child_stdout else {
            return String::new();
        };
        match &mut stdout {
            StdoutMode::Ignore => {
                let mut buf = [0u8; 8192];
                while let Ok(n) = out.read(&mut buf).await {
                    if n == 0 {
                        break;
                    }
                    if buf[..n].contains(&b'\n') {
                        stamp();
                    }
                }
                String::new()
            }
            StdoutMode::Capture => {
                // No line or total cap: `yt-dlp --dump-json` is one line far
                // over `LINE_CAP`.
                let mut bytes = Vec::new();
                let mut buf = [0u8; 8192];
                while let Ok(n) = out.read(&mut buf).await {
                    if n == 0 {
                        break;
                    }
                    if buf[..n].contains(&b'\n') {
                        stamp();
                    }
                    bytes.extend_from_slice(&buf[..n]);
                }
                String::from_utf8_lossy(&bytes).into_owned()
            }
            StdoutMode::Lines(cb) => {
                let mut reader = BufReader::new(out);
                let mut line = Vec::with_capacity(1024);
                while let Ok(true) = next_line(&mut reader, &mut line, LINE_CAP).await {
                    stamp();
                    let text = String::from_utf8_lossy(&line);
                    cb(text.trim_end_matches(['\r', '\n']));
                }
                String::new()
            }
        }
    });

    let mut timed_out = false;
    let mut cancelled = false;
    let mut stalled = false;

    let status = {
        let wait = child.wait();
        tokio::pin!(wait);
        let sleep = tokio::time::sleep(timeout);
        tokio::pin!(sleep);
        let cancelled_fut = async {
            match &cancel {
                Some(token) => token.cancelled().await,
                // Never resolves, so `select!` ignores this branch.
                None => std::future::pending::<()>().await,
            }
        };
        tokio::pin!(cancelled_fut);

        // Growth of the files in `activity_dir`, sampled every idle/4 (at
        // most every 30 s), counts as activity. A sample runs on the blocking
        // pool and is never awaited inline: a folder whose listing hangs (a
        // UNC temp, an antivirus scan) must not stop this loop from seeing
        // the exit, the cancel or either limit. At most one sample is in
        // flight; one that has not returned counts as no activity. The first
        // one to return is the baseline.
        let watch = match (idle_timeout, &activity_dir) {
            (Some(idle), Some(dir)) => Some((dir.clone(), (idle / 4).clamp(Duration::from_millis(100), Duration::from_secs(30)))),
            _ => None,
        };
        let mut sampler = watch.as_ref().map(|(_, every)| {
            let mut i = tokio::time::interval_at(tokio::time::Instant::now() + *every, *every);
            i.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            i
        });
        let mut sample: Option<tokio::task::JoinHandle<u64>> = watch.as_ref().map(|(dir, _)| start_folder_sample(dir.clone()));
        let mut last_size: Option<u64> = None;
        // This loop really loops (P17.14): the idle branch goes round again
        // when a line arrived while it slept. It is not the never-looping
        // `loop` P17.13 removed. `biased` puts the child's exit first, so a
        // child that exits at the limit is not marked as stalled.
        loop {
            let idle_fut = async {
                match idle_timeout {
                    Some(idle) => {
                        let last = Duration::from_millis(activity.load(Ordering::Relaxed));
                        tokio::time::sleep_until(tokio::time::Instant::from_std(started + last + idle)).await
                    }
                    None => std::future::pending::<()>().await,
                }
            };
            tokio::select! {
                biased;
                res = &mut wait => break res.ok(),
                _ = &mut cancelled_fut => { cancelled = true; break None }
                _ = &mut sleep => { timed_out = true; break None }
                done = async {
                    match sample.as_mut() {
                        Some(h) => h.await,
                        None => std::future::pending().await,
                    }
                } => {
                    sample = None;
                    if let Ok(size) = done {
                        if last_size.is_some_and(|l| l != size) {
                            activity.store(started.elapsed().as_millis() as u64, Ordering::Relaxed);
                        }
                        last_size = Some(size);
                    }
                }
                _ = async {
                    match sampler.as_mut() {
                        Some(i) => { i.tick().await; }
                        None => std::future::pending::<()>().await,
                    }
                } => {
                    if let (None, Some((dir, _))) = (&sample, &watch) {
                        sample = Some(start_folder_sample(dir.clone()));
                    }
                }
                _ = idle_fut => {
                    let idle = idle_timeout.unwrap_or_default();
                    let last = Duration::from_millis(activity.load(Ordering::Relaxed));
                    if started.elapsed() >= last + idle {
                        timed_out = true;
                        stalled = true;
                        break None;
                    }
                }
            }
        }
    };

    if timed_out || cancelled {
        // Dropping the job handle kills the whole tree; `start_kill` covers the
        // non-Windows path and the case where the job could not be created.
        let _ = child.start_kill();
        #[cfg(windows)]
        drop(_job);
        // Give the OS a moment so `wait` reaps the zombie rather than leaving it.
        let _ = tokio::time::timeout(Duration::from_secs(5), child.wait()).await;
    }

    // The child's pipes are inherited by anything it spawned, so the drains
    // only see EOF once the *whole tree* is gone. If the job object could not
    // be created (or `kill_tree` was off), an orphaned grandchild would keep
    // these tasks — and therefore this stage, and its worker permit — blocked
    // for as long as it lives, which is precisely the hang the timeout exists
    // to prevent. Bound the drain and give up on the tail instead.
    let drain_budget = if timed_out || cancelled {
        Duration::from_secs(2)
    } else {
        Duration::from_secs(10)
    };
    let stdout_text = join_bounded(stdout_task, drain_budget).await;
    let stderr_tail = join_bounded(stderr_task, drain_budget).await;

    let exit_code = status.as_ref().and_then(|s| s.code());
    let success = status.as_ref().map(|s| s.success()).unwrap_or(false) && !timed_out && !cancelled;

    Ok(RunOutcome {
        exit_code,
        success,
        elapsed: started.elapsed(),
        stdout: stdout_text,
        stderr_tail,
        timed_out,
        cancelled,
        stalled,
    })
}

/// Start `cmd` with its CPU limit in place before its first instruction
/// (P22.6): ffmpeg sizes its thread pools from its affinity as it starts. The
/// child is created suspended, put in a job that holds the limit, then resumed.
///
/// `Ok(None)`: the limit could not be set. The suspended child is killed, not
/// left behind, a warning is logged once, and the caller starts the tool
/// without a limit. There is no await here, so no cancel or timeout can come
/// between the start and the resume.
#[cfg(windows)]
fn spawn_limited(
    cmd: &mut Command,
    program: &Path,
    kill_tree: bool,
    below_normal: bool,
    mask: u64,
) -> Result<Option<(tokio::process::Child, win_job::JobHandle)>> {
    const CREATE_SUSPENDED: u32 = 0x0000_0004;
    cmd.creation_flags(creation_flags(below_normal) | CREATE_SUSPENDED);
    let mut child = cmd
        .spawn()
        .with_context(|| format!("Failed to spawn {:?}", program))?;
    let limited = child
        .id()
        .ok_or_else(|| anyhow!("the process has no id"))
        .and_then(|pid| {
            let job = win_job::JobHandle::assign_limited(pid, kill_tree, mask)?;
            win_job::resume(pid)?;
            Ok(job)
        });
    match limited {
        Ok(job) => Ok(Some((child, job))),
        Err(e) => {
            let _ = child.start_kill();
            warn_no_cpu_limit(&format!("{e:#}"));
            Ok(None)
        }
    }
}

/// Logged once per process: the same cause would repeat at every encode.
fn warn_no_cpu_limit(why: &str) {
    static WARNED: std::sync::Once = std::sync::Once::new();
    WARNED.call_once(|| tracing::warn!("The CPU limit (performance.cpu_percent) is not applied; tools use every processor: {why}"));
}

/// Of `logical` processors, how many a share of `percent` leaves to the
/// encoder, and the affinity mask for them (P22.6): the highest numbered, so
/// processor 0 stays free. No mask when the share is everything, or when the
/// PC has more than 64 logical processors, which one mask cannot name.
pub fn cpu_share(logical: usize, percent: i64) -> (usize, Option<u64>) {
    let logical = logical.max(1);
    if percent >= 100 || logical > 64 {
        return (logical, None);
    }
    let n = (logical * percent.max(0) as usize).div_ceil(100).max(1);
    if n >= logical {
        return (logical, None);
    }
    (n, Some(((1u64 << n) - 1) << (logical - n)))
}

/// The logical processors of this PC, in every processor group.
pub fn logical_processors() -> usize {
    #[cfg(windows)]
    {
        use windows::Win32::System::Threading::{GetActiveProcessorCount, ALL_PROCESSOR_GROUPS};
        // SAFETY: no pointers; 0 means failure.
        let n = unsafe { GetActiveProcessorCount(ALL_PROCESSOR_GROUPS) };
        if n > 0 {
            return n as usize;
        }
    }
    std::thread::available_parallelism().map(|n| n.get()).unwrap_or(1)
}

/// The mask for `percent` of this PC's processors, for [`RunOpts::cpu_affinity`].
pub fn cpu_affinity_for(percent: i64) -> Option<u64> {
    if percent >= 100 {
        return None;
    }
    let logical = logical_processors();
    if logical > 64 {
        warn_no_cpu_limit(&format!("this PC has {logical} logical processors, more than 64"));
    }
    cpu_share(logical, percent).1
}

/// `CREATE_NO_WINDOW`, plus `BELOW_NORMAL_PRIORITY_CLASS` when asked.
#[cfg(any(windows, test))]
fn creation_flags(below_normal: bool) -> u32 {
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    const BELOW_NORMAL_PRIORITY_CLASS: u32 = 0x0000_4000;
    if below_normal {
        CREATE_NO_WINDOW | BELOW_NORMAL_PRIORITY_CLASS
    } else {
        CREATE_NO_WINDOW
    }
}

/// The creation flags of [`spawn_detached`]: no window, no console, and out of
/// our job object.
pub const DETACHED_FLAGS: u32 = 0x0800_0000 /* CREATE_NO_WINDOW */
    | 0x0000_0008 /* DETACHED_PROCESS */
    | 0x0100_0000 /* CREATE_BREAKAWAY_FROM_JOB */;

/// The command line [`spawn_detached`] passes: each part in double quotes.
/// A part holding a quote or a control character is refused, so nothing can
/// be smuggled into the line.
pub fn detached_command_line(program: &Path, args: &[&str]) -> Result<String> {
    let mut parts = vec![program.to_string_lossy().into_owned()];
    parts.extend(args.iter().map(|a| a.to_string()));
    if let Some(bad) = parts.iter().find(|p| p.is_empty() || p.contains('"') || p.chars().any(char::is_control)) {
        anyhow::bail!("refusing to start a detached process with the argument {bad:?}");
    }
    Ok(parts.iter().map(|p| format!("\"{p}\"")).collect::<Vec<_>>().join(" "))
}

/// Start `program` with `args` and do not wait for it: the **one exception** to
/// [`run`] (P13.2). Only for our own executable's `service restart-self` helper,
/// which must outlive this process: [`run`] puts every child in a job object
/// whose close kills it, and the helper's whole job is to start the service
/// again after this process has stopped. Setup's unelevated half uses it too,
/// to start the installed executable's tray icon (P18.1), which outlives Setup.
///
/// `program` must be a full path (no search, no shell). The child gets no
/// window and no console, breaks away from our job object, and inherits no
/// handle. Returns its process id. The daemon's own job ([`contain_children`],
/// P17.18) allows breakaway for this helper only by flag; everything else
/// stays in.
pub fn spawn_detached(program: &Path, args: &[&str]) -> Result<u32> {
    if !program.is_absolute() {
        anyhow::bail!("spawn_detached needs a full path, not {program:?}");
    }
    let line = detached_command_line(program, args)?;
    spawn_detached_os(program, &line)
}

/// What [`contain_children`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Containment {
    Joined,
    AlreadyJoined,
    Unsupported,
}

/// The limits of the daemon's own job (P17.18): every process it starts ends
/// when it ends; a child started with CREATE_BREAKAWAY_FROM_JOB (only
/// [`spawn_detached`]) may leave. Never SILENT_BREAKAWAY_OK: that would let
/// every child leave.
pub const OWN_JOB_LIMITS: u32 = 0x0000_2000 /* KILL_ON_JOB_CLOSE */ | 0x0000_0800 /* BREAKAWAY_OK */;

/// Put this process in a job whose close kills everything in it, and keep
/// the handle for the life of the process (P17.18). Windows closes it when
/// the process ends, however it ends, and then ends every process this one
/// started (the headless browser and its own children, yt-dlp, ffmpeg).
/// The handle is never closed by us: closing it would kill this process too.
/// The per-tool jobs of [`run`] nest inside it (Windows 8+).
pub fn contain_children() -> Result<Containment> {
    #[cfg(windows)]
    {
        static CONTAINED: std::sync::Mutex<bool> = std::sync::Mutex::new(false);
        let mut contained = CONTAINED.lock().unwrap_or_else(|p| p.into_inner());
        if *contained {
            return Ok(Containment::AlreadyJoined);
        }
        win_job::contain_self()?;
        *contained = true;
        Ok(Containment::Joined)
    }
    #[cfg(not(windows))]
    {
        Ok(Containment::Unsupported)
    }
}

#[cfg(windows)]
fn spawn_detached_os(program: &Path, line: &str) -> Result<u32> {
    use windows::core::{PCWSTR, PWSTR};
    use windows::Win32::Foundation::CloseHandle;
    use windows::Win32::System::Threading::{
        CreateProcessW, PROCESS_CREATION_FLAGS, PROCESS_INFORMATION, STARTUPINFOW,
    };
    let wide = |s: &str| s.encode_utf16().chain(std::iter::once(0)).collect::<Vec<u16>>();
    let app = wide(&program.to_string_lossy());
    let mut cmd = wide(line);
    let startup = STARTUPINFOW { cb: std::mem::size_of::<STARTUPINFOW>() as u32, ..Default::default() };
    let mut info = PROCESS_INFORMATION::default();
    // SAFETY: every pointer is to a live, NUL-terminated buffer or struct of this frame;
    // `cmd` is mutable as CreateProcessW requires. No handle is inherited.
    unsafe {
        CreateProcessW(
            PCWSTR(app.as_ptr()),
            PWSTR(cmd.as_mut_ptr()),
            None,
            None,
            false,
            PROCESS_CREATION_FLAGS(DETACHED_FLAGS),
            None,
            PCWSTR::null(),
            &startup,
            &mut info,
        )
        .context("CreateProcessW failed for the detached helper")?;
        let _ = CloseHandle(info.hThread);
        let _ = CloseHandle(info.hProcess);
    }
    Ok(info.dwProcessId)
}

#[cfg(not(windows))]
fn spawn_detached_os(_program: &Path, _line: &str) -> Result<u32> {
    anyhow::bail!("a detached helper is started only on Windows")
}

/// Reads the next `\n`-ended line into `line` (cleared first), keeping at most
/// `cap` bytes of it; the rest of an over-long line is consumed and dropped.
/// Bytes are kept as they are (no UTF-8 check). Returns Ok(false) at EOF when
/// nothing was read. The `\n` is kept when it fits.
///
/// Built on `fill_buf`/`consume`, not `read_until`, which has no cap.
async fn next_line<R: AsyncBufRead + Unpin>(
    r: &mut R,
    line: &mut Vec<u8>,
    cap: usize,
) -> std::io::Result<bool> {
    line.clear();
    let mut got_any = false;
    loop {
        let buf = r.fill_buf().await?;
        if buf.is_empty() {
            return Ok(got_any);
        }
        let newline = buf.iter().position(|&b| b == b'\n');
        let take = newline.map(|i| i + 1).unwrap_or(buf.len());
        let keep = take.min(cap.saturating_sub(line.len()));
        line.extend_from_slice(&buf[..keep]);
        r.consume(take);
        got_any = true;
        if newline.is_some() {
            return Ok(true);
        }
    }
}

/// The total size of the files directly in `dir` (0 when it cannot be read),
/// started on the blocking pool; the caller polls the handle. Each file's own
/// metadata, not the directory entry's: on NTFS the entry of a file still
/// open for writing lags behind.
fn start_folder_sample(dir: std::path::PathBuf) -> tokio::task::JoinHandle<u64> {
    tokio::task::spawn_blocking(move || {
        // Tests stand in for a folder whose listing hangs.
        #[cfg(test)]
        if dir.ends_with(tests::HANGING_FOLDER) {
            std::thread::sleep(tests::HANG_FOR);
        }
        let Ok(entries) = std::fs::read_dir(&dir) else { return 0 };
        entries
            .flatten()
            .filter_map(|e| std::fs::metadata(e.path()).ok())
            .filter(|m| m.is_file())
            .map(|m| m.len())
            .sum()
    })
}

/// Await a pipe-drain task, abandoning it if an orphan is holding the pipe open.
async fn join_bounded(
    task: tokio::task::JoinHandle<String>,
    budget: Duration,
) -> String {
    match tokio::time::timeout(budget, task).await {
        Ok(Ok(text)) => text,
        // Task panicked, or the drain outlived its budget. Losing the stderr
        // tail is acceptable; blocking the pipeline is not.
        Ok(Err(_)) => String::new(),
        Err(_) => String::new(),
    }
}

/// Convenience wrapper for short tools whose stdout is the answer (ffprobe).
pub async fn run_capture<S, I>(program: &Path, args: I, timeout: Duration) -> Result<RunOutcome>
where
    I: IntoIterator<Item = S>,
    S: AsRef<std::ffi::OsStr>,
{
    run(program, args, RunOpts::new(timeout).capture_stdout()).await
}

#[cfg(windows)]
mod win_job {
    //! Minimal Job Object wrapper. Assigning the child to a job whose limit is
    //! `KILL_ON_JOB_CLOSE` means the kernel terminates the child *and every
    //! process it spawns* when our handle drops — including if `omni-ingest`
    //! itself is killed with `taskkill /F`, which is exactly how an operator
    //! stops a stuck daemon.

    use anyhow::{anyhow, Result};
    use windows::Win32::Foundation::{CloseHandle, HANDLE};
    use windows::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, SetInformationJobObject,
        JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JOB_OBJECT_LIMIT_AFFINITY, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
        JobObjectExtendedLimitInformation,
    };
    use windows::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, Thread32First, Thread32Next, TH32CS_SNAPTHREAD, THREADENTRY32,
    };
    use windows::Win32::System::Threading::{
        OpenProcess, OpenThread, ResumeThread, PROCESS_SET_QUOTA, PROCESS_TERMINATE, THREAD_SUSPEND_RESUME,
    };

    pub struct JobHandle(HANDLE);

    impl JobHandle {
        /// A job that kills its processes when the handle closes.
        pub fn assign(pid: u32) -> Result<Self> {
            Self::assign_with(pid, true, None)
        }

        /// The same with a CPU limit (P22.6): the job's processes run only on
        /// the processors in `mask`. `kill_tree` off: no kill on close.
        pub fn assign_limited(pid: u32, kill_tree: bool, mask: u64) -> Result<Self> {
            Self::assign_with(pid, kill_tree, Some(mask))
        }

        fn assign_with(pid: u32, kill_tree: bool, mask: Option<u64>) -> Result<Self> {
            let mut info = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
            if kill_tree {
                info.BasicLimitInformation.LimitFlags |= JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            }
            if let Some(mask) = mask {
                info.BasicLimitInformation.LimitFlags |= JOB_OBJECT_LIMIT_AFFINITY;
                info.BasicLimitInformation.Affinity = usize::try_from(mask)?;
            }
            // SAFETY: `info` lives for the call; the job handle is owned by
            // `job` from its creation, so every early return closes it.
            unsafe {
                let job = JobHandle(CreateJobObjectW(None, None)?);
                SetInformationJobObject(
                    job.0,
                    JobObjectExtendedLimitInformation,
                    &info as *const _ as *const core::ffi::c_void,
                    std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
                )
                .map_err(|e| anyhow!("SetInformationJobObject failed: {e}"))?;

                let process = OpenProcess(PROCESS_SET_QUOTA | PROCESS_TERMINATE, false, pid)
                    .map_err(|e| anyhow!("OpenProcess({pid}) failed: {e}"))?;
                let assigned = AssignProcessToJobObject(job.0, process);
                let _ = CloseHandle(process);
                assigned.map_err(|e| anyhow!("AssignProcessToJobObject failed: {e}"))?;
                Ok(job)
            }
        }
    }

    /// Let a process created suspended run (P22.6). The standard library does
    /// not hand out the main thread, so it is found by the process id; a
    /// process that has not run yet has that one thread.
    pub fn resume(pid: u32) -> Result<()> {
        #[cfg(test)]
        if super::tests::REFUSE_RESUME.with(|r| r.get()) {
            return Err(anyhow!("resume refused (test)"));
        }
        // SAFETY: `entry` lives for every call and says its size; each handle
        // opened here is closed here.
        unsafe {
            let threads = CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0)
                .map_err(|e| anyhow!("CreateToolhelp32Snapshot failed: {e}"))?;
            let mut entry = THREADENTRY32 { dwSize: std::mem::size_of::<THREADENTRY32>() as u32, ..Default::default() };
            let mut result = Err(anyhow!("process {pid} has no thread to resume"));
            let mut more = Thread32First(threads, &mut entry).is_ok();
            while more {
                if entry.th32OwnerProcessID == pid {
                    result = OpenThread(THREAD_SUSPEND_RESUME, false, entry.th32ThreadID)
                        .map_err(|e| anyhow!("OpenThread failed: {e}"))
                        .and_then(|thread| {
                            let before = ResumeThread(thread);
                            let failed = windows::core::Error::from_win32();
                            let _ = CloseHandle(thread);
                            if before == u32::MAX { Err(anyhow!("ResumeThread failed: {failed}")) } else { Ok(()) }
                        });
                    if result.is_err() {
                        break;
                    }
                }
                more = Thread32Next(threads, &mut entry).is_ok();
            }
            let _ = CloseHandle(threads);
            result
        }
    }

    impl Drop for JobHandle {
        fn drop(&mut self) {
            unsafe {
                // Closing the last handle terminates every process in the job.
                let _ = CloseHandle(self.0);
            }
        }
    }

    // The handle is only ever closed on drop; sharing it across the await points
    // of a single run is sound.
    unsafe impl Send for JobHandle {}
    unsafe impl Sync for JobHandle {}

    /// Put this process in a new job with [`super::OWN_JOB_LIMITS`] (P17.18).
    /// On success the job handle is leaked on purpose: closing it would end
    /// this process and everything it started. Windows closes it when the
    /// process ends.
    pub fn contain_self() -> Result<()> {
        use windows::Win32::System::JobObjects::JOB_OBJECT_LIMIT;
        use windows::Win32::System::Threading::GetCurrentProcess;
        // SAFETY: `info` lives for the call; the job handle is ours and is
        // closed on every error path; GetCurrentProcess is a pseudo-handle
        // that needs no close.
        unsafe {
            let job = CreateJobObjectW(None, None).map_err(|e| anyhow!("CreateJobObjectW failed: {e}"))?;
            let mut info = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
            info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT(super::OWN_JOB_LIMITS);
            if let Err(e) = SetInformationJobObject(
                job,
                JobObjectExtendedLimitInformation,
                &info as *const _ as *const core::ffi::c_void,
                std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            ) {
                let _ = CloseHandle(job);
                return Err(anyhow!("SetInformationJobObject failed: {e}"));
            }
            if let Err(e) = AssignProcessToJobObject(job, GetCurrentProcess()) {
                let _ = CloseHandle(job);
                return Err(anyhow!("AssignProcessToJobObject(self) failed: {e}"));
            }
            // Leaked on purpose: never closed while this process lives.
            let _ = job;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// P13.2: the detached helper's line is the program and its arguments, each
    /// quoted; a quote, a control character or an empty part is refused, and so
    /// is a program given without a full path. Nothing is started here.
    #[test]
    fn the_detached_helper_gets_a_quoted_line_and_nothing_can_be_smuggled_in() {
        let exe = Path::new(r"C:\Program Files\OmniIngest\omni-ingest.exe");
        assert_eq!(
            detached_command_line(exe, &["service", "restart-self"]).unwrap(),
            r#""C:\Program Files\OmniIngest\omni-ingest.exe" "service" "restart-self""#
        );
        for bad in ["a\" & calc", "line\nbreak", ""] {
            assert!(detached_command_line(exe, &["service", bad]).is_err(), "{bad:?}");
        }
        assert!(spawn_detached(Path::new("omni-ingest.exe"), &["service", "restart-self"]).is_err(), "no search of PATH");
        assert_eq!(DETACHED_FLAGS & 0x0800_0000, 0x0800_0000, "no window");
        assert_eq!(DETACHED_FLAGS & 0x0000_0008, 0x0000_0008, "no console");
        assert_eq!(DETACHED_FLAGS & 0x0100_0000, 0x0100_0000, "out of our job object");
    }

    /// P17.18: the daemon's own job kills on close and lets a child leave only
    /// when it asks by flag (the restart helper), never silently.
    #[test]
    fn the_own_job_lets_only_flagged_children_leave() {
        assert_ne!(OWN_JOB_LIMITS & 0x2000, 0, "KILL_ON_JOB_CLOSE");
        assert_ne!(OWN_JOB_LIMITS & 0x0800, 0, "BREAKAWAY_OK, for the restart helper");
        assert_eq!(OWN_JOB_LIMITS & 0x1000, 0, "never SILENT_BREAKAWAY_OK");
        assert_ne!(DETACHED_FLAGS & 0x0100_0000, 0, "the helper asks to break away");
    }

    fn shell() -> &'static Path {
        // `cmd` on Windows, `sh` elsewhere; the tests below only use constructs
        // available in both via distinct argument sets.
        if cfg!(windows) {
            Path::new("cmd")
        } else {
            Path::new("sh")
        }
    }

    fn echo_args(text: &str) -> Vec<String> {
        if cfg!(windows) {
            vec!["/c".into(), format!("echo {text}")]
        } else {
            vec!["-c".into(), format!("echo {text}")]
        }
    }

    fn sleep_args(secs: u32) -> Vec<String> {
        if cfg!(windows) {
            // `ping -n N+1 127.0.0.1` sleeps ~N seconds without needing timeout.exe,
            // which refuses to run with redirected stdin.
            vec!["/c".into(), format!("ping -n {} 127.0.0.1 > nul", secs + 1)]
        } else {
            vec!["-c".into(), format!("sleep {secs}")]
        }
    }

    /// P11.8: a long Greek stderr tail whose cut point falls inside a
    /// character panicked here, inside the job run.
    #[test]
    fn a_long_greek_stderr_tail_is_cut_at_a_character_boundary() {
        // 1 + 999 × 2 + 1 = 2000 bytes; every 'α' starts at an odd byte, so
        // byte 800 (= len - 1200) is the middle of one.
        let tail = format!("x{}!", "α".repeat(999));
        assert_eq!(tail.len(), 2000);
        assert!(!tail.is_char_boundary(tail.len() - 1200));
        let cut = trim_for_message(&tail);
        assert!(cut.starts_with('…'), "{cut}");
        assert!(cut.ends_with("ααα!"), "{cut}");
        assert!(cut.len() <= "…".len() + 1200, "{} bytes", cut.len());
        // A tail that is short enough, or ASCII, is unchanged in behaviour.
        assert_eq!(trim_for_message("  short  "), "short");
        let ascii = "y".repeat(2000);
        assert_eq!(trim_for_message(&ascii), format!("…{}", &ascii[800..]));
    }

    #[test]
    fn below_normal_priority_composes_the_creation_flags() {
        assert_eq!(creation_flags(false), 0x0800_0000);
        assert_eq!(creation_flags(true), 0x0800_4000);
        assert!(RunOpts::new(Duration::from_secs(1)).below_normal_priority().below_normal);
    }

    #[tokio::test]
    async fn captures_stdout_and_reports_success() {
        let out = run(
            shell(),
            echo_args("hello-omni"),
            RunOpts::new(Duration::from_secs(30)).capture_stdout(),
        )
        .await
        .unwrap();
        assert!(out.success, "stderr: {}", out.stderr_tail);
        assert!(out.stdout.contains("hello-omni"), "stdout was {:?}", out.stdout);
        assert!(!out.timed_out);
    }

    #[tokio::test]
    async fn non_zero_exit_is_not_success_and_keeps_stderr() {
        let args: Vec<String> = if cfg!(windows) {
            vec!["/c".into(), "echo boom 1>&2 & exit /b 3".into()]
        } else {
            vec!["-c".into(), "echo boom >&2; exit 3".into()]
        };
        let out = run(shell(), args, RunOpts::new(Duration::from_secs(30)))
            .await
            .unwrap();
        assert!(!out.success);
        assert_eq!(out.exit_code, Some(3));
        assert!(out.stderr_tail.contains("boom"), "tail was {:?}", out.stderr_tail);
        // The error message must carry the tail so the MCR drawer can show it.
        let err = out.ok_or_err("testtool").unwrap_err().to_string();
        assert!(err.contains("boom"), "error was {err}");
    }

    #[tokio::test]
    async fn slow_process_is_killed_at_the_timeout() {
        let started = Instant::now();
        let out = run(
            shell(),
            sleep_args(30),
            RunOpts::new(Duration::from_millis(1500)),
        )
        .await
        .unwrap();
        assert!(out.timed_out, "expected a timeout, got {out:?}");
        assert!(!out.stalled, "a wall-clock timeout is not a stall");
        assert!(!out.success);
        // Must return promptly rather than waiting out the full 30 s.
        assert!(
            started.elapsed() < Duration::from_secs(15),
            "runner blocked for {:?}",
            started.elapsed()
        );
    }

    #[tokio::test]
    async fn cancellation_token_stops_the_run() {
        let token = CancellationToken::new();
        let t = token.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(400)).await;
            t.cancel();
        });
        let out = run(
            shell(),
            sleep_args(30),
            RunOpts::new(Duration::from_secs(60)).with_cancel(token),
        )
        .await
        .unwrap();
        assert!(out.cancelled, "expected cancellation, got {out:?}");
        assert!(!out.success);
        assert!(!out.timed_out);
    }

    #[tokio::test]
    async fn stdout_lines_callback_sees_every_line() {
        use std::sync::{Arc, Mutex};
        let seen = Arc::new(Mutex::new(Vec::new()));
        let sink = seen.clone();
        let args: Vec<String> = if cfg!(windows) {
            vec!["/c".into(), "echo one& echo two& echo three".into()]
        } else {
            vec!["-c".into(), "printf 'one\\ntwo\\nthree\\n'".into()]
        };
        let out = run(
            shell(),
            args,
            RunOpts::new(Duration::from_secs(30)).on_stdout_line(move |l| {
                sink.lock().unwrap().push(l.trim().to_string());
            }),
        )
        .await
        .unwrap();
        assert!(out.success);
        let lines = seen.lock().unwrap().clone();
        assert_eq!(lines, vec!["one", "two", "three"], "got {lines:?}");
    }

    /// Writes `bytes` to `bytes.bin` in a fresh folder and returns the folder
    /// and the shell arguments that print it to stderr (`to_stderr`) or
    /// stdout, then exit with `code`. No quotes: Rust's quoting is not cmd's.
    fn type_bytes_args(bytes: &[u8], to_stderr: bool, code: i32) -> (tempfile::TempDir, Vec<String>) {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("bytes.bin"), bytes).unwrap();
        let args: Vec<String> = if cfg!(windows) {
            let redirect = if to_stderr { " 1>&2" } else { "" };
            vec!["/c".into(), format!("type bytes.bin{redirect} & exit /b {code}")]
        } else {
            let redirect = if to_stderr { " >&2" } else { "" };
            vec!["-c".into(), format!("cat bytes.bin{redirect}; exit {code}")]
        };
        (dir, args)
    }

    /// P18.9: a variable named in `without_env` does not reach the child; the
    /// same run without it does (`NO_PROXY` must not reach a proxied tool).
    #[tokio::test]
    async fn a_removed_variable_does_not_reach_the_child() {
        const NAME: &str = "OMNI_P18_9_ENV_PROBE";
        std::env::set_var(NAME, "inherited");
        let args: Vec<String> = if cfg!(windows) {
            vec!["/c".into(), format!("echo [%{NAME}%]")]
        } else {
            vec!["-c".into(), format!("echo [${NAME}]")]
        };
        let kept = run(shell(), &args, RunOpts::new(Duration::from_secs(30)).capture_stdout()).await.unwrap();
        assert!(kept.stdout.contains("[inherited]"), "{:?}", kept.stdout);
        let removed = run(shell(), &args, RunOpts::new(Duration::from_secs(30)).capture_stdout().without_env(&[NAME])).await.unwrap();
        assert!(!removed.stdout.contains("inherited"), "{:?}", removed.stdout);
    }

    /// P17.13: a stderr line that is not UTF-8 (a cp1253 tag from ffmpeg)
    /// ended the drain, closed the pipe and lost every later line.
    #[tokio::test]
    async fn a_line_that_is_not_utf8_does_not_end_the_stderr_tail() {
        let (dir, args) = type_bytes_args(b"\xC1\xE8\nboom\n", true, 3);
        let out = run(shell(), args, RunOpts::new(Duration::from_secs(30)).with_current_dir(dir.path()))
            .await
            .unwrap();
        assert_eq!(out.exit_code, Some(3));
        assert!(out.stderr_tail.contains("boom"), "tail was {:?}", out.stderr_tail);
        assert!(out.stderr_tail.contains('\u{FFFD}'), "tail was {:?}", out.stderr_tail);
        let err = out.ok_or_err("t").unwrap_err().to_string();
        assert!(err.contains("boom"), "error was {err}");
    }

    /// P17.13: the same on stdout, for both the `Lines` and `Capture` modes.
    #[tokio::test]
    async fn a_line_that_is_not_utf8_does_not_end_the_stdout_lines() {
        use std::sync::{Arc, Mutex};
        let (dir, args) = type_bytes_args(b"\xC1\xE8\nboom\n", false, 0);
        let seen = Arc::new(Mutex::new(Vec::<String>::new()));
        let sink = seen.clone();
        let out = run(
            shell(),
            args.clone(),
            RunOpts::new(Duration::from_secs(30))
                .with_current_dir(dir.path())
                .on_stdout_line(move |l| sink.lock().unwrap().push(l.to_string())),
        )
        .await
        .unwrap();
        assert!(out.success, "stderr: {}", out.stderr_tail);
        let lines = seen.lock().unwrap().clone();
        assert_eq!(lines.len(), 2, "got {lines:?}");
        assert!(lines[0].contains('\u{FFFD}'), "got {lines:?}");
        assert_eq!(lines[1], "boom", "got {lines:?}");

        let out = run(
            shell(),
            args,
            RunOpts::new(Duration::from_secs(30)).with_current_dir(dir.path()).capture_stdout(),
        )
        .await
        .unwrap();
        assert!(out.stdout.contains("boom"), "stdout was {:?}", out.stdout);
    }

    /// P17.13: a line longer than `LINE_CAP` is cut at the cap, its rest is
    /// dropped, and the next line still arrives whole.
    #[tokio::test]
    async fn an_over_long_line_is_cut_at_the_cap_and_the_next_line_arrives() {
        let mut data = vec![b'a'; 1 << 20];
        data.extend_from_slice(b"\nnext\n");
        data.extend_from_slice(b"last");
        let mut reader = BufReader::with_capacity(8192, &data[..]);
        let mut line = Vec::new();
        assert!(next_line(&mut reader, &mut line, LINE_CAP).await.unwrap());
        assert_eq!(line.len(), LINE_CAP);
        assert!(line.capacity() <= 2 * LINE_CAP, "capacity {}", line.capacity());
        assert!(next_line(&mut reader, &mut line, LINE_CAP).await.unwrap());
        assert_eq!(line, b"next\n");
        assert!(next_line(&mut reader, &mut line, LINE_CAP).await.unwrap());
        assert_eq!(line, b"last");
        assert!(!next_line(&mut reader, &mut line, LINE_CAP).await.unwrap());
    }

    /// P17.13: a stderr with no newline at all (ffmpeg's `\r` stats) keeps
    /// only the last `stderr_tail_bytes` bytes.
    #[tokio::test]
    async fn a_stderr_with_no_newline_keeps_only_the_tail() {
        let mut bytes = vec![b'x'; 1 << 20];
        bytes.extend_from_slice(b"boom");
        let (dir, args) = type_bytes_args(&bytes, true, 3);
        let out = run(shell(), args, RunOpts::new(Duration::from_secs(30)).with_current_dir(dir.path()))
            .await
            .unwrap();
        assert!(out.stderr_tail.len() <= DEFAULT_STDERR_TAIL_BYTES, "{} bytes", out.stderr_tail.len());
        assert!(out.stderr_tail.ends_with("boom"), "tail ends {:?}", &out.stderr_tail[out.stderr_tail.len().saturating_sub(20)..]);
    }

    /// Prints `tick` eight times, a second apart, to stdout or (`to_stderr`) stderr.
    fn ticking_args(to_stderr: bool) -> Vec<String> {
        if cfg!(windows) {
            let redirect = if to_stderr { " 1>&2" } else { "" };
            vec!["/c".into(), format!("for /l %i in (1,1,8) do @(echo tick{redirect}& ping -n 2 127.0.0.1 >nul)")]
        } else {
            let redirect = if to_stderr { " >&2" } else { "" };
            vec!["-c".into(), format!("for i in 1 2 3 4 5 6 7 8; do echo tick{redirect}; sleep 1; done")]
        }
    }

    /// P17.14: a child that keeps printing runs past its idle limit.
    #[tokio::test]
    async fn a_child_that_keeps_printing_is_not_stalled() {
        use std::sync::atomic::AtomicUsize;
        let lines = Arc::new(AtomicUsize::new(0));
        let counter = lines.clone();
        let out = run(
            shell(),
            ticking_args(false),
            RunOpts::new(Duration::from_secs(30))
                .with_idle_timeout(Duration::from_secs(3))
                .on_stdout_line(move |_| {
                    counter.fetch_add(1, Ordering::Relaxed);
                }),
        )
        .await
        .unwrap();
        assert!(out.success, "got {out:?}");
        assert!(!out.stalled && !out.timed_out, "got {out:?}");
        assert!(out.elapsed >= Duration::from_secs(6), "took {:?}", out.elapsed);
        let n = lines.load(Ordering::Relaxed);
        assert!(n >= 7, "{n} lines");
    }

    /// P17.14: a line on stderr resets the idle limit as well.
    #[tokio::test]
    async fn stderr_lines_also_count_as_activity() {
        let out = run(
            shell(),
            ticking_args(true),
            RunOpts::new(Duration::from_secs(30)).with_idle_timeout(Duration::from_secs(3)),
        )
        .await
        .unwrap();
        assert!(out.success, "got {out:?}");
        assert!(!out.stalled && !out.timed_out, "got {out:?}");
        assert!(out.stderr_tail.contains("tick"), "tail was {:?}", out.stderr_tail);
    }

    /// P17.14: a child that prints nothing is killed at the idle limit, and
    /// reads as timed out too.
    #[tokio::test]
    async fn a_silent_child_is_killed_at_the_idle_limit() {
        let started = Instant::now();
        let out = tokio::time::timeout(
            Duration::from_secs(20),
            run(
                shell(),
                sleep_args(30),
                RunOpts::new(Duration::from_secs(60)).with_idle_timeout(Duration::from_secs(2)),
            ),
        )
        .await
        .expect("the idle limit must fire long before the 60 s wall clock")
        .unwrap();
        assert!(out.timed_out && out.stalled && !out.success, "got {out:?}");
        let took = started.elapsed();
        assert!(took >= Duration::from_secs(2) && took < Duration::from_secs(10), "took {took:?}");
        let err = out.ok_or_err("t").unwrap_err().to_string();
        assert!(err.contains("stopped producing output"), "error was {err}");
    }

    /// A silent child in `dir` that appends to `grow.bin` once a second,
    /// `writes` times, then sleeps `then_secs` with the file unchanged.
    fn growing_args(writes: u32, then_secs: u32) -> Vec<String> {
        if cfg!(windows) {
            vec![
                "/c".into(),
                format!("(for /l %i in (1,1,{writes}) do @(echo x>>grow.bin& ping -n 2 127.0.0.1 >nul))& ping -n {} 127.0.0.1 >nul", then_secs + 1),
            ]
        } else {
            vec!["-c".into(), format!("for i in $(seq {writes}); do echo x >> grow.bin; sleep 1; done; sleep {then_secs}")]
        }
    }

    /// P17.14 review: yt-dlp on its ffmpeg route prints nothing until the
    /// end. A silent child whose file in the activity folder keeps growing
    /// runs past the idle limit.
    #[tokio::test]
    async fn a_silent_child_whose_file_grows_is_not_stalled() {
        let dir = tempfile::tempdir().unwrap();
        let out = run(
            shell(),
            growing_args(8, 0),
            RunOpts::new(Duration::from_secs(30))
                .with_current_dir(dir.path())
                .with_idle_timeout(Duration::from_secs(3))
                .with_activity_dir(dir.path()),
        )
        .await
        .unwrap();
        assert!(out.success && !out.stalled && !out.timed_out, "got {out:?}");
        assert!(out.elapsed >= Duration::from_secs(6), "took {:?}", out.elapsed);
    }

    /// P17.14 review: once the file stops growing, the idle limit still fires.
    #[tokio::test]
    async fn a_silent_child_whose_file_stops_growing_is_stalled() {
        let dir = tempfile::tempdir().unwrap();
        let started = Instant::now();
        let out = tokio::time::timeout(
            Duration::from_secs(20),
            run(
                shell(),
                growing_args(2, 30),
                RunOpts::new(Duration::from_secs(60))
                    .with_current_dir(dir.path())
                    .with_idle_timeout(Duration::from_secs(3))
                    .with_activity_dir(dir.path()),
            ),
        )
        .await
        .expect("the idle limit must fire once the file stops growing")
        .unwrap();
        assert!(out.timed_out && out.stalled && !out.success, "got {out:?}");
        assert!(started.elapsed() < Duration::from_secs(12), "took {:?}", started.elapsed());
    }

    /// A folder name whose size sample blocks for [`HANG_FOR`] (see `start_folder_sample`).
    pub(super) const HANGING_FOLDER: &str = "omni-hanging-folder-sample";
    pub(super) const HANG_FOR: Duration = Duration::from_secs(8);

    /// P17.14 review: a size sample that hangs (a UNC temp, an antivirus
    /// scan) must not keep the run from seeing its wall clock or the child's
    /// exit. With the sample awaited inline, the run waited out the hang.
    #[tokio::test]
    async fn a_hanging_folder_sample_does_not_hold_the_run() {
        let dir = tempfile::tempdir().unwrap();
        let hanging = dir.path().join(HANGING_FOLDER);
        let opts = || RunOpts::new(Duration::from_millis(1500)).with_idle_timeout(Duration::from_secs(10)).with_activity_dir(&hanging);

        let started = Instant::now();
        let out = tokio::time::timeout(Duration::from_secs(30), run(shell(), sleep_args(30), opts()))
            .await
            .expect("the run must end")
            .unwrap();
        assert!(out.timed_out && !out.stalled && !out.success, "got {out:?}");
        assert!(started.elapsed() < Duration::from_secs(5), "the wall clock waited for the sample: {:?}", started.elapsed());

        let started = Instant::now();
        let out = tokio::time::timeout(Duration::from_secs(30), run(shell(), echo_args("done"), opts()))
            .await
            .expect("the run must end")
            .unwrap();
        assert!(out.success, "got {out:?}");
        assert!(started.elapsed() < Duration::from_secs(5), "the exit waited for the sample: {:?}", started.elapsed());
    }

    /// P17.14: without an idle limit a silent child is left alone, as for
    /// every caller that does not ask for one.
    #[tokio::test]
    async fn no_idle_limit_means_no_idle_kill() {
        let out = run(shell(), sleep_args(3), RunOpts::new(Duration::from_secs(30))).await.unwrap();
        assert!(out.success, "got {out:?}");
        assert!(!out.stalled && !out.timed_out, "got {out:?}");
    }

    #[tokio::test]
    async fn missing_program_is_an_error_not_a_panic() {
        let err = run(
            Path::new("omni-definitely-not-a-real-tool"),
            Vec::<String>::new(),
            RunOpts::new(Duration::from_secs(5)),
        )
        .await;
        assert!(err.is_err());
    }

    /// P22.6: the share of the processors: rounded up, at least one, the
    /// highest numbered; everything (and a PC no mask can name) is no limit.
    #[test]
    fn a_cpu_share_takes_the_highest_processors_and_everything_is_no_limit() {
        assert_eq!(cpu_share(16, 75), (12, Some(0xFFF0)));
        assert_eq!(cpu_share(16, 50), (8, Some(0xFF00)));
        assert_eq!(cpu_share(24, 25), (6, Some(0xFC_0000)));
        assert_eq!(cpu_share(6, 25), (2, Some(0b11_0000)), "1.5 is rounded up");
        assert_eq!(cpu_share(2, 25), (1, Some(0b10)));
        assert_eq!(cpu_share(64, 50), (32, Some(0xFFFF_FFFF_0000_0000)));
        assert_eq!(cpu_share(16, 100), (16, None));
        assert_eq!(cpu_share(1, 25), (1, None), "one processor cannot be shared");
        assert_eq!(cpu_share(2, 75), (2, None), "1.5 rounds up to all of them");
        assert_eq!(cpu_share(96, 50), (96, None), "more than one mask can name");
        assert_eq!(cpu_affinity_for(100), None);
        assert!(logical_processors() >= 1);
    }

    #[cfg(windows)]
    thread_local! {
        /// Makes `win_job::resume` fail on this thread.
        pub(super) static REFUSE_RESUME: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    }

    /// Not a check of its own: the tests below start this test binary with
    /// only this test, as a child that says which processors it sees.
    #[cfg(windows)]
    #[test]
    fn affinity_probe() {
        use windows::Win32::System::Threading::{GetCurrentProcess, GetProcessAffinityMask};
        let (mut own, mut system) = (0usize, 0usize);
        unsafe { GetProcessAffinityMask(GetCurrentProcess(), &mut own, &mut system).unwrap() };
        println!("own-mask={own:x};");
    }

    /// The affinity mask a child started with `mask` sees.
    #[cfg(windows)]
    async fn mask_seen(mask: Option<u64>) -> u64 {
        let me = std::env::current_exe().unwrap();
        let out = run(
            &me,
            ["--exact", "process::tests::affinity_probe", "--nocapture"],
            RunOpts::new(Duration::from_secs(60)).capture_stdout().with_cpu_affinity(mask),
        )
        .await
        .unwrap();
        assert!(out.success, "{out:?}");
        let hex = out.stdout.split("own-mask=").nth(1).and_then(|s| s.split(';').next()).unwrap_or_else(|| panic!("{:?}", out.stdout));
        u64::from_str_radix(hex, 16).unwrap()
    }

    /// P22.6: the child sees the limit from its first instruction, and two
    /// children keep their own: a new share does not reach a running tool.
    #[cfg(windows)]
    #[tokio::test]
    async fn a_child_with_a_cpu_limit_sees_only_those_processors() {
        let logical = logical_processors();
        if !(2..=64).contains(&logical) {
            eprintln!("WARNING: skipping the CPU limit test -- {logical} logical processors");
            return;
        }
        let (n, half) = cpu_share(logical, 50);
        let half = half.expect("half of two or more processors is a limit");
        let (_, quarter) = cpu_share(logical, 25);
        let (a, b, free) = tokio::join!(mask_seen(Some(half)), mask_seen(quarter), mask_seen(None));
        assert_eq!(a, half);
        assert_eq!(a.count_ones() as usize, n);
        assert_eq!(Some(b), quarter);
        assert_eq!(free.count_ones() as usize, logical, "no limit asked, none set");
    }

    /// A limit Windows refuses (processors this PC does not have), and a
    /// child that cannot be resumed: the suspended child is killed and the
    /// tool runs without the limit.
    #[cfg(windows)]
    #[tokio::test]
    async fn a_limit_that_cannot_be_set_runs_the_tool_without_it() {
        let logical = logical_processors();
        if logical >= 64 {
            eprintln!("WARNING: skipping the refused limit -- {logical} logical processors");
            return;
        }
        assert_eq!(mask_seen(Some(1 << 63)).await.count_ones() as usize, logical);

        REFUSE_RESUME.with(|r| r.set(true));
        let started = Instant::now();
        let out = run(shell(), echo_args("ran"), RunOpts::new(Duration::from_secs(20)).capture_stdout().with_cpu_affinity(Some(1))).await;
        REFUSE_RESUME.with(|r| r.set(false));
        let out = out.unwrap();
        assert!(out.success && out.stdout.contains("ran"), "{out:?}");
        assert!(started.elapsed() < Duration::from_secs(15), "a suspended child was waited for");
    }

    /// The `where.exe` processes this test binary started that still exist.
    #[cfg(windows)]
    fn own_children() -> std::collections::BTreeSet<u32> {
        use windows::Win32::Foundation::CloseHandle;
        use windows::Win32::System::Diagnostics::ToolHelp::{
            CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W, TH32CS_SNAPPROCESS,
        };
        let mut found = std::collections::BTreeSet::new();
        unsafe {
            let snap = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0).unwrap();
            let mut e = PROCESSENTRY32W { dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32, ..Default::default() };
            let mut more = Process32FirstW(snap, &mut e).is_ok();
            while more {
                let name = String::from_utf16_lossy(&e.szExeFile);
                if e.th32ParentProcessID == std::process::id() && name.starts_with("where.exe") {
                    found.insert(e.th32ProcessID);
                }
                more = Process32NextW(snap, &mut e).is_ok();
            }
            let _ = CloseHandle(snap);
        }
        found
    }

    /// No child stays suspended: after a refused limit, a refused resume and
    /// a run given up half way, no process is left. `where.exe` is used by no
    /// other test, so the count is this test's own.
    #[cfg(windows)]
    #[tokio::test]
    async fn no_suspended_child_is_left_behind() {
        let tool = crate::paths::system_tool("where.exe").unwrap();
        let opts = |mask| RunOpts::new(Duration::from_secs(20)).with_cpu_affinity(Some(mask));
        if logical_processors() < 64 {
            assert!(run(&tool, ["cmd.exe"], opts(1 << 63)).await.unwrap().success);
        }
        REFUSE_RESUME.with(|r| r.set(true));
        let refused = run(&tool, ["cmd.exe"], opts(1)).await;
        REFUSE_RESUME.with(|r| r.set(false));
        assert!(refused.unwrap().success);
        // Dropped before it ends (a caller that went away).
        let _ = tokio::time::timeout(Duration::from_millis(1), run(&tool, ["cmd.exe"], opts(1))).await;
        for _ in 0..50 {
            if own_children().is_empty() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        panic!("left behind: {:?}", own_children());
    }

    /// The timeout and the cancel still end the whole tree when the child
    /// started suspended with a limit.
    #[cfg(windows)]
    #[tokio::test]
    async fn a_child_with_a_cpu_limit_is_killed_at_the_timeout_and_on_cancel() {
        let started = Instant::now();
        let out = run(shell(), sleep_args(30), RunOpts::new(Duration::from_millis(1500)).with_cpu_affinity(Some(1))).await.unwrap();
        assert!(out.timed_out && !out.success, "{out:?}");

        let token = CancellationToken::new();
        let t = token.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(400)).await;
            t.cancel();
        });
        let out = run(shell(), sleep_args(30), RunOpts::new(Duration::from_secs(60)).with_cancel(token).with_cpu_affinity(Some(1))).await.unwrap();
        assert!(out.cancelled && !out.success, "{out:?}");
        // The drains end when the grandchild (ping) is gone too.
        assert!(started.elapsed() < Duration::from_secs(12), "took {:?}", started.elapsed());
    }
}
