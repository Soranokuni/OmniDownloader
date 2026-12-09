//! The database looks after itself (plan P11.13).
//!
//! * A nightly online backup of `omni.db` into `data\backups\`, made with
//!   SQLite's backup API while the daemon runs, checked with `quick_check`
//!   before it counts, and rotated: the 7 newest plus one for each of the 4
//!   weeks before them.
//! * A weekly `PRAGMA quick_check` of the live database, with its own health
//!   line (`database`).
//! * One health line (`maintenance`) that turns amber while any scheduled task
//!   failed on its last run or has not run for twice its interval, and names
//!   it.
//! * The compaction (VACUUM) runs only while no job runs (P17.21).
//!
//! Only files named exactly `omni-YYYY-MM-DD.db` (and their `.tmp`) in the
//! backups folder are ever written or removed here; the taxonomy backups in
//! `backups\taxonomy\` and the pre-migration copies next to the database are
//! not touched.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result};
use chrono::{DateTime, Datelike, Local, NaiveDate, Utc};

use crate::health::{checks, Check, HealthState};
use crate::repository::Repository;
use crate::scheduler::{TaskSpec, TaskStatus};
use crate::update_gate::UpdateGate;

/// The daily backup task's name (`scheduled_tasks`).
pub const BACKUP_TASK: &str = "db_backup";
/// The weekly integrity check's name.
pub const CHECK_TASK: &str = "db_check";
/// Newest backups kept whatever their day.
pub const DAILY_KEPT: usize = 7;
/// Older weeks that keep their newest backup.
pub const WEEKLY_KEPT: usize = 4;
/// How a failed integrity check's error starts, so the health line can tell a
/// damaged database from a check that could not run.
pub const INTEGRITY_PROBLEM: &str = "The database integrity check found problems";

/// `omni-YYYY-MM-DD.db`, the backup of `day`.
pub fn backup_name(day: NaiveDate) -> String {
    format!("omni-{}.db", day.format("%Y-%m-%d"))
}

/// The day of a backup named by [`backup_name`]; `None` for any other name.
pub fn backup_day(name: &str) -> Option<NaiveDate> {
    let date = name.strip_prefix("omni-")?.strip_suffix(".db")?;
    if date.len() != 10 {
        return None;
    }
    let day = NaiveDate::parse_from_str(date, "%Y-%m-%d").ok()?;
    (backup_name(day) == name).then_some(day)
}

/// Which of the backups of `days` go: all but the [`DAILY_KEPT`] newest and,
/// of the older ones, the newest of each of the [`WEEKLY_KEPT`] most recent
/// ISO weeks.
pub fn to_delete(days: &[NaiveDate]) -> Vec<NaiveDate> {
    let mut sorted: Vec<NaiveDate> = days.iter().copied().collect::<BTreeSet<_>>().into_iter().collect();
    sorted.reverse();
    let mut weeks_kept = BTreeSet::new();
    let mut gone = Vec::new();
    for (i, day) in sorted.into_iter().enumerate() {
        if i < DAILY_KEPT {
            continue;
        }
        let week = (day.iso_week().year(), day.iso_week().week());
        if weeks_kept.len() < WEEKLY_KEPT && weeks_kept.insert(week) {
            continue;
        }
        gone.push(day);
    }
    gone
}

/// What a nightly backup did.
#[derive(Debug, Clone)]
pub struct BackupReport {
    pub path: PathBuf,
    pub bytes: u64,
    pub removed: usize,
}

/// Room the backup needs on its volume: the database twice over (the new
/// copy, and the old one it replaces until the rename).
fn room_needed(db_bytes: u64) -> u64 {
    db_bytes.saturating_mul(2).saturating_add(64 * 1024 * 1024)
}

/// Back the live database up into `dir` as `today`'s file and rotate (P11.13).
/// The copy is written as `.tmp`, checked with `quick_check`, and only then
/// renamed into place, so a cut or damaged copy never counts as a backup.
/// Blocking: run it off the async threads.
pub fn nightly_backup(repo: &Repository, db_bytes: u64, dir: &Path, today: NaiveDate) -> Result<BackupReport> {
    nightly_backup_with(repo, db_bytes, dir, today, &|tmp| check_copy(tmp), &mut || {})
}

