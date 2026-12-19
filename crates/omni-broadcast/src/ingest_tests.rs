//! «Έγινε ingest» (P18.28): the move into `Ingested\`, its refusals, and
//! what a crash, a second press or an open file leave behind.

use super::*;
use omni_core::models::{Job, JobStatus, NewJob};
use omni_core::repository::DEFAULT_DEDUP_WINDOW_HOURS;

const OWNER: &str = "host:1:0";
const ACTOR: &str = "mcr-test";

struct Rig {
    dir: tempfile::TempDir,
    repo: Repository,
    wf: PathBuf,
    day: PathBuf,
}

fn rig() -> Rig {
    let dir = tempfile::tempdir().unwrap();
    let wf = dir.path().join("watch");
    let day = wf.join("ANNA_2026-12-11");
    std::fs::create_dir_all(&day).unwrap();
    let repo = Repository::new(dir.path().join("omni.db")).unwrap();
    Rig { dir, repo, wf, day }
}

impl Rig {
    fn queue(&self, n: usize) -> i64 {
        let new = NewJob::new(format!("https://example.gr/v/{n}"), format!("{n}_ANNA_CLIP"), "ANNA");
        self.repo.enqueue(&new, DEFAULT_DEDUP_WINDOW_HOURS).unwrap().job_id()
    }

    /// A job delivered, as a worker records it, to `path` (written with `bytes`).
    fn delivered_at(&self, n: usize, path: &Path, bytes: &[u8]) -> i64 {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(path, bytes).unwrap();
        let id = self.queue(n);
        assert!(self.repo.lease_job_by_id(id, OWNER, 120).unwrap());
        assert!(self.repo.set_delivered_file(id, OWNER, &path.to_string_lossy(), 12.0).unwrap());
        assert!(self.repo.finish(id, OWNER, JobStatus::Completed, None, None, Some(&path.to_string_lossy())).unwrap());
        id
    }

    /// A job delivered into the day folder as `{n}_ANNA_CLIP.mxf`.
    fn delivered(&self, n: usize, bytes: &[u8]) -> (i64, PathBuf) {
        let path = self.day.join(format!("{n}_ANNA_CLIP.mxf"));
        (self.delivered_at(n, &path, bytes), path)
    }

    fn row(&self, id: i64) -> Job {
        self.repo.get_job(id).unwrap().unwrap()
    }

    async fn press(&self, id: i64) -> IngestOutcome {
        mark_ingested(&self.repo, id, ACTOR, &self.wf, |_| {}).await.unwrap()
    }

    async fn undo(&self, id: i64) -> UningestOutcome {
        unmark_ingested(&self.repo, id, ACTOR, &self.wf, |_| {}).await.unwrap()
    }
}

fn audit_has(repo: &Repository, needle: &str) -> bool {
    repo.get_recent_audit_logs(50).unwrap().iter().any(|a| a.message.contains(needle))
}

fn names(dir: &Path) -> Vec<String> {
    let mut v: Vec<String> = std::fs::read_dir(dir)
        .map(|it| it.flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect())
        .unwrap_or_default();
    v.sort();
    v
}

/// T1. Negative control: skip `finish_ingest` in `finish_moved` → the row assertions fail.
#[tokio::test]
async fn ingest_moves_the_file_into_ingested_and_records_it() {
    let r = rig();
    let (id, old) = r.delivered(1, b"THE_DELIVERED_MXF");
    let to = r.day.join(INGESTED_DIR).join("1_ANNA_CLIP.mxf");

    let out = r.press(id).await;

    assert_eq!(out, IngestOutcome::Moved { from: old.clone(), to: to.clone(), suffixed: false });
    assert!(!old.exists(), "the file is still in the day folder");
    assert_eq!(std::fs::read(&to).unwrap(), b"THE_DELIVERED_MXF");
    let row = r.row(id);
    assert_eq!(row.status, JobStatus::Completed);
    assert_eq!(row.file_path.as_deref(), Some(to.to_string_lossy().as_ref()));
    assert_eq!(row.ingest_from.as_deref(), Some(old.to_string_lossy().as_ref()));
    assert!(row.ingested_at.is_some());
    assert_eq!(row.ingested_by.as_deref(), Some(ACTOR));
    assert!(row.ingest_to.is_none(), "the intent was left");
    let events = r.repo.recent_job_events(id, 10).unwrap();
    assert!(events.iter().any(|e| e.message.contains("Ingest done by mcr-test") && e.message.contains("Ingested")), "{events:?}");
    assert!(audit_has(&r.repo, &format!("Ingest done Job #{id} by mcr-test")));
    // The folder now shows only what waits.
    assert_eq!(names(&r.day), vec![INGESTED_DIR.to_string()]);
    assert_eq!(r.press(id).await, IngestOutcome::AlreadyIngested);
}

/// Lead decision 1: with day folders off, the file at the top level moves
/// into `<watchfolder>\Ingested\`.
#[tokio::test]
async fn a_file_at_the_top_level_moves_into_the_top_level_ingested() {
    let r = rig();
    let old = r.wf.join("2_ANNA_CLIP.mxf");
    let id = r.delivered_at(2, &old, b"TOP");
    let to = r.wf.join(INGESTED_DIR).join("2_ANNA_CLIP.mxf");
    assert_eq!(r.press(id).await, IngestOutcome::Moved { from: old.clone(), to: to.clone(), suffixed: false });
    assert_eq!(std::fs::read(&to).unwrap(), b"TOP");
    assert!(!old.exists());
}

/// T2. Negative control: `std::fs::rename` instead of `rename_no_replace` → the person's file is replaced.
#[tokio::test]
async fn a_name_taken_in_ingested_gets_n_and_nothing_is_overwritten() {
    let r = rig();
    let (id, old) = r.delivered(3, b"OURS");
    let ingested = r.day.join(INGESTED_DIR);
    std::fs::create_dir_all(&ingested).unwrap();
    std::fs::write(ingested.join("3_ANNA_CLIP.mxf"), b"PERSON").unwrap();
    std::fs::write(ingested.join("3_ANNA_CLIP_2.mxf"), b"PERSON2").unwrap();

    let out = r.press(id).await;

    let to = ingested.join("3_ANNA_CLIP_3.mxf");
    assert_eq!(out, IngestOutcome::Moved { from: old, to: to.clone(), suffixed: true });
    assert_eq!(std::fs::read(ingested.join("3_ANNA_CLIP.mxf")).unwrap(), b"PERSON");
    assert_eq!(std::fs::read(ingested.join("3_ANNA_CLIP_2.mxf")).unwrap(), b"PERSON2");
    assert_eq!(std::fs::read(&to).unwrap(), b"OURS");
}

/// The same, when the name is taken between the look and the rename: the
/// rename itself refuses, and the next name is used.
#[tokio::test]
async fn a_name_taken_during_the_press_is_never_replaced() {
    let r = rig();
    let (id, _old) = r.delivered(4, b"OURS");
    let ingested = r.day.join(INGESTED_DIR);
    let mut first = true;
    let out = mark_ingested_with(&r.repo, id, ACTOR, &r.wf, INGEST_TIMEOUT, move |step, to| {
        if step == Step::BeforeRename && first {
            first = false;
            std::fs::write(to, b"APPEARED").unwrap();
        }
        Ok(())
    }, |_| {})
    .await
    .unwrap();
    assert!(matches!(out, IngestOutcome::Moved { suffixed: true, .. }), "{out:?}");
    assert_eq!(std::fs::read(ingested.join("4_ANNA_CLIP.mxf")).unwrap(), b"APPEARED");
    assert_eq!(std::fs::read(ingested.join("4_ANNA_CLIP_2.mxf")).unwrap(), b"OURS");
}

