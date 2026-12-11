//! «Έγινε ingest» (P18.28), the rows: migration 48's columns, the guards that
//! keep a move and its record together, what a re-download clears, which jobs
//! a mail's button marks, and that archive and the finished-mail rules leave
//! the mark alone. The file moves are tested in `omni_broadcast::ingest`.
//! Names are invented.

use omni_core::models::{JobStatus, NewJob, ProcessedMail};
use omni_core::repository::{FinishedScope, JobArchiveOutcome, Repository, DEFAULT_DEDUP_WINDOW_HOURS};

const OWNER: &str = "host:1:0";

fn repo() -> (tempfile::TempDir, Repository) {
    let dir = tempfile::tempdir().unwrap();
    let repo = Repository::new(dir.path().join("omni.db")).unwrap();
    (dir, repo)
}

fn file(n: usize) -> String {
    format!("W:/watch/ANNA_2026-12-11/{n}_ANNA_INGEST.mxf")
}

fn moved(n: usize) -> String {
    format!("W:/watch/ANNA_2026-12-11/Ingested/{n}_ANNA_INGEST.mxf")
}

fn job(repo: &Repository, n: usize, key: Option<&str>) -> i64 {
    let mut new = NewJob::new(format!("https://example.gr/in/{n}"), format!("{n}_ANNA_INGEST"), "ANNA");
    new.email_message_id = key.map(str::to_string);
    repo.enqueue(&new, DEFAULT_DEDUP_WINDOW_HOURS).unwrap().job_id()
}

fn ended(repo: &Repository, n: usize, key: Option<&str>, status: JobStatus) -> i64 {
    let id = job(repo, n, key);
    assert!(repo.lease_job_by_id(id, OWNER, 120).unwrap());
    let path = (status == JobStatus::Completed).then(|| file(n));
    assert!(repo.finish(id, OWNER, status, None, None, path.as_deref()).unwrap());
    id
}

fn ingest(repo: &Repository, id: i64, n: usize) -> bool {
    repo.finish_ingest(id, "desk@example.gr", &file(n), Some(&moved(n)), "moved").unwrap()
}

fn events(repo: &Repository, id: i64, prefix: &str) -> usize {
    repo.get_job_events(id, 100).unwrap().iter().filter(|e| e.message.starts_with(prefix)).count()
}

/// Migration 48 adds four nullable columns, appended (old rows read as not ingested).
#[test]
fn migration_48_adds_nullable_ingest_columns() {
    let (dir, _repo) = repo();
    let conn = rusqlite::Connection::open(dir.path().join("omni.db")).unwrap();
    assert_eq!(omni_core::migrations::current_version(&conn).unwrap(), omni_core::migrations::target_version());
    let mut stmt = conn.prepare("SELECT name, \"notnull\", dflt_value FROM pragma_table_info('queue')").unwrap();
    let cols: Vec<(String, i64, Option<String>)> =
        stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).unwrap().map(Result::unwrap).collect();
    for name in ["ingested_at", "ingested_by", "ingest_from", "ingest_to"] {
        let col = cols.iter().find(|c| c.0 == name).unwrap_or_else(|| panic!("no column {name}"));
        assert_eq!((col.1, col.2.as_deref()), (0, None), "{name} is not a nullable column without default");
    }
}