/// The check a fresh copy must pass before it counts: `quick_check` says "ok".
pub fn check_copy(tmp: &Path) -> Result<()> {
    let found = Repository::quick_check_file(tmp)?;
    anyhow::ensure!(found == ["ok"], "the backup copy failed its check: {}", found.join("; "));
    Ok(())
}

/// [`nightly_backup`] with the copy's check given (`check`, run on the `.tmp`
/// before it is renamed) and `during_copy` run while the backup holds its
/// snapshot of the live database (tests prove writers commit meanwhile).
pub fn nightly_backup_with(
    repo: &Repository,
    db_bytes: u64,
    dir: &Path,
    today: NaiveDate,
    check: &dyn Fn(&Path) -> Result<()>,
    during_copy: &mut dyn FnMut(),
) -> Result<BackupReport> {
    std::fs::create_dir_all(dir).with_context(|| format!("could not create the backups folder {dir:?}"))?;
    if let Some((free, _)) = crate::selftest::disk_space(dir) {
        let need = room_needed(db_bytes);
        anyhow::ensure!(
            free >= need,
            "not enough space for the database backup: {} MB free, {} MB needed",
            free / (1024 * 1024),
            need / (1024 * 1024)
        );
    }
    // A copy a crash or a stop cut short, with any journal files it left.
    for (name, path) in entries(dir) {
        let base = name.strip_suffix("-wal").or_else(|| name.strip_suffix("-shm")).or_else(|| name.strip_suffix("-journal")).unwrap_or(&name);
        if base.strip_suffix(".tmp").and_then(backup_day).is_some() {
            let _ = std::fs::remove_file(path);
        }
    }

    let name = backup_name(today);
    let path = dir.join(&name);
    let tmp = dir.join(format!("{name}.tmp"));
    let made = repo.backup_database_with(&tmp, during_copy).and_then(|()| check(&tmp));
    if let Err(e) = made {
        let _ = std::fs::remove_file(&tmp);
        return Err(e.context("the database backup failed"));
    }
    std::fs::rename(&tmp, &path).with_context(|| format!("could not put the backup in place as {path:?}"))?;
    let bytes = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);

    let days: Vec<NaiveDate> = entries(dir).iter().filter_map(|(n, _)| backup_day(n)).collect();
    let mut removed = 0;
    // Never the copy just made: after a clock that ran ahead was put right,
    // later-dated files would otherwise push today's out of the seven.
    for day in to_delete(&days).into_iter().filter(|d| *d != today) {
        if std::fs::remove_file(dir.join(backup_name(day))).is_ok() {
            removed += 1;
        }
    }
    Ok(BackupReport { path, bytes, removed })
}

/// The files directly in `dir`, by name.
fn entries(dir: &Path) -> Vec<(String, PathBuf)> {
    let Ok(read) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    read.flatten()
        .filter(|e| e.file_type().map(|t| t.is_file()).unwrap_or(false))
        .map(|e| (e.file_name().to_string_lossy().into_owned(), e.path()))
        .collect()
}

/// The weekly integrity check (P11.13): `Ok` when `quick_check` says "ok",
/// else an error starting with [`INTEGRITY_PROBLEM`]. Blocking.
pub fn integrity_check(repo: &Repository) -> Result<()> {
    integrity_verdict(repo.quick_check())
}

/// What `quick_check`'s result means: its rows, or SQLite's refusal to run it.
fn integrity_verdict(checked: Result<Vec<String>>) -> Result<()> {
    let found = match checked {
        Ok(found) => found,
        // SQLite refusing to read its own file is damage too, not a check that could not run.
        Err(e) if is_damage(&e) => anyhow::bail!("{INTEGRITY_PROBLEM}: {e:#}"),
        Err(e) => return Err(e.context("the database integrity check could not run")),
    };
    if found == ["ok"] {
        return Ok(());
    }
    anyhow::bail!("{INTEGRITY_PROBLEM}: {}", found.join("; "))
}

/// Whether `e` is SQLite saying the file is damaged (`SQLITE_CORRUPT`) or not
/// a database at all (`SQLITE_NOTADB`).
pub fn is_damage(e: &anyhow::Error) -> bool {
    e.chain().filter_map(|c| c.downcast_ref::<rusqlite::Error>()).any(|r| {
        matches!(r.sqlite_error_code(), Some(rusqlite::ErrorCode::DatabaseCorrupt | rusqlite::ErrorCode::NotADatabase))
    })
}

