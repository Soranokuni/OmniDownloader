//! MCR's «Απόρριψη» of a whole mail (P18.14): every video of the mail that
//! has not reached the watchfolder is stopped and hidden, the mail moves to
//! «Αρχειοθετημένα», and «Επαναφορά» restores exactly what the archive removed.

use omni_core::models::{JobStage, JobStatus, JobsFilter, JobsView, NewJob, ProcessedMail};
use omni_core::repository::{
    ArchiveOutcome, ArchivedJob, MailArchive, RemoveOutcome, Repository, UnarchiveOutcome, DEFAULT_DEDUP_WINDOW_HOURS,
};

const OWNER: &str = "host:1:0";

fn repo() -> (tempfile::TempDir, Repository) {
    let dir = tempfile::tempdir().unwrap();
    let repo = Repository::new(dir.path().join("omni.db")).unwrap();
    (dir, repo)
}

fn mail(repo: &Repository, key: &str, outcome: &str) {
    repo.record_processed_mail(&ProcessedMail {
        internet_message_id: key.into(),
        source_id: Some(format!("graph-{key}")),
        outcome: outcome.into(),
        from_address: Some("reporter@example.gr".into()),
        subject: Some("ΠΥΡΚΑΓΙΑ ΣΤΑ ΧΑΝΙΑ".into()),
        jobs_json: "[]".into(),
        received_at: Some(chrono::Utc::now()),
        ..Default::default()
    })
    .unwrap();
}

/// Queue a job of mail `key` (`None`: added by hand).
fn job(repo: &Repository, key: Option<&str>, n: usize) -> i64 {
    let mut new = NewJob::new(format!("https://example.gr/v/{n}"), format!("{n}_KOUTSAKI_PYRKAGIA"), "KOUTSAKI");
    new.email_message_id = key.map(str::to_string);
    repo.enqueue(&new, DEFAULT_DEDUP_WINDOW_HOURS).unwrap().job_id()
}

/// A job of mail `key` leased and moved to `stage`.
fn running(repo: &Repository, key: &str, n: usize, stage: JobStage) -> i64 {
    let id = job(repo, Some(key), n);
    assert!(repo.lease_job_by_id(id, OWNER, 120).unwrap());
    assert!(repo.set_stage(id, OWNER, stage).unwrap());
    id
}

/// A job of mail `key` run to `status` the way a worker would.
fn finished(repo: &Repository, key: &str, n: usize, status: JobStatus) -> i64 {
    let id = job(repo, Some(key), n);
    assert!(repo.lease_job_by_id(id, OWNER, 120).unwrap());
    let file = (status == JobStatus::Completed).then(|| format!("W:/watch/{n}_KOUTSAKI_PYRKAGIA.mxf"));
    assert!(repo.finish(id, OWNER, status, None, None, file.as_deref()).unwrap());
    id
}

fn ids(repo: &Repository, view: JobsView) -> Vec<i64> {
    repo.list_jobs_page(view, &JobsFilter::default(), 1, 100).unwrap().jobs.iter().map(|j| j.id).collect()
}

fn archived(outcome: ArchiveOutcome) -> MailArchive {
    match outcome {
        ArchiveOutcome::Archived(report) => report,
        other => panic!("not archived: {other:?}"),
    }
}

