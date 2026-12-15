//! «Καθαρισμός λίστας» and the nightly archive of finished mail (P18.15):
//! every mail whose videos have all ended (or that made none) moves to
//! «Αρχειοθετημένα». Only the mail is marked: no video is stopped, hidden or
//! taken off a list, and «Αναίρεση» lists exactly that batch again.

use std::collections::HashMap;

use omni_core::models::{JobStage, JobStatus, NewJob, ProcessedMail};
use omni_core::repository::{FinishedScope, RemoveOutcome, Repository, DEFAULT_DEDUP_WINDOW_HOURS};
use omni_core::scheduler::{default_tasks, MAIL_ARCHIVE_TASK};
use omni_core::timestamps::local_midnight;

const OWNER: &str = "host:1:0";

fn repo() -> (tempfile::TempDir, Repository) {
    let dir = tempfile::tempdir().unwrap();
    let repo = Repository::new(dir.path().join("omni.db")).unwrap();
    (dir, repo)
}

/// The Email tab's rule is in omni-email; here, links wait when the stored
/// summary says so (`omni_email::inbox::stored_links_wait_past_limit` is
/// tested in `inbox_tests`).
fn no_links_wait(_: Option<&str>, _: &str) -> bool {
    false
}

fn links_wait_if_marked(parse_json: Option<&str>, _: &str) -> bool {
    parse_json.is_some_and(|p| p.contains("TOO_MANY_LINKS"))
}

fn mail_at(repo: &Repository, key: &str, outcome: &str, received: chrono::DateTime<chrono::Utc>) {
    repo.record_processed_mail(&ProcessedMail {
        internet_message_id: key.into(),
        source_id: Some(format!("graph-{key}")),
        outcome: outcome.into(),
        from_address: Some("reporter@example.gr".into()),
        subject: Some("ΠΛΗΜΜΥΡΑ ΣΤΟ ΗΡΑΚΛΕΙΟ".into()),
        jobs_json: "[]".into(),
        received_at: Some(received),
        ..Default::default()
    })
    .unwrap();
}

fn mail(repo: &Repository, key: &str, outcome: &str) {
    mail_at(repo, key, outcome, chrono::Utc::now());
}

fn job(repo: &Repository, key: &str, n: usize) -> i64 {
    let mut new = NewJob::new(format!("https://example.gr/v/{n}"), format!("{n}_MAVRAKI_PLIMMYRA"), "MAVRAKI");
    new.email_message_id = Some(key.to_string());
    repo.enqueue(&new, DEFAULT_DEDUP_WINDOW_HOURS).unwrap().job_id()
}

fn ended(repo: &Repository, key: &str, n: usize, status: JobStatus) -> i64 {
    let id = job(repo, key, n);
    assert!(repo.lease_job_by_id(id, OWNER, 120).unwrap());
    let file = (status == JobStatus::Completed).then(|| format!("W:/watch/{n}_MAVRAKI_PLIMMYRA.mxf"));
    assert!(repo.finish(id, OWNER, status, None, None, file.as_deref()).unwrap());
    id
}

fn delivering(repo: &Repository, key: &str, n: usize) -> i64 {
    let id = job(repo, key, n);
    assert!(repo.lease_job_by_id(id, OWNER, 120).unwrap());
    assert!(repo.set_stage(id, OWNER, JobStage::Deliver).unwrap());
    id
}

/// MCR tidies the review list: every failure so far is cleared (not removed).
fn clear_review(repo: &Repository) {
    std::thread::sleep(std::time::Duration::from_millis(5));
    assert!(repo.hide_old_review(0).unwrap() > 0);
}

type Snapshot = (JobStatus, bool, bool, bool);

/// Each video's status and whether it is cleared, removed, and touched by a person.
fn snapshot(repo: &Repository, ids: &[i64]) -> HashMap<i64, Snapshot> {
    ids.iter()
        .map(|&id| {
            let j = repo.get_job(id).unwrap().unwrap();
            (id, (j.status, j.cleared_at.is_some(), j.removed_at.is_some(), j.human_touched))
        })
        .collect()
}

fn sorted(mut keys: Vec<String>) -> Vec<String> {
    keys.sort();
    keys
}

