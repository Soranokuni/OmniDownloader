//! «Ingest στο Dalet» (P27.1): the copy into the target and the move after it,
//! what each failure and each crash leaves, and that one press never puts two
//! files into the target. Names are invented.

use super::*;
use crate::delivery::{short_writes, sweep_ingest_copy_target};
use crate::ingest::{unmark_ingested, UningestOutcome, INGESTED_DIR};
use omni_core::models::{JobStatus, NewJob};
use omni_core::repository::{IngestRow, DEFAULT_DEDUP_WINDOW_HOURS};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

const OWNER: &str = "host:1:0";
const ACTOR: &str = "mcr-test";
const NAME: &str = "1_ANNA_CLIP.mxf";
const BYTES: &[u8] = b"THE DELIVERED VIDEO";

struct Rig {
    dir: tempfile::TempDir,
    repo: Repository,
    wf: PathBuf,
    day: PathBuf,
    target: PathBuf,
}

fn rig() -> Rig {
    let dir = tempfile::tempdir().unwrap();
    let wf = dir.path().join("watch");
    let day = wf.join("ANNA_2026-12-11");
    let target = dir.path().join("dalet");
    std::fs::create_dir_all(&day).unwrap();
    std::fs::create_dir_all(&target).unwrap();
    let repo = Repository::new(dir.path().join("omni.db")).unwrap();
    Rig { dir, repo, wf, day, target }
}

/// A hook that acts at one step.
fn at(step: CopyStep, act: impl Fn(&Path) -> Result<()> + Send + Sync + 'static) -> Seams {
    Seams { hook: Arc::new(move |s, p| if s == step { act(p) } else { Ok(()) }), ..Seams::default() }
}

/// The program stops at `step`, as far as the files and the rows can tell.
fn crash_at(step: CopyStep) -> Seams {
    at(step, |_| panic!("a test stop"))
}

impl Rig {
    fn delivered_at(&self, n: usize, path: &Path, bytes: &[u8]) -> i64 {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, bytes).unwrap();
        let new = NewJob::new(format!("https://example.gr/v/{n}"), format!("{n}_ANNA_CLIP"), "ANNA");
        let id = self.repo.enqueue(&new, DEFAULT_DEDUP_WINDOW_HOURS).unwrap().job_id();
        assert!(self.repo.lease_job_by_id(id, OWNER, 120).unwrap());
        assert!(self.repo.set_delivered_file(id, OWNER, &path.to_string_lossy(), 12.0).unwrap());
        assert!(self.repo.finish(id, OWNER, JobStatus::Completed, None, None, Some(&path.to_string_lossy())).unwrap());
        id
    }

    /// The job most tests use: [`NAME`] in the day folder.
    fn one(&self) -> (i64, PathBuf) {
        let path = self.day.join(NAME);
        (self.delivered_at(1, &path, BYTES), path)
    }

    fn row(&self, id: i64) -> IngestRow {
        self.repo.ingest_candidate(id).unwrap().unwrap()
    }

    fn code(&self, id: i64) -> Option<String> {
        self.repo.get_job(id).unwrap().unwrap().ingest_copy_code
    }

    fn events(&self, id: i64, prefix: &str) -> usize {
        self.repo.get_job_events(id, 200).unwrap().iter().filter(|e| e.message.starts_with(prefix)).count()
    }

    /// A press, waited for to its end.
    async fn press_with(&self, id: i64, again: bool, seams: Seams) -> (StartOutcome, Option<CopyOutcome>) {
        let (tx, rx) = tokio::sync::oneshot::channel();
        let started = start_with(&self.repo, id, ACTOR, &self.wf, &self.target, again, seams, move |o| {
            let _ = tx.send(*o);
        })
        .await
        .unwrap();
        let end = match started {
            StartOutcome::Started { .. } => Some(rx.await.expect("the end was not reported")),
            _ => None,
        };
        (started, end)
    }

    async fn press(&self, id: i64) -> (StartOutcome, Option<CopyOutcome>) {
        self.press_with(id, false, Seams::default()).await
    }

    async fn undo(&self, id: i64) -> UningestOutcome {
        unmark_ingested(&self.repo, id, ACTOR, &self.wf, |_| {}).await.unwrap()
    }

    /// The whole is done: one file in the target, the original in `Ingested\`, the job marked.
    fn assert_ingested_once(&self, id: i64, original: &Path) {
        assert_eq!(names(&self.target), [NAME], "not exactly one file in the target");
        assert_eq!(std::fs::read(self.target.join(NAME)).unwrap(), BYTES);
        assert!(!original.exists());
        assert_eq!(names(&self.day.join(INGESTED_DIR)), [NAME]);
        let row = self.row(id);
        assert!(row.ingested && row.ingest_to.is_none());
        assert_eq!((row.copy_state.as_deref(), self.code(id)), (Some("done"), None));
        assert_eq!(row.copy_to.as_deref(), Some(self.target.join(NAME).to_string_lossy().as_ref()));
        assert_eq!(row.copy_bytes, Some(BYTES.len() as i64));
    }

    /// Nothing landed: the original where it was, unmarked, no file of ours in the target.
    fn assert_failed_clean(&self, id: i64, original: &Path, code: &str) {
        assert_eq!(std::fs::read(original).unwrap(), BYTES, "the original moved or changed");
        assert!(!self.day.join(INGESTED_DIR).exists(), "{INGESTED_DIR} was made for a copy that failed");
        let row = self.row(id);
        assert!(!row.ingested && row.ingest_to.is_none() && row.copy_to.is_none());
        assert_eq!((row.copy_state.as_deref(), self.code(id).as_deref()), (Some("failed"), Some(code)));
        assert_eq!(self.events(id, &format!("Copy to Dalet failed ({code}) for {ACTOR}: {NAME}: ")), 1);
    }
}

