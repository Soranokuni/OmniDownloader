//! «Ingest στο Dalet» (P27.1), the rows: the guards that keep a copy and its
//! record together, what an undo and a re-download do to them, and what a
//! start makes of a copy the last stop cut. The copies are tested in
//! `omni_broadcast::ingest_copy`. Names are invented.

use omni_core::models::{JobStatus, NewJob};
use omni_core::repository::{ingest_copy, CopyMarker, IngestRow, Repository, DEFAULT_DEDUP_WINDOW_HOURS};

const OWNER: &str = "host:1:0";
const FILE: &str = "W:/watch/ANNA_2026-12-11/1_ANNA_INGEST.mxf";
const MOVED: &str = "W:/watch/ANNA_2026-12-11/Ingested/1_ANNA_INGEST.mxf";
const TO: &str = "X:/dalet/1_ANNA_INGEST.mxf";

fn delivered() -> (tempfile::TempDir, Repository, i64) {
    let dir = tempfile::tempdir().unwrap();
    let repo = Repository::new(dir.path().join("omni.db")).unwrap();
    let new = NewJob::new("https://example.gr/in/1", "1_ANNA_INGEST", "ANNA");
    let id = repo.enqueue(&new, DEFAULT_DEDUP_WINDOW_HOURS).unwrap().job_id();
    assert!(repo.lease_job_by_id(id, OWNER, 120).unwrap());
    assert!(repo.finish(id, OWNER, JobStatus::Completed, None, None, Some(FILE)).unwrap());
    (dir, repo, id)
}

fn row(repo: &Repository, id: i64) -> IngestRow {
    repo.ingest_candidate(id).unwrap().unwrap()
}

fn code(repo: &Repository, id: i64) -> Option<String> {
    repo.get_job(id).unwrap().unwrap().ingest_copy_code
}

fn copied(repo: &Repository, id: i64) {
    assert!(repo.start_ingest_copy(id, FILE, false).unwrap());
    assert!(repo.set_ingest_copy_marker(id, FILE, TO, 7).unwrap());
    assert!(repo.finish_ingest_copy(id, "desk", FILE, TO, "Copied to Dalet by desk: x").unwrap());
}

/// Only a running copy of the file the job still records is marked, landed or
/// failed. Negative control: drop `ingest_copy_state = 'running'` from
/// `set_ingest_copy_marker` → the first refusal passes.
#[test]
fn a_copy_is_written_only_while_it_runs_and_the_file_is_the_same() {
    let (_d, repo, id) = delivered();
    assert!(!repo.set_ingest_copy_marker(id, FILE, TO, 7).unwrap(), "a marker with no copy running");
    assert!(!repo.start_ingest_copy(id, MOVED, false).unwrap(), "a copy of another file");
    assert!(repo.start_ingest_copy(id, FILE, false).unwrap());
    assert!(!repo.set_ingest_copy_marker(id, MOVED, TO, 7).unwrap());
    assert!(repo.set_ingest_copy_marker(id, FILE, TO, 7).unwrap());
    assert!(!repo.finish_ingest_copy(id, "desk", FILE, "X:/dalet/other.mxf", "x").unwrap(), "another marker landed");
    assert!(repo.finish_ingest_copy(id, "desk", FILE, TO, "Copied to Dalet by desk: x").unwrap());
    let r = row(&repo, id);
    assert_eq!((r.copy_state.as_deref(), r.copy_to.as_deref(), r.copy_bytes), (Some(ingest_copy::DONE), Some(TO), Some(7)));
    assert!(r.copy_at.is_some());
    assert!(!repo.fail_ingest_copy(id, FILE, "SIZE", "x", CopyMarker::Earlier(None)).unwrap(), "a landed copy failed");

    assert!(repo.ingest_copy_not_moved(id, FILE, "MOVE_IN_USE", "x").unwrap());
    assert_eq!(code(&repo, id).as_deref(), Some("MOVE_IN_USE"));
    assert_eq!(row(&repo, id).copy_state.as_deref(), Some(ingest_copy::DONE));
    // The move's own mark clears the code and keeps the record of the copy.
    assert!(repo.finish_ingest(id, "desk", FILE, Some(MOVED), "moved").unwrap());
    assert_eq!((code(&repo, id), row(&repo, id).copy_to.as_deref()), (None, Some(TO)));
    assert!(!repo.start_ingest_copy(id, MOVED, false).unwrap(), "an ingested job was copied");
}