/// T3.
#[tokio::test]
async fn a_file_gone_from_its_folder_is_marked_and_nothing_is_touched() {
    let r = rig();
    let (id, old) = r.delivered(5, b"X");
    std::fs::remove_file(&old).unwrap();

    assert_eq!(r.press(id).await, IngestOutcome::MarkedMissing { path: old.clone() });

    assert!(!r.day.join(INGESTED_DIR).exists(), "an Ingested folder was made for nothing");
    let row = r.row(id);
    assert_eq!(row.file_path.as_deref(), Some(old.to_string_lossy().as_ref()));
    assert!(row.ingested_at.is_some() && row.ingest_from.is_none() && row.ingest_to.is_none());
    // «Αναίρεση» takes the mark back and moves nothing.
    assert_eq!(r.undo(id).await, UningestOutcome::ClearedLeftInPlace { at: old, why: LeftWhy::NothingMoved });
    assert!(r.row(id).ingested_at.is_none());
}

/// T4. A file held open without delete sharing (Dalet or Explorer copying
/// it) is not moved, and nothing changes. Negative control: treat error 32
/// as a success → the outcome is not `InUse`.
#[cfg(windows)]
#[tokio::test]
async fn an_open_file_is_not_moved_and_nothing_changes() {
    use std::os::windows::fs::OpenOptionsExt;
    let r = rig();
    let (id, old) = r.delivered(6, b"BEING_COPIED");
    // FILE_SHARE_READ only: std's default would allow the rename.
    let handle = std::fs::OpenOptions::new().read(true).share_mode(1).open(&old).unwrap();

    let out = r.press(id).await;

    assert!(matches!(out, IngestOutcome::InUse(_)), "{out:?}");
    assert!(old.exists());
    assert!(names(&r.day.join(INGESTED_DIR)).is_empty());
    let row = r.row(id);
    assert!(row.ingested_at.is_none() && row.ingest_to.is_none() && row.ingest_from.is_none());
    assert_eq!(row.file_path.as_deref(), Some(old.to_string_lossy().as_ref()));

    drop(handle);
    assert!(matches!(r.press(id).await, IngestOutcome::Moved { .. }));
}

/// T5. A folder that cannot be read is not "the file is gone".
#[tokio::test]
async fn an_unreadable_folder_changes_nothing() {
    let r = rig();
    let (id, old) = r.delivered(7, b"X");
    // The whole day folder vanishes (a share that dropped looks like this, or worse).
    std::fs::remove_file(&old).unwrap();
    std::fs::remove_dir(&r.day).unwrap();

    let out = r.press(id).await;

    assert!(matches!(out, IngestOutcome::Unreachable(_)), "{out:?}");
    let row = r.row(id);
    assert!(row.ingested_at.is_none() && row.ingest_to.is_none());
    assert_eq!(row.file_path.as_deref(), Some(old.to_string_lossy().as_ref()));
}

/// T6. Only a file of the current watchfolder (top level or one day folder)
/// moves. Negative control: drop the `in_watchfolder` check in `movable`.
#[tokio::test]
async fn a_path_outside_the_watchfolder_is_refused() {
    let r = rig();
    let elsewhere = r.dir.path().join("elsewhere").join("8_ANNA_CLIP.mxf");
    let sub = r.wf.join("sub").join("9_ANNA_CLIP.mxf");
    let deeper = r.day.join("deeper").join("10_ANNA_CLIP.mxf");
    let dotted = r.day.join("..").join("ANNA_2026-12-11").join("11_ANNA_CLIP.mxf");
    let staging = r.day.join(".12_ANNA_CLIP.mxf.tmp");
    let cases = [(8, &elsewhere), (9, &sub), (10, &deeper), (11, &dotted), (12, &staging)];
    for (n, path) in cases {
        let id = r.delivered_at(n, path, b"NOT_OURS_TO_MOVE");
        assert_eq!(r.press(id).await, IngestOutcome::OutsideRoot, "{path:?}");
        assert_eq!(std::fs::read(path).unwrap(), b"NOT_OURS_TO_MOVE");
        assert!(r.row(id).ingested_at.is_none());
        let parent = path.parent().unwrap();
        assert!(!parent.join(INGESTED_DIR).exists(), "{path:?}");
    }
}

/// T8. A crash between the rename and the row write leaves the intent; a
/// restart keeps the job COMPLETED, and the next press finishes the move
/// from what the folder shows. Negative control: ignore `ingest_to` in the
/// press → it answers `MarkedMissing`.
#[tokio::test]
async fn a_crash_between_the_rename_and_the_record_is_completed_by_the_next_press() {
    let r = rig();
    let (id, old) = r.delivered(13, b"MOVED_THEN_CRASHED");
    let to = r.day.join(INGESTED_DIR).join("13_ANNA_CLIP.mxf");

    let err = mark_ingested_with(&r.repo, id, ACTOR, &r.wf, INGEST_TIMEOUT, |step, _| match step {
        Step::AfterRename => Err(anyhow::anyhow!("the service stopped")),
        Step::BeforeRename => Ok(()),
    }, |_| {})
    .await
    .unwrap_err();
    assert!(err.to_string().contains("the service stopped"));
    assert!(!old.exists() && to.exists(), "the rename did not happen");
    let row = r.row(id);
    assert_eq!(row.ingest_to.as_deref(), Some(to.to_string_lossy().as_ref()));
    assert!(row.ingested_at.is_none());

    // The restart: a new Repository on the same file, and the start-up recovery.
    let db = r.dir.path().join("omni.db");
    let reopened = Repository::new(&db).unwrap();
    reopened.recover_on_startup_report("host").unwrap();
    assert_eq!(reopened.get_job(id).unwrap().unwrap().status, JobStatus::Completed);

    let out = mark_ingested(&reopened, id, ACTOR, &r.wf, |_| {}).await.unwrap();

    assert_eq!(out, IngestOutcome::Moved { from: old.clone(), to: to.clone(), suffixed: false });
    let row = reopened.get_job(id).unwrap().unwrap();
    assert_eq!(row.file_path.as_deref(), Some(to.to_string_lossy().as_ref()));
    assert_eq!(row.ingest_from.as_deref(), Some(old.to_string_lossy().as_ref()));
    assert!(row.ingested_at.is_some() && row.ingest_to.is_none());
    assert_eq!(names(&r.day.join(INGESTED_DIR)), vec!["13_ANNA_CLIP.mxf".to_string()], "a second file");
    assert_eq!(std::fs::read(&to).unwrap(), b"MOVED_THEN_CRASHED");
}

/// A crash after the intent but before the rename: the next press finds the
/// file in place, drops the stale intent and moves it once.
#[tokio::test]
async fn an_intent_without_a_rename_is_dropped_and_the_press_goes_on() {
    let r = rig();
    let (id, old) = r.delivered(14, b"X");
    let stale = r.day.join(INGESTED_DIR).join("14_ANNA_CLIP.mxf");
    assert!(r.repo.set_ingest_intent(id, &old.to_string_lossy(), &stale.to_string_lossy()).unwrap());
    assert!(matches!(r.press(id).await, IngestOutcome::Moved { suffixed: false, .. }));
    assert!(stale.exists() && !old.exists());
    assert!(r.row(id).ingest_to.is_none());
}