fn started() -> StartOutcome {
    StartOutcome::Started { name: NAME.into() }
}

fn names(dir: &Path) -> Vec<String> {
    let mut v: Vec<String> = std::fs::read_dir(dir)
        .map(|it| it.flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect())
        .unwrap_or_default();
    v.sort();
    v
}

/// The copy is byte for byte the original, nothing is left staged, and the
/// original moves only after the copy has its final name. Negative control:
/// call `move_original` before `copy` in `start_with` → the assertions at the
/// two steps fail.
#[tokio::test]
async fn the_original_moves_only_after_the_copy_landed() {
    let r = rig();
    let (id, original) = r.one();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let hook: Hook = {
        let (seen, original, moved, landed) =
            (seen.clone(), original.clone(), r.day.join(INGESTED_DIR), r.target.join(NAME));
        Arc::new(move |step, _| {
            seen.lock().unwrap().push((step, original.exists(), moved.exists(), landed.exists()));
            Ok(())
        })
    };
    let out = r.press_with(id, false, Seams { hook, ..Seams::default() }).await;
    assert_eq!(out, (started(), Some(CopyOutcome::Ingested)));
    use CopyStep as C;
    assert_eq!(
        *seen.lock().unwrap(),
        [
            // (the step, the original is there, `Ingested\` is there, the copy landed)
            (C::BeforeCopy, true, false, false),
            (C::MarkerWritten, true, false, false),
            (C::AfterRename, true, false, true),
            (C::BeforeMove, true, false, true),
            (C::AfterMove, false, true, true),
        ]
    );
    r.assert_ingested_once(id, &original);
    let landed = format!("Copied to Dalet by {ACTOR}: {NAME} -> {} ({} bytes)", r.target.join(NAME).display(), BYTES.len());
    let events: Vec<String> = r.repo.get_job_events(id, 200).unwrap().into_iter().map(|e| e.message).collect();
    let (copied, moved) = (
        events.iter().position(|m| *m == landed).expect("no event of the copy"),
        events.iter().position(|m| m.starts_with(&format!("Ingest done by {ACTOR}: "))).expect("no event of the move"),
    );
    assert!(copied < moved);
    assert_eq!(r.press(id).await.0, StartOutcome::AlreadyIngested);
}

#[tokio::test]
async fn a_taken_name_gets_a_number_in_both_folders_and_no_file_is_replaced() {
    let r = rig();
    let (id, _) = r.one();
    std::fs::write(r.target.join(NAME), b"ANOTHER VIDEO IN DALET").unwrap();
    std::fs::create_dir(r.day.join(INGESTED_DIR)).unwrap();
    std::fs::write(r.day.join(INGESTED_DIR).join(NAME), b"AN OLDER ONE").unwrap();
    assert_eq!(r.press(id).await.1, Some(CopyOutcome::Ingested));
    for dir in [&r.target, &r.day.join(INGESTED_DIR)] {
        assert_eq!(names(dir), [NAME, "1_ANNA_CLIP_2.mxf"]);
        assert_eq!(std::fs::read(dir.join("1_ANNA_CLIP_2.mxf")).unwrap(), BYTES);
    }
    assert_eq!(std::fs::read(r.target.join(NAME)).unwrap(), b"ANOTHER VIDEO IN DALET");
    assert_eq!(std::fs::read(r.day.join(INGESTED_DIR).join(NAME)).unwrap(), b"AN OLDER ONE");
}

/// The target is never created, and a failed copy changes nothing. Negative
/// control: `deliver_with` in place of `deliver_into` and no `is_dir` check in
/// `ready` → the missing target is created and the copy lands.
#[tokio::test]
async fn a_target_that_is_missing_or_a_file_is_refused_and_never_created() {
    let r = rig();
    let (id, original) = r.one();
    std::fs::remove_dir(&r.target).unwrap();
    assert_eq!(r.press(id).await, (started(), Some(CopyOutcome::Failed(codes::NO_FOLDER))));
    assert!(!r.target.exists(), "the target was created");
    r.assert_failed_clean(id, &original, "NO_FOLDER");

    let r = rig();
    let (id, original) = r.one();
    std::fs::remove_dir(&r.target).unwrap();
    std::fs::write(&r.target, b"A FILE").unwrap();
    assert_eq!(r.press(id).await.1, Some(CopyOutcome::Failed(codes::NO_FOLDER)));
    assert_eq!(std::fs::read(&r.target).unwrap(), b"A FILE");
    r.assert_failed_clean(id, &original, "NO_FOLDER");

    // It goes away between the last look and the copy.
    let r = rig();
    let (id, original) = r.one();
    let target = r.target.clone();
    let err = WatchfolderDelivery::deliver_into(&original, &target.join("gone"), "1_ANNA_CLIP", |_, _| Ok(true)).await.unwrap_err().error;
    assert_eq!(code_of(false, &format!("{err:#}")), "NO_FOLDER", "{err:#}");
    assert!(!target.join("gone").exists());
    assert!(r.row(id).copy_state.is_none());
}