/// The desk of one morning: three finished mails, four open ones, one
/// archived before, one outside the window.
struct Desk {
    jobs: Vec<i64>,
    failed_cleared: i64,
    failed_open: i64,
}

fn desk(repo: &Repository) -> Desk {
    // Finished: delivered + cancelled + a failure MCR cleared.
    mail(repo, "<a-done@example.gr>", "JOBS");
    let delivered = ended(repo, "<a-done@example.gr>", 1, JobStatus::Completed);
    let failed_cleared = ended(repo, "<a-done@example.gr>", 2, JobStatus::Failed);
    let cancelled = ended(repo, "<a-done@example.gr>", 3, JobStatus::Cancelled);
    clear_review(repo);
    // Finished: made no video.
    mail(repo, "<b-nolinks@example.gr>", "NO_LINKS");
    // Finished: its one video was removed by MCR (cancelled and hidden).
    mail(repo, "<c-removed@example.gr>", "JOBS");
    let removed = job(repo, "<c-removed@example.gr>", 4);
    assert_eq!(repo.remove_job(removed).unwrap(), RemoveOutcome::Removed { was: JobStatus::Pending });
    // Open: one delivered, one still waiting.
    mail(repo, "<d-waiting@example.gr>", "JOBS");
    let d1 = ended(repo, "<d-waiting@example.gr>", 5, JobStatus::Completed);
    let d2 = job(repo, "<d-waiting@example.gr>", 6);
    // Open: needs a person.
    mail(repo, "<e-review@example.gr>", "JOBS");
    let review = ended(repo, "<e-review@example.gr>", 7, JobStatus::RequiresReview);
    // Open: on its way to the watchfolder.
    mail(repo, "<f-delivering@example.gr>", "JOBS");
    let deliver = delivering(repo, "<f-delivering@example.gr>", 8);
    // Open: a failure nobody has looked at yet (still on the review list).
    mail(repo, "<i-failed@example.gr>", "JOBS");
    let failed_open = ended(repo, "<i-failed@example.gr>", 9, JobStatus::Failed);
    // Archived one by one before: not counted, not touched.
    mail(repo, "<g-archived@example.gr>", "NO_LINKS");
    assert!(matches!(
        repo.archive_mail("<g-archived@example.gr>", "mcr").unwrap(),
        omni_core::repository::ArchiveOutcome::Archived(_)
    ));
    // Outside a two-day window.
    mail_at(repo, "<h-old@example.gr>", "NO_LINKS", chrono::Utc::now() - chrono::Duration::days(5));
    Desk {
        jobs: vec![delivered, failed_cleared, cancelled, removed, d1, d2, review, deliver, failed_open],
        failed_cleared,
        failed_open,
    }
}

fn window() -> FinishedScope {
    FinishedScope { since: Some(chrono::Utc::now() - chrono::Duration::days(2)), active_before: None }
}

const FINISHED: [&str; 3] = ["<a-done@example.gr>", "<b-nolinks@example.gr>", "<c-removed@example.gr>"];
const OPEN: [&str; 4] =
    ["<d-waiting@example.gr>", "<e-review@example.gr>", "<f-delivering@example.gr>", "<i-failed@example.gr>"];

/// Only finished mail is archived, and no video changes: not its status, nor
/// whether it is cleared, removed or touched by a person. A mail with a video
/// waiting, needing a person, delivering or failed and not cleared stays open.
/// Negative controls: dropping the `q.status NOT IN (...)` test from
/// `finished_mail_in` counts the open mails as finished; archiving through
/// `archive_mail_in` (the single «Απόρριψη») hides the cleared failure and the
/// cancelled video and marks them touched.
#[test]
fn only_finished_mail_is_archived_and_no_video_changes_status() {
    let (_d, repo) = repo();
    let desk = desk(&repo);
    let before = snapshot(&repo, &desk.jobs);

    let preview = repo.finished_mail(window(), no_links_wait).unwrap();
    assert_eq!(sorted(preview.keys.clone()), FINISHED.map(String::from).to_vec());
    assert_eq!(preview.kept_open, OPEN.len());
    assert_eq!(snapshot(&repo, &desk.jobs), before, "the count changed a video");

    let done = repo.archive_finished_mail(window(), None, "mcr", no_links_wait).unwrap();
    assert_eq!(sorted(done.keys.clone()), FINISHED.map(String::from).to_vec());
    assert_eq!(done.kept_open, OPEN.len());
    assert_eq!(snapshot(&repo, &desk.jobs), before, "a batch archive changed a video");
    for key in FINISHED {
        assert!(repo.mail_archived_at(key).unwrap().is_some(), "{key} not archived");
    }
    for key in OPEN.into_iter().chain(["<h-old@example.gr>"]) {
        assert!(repo.mail_archived_at(key).unwrap().is_none(), "{key} archived");
    }
    // The failure nobody looked at is still on the review list.
    let failed = repo.get_job(desk.failed_open).unwrap().unwrap();
    assert!(failed.cleared_at.is_none() && failed.removed_at.is_none());

    // A second click finds nothing more and changes nothing.
    let again = repo.archive_finished_mail(window(), None, "mcr", no_links_wait).unwrap();
    assert!(again.keys.is_empty());
    assert_eq!(again.kept_open, OPEN.len());
}

