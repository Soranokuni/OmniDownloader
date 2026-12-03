//! Log initialisation, rotation and secret redaction (plan P6.1, defect W-11).
//!
//! Logs went to stdout and nowhere else. Under the Windows service there *is*
//! no stdout — the SCM discards it — so the moment the daemon ran the way it is
//! meant to run in the newsroom, every diagnostic it produced was thrown away.
//! The first question after any incident ("what did it say at the time?") had
//! no answer at all.
//!
//! Three things happen here:
//!
//! 1. **Files.** A daily-rotated `logs/omni-ingest.log`, kept for a bounded
//!    number of days so an unattended machine cannot fill its own disk with
//!    diagnostics and stop ingesting.
//! 2. **Redaction.** Every byte written is scanned for known secret values
//!    first. External tools quote their arguments back — yt-dlp echoes cookies,
//!    an IMAP library can log a failed `LOGIN` line verbatim — and a log file
//!    is exactly the thing that gets mailed to support.
//! 3. **Console, only when a human is watching.** `run` writes to the terminal
//!    as well; `run-service` does not, because nothing would read it.

use std::io::Write;
use std::path::Path;
use std::sync::{Arc, RwLock};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use tracing_appender::non_blocking::WorkerGuard;
use tracing_subscriber::fmt::MakeWriter;
use tracing_subscriber::prelude::*;
use tracing_subscriber::EnvFilter;

/// Logging configuration (`log` in config.json).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LogConfig {
    /// `tracing` filter directives, e.g. `info,omni_browser=debug`.
    #[serde(default = "default_log_filter")]
    pub filter: String,

    /// Emit JSON lines instead of human-readable text.
    ///
    /// Off by default: the reader is usually an MCR engineer with Notepad, not
    /// a log pipeline.
    #[serde(default)]
    pub json: bool,

    /// How many daily files to keep.
    #[serde(default = "default_log_retention_days")]
    pub retention_days: usize,

    /// The old daily files together are kept under this many MB by the nightly
    /// retention (oldest first, never the newest); 0 switches the cap off.
    #[serde(default = "default_log_max_total_mb")]
    pub max_total_mb: u64,
}

fn default_log_max_total_mb() -> u64 {
    2048
}

fn default_log_filter() -> String {
    // chromiumoxide is extremely chatty at info and drowns everything else.
    "info,chromiumoxide=off".to_string()
}

fn default_log_retention_days() -> usize {
    30
}

impl Default for LogConfig {
    fn default() -> Self {
        Self {
            filter: default_log_filter(),
            json: false,
            retention_days: default_log_retention_days(),
            max_total_mb: default_log_max_total_mb(),
        }
    }
}

/// The daily files are `omni-ingest.YYYY-MM-DD.log` (the appender's prefix and suffix).
pub const LOG_PREFIX: &str = "omni-ingest.";
pub const LOG_SUFFIX: &str = ".log";

/// What [`trim_logs`] did.
#[derive(Debug, Default, PartialEq)]
pub struct Trimmed {
    /// The removed files' names, oldest first.
    pub removed: Vec<String>,
    /// Bytes the removed files held.
    pub freed: u64,
    /// Bytes the dated files still hold.
    pub left: u64,
    /// `"{name}: {error}"` for each file that could not be removed.
    pub failed: Vec<String>,
}