/// How long a VACUUM waits for running jobs to finish before it gives up. A
/// worker's pass taken for an empty lease attempt lives milliseconds; a job's
/// pass lives for the job, and a VACUUM never waits for one.
pub const VACUUM_IDLE_WAIT: Duration = Duration::from_secs(5);

/// What [`vacuum_when_idle`] did.
#[derive(Debug, PartialEq, Eq)]
pub enum Vacuum {
    Done,
    /// A job held a gate pass; nothing was compacted.
    JobsRunning,
}

/// Compact the database only while no job runs (P17.21).
pub async fn vacuum_when_idle(repo: &Repository, gate: &UpdateGate) -> Result<Vacuum> {
    let repo = repo.clone();
    vacuum_when_idle_with(gate, VACUUM_IDLE_WAIT, move || repo.vacuum_database()).await
}

/// [`vacuum_when_idle`] with the wait and the work given. The gate is drained
/// first and held until `vacuum` returns: while it runs no job is leased (so
/// no heartbeat waits on its write lock), and the swap lock also keeps a tool
/// swap out. Jobs still running after `wait`: `JobsRunning`, nothing done, the
/// gate open again.
pub async fn vacuum_when_idle_with(
    gate: &UpdateGate,
    wait: Duration,
    vacuum: impl FnOnce() -> Result<()> + Send + 'static,
) -> Result<Vacuum> {
    let Some(swap) = gate.begin_swap(wait).await else {
        return Ok(Vacuum::JobsRunning);
    };
    // The guard lives in the blocking task, not in this future: a caller that
    // goes away (a closed tab, a service stop) must not reopen the gate while
    // the VACUUM still holds the write lock (P17.21b).
    tokio::task::spawn_blocking(move || {
        let _held = swap;
        vacuum()
    })
    .await
    .context("the VACUUM did not finish")??;
    Ok(Vacuum::Done)
}

fn local_time(at: chrono::DateTime<chrono::Utc>) -> String {
    at.with_timezone(&Local).format("%d/%m %H:%M").to_string()
}

/// The yt-dlp update's task name (`scheduled_tasks`).
pub const YTDL_TASK: &str = "ytdl_update";

/// In `bin\`: how many yt-dlp update runs in a row failed (P18.5 G5), a
/// rolled-back build not counted (the old build still works). One number.
pub const YTDL_FAILED_RUNS_MARKER: &str = "yt-dlp.update-failed";

/// From this many failed yt-dlp update runs in a row, the `maintenance` line is red.
pub const YTDL_FAILED_RUNS_RED: u32 = 2;

/// The yt-dlp update runs in a row that failed (0 without a marker or unreadable).
pub fn ytdl_failed_runs(bin_dir: &Path) -> u32 {
    std::fs::read_to_string(bin_dir.join(YTDL_FAILED_RUNS_MARKER)).ok().and_then(|s| s.trim().parse().ok()).unwrap_or(0)
}

/// Record one more failed yt-dlp update run (`Some(true)`), the end of a run of
/// them (`Some(false)`: it worked), or nothing (`None`: skipped, or rolled
/// back). Returns the count now.
pub fn note_ytdl_run(bin_dir: &Path, failed: Option<bool>) -> u32 {
    let marker = bin_dir.join(YTDL_FAILED_RUNS_MARKER);
    let count = match failed {
        None => return ytdl_failed_runs(bin_dir),
        Some(true) => ytdl_failed_runs(bin_dir).saturating_add(1),
        Some(false) => 0,
    };
    let written = if count == 0 {
        match std::fs::remove_file(&marker) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            other => other,
        }
    } else {
        std::fs::write(&marker, count.to_string())
    };
    if let Err(e) = written {
        tracing::warn!("Could not update {marker:?}: {e}");
    }
    count
}

