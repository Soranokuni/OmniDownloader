//! P18.5: a missing yt-dlp comes back, the update's failures are told, and a
//! failed download is tried again the same day. Fakes only: no network.

use super::*;
use omni_core::health::{checks, Health, HealthState};
use std::sync::atomic::{AtomicUsize, Ordering};

/// A `bin\` that counts what was asked of it.
#[derive(Default)]
struct FakeStore {
    live: Mutex<bool>,
    previous_starts: bool,
    install_ok: bool,
    previous_exists: bool,
    latest_rejected: bool,
    probed: AtomicUsize,
    restored: AtomicUsize,
    installed: AtomicUsize,
}

impl FakeStore {
    fn missing(previous_starts: bool) -> Self {
        Self { previous_starts, install_ok: true, ..Default::default() }
    }
    fn calls(&self) -> (usize, usize, usize) {
        (self.probed.load(Ordering::SeqCst), self.restored.load(Ordering::SeqCst), self.installed.load(Ordering::SeqCst))
    }
}

impl YtdlStore for FakeStore {
    fn live_present(&self) -> bool {
        *self.live.lock().unwrap()
    }
    fn previous_starts(&self) -> BoxFut<'_, bool> {
        self.probed.fetch_add(1, Ordering::SeqCst);
        let ok = self.previous_starts;
        Box::pin(async move { ok })
    }
    fn previous_exists(&self) -> bool {
        self.previous_exists
    }
    fn latest_rejected(&self) -> BoxFut<'_, bool> {
        let rejected = self.latest_rejected;
        Box::pin(async move { rejected })
    }
    fn restore_previous(&self) -> Result<()> {
        self.restored.fetch_add(1, Ordering::SeqCst);
        *self.live.lock().unwrap() = true;
        Ok(())
    }
    fn install_latest(&self) -> BoxFut<'_, Result<String>> {
        self.installed.fetch_add(1, Ordering::SeqCst);
        if self.install_ok {
            *self.live.lock().unwrap() = true;
        }
        let ok = self.install_ok;
        Box::pin(async move { if ok { Ok("0123456789abcdef".to_string()) } else { anyhow::bail!("no network") } })
    }
}

/// G1: at start-up a missing yt-dlp gets the previous build back when it
/// starts, else the latest release; a present one, or a `ytdl_path` in
/// config.json, is left alone; with updates off nothing is downloaded.
#[tokio::test]
async fn a_missing_yt_dlp_at_start_up_gets_the_previous_build_else_the_latest() {
    let (_db, repo) = crate::site_memory::tests::repo();
    let gate = UpdateGate::new();
    let bin = tempfile::tempdir().unwrap();

    let (healer, _rx) = YtdlHealer::new(bin.path().to_path_buf());
    let with_prev = FakeStore::missing(true);
    assert_eq!(healer.at_start(&with_prev, &gate, &repo, true).await, Restored::Previous);
    assert_eq!(with_prev.calls(), (1, 1, 0), "the previous build, and no download");
    assert!(with_prev.live_present());

    let (healer, _rx) = YtdlHealer::new(bin.path().to_path_buf());
    let no_prev = FakeStore::missing(false);
    assert_eq!(healer.at_start(&no_prev, &gate, &repo, true).await, Restored::Installed("0123456789abcdef".into()));
    assert_eq!(no_prev.calls(), (1, 0, 1), "no previous build that starts: the latest release");

    // An override: config.json names the yt-dlp, bin\ is not touched.
    let overridden = FakeStore::missing(true);
    assert_eq!(restore_missing_ytdl(&overridden, &gate, &repo, true, true).await, Restored::Present);
    assert_eq!(overridden.calls(), (0, 0, 0));

    // Present: nothing.
    let present = FakeStore { live: Mutex::new(true), ..FakeStore::missing(true) };
    assert_eq!(restore_missing_ytdl(&present, &gate, &repo, true, false).await, Restored::Present);
    assert_eq!(present.calls(), (0, 0, 0));

    // Updates off: the previous build only, never a download.
    let off = FakeStore::missing(false);
    assert!(matches!(restore_missing_ytdl(&off, &gate, &repo, false, false).await, Restored::Failed(_)));
    assert_eq!(off.calls(), (1, 0, 0));

    // A download that fails is said, and nothing is live.
    let offline = FakeStore { install_ok: false, ..FakeStore::missing(false) };
    assert!(matches!(restore_missing_ytdl(&offline, &gate, &repo, true, false).await, Restored::Failed(m) if m.contains("no network")));
    assert!(!offline.live_present());
}

