//! The record of MCR's dismissals (P22.1): one row per «Απόρριψη», written in
//! the transaction that archives the mail, closed by both ways back, and never
//! made by «Καθαρισμός λίστας» or the nightly archive.

use chrono::{DateTime, Duration, Utc};
use omni_core::models::{InboxJobRow, InboxMailRow, JobStatus, NewJob, ProcessedMail};
use omni_core::repository::{
    ArchiveOutcome, DismissTools, FinishedScope, MailAdvice, Repository, UnarchiveOutcome, DEFAULT_DEDUP_WINDOW_HOURS,
};
use omni_core::timestamps;

fn repo() -> (tempfile::TempDir, Repository) {
    let dir = tempfile::tempdir().unwrap();
    let repo = Repository::new(dir.path().join("omni.db")).unwrap();
    (dir, repo)
}

fn mail_at(repo: &Repository, key: &str, from: &str, at: DateTime<Utc>) {
    repo.record_processed_mail(&ProcessedMail {
        internet_message_id: key.into(),
        source_id: Some("mailbox-1".into()),
        outcome: "NO_LINKS".into(),
        from_address: Some(from.into()),
        from_name: Some("News".into()),
        subject: Some("Δελτίο Προσφορών".into()),
        jobs_json: "[]".into(),
        received_at: Some(at),
        ..Default::default()
    })
    .unwrap();
}
fn mail(repo: &Repository, key: &str) {
    mail_at(repo, key, "News@Letter.example", Utc::now());
}
fn job(repo: &Repository, key: &str, n: usize) -> i64 {
    let mut new = NewJob::new(format!("https://example.gr/d/{n}"), format!("{n}_MCR_DELTIO"), "MCR");
    new.email_message_id = Some(key.into());
    repo.enqueue(&new, DEFAULT_DEDUP_WINDOW_HOURS).unwrap().job_id()
}

/// The advice of these tests: sure while the mail has no job.
fn sure_without_jobs(_: InboxMailRow, jobs: Vec<InboxJobRow>) -> Option<MailAdvice> {
    jobs.is_empty().then(|| MailAdvice { code: "bulk".into(), sure: true })
}
const TOOLS: DismissTools<'static> =
    DismissTools { phrase: |s| s.to_string(), referenced: |_| Vec::new(), advice: &sure_without_jobs };

fn standing(repo: &Repository) -> Vec<(String, String, Option<String>)> {
    let rows = repo.mail_dismissals_since(Utc::now() - Duration::days(1)).unwrap();
    rows.into_iter().map(|d| (d.key, d.how, d.advice)).collect()
}
fn rows(dir: &tempfile::TempDir) -> i64 {
    let conn = rusqlite::Connection::open(dir.path().join("omni.db")).unwrap();
    conn.query_row("SELECT COUNT(*) FROM mail_dismissals", [], |r| r.get(0)).unwrap()
}

#[test]
fn a_dismissal_is_recorded_once_and_both_ways_back_close_it() {
    let (dir, repo) = repo();
    let key = "<a@letter.example>";
    mail(&repo, key);
    job(&repo, key, 1);
    let out = repo.dismiss_mail(key, "mcr", false, &TOOLS).unwrap();
    assert!(matches!(out, ArchiveOutcome::Archived(ref r) if r.removed.len() == 1), "{out:?}");
    let d = repo.mail_dismissals_since(Utc::now() - Duration::days(1)).unwrap().remove(0);
    assert_eq!((d.sender.as_deref(), d.how.as_str(), d.advice, d.actor.as_str()), (Some("news@letter.example"), "manual", None, "mcr"));
    assert_eq!((d.subject.as_deref(), d.phrase.as_deref()), (Some("Δελτίο Προσφορών"), Some("Δελτίο Προσφορών")));
    assert_eq!(d.dismissed_at, repo.mail_archived_at(key).unwrap(), "the archive and its record are one write");
    // Archived already: no second row. No such mail: none.
    assert_eq!(repo.dismiss_mail(key, "mcr", true, &TOOLS).unwrap(), ArchiveOutcome::AlreadyArchived);
    assert_eq!(repo.dismiss_mail("<none@x>", "mcr", true, &TOOLS).unwrap(), ArchiveOutcome::NoSuchMail);
    assert_eq!(rows(&dir), 1);

    // «Επαναφορά» of one mail.
    assert!(matches!(repo.unarchive_mail(key, "mcr").unwrap(), UnarchiveOutcome::Unarchived { .. }));
    assert_eq!(standing(&repo), vec![]);
    assert_eq!(repo.dismissed_senders().unwrap().len(), 0);
    // Again, by the recommended button, and back as a batch.
    mail(&repo, "<b@letter.example>");
    repo.dismiss_mail("<b@letter.example>", "mcr", true, &TOOLS).unwrap();
    assert_eq!(standing(&repo), vec![("<b@letter.example>".into(), "advised".into(), Some("bulk".into()))]);
    assert_eq!(repo.unarchive_mails(&["<b@letter.example>".into()], "mcr").unwrap().len(), 1);
    assert_eq!(standing(&repo), vec![]);
    assert_eq!(rows(&dir), 2, "a closed record is kept");
}