/// The undo keeps where the copy is; a re-download forgets it. Negative
/// control: drop the `ingest_copy_state = NULL …` line of `redownload_job_outcome` → fails.
#[test]
fn undo_says_undone_and_a_redownload_clears_all() {
    let (_d, repo, id) = delivered();
    copied(&repo, id);
    assert!(repo.finish_ingest(id, "desk", FILE, Some(MOVED), "moved").unwrap());
    assert!(repo.clear_ingest(id, "desk", MOVED, Some(FILE), "back").unwrap());
    let r = row(&repo, id);
    assert_eq!((r.copy_state.as_deref(), r.copy_to.as_deref(), r.copy_bytes), (Some(ingest_copy::UNDONE), Some(TO), Some(7)));
    assert!(repo.adopt_ingest_copy(id, "desk", FILE, TO, "x").unwrap());
    assert_eq!(row(&repo, id).copy_state.as_deref(), Some(ingest_copy::DONE));

    assert!(repo.redownload_job(id).unwrap());
    let r = row(&repo, id);
    assert_eq!((r.copy_state, r.copy_to, r.copy_bytes, r.copy_at, code(&repo, id)), (None, None, None, None, None));
    assert!(!repo.fail_ingest_copy(id, FILE, "SIZE", "x", CopyMarker::Earlier(None)).unwrap(), "a job running again was written");
}

/// A job never copied is undone as before: no state appears.
#[test]
fn an_undo_without_a_copy_leaves_the_state_empty() {
    let (_d, repo, id) = delivered();
    assert!(repo.finish_ingest(id, "desk", FILE, Some(MOVED), "moved").unwrap());
    assert!(repo.clear_ingest(id, "desk", MOVED, Some(FILE), "back").unwrap());
    let r = row(&repo, id);
    assert_eq!((r.copy_state, r.copy_at), (None, None));
}

/// A start-up settles only what ran, once, and keeps the marker. Negative
/// control: also set `ingest_copy_to = NULL` there → the marker assertion fails.
#[test]
fn a_start_settles_the_copies_the_stop_cut() {
    let (_d, repo, id) = delivered();
    assert_eq!(repo.settle_interrupted_ingest_copies().unwrap(), 0);
    assert!(repo.start_ingest_copy(id, FILE, false).unwrap());
    assert!(repo.set_ingest_copy_marker(id, FILE, TO, 7).unwrap());
    assert_eq!(repo.settle_interrupted_ingest_copies().unwrap(), 1);
    assert_eq!(repo.settle_interrupted_ingest_copies().unwrap(), 0, "settled twice");
    let r = row(&repo, id);
    assert_eq!((r.copy_state.as_deref(), r.copy_to.as_deref()), (Some(ingest_copy::FAILED), Some(TO)));
    assert_eq!(code(&repo, id).as_deref(), Some("INTERRUPTED"));
    let events = repo.get_job_events(id, 100).unwrap();
    let n = events.iter().filter(|e| e.message.starts_with("Copy to Dalet failed (INTERRUPTED) for system: 1_ANNA_INGEST.mxf: ")).count();
    assert_eq!(n, 1);
    let states = repo.ingest_copy_states(&[id, 999]).unwrap();
    assert_eq!(states.len(), 1);
    assert_eq!((states[0].state.as_deref(), states[0].ingested), (Some("failed"), false));
}

/// The copy is written as landed although its audit row cannot be: the caller
/// must not take it for unwritten. Negative control: `?` on the `log_audit`
/// of `ingest_copy_landed` → `Err`.
#[test]
fn a_landed_copy_whose_audit_row_fails_is_still_landed() {
    let (dir, repo, id) = delivered();
    assert!(repo.start_ingest_copy(id, FILE, false).unwrap());
    assert!(repo.set_ingest_copy_marker(id, FILE, TO, 7).unwrap());
    rusqlite::Connection::open(dir.path().join("omni.db"))
        .unwrap()
        .execute_batch("CREATE TRIGGER no_audit BEFORE INSERT ON audit_logs BEGIN SELECT RAISE(ABORT, 'a test refuses'); END;")
        .unwrap();
    assert!(repo.finish_ingest_copy(id, "desk", FILE, TO, "Copied to Dalet by desk: x").unwrap());
    assert_eq!(row(&repo, id).copy_state.as_deref(), Some(ingest_copy::DONE));
}