/// The archive stops and hides what waits, runs or needs a person; it leaves
/// what is delivering or delivered, and never another mail's job.
/// Negative control: dropping the `archived_at` UPDATE in `archive_mail_in`
/// fails the `mail_archived_at` check; removing the TooLate arm of
/// `remove_in` fails the delivering checks.
#[test]
fn archive_stops_and_hides_live_jobs_and_leaves_delivered_ones() {
    let (_d, repo) = repo();
    let key = "<fire@example.gr>";
    mail(&repo, key, "JOBS");
    mail(&repo, "<other@example.gr>", "JOBS");

    let delivered = finished(&repo, key, 1, JobStatus::Completed);
    let delivering = running(&repo, key, 2, JobStage::Deliver);
    let downloading = running(&repo, key, 3, JobStage::Download);
    let review = finished(&repo, key, 4, JobStatus::RequiresReview);
    let waiting = job(&repo, Some(key), 5);
    let other_mail = job(&repo, Some("<other@example.gr>"), 6);
    let by_hand = job(&repo, None, 7);

    let report = archived(repo.archive_mail(key, "mcr@example.gr").unwrap());
    assert_eq!(
        report,
        MailArchive {
            removed: vec![
                ArchivedJob { id: downloading, was: JobStatus::Running },
                ArchivedJob { id: review, was: JobStatus::RequiresReview },
                ArchivedJob { id: waiting, was: JobStatus::Pending },
            ],
            delivering: 1,
            finished: 1,
            already_removed: 0,
        }
    );
    assert!(repo.mail_archived_at(key).unwrap().is_some(), "the mail is not archived");
    assert!(repo.mail_archived_at("<other@example.gr>").unwrap().is_none());

    // Stopped: cancelled and hidden; the worker can record no delivery.
    for id in [downloading, waiting] {
        let row = repo.get_job(id).unwrap().unwrap();
        assert_eq!(row.status, JobStatus::Cancelled, "#{id}");
        assert!(row.removed_at.is_some() && row.cleared_at.is_some(), "#{id}");
    }
    assert!(!repo.owns_lease(downloading, OWNER).unwrap(), "the worker keeps its lease");
    assert!(!repo.set_delivered_file(downloading, OWNER, "W:/watch/3.mxf", 1.0).unwrap());
    // A job that waits for a person keeps its status, hidden.
    let row = repo.get_job(review).unwrap().unwrap();
    assert_eq!(row.status, JobStatus::RequiresReview);
    assert!(row.removed_at.is_some());

    // Left alone: the delivering job keeps its lease, the delivered one its file.
    let row = repo.get_job(delivering).unwrap().unwrap();
    assert_eq!((row.status, row.stage), (JobStatus::Running, JobStage::Deliver));
    assert!(row.removed_at.is_none() && row.cleared_at.is_none());
    assert!(repo.owns_lease(delivering, OWNER).unwrap(), "the delivering worker lost its lease");
    let row = repo.get_job(delivered).unwrap().unwrap();
    assert_eq!(row.status, JobStatus::Completed);
    assert!(row.removed_at.is_none() && row.file_path.is_some());
    // Another mail's job and one added by hand are not this mail's.
    for id in [other_mail, by_hand] {
        let row = repo.get_job(id).unwrap().unwrap();
        assert_eq!(row.status, JobStatus::Pending, "#{id}");
        assert!(row.removed_at.is_none(), "#{id}");
    }

    // The status pages: the hidden jobs are gone, the delivered one stays.
    let live = ids(&repo, JobsView::Live);
    assert!(!live.contains(&downloading) && !live.contains(&waiting), "{live:?}");
    assert!(live.contains(&other_mail) && live.contains(&delivering));
    assert!(!ids(&repo, JobsView::Review).contains(&review));
    assert!(ids(&repo, JobsView::Completed).contains(&delivered));

    let audit = repo.get_recent_audit_logs(20).unwrap();
    assert!(
        audit.iter().any(|a| a.category == "EMAIL" && a.message.contains("archived by mcr@example.gr")),
        "no audit row"
    );
}

/// «Επαναφορά» restores the jobs the archive removed and nothing else: not a
/// job removed one by one before the archive, nor one restored and removed
/// again by hand while the mail was archived.
/// Negative control: dropping `AND (?3 IS NULL OR removed_at = ?3)` from
/// `restore_in` restores the job removed again by hand.
#[test]
fn unarchive_restores_exactly_the_jobs_the_archive_removed() {
    let (_d, repo) = repo();
    let key = "<flood@example.gr>";
    mail(&repo, key, "JOBS");
    let removed_before = job(&repo, Some(key), 1);
    assert_eq!(repo.remove_job(removed_before).unwrap(), RemoveOutcome::Removed { was: JobStatus::Pending });
    let a = job(&repo, Some(key), 2);
    let b = job(&repo, Some(key), 3);

    let report = archived(repo.archive_mail(key, "mcr").unwrap());
    let removed: Vec<i64> = report.removed.iter().map(|j| j.id).collect();
    assert_eq!(removed, vec![a, b]);
    assert_eq!(report.already_removed, 1);
    assert_eq!(repo.mail_archive_job_ids(key).unwrap(), vec![a, b]);

    // MCR restores `a` from the open mail and removes it again: their own decision.
    assert!(repo.restore_job(a).unwrap());
    std::thread::sleep(std::time::Duration::from_millis(5));
    assert!(matches!(repo.remove_job(a).unwrap(), RemoveOutcome::Removed { .. }));
    assert_eq!(repo.mail_archive_job_ids(key).unwrap(), vec![b]);

    assert_eq!(repo.unarchive_mail(key, "mcr").unwrap(), UnarchiveOutcome::Unarchived { restored: vec![b] });
    assert!(repo.mail_archived_at(key).unwrap().is_none());
    // Restored as restore_job does: shown again, still cancelled until «Δοκιμή ξανά».
    let row = repo.get_job(b).unwrap().unwrap();
    assert_eq!(row.status, JobStatus::Cancelled);
    assert!(row.removed_at.is_none() && row.cleared_at.is_none());
    for id in [removed_before, a] {
        assert!(repo.get_job(id).unwrap().unwrap().removed_at.is_some(), "#{id} was restored");
    }
    assert!(repo.mail_archive_job_ids(key).unwrap().is_empty());
    assert!(repo.retry_job(b, None).unwrap(), "the undo cannot run it again");
    assert_eq!(repo.get_job(b).unwrap().unwrap().status, JobStatus::Pending);
}