/// Keep the dated daily logs in `dir` under `max_total_bytes` (P17.25): the
/// oldest go first, the newest (the file being written) never. Only names of
/// the form `omni-ingest.YYYY-MM-DD.log` are counted or touched. `0` is off.
/// The newest by date, not by the local date: the appender dates in UTC.
pub fn trim_logs(dir: &Path, max_total_bytes: u64) -> std::io::Result<Trimmed> {
    if max_total_bytes == 0 {
        return Ok(Trimmed::default());
    }
    let entries = match std::fs::read_dir(dir) {
        Ok(e) => e,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Trimmed::default()),
        Err(e) => return Err(e),
    };
    let mut files: Vec<(chrono::NaiveDate, String, u64)> = Vec::new();
    for entry in entries {
        let entry = entry?;
        let Ok(name) = entry.file_name().into_string() else { continue };
        let Some(date) = name
            .strip_prefix(LOG_PREFIX)
            .and_then(|r| r.strip_suffix(LOG_SUFFIX))
            .and_then(|d| chrono::NaiveDate::parse_from_str(d, "%Y-%m-%d").ok())
        else {
            continue;
        };
        let meta = entry.metadata()?;
        if !meta.is_file() {
            continue;
        }
        files.push((date, name, meta.len()));
    }
    files.sort_by(|a, b| a.0.cmp(&b.0));
    let mut out = Trimmed::default();
    let mut total: u64 = files.iter().map(|f| f.2).sum();
    // The newest is the file being written: never removed.
    let older = files.len().saturating_sub(1);
    for (_, name, len) in &files[..older] {
        if total <= max_total_bytes {
            break;
        }
        match std::fs::remove_file(dir.join(name)) {
            Ok(()) => {
                out.removed.push(name.clone());
                out.freed += len;
                total -= len;
            }
            Err(e) => out.failed.push(format!("{name}: {e}")),
        }
    }
    out.left = total;
    Ok(out)
}

/// The start-up warning when `RUST_LOG` replaces the configured filter
/// (P17.25). `None` when it is unset, blank or does not parse: the configured
/// filter applies then.
pub fn env_filter_note(env: Option<&str>, configured: &str) -> Option<String> {
    let env = env?;
    if env.trim().is_empty() || EnvFilter::try_new(env).is_err() {
        return None;
    }
    Some(format!(
        "RUST_LOG is set to `{env}`: it replaces the configured log filter `{configured}` (chromiumoxide=off included) until it is removed from the service's environment"
    ))
}

/// Values that must never appear in a log line.
///
/// Shared and swappable, because secrets are set while the daemon runs: an
/// admin who changes the mailbox password through the panel must not have the
/// new one start appearing in the log until the next restart.
#[derive(Debug, Clone, Default)]
pub struct Redactions {
    values: Arc<RwLock<Vec<String>>>,
    /// Values a running job added for itself (P11.15a4: a file-locker share's
    /// keys), oldest first, each with how many runs hold it. Removed when the
    /// run's [`TemporaryRedaction`] drops; past [`TEMPORARY_CAP`] the oldest go,
    /// never a value of `values` (start-up secrets, cookie values).
    temporary: Arc<RwLock<std::collections::VecDeque<(String, usize)>>>,
}

/// The most temporary values held at once (P11.15a4): far more than the jobs
/// that run together ever add; only a leak in a caller would reach it.
pub const TEMPORARY_CAP: usize = 1000;

/// Values one run keeps out of the log while it lives (see [`Redactions::add_temporary`]).
#[derive(Debug)]
pub struct TemporaryRedaction {
    redactions: Redactions,
    values: Vec<String>,
}

impl Drop for TemporaryRedaction {
    fn drop(&mut self) {
        if let Ok(mut t) = self.redactions.temporary.write() {
            for v in &self.values {
                if let Some(i) = t.iter().position(|(x, _)| x == v) {
                    if t[i].1 > 1 {
                        t[i].1 -= 1;
                    } else {
                        t.remove(i);
                    }
                }
            }
        }
    }
}

impl Redactions {
    pub fn new(values: Vec<String>) -> Self {
        let me = Self::default();
        me.replace(values);
        me
    }

    /// Replace the redaction set.
    pub fn replace(&self, values: Vec<String>) {
        // Short values would match ordinary words and turn the log into a wall
        // of `***`, which is its own kind of unreadable.
        let filtered: Vec<String> = values.into_iter().filter(|v| v.len() >= 6).collect();
        if let Ok(mut guard) = self.values.write() {
            *guard = filtered;
        }
    }

    /// Add values to the set (cookie jars, plan P3.5), keeping what is there.
    pub fn extend(&self, more: Vec<String>) {
        if let Ok(mut guard) = self.values.write() {
            for v in more.into_iter().filter(|v| v.len() >= 6) {
                if !guard.contains(&v) {
                    guard.push(v);
                }
            }
        }
    }

