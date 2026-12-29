//! P17.62: the nightly sweep of our own stale staging files in the
//! watchfolder, run through the scheduler's own path (`run_due_tasks`).

use super::*;
use omni_core::scheduler::{default_tasks, Cadence, TaskStatus, STAGING_SWEEP_TASK};
use std::path::Path;
use std::time::SystemTime;

/// Make `path` look like it was last written and created `secs` ago.
fn age(path: &Path, secs: u64) {
    let f = std::fs::OpenOptions::new().write(true).open(path).unwrap();
    let then = SystemTime::now() - Duration::from_secs(secs);
    let times = std::fs::FileTimes::new().set_modified(then);
    #[cfg(windows)]
    let times = {
        use std::os::windows::fs::FileTimesExt;
        times.set_created(then)
    };
    f.set_times(times).unwrap();
}

fn file(dir: &Path, name: &str, secs_old: u64) -> PathBuf {
    let p = dir.join(name);
    std::fs::write(&p, name.as_bytes()).unwrap();
    age(&p, secs_old);
    p
}

struct Rig {
    _db: crate::site_memory::tests::TestDb,
    _root: tempfile::TempDir,
    repo: Repository,
    ctx: MaintenanceContext,
}

fn rig(watchfolder: PathBuf, root: tempfile::TempDir) -> Rig {
    let (db, repo) = crate::site_memory::tests::repo();
    let base = root.path().to_path_buf();
    let health = HealthState::new();
    let canary = Arc::new(canary::CanaryEnv::new(repo.clone(), health.clone(), base.join("bin"), "stable".into()));
    let ctx = MaintenanceContext {
        bin_dir: base.join("bin"),
        temp_path: base.join("temp"),
        paths: AppPaths::with_root(&base, "config.json"),
        db_path: db.0.join("omni.db"),
        ytdl_channel: "stable".into(),
        ytdl_enabled: false,
        adblock_enabled: false,
        gate: UpdateGate::new(),
        retention_days: 7,
        archive: omni_broadcast::pipeline::DeliveryPaths::new(watchfolder, None),
        mail_text_retention_days: 30,
        evidence_days: 7,
        evidence_max_bytes: 1024 * 1024,
        log_max_total_mb: 10,
        health,
        canary,
        early_ytdl: early_update::EarlyYtdlUpdate::new(false).0,
        mail: omni_email::watcher::LiveMail::new(omni_email::watcher::MailSettings::graph(
            &omni_core::config::AppConfig::default().graph,
        )),
        performance: None,
    };
    Rig { _db: db, _root: root, repo, ctx }
}

impl Rig {
    /// The scheduler's tick with only the sweep due ("Run now").
    async fn run_sweep_task(&self) -> TaskStatus {
        let specs = default_tasks();
        self.repo.ensure_scheduled_tasks(&specs).unwrap();
        assert!(self.repo.run_task_now(STAGING_SWEEP_TASK).unwrap());
        run_due_tasks(&self.repo, &specs, &self.ctx).await;
        self.task(STAGING_SWEEP_TASK)
    }

    fn task(&self, name: &str) -> TaskStatus {
        self.repo.list_scheduled_tasks(&default_tasks()).unwrap().into_iter().find(|t| t.name == name).unwrap()
    }
}

#[tokio::test]
async fn the_nightly_task_removes_only_our_own_old_staging_files() {
    let root = tempfile::tempdir().unwrap();
    let wf = root.path().join("watch");
    std::fs::create_dir_all(wf.join("sub")).unwrap();
    let hour = 3600;
    let old_staging = file(&wf, ".1_ANNA_OLD.mxf.tmp", hour);
    let old_probe = file(&wf, ".omni-probe-4242.tmp", hour);
    // Nine minutes: under the 10-minute rule.
    let young = file(&wf, ".2_ANNA_YOUNG.mxf.tmp", 9 * 60);
    let finished = file(&wf, "3_ANNA_DONE.mxf", hour);
    let foreign = file(&wf, ".someone-else.tmp", hour);
    let no_dot = file(&wf, "4_ANNA_X.mxf.tmp", hour);
    let nested = file(&wf.join("sub"), ".5_ANNA_NESTED.mxf.tmp", hour);
    // A copy another process is writing: its handle is open, whatever its age.
    #[cfg(windows)]
    let held = file(&wf, ".6_ANNA_HELD.mxf.tmp", hour);
    #[cfg(windows)]
    let _handle = std::fs::File::open(&held).unwrap();

    let r = rig(wf.clone(), root);
    let task = r.run_sweep_task().await;

    assert!(!old_staging.exists(), "the scheduled run left an old staging file of ours");
    assert!(!old_probe.exists(), "the scheduled run left an old probe file of ours");
    assert!(young.exists(), "a staging file younger than 10 minutes was removed");
    assert_eq!(std::fs::read(&finished).unwrap(), b"3_ANNA_DONE.mxf", "a finished .mxf was touched");
    assert!(foreign.exists(), "a .tmp that is not ours was removed");
    assert!(no_dot.exists(), "a name without the leading dot was removed");
    assert!(nested.exists(), "the sweep went below the top level");
    #[cfg(windows)]
    assert!(held.exists(), "a staging file another handle holds open was removed");
    assert_eq!(task.last_outcome.as_deref(), Some("ok"), "{task:?}");
    assert!(task.last_error.is_none(), "{task:?}");
    assert!(task.next_run.is_some_and(|n| n > chrono::Utc::now()), "the task was not rescheduled forward: {task:?}");
}