/// G1: the repair waits for the swap lock, so an update between its renames is
/// never mistaken for a missing build: once the lock is free, the build is live.
#[tokio::test]
async fn the_repair_waits_for_a_swap_and_looks_again() {
    let (_db, repo) = crate::site_memory::tests::repo();
    let gate = UpdateGate::new();
    let store = Arc::new(FakeStore::missing(true));
    let swap = gate.lock_swaps().await;
    let (g, s, r) = (gate.clone(), store.clone(), repo.clone());
    let repair = tokio::spawn(async move { restore_missing_ytdl(&*s, &g, &r, true, false).await });
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(!repair.is_finished(), "the repair did not wait for the swap lock");
    // The update puts its build live, then lets go.
    *store.live.lock().unwrap() = true;
    drop(swap);
    assert_eq!(repair.await.unwrap(), Restored::Present);
    assert_eq!(store.calls(), (0, 0, 0));
}

/// G1: a job finding yt-dlp missing asks for a repair at most once per 10 minutes;
/// with it present, never.
#[test]
fn a_job_asks_for_the_repair_at_most_once_per_ten_minutes() {
    let bin = tempfile::tempdir().unwrap();
    let (healer, mut rx) = YtdlHealer::new(bin.path().to_path_buf());
    let t0 = Instant::now();
    assert!(healer.nudge(t0));
    assert!(rx.try_recv().is_ok());
    assert!(!healer.nudge(t0 + Duration::from_secs(5 * 60)), "asked again within 10 minutes");
    assert!(rx.try_recv().is_err());
    assert!(healer.nudge(t0 + HEAL_DEBOUNCE + Duration::from_secs(1)));
    assert!(rx.try_recv().is_ok());

    // After a job: only when bin\ has no yt-dlp.
    let (healer, mut rx) = YtdlHealer::new(bin.path().to_path_buf());
    std::fs::write(bin.path().join("yt-dlp.exe"), b"x").unwrap();
    assert!(!healer.after_job());
    std::fs::remove_file(bin.path().join("yt-dlp.exe")).unwrap();
    assert!(healer.after_job());
    assert!(rx.try_recv().is_ok());
}

/// P18.5b: after three failed repairs in a row, a job asks for one at most once
/// an hour; one that works brings back the 10 minutes.
#[tokio::test]
async fn three_failed_repairs_slow_the_requests_to_once_an_hour() {
    let (_db, repo) = crate::site_memory::tests::repo();
    let gate = UpdateGate::new();
    let bin = tempfile::tempdir().unwrap();
    let (healer, mut rx) = YtdlHealer::new(bin.path().to_path_buf());
    let offline = FakeStore { install_ok: false, ..FakeStore::missing(false) };
    let t0 = Instant::now();
    let eleven = Duration::from_secs(11 * 60);
    for n in 0..HEAL_FAILURES_BEFORE_BACKOFF {
        assert!(healer.nudge(t0 + eleven * n), "request {n} within the normal pace was refused");
        rx.try_recv().unwrap();
        assert!(matches!(healer.repair(&offline, &gate, &repo, true).await, Restored::Failed(_)));
    }
    let after = t0 + eleven * HEAL_FAILURES_BEFORE_BACKOFF;
    assert!(!healer.nudge(after), "a fourth download 11 minutes after the third failed one");
    assert!(!healer.nudge(after + Duration::from_secs(40 * 60)));
    let hour_on = t0 + eleven * (HEAL_FAILURES_BEFORE_BACKOFF - 1) + HEAL_BACKOFF + Duration::from_secs(1);
    assert!(healer.nudge(hour_on), "an hour later it is tried again");
    rx.try_recv().unwrap();
    assert_eq!(offline.calls().2, 3, "only the three repairs downloaded");

    // A repair that works ends the slow pace.
    let works = FakeStore::missing(true);
    assert_eq!(healer.repair(&works, &gate, &repo, true).await, Restored::Previous);
    assert!(healer.nudge(hour_on + eleven));
}

/// P18.5b: a latest release already on the rejected list is not downloaded
/// again; a previous build that did not answer is put back if there is one,
/// else the repair only says so.
#[tokio::test]
async fn a_rejected_latest_release_is_never_downloaded_again() {
    let (_db, repo) = crate::site_memory::tests::repo();
    let gate = UpdateGate::new();
    let with_prev = FakeStore { latest_rejected: true, previous_exists: true, ..FakeStore::missing(false) };
    assert_eq!(restore_missing_ytdl(&with_prev, &gate, &repo, true, false).await, Restored::Previous);
    assert_eq!(with_prev.calls(), (1, 1, 0), "the rejected release was downloaded");
    let none = FakeStore { latest_rejected: true, ..FakeStore::missing(false) };
    assert!(matches!(restore_missing_ytdl(&none, &gate, &repo, true, false).await, Restored::Failed(m) if m.contains("rejected before")));
    assert_eq!(none.calls(), (1, 0, 0), "the rejected release was downloaded");
    assert!(!none.live_present());
}