    /// Keep `more` out of the log while the returned guard lives (P11.15a4: a
    /// file-locker share's keys for the length of its run). Never refused: past
    /// [`TEMPORARY_CAP`] the oldest temporary values make room.
    pub fn add_temporary(&self, more: Vec<String>) -> TemporaryRedaction {
        let mut added = Vec::new();
        if let Ok(mut t) = self.temporary.write() {
            for v in more.into_iter().filter(|v| v.len() >= 6) {
                if added.contains(&v) {
                    continue;
                }
                match t.iter_mut().find(|(x, _)| *x == v) {
                    Some(held) => held.1 += 1,
                    None => {
                        while t.len() >= TEMPORARY_CAP {
                            t.pop_front();
                        }
                        t.push_back((v.clone(), 1));
                    }
                }
                added.push(v);
            }
        }
        TemporaryRedaction { redactions: self.clone(), values: added }
    }

    /// How many values are redacted, temporary ones included.
    pub fn len(&self) -> usize {
        self.values.read().map(|v| v.len()).unwrap_or(0) + self.temporary.read().map(|t| t.len()).unwrap_or(0)
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Replace every known secret in `text` with `***`.
    pub fn apply(&self, text: &str) -> String {
        let mut out = text.to_string();
        if let Ok(values) = self.values.read() {
            for secret in values.iter() {
                if out.contains(secret.as_str()) {
                    out = out.replace(secret.as_str(), "***");
                }
            }
        }
        if let Ok(temporary) = self.temporary.read() {
            for (secret, _) in temporary.iter() {
                if out.contains(secret.as_str()) {
                    out = out.replace(secret.as_str(), "***");
                }
            }
        }
        out
    }
}

/// A writer that redacts before it writes.
///
/// Redaction sits at the byte level rather than at the field level on purpose:
/// a secret can reach a log through a field, through a formatted message, or
/// through a subprocess's stderr that we pass along verbatim. Only the last
/// point before the bytes hit the disk sees all three.
#[derive(Clone)]
pub struct RedactingWriter<W> {
    inner: W,
    redactions: Redactions,
}

impl<W: Write> Write for RedactingWriter<W> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        if self.redactions.is_empty() {
            return self.inner.write(buf);
        }
        match std::str::from_utf8(buf) {
            Ok(text) => {
                let cleaned = self.redactions.apply(text);
                self.inner.write_all(cleaned.as_bytes())?;
                // Report the caller's length, not ours: redaction changes the
                // byte count, and a short write would make the fmt layer retry
                // and duplicate part of the line.
                Ok(buf.len())
            }
            Err(_) => self.inner.write(buf),
        }
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush()
    }
}

/// `MakeWriter` wrapper that hands out [`RedactingWriter`]s.
#[derive(Clone)]
pub struct RedactingMakeWriter<M> {
    inner: M,
    redactions: Redactions,
}

impl<M> RedactingMakeWriter<M> {
    pub fn new(inner: M, redactions: Redactions) -> Self {
        Self { inner, redactions }
    }
}

impl<'a, M> MakeWriter<'a> for RedactingMakeWriter<M>
where
    M: MakeWriter<'a>,
{
    type Writer = RedactingWriter<M::Writer>;

    fn make_writer(&'a self) -> Self::Writer {
        RedactingWriter {
            inner: self.inner.make_writer(),
            redactions: self.redactions.clone(),
        }
    }
}

/// Keeps the background log-writing thread alive.
///
/// Dropping this flushes and stops the writer, so it has to be held for the
/// lifetime of the process. A `let _ = init(...)` would drop it immediately and
/// silently produce an empty log file.
#[must_use = "dropping the guard stops the log writer and produces an empty log file"]
pub struct LogGuard {
    _file: Option<WorkerGuard>,
    redactions: Redactions,
}

impl LogGuard {
    /// Update the redaction set after a secret changes at runtime.
    pub fn redactions(&self) -> Redactions {
        self.redactions.clone()
    }
}