/// The press is recorded once, with its event and audit row; a second press,
/// a press on another file (the job was delivered again meanwhile) and an
/// intent on a job not delivered write nothing. Negative control: dropping
/// `AND ingested_at IS NULL` from `finish_ingest` lets the second press through.
#[test]
fn the_record_is_written_once_and_only_for_the_file_it_names() {
    let (_d, repo) = repo();
    let id = ended(&repo, 1, None, JobStatus::Completed);

    // The intent: only on the recorded file of a delivered job not yet ingested.
    assert!(!repo.set_ingest_intent(id, &file(9), &moved(1)).unwrap(), "an intent for another file");
    assert!(repo.set_ingest_intent(id, &file(1), &moved(1)).unwrap());
    assert_eq!(repo.ingest_candidate(id).unwrap().unwrap().ingest_to.as_deref(), Some(moved(1).as_str()));
    assert!(!repo.clear_ingest_intent(id, &moved(9)).unwrap(), "another move's intent was cleared");

    assert!(!repo.finish_ingest(id, "desk@example.gr", &file(9), Some(&moved(1)), "moved").unwrap(), "the record names another file");
    assert!(ingest(&repo, id, 1));
    let row = repo.get_job(id).unwrap().unwrap();
    assert_eq!(row.status, JobStatus::Completed, "the press changed the status");
    assert_eq!(row.file_path.as_deref(), Some(moved(1).as_str()));
    assert_eq!(row.ingest_from.as_deref(), Some(file(1).as_str()));
    assert_eq!((row.ingested_by.as_deref(), row.ingest_to.as_deref()), (Some("desk@example.gr"), None));
    assert!(row.ingested_at.is_some());
    // Twice (two presses): nothing more.
    assert!(!repo.finish_ingest(id, "desk@example.gr", &moved(1), Some(&moved(2)), "moved").unwrap());
    assert!(!repo.set_ingest_intent(id, &moved(1), &moved(2)).unwrap());
    assert_eq!(events(&repo, id, "Ingest done by desk@example.gr"), 1);
    let audits = repo.get_recent_audit_logs(50).unwrap();
    assert_eq!(audits.iter().filter(|a| a.message.starts_with(&format!("Ingest done Job #{id} by"))).count(), 1);

    // Not delivered: no intent, no record.
    let running = job(&repo, 2, None);
    assert!(repo.lease_job_by_id(running, OWNER, 120).unwrap());
    assert!(!repo.set_ingest_intent(running, "", &moved(2)).unwrap());
    let review = ended(&repo, 3, None, JobStatus::RequiresReview);
    assert!(!repo.finish_ingest(review, "desk@example.gr", "", None, "x").unwrap());
    assert!(repo.get_job(review).unwrap().unwrap().ingested_at.is_none());

    // Nothing moved (the file had gone): marked, the path kept, no `ingest_from`.
    let gone = ended(&repo, 4, None, JobStatus::Completed);
    assert!(repo.finish_ingest(gone, "desk@example.gr", &file(4), None, "missing").unwrap());
    let row = repo.get_job(gone).unwrap().unwrap();
    assert_eq!((row.file_path.as_deref(), row.ingest_from.as_deref()), (Some(file(4).as_str()), None));
}

/// «Αναίρεση» clears the mark once, back to the file it names.
#[test]
fn the_undo_clears_once_and_only_for_the_file_it_names() {
    let (_d, repo) = repo();
    let id = ended(&repo, 1, None, JobStatus::Completed);
    assert!(!repo.clear_ingest(id, "desk@example.gr", &file(1), None, "x").unwrap(), "an undo of a job not ingested");
    assert!(ingest(&repo, id, 1));
    assert!(!repo.clear_ingest(id, "desk@example.gr", &file(1), Some(&file(1)), "x").unwrap(), "the undo named the old place");
    assert!(repo.clear_ingest(id, "desk@example.gr", &moved(1), Some(&file(1)), "moved back").unwrap());
    let row = repo.get_job(id).unwrap().unwrap();
    assert_eq!(row.file_path.as_deref(), Some(file(1).as_str()));
    assert!(row.ingested_at.is_none() && row.ingested_by.is_none() && row.ingest_from.is_none() && row.ingest_to.is_none());
    assert!(!repo.clear_ingest(id, "desk@example.gr", &file(1), None, "x").unwrap(), "twice");
    assert_eq!(events(&repo, id, "Ingest undone by"), 1);
}