#[tokio::test]
async fn no_room_and_a_short_copy_leave_the_original_and_no_staging_file() {
    let r = rig();
    let (id, original) = r.one();
    let full = Seams { free: |_| Some(1024), ..Seams::default() };
    assert_eq!(r.press_with(id, false, full).await.1, Some(CopyOutcome::Failed(codes::NO_SPACE)));
    r.assert_failed_clean(id, &original, "NO_SPACE");
    assert!(names(&r.target).is_empty());

    let r = rig();
    let (id, original) = r.one();
    short_writes::of(&original);
    assert_eq!(r.press(id).await.1, Some(CopyOutcome::Failed(codes::SIZE)));
    r.assert_failed_clean(id, &original, "SIZE");
    assert!(names(&r.target).is_empty(), "a short copy was left: {:?}", names(&r.target));

    let r = rig();
    let (id, original) = r.one();
    std::fs::write(&original, b"").unwrap();
    assert_eq!(r.press(id).await.1, Some(CopyOutcome::Failed(codes::SOURCE)));
    assert!(names(&r.target).is_empty() && original.exists());
}

/// Downloaded again while it is copied: the marker is refused, so nothing
/// gets a final name. Negative control: answer `Ok(true)` in the hook whatever
/// the marker says → the old video lands.
#[tokio::test]
async fn a_job_downloaded_again_during_the_copy_puts_nothing_in_the_target() {
    let r = rig();
    let (id, original) = r.one();
    let repo = r.repo.clone();
    let seams = at(CopyStep::BeforeCopy, move |_| {
        assert!(repo.redownload_job(id).unwrap());
        Ok(())
    });
    assert_eq!(r.press_with(id, false, seams).await.1, Some(CopyOutcome::JobChanged));
    assert!(names(&r.target).is_empty(), "{:?}", names(&r.target));
    assert!(original.exists() && !r.day.join(INGESTED_DIR).exists());
    let row = r.row(id);
    assert_eq!((row.status.as_str(), row.copy_state), ("PENDING", None));
}

/// A stop at each point, then one more press: exactly one file in the target.
/// Negative control: answer `Found::Unknown` for a staging file that is left,
/// or skip `reconcile` → one of the cases copies twice or asks.
#[tokio::test]
async fn a_stop_at_any_point_and_one_more_press_give_one_file() {
    use CopyStep as C;
    for (step, state) in [
        (C::BeforeCopy, "failed"),
        (C::MarkerWritten, "failed"),
        (C::AfterRename, "failed"),
        (C::BeforeMove, "done"),
        (C::AfterMove, "done"),
    ] {
        let r = rig();
        let (id, original) = r.one();
        let (_, end) = r.press_with(id, false, crash_at(step)).await;
        assert!(matches!(end, Some(CopyOutcome::Failed("INTERNAL") | CopyOutcome::NotMoved("MOVE_FAILED"))), "{step:?}: {end:?}");
        let row = r.row(id);
        assert!(!row.ingested, "{step:?}");
        assert_eq!(row.copy_state.as_deref(), Some(state), "{step:?}");
        assert_eq!(row.copy_to.is_some(), step != C::BeforeCopy, "{step:?}: the marker");
        if step == C::MarkerWritten {
            assert_eq!(names(&r.target), [format!(".{NAME}.tmp")]);
        }
        assert_eq!(r.press(id).await, (started(), Some(CopyOutcome::Ingested)), "{step:?}");
        r.assert_ingested_once(id, &original);
    }
}

/// The same with the row as a killed process leaves it (`running`), settled at the start.
#[tokio::test]
async fn a_copy_the_last_run_left_running_is_settled_and_finished_once() {
    for landed in [true, false] {
        let r = rig();
        let (id, original) = r.one();
        let to = r.target.join(NAME);
        assert!(r.repo.start_ingest_copy(id, &original.to_string_lossy(), false).unwrap());
        assert!(r.repo.set_ingest_copy_marker(id, &original.to_string_lossy(), &to.to_string_lossy(), BYTES.len() as u64).unwrap());
        let left = if landed { to } else { r.target.join(format!(".{NAME}.tmp")) };
        std::fs::write(left, BYTES).unwrap();
        assert_eq!(r.repo.settle_interrupted_ingest_copies().unwrap(), 1);
        assert_eq!(r.code(id).as_deref(), Some("INTERRUPTED"));
        assert_eq!(r.press(id).await.1, Some(CopyOutcome::Ingested), "landed: {landed}");
        r.assert_ingested_once(id, &original);
        assert_eq!(r.events(id, "Copied to Dalet by "), 1);
    }
}

/// Dalet may have taken it: a person says so. Negative control: treat
/// `Found::Unknown` as not landed → the first press copies again.
#[tokio::test]
async fn nobody_knows_whether_it_landed_so_the_operator_is_asked() {
    let r = rig();
    let (id, original) = r.one();
    r.press_with(id, false, crash_at(CopyStep::AfterRename)).await;
    std::fs::remove_file(r.target.join(NAME)).unwrap();
    let (asked, _) = r.press(id).await;
    assert!(matches!(&asked, StartOutcome::CheckDalet { name, at: Some(_) } if name == NAME), "{asked:?}");
    assert!(names(&r.target).is_empty() && original.exists() && !r.row(id).ingested);
    assert_eq!(r.press_with(id, true, Seams::default()).await.1, Some(CopyOutcome::Ingested));
    r.assert_ingested_once(id, &original);
}

/// Another job's video of the same size took the name after Dalet took this
/// one's: it is never taken for this job's. Negative control: drop the
/// `other_ingest_copies_named` check in `reconcile` → the press adopts it.
#[tokio::test]
async fn another_jobs_copy_with_the_same_name_and_size_is_not_adopted() {
    let r = rig();
    let (id, original) = r.one();
    r.press_with(id, false, crash_at(CopyStep::MarkerWritten)).await;
    std::fs::remove_file(r.target.join(format!(".{NAME}.tmp"))).unwrap();
    let other_file = r.wf.join("ANNA_2026-12-12").join(NAME);
    let other = r.delivered_at(2, &other_file, &vec![b'x'; BYTES.len()]);
    assert_eq!(r.press(other).await.1, Some(CopyOutcome::Ingested));
    assert_eq!(names(&r.target), [NAME]);
    let (asked, _) = r.press(id).await;
    assert!(matches!(asked, StartOutcome::CheckDalet { .. }), "{asked:?}");
    assert!(original.exists() && !r.row(id).ingested, "the original moved with no copy of it in the target");
}