/// A failure keeps its mail open until MCR clears it from the review list;
/// then the mail is finished and archived, the failure left as it is.
/// Negative control: dropping `OR (q.status = 'FAILED' AND q.cleared_at IS
/// NULL)` from `finished_mail_in` archives the mail at once.
#[test]
fn an_uncleared_failure_keeps_its_mail_open_until_mcr_clears_it() {
    let (_d, repo) = repo();
    let key = "<failed@example.gr>";
    mail(&repo, key, "JOBS");
    let id = ended(&repo, key, 1, JobStatus::Failed);

    let first = repo.archive_finished_mail(FinishedScope::default(), None, "mcr", no_links_wait).unwrap();
    assert!(first.keys.is_empty() && first.kept_open == 1, "{first:?}");
    assert!(repo.mail_archived_at(key).unwrap().is_none());

    clear_review(&repo);
    let before = snapshot(&repo, &[id]);
    let second = repo.archive_finished_mail(FinishedScope::default(), None, "mcr", no_links_wait).unwrap();
    assert_eq!((second.keys, second.kept_open), (vec![key.to_string()], 0));
    assert_eq!(snapshot(&repo, &[id]), before);
}

/// The mail itself failed (the watcher gave up on it), or links past the
/// per-mail limit still wait for MCR: open, by the batch and by the night.
/// Negative controls: dropping `p.outcome = 'FAILED'` archives the failed
/// mail; ignoring `links_wait` archives the mail with waiting links.
#[test]
fn a_failed_mail_and_one_with_links_waiting_past_the_limit_stay_open() {
    let (_d, repo) = repo();
    let (failed, flood, plain) = ("<gave-up@example.gr>", "<flood@example.gr>", "<plain@example.gr>");
    mail(&repo, failed, "FAILED");
    mail(&repo, plain, "NO_LINKS");
    mail(&repo, flood, "JOBS");
    let mut row = repo.get_processed_mail(flood).unwrap().unwrap();
    row.parse_json = Some(
        serde_json::json!({ "outcome": "JOBS", "warnings": [{ "code": "TOO_MANY_LINKS", "detail": "1" }],
                            "over_limit": ["https://example.gr/v/101"] })
        .to_string(),
    );
    repo.record_processed_mail(&row).unwrap();

    let done = repo.archive_finished_mail(FinishedScope::default(), None, "mcr", links_wait_if_marked).unwrap();
    assert_eq!((done.keys, done.kept_open), (vec![plain.to_string()], 2));
    let tomorrow = local_midnight(local_midnight(chrono::Utc::now()) + chrono::Duration::hours(36));
    let night = repo.archive_finished_before_today(tomorrow, "system", links_wait_if_marked).unwrap();
    assert!(night.keys.is_empty() && night.kept_open == 2, "{night:?}");
    for key in [failed, flood] {
        assert!(repo.mail_archived_at(key).unwrap().is_none(), "{key} archived");
    }
}