/// T9 (H2, H3). Two presses at once move once: the second is `Busy` while
/// the first works, even after the first one's caller gave up (`Pending`).
/// When that late move ends, its `late` gets the outcome (F5: the desk is
/// refreshed then). Negative controls: drop the claim (`IngestClaim::try_new`
/// always succeeds) → the second press is not `Busy`; never call `late` in
/// `run_blocking` → no late outcome arrives.
#[tokio::test]
async fn two_presses_at_once_move_once() {
    let r = rig();
    let (id, _old) = r.delivered(15, b"ONCE");
    let (reached_tx, reached_rx) = std::sync::mpsc::channel::<()>();
    let (go_tx, go_rx) = std::sync::mpsc::channel::<()>();
    let (late_tx, late_rx) = std::sync::mpsc::channel::<IngestOutcome>();
    let repo = r.repo.clone();
    let wf = r.wf.clone();
    // The first press pauses before its rename, past its own 100 ms limit.
    let first = tokio::spawn(async move {
        mark_ingested_with(&repo, id, ACTOR, &wf, Duration::from_millis(100), move |step, _| {
            if step == Step::BeforeRename {
                reached_tx.send(()).unwrap();
                go_rx.recv().unwrap();
            }
            Ok(())
        }, move |out| late_tx.send(out.clone()).unwrap())
        .await
        .unwrap()
    });
    tokio::task::spawn_blocking(move || reached_rx.recv().unwrap()).await.unwrap();

    assert_eq!(r.press(id).await, IngestOutcome::Busy, "a second press ran beside the first");
    assert_eq!(r.undo(id).await, UningestOutcome::Busy, "an undo ran beside the press");
    assert_eq!(first.await.unwrap(), IngestOutcome::Pending, "the first press answered within its limit");
    assert_eq!(r.press(id).await, IngestOutcome::Busy, "the claim went with the caller, not with the work");

    go_tx.send(()).unwrap();
    // The work ends by itself and releases the claim.
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    let third = loop {
        let out = r.press(id).await;
        if out != IngestOutcome::Busy || std::time::Instant::now() > deadline {
            break out;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    };
    assert_eq!(third, IngestOutcome::AlreadyIngested);
    assert_eq!(names(&r.day.join(INGESTED_DIR)), vec!["15_ANNA_CLIP.mxf".to_string()]);
    assert!(r.row(id).ingested_at.is_some());
    let late = tokio::task::spawn_blocking(move || late_rx.recv_timeout(Duration::from_secs(5))).await.unwrap();
    assert!(matches!(late, Ok(IngestOutcome::Moved { .. })), "the late move was not reported: {late:?}");
}

/// F5. A panic in the work is a failure answer, never "pending"; the claim
/// goes with it, and the next press moves the file once. Negative control:
/// map `Ran::Panicked` to `Pending` → the first assertion fails.
#[tokio::test]
async fn a_panic_in_the_move_is_a_failure_not_pending() {
    let r = rig();
    let (id, old) = r.delivered(16, b"P");
    let out = mark_ingested_with(&r.repo, id, ACTOR, &r.wf, INGEST_TIMEOUT, |step, _| {
        if step == Step::BeforeRename {
            panic!("a test panic before the rename");
        }
        Ok(())
    }, |_| {})
    .await
    .unwrap();
    assert!(matches!(out, IngestOutcome::Failed(_)), "{out:?}");
    assert!(old.exists() && r.row(id).ingested_at.is_none());
    // Not Busy: the claim went with the work; the stale intent is dropped.
    assert!(matches!(r.press(id).await, IngestOutcome::Moved { suffixed: false, .. }));
    assert_eq!(names(&r.day.join(INGESTED_DIR)), vec!["16_ANNA_CLIP.mxf".to_string()]);

    let out = unmark_ingested_with(&r.repo, id, ACTOR, &r.wf, INGEST_TIMEOUT, |_, _| panic!("a test panic in the undo"), |_| {})
        .await
        .unwrap();
    assert!(matches!(out, UningestOutcome::Failed(_)), "{out:?}");
    assert!(r.row(id).ingested_at.is_some(), "a panicked undo changed the row");
}

/// T10. Only a job the system delivered is moved; every other one is
/// refused in Rust, whatever its row says about a file.
#[tokio::test]
async fn refused_without_a_delivered_file() {
    let r = rig();
    let file = |n: usize| {
        let p = r.day.join(format!("{n}_ANNA_CLIP.mxf"));
        std::fs::write(&p, b"A_FILE_THAT_IS_THERE").unwrap();
        p
    };
    let mut ids = Vec::new();
    // Waiting.
    ids.push(r.queue(20));
    // Running, and running with its delivery marker (R2: result unknown).
    let running = r.queue(21);
    assert!(r.repo.lease_job_by_id(running, OWNER, 120).unwrap());
    ids.push(running);
    let marked = r.queue(22);
    assert!(r.repo.lease_job_by_id(marked, "host:2:0", 120).unwrap());
    let p = file(22);
    assert!(r.repo.mark_delivering(marked, "host:2:0", &p.to_string_lossy(), 20).unwrap());
    ids.push(marked);
    // Ended without a delivery, each with a path in its row.
    for (n, status) in [(23, JobStatus::Failed), (24, JobStatus::RequiresReview), (25, JobStatus::AwaitingApproval)] {
        let id = r.queue(n);
        assert!(r.repo.lease_job_by_id(id, OWNER, 120).unwrap());
        assert!(r.repo.finish(id, OWNER, status, None, None, Some(&file(n).to_string_lossy())).unwrap());
        ids.push(id);
    }
    // Put into Dalet by hand (COMPLETED_MANUAL).
    let manual = r.queue(26);
    assert!(r.repo.lease_job_by_id(manual, OWNER, 120).unwrap());
    assert!(r.repo.finish(manual, OWNER, JobStatus::RequiresReview, None, None, Some(&file(26).to_string_lossy())).unwrap());
    assert!(r.repo.mark_completed_manually(manual).unwrap());
    ids.push(manual);
    // Cancelled, and marked done (P18.17).
    let cancelled = r.queue(27);
    r.repo.cancel_job(cancelled).unwrap();
    ids.push(cancelled);
    let done = r.queue(28);
    r.repo.mark_job_done(done, ACTOR).unwrap();
    ids.push(done);
    // Completed with no file recorded.
    let nofile = r.queue(29);
    assert!(r.repo.lease_job_by_id(nofile, OWNER, 120).unwrap());
    assert!(r.repo.finish(nofile, OWNER, JobStatus::Completed, None, None, None).unwrap());
    ids.push(nofile);

    for id in ids {
        let before = r.row(id);
        assert_eq!(r.press(id).await, IngestOutcome::NoFile, "#{id} {:?}", before.status);
        let after = r.row(id);
        assert_eq!((after.status, after.file_path.clone(), after.ingested_at), (before.status, before.file_path.clone(), None));
        assert!(after.ingest_to.is_none());
    }
    assert!(!r.day.join(INGESTED_DIR).exists(), "a refused job made a move");
    assert_eq!(r.press(999_999).await, IngestOutcome::NoFile);
}

/// T11. «Αναίρεση» moves the file back when its old name is free, and never
/// over a file a person put there.
#[tokio::test]
async fn undo_moves_back_or_says_where_the_file_is() {
    let r = rig();
    let ingested = r.day.join(INGESTED_DIR);

    // Back when free.
    let (a, a_old) = r.delivered(30, b"A");
    assert!(matches!(r.press(a).await, IngestOutcome::Moved { .. }));
    assert_eq!(r.undo(a).await, UningestOutcome::MovedBack { to: a_old.clone() });
    assert_eq!(std::fs::read(&a_old).unwrap(), b"A");
    let row = r.row(a);
    assert_eq!(row.file_path.as_deref(), Some(a_old.to_string_lossy().as_ref()));
    assert!(row.ingested_at.is_none() && row.ingest_from.is_none() && row.ingested_by.is_none());
    assert!(ingested.is_dir(), "the Ingested folder was removed");
    assert!(audit_has(&r.repo, &format!("Ingest undone Job #{a} by mcr-test")));
    assert_eq!(r.undo(a).await, UningestOutcome::NotIngested);
    // And again: the press works after an undo.
    assert!(matches!(r.press(a).await, IngestOutcome::Moved { .. }));

    // The old name taken by a person (F1): refused, both files untouched, and
    // the mark stays, so the desk and the folder agree. Negative control: clear
    // the mark in `keep` → the row assertions fail.
    let (b, b_old) = r.delivered(31, b"OURS");
    assert!(matches!(r.press(b).await, IngestOutcome::Moved { .. }));
    std::fs::write(&b_old, b"PERSON").unwrap();
    let b_now = ingested.join("31_ANNA_CLIP.mxf");
    assert_eq!(r.undo(b).await, UningestOutcome::Kept { at: b_now.clone(), why: KeptWhy::NameTaken });
    assert_eq!(std::fs::read(&b_old).unwrap(), b"PERSON");
    assert_eq!(std::fs::read(&b_now).unwrap(), b"OURS");
    let row = r.row(b);
    assert!(row.ingested_at.is_some() && row.ingest_from.is_some(), "the mark went with the file left in Ingested");
    assert_eq!(row.file_path.as_deref(), Some(b_now.to_string_lossy().as_ref()));
    assert_eq!(r.press(b).await, IngestOutcome::AlreadyIngested);
    assert!(!audit_has(&r.repo, &format!("Ingest undone Job #{b}")));

    // Gone from both places: cleared, nothing touched.
    let (c, _c_old) = r.delivered(32, b"C");
    assert!(matches!(r.press(c).await, IngestOutcome::Moved { .. }));
    let c_now = ingested.join("32_ANNA_CLIP.mxf");
    std::fs::remove_file(&c_now).unwrap();
    assert_eq!(r.undo(c).await, UningestOutcome::ClearedLeftInPlace { at: c_now, why: LeftWhy::Gone });

    // A crash after the move back: the next undo finds it done.
    let (d, d_old) = r.delivered(33, b"D");
    assert!(matches!(r.press(d).await, IngestOutcome::Moved { .. }));
    rename_no_replace(&ingested.join("33_ANNA_CLIP.mxf"), &d_old).unwrap();
    assert_eq!(r.undo(d).await, UningestOutcome::MovedBack { to: d_old.clone() });
    assert_eq!(r.row(d).file_path.as_deref(), Some(d_old.to_string_lossy().as_ref()));
}

/// F1. After the watchfolder setting changed, «Αναίρεση» refuses: the file
/// stays in `Ingested\`, the mark stays, and a press answers AlreadyIngested.
#[tokio::test]
async fn an_undo_after_the_watchfolder_changed_keeps_the_mark_and_the_file() {
    let r = rig();
    let (id, old) = r.delivered(36, b"STAYS");
    assert!(matches!(r.press(id).await, IngestOutcome::Moved { .. }));
    let now = r.day.join(INGESTED_DIR).join("36_ANNA_CLIP.mxf");
    let other = r.dir.path().join("watch-new");
    std::fs::create_dir_all(&other).unwrap();
    let out = unmark_ingested(&r.repo, id, ACTOR, &other, |_| {}).await.unwrap();
    assert_eq!(out, UningestOutcome::Kept { at: now.clone(), why: KeptWhy::Outside });
    assert!(now.exists() && !old.exists());
    let row = r.row(id);
    assert!(row.ingested_at.is_some(), "the mark went with the file left in Ingested");
    assert_eq!(row.file_path.as_deref(), Some(now.to_string_lossy().as_ref()));
    assert_eq!(mark_ingested(&r.repo, id, ACTOR, &other, |_| {}).await.unwrap(), IngestOutcome::AlreadyIngested);
}

/// F2. An undo racing a «Νέα λήψη»: the file goes back, the job no longer has
/// a mark to take back; the answer says where the file is and the audit
/// warns. Negative control: drop the `log_audit` in `moved_back` → fails.
#[tokio::test]
async fn an_undo_racing_a_redownload_says_where_the_file_went() {
    let r = rig();
    let (id, old) = r.delivered(37, b"BACK");
    assert!(matches!(r.press(id).await, IngestOutcome::Moved { .. }));
    let repo = r.repo.clone();
    let out = unmark_ingested_with(&r.repo, id, ACTOR, &r.wf, INGEST_TIMEOUT, move |step, _| {
        if step == Step::BeforeRename {
            assert!(repo.redownload_job(id).unwrap());
        }
        Ok(())
    }, |_| {})
    .await
    .unwrap();
    assert_eq!(out, UningestOutcome::MovedBackJobChanged { to: old.clone() });
    assert_eq!(std::fs::read(&old).unwrap(), b"BACK");
    let row = r.row(id);
    assert_eq!(row.status, JobStatus::Pending);
    assert!(row.ingested_at.is_none() && row.file_path.is_none());
    assert!(audit_has(&r.repo, &format!("Ingest undo of Job #{id} by {ACTOR}")), "the race was not audited");
}

/// F3 (iii). A «Νέα λήψη» between the intent and the rename: the file is in
/// `Ingested\` (what MCR asked), the job is not marked, the audit warns.
/// Negative control: drop the `log_audit` in `finish_moved` → fails.
#[tokio::test]
async fn a_redownload_during_the_press_leaves_the_file_moved_and_the_job_unmarked() {
    let r = rig();
    let (id, old) = r.delivered(38, b"RACE");
    let repo = r.repo.clone();
    let out = mark_ingested_with(&r.repo, id, ACTOR, &r.wf, INGEST_TIMEOUT, move |step, _| {
        if step == Step::BeforeRename {
            assert!(repo.redownload_job(id).unwrap());
        }
        Ok(())
    }, |_| {})
    .await
    .unwrap();
    assert_eq!(out, IngestOutcome::NoFile, "{out:?}");
    let now = r.day.join(INGESTED_DIR).join("38_ANNA_CLIP.mxf");
    assert!(now.exists() && !old.exists());
    let row = r.row(id);
    assert!(row.ingested_at.is_none() && row.ingest_to.is_none() && row.status == JobStatus::Pending);
    assert!(audit_has(&r.repo, &format!("Ingest of Job #{id} by {ACTOR}")), "the race was not audited");
}

/// F3 (ii). `Ingested` exists as a plain file: refused as an unusable folder,
/// nothing moves, the row is unchanged.
#[tokio::test]
async fn an_ingested_file_in_place_of_the_folder_is_refused() {
    let r = rig();
    let (id, old) = r.delivered(39, b"Y");
    std::fs::write(r.day.join(INGESTED_DIR), b"NOT A FOLDER").unwrap();
    assert_eq!(r.press(id).await, IngestOutcome::FolderUnusable { folder: r.day.clone() });
    assert!(old.exists());
    assert_eq!(std::fs::read(r.day.join(INGESTED_DIR)).unwrap(), b"NOT A FOLDER");
    let row = r.row(id);
    assert!(row.ingested_at.is_none() && row.ingest_to.is_none());
}

/// F3 (i). `Ingested` is a junction (to a folder elsewhere): refused, nothing
/// moves. Negative control: replace the `real_dir` check with
/// `std::fs::metadata(&dest_dir).is_ok_and(|m| m.is_dir())` (follows the
/// junction) → the file moves through the junction.
#[cfg(windows)]
#[tokio::test]
async fn an_ingested_junction_is_refused() {
    let r = rig();
    let (id, old) = r.delivered(40, b"Z");
    let elsewhere = r.dir.path().join("elsewhere");
    std::fs::create_dir_all(&elsewhere).unwrap();
    let link = r.day.join(INGESTED_DIR);
    let cmd = omni_core::paths::system_tool("cmd.exe").unwrap();
    let made = std::process::Command::new(cmd)
        .args(["/c", "mklink", "/J"])
        .arg(&link)
        .arg(&elsewhere)
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false);
    if !made {
        eprintln!("WARNING: an_ingested_junction_is_refused skipped: mklink /J failed here");
        return;
    }
    assert_eq!(r.press(id).await, IngestOutcome::FolderUnusable { folder: r.day.clone() });
    assert!(old.exists());
    assert!(names(&elsewhere).is_empty(), "the file went through the junction");
    assert!(r.row(id).ingested_at.is_none());
    std::fs::remove_dir(&link).unwrap();
}