/// Initialise logging. Call exactly once, as early as possible.
///
/// `console` writes to stderr as well as the file — true for `run`, false under
/// the service, where nothing reads it.
pub fn init(
    log_dir: &Path,
    config: &LogConfig,
    console: bool,
    redactions: Redactions,
) -> Result<LogGuard> {
    std::fs::create_dir_all(log_dir)
        .with_context(|| format!("Failed creating the log directory {log_dir:?}"))?;

    // `RUST_LOG` wins when set, so an engineer debugging on the box does not
    // have to edit config.json and restart twice.
    let filter = |cfg: &str| {
        EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new(cfg.to_string()))
    };

    let appender = tracing_appender::rolling::Builder::new()
        .rotation(tracing_appender::rolling::Rotation::DAILY)
        .filename_prefix("omni-ingest")
        .filename_suffix("log")
        .max_log_files(config.retention_days.clamp(1, 365))
        .build(log_dir)
        .with_context(|| format!("Failed creating the rolling log appender in {log_dir:?}"))?;

    let (file_writer, guard) = tracing_appender::non_blocking(appender);
    let file_writer = RedactingMakeWriter::new(file_writer, redactions.clone());

    let registry = tracing_subscriber::registry();

    // Two near-identical arms because the JSON and text formatters are
    // different types; boxing them costs more clarity than it saves.
    if config.json {
        let file_layer = tracing_subscriber::fmt::layer()
            .json()
            .with_current_span(true)
            .with_span_list(false)
            .with_writer(file_writer)
            .with_ansi(false)
            .with_filter(filter(&config.filter));

        let console_layer = console.then(|| {
            tracing_subscriber::fmt::layer()
                .with_writer(RedactingMakeWriter::new(
                    std::io::stderr,
                    redactions.clone(),
                ))
                .with_ansi(true)
                .with_filter(filter(&config.filter))
        });

        registry.with(file_layer).with(console_layer).init();
    } else {
        let file_layer = tracing_subscriber::fmt::layer()
            .with_writer(file_writer)
            .with_ansi(false)
            .with_target(true)
            .with_filter(filter(&config.filter));

        let console_layer = console.then(|| {
            tracing_subscriber::fmt::layer()
                .with_writer(RedactingMakeWriter::new(
                    std::io::stderr,
                    redactions.clone(),
                ))
                .with_ansi(true)
                .with_filter(filter(&config.filter))
        });

        registry.with(file_layer).with(console_layer).init();
    }

    Ok(LogGuard {
        _file: Some(guard),
        redactions,
    })
}