/// The confirmed list: only its keys, and only while still finished.
/// Negative control: ignoring `only` in `archive_finished_mail` archives all three.
#[test]
fn only_the_confirmed_mails_are_archived() {
    let (_d, repo) = repo();
    desk(&repo);
    let only = vec!["<a-done@example.gr>".to_string(), "<d-waiting@example.gr>".to_string()];
    let done = repo.archive_finished_mail(window(), Some(&only), "mcr", no_links_wait).unwrap();
    assert_eq!(done.keys, vec!["<a-done@example.gr>".to_string()]);
    assert!(repo.mail_archived_at("<b-nolinks@example.gr>").unwrap().is_none());
    assert!(repo.mail_archived_at("<d-waiting@example.gr>").unwrap().is_none());
}

/// «Αναίρεση» lists exactly that batch again and touches no video; a mail
/// archived on its own before stays archived.
/// Negative control: dropping the commit in `unarchive_mails` leaves the batch archived.
#[test]
fn the_batch_undo_restores_exactly_that_batch() {
    let (_d, repo) = repo();
    let desk = desk(&repo);
    let before = snapshot(&repo, &desk.jobs);
    let done = repo.archive_finished_mail(window(), None, "mcr", no_links_wait).unwrap();

    let restored = repo.unarchive_mails(&done.keys, "mcr").unwrap();
    assert_eq!(sorted(restored.iter().map(|(k, _)| k.clone()).collect()), FINISHED.map(String::from).to_vec());
    assert!(restored.iter().all(|(_, jobs)| jobs.is_empty()), "{restored:?}");
    for key in FINISHED {
        assert!(repo.mail_archived_at(key).unwrap().is_none(), "{key} still archived");
    }
    assert!(repo.mail_archived_at("<g-archived@example.gr>").unwrap().is_some(), "another archive was undone");
    assert_eq!(snapshot(&repo, &desk.jobs), before);
    // The cleared failure stays cleared; the video MCR removed stays removed.
    assert!(repo.get_job(desk.failed_cleared).unwrap().unwrap().cleared_at.is_some());
    assert!(repo.get_job(desk.jobs[3]).unwrap().unwrap().removed_at.is_some());
}

/// The nightly run archives finished mail whose last activity was before the
/// start of the local day it runs in, never the day's own mail, and changes
/// no video. The clock is injected. Negative control: dropping the
/// `active_before` test in `finished_mail_in` archives today's mail at 23:59:59.
#[test]
fn the_nightly_run_archives_only_mail_last_active_before_local_midnight() {
    let (_d, repo) = repo();
    let desk = desk(&repo);
    let before = snapshot(&repo, &desk.jobs);
    let set_up = chrono::Utc::now();
    let tomorrow = local_midnight(local_midnight(set_up) + chrono::Duration::hours(36));

    // The last second of today: everything was active today.
    let late = repo.archive_finished_before_today(tomorrow - chrono::Duration::seconds(1), "system", no_links_wait).unwrap();
    assert!(late.keys.is_empty(), "today's mail archived: {:?}", late.keys);
    assert_eq!(late.kept_open, 0, "open mail of today counted");

    // Just after midnight: yesterday's finished mail goes, the open stays.
    let night = repo.archive_finished_before_today(tomorrow + chrono::Duration::minutes(30), "system", no_links_wait).unwrap();
    let mut expected: Vec<String> = FINISHED.iter().chain(["<h-old@example.gr>"].iter()).map(|s| s.to_string()).collect();
    expected.sort();
    assert_eq!(sorted(night.keys), expected);
    assert_eq!(night.kept_open, OPEN.len());
    assert_eq!(snapshot(&repo, &desk.jobs), before, "the nightly run changed a video");
    for key in OPEN {
        assert!(repo.mail_archived_at(key).unwrap().is_none(), "{key} archived");
    }
    let audit = repo.get_recent_audit_logs(50).unwrap();
    assert!(
        audit.iter().any(|l| l.message.contains("Finished mail archived by system: 4 archived, 4 still open")),
        "no audit row for the nightly run"
    );
}

/// An install upgraded from a build without the task gets it at the next
/// start, scheduled forward. Negative control: removing the task from
/// `default_tasks` fails the lookup.
#[test]
fn an_existing_install_gets_the_nightly_task() {
    let (_d, repo) = repo();
    let old: Vec<_> = default_tasks().into_iter().filter(|t| t.name != MAIL_ARCHIVE_TASK).collect();
    repo.ensure_scheduled_tasks(&old).unwrap();
    assert!(repo.list_scheduled_tasks(&old).unwrap().iter().all(|t| t.name != MAIL_ARCHIVE_TASK));

    repo.ensure_scheduled_tasks(&default_tasks()).unwrap();
    let task = repo
        .list_scheduled_tasks(&default_tasks())
        .unwrap()
        .into_iter()
        .find(|t| t.name == MAIL_ARCHIVE_TASK)
        .expect("the nightly mail archive is registered");
    assert!(task.enabled);
    assert!(task.next_run.is_some_and(|n| n > chrono::Utc::now()));
}