/// T11b. An undo while the moved file is open is refused and changes nothing.
#[cfg(windows)]
#[tokio::test]
async fn an_undo_of_an_open_file_changes_nothing() {
    use std::os::windows::fs::OpenOptionsExt;
    let r = rig();
    let (id, old) = r.delivered(34, b"E");
    assert!(matches!(r.press(id).await, IngestOutcome::Moved { .. }));
    let now = r.day.join(INGESTED_DIR).join("34_ANNA_CLIP.mxf");
    let handle = std::fs::OpenOptions::new().read(true).share_mode(1).open(&now).unwrap();
    assert!(matches!(r.undo(id).await, UningestOutcome::InUse(_)));
    assert!(now.exists() && !old.exists());
    assert!(r.row(id).ingested_at.is_some());
    drop(handle);
}

/// Archive, removal and a re-download of an ingested job leave the file in
/// `Ingested\`; a re-download clears the mark and the next delivery cannot
/// reuse the name (`delivery::pick_free_name`).
#[tokio::test]
async fn archive_and_redownload_of_an_ingested_job_leave_the_file() {
    let r = rig();
    let (id, _old) = r.delivered(35, b"KEEP");
    assert!(matches!(r.press(id).await, IngestOutcome::Moved { .. }));
    let now = r.day.join(INGESTED_DIR).join("35_ANNA_CLIP.mxf");

    assert!(matches!(r.repo.archive_job(id).unwrap(), omni_core::repository::JobArchiveOutcome::Archived { .. }));
    assert!(r.repo.restore_job(id).unwrap());
    assert!(r.repo.redownload_job(id).unwrap());
    assert_eq!(std::fs::read(&now).unwrap(), b"KEEP");
    let row = r.row(id);
    assert!(row.ingested_at.is_none() && row.ingest_from.is_none() && row.ingested_by.is_none() && row.ingest_to.is_none());
    assert_eq!(r.press(id).await, IngestOutcome::NoFile, "a job running again was ingested");
}