/// The `maintenance` line: amber while an enabled task failed on its last
/// run, or has not run for more than twice its interval (P17.21), naming
/// every such task; green otherwise. A task that never ran is not overdue.
/// Red while the yt-dlp update has failed [`YTDL_FAILED_RUNS_RED`] runs in a
/// row (`ytdl_failed_runs`, P18.5 G5): the alerts write only red lines.
pub fn maintenance_check(tasks: &[TaskStatus], specs: &[TaskSpec], now: DateTime<Utc>, ytdl_failed_runs: u32) -> Check {
    let failed: Vec<&str> = tasks
        .iter()
        .filter(|t| t.enabled && t.last_outcome.as_deref() == Some("failed"))
        .map(|t| t.name.as_str())
        .collect();
    let overdue: Vec<String> = tasks
        .iter()
        .filter(|t| t.enabled)
        .filter_map(|t| {
            let spec = specs.iter().find(|s| s.name == t.name)?;
            let last = t.last_run?;
            (now - last > spec.cadence.period() * 2).then(|| format!("{} (last run {})", t.name, local_time(last)))
        })
        .collect();
    let mut parts = Vec::new();
    let ytdl_on = tasks.iter().any(|t| t.name == YTDL_TASK && t.enabled);
    let red = ytdl_on && ytdl_failed_runs >= YTDL_FAILED_RUNS_RED;
    if red {
        parts.push(format!("the yt-dlp update has failed {ytdl_failed_runs} runs in a row; downloads use the old build"));
    }
    if !failed.is_empty() {
        parts.push(format!("maintenance task failed on its last run: {}", failed.join(", ")));
    }
    if !overdue.is_empty() {
        parts.push(format!("maintenance task has not run for more than twice its interval: {}", overdue.join(", ")));
    }
    if parts.is_empty() {
        Check::ok("every maintenance task worked on its last run")
    } else if red {
        Check::down(parts.join("; ") + "; see Administration → Maintenance")
    } else {
        Check::degraded(parts.join("; ") + "; see Administration → Maintenance")
    }
}

/// The `database` line from the integrity check's and the backup's rows;
/// `None` until the integrity check has run once. A damaged database is red,
/// a check that could not run amber.
pub fn database_check(tasks: &[TaskStatus]) -> Option<Check> {
    let check = tasks.iter().find(|t| t.name == CHECK_TASK)?;
    let at = check.last_run?;
    let backup = tasks
        .iter()
        .find(|t| t.name == BACKUP_TASK && t.last_outcome.as_deref() == Some("ok"))
        .and_then(|t| t.last_run)
        .map(|b| format!("; last backup {}", local_time(b)))
        .unwrap_or_default();
    Some(match check.last_outcome.as_deref() {
        Some("failed") => {
            let error = check.last_error.clone().unwrap_or_default();
            if error.starts_with(INTEGRITY_PROBLEM) {
                Check::down(format!("{error} ({}); restore the newest backup from data\\backups", local_time(at)))
            } else {
                Check::degraded(format!("the integrity check could not run on {}: {error}", local_time(at)))
            }
        }
        _ => Check::ok(format!("integrity check passed {}{backup}", local_time(at))),
    })
}