/// A video in its automatic retry window is not finished (P18.15 review). The
/// worker's retry policy (`retry_by_policy` → `requeue_retry`) puts a failed
/// run back to PENDING with `not_before`; only a run past its retries or its
/// retry age, or with a code that is not retried, ends FAILED. So the first
/// mail stays open and the second (its failure cleared by MCR) is archived,
/// by the batch and by the night.
/// Negative control: counting PENDING as ended in `finished_mail_in` makes
/// the batch take the retrying mail.
#[test]
fn a_video_waiting_for_its_automatic_retry_keeps_its_mail_open() {
    let (_d, repo) = repo();
    let (retrying, exhausted) = ("<retrying@example.gr>", "<exhausted@example.gr>");
    mail(&repo, retrying, "JOBS");
    mail(&repo, exhausted, "JOBS");
    let id = job(&repo, retrying, 1);
    assert!(repo.lease_job_by_id(id, OWNER, 120).unwrap());
    assert!(repo
        .requeue_retry(id, OWNER, chrono::Duration::minutes(5), "NETWORK_TIMEOUT", "timed out", 4)
        .unwrap());
    assert_eq!(repo.get_job(id).unwrap().unwrap().status, JobStatus::Pending);
    let gone = ended(&repo, exhausted, 2, JobStatus::Failed);
    clear_review(&repo);

    let done = repo.archive_finished_mail(FinishedScope::default(), None, "mcr", no_links_wait).unwrap();
    assert_eq!((done.keys.clone(), done.kept_open), (vec![exhausted.to_string()], 1));
    assert_eq!(repo.get_job(id).unwrap().unwrap().status, JobStatus::Pending, "the retry was stopped");
    assert_eq!(repo.get_job(gone).unwrap().unwrap().status, JobStatus::Failed);

    let tomorrow = local_midnight(local_midnight(chrono::Utc::now()) + chrono::Duration::hours(36));
    let night = repo.archive_finished_before_today(tomorrow, "system", no_links_wait).unwrap();
    assert!(night.keys.is_empty() && night.kept_open == 1, "{night:?}");
    assert!(repo.mail_archived_at(retrying).unwrap().is_none());
}

/// P18.17: a video MCR closed with «Ολοκληρώθηκε» ends its mail like a
/// delivered one, and a video MCR archived no longer holds its mail open.
#[test]
fn a_mail_with_delivered_and_marked_done_videos_is_finished() {
    use omni_core::repository::{DoneOutcome, JobArchiveOutcome};
    let (_d, repo) = repo();
    let done = "<done-and-closed@example.gr>";
    mail(&repo, done, "JOBS");
    ended(&repo, done, 1, JobStatus::Completed);
    let running = job(&repo, done, 2);
    assert!(repo.lease_job_by_id(running, OWNER, 120).unwrap());
    assert!(repo.set_stage(running, OWNER, JobStage::Download).unwrap());
    assert_eq!(repo.mark_job_done(running, "mcr-test").unwrap(), DoneOutcome::Closed { was: JobStatus::Running });

    let archived = "<archived-review@example.gr>";
    mail(&repo, archived, "JOBS");
    ended(&repo, archived, 3, JobStatus::Completed);
    let review = ended(&repo, archived, 4, JobStatus::RequiresReview);

    let open = repo.finished_mail(window(), no_links_wait).unwrap();
    assert!(open.keys.contains(&done.to_string()), "{open:?}");
    assert!(!open.keys.contains(&archived.to_string()), "a review video holds its mail open");

    assert!(matches!(repo.archive_job(review).unwrap(), JobArchiveOutcome::Archived { .. }));
    let now = repo.finished_mail(window(), no_links_wait).unwrap();
    assert!(now.keys.contains(&done.to_string()) && now.keys.contains(&archived.to_string()), "{now:?}");
}