/// P18.28b (B). A's file left `Ingested\` by hand and job B was delivered
/// under A's freed old name: «Αναίρεση» on A takes the mark back as "gone"
/// and never records B's file as A's, so a later press on A cannot move B's
/// file away. Negative control: drop the `newer_job_owns` arm on
/// `(Seen::Missing, Seen::File)` in the undo → the undo answers
/// `MovedBack { to: a_old }` and A's `file_path == a_old`.
#[tokio::test]
async fn an_undo_never_takes_another_jobs_file_of_the_same_name() {
    let r = rig();
    let (a, a_old) = r.delivered(50, b"A_FILE");
    assert!(matches!(r.press(a).await, IngestOutcome::Moved { .. }));
    let a_now = r.day.join(INGESTED_DIR).join("50_ANNA_CLIP.mxf");
    std::fs::remove_file(&a_now).unwrap();
    let b = r.delivered_at(51, &a_old, b"B_FILE");

    assert_eq!(r.undo(a).await, UningestOutcome::ClearedLeftInPlace { at: a_now.clone(), why: LeftWhy::Gone });

    assert_eq!(std::fs::read(&a_old).unwrap(), b"B_FILE");
    let row_a = r.row(a);
    assert_eq!(row_a.file_path.as_deref(), Some(a_now.to_string_lossy().as_ref()));
    assert!(row_a.ingested_at.is_none());
    let row_b = r.row(b);
    assert_eq!(row_b.file_path.as_deref(), Some(a_old.to_string_lossy().as_ref()));
    assert!(row_b.ingested_at.is_none() && row_b.ingest_from.is_none());

    let out = r.press(a).await;
    assert!(!matches!(out, IngestOutcome::Moved { .. }), "{out:?}");
    assert_eq!(out, IngestOutcome::OutsideRoot);
    assert_eq!(std::fs::read(&a_old).unwrap(), b"B_FILE");
    let again = r.row(b);
    assert_eq!((again.file_path, again.ingested_at, again.ingest_from), (row_b.file_path, None, None));
}

/// P18.28b (B, T-B3). A's file left `Ingested\` by hand; job B was delivered
/// under A's freed old name and pressed into the same `Ingested\` name. The
/// undo on A never moves B's file back as A's; B keeps its file and mark,
/// and B's own undo still moves it back (A's unmarked row naming the path
/// does not count). Negative controls: drop the `newer_job_owns` arm on
/// `(Seen::File, Seen::Missing)` → A answers `MovedBack`; list unmarked rows
/// too for `Place::Ingested` (`ingested_only` false) → B's undo answers `Gone`.
#[tokio::test]
async fn an_undo_never_moves_back_another_jobs_ingested_file() {
    let r = rig();
    let (a, a_old) = r.delivered(56, b"A_FILE");
    let a_now = r.day.join(INGESTED_DIR).join("56_ANNA_CLIP.mxf");
    assert_eq!(r.press(a).await, IngestOutcome::Moved { from: a_old.clone(), to: a_now.clone(), suffixed: false });
    std::fs::remove_file(&a_now).unwrap();
    let b = r.delivered_at(57, &a_old, b"B_FILE");
    assert_eq!(r.press(b).await, IngestOutcome::Moved { from: a_old.clone(), to: a_now.clone(), suffixed: false });
    let b_before = r.row(b);

    assert_eq!(r.undo(a).await, UningestOutcome::ClearedLeftInPlace { at: a_now.clone(), why: LeftWhy::Gone });

    assert_eq!(std::fs::read(&a_now).unwrap(), b"B_FILE");
    assert!(!a_old.exists(), "a file appeared in the watchfolder");
    assert_eq!(names(&r.day), vec![INGESTED_DIR.to_string()]);
    let row_a = r.row(a);
    assert!(row_a.ingested_at.is_none());
    assert_eq!(row_a.file_path.as_deref(), Some(a_now.to_string_lossy().as_ref()));
    let row_b = r.row(b);
    assert_eq!(
        (row_b.file_path.clone(), row_b.ingest_from.clone(), row_b.ingested_at, row_b.ingested_by.clone()),
        (b_before.file_path, b_before.ingest_from, b_before.ingested_at, b_before.ingested_by)
    );
    assert_eq!(row_b.file_path.as_deref(), Some(a_now.to_string_lossy().as_ref()));

    // B's own undo is untouched by A's unmarked row naming the same path.
    assert_eq!(r.undo(b).await, UningestOutcome::MovedBack { to: a_old.clone() });
    assert_eq!(std::fs::read(&a_old).unwrap(), b"B_FILE");
    assert!(!a_now.exists());
    let row_b = r.row(b);
    assert!(row_b.ingested_at.is_none());
    assert_eq!(row_b.file_path.as_deref(), Some(a_old.to_string_lossy().as_ref()));
}