/// Archiving an archived mail changes nothing; «Επαναφορά» of a mail that is
/// not archived neither. Negative control: removing the `AlreadyArchived`
/// early return in `archive_mail_in` makes the second archive report `Archived`.
#[test]
fn archiving_twice_does_nothing() {
    let (_d, repo) = repo();
    let key = "<twice@example.gr>";
    mail(&repo, key, "JOBS");
    let id = job(&repo, Some(key), 1);
    archived(repo.archive_mail(key, "mcr").unwrap());
    let at = repo.mail_archived_at(key).unwrap();
    let row = repo.get_job(id).unwrap().unwrap();
    let audits = repo.get_recent_audit_logs(100).unwrap().len();

    assert_eq!(repo.archive_mail(key, "mcr").unwrap(), ArchiveOutcome::AlreadyArchived);
    assert_eq!(repo.mail_archived_at(key).unwrap(), at);
    let again = repo.get_job(id).unwrap().unwrap();
    assert_eq!((again.removed_at, again.updated_at, again.status), (row.removed_at, row.updated_at, row.status));
    assert_eq!(repo.get_recent_audit_logs(100).unwrap().len(), audits, "a second audit row");
    assert_eq!(repo.mail_archive_job_ids(key).unwrap(), vec![id]);

    assert!(matches!(repo.unarchive_mail(key, "mcr").unwrap(), UnarchiveOutcome::Unarchived { .. }));
    assert_eq!(repo.unarchive_mail(key, "mcr").unwrap(), UnarchiveOutcome::NotArchived);
    assert_eq!(repo.archive_mail("<none@example.gr>", "mcr").unwrap(), ArchiveOutcome::NoSuchMail);
    assert_eq!(repo.unarchive_mail("<none@example.gr>", "mcr").unwrap(), UnarchiveOutcome::NoSuchMail);
}

/// An ignored mail, and one the watcher could not read, are archived too. An
/// archived mail is not read again by itself: its pending re-read is dropped
/// and the automatic re-read of failed mail passes it by.
/// Negative control: dropping `AND p.archived_at IS NULL` from
/// `request_failed_mail_auto_retry` queues the archived failed mail.
#[test]
fn an_archived_mail_is_not_read_again_by_itself() {
    let (_d, repo) = repo();
    mail(&repo, "<ignored@example.gr>", "IGNORED");
    assert_eq!(archived(repo.archive_mail("<ignored@example.gr>", "mcr").unwrap()), MailArchive::default());
    assert!(repo.mail_archived_at("<ignored@example.gr>").unwrap().is_some());

    mail(&repo, "<failed@example.gr>", "FAILED");
    mail(&repo, "<asked@example.gr>", "FAILED");
    repo.request_mail_reprocess("<asked@example.gr>", "mcr").unwrap();
    archived(repo.archive_mail("<failed@example.gr>", "mcr").unwrap());
    archived(repo.archive_mail("<asked@example.gr>", "mcr").unwrap());
    assert!(repo.pending_mail_reprocess().unwrap().is_empty(), "the archived mail is still read again");
    let since = chrono::Utc::now() - chrono::Duration::days(1);
    assert!(repo.request_failed_mail_auto_retry(since, "restart").unwrap().is_empty(), "an archived mail is read again");

    // After «Επαναφορά» the system gives it its chance again.
    repo.unarchive_mail("<failed@example.gr>", "mcr").unwrap();
    let queued: Vec<String> = repo.request_failed_mail_auto_retry(since, "restart").unwrap().into_iter().map(|(k, _)| k).collect();
    assert_eq!(queued, vec!["<failed@example.gr>".to_string()]);
}