/// A second press, another way in, and an undo during a copy are all `Busy`;
/// one file lands. Negative control: drop `claim` before the work is spawned
/// → the second press starts.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_second_press_and_an_undo_during_the_copy_are_busy() {
    let r = rig();
    let (id, original) = r.one();
    let (here_tx, here_rx) = tokio::sync::oneshot::channel::<()>();
    let (go_tx, go_rx) = std::sync::mpsc::channel::<()>();
    let gate = Mutex::new(Some((here_tx, go_rx)));
    let seams = at(CopyStep::MarkerWritten, move |_| {
        let (here, go) = gate.lock().unwrap().take().unwrap();
        let _ = here.send(());
        let _ = go.recv_timeout(Duration::from_secs(20));
        Ok(())
    });
    let (end_tx, end_rx) = tokio::sync::oneshot::channel();
    let first = start_with(&r.repo, id, ACTOR, &r.wf, &r.target, false, seams, move |o| {
        let _ = end_tx.send(*o);
    })
    .await
    .unwrap();
    assert_eq!(first, started(), "the press waited for the copy");
    here_rx.await.unwrap();
    assert_eq!(r.row(id).copy_state.as_deref(), Some("running"));
    assert!(crate::ingest::in_work_now(&r.repo, id));
    assert_eq!(r.press_with(id, true, Seams::default()).await.0, StartOutcome::Busy);
    let old_way = crate::ingest::mark_ingested(&r.repo, id, ACTOR, &r.wf, |_| {}).await.unwrap();
    assert_eq!(old_way, IngestOutcome::Busy);
    assert_eq!(r.undo(id).await, UningestOutcome::Busy);
    go_tx.send(()).unwrap();
    assert_eq!(end_rx.await.unwrap(), CopyOutcome::Ingested);
    assert!(!crate::ingest::in_work_now(&r.repo, id));
    r.assert_ingested_once(id, &original);
}

/// Copies wait for one another, and a waiting one already says `running`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn one_copy_runs_at_a_time() {
    let r = rig();
    let (now, most) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
    let mut ends = Vec::new();
    for n in 1..=3 {
        let id = r.delivered_at(n, &r.day.join(format!("{n}_ANNA_CLIP.mxf")), BYTES);
        let (now, most) = (now.clone(), most.clone());
        let hook: Hook = Arc::new(move |step, _| {
            match step {
                CopyStep::BeforeCopy => {
                    most.fetch_max(now.fetch_add(1, Ordering::SeqCst) + 1, Ordering::SeqCst);
                    std::thread::sleep(Duration::from_millis(60));
                }
                CopyStep::AfterRename => {
                    now.fetch_sub(1, Ordering::SeqCst);
                }
                _ => {}
            }
            Ok(())
        });
        let (tx, rx) = tokio::sync::oneshot::channel();
        let seams = Seams { hook, ..Seams::default() };
        let out = start_with(&r.repo, id, ACTOR, &r.wf, &r.target, false, seams, move |o| {
            let _ = tx.send(*o);
        })
        .await
        .unwrap();
        assert!(matches!(out, StartOutcome::Started { .. }));
        assert_eq!(r.row(id).copy_state.as_deref(), Some("running"));
        ends.push(rx);
    }
    for end in ends {
        assert_eq!(end.await.unwrap(), CopyOutcome::Ingested);
    }
    assert_eq!(most.load(Ordering::SeqCst), 1);
    assert_eq!(names(&r.target).len(), 3);
}

/// After an undo the copy stays; the next press makes no second one while it
/// is still there, and asks once it is gone. Negative control: treat an
/// `undone` job like one never copied → `_2` appears.
#[tokio::test]
async fn an_undo_leaves_the_copy_and_the_next_press_makes_no_second_one() {
    let r = rig();
    let (id, original) = r.one();
    r.press(id).await;
    assert!(matches!(r.undo(id).await, UningestOutcome::MovedBack { .. }));
    assert_eq!(names(&r.target), [NAME], "the undo touched the copy");
    assert_eq!(r.row(id).copy_state.as_deref(), Some("undone"));
    assert_eq!(r.press(id).await.1, Some(CopyOutcome::Ingested));
    r.assert_ingested_once(id, &original);

    r.undo(id).await;
    std::fs::remove_file(r.target.join(NAME)).unwrap();
    let (asked, _) = r.press(id).await;
    assert!(matches!(&asked, StartOutcome::AlreadyCopied { name, at: Some(_) } if name == NAME), "{asked:?}");
    assert!(names(&r.target).is_empty() && original.exists());
    assert_eq!(r.press_with(id, true, Seams::default()).await.1, Some(CopyOutcome::Ingested));
    r.assert_ingested_once(id, &original);
}