/// A second copy keeps the marker of the first until it has its own, and gives
/// it back when it did not land; a settled stop leaves what was there.
/// Negative control: `ingest_copy_to = NULL` in `start_ingest_copy` → fails.
#[test]
fn a_second_copy_keeps_the_first_marker_until_it_has_its_own() {
    const NEW: &str = "X:/dalet/1_ANNA_INGEST_2.mxf";
    let (_d, repo, id) = delivered();
    let marker = |repo: &Repository| {
        let r = row(repo, id);
        (r.copy_to, r.copy_bytes, r.copy_earlier)
    };
    let first = (Some(TO.to_string()), Some(7), true);
    assert!(repo.start_ingest_copy(id, FILE, false).unwrap());
    assert!(repo.set_ingest_copy_marker(id, FILE, TO, 7).unwrap());
    assert!(repo.fail_ingest_copy(id, FILE, "CHECK_DALET", "x", CopyMarker::Keep).unwrap());
    assert_eq!(marker(&repo), (Some(TO.into()), Some(7), false));

    assert!(repo.start_ingest_copy(id, FILE, true).unwrap());
    assert_eq!(marker(&repo), first);
    assert_eq!(repo.settle_interrupted_ingest_copies().unwrap(), 1);
    assert_eq!(marker(&repo), first, "a stop before the new marker");

    assert!(repo.start_ingest_copy(id, FILE, true).unwrap());
    assert!(repo.set_ingest_copy_marker(id, FILE, NEW, 9).unwrap());
    assert_eq!(marker(&repo), (Some(NEW.into()), Some(9), false));
    assert!(repo.fail_ingest_copy(id, FILE, "UNREACHABLE", "x", CopyMarker::Earlier(Some((TO, Some(7))))).unwrap());
    assert_eq!(marker(&repo), first, "the new one did not land");

    assert!(repo.adopt_ingest_copy(id, "desk", FILE, TO, "x").unwrap());
    assert_eq!(marker(&repo), (Some(TO.into()), Some(7), false));

    // One known not to have landed leaves none.
    let (_d, repo, id) = delivered();
    assert!(repo.start_ingest_copy(id, FILE, false).unwrap());
    assert!(repo.set_ingest_copy_marker(id, FILE, TO, 7).unwrap());
    assert!(repo.fail_ingest_copy(id, FILE, "UNREACHABLE", "x", CopyMarker::Earlier(None)).unwrap());
    let r = row(&repo, id);
    assert_eq!((r.copy_to, r.copy_bytes), (None, None));
}

/// The question of a second copy says when the first one landed: neither a move that did not follow
/// nor the undo changes that time; a copy that failed has the time of its failure.
/// Negative control: set `ingest_copy_at` again in `clear_ingest` or in `ingest_copy_not_moved` → fails.
#[test]
fn the_time_of_a_landed_copy_stays_when_it_landed() {
    let landed: chrono::DateTime<chrono::Utc> = "2026-12-11T08:00:00Z".parse().unwrap();
    for not_moved in [false, true] {
        let (dir, repo, id) = delivered();
        let set_landed = || {
            let conn = rusqlite::Connection::open(dir.path().join("omni.db")).unwrap();
            assert_eq!(conn.execute("UPDATE queue SET ingest_copy_at = '2026-12-11T08:00:00.000Z' WHERE id = ?1", [id]).unwrap(), 1);
        };
        copied(&repo, id);
        set_landed();
        assert_eq!(row(&repo, id).copy_at, Some(landed));
        if not_moved {
            assert!(repo.ingest_copy_not_moved(id, FILE, "MOVE_IN_USE", "x").unwrap());
            assert_eq!((row(&repo, id).copy_at, code(&repo, id).as_deref()), (Some(landed), Some("MOVE_IN_USE")), "a move that did not follow");
        }
        assert!(repo.finish_ingest(id, "desk", FILE, Some(MOVED), "moved").unwrap());
        assert!(repo.clear_ingest(id, "desk", MOVED, Some(FILE), "back").unwrap());
        let r = row(&repo, id);
        assert_eq!((r.copy_state.as_deref(), r.copy_at), (Some(ingest_copy::UNDONE), Some(landed)), "the undo (not moved before: {not_moved})");

        assert!(repo.start_ingest_copy(id, FILE, true).unwrap());
        set_landed();
        assert!(repo.fail_ingest_copy(id, FILE, "SIZE", "x", CopyMarker::Keep).unwrap());
        assert!(row(&repo, id).copy_at > Some(landed), "a failure without its own time");
    }
}