/// P18.28b (B). A press of A stopped after its intent and before its rename;
/// A's file was deleted by hand, B was delivered under the same name and
/// pressed into the `Ingested\` name A's intent names. The next press on A
/// marks A's file missing and never records B's file as A's. Negative
/// control: drop the `newer_job_owns` guard in the intent branch → A
/// answers `Moved { from: old, to, .. }` and A's `file_path == to`.
#[tokio::test]
async fn a_press_after_a_crash_never_takes_another_jobs_file_from_ingested() {
    let r = rig();
    let (a, old) = r.delivered(52, b"A");
    let to = r.day.join(INGESTED_DIR).join("52_ANNA_CLIP.mxf");
    assert!(r.repo.set_ingest_intent(a, &old.to_string_lossy(), &to.to_string_lossy()).unwrap());
    std::fs::remove_file(&old).unwrap();
    let b = r.delivered_at(53, &old, b"B_FILE");
    assert_eq!(r.press(b).await, IngestOutcome::Moved { from: old.clone(), to: to.clone(), suffixed: false });

    assert_eq!(r.press(a).await, IngestOutcome::MarkedMissing { path: old.clone() });

    assert_eq!(std::fs::read(&to).unwrap(), b"B_FILE");
    let row_a = r.row(a);
    assert_eq!(row_a.file_path.as_deref(), Some(old.to_string_lossy().as_ref()));
    assert!(row_a.ingest_from.is_none() && row_a.ingest_to.is_none() && row_a.ingested_at.is_some());
    let row_b = r.row(b);
    assert_eq!(row_b.file_path.as_deref(), Some(to.to_string_lossy().as_ref()));
    assert_eq!(row_b.ingest_from.as_deref(), Some(old.to_string_lossy().as_ref()));
}

/// P18.28b (T-B4). A and B both marked, both recording the same names (A's
/// ingested file was deleted by hand, B took the freed names): the newer B
/// undoes first and its file goes back; the undo on A then moves nothing.
/// Negative control: make every other job newer in `newer_job_owns` (`_ =>
/// true` for every pair of times) → B's undo answers `Gone`.
#[tokio::test]
async fn the_newer_job_undoes_first_and_the_older_one_moves_nothing() {
    let r = rig();
    let (a, a_old) = r.delivered(62, b"A_FILE");
    let a_now = r.day.join(INGESTED_DIR).join("62_ANNA_CLIP.mxf");
    assert!(matches!(r.press(a).await, IngestOutcome::Moved { .. }));
    std::fs::remove_file(&a_now).unwrap();
    let b = r.delivered_at(63, &a_old, b"B_FILE");
    assert_eq!(r.press(b).await, IngestOutcome::Moved { from: a_old.clone(), to: a_now.clone(), suffixed: false });
    assert!(r.row(a).ingested_at.is_some() && r.row(b).ingested_at.is_some());

    assert_eq!(r.undo(b).await, UningestOutcome::MovedBack { to: a_old.clone() });
    assert_eq!(std::fs::read(&a_old).unwrap(), b"B_FILE");

    assert_eq!(r.undo(a).await, UningestOutcome::ClearedLeftInPlace { at: a_now.clone(), why: LeftWhy::Gone });
    assert_eq!(std::fs::read(&a_old).unwrap(), b"B_FILE");
    assert!(!a_now.exists());
    let (row_a, row_b) = (r.row(a), r.row(b));
    assert!(row_a.ingested_at.is_none() && row_b.ingested_at.is_none());
    assert_eq!(row_a.file_path.as_deref(), Some(a_now.to_string_lossy().as_ref()));
    assert_eq!(row_b.file_path.as_deref(), Some(a_old.to_string_lossy().as_ref()));
}

/// P18.28b (T-B5). A's file was deleted by hand and B, delivered later, took
/// its name: a press on the stale A answers as for a missing file and never
/// moves B's file; B's own press then moves it. Negative control: drop the
/// `newer_job_owns` arm on `look(&old)` in the press → A answers `Moved`.
#[tokio::test]
async fn a_press_on_a_stale_older_job_never_moves_the_newer_jobs_file() {
    let r = rig();
    let (a, old) = r.delivered(64, b"A");
    std::fs::remove_file(&old).unwrap();
    let b = r.delivered_at(65, &old, b"B_FILE");

    assert_eq!(r.press(a).await, IngestOutcome::MarkedMissing { path: old.clone() });
    assert_eq!(std::fs::read(&old).unwrap(), b"B_FILE");
    assert!(!r.day.join(INGESTED_DIR).exists());
    let row_a = r.row(a);
    assert!(row_a.ingested_at.is_some() && row_a.ingest_from.is_none());
    assert_eq!(row_a.file_path.as_deref(), Some(old.to_string_lossy().as_ref()));
    assert!(r.row(b).ingested_at.is_none());

    let to = r.day.join(INGESTED_DIR).join("64_ANNA_CLIP.mxf");
    assert_eq!(r.press(b).await, IngestOutcome::Moved { from: old.clone(), to: to.clone(), suffixed: false });
    assert_eq!(std::fs::read(&to).unwrap(), b"B_FILE");
}

/// P18.28b (T-B6). The newest job's press moves its file although an older
/// stale row names the same path. Negative control: make every other job
/// newer in `newer_job_owns` → B answers `MarkedMissing`.
#[tokio::test]
async fn a_press_on_the_newest_job_moves_despite_an_older_stale_row() {
    let r = rig();
    let (a, old) = r.delivered(66, b"A");
    std::fs::remove_file(&old).unwrap();
    let b = r.delivered_at(67, &old, b"B_FILE");
    let to = r.day.join(INGESTED_DIR).join("66_ANNA_CLIP.mxf");

    assert_eq!(r.press(b).await, IngestOutcome::Moved { from: old.clone(), to: to.clone(), suffixed: false });

    assert_eq!(std::fs::read(&to).unwrap(), b"B_FILE");
    let row_a = r.row(a);
    assert!(row_a.ingested_at.is_none());
    assert_eq!(row_a.file_path.as_deref(), Some(old.to_string_lossy().as_ref()));
}