/// The folder set at the time is gone and another one is set: the operator
/// is asked, never stuck on a folder that will not answer again.
#[tokio::test]
async fn an_old_target_that_is_gone_asks_and_the_new_one_that_is_gone_does_not() {
    let r = rig();
    let (id, original) = r.one();
    r.press_with(id, false, crash_at(CopyStep::AfterRename)).await;
    std::fs::remove_dir_all(&r.target).unwrap();
    assert!(matches!(r.press_with(id, true, Seams::default()).await.0, StartOutcome::TargetUnreachable(_)));
    let r = Rig { target: r.dir.path().join("dalet2"), ..r };
    std::fs::create_dir(&r.target).unwrap();
    assert!(matches!(r.press(id).await.0, StartOutcome::CheckDalet { .. }));
    assert_eq!(r.press_with(id, true, Seams::default()).await.1, Some(CopyOutcome::Ingested));
    r.assert_ingested_once(id, &original);
}

/// The original is open in another program: the copy counts, and the next
/// press only moves.
#[cfg(windows)]
#[tokio::test]
async fn an_original_that_is_open_stays_and_the_next_press_only_moves() {
    use std::os::windows::fs::OpenOptionsExt;
    let r = rig();
    let (id, original) = r.one();
    // Readers and writers may share it; nobody may rename it.
    let held = std::fs::OpenOptions::new().read(true).share_mode(0x1 | 0x2).open(&original).unwrap();
    assert_eq!(r.press(id).await.1, Some(CopyOutcome::NotMoved(codes::MOVE_IN_USE)));
    assert!(original.exists() && !r.row(id).ingested);
    assert_eq!((r.row(id).copy_state.as_deref(), r.code(id).as_deref()), (Some("done"), Some("MOVE_IN_USE")));
    assert_eq!(r.events(id, &format!("Copied to Dalet but not moved (MOVE_IN_USE): {NAME}: ")), 1);
    drop(held);
    // Dalet took the copy meanwhile: still no second one.
    std::fs::rename(r.target.join(NAME), r.dir.path().join("taken")).unwrap();
    assert_eq!(r.press(id).await.1, Some(CopyOutcome::Ingested));
    assert!(names(&r.target).is_empty(), "the next press copied again");
    assert!(r.row(id).ingested && !original.exists());
}

/// A rename that gives an error is judged by what the target shows. Negative
/// control: skip `reclaim_own_staging` after the error → the staging file of
/// the last case stays.
#[cfg(windows)]
#[tokio::test]
async fn a_rename_that_errors_is_settled_from_the_target() {
    // It landed all the same: done.
    let r = rig();
    let (id, original) = r.one();
    let staging = r.target.join(format!(".{NAME}.tmp"));
    let from = staging.clone();
    let landed_anyway = at(CopyStep::MarkerWritten, move |to| Ok(std::fs::rename(&from, to)?));
    // The rename then finds no staging file, and the complete file under its final name.
    let (_, end) = r.press_with(id, false, landed_anyway).await;
    assert_eq!(end, Some(CopyOutcome::Ingested));
    r.assert_ingested_once(id, &original);

    // Neither file is there: nobody knows.
    let r = rig();
    let (id, original) = r.one();
    let gone = r.target.join(format!(".{NAME}.tmp"));
    let (_, end) = r.press_with(id, false, at(CopyStep::MarkerWritten, move |_| Ok(std::fs::remove_file(&gone)?))).await;
    assert_eq!(end, Some(CopyOutcome::Failed(codes::CHECK_DALET)));
    assert!(original.exists() && r.row(id).copy_to.is_some());

    // The staging file is still there: it did not land, and it is removed.
    use std::os::windows::fs::OpenOptionsExt;
    let r = rig();
    let (id, original) = r.one();
    let staging = r.target.join(format!(".{NAME}.tmp"));
    let held: Mutex<Option<std::fs::File>> = Mutex::new(None);
    let hook: Hook = Arc::new(move |step, _| {
        match step {
            CopyStep::MarkerWritten => {
                *held.lock().unwrap() = Some(std::fs::OpenOptions::new().read(true).share_mode(0x1 | 0x2).open(&staging)?);
            }
            CopyStep::AfterError => drop(held.lock().unwrap().take()),
            _ => {}
        }
        Ok(())
    });
    let (_, end) = r.press_with(id, false, Seams { hook, ..Seams::default() }).await;
    assert_eq!(end, Some(CopyOutcome::Failed(codes::UNREACHABLE)));
    r.assert_failed_clean(id, &original, "UNREACHABLE");
    assert!(names(&r.target).is_empty(), "our staging file was left: {:?}", names(&r.target));
}

#[tokio::test]
async fn a_press_that_cannot_copy_is_refused_and_writes_nothing() {
    let r = rig();
    let (id, original) = r.one();
    let bad = [PathBuf::new(), PathBuf::from("dalet"), r.wf.clone(), r.day.clone(), r.dir.path().to_path_buf()];
    for target in bad {
        let out = start(&r.repo, id, ACTOR, &r.wf, &target, true, |_| panic!("a refused press ended")).await.unwrap();
        assert_eq!(out, StartOutcome::BadFolder, "{target:?}");
    }
    std::fs::remove_file(&original).unwrap();
    assert_eq!(r.press(id).await.0, StartOutcome::Missing);
    std::fs::remove_dir(&r.day).unwrap();
    assert!(matches!(r.press(id).await.0, StartOutcome::Unreachable(_)));
    let row = r.row(id);
    assert!(!row.ingested && row.copy_state.is_none(), "{row:?}");
    assert!(names(&r.target).is_empty());
    assert_eq!(r.press(999).await.0, StartOutcome::NoFile);
}