/// G1 source pin: the daemon runs the repair at start-up and after each job.
#[test]
fn the_daemon_repairs_yt_dlp_at_start_up_and_after_jobs() {
    let src = include_str!("main.rs");
    assert!(src.contains("start_healer.at_start(&store, &gate, &repo, auto)"), "no start-up repair of a missing yt-dlp");
    assert!(src.contains("healer.after_job();"), "jobs do not ask for the repair");
    assert!(src.contains("start_healer.repair(&store, &gate, &repo, auto)"), "a job's request is never served");
}

/// G5: a missing Deno is red, whether updates are off or the download failed.
#[tokio::test]
async fn a_missing_deno_turns_its_line_red() {
    let bin = tempfile::tempdir().unwrap();
    let health = HealthState::new();
    assert!(!crate::ensure_deno(&DependencyManager::new(bin.path()), &health, false).await);
    let line = health.get(checks::DENO).unwrap();
    assert_eq!(line.state, Health::Down, "{line:?}");
}

/// G5: a failed download moves the next run to 2 h later, at most three times
/// in a row; a rejected build, a rolled-back one and a skipped run do not.
#[test]
fn a_failed_download_is_tried_again_in_two_hours_and_a_rejected_build_is_not() {
    let (db, repo) = crate::site_memory::tests::repo();
    let specs = omni_core::scheduler::default_tasks();
    repo.ensure_scheduled_tasks(&specs).unwrap();
    let task = omni_core::maintenance::YTDL_TASK;
    let now = Utc::now();
    let tomorrow = now + chrono::Duration::days(1);
    let next_run = || repo.list_scheduled_tasks(&specs).unwrap().into_iter().find(|t| t.name == task).unwrap().next_run.unwrap();
    let bin = db.0.clone();

    repo.set_task_next_run(task, tomorrow).unwrap();
    let rejected = UpdateRun::failed("the new build does not start", UpdateFailure::Rejected);
    assert_eq!(after_ytdl_run(&repo, &bin, &rejected, now), None);
    assert_eq!(next_run().timestamp(), tomorrow.timestamp(), "a rejected build is not fetched again today");
    assert_eq!(omni_core::maintenance::ytdl_failed_runs(&bin), 1, "but it counts as a failed run");
    let rolled = UpdateRun::failed("rolled back", UpdateFailure::RolledBack);
    assert_eq!(after_ytdl_run(&repo, &bin, &rolled, now), None);
    assert_eq!(omni_core::maintenance::ytdl_failed_runs(&bin), 1, "a rolled-back build is not counted");
    assert_eq!(after_ytdl_run(&repo, &bin, &UpdateRun::new(TaskOutcome::Ok, "kept"), now), None);
    assert_eq!(omni_core::maintenance::ytdl_failed_runs(&bin), 0, "a good run ends the run of failures");

    let download = UpdateRun::failed("not downloaded or not verified", UpdateFailure::Download);
    for attempt in 1..=DOWNLOAD_RETRIES {
        repo.set_task_next_run(task, tomorrow).unwrap();
        let at = after_ytdl_run(&repo, &bin, &download, now).unwrap_or_else(|| panic!("attempt {attempt}: no retry"));
        assert_eq!(at, now + RETRY_AFTER);
        assert_eq!(next_run().timestamp(), (now + RETRY_AFTER).timestamp());
    }
    repo.set_task_next_run(task, tomorrow).unwrap();
    assert_eq!(after_ytdl_run(&repo, &bin, &download, now), None, "a fourth failure waits for the nightly run");
    assert_eq!(next_run().timestamp(), tomorrow.timestamp());

    // A nightly run already sooner than 2 h is never put off.
    note_reset(&bin);
    let soon = now + chrono::Duration::minutes(30);
    repo.set_task_next_run(task, soon).unwrap();
    assert_eq!(after_ytdl_run(&repo, &bin, &download, now), None);
    assert_eq!(next_run().timestamp(), soon.timestamp());
}

fn note_reset(bin: &Path) {
    omni_core::maintenance::note_ytdl_run(bin, Some(false));
}