/// P18.28b (T-B7). On a tie the higher id is the newer job. A delivery time
/// that cannot be read on either side: the higher id is the newer job. An
/// ingest time that cannot be read: the other job counts as newer (the safe
/// side), so nothing is moved. Negative controls: the id comparison reversed
/// (`o.id < id`, for the tie and the `Delivered` fallback) → the press on A
/// moves B's file; `Ingested` following the id too → B's undo moves back.
#[tokio::test]
async fn a_tie_or_an_unreadable_time_follows_the_id_or_the_safe_side() {
    let r = rig();
    let same = "2026-12-11T10:00:00.000Z";
    // A tie on the delivery time: B (the higher id) owns the path.
    let (a, a_old) = r.delivered(68, b"A");
    std::fs::remove_file(&a_old).unwrap();
    let b = r.delivered_at(69, &a_old, b"B_FILE");
    r.repo.set_ingest_times_raw(a, Some(same), None).unwrap();
    r.repo.set_ingest_times_raw(b, Some(same), None).unwrap();
    assert_eq!(r.press(a).await, IngestOutcome::MarkedMissing { path: a_old.clone() });
    assert_eq!(std::fs::read(&a_old).unwrap(), b"B_FILE");
    assert!(matches!(r.press(b).await, IngestOutcome::Moved { .. }), "the higher id lost the tie");

    // An unreadable delivery time (D's): the id decides. The lower id C moves
    // nothing; the higher id D (its own time unreadable) moves its file.
    let (c, c_old) = r.delivered(70, b"C");
    std::fs::remove_file(&c_old).unwrap();
    let d = r.delivered_at(71, &c_old, b"D_FILE");
    r.repo.set_ingest_times_raw(d, Some("not a time"), None).unwrap();
    assert_eq!(r.press(c).await, IngestOutcome::MarkedMissing { path: c_old.clone() });
    assert_eq!(std::fs::read(&c_old).unwrap(), b"D_FILE");
    let d_now = r.day.join(INGESTED_DIR).join("70_ANNA_CLIP.mxf");
    assert_eq!(r.press(d).await, IngestOutcome::Moved { from: c_old.clone(), to: d_now.clone(), suffixed: false });
    assert_eq!(std::fs::read(&d_now).unwrap(), b"D_FILE");

    // An undo whose move back a crash left unrecorded, with a higher-id row of
    // unreadable delivery time naming the old path: that job is the newer one,
    // so nothing is adopted.
    let (e, e_old) = r.delivered(72, b"E");
    assert!(matches!(r.press(e).await, IngestOutcome::Moved { .. }));
    let e_now = r.day.join(INGESTED_DIR).join("72_ANNA_CLIP.mxf");
    let g = r.delivered_at(73, &e_old, b"G");
    std::fs::remove_file(&e_old).unwrap();
    r.repo.set_ingest_times_raw(g, Some("not a time"), None).unwrap();
    rename_no_replace(&e_now, &e_old).unwrap();
    assert_eq!(r.undo(e).await, UningestOutcome::ClearedLeftInPlace { at: e_now.clone(), why: LeftWhy::Gone });
    assert_eq!(std::fs::read(&e_old).unwrap(), b"E");
    assert_eq!(r.row(e).file_path.as_deref(), Some(e_now.to_string_lossy().as_ref()));

    // An unreadable ingest time on the LOWER id H, both H and K marked on the
    // same `Ingested\` name: the safe side, so K's undo moves nothing back.
    let (h, h_old) = r.delivered(76, b"H");
    let h_now = r.day.join(INGESTED_DIR).join("76_ANNA_CLIP.mxf");
    assert!(matches!(r.press(h).await, IngestOutcome::Moved { .. }));
    std::fs::remove_file(&h_now).unwrap();
    let k = r.delivered_at(77, &h_old, b"K_FILE");
    assert_eq!(r.press(k).await, IngestOutcome::Moved { from: h_old.clone(), to: h_now.clone(), suffixed: false });
    r.repo.set_ingest_times_raw(h, None, Some("not a time")).unwrap();
    assert_eq!(r.undo(k).await, UningestOutcome::ClearedLeftInPlace { at: h_now.clone(), why: LeftWhy::Gone });
    assert_eq!(std::fs::read(&h_now).unwrap(), b"K_FILE");
    assert!(!h_old.exists());
}

/// P18.28b. The common case: an OLD row (lower id, no delivery time, as rows
/// from before delivery times were kept) names the same watchfolder path; the
/// newest job's press and undo work as at HEAD. Negative control: count a
/// missing delivery time as newer again (drop the `Delivered` id fallback) →
/// the press answers `MarkedMissing`.
#[tokio::test]
async fn an_old_row_without_a_delivery_time_never_blocks_the_newest_job() {
    let r = rig();
    let path = r.day.join("78_ANNA_CLIP.mxf");
    let old = r.queue(78);
    assert!(r.repo.lease_job_by_id(old, OWNER, 120).unwrap());
    assert!(r.repo.finish(old, OWNER, JobStatus::Failed, None, None, Some(&path.to_string_lossy())).unwrap());
    let old_row = r.row(old);
    assert!(old_row.delivered_at.is_none() && old_row.file_path.is_some());
    let new = r.delivered_at(79, &path, b"NEW");
    assert!(new > old);
    let to = r.day.join(INGESTED_DIR).join("78_ANNA_CLIP.mxf");

    assert_eq!(r.press(new).await, IngestOutcome::Moved { from: path.clone(), to: to.clone(), suffixed: false });
    assert_eq!(std::fs::read(&to).unwrap(), b"NEW");
    assert_eq!(r.undo(new).await, UningestOutcome::MovedBack { to: path.clone() });
    assert_eq!(std::fs::read(&path).unwrap(), b"NEW");
    assert!(r.row(new).ingested_at.is_none());
}

/// P18.28b. A re-download («Νέα λήψη») of an older job id counts with its new
/// delivery time: the older id delivered again after a newer id's file was
/// deleted by hand owns the name. Negative control: weigh by id alone in
/// `newer_job_owns` (`o.id > id`) → A answers `MarkedMissing`.
#[tokio::test]
async fn a_redownloaded_older_job_owns_its_new_delivery() {
    let r = rig();
    let (a, _first) = r.delivered(74, b"A_FIRST");
    assert!(r.repo.redownload_job(a).unwrap());
    let x = r.day.join("75_ANNA_CLIP.mxf");
    let b = r.delivered_at(75, &x, b"B_FILE");
    assert!(b > a);
    std::fs::remove_file(&x).unwrap();
    // A's new run delivers under the freed name.
    std::fs::write(&x, b"A_AGAIN").unwrap();
    assert!(r.repo.lease_job_by_id(a, OWNER, 120).unwrap());
    assert!(r.repo.set_delivered_file(a, OWNER, &x.to_string_lossy(), 12.0).unwrap());
    assert!(r.repo.finish(a, OWNER, JobStatus::Completed, None, None, Some(&x.to_string_lossy())).unwrap());

    let to = r.day.join(INGESTED_DIR).join("75_ANNA_CLIP.mxf");
    assert_eq!(r.press(a).await, IngestOutcome::Moved { from: x.clone(), to: to.clone(), suffixed: false });
    assert_eq!(std::fs::read(&to).unwrap(), b"A_AGAIN");
    assert!(r.row(b).ingested_at.is_none());
}