#[test]
fn the_codes_are_read_from_the_errors() {
    for (refused, text, want) in [
        (false, "Failed copying \"a (os error 2)\" to \"b\": Access is denied. (os error 5)", "DENIED"),
        (false, "Failed copying: There is not enough space on the disk. (os error 112)", "NO_SPACE"),
        (false, "x (os error 39)", "NO_SPACE"),
        (false, "x (os error 3)", "NO_FOLDER"),
        (false, "x (os error 53)", "UNREACHABLE"),
        (false, "Short write delivering 1_X: 1 bytes written, 2 expected", "SIZE"),
        (false, "The watchfolder did not answer within 15 s", "UNREACHABLE"),
        (true, "Refusing to deliver 1_X: 999 files with that slug already exist in the watchfolder", "NAMES"),
        (true, "Delivery source is not readable: x (os error 2)", "SOURCE"),
        (true, "Refusing to deliver a zero-byte file for slug 1_X", "SOURCE"),
    ] {
        assert_eq!(code_of(refused, text), want, "{text}");
    }
}

/// The sweep takes only our own old staging and probe names at the top level.
#[test]
fn the_target_sweep_takes_only_our_old_staging_files() {
    let r = rig();
    let old = |path: PathBuf| {
        std::fs::write(&path, b"x").unwrap();
        let f = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
        let then = SystemTime::now() - Duration::from_secs(3600);
        let times = std::fs::FileTimes::new().set_modified(then);
        #[cfg(windows)]
        let times = std::os::windows::fs::FileTimesExt::set_created(times, then);
        f.set_times(times).unwrap();
    };
    let day = r.target.join("ANNA_2026-12-11");
    std::fs::create_dir(&day).unwrap();
    for name in [".1_A.mxf.tmp", ".omni-probe-77.tmp", "2_B.mxf", ".other.tmp"] {
        old(r.target.join(name));
    }
    old(day.join(".3_C.mxf.tmp"));
    std::fs::write(r.target.join(".4_D.mxf.tmp"), b"fresh").unwrap();
    assert_eq!(sweep_ingest_copy_target(&r.target), 2);
    assert_eq!(names(&r.target), [".4_D.mxf.tmp", ".other.tmp", "2_B.mxf", "ANNA_2026-12-11"]);
    assert_eq!(names(&day), [".3_C.mxf.tmp"], "a folder that is not ours was swept");
}

/// Fast tries of a write that fails.
const QUICK: &[Duration] = &[Duration::from_millis(5)];
const LONG: &[Duration] = &[Duration::from_secs(60)];

/// A press whose end is not waited for.
async fn go(r: &Rig, id: i64, seams: Seams) -> tokio::sync::oneshot::Receiver<CopyOutcome> {
    let (tx, rx) = tokio::sync::oneshot::channel();
    let out = start_with(&r.repo, id, ACTOR, &r.wf, &r.target, false, seams, move |o| {
        let _ = tx.send(*o);
    })
    .await
    .unwrap();
    assert_eq!(out, started());
    rx
}

/// The database refuses the end of a copy for a while: the work holds the job
/// (a press and an undo are `Busy`) and writes the true end once it can; a
/// landed copy never becomes `failed`. Negative control: give up after the
/// first try in `Work::written` → the press is not `Busy` and the row stays `running`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_end_that_cannot_be_written_is_tried_until_it_is() {
    assert_eq!(Seams::default().waits.iter().map(Duration::as_secs).collect::<Vec<_>>(), [1, 2, 5, 10, 30]);
    let full = Seams { free: |_| Some(1024), waits: QUICK, ..Seams::default() };
    let no_move = Seams { waits: QUICK, ..at(CopyStep::BeforeMove, |_| anyhow::bail!("a test refuses the move")) };
    for (seams, want) in [
        (Seams { waits: QUICK, ..Seams::default() }, CopyOutcome::Ingested),
        (full, CopyOutcome::Failed(codes::NO_SPACE)),
        (no_move, CopyOutcome::NotMoved(codes::MOVE_FAILED)),
    ] {
        let r = rig();
        let (id, original) = r.one();
        r.repo.refuse_ingest_copy_ends(true).unwrap();
        let mut end = go(&r, id, seams).await;
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(end.try_recv().is_err(), "{want:?}: the work ended with its end not written");
        assert_eq!(r.row(id).copy_state.as_deref(), Some("running"), "{want:?}");
        assert_eq!(r.press_with(id, true, Seams::default()).await.0, StartOutcome::Busy, "{want:?}");
        assert_eq!(r.undo(id).await, UningestOutcome::Busy, "{want:?}");
        assert!(original.exists(), "{want:?}: the original moved before `done` was written");

        r.repo.refuse_ingest_copy_ends(false).unwrap();
        assert_eq!(end.await.unwrap(), want);
        match want {
            CopyOutcome::Ingested => r.assert_ingested_once(id, &original),
            CopyOutcome::Failed(code) => r.assert_failed_clean(id, &original, code),
            _ => assert_eq!((r.row(id).copy_state.as_deref(), r.code(id).as_deref()), (Some("done"), Some("MOVE_FAILED"))),
        }
        assert_eq!(r.events(id, "Copied to Dalet by "), usize::from(want != CopyOutcome::Failed(codes::NO_SPACE)), "{want:?}");
    }
}

/// The write of the move that did not happen is tried again too.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_move_that_did_not_happen_is_written_once_it_can_be() {
    let r = rig();
    let (id, original) = r.one();
    let repo = r.repo.clone();
    let reached = Arc::new(AtomicBool::new(false));
    let there = reached.clone();
    let hook = at(CopyStep::BeforeMove, move |_| {
        repo.refuse_ingest_copy_ends(true).unwrap();
        there.store(true, Ordering::SeqCst);
        anyhow::bail!("a test refuses the move")
    });
    let mut end = go(&r, id, Seams { waits: QUICK, ..hook }).await;
    while !reached.load(Ordering::SeqCst) {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(end.try_recv().is_err(), "the work ended with its end not written");
    assert_eq!(r.press(id).await.0, StartOutcome::Busy);
    r.repo.refuse_ingest_copy_ends(false).unwrap();
    assert_eq!(end.await.unwrap(), CopyOutcome::NotMoved(codes::MOVE_FAILED));
    assert_eq!(r.code(id).as_deref(), Some("MOVE_FAILED"));
    assert_eq!(r.press(id).await.1, Some(CopyOutcome::Ingested));
    r.assert_ingested_once(id, &original);
}