/// Set both lines from the task rows and, for the yt-dlp update's streak,
/// the marker in `bin_dir`. Bookkeeping: an unreadable schedule leaves the
/// lines as they are.
pub fn refresh_health(repo: &Repository, health: &HealthState, bin_dir: &Path) {
    let specs = crate::scheduler::default_tasks();
    let Ok(tasks) = repo.list_scheduled_tasks(&specs) else {
        return;
    };
    health.set_if_changed(checks::MAINTENANCE, maintenance_check(&tasks, &specs, Utc::now(), ytdl_failed_runs(bin_dir)));
    match database_check(&tasks) {
        Some(c) => health.set_if_changed(checks::DATABASE, c),
        None => health.remove(checks::DATABASE),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::health::Health;

    fn d(s: &str) -> NaiveDate {
        NaiveDate::parse_from_str(s, "%Y-%m-%d").unwrap()
    }

    #[test]
    fn only_exact_backup_names_are_ours() {
        assert_eq!(backup_name(d("2026-11-19")), "omni-2026-11-19.db");
        assert_eq!(backup_day("omni-2026-11-19.db"), Some(d("2026-11-19")));
        for other in ["omni.db", "omni-2026-11-19.db.tmp", "omni-2026-1-9.db", "xomni-2026-11-19.db", "omni-2026-11-19.db-wal", "omni-2026-13-01.db", "taxonomy"] {
            assert_eq!(backup_day(other), None, "{other}");
        }
    }

    #[test]
    fn seven_daily_and_four_weekly_are_kept() {
        // Sixty nightly backups, one a day, ending on Thursday 2026-11-19.
        let last = d("2026-11-19");
        let days: Vec<NaiveDate> = (0..60).map(|n| last - chrono::Duration::days(n)).collect();
        let gone: BTreeSet<NaiveDate> = to_delete(&days).into_iter().collect();
        let kept: Vec<NaiveDate> = days.iter().copied().filter(|x| !gone.contains(x)).collect();
        assert_eq!(kept.len(), DAILY_KEPT + WEEKLY_KEPT, "{kept:?}");
        // The seven newest...
        assert!(kept[..7].iter().zip(0..).all(|(k, n)| *k == last - chrono::Duration::days(n)));
        // ...then the newest of each of four earlier weeks, all in different ISO weeks.
        let weeks: BTreeSet<_> = kept[7..].iter().map(|k| k.iso_week()).collect();
        assert_eq!(weeks.len(), 4);
        assert_eq!(kept[7], d("2026-11-12"), "the rest of the week the dailies began in");
        assert_eq!(kept[8], d("2026-11-08"), "a Sunday: the newest of its week");
        assert_eq!(kept[10], d("2026-10-25"));
        // A few backups: nothing goes.
        assert!(to_delete(&days[..5]).is_empty());
        assert!(to_delete(&[]).is_empty());
    }

    #[test]
    fn missing_nights_still_keep_one_per_week() {
        // The machine was off most nights: every backup older than the seven newest is the only one of its week.
        let days: Vec<NaiveDate> = (0..20).map(|n| d("2026-11-19") - chrono::Duration::days(n * 7)).collect();
        let gone = to_delete(&days);
        assert_eq!(gone.len(), 20 - 7 - 4);
        assert!(gone.iter().all(|g| *g < days[10]), "the oldest go: {gone:?}");
    }

    fn task(name: &str, outcome: Option<&str>, error: Option<&str>) -> TaskStatus {
        TaskStatus {
            name: name.into(),
            description: String::new(),
            enabled: true,
            next_run: None,
            last_run: outcome.map(|_| chrono::Utc::now()),
            last_outcome: outcome.map(String::from),
            last_error: error.map(String::from),
            last_ms: None,
        }
    }

    #[test]
    fn a_failed_task_turns_the_maintenance_line_amber_and_names_it() {
        let (specs, now) = (crate::scheduler::default_tasks(), chrono::Utc::now());
        let mut tasks = vec![task("retention", Some("ok"), None), task("vacuum", None, None), task(BACKUP_TASK, Some("skipped"), None)];
        assert_eq!(maintenance_check(&tasks, &specs, now, 0).state, Health::Ok);
        tasks.push(task(BACKUP_TASK, Some("failed"), Some("disk full")));
        tasks.push(task("cookie_test", Some("failed"), Some("x")));
        let c = maintenance_check(&tasks, &specs, now, 0);
        assert_eq!(c.state, Health::Degraded);
        let detail = c.detail.unwrap();
        assert!(detail.contains("db_backup, cookie_test"), "{detail}");
        assert!(!detail.contains("retention"), "{detail}");
        // A switched-off task is not reported.
        let mut off = task("adblock_update", Some("failed"), None);
        off.enabled = false;
        assert_eq!(maintenance_check(&[off], &specs, now, 0).state, Health::Ok);
    }

    /// P18.5 G5: one failed yt-dlp update run is amber, two in a row are red
    /// (the alerts write only red lines); a rolled-back one is never counted, and
    /// a switched-off update never turns the line red.
    #[test]
    fn two_failed_ytdl_update_runs_in_a_row_turn_the_line_red() {
        let (specs, now) = (crate::scheduler::default_tasks(), chrono::Utc::now());
        let tasks = vec![task(YTDL_TASK, Some("failed"), Some("download failed"))];
        let bin = tempfile::tempdir().unwrap();
        assert_eq!(note_ytdl_run(bin.path(), Some(true)), 1);
        let one = maintenance_check(&tasks, &specs, now, ytdl_failed_runs(bin.path()));
        assert_eq!(one.state, Health::Degraded, "{one:?}");
        // A rolled-back run between them does not count, and does not end the run of them.
        assert_eq!(note_ytdl_run(bin.path(), None), 1);
        assert_eq!(note_ytdl_run(bin.path(), Some(true)), 2);
        let two = maintenance_check(&tasks, &specs, now, ytdl_failed_runs(bin.path()));
        assert_eq!(two.state, Health::Down, "{two:?}");
        assert!(two.detail.unwrap().contains("failed 2 runs in a row"));
        let mut off = tasks[0].clone();
        off.enabled = false;
        assert_eq!(maintenance_check(&[off], &specs, now, 2).state, Health::Ok);
        // A good run ends it, and the marker goes.
        assert_eq!(note_ytdl_run(bin.path(), Some(false)), 0);
        assert!(!bin.path().join(YTDL_FAILED_RUNS_MARKER).exists());
        assert_eq!(maintenance_check(&[task(YTDL_TASK, Some("ok"), None)], &specs, now, ytdl_failed_runs(bin.path())).state, Health::Ok);
    }

    /// P17.21: a task that silently stopped running shows on the line.
    #[test]
    fn a_task_that_has_not_run_for_twice_its_interval_turns_the_line_amber() {
        let (specs, now) = (crate::scheduler::default_tasks(), chrono::Utc::now());
        let ran = |name: &str, days: i64| {
            let mut t = task(name, Some("ok"), None);
            t.last_run = Some(now - chrono::Duration::days(days));
            t
        };
        let check = |tasks: &[TaskStatus]| maintenance_check(tasks, &specs, now, 0);

        let late = check(&[ran("retention", 3)]);
        assert_eq!(late.state, Health::Degraded);
        let detail = late.detail.unwrap();
        assert!(detail.contains("more than twice its interval: retention (last run "), "{detail}");
        assert_eq!(check(&[ran("retention", 1)]).state, Health::Ok);
        // The 30-day compaction: 40 days is within twice its interval, 61 is not.
        assert_eq!(check(&[ran("vacuum", 40)]).state, Health::Ok);
        let vacuum = check(&[ran("vacuum", 61)]);
        assert_eq!(vacuum.state, Health::Degraded);
        assert!(vacuum.detail.unwrap().contains("vacuum"));
        // Switched off, or never run: not overdue.
        let mut off = ran("retention", 3);
        off.enabled = false;
        assert_eq!(check(&[off]).state, Health::Ok);
        assert_eq!(check(&[task("retention", None, None)]).state, Health::Ok);
        // A failed task and an overdue one: one line naming both.
        let both = check(&[task(BACKUP_TASK, Some("failed"), Some("disk full")), ran("retention", 3)]);
        assert_eq!(both.state, Health::Degraded);
        let detail = both.detail.unwrap();
        assert!(detail.contains("failed on its last run: db_backup; maintenance task has not run"), "{detail}");
        assert!(detail.contains("retention"), "{detail}");
        assert!(detail.ends_with("; see Administration → Maintenance"), "{detail}");
    }

    /// P17.21: a VACUUM never starts under a running job, and while it runs
    /// no new job gets a pass; the gate is open again either way.
    #[tokio::test]
    async fn a_vacuum_waits_for_no_job_and_holds_new_ones_back() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::Arc;

        let gate = UpdateGate::new();
        let ran = Arc::new(AtomicBool::new(false));
        let pass = gate.try_enter().expect("an open gate gives a pass");
        let r = ran.clone();
        let started = std::time::Instant::now();
        let busy = vacuum_when_idle_with(&gate, Duration::from_millis(100), move || {
            r.store(true, Ordering::SeqCst);
            Ok(())
        })
        .await
        .unwrap();
        assert_eq!(busy, Vacuum::JobsRunning);
        assert!(started.elapsed() < Duration::from_secs(1), "gave up within its wait");
        assert!(!ran.load(Ordering::SeqCst), "no VACUUM under a running job");
        assert!(!gate.is_paused(), "the gate is open again");
        drop(pass);

        let (paused, refused) = (Arc::new(AtomicBool::new(false)), Arc::new(AtomicBool::new(false)));
        let (p, f, g) = (paused.clone(), refused.clone(), gate.clone());
        let done = vacuum_when_idle_with(&gate, Duration::from_millis(100), move || {
            p.store(g.is_paused(), Ordering::SeqCst);
            f.store(g.try_enter().is_none(), Ordering::SeqCst);
            Ok(())
        })
        .await
        .unwrap();
        assert_eq!(done, Vacuum::Done);
        assert!(paused.load(Ordering::SeqCst), "the gate is paused while the VACUUM runs");
        assert!(refused.load(Ordering::SeqCst), "no job gets a pass while the VACUUM runs");
        assert!(!gate.is_paused(), "the gate is open again after it");
        assert!(gate.try_enter().is_some());
    }

    /// P17.21b: the caller going away (the admin closes the tab, a service
    /// stop) must not reopen the gate while the VACUUM still runs.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_dropped_vacuum_call_keeps_the_gate_closed_until_the_vacuum_ends() {
        use std::sync::mpsc;

        let gate = UpdateGate::new();
        let (started_tx, started_rx) = mpsc::channel::<()>();
        let (finish_tx, finish_rx) = mpsc::channel::<()>();
        let (ended_tx, ended_rx) = mpsc::channel::<()>();
        let g = gate.clone();
        let call = tokio::spawn(async move {
            vacuum_when_idle_with(&g, Duration::from_millis(100), move || {
                started_tx.send(()).unwrap();
                finish_rx.recv().unwrap();
                ended_tx.send(()).unwrap();
                Ok(())
            })
            .await
        });
        tokio::task::spawn_blocking(move || started_rx.recv_timeout(Duration::from_secs(5)))
            .await
            .unwrap()
            .expect("the VACUUM started");
        call.abort();
        assert!(call.await.unwrap_err().is_cancelled());
        assert!(gate.is_paused(), "the gate stays closed while the VACUUM runs");
        assert!(gate.try_enter().is_none(), "no job gets a pass while the VACUUM runs");

        finish_tx.send(()).unwrap();
        tokio::task::spawn_blocking(move || ended_rx.recv_timeout(Duration::from_secs(5)))
            .await
            .unwrap()
            .expect("the VACUUM ended");
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while gate.is_paused() && std::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(!gate.is_paused(), "the gate is open again once the VACUUM ends");
        assert!(gate.try_enter().is_some());
    }

    /// SQLite refusing its own file is damage; any other failure is not.
    #[test]
    fn corrupt_and_not_a_database_are_damage_and_busy_is_not() {
        let sqlite = |code: std::os::raw::c_int| {
            anyhow::Error::new(rusqlite::Error::SqliteFailure(rusqlite::ffi::Error::new(code), None)).context("prepare")
        };
        assert!(is_damage(&sqlite(rusqlite::ffi::SQLITE_CORRUPT)));
        assert!(is_damage(&sqlite(rusqlite::ffi::SQLITE_NOTADB)));
        assert!(!is_damage(&sqlite(rusqlite::ffi::SQLITE_BUSY)));
        assert!(!is_damage(&anyhow::anyhow!("pool timed out")));

        // Through the verdict: damage is red's prefix, a busy database is "could not run".
        let red = integrity_verdict(Err(sqlite(rusqlite::ffi::SQLITE_CORRUPT))).unwrap_err();
        assert!(format!("{red:#}").starts_with(INTEGRITY_PROBLEM), "{red:#}");
        let red = integrity_verdict(Err(sqlite(rusqlite::ffi::SQLITE_NOTADB))).unwrap_err();
        assert!(format!("{red:#}").starts_with(INTEGRITY_PROBLEM), "{red:#}");
        let amber = integrity_verdict(Err(sqlite(rusqlite::ffi::SQLITE_BUSY))).unwrap_err();
        assert!(format!("{amber:#}").starts_with("the database integrity check could not run"), "{amber:#}");
        assert!(integrity_verdict(Ok(vec!["ok".into()])).is_ok());
        let rows = integrity_verdict(Ok(vec!["row 3 missing from index".into()])).unwrap_err();
        assert!(format!("{rows:#}").starts_with(INTEGRITY_PROBLEM));
    }

    #[test]
    fn the_database_line_is_red_only_for_a_damaged_database() {
        assert!(database_check(&[task(CHECK_TASK, None, None)]).is_none(), "not checked yet: no line");
        let ok = database_check(&[task(CHECK_TASK, Some("ok"), None), task(BACKUP_TASK, Some("ok"), None)]).unwrap();
        assert_eq!(ok.state, Health::Ok);
        assert!(ok.detail.as_deref().unwrap().contains("last backup"), "{ok:?}");
        let damaged = format!("{INTEGRITY_PROBLEM}: row 12 missing from index idx_queue_status");
        let red = database_check(&[task(CHECK_TASK, Some("failed"), Some(&damaged))]).unwrap();
        assert_eq!(red.state, Health::Down);
        assert!(red.detail.unwrap().contains("restore the newest backup"));
        let busy = database_check(&[task(CHECK_TASK, Some("failed"), Some("the database integrity check could not run: database is locked"))]).unwrap();
        assert_eq!(busy.state, Health::Degraded);
    }
}