/// P18.28b. Another job's file of the same name in ANOTHER folder does not
/// stop the two genuine crash recoveries (the undo whose move back was not
/// recorded, the press whose move was not recorded). Negative control: make
/// `newer_job_owns` match on the file name alone (drop its `same_folder`
/// filter) → the undo answers `Gone` and the press `MarkedMissing`.
#[tokio::test]
async fn a_same_name_in_another_folder_keeps_the_crash_recoveries() {
    let r = rig();
    let other_day = r.wf.join("BOB_2026-12-11");
    // The undo: moved back, then the service stopped before the row write.
    let (d, d_old) = r.delivered(60, b"D");
    r.delivered_at(160, &other_day.join("60_ANNA_CLIP.mxf"), b"OTHER");
    assert!(matches!(r.press(d).await, IngestOutcome::Moved { .. }));
    rename_no_replace(&r.day.join(INGESTED_DIR).join("60_ANNA_CLIP.mxf"), &d_old).unwrap();
    assert_eq!(r.undo(d).await, UningestOutcome::MovedBack { to: d_old.clone() });
    assert_eq!(r.row(d).file_path.as_deref(), Some(d_old.to_string_lossy().as_ref()));

    // The press: renamed, then the service stopped before the row write.
    let (f, f_old) = r.delivered(61, b"F");
    let other_ingested = other_day.join(INGESTED_DIR).join("61_ANNA_CLIP.mxf");
    let other = r.delivered_at(161, &other_ingested, b"OTHER");
    // Marked, so it counts for a path in `Ingested\`.
    assert!(r.repo.finish_ingest(other, ACTOR, &other_ingested.to_string_lossy(), None, "marked").unwrap());
    let to = r.day.join(INGESTED_DIR).join("61_ANNA_CLIP.mxf");
    let err = mark_ingested_with(&r.repo, f, ACTOR, &r.wf, INGEST_TIMEOUT, |step, _| match step {
        Step::AfterRename => Err(anyhow::anyhow!("the service stopped")),
        Step::BeforeRename => Ok(()),
    }, |_| {})
    .await;
    assert!(err.is_err());
    assert_eq!(r.press(f).await, IngestOutcome::Moved { from: f_old, to: to.clone(), suffixed: false });
    assert_eq!(std::fs::read(&to).unwrap(), b"F");
}

/// P18.28b (E). A folder in place of the delivered file is "not a file"
/// (UNREACHABLE at the route) and is never moved into `Ingested\`. Negative
/// control: drop the `Seen::Other` arm (`Ok(Seen::File) | Ok(Seen::Other) => {}`)
/// → the folder is moved into `Ingested\`.
#[tokio::test]
async fn a_folder_in_place_of_the_file_is_unreachable_and_not_moved() {
    let r = rig();
    let (id, old) = r.delivered(54, b"X");
    std::fs::remove_file(&old).unwrap();
    std::fs::create_dir(&old).unwrap();
    std::fs::write(old.join("inside.txt"), b"INSIDE").unwrap();

    let out = r.press(id).await;

    assert!(matches!(&out, IngestOutcome::Unreachable(msg) if msg.contains("is not a file")), "{out:?}");
    assert!(old.is_dir() && old.join("inside.txt").exists());
    assert!(!r.day.join(INGESTED_DIR).exists());
    let row = r.row(id);
    assert!(row.ingested_at.is_none() && row.ingest_to.is_none());
    assert_eq!(row.file_path.as_deref(), Some(old.to_string_lossy().as_ref()));
}

/// P18.28b. A junction in place of the delivered file is refused before
/// anything is looked at (`movable` checks the entry itself), and nothing
/// moves. Negative control: drop `!is_link(path)` in `movable` → the answer
/// is not `OutsideRoot`.
#[cfg(windows)]
#[tokio::test]
async fn a_junction_in_place_of_the_file_is_not_moved() {
    let r = rig();
    let (id, old) = r.delivered(55, b"X");
    std::fs::remove_file(&old).unwrap();
    let elsewhere = r.dir.path().join("elsewhere55");
    std::fs::create_dir_all(&elsewhere).unwrap();
    std::fs::write(elsewhere.join("inside.txt"), b"INSIDE").unwrap();
    let cmd = omni_core::paths::system_tool("cmd.exe").unwrap();
    let made = std::process::Command::new(cmd)
        .args(["/c", "mklink", "/J"])
        .arg(&old)
        .arg(&elsewhere)
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false);
    if !made {
        eprintln!("WARNING: a_junction_in_place_of_the_file_is_not_moved skipped: mklink /J failed here");
        return;
    }
    assert_eq!(r.press(id).await, IngestOutcome::OutsideRoot);
    assert!(is_link(&old) && elsewhere.join("inside.txt").exists());
    assert!(!r.day.join(INGESTED_DIR).exists());
    assert!(r.row(id).ingested_at.is_none());
    std::fs::remove_dir(&old).unwrap();
}

/// P21.1: a file in a mail's folder in the day folder moves into `Ingested\`
/// beside it, and the undo moves it back. A mail folder anywhere else, or one
/// level deeper, is refused. Negative control: the mail-folder level removed
/// from `in_watchfolder` → `OutsideRoot`.
#[tokio::test]
async fn a_file_in_a_mail_folder_moves_into_ingested_beside_it_and_back() {
    let r = rig();
    let mail = r.day.join("01_X");
    let old = mail.join("60_ANNA_CLIP.mxf");
    let id = r.delivered_at(60, &old, b"MAIL_VIDEO");
    let to = mail.join(INGESTED_DIR).join("60_ANNA_CLIP.mxf");

    assert_eq!(r.press(id).await, IngestOutcome::Moved { from: old.clone(), to: to.clone(), suffixed: false });
    assert_eq!(std::fs::read(&to).unwrap(), b"MAIL_VIDEO");
    assert_eq!(names(&mail), vec![INGESTED_DIR.to_string()]);
    assert!(!r.day.join(INGESTED_DIR).exists(), "Ingested was made in the day folder, not beside the file");

    assert_eq!(r.undo(id).await, UningestOutcome::MovedBack { to: old.clone() });
    assert_eq!(std::fs::read(&old).unwrap(), b"MAIL_VIDEO");
    assert_eq!(r.row(id).file_path.as_deref(), Some(old.to_string_lossy().as_ref()));

    let at_root = r.wf.join("02_X").join("61_ANNA_CLIP.mxf");
    let deeper = mail.join("03_Y").join("62_ANNA_CLIP.mxf");
    for (n, path) in [(61, &at_root), (62, &deeper)] {
        let id = r.delivered_at(n, path, b"NOT_OURS_TO_MOVE");
        assert_eq!(r.press(id).await, IngestOutcome::OutsideRoot, "{path:?}");
        assert_eq!(std::fs::read(path).unwrap(), b"NOT_OURS_TO_MOVE");
    }
}

/// P21.1: a day folder that is a junction above a mail folder is a link on
/// the way: not moved. Negative control: drop the `day_above` check in
/// `movable` → the file moves through the junction.
#[cfg(windows)]
#[tokio::test]
async fn a_junction_day_folder_above_a_mail_folder_is_not_moved() {
    let r = rig();
    let elsewhere = r.dir.path().join("elsewhere63");
    std::fs::create_dir_all(elsewhere.join("01_X")).unwrap();
    let link = r.wf.join("ANNA_2026-12-12");
    let cmd = omni_core::paths::system_tool("cmd.exe").unwrap();
    let made = std::process::Command::new(cmd)
        .args(["/c", "mklink", "/J"])
        .arg(&link)
        .arg(&elsewhere)
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false);
    if !made {
        eprintln!("WARNING: a_junction_day_folder_above_a_mail_folder_is_not_moved skipped: mklink /J failed here");
        return;
    }
    let old = link.join("01_X").join("63_ANNA_CLIP.mxf");
    let id = r.delivered_at(63, &old, b"X");
    assert_eq!(r.press(id).await, IngestOutcome::OutsideRoot);
    assert!(old.exists());
    assert!(!elsewhere.join("01_X").join(INGESTED_DIR).exists(), "the file moved through the junction");
    std::fs::remove_dir(&link).unwrap();
}