/// Downloaded again while the end waits to be written: the work writes nothing
/// into the new run and lets the job go.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_job_downloaded_again_while_its_end_waits_is_left_alone() {
    for seams in [Seams::default(), Seams { free: |_| Some(1024), ..Seams::default() }] {
        let r = rig();
        let (id, original) = r.one();
        r.repo.refuse_ingest_copy_ends(true).unwrap();
        let end = go(&r, id, Seams { waits: QUICK, ..seams }).await;
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(r.repo.redownload_job(id).unwrap());
        r.repo.refuse_ingest_copy_ends(false).unwrap();
        assert_eq!(end.await.unwrap(), CopyOutcome::JobChanged);
        let row = r.row(id);
        assert_eq!((row.status.as_str(), row.copy_state, row.copy_to), ("PENDING", None, None));
        assert!(original.exists() && !crate::ingest::in_work_now(&r.repo, id));
    }
}

/// A service stop while the end waits to be written: the start settles it, and
/// the next press finds the copy and makes no second one.
#[test]
fn a_stop_while_the_end_waits_is_settled_by_the_start() {
    let r = rig();
    let (id, original) = r.one();
    r.repo.refuse_ingest_copy_ends(true).unwrap();
    let run = tokio::runtime::Runtime::new().unwrap();
    run.block_on(async {
        let _end = go(&r, id, Seams { waits: LONG, ..Seams::default() }).await;
        while names(&r.target) != [NAME] {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    });
    run.shutdown_timeout(Duration::from_secs(10));
    r.repo.refuse_ingest_copy_ends(false).unwrap();
    assert_eq!(r.repo.settle_interrupted_ingest_copies().unwrap(), 1);
    let next = tokio::runtime::Runtime::new().unwrap();
    assert_eq!(next.block_on(r.press(id)).1, Some(CopyOutcome::Ingested));
    r.assert_ingested_once(id, &original);
}

/// The file at the marker may be a video an operator dragged in by hand from
/// another job of the same file name: a person is asked. A job whose name only
/// ends alike changes nothing. Negative control: drop
/// `another_delivered_job_named` from `reconcile` → the press adopts it.
#[tokio::test]
async fn a_file_another_job_of_the_same_name_may_have_put_there_is_not_adopted() {
    for (case, asked) in [("delivered", true), ("ingested under another name", true), ("a longer name", false)] {
        let r = rig();
        let (id, original) = r.one();
        r.press_with(id, false, crash_at(CopyStep::AfterRename)).await;
        let day = r.wf.join("ANNA_2026-12-12");
        let other = day.join(if asked { "1_anna_Clip.mxf" } else { "11_ANNA_CLIP.mxf" });
        let other_id = r.delivered_at(2, &other, &vec![b'x'; BYTES.len()]);
        if case.starts_with("ingested") {
            // Its name is taken in `Ingested\`, so only `ingest_from` still has it.
            std::fs::create_dir(day.join(INGESTED_DIR)).unwrap();
            std::fs::write(day.join(INGESTED_DIR).join("1_anna_Clip.mxf"), b"OLDER").unwrap();
            crate::ingest::mark_ingested(&r.repo, other_id, ACTOR, &r.wf, |_| {}).await.unwrap();
            assert!(r.row(other_id).file_path.unwrap().ends_with("1_anna_Clip_2.mxf"));
        }
        let (out, end) = r.press(id).await;
        if asked {
            assert!(matches!(out, StartOutcome::CheckDalet { .. }), "{case}: {out:?}");
            assert!(original.exists() && !r.row(id).ingested, "{case}");
        } else {
            assert_eq!(end, Some(CopyOutcome::Ingested), "{case}");
            r.assert_ingested_once(id, &original);
        }
    }
}

/// A staging file proves "never landed" only when it can be this job's alone: here
/// this job's copy landed and Dalet took it, and another job of the same name and
/// size was cut later. Negative control: the other-job checks only on `Landed` in
/// `reconcile` → the press copies unasked.
#[tokio::test]
async fn a_staging_file_of_another_job_of_the_same_name_is_no_proof() {
    let r = rig();
    let (id, original) = r.one();
    r.press_with(id, false, crash_at(CopyStep::AfterRename)).await;
    std::fs::remove_file(r.target.join(NAME)).unwrap();
    r.delivered_at(2, &r.wf.join("ANNA_2026-12-12").join(NAME), BYTES);
    std::fs::write(r.target.join(format!(".{NAME}.tmp")), BYTES).unwrap();
    let (out, _) = r.press(id).await;
    assert!(matches!(out, StartOutcome::CheckDalet { .. }), "{out:?}");
    assert!(original.exists() && !r.target.join(NAME).exists());
}

/// A confirmed second copy that fails before it lands does not make the job
/// look as if nothing ever reached Dalet: the next press asks again. Negative
/// control: `ingest_copy_to = NULL` in `start_ingest_copy` → it copies unasked.
#[tokio::test]
async fn a_second_copy_that_fails_still_remembers_the_first_one() {
    let staged = |r: &Rig| r.target.join(format!(".{NAME}.tmp"));
    for case in ["no room", "no folder", "a stop while queued", "a short copy", "a stop with a complete staging file", "a rename that failed"] {
        let r = rig();
        let (id, original) = r.one();
        r.press(id).await;
        r.undo(id).await;
        std::fs::remove_file(r.target.join(NAME)).unwrap();
        let away = r.dir.path().join("away");
        let seams = match case {
            "no room" => Seams { free: |_| Some(1024), ..Seams::default() },
            "no folder" => {
                let (from, to) = (r.target.clone(), away.clone());
                at(CopyStep::BeforeCopy, move |_| Ok(std::fs::rename(&from, &to)?))
            }
            "a stop while queued" => crash_at(CopyStep::BeforeCopy),
            "a short copy" => {
                short_writes::of(&original);
                Seams::default()
            }
            "a stop with a complete staging file" => {
                let staging = staged(&r);
                at(CopyStep::BeforeCopy, move |_| {
                    std::fs::write(&staging, BYTES)?;
                    panic!("a test stop")
                })
            }
            _ => {
                if !cfg!(windows) {
                    continue;
                }
                held_until_asked(staged(&r))
            }
        };
        let (_, end) = r.press_with(id, true, seams).await;
        assert!(matches!(end, Some(CopyOutcome::Failed(_))), "{case}: {end:?}");
        if away.exists() {
            std::fs::rename(&away, &r.target).unwrap();
        }
        let row = r.row(id);
        assert_eq!(row.copy_state.as_deref(), Some("failed"), "{case}");
        assert_eq!(row.copy_to.as_deref(), Some(r.target.join(NAME).to_string_lossy().as_ref()), "{case}: the first copy is forgotten");
        assert_eq!(row.copy_bytes, Some(BYTES.len() as i64), "{case}");
        assert!(original.exists() && !row.ingested, "{case}");

        let (asked, _) = r.press(id).await;
        assert!(matches!(asked, StartOutcome::CheckDalet { .. }), "{case}: {asked:?}");
        if case == "no room" {
            // The first one is there after all: it is taken for what it is.
            std::fs::write(r.target.join(NAME), BYTES).unwrap();
            assert_eq!(r.press(id).await.1, Some(CopyOutcome::Ingested), "{case}");
        } else if case != "a short copy" {
            assert_eq!(r.press_with(id, true, Seams::default()).await.1, Some(CopyOutcome::Ingested), "{case}");
        } else {
            continue;
        }
        r.assert_ingested_once(id, &original);
    }
}

/// A staging file nobody may rename from the marker on, until the target is asked.
fn held_until_asked(staging: PathBuf) -> Seams {
    let held: Mutex<Option<std::fs::File>> = Mutex::new(None);
    let hook: Hook = Arc::new(move |step, _| {
        match step {
            CopyStep::MarkerWritten => {
                let mut how = std::fs::OpenOptions::new();
                how.read(true);
                #[cfg(windows)]
                std::os::windows::fs::OpenOptionsExt::share_mode(&mut how, 0x1 | 0x2);
                *held.lock().unwrap() = Some(how.open(&staging)?);
            }
            CopyStep::AfterError => drop(held.lock().unwrap().take()),
            _ => {}
        }
        Ok(())
    });
    Seams { hook, ..Seams::default() }
}

/// A copy that never landed anywhere leaves nothing to ask about: the next
/// press copies, also after one more failure.
#[tokio::test]
async fn a_copy_that_never_landed_is_not_asked_about() {
    for cut in [false, true] {
        let r = rig();
        let (id, original) = r.one();
        if cut {
            r.press_with(id, false, crash_at(CopyStep::MarkerWritten)).await;
        }
        let full = Seams { free: |_| Some(1024), ..Seams::default() };
        assert_eq!(r.press_with(id, false, full).await.1, Some(CopyOutcome::Failed(codes::NO_SPACE)));
        assert!(r.row(id).copy_to.is_none(), "cut: {cut}");
        assert_eq!(r.press(id).await.1, Some(CopyOutcome::Ingested), "cut: {cut}");
        r.assert_ingested_once(id, &original);
    }
}

/// A move of the old way («Έγινε ingest») a stop cut after its rename, and the
/// setting switched on since: the press finishes that move and copies nothing,
/// the operator had taken the file into Dalet by hand. One whose file is in
/// neither folder is `Missing`, not marked. Negative control: drop
/// `Plan::FinishMove` → `Missing`.
#[tokio::test]
async fn a_cut_move_of_the_old_way_is_finished_without_a_copy() {
    let r = rig();
    let (id, original) = r.one();
    let cut = crate::ingest::mark_ingested_with(
        &r.repo,
        id,
        ACTOR,
        &r.wf,
        Duration::from_secs(20),
        |step, _| if step == Step::AfterRename { Err(anyhow::anyhow!("a test stop")) } else { Ok(()) },
        |_| {},
    )
    .await;
    assert!(cut.is_err() && !original.exists() && r.row(id).ingest_to.is_some());
    let moved = r.day.join(INGESTED_DIR).join(NAME);
    let taken = r.dir.path().join("taken");
    std::fs::rename(&moved, &taken).unwrap();
    assert_eq!(r.press(id).await.0, StartOutcome::Missing);
    assert!(!r.row(id).ingested);
    std::fs::rename(&taken, &moved).unwrap();

    assert_eq!(r.press(id).await, (started(), Some(CopyOutcome::Ingested)));
    assert!(names(&r.target).is_empty(), "it was copied");
    let row = r.row(id);
    assert!(row.ingested && row.ingest_to.is_none() && row.copy_state.is_none(), "{row:?}");
    assert_eq!(row.file_path.as_deref(), Some(moved.to_string_lossy().as_ref()));
}