/// The record cannot be written: the mail is not archived and its job runs on.
/// Negative control: the INSERT outside the archive's transaction leaves the mail archived.
#[test]
fn a_dismissal_that_cannot_be_recorded_archives_nothing() {
    let (dir, repo) = repo();
    mail(&repo, "<a@letter.example>");
    let id = job(&repo, "<a@letter.example>", 1);
    let conn = rusqlite::Connection::open(dir.path().join("omni.db")).unwrap();
    conn.execute_batch("CREATE TRIGGER t BEFORE INSERT ON mail_dismissals BEGIN SELECT RAISE(ABORT, 'power cut'); END;").unwrap();
    assert!(repo.dismiss_mail("<a@letter.example>", "mcr", false, &TOOLS).is_err());
    assert_eq!(repo.mail_archived_at("<a@letter.example>").unwrap(), None);
    assert_eq!(repo.get_job(id).unwrap().unwrap().status, JobStatus::Pending);
    conn.execute_batch("DROP TRIGGER t").unwrap();
    assert!(matches!(repo.dismiss_mail("<a@letter.example>", "mcr", false, &TOOLS).unwrap(), ArchiveOutcome::Archived(_)));
}

#[test]
fn two_desks_at_once_leave_one_record() {
    let (dir, repo) = repo();
    for round in 0..10 {
        let key = format!("<r{round}@letter.example>");
        mail(&repo, &key);
        let start = std::sync::Barrier::new(2);
        let archived = std::thread::scope(|s| {
            let desks = [false, true].map(|batch| {
                let (repo, key, start) = (&repo, &key, &start);
                s.spawn(move || {
                    start.wait();
                    if batch {
                        repo.dismiss_advised_mails(std::slice::from_ref(key), "two", &TOOLS).unwrap().done.len()
                    } else {
                        matches!(repo.dismiss_mail(key, "one", false, &TOOLS).unwrap(), ArchiveOutcome::Archived(_)) as usize
                    }
                })
            });
            desks.map(|d| d.join().unwrap()).iter().sum::<usize>()
        });
        assert_eq!(archived, 1, "{key}");
        assert_eq!(rows(&dir), round + 1, "{key}");
    }
}

/// The batch judges each mail on the rows of its own transaction.
/// Negative control: without the `sure` check in `dismiss_in` the mail with a job goes too.
#[test]
fn a_batch_leaves_a_mail_that_got_a_job() {
    let (_dir, repo) = repo();
    let (still, job_since, archived) = ("<s@letter.example>", "<j@letter.example>", "<z@letter.example>");
    for key in [still, job_since, archived] {
        mail(&repo, key);
    }
    let id = job(&repo, job_since, 1);
    repo.archive_mail(archived, "mcr").unwrap();
    let keys: Vec<String> = [still, job_since, archived, "<none@x>", still].map(String::from).to_vec();
    let out = repo.dismiss_advised_mails(&keys, "mcr", &TOOLS).unwrap();
    assert_eq!(out.done.iter().map(|(k, _)| k.as_str()).collect::<Vec<_>>(), [still]);
    assert_eq!(out.skipped, [job_since, archived, "<none@x>"]);
    assert_eq!(standing(&repo), vec![(still.into(), "advised_all".into(), Some("bulk".into()))]);
    assert_eq!(repo.mail_archived_at(job_since).unwrap(), None);
    assert_eq!(repo.get_job(id).unwrap().unwrap().status, JobStatus::Pending);
}