/// Minimal console-only logging, for the short-lived CLI subcommands.
///
/// `secrets list`, `adblock status` and friends should not open, rotate or
/// prune the log file the running service is writing to.
pub fn init_console_only(filter: &str) {
    let env = EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| EnvFilter::new(filter.to_string()));
    let _ = tracing_subscriber::fmt().with_env_filter(env).try_init();
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    /// P11.15a4: a run's temporary values are never refused. Past the cap the
    /// oldest temporary ones make room, never a start-up or cookie value; a run's
    /// values go when its guard drops, unless another run still holds them.
    #[test]
    fn temporary_values_are_never_refused_and_go_with_their_run() {
        let r = Redactions::new(vec!["startup-secret".into()]);
        r.extend(vec!["cookie-secret".into()]);
        let mut guards = Vec::new();
        for i in 0..1100 {
            guards.push(r.add_temporary(vec![format!("locker-part-{i:05}")]));
        }
        let newest = r.add_temporary(vec!["newest-share-key".into()]);
        assert_eq!(r.apply("x newest-share-key y"), "x *** y", "a new value is still redacted past 1100");
        assert_eq!(r.apply("startup-secret cookie-secret"), "*** ***", "permanent values are never evicted");
        assert_eq!(r.apply("locker-part-01099"), "***");
        assert_eq!(r.apply("locker-part-00000"), "locker-part-00000", "the oldest temporary value made room");
        assert!(r.len() <= TEMPORARY_CAP + 2);

        // Held by two runs: it stays until both are done.
        let first = r.add_temporary(vec!["shared-share-key".into()]);
        let second = r.add_temporary(vec!["shared-share-key".into()]);
        drop(first);
        assert_eq!(r.apply("shared-share-key"), "***");
        drop(second);
        assert_eq!(r.apply("shared-share-key"), "shared-share-key", "gone with its last run");
        drop(newest);
        assert_eq!(r.apply("newest-share-key"), "newest-share-key");
        drop(guards);
        assert_eq!(r.len(), 2, "only the permanent values are left");
        assert!(!r.is_empty());
        let empty = Redactions::default();
        let held = empty.add_temporary(vec!["only-temporary".into()]);
        assert!(!empty.is_empty(), "a writer must not skip redaction while a temporary value is held");
        drop(held);
    }

    /// Collects what a `RedactingWriter` actually emitted.
    #[derive(Clone, Default)]
    struct Sink(Arc<RwLock<Vec<u8>>>);

    impl Write for Sink {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.write().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl Sink {
        fn text(&self) -> String {
            String::from_utf8(self.0.read().unwrap().clone()).unwrap()
        }
    }

    fn writer(sink: Sink, secrets: &[&str]) -> RedactingWriter<Sink> {
        RedactingWriter {
            inner: sink,
            redactions: Redactions::new(secrets.iter().map(|s| s.to_string()).collect()),
        }
    }

    #[test]
    fn a_secret_never_reaches_the_sink() {
        let sink = Sink::default();
        let mut w = writer(sink.clone(), &["hunter2-mailbox-pass"]);

        // The shape an IMAP library actually logs on a failed login.
        write!(w, "IMAP LOGIN ingest@example.gr hunter2-mailbox-pass -> NO").unwrap();

        let out = sink.text();
        assert!(!out.contains("hunter2-mailbox-pass"), "{out}");
        assert_eq!(out, "IMAP LOGIN ingest@example.gr *** -> NO");
    }

    #[test]
    fn the_caller_is_told_it_wrote_everything_it_asked_to() {
        // Redaction shortens the output. Returning the *written* length would
        // make the fmt layer treat it as a short write and re-send the tail,
        // duplicating part of every redacted line.
        let sink = Sink::default();
        let mut w = writer(sink.clone(), &["a-long-secret-value"]);
        let payload = b"prefix a-long-secret-value suffix";
        assert_eq!(w.write(payload).unwrap(), payload.len());
        assert_eq!(sink.text(), "prefix *** suffix");
    }

    #[test]
    fn a_secret_split_across_two_writes_is_the_known_gap() {
        // Honest about the limitation: redaction is per write call, and
        // `tracing` emits a whole event per call, so this does not arise in
        // practice -- but a future caller streaming bytes should know.
        let sink = Sink::default();
        let mut w = writer(sink.clone(), &["secret-value-here"]);
        w.write_all(b"secret-").unwrap();
        w.write_all(b"value-here").unwrap();
        assert_eq!(sink.text(), "secret-value-here");
    }

    #[test]
    fn short_values_are_not_redacted() {
        // Redacting "abc" would black out ordinary words and make the log
        // useless, which is a failure too.
        let sink = Sink::default();
        let mut w = writer(sink.clone(), &["abc"]);
        write!(w, "abc appears inside abcdef").unwrap();
        assert_eq!(sink.text(), "abc appears inside abcdef");
    }

    #[test]
    fn with_no_secrets_the_bytes_pass_through_untouched() {
        let sink = Sink::default();
        let mut w = writer(sink.clone(), &[]);
        write!(w, "ordinary line").unwrap();
        assert_eq!(sink.text(), "ordinary line");
    }

    #[test]
    fn non_utf8_bytes_are_passed_through_rather_than_dropped() {
        let sink = Sink::default();
        let mut w = writer(sink.clone(), &["a-long-secret-value"]);
        w.write_all(&[0xff, 0xfe, 0x00]).unwrap();
        assert_eq!(sink.0.read().unwrap().as_slice(), &[0xff, 0xfe, 0x00]);
    }

    #[test]
    fn the_redaction_set_can_be_replaced_while_running() {
        // An admin changing the mailbox password through the panel must not
        // have the new value start appearing in the log until a restart.
        let sink = Sink::default();
        let redactions = Redactions::new(vec!["old-secret-value".into()]);
        let mut w = RedactingWriter {
            inner: sink.clone(),
            redactions: redactions.clone(),
        };

        write!(w, "[new-secret-value]").unwrap();
        assert_eq!(sink.text(), "[new-secret-value]");

        redactions.replace(vec!["new-secret-value".into()]);
        write!(w, "[new-secret-value]").unwrap();
        assert!(sink.text().ends_with("[***]"), "{}", sink.text());
    }

    #[test]
    fn the_default_filter_silences_the_browser_driver() {
        // chromiumoxide at info drowns every other line in the file, which is
        // how a 30-day retention turns into three days of useful history.
        assert!(LogConfig::default().filter.contains("chromiumoxide=off"));
        assert_eq!(LogConfig::default().max_total_mb, 2048);
    }

    fn day_log(dir: &Path, date: &str, len: usize) {
        std::fs::write(dir.join(format!("{LOG_PREFIX}{date}{LOG_SUFFIX}")), vec![b'x'; len]).unwrap();
    }

    /// P17.25: the old daily logs go oldest first until under the cap; the
    /// newest and anything that is not a dated log stay.
    #[test]
    fn old_logs_go_oldest_first_until_under_the_cap_and_the_newest_stays() {
        let dir = tempfile::tempdir().unwrap();
        for d in ["2026-11-28", "2026-11-29", "2026-11-30", "2026-12-01", "2026-12-02"] {
            day_log(dir.path(), d, 3_000);
        }
        std::fs::write(dir.path().join("omni-ingest.panic.log"), vec![b'p'; 50_000]).unwrap();
        std::fs::write(dir.path().join("notes.txt"), vec![b'n'; 50_000]).unwrap();
        let t = trim_logs(dir.path(), 7_000).unwrap();
        assert_eq!(
            t.removed,
            vec!["omni-ingest.2026-11-28.log", "omni-ingest.2026-11-29.log", "omni-ingest.2026-11-30.log"]
        );
        assert_eq!(t.freed, 9_000);
        assert_eq!(t.left, 6_000);
        assert!(t.failed.is_empty());
        assert!(dir.path().join("omni-ingest.2026-12-01.log").exists());
        assert!(dir.path().join("omni-ingest.2026-12-02.log").exists());
        assert_eq!(std::fs::metadata(dir.path().join("omni-ingest.panic.log")).unwrap().len(), 50_000);
        assert_eq!(std::fs::metadata(dir.path().join("notes.txt")).unwrap().len(), 50_000);
    }

    #[test]
    fn the_newest_log_is_kept_even_over_the_cap_and_zero_is_off() {
        let dir = tempfile::tempdir().unwrap();
        day_log(dir.path(), "2026-12-02", 10_000);
        let t = trim_logs(dir.path(), 1_000).unwrap();
        assert!(t.removed.is_empty(), "{t:?}");
        assert_eq!(t.left, 10_000);
        assert!(dir.path().join("omni-ingest.2026-12-02.log").exists());

        day_log(dir.path(), "2026-11-30", 10_000);
        day_log(dir.path(), "2026-12-01", 10_000);
        assert_eq!(trim_logs(dir.path(), 0).unwrap(), Trimmed::default());
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 3, "cap 0 removes nothing");
        let missing = dir.path().join("no-such-folder");
        assert_eq!(trim_logs(&missing, 0).unwrap(), Trimmed::default());
    }

    #[test]
    fn under_the_cap_nothing_is_removed() {
        let dir = tempfile::tempdir().unwrap();
        for d in ["2026-11-30", "2026-12-01", "2026-12-02"] {
            day_log(dir.path(), d, 3_000);
        }
        let t = trim_logs(dir.path(), 9_000).unwrap();
        assert!(t.removed.is_empty(), "{t:?}");
        assert_eq!(t.left, 9_000);
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 3);
    }

    #[test]
    fn a_rust_log_override_is_named() {
        assert_eq!(env_filter_note(None, "info,chromiumoxide=off"), None);
        assert_eq!(env_filter_note(Some("  "), "info,chromiumoxide=off"), None);
        let note = env_filter_note(Some("debug"), "info,chromiumoxide=off").expect("a note");
        assert!(note.contains("`debug`"), "{note}");
        assert!(note.contains("chromiumoxide=off"), "{note}");
        assert_eq!(env_filter_note(Some("foo=notalevel"), "info,chromiumoxide=off"), None);
    }
}