#[tokio::test]
async fn an_unreachable_watchfolder_is_a_quiet_skip_not_a_failure() {
    let root = tempfile::tempdir().unwrap();
    let missing = root.path().join("share-down").join("watch");
    let r = rig(missing.clone(), root);
    let task = r.run_sweep_task().await;
    assert_eq!(task.last_outcome.as_deref(), Some("skipped"), "{task:?}");
    assert!(task.last_error.is_none(), "{task:?}");
    assert!(!missing.exists(), "the sweep created the watchfolder");

    // A path that is a file, not a folder: the same.
    let not_a_dir = r._root.path().join("plain-file");
    std::fs::write(&not_a_dir, b"x").unwrap();
    assert_eq!(sweep_watchfolder_staging(not_a_dir.clone()).await, omni_core::scheduler::TaskOutcome::Skipped);
    assert_eq!(std::fs::read(&not_a_dir).unwrap(), b"x");
}

#[tokio::test]
async fn an_existing_install_gets_the_nightly_sweep_scheduled_forward() {
    let root = tempfile::tempdir().unwrap();
    let wf = root.path().join("watch");
    let r = rig(wf, root);
    // The task list of the build before P17.62, with a recorded run.
    let old: Vec<_> = default_tasks().into_iter().filter(|t| t.name != STAGING_SWEEP_TASK).collect();
    r.repo.ensure_scheduled_tasks(&old).unwrap();
    r.repo.record_task_run("retention", omni_core::scheduler::TaskOutcome::Ok, None, 10).unwrap();
    assert!(r.repo.list_scheduled_tasks(&old).unwrap().iter().all(|t| t.name != STAGING_SWEEP_TASK));

    // The upgraded daemon's start.
    r.repo.ensure_scheduled_tasks(&default_tasks()).unwrap();
    let sweep = r.task(STAGING_SWEEP_TASK);
    assert!(sweep.enabled);
    assert!(sweep.next_run.is_some_and(|n| n > chrono::Utc::now()), "a new task must be scheduled forward: {sweep:?}");
    assert!(sweep.last_run.is_none());
    assert_eq!(r.task("retention").last_outcome.as_deref(), Some("ok"), "an existing task's history was lost");

    // Nightly, at its own slot.
    let spec = default_tasks().into_iter().find(|t| t.name == STAGING_SWEEP_TASK).unwrap();
    assert_eq!(spec.cadence, Cadence::DailyAt { hour: 4, minute: 15 });
    assert!(spec.jitter.is_zero());
}

/// P27.1: the nightly task sweeps the Dalet folder too, by the setting as it
/// is now, and only while it is on. Negative control: drop the setting's check
/// in `sweep_ingest_copy_folder` → the first run removes the file.
#[tokio::test]
async fn the_dalet_folder_is_swept_only_while_the_copy_is_on() {
    let root = tempfile::tempdir().unwrap();
    let (wf, dalet) = (root.path().join("watch"), root.path().join("dalet"));
    std::fs::create_dir_all(&wf).unwrap();
    std::fs::create_dir_all(&dalet).unwrap();
    let ours = file(&dalet, ".1_ANNA_CLIP.mxf.tmp", 3600);
    let landed = file(&dalet, "2_ANNA_CLIP.mxf", 3600);
    let mut r = rig(wf, root);
    let mut config = omni_core::config::AppConfig::default();
    config.experimental.ingest_copy_path = dalet.to_string_lossy().into_owned();
    let state = AppState::new(r.repo.clone(), config, r._root.path().join("config.json"));
    r.ctx.performance = Some(state.clone());
    r.run_sweep_task().await;
    assert!(ours.exists(), "swept with the setting off");
    state.config.write().await.experimental.ingest_copy_enabled = true;
    r.run_sweep_task().await;
    assert!(!ours.exists(), "not swept with the setting on");
    assert!(landed.exists());
}