/// Someone pressed «Επεξεργασία κανονικά» on a mail that still looks like no video: the batch
/// must not drop their request (an archive deletes it). The mail's own «Απόρριψη» still may.
/// Negative control: without the `mail_reprocess` check in `dismiss_in` the batch takes it.
#[test]
fn a_batch_leaves_a_mail_that_waits_to_be_read_again() {
    let (_dir, repo) = repo();
    let key = "<again@letter.example>";
    mail(&repo, key);
    repo.request_mail_reprocess(key, "mcr").unwrap();
    let out = repo.dismiss_advised_mails(&[key.to_string()], "mcr", &TOOLS).unwrap();
    assert!(out.done.is_empty());
    assert_eq!(out.skipped, [key]);
    assert_eq!(repo.mail_archived_at(key).unwrap(), None);
    assert!(standing(&repo).is_empty());
    assert!(repo.dismiss_mail(key, "mcr", false, &TOOLS).is_ok());
    assert!(repo.mail_archived_at(key).unwrap().is_some());
}

#[test]
fn clearing_the_list_and_the_nightly_archive_record_no_dismissal() {
    let (dir, repo) = repo();
    let no_links: fn(Option<&str>, &str) -> bool = |_, _| false;
    mail(&repo, "<c@letter.example>");
    assert_eq!(repo.archive_finished_mail(FinishedScope::default(), None, "mcr", no_links).unwrap().keys.len(), 1);
    mail(&repo, "<n@letter.example>");
    let tomorrow = Utc::now() + Duration::days(1);
    assert_eq!(repo.archive_finished_before_today(tomorrow, "nightly", no_links).unwrap().keys.len(), 1);
    assert_eq!(rows(&dir), 0);
}

/// What the advice and the suggestions know of a sender: different mails, by
/// the exact address in any letter case, and whether one ever made a job.
#[test]
fn a_senders_history_counts_standing_dismissals_and_jobs() {
    let (_dir, repo) = repo();
    for n in 1..=3 {
        mail(&repo, &format!("<{n}@letter.example>"));
        repo.dismiss_mail(&format!("<{n}@letter.example>"), "mcr", false, &TOOLS).unwrap();
    }
    mail_at(&repo, "<other@x>", "other@letter.example", Utc::now());
    repo.unarchive_mail("<3@letter.example>", "mcr").unwrap();
    let senders = repo.dismissed_senders().unwrap();
    assert_eq!(senders.len(), 1);
    assert_eq!((senders["news@letter.example"].dismissed, senders["news@letter.example"].made_jobs), (2, false));
    job(&repo, "<3@letter.example>", 1);
    assert!(repo.dismissed_senders().unwrap()["news@letter.example"].made_jobs);
    let mails = repo.mails_of_senders(&["news@letter.example".into()]).unwrap();
    let mut got: Vec<(&str, bool)> = mails.iter().map(|m| (m.key.as_str(), m.has_jobs)).collect();
    got.sort();
    assert_eq!(got, [("<1@letter.example>", false), ("<2@letter.example>", false), ("<3@letter.example>", true)]);
}

#[test]
fn old_dismissals_and_declines_go_with_the_audit_rows() {
    let (dir, repo) = repo();
    for key in ["<old@letter.example>", "<new@letter.example>"] {
        mail(&repo, key);
        repo.dismiss_mail(key, "mcr", false, &TOOLS).unwrap();
    }
    repo.decline_mail_suggestion("News@letter.example", "", "mcr").unwrap();
    repo.decline_mail_suggestion("news@letter.example", "", "mcr").unwrap();
    assert_eq!(repo.mail_suggestion_declines(Utc::now() - Duration::days(1)).unwrap().len(), 1, "said twice, kept once");
    repo.decline_mail_suggestion("b@letter.example", "Δελτίο Προσφορών", "mcr").unwrap();
    let conn = rusqlite::Connection::open(dir.path().join("omni.db")).unwrap();
    let at = timestamps::format(Utc::now() - Duration::days(omni_core::repository::AUDIT_KEEP_DAYS + 1));
    conn.execute("UPDATE mail_dismissals SET dismissed_at = ? WHERE internet_message_id = '<old@letter.example>'", [&at]).unwrap();
    conn.execute("UPDATE mail_suggestion_declines SET declined_at = ? WHERE sender = 'b@letter.example'", [&at]).unwrap();
    let counts = repo.purge_old_records(Utc::now()).unwrap();
    assert_eq!((counts.dismissals, counts.errors.len()), (2, 0), "{counts:?}");
    assert_eq!(standing(&repo).len(), 1);
    assert_eq!(repo.mail_suggestion_declines(Utc::now() - Duration::days(1)).unwrap().len(), 1);
}