/// «Νέα λήψη» of an ingested job starts it clean: the next delivery is a new file,
/// not ingested. Negative control: dropping the four `= NULL` from
/// `redownload_job_outcome` keeps the job marked after the re-download.
#[test]
fn redownload_clears_the_ingest_state() {
    let (_d, repo) = repo();
    let id = ended(&repo, 1, None, JobStatus::Completed);
    assert!(repo.set_ingest_intent(id, &file(1), &moved(1)).unwrap());
    assert!(ingest(&repo, id, 1));
    assert!(repo.redownload_job(id).unwrap());
    let row = repo.get_job(id).unwrap().unwrap();
    assert_eq!(row.status, JobStatus::Pending);
    assert!(row.ingested_at.is_none() && row.ingested_by.is_none() && row.ingest_from.is_none() && row.ingest_to.is_none(), "{row:?}");
    assert!(row.file_path.is_none());
}

/// The mail's «Έγινε ingest (n)» marks the shown delivered videos not yet
/// marked: not one that runs, failed, was put into Dalet by hand, removed,
/// archived, or is already marked, and not another mail's.
#[test]
fn mail_ingest_jobs_lists_only_visible_delivered_not_ingested() {
    let (_d, repo) = repo();
    let key = "<ingest@example.gr>";
    let first = ended(&repo, 1, Some(key), JobStatus::Completed);
    let marked = ended(&repo, 2, Some(key), JobStatus::Completed);
    assert!(ingest(&repo, marked, 2));
    let archived = ended(&repo, 3, Some(key), JobStatus::Completed);
    assert!(matches!(repo.archive_job(archived).unwrap(), JobArchiveOutcome::Archived { .. }));
    let _failed = ended(&repo, 4, Some(key), JobStatus::Failed);
    let review = ended(&repo, 5, Some(key), JobStatus::RequiresReview);
    assert!(repo.mark_completed_manually(review).unwrap());
    let running = job(&repo, 6, Some(key));
    assert!(repo.lease_job_by_id(running, OWNER, 120).unwrap());
    let last = ended(&repo, 7, Some(key), JobStatus::Completed);
    let _other = ended(&repo, 8, Some("<other@example.gr>"), JobStatus::Completed);
    assert_eq!(repo.mail_ingest_jobs(key).unwrap(), vec![first, last]);
}

/// Archive (one job, a finished mail, the nightly run) leaves the mark and the
/// path as they are; an ingested video is a delivered one, so its mail is finished.
#[test]
fn archive_and_finished_mail_leave_the_mark() {
    let (_d, repo) = repo();
    let key = "<done@example.gr>";
    repo.record_processed_mail(&ProcessedMail {
        internet_message_id: key.into(),
        source_id: Some("graph-done".into()),
        outcome: "JOBS".into(),
        from_address: Some("a.annou@example.gr".into()),
        subject: Some("ΠΛΗΜΜΥΡΑ".into()),
        jobs_json: "[]".into(),
        received_at: Some(chrono::Utc::now()),
        ..Default::default()
    })
    .unwrap();
    let id = ended(&repo, 1, Some(key), JobStatus::Completed);
    assert!(ingest(&repo, id, 1));
    let before = repo.get_job(id).unwrap().unwrap();

    let scope = FinishedScope { since: Some(chrono::Utc::now() - chrono::Duration::days(2)), active_before: None };
    let preview = repo.finished_mail(scope, |_, _| false).unwrap();
    assert_eq!(preview.keys, vec![key.to_string()], "an ingested mail is not finished");
    repo.archive_finished_mail(scope, None, "mcr", |_, _| false).unwrap();
    assert!(repo.mail_archived_at(key).unwrap().is_some());
    assert!(matches!(repo.archive_job(id).unwrap(), JobArchiveOutcome::Archived { .. }));
    let after = repo.get_job(id).unwrap().unwrap();
    assert_eq!(
        (after.status, after.file_path, after.ingested_at, after.ingested_by, after.ingest_from),
        (before.status, before.file_path, before.ingested_at, before.ingested_by, before.ingest_from)
    );
}