/// P18.14 review: an archived mail gets no re-read request, from the MCR desk,
/// the administrator or the command line (they all ask
/// `request_mail_reprocess`); after «Επαναφορά» it may again.
/// Negative control: without the `archived_at` check in
/// `request_mail_reprocess` the request is queued.
#[test]
fn an_archived_mail_gets_no_reprocess_request() {
    let (_d, repo) = repo();
    let key = "<again@example.gr>";
    mail(&repo, key, "FAILED");
    archived(repo.archive_mail(key, "mcr").unwrap());
    let err = repo.request_mail_reprocess(key, "it@example.gr").unwrap_err();
    assert!(err.is::<omni_core::repository::MailArchived>(), "{err:#}");
    assert!(repo.pending_mail_reprocess().unwrap().is_empty(), "the request was queued");
    assert!(repo.mail_archived_at(key).unwrap().is_some());

    repo.unarchive_mail(key, "mcr").unwrap();
    repo.request_mail_reprocess(key, "it@example.gr").unwrap();
    assert_eq!(repo.pending_mail_reprocess().unwrap().len(), 1);
}

/// P18.17, concurrency risk 12: a video archived one by one is not touched by
/// the mail's «Απόρριψη» (counted as already removed) nor brought back by its
/// «Επαναφορά»; «Αφαίρεση» and «Αρχειοθέτηση» refuse each other's job.
#[test]
fn archive_remove_and_mail_archive_do_not_mix() {
    use omni_core::repository::JobArchiveOutcome;
    let (_d, repo) = repo();
    let key = "<mix@example.gr>";
    mail(&repo, key, "JOBS");
    let delivered = finished(&repo, key, 1, JobStatus::Completed);
    let review = finished(&repo, key, 2, JobStatus::RequiresReview);

    assert!(matches!(repo.archive_job(delivered).unwrap(), JobArchiveOutcome::Archived { .. }));
    assert_eq!(repo.remove_job(delivered).unwrap(), RemoveOutcome::NotRemovable, "remove after archive");
    assert!(matches!(repo.remove_job(review).unwrap(), RemoveOutcome::Removed { .. }));
    assert_eq!(repo.archive_job(review).unwrap(), JobArchiveOutcome::NotArchivable, "archive after remove");

    let report = archived(repo.archive_mail(key, "mcr").unwrap());
    assert_eq!(report.already_removed, 2, "{report:?}");
    assert!(report.removed.is_empty());
    repo.unarchive_mail(key, "mcr").unwrap();
    let row = repo.get_job(delivered).unwrap().unwrap();
    assert!(row.removed_at.is_some(), "the mail's «Επαναφορά» restored a video archived on its own");
    assert_eq!(row.removed_kind.as_deref(), Some("archive"));
}

/// R2 (b): «Απόρριψη» of a mail leaves a video whose delivery result is
/// unknown visible and waiting, and reports it as one it could not stop.
#[test]
fn a_mail_abort_leaves_a_video_whose_delivery_result_is_unknown() {
    let (dir, repo) = repo();
    let key = "<unknown@example.gr>";
    mail(&repo, key, "JOBS");
    let id = running(&repo, key, 1, JobStage::Deliver);
    let watch = dir.path().join("watch").join("1_KOUTSAKI_PYRKAGIA.mxf");
    assert!(repo.mark_delivering(id, OWNER, &watch.to_string_lossy(), 4096).unwrap());
    let ready = dir.path().join("temp").join("jobs").join(id.to_string()).join("out.mxf");
    assert!(repo.park_for_delivery(id, OWNER, &ready.to_string_lossy(), 4096, "00", 1.0).unwrap());
    assert!(repo.requeue_waiting_delivery(id, OWNER, chrono::Duration::zero(), "waits").unwrap());
    let waiting = job(&repo, Some(key), 2);

    let report = archived(repo.archive_mail(key, "mcr").unwrap());
    assert_eq!(report.delivering, 1, "{report:?}");
    assert_eq!(report.removed, vec![ArchivedJob { id: waiting, was: JobStatus::Pending }]);
    let row = repo.get_job(id).unwrap().unwrap();
    assert_eq!((row.status, row.delivery_wait), (JobStatus::Pending, true));
    assert!(row.removed_at.is_none() && row.cleared_at.is_none());
}
