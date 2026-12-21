//! What the database keeps about each handled mail for the MCR mail view
//! (plan P7.6): its text and headers, how long the text stays, and which job
//! an article's extra videos came from.

use chrono::{Duration, Utc};
use omni_core::models::{NewJob, ProcessedMail};
use omni_core::repository::{Repository, DEFAULT_DEDUP_WINDOW_HOURS};

fn repo() -> (tempfile::TempDir, Repository) {
    let dir = tempfile::tempdir().unwrap();
    let repo = Repository::new(dir.path().join("omni.db")).unwrap();
    (dir, repo)
}

fn handled(key: &str, received_days_ago: i64) -> ProcessedMail {
    ProcessedMail {
        internet_message_id: key.into(),
        source_id: Some("AAMk-1".into()),
        outcome: "JOBS".into(),
        from_address: Some("e.georgiou@example.gr".into()),
        subject: Some("ΘΕΜΑΤΑ ΕΛΕΝΗΣ".into()),
        jobs_json: "[]".into(),
        received_at: Some(Utc::now() - Duration::days(received_days_ago)),
        from_name: Some("Ελένη Γεωργίου".into()),
        to: vec!["ingest@example.gr".into()],
        cc: vec!["master@example.gr".into(), "desk@example.gr".into()],
        body_text: Some("1. ΣΕΙΣΜΟΣ\nhttps://www.youtube.com/watch?v=abc".into()),
        attachments_json: Some(r#"[{"id":"2","name":"clip.mp4","content_type":"video/mp4","size":10}]"#.into()),
        parse_json: Some(r#"{"journalist":"GEORGIOU","how":"sender","outcome":"JOBS"}"#.into()),
        ..Default::default()
    }
}

#[test]
fn a_handled_mail_keeps_its_text_and_headers() {
    let (_d, repo) = repo();
    repo.record_processed_mail(&handled("<m1@example.gr>", 0)).unwrap();

    let back = repo.get_processed_mail("<m1@example.gr>").unwrap().unwrap();
    assert_eq!(back.from_name.as_deref(), Some("Ελένη Γεωργίου"));
    assert_eq!(back.to, vec!["ingest@example.gr"]);
    assert_eq!(back.cc, vec!["master@example.gr", "desk@example.gr"]);
    assert!(back.body_text.as_deref().unwrap().contains("youtube.com/watch?v=abc"));
    assert!(back.attachments_json.as_deref().unwrap().contains("clip.mp4"));
    assert!(back.parse_json.as_deref().unwrap().contains("GEORGIOU"));
    assert!(back.received_at.is_some());
    // The admin history reads the same rows.
    let listed = repo.list_processed_mail(10).unwrap();
    assert_eq!(listed[0].body_text, back.body_text);
}

/// A later record that knows only the headers (the watcher giving up on a
/// re-read) must not erase what an earlier one stored.
#[test]
fn a_record_without_text_does_not_erase_the_text() {
    let (_d, repo) = repo();
    repo.record_processed_mail(&handled("<m1@example.gr>", 0)).unwrap();
    repo.record_processed_mail(&ProcessedMail {
        internet_message_id: "<m1@example.gr>".into(),
        outcome: "FAILED".into(),
        ..Default::default()
    })
    .unwrap();

    let back = repo.get_processed_mail("<m1@example.gr>").unwrap().unwrap();
    assert_eq!(back.outcome, "FAILED");
    assert!(back.body_text.is_some(), "the stored text was erased");
    assert_eq!(back.cc.len(), 2);
}

#[test]
fn old_mail_loses_its_text_but_keeps_its_record() {
    let (_d, repo) = repo();
    repo.record_processed_mail(&handled("<old@example.gr>", 45)).unwrap();
    repo.record_processed_mail(&handled("<new@example.gr>", 3)).unwrap();

    assert_eq!(repo.purge_mail_text(30).unwrap(), 1);
    let old = repo.get_processed_mail("<old@example.gr>").unwrap().unwrap();
    assert!(old.body_text.is_none());
    assert_eq!(old.subject.as_deref(), Some("ΘΕΜΑΤΑ ΕΛΕΝΗΣ"), "the record itself stays");
    assert!(old.parse_json.is_some());
    assert!(repo.get_processed_mail("<new@example.gr>").unwrap().unwrap().body_text.is_some());

    // Nothing left to clear.
    assert_eq!(repo.purge_mail_text(30).unwrap(), 0);
}

#[test]
fn a_video_found_in_an_article_points_at_the_article_job() {
    let (_d, repo) = repo();
    let parent = repo
        .enqueue(&NewJob::new("https://portal.gr/a", "1A_PAPADAKI_X", "PAPADAKI"), DEFAULT_DEDUP_WINDOW_HOURS)
        .unwrap()
        .job_id();
    let mut sibling = NewJob::new("https://x.com/i/status/2", "1B_PAPADAKI_X", "PAPADAKI");
    sibling.parent_job_id = Some(parent);
    let child = repo.enqueue(&sibling, DEFAULT_DEDUP_WINDOW_HOURS).unwrap().job_id();

    assert_eq!(repo.get_job(child).unwrap().unwrap().parent_job_id, Some(parent));
    assert_eq!(repo.get_job(parent).unwrap().unwrap().parent_job_id, None);
}

/// A link MCR queues from a mail's text (plan P7.8) is recorded with the
/// mail, so the view files the job under that link.
#[test]
fn a_job_queued_from_a_mail_is_appended_to_what_the_mail_produced() {
    let (_d, repo) = repo();
    repo.record_processed_mail(&handled("<m1@example.gr>", 0)).unwrap();
    let entry = serde_json::json!({
        "index_str": "3", "slug": "3_GEORGIOU_SEISMOS", "url": "https://www.example.gr/a",
        "status": "PENDING", "result": { "outcome": "created", "id": 42 },
    });
    assert!(repo.append_mail_job("<m1@example.gr>", &entry).unwrap());
    assert!(repo.append_mail_job("<m1@example.gr>", &entry).unwrap());
    let jobs: serde_json::Value =
        serde_json::from_str(&repo.get_processed_mail("<m1@example.gr>").unwrap().unwrap().jobs_json).unwrap();
    assert_eq!(jobs.as_array().unwrap().len(), 2);
    assert_eq!(jobs[1]["result"]["id"], 42);
    assert!(!repo.append_mail_job("<nope@example.gr>", &entry).unwrap());
}

#[test]
fn a_mails_jobs_are_its_own_and_the_ones_its_duplicate_links_point_at() {
    let (_d, repo) = repo();
    let elsewhere = repo
        .enqueue(&NewJob::new("https://youtu.be/elsewhere", "1_MCR_X", "MCR"), DEFAULT_DEDUP_WINDOW_HOURS)
        .unwrap()
        .job_id();
    let mut own = NewJob::new("https://youtu.be/own", "1_GEORGIOU_X", "GEORGIOU");
    own.email_message_id = Some("<m1@example.gr>".into());
    let own = repo.enqueue(&own, DEFAULT_DEDUP_WINDOW_HOURS).unwrap().job_id();
    let mut child = NewJob::new("https://x.com/i/status/3", "1B_MCR_X", "MCR");
    child.parent_job_id = Some(elsewhere);
    let child = repo.enqueue(&child, DEFAULT_DEDUP_WINDOW_HOURS).unwrap().job_id();

    let ids = |v: Vec<omni_core::models::Job>| v.into_iter().map(|j| j.id).collect::<Vec<_>>();
    assert_eq!(ids(repo.jobs_for_mail("<m1@example.gr>", &[]).unwrap()), vec![own]);
    assert_eq!(ids(repo.jobs_for_mail("<m1@example.gr>", &[elsewhere]).unwrap()), vec![elsewhere, own]);
    assert_eq!(ids(repo.jobs_with_children(elsewhere).unwrap()), vec![elsewhere, child]);
}

// ---- P21.1: the folder of each mail in the journalist's day folder ----

fn day(d: u32) -> chrono::NaiveDate {
    chrono::NaiveDate::from_ymd_opt(2026, 12, d).unwrap()
}

/// A mail's job as the watcher queues it: its key, subject and received day.
fn mail_job(url: &str, journalist: &str, key: &str, subject: &str, on: chrono::NaiveDate) -> NewJob {
    let mut new = NewJob::new(url, "01_X_Y", journalist);
    new.email_message_id = Some(key.into());
    new.mail_subject = Some(subject.into());
    new.mail_day = Some(on);
    new
}

fn folder_of(repo: &Repository, new: &NewJob) -> (Option<String>, Option<chrono::NaiveDate>) {
    let id = repo.enqueue(new, DEFAULT_DEDUP_WINDOW_HOURS).unwrap().job_id();
    let job = repo.get_job(id).unwrap().unwrap();
    (job.mail_folder, job.mail_day)
}

/// Two mails of one journalist queued at the same moment (two threads, a
/// barrier) get 01 and 02, never the same number. Run 50 times. Negative
/// control: read the highest number outside the enqueue transaction → equal numbers.
#[test]
fn two_mails_of_one_journalist_get_01_and_02_even_at_once() {
    let (_d, repo) = repo();
    for round in 0..50u32 {
        let on = day(1) + chrono::Duration::days(i64::from(round));
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(2));
        let handles: Vec<_> = (0..2)
            .map(|t| {
                let (repo, barrier) = (repo.clone(), barrier.clone());
                std::thread::spawn(move || {
                    let new = mail_job(
                        &format!("https://example.invalid/r{round}/t{t}"),
                        "PAPADAKI",
                        &format!("<r{round}t{t}@example.invalid>"),
                        "Σεισμός",
                        on,
                    );
                    barrier.wait();
                    folder_of(&repo, &new).0.unwrap()
                })
            })
            .collect();
        let mut got: Vec<String> = handles.into_iter().map(|h| h.join().unwrap()).collect();
        got.sort();
        assert_eq!(got, vec!["01_SEISMOS".to_string(), "02_SEISMOS".to_string()], "round {round}");
    }
}

#[test]
fn the_same_subject_twice_gets_two_numbers() {
    let (_d, repo) = repo();
    let a = folder_of(&repo, &mail_job("https://example.invalid/1", "PAPADAKI", "<k1@x.invalid>", "X", day(18)));
    let b = folder_of(&repo, &mail_job("https://example.invalid/2", "PAPADAKI", "<k2@x.invalid>", "X", day(18)));
    assert_eq!(a, (Some("01_X".into()), Some(day(18))));
    assert_eq!(b, (Some("02_X".into()), Some(day(18))));
}

#[test]
fn the_number_restarts_at_01_the_next_day() {
    let (_d, repo) = repo();
    let a = folder_of(&repo, &mail_job("https://example.invalid/1", "PAPADAKI", "<k1@x.invalid>", "A", day(18)));
    let b = folder_of(&repo, &mail_job("https://example.invalid/2", "PAPADAKI", "<k2@x.invalid>", "B", day(18)));
    let c = folder_of(&repo, &mail_job("https://example.invalid/3", "PAPADAKI", "<k3@x.invalid>", "C", day(19)));
    assert_eq!(a.0.as_deref(), Some("01_A"));
    assert_eq!(b.0.as_deref(), Some("02_B"));
    assert_eq!(c, (Some("01_C".into()), Some(day(19))));
}

#[test]
fn another_journalist_counts_separately() {
    let (_d, repo) = repo();
    folder_of(&repo, &mail_job("https://example.invalid/1", "PAPADAKI", "<k1@x.invalid>", "A", day(18)));
    folder_of(&repo, &mail_job("https://example.invalid/2", "PAPADAKI", "<k2@x.invalid>", "B", day(18)));
    let anna = folder_of(&repo, &mail_job("https://example.invalid/3", "ANNA", "<k3@x.invalid>", "C", day(18)));
    assert_eq!(anna.0.as_deref(), Some("01_C"));
}

/// Every later job of a mail (a sibling with no subject or day of its own, a
/// re-read that gives them again) keeps the mail's folder and day. Negative
/// control: drop the reuse by mail key → the sibling gets none, the re-read `03_X`.
#[test]
fn every_job_of_a_mail_and_a_reprocess_keep_its_folder() {
    let (_d, repo) = repo();
    let first = folder_of(&repo, &mail_job("https://example.invalid/1", "PAPADAKI", "<k1@x.invalid>", "X", day(18)));
    assert_eq!(first, (Some("01_X".into()), Some(day(18))));

    let mut sibling = NewJob::new("https://example.invalid/1b", "01A_PAPADAKI_X", "PAPADAKI");
    sibling.email_message_id = Some("<k1@x.invalid>".into());
    assert_eq!(folder_of(&repo, &sibling), first, "a sibling of the mail");

    let other = folder_of(&repo, &mail_job("https://example.invalid/2", "PAPADAKI", "<k2@x.invalid>", "Y", day(18)));
    assert_eq!(other.0.as_deref(), Some("02_Y"));

    // Read again on another day (a reprocess the next morning): still its own folder and day.
    let again = folder_of(&repo, &mail_job("https://example.invalid/1c", "PAPADAKI", "<k1@x.invalid>", "X", day(19)));
    assert_eq!(again, first, "a re-read of the mail");
}

#[test]
fn a_job_with_no_mail_has_no_folder() {
    let (_d, repo) = repo();
    assert_eq!(folder_of(&repo, &NewJob::new("https://example.invalid/1", "01_PAPADAKI_X", "PAPADAKI")), (None, None));
    // A subject and a day without a mail key name nothing either.
    let mut no_key = mail_job("https://example.invalid/2", "PAPADAKI", "<k@x.invalid>", "X", day(18));
    no_key.email_message_id = None;
    assert_eq!(folder_of(&repo, &no_key), (None, None));
    // The first mail of the day after them is still 01.
    let mail = folder_of(&repo, &mail_job("https://example.invalid/3", "PAPADAKI", "<k3@x.invalid>", "X", day(18)));
    assert_eq!(mail.0.as_deref(), Some("01_X"));
}

#[test]
fn a_duplicate_consumes_no_number() {
    let (_d, repo) = repo();
    folder_of(&repo, &mail_job("https://example.invalid/same", "PAPADAKI", "<k1@x.invalid>", "A", day(18)));
    // Another mail with the same link for the same journalist: a duplicate, no job made.
    let dup = repo
        .enqueue(&mail_job("https://example.invalid/same", "PAPADAKI", "<k2@x.invalid>", "B", day(18)), DEFAULT_DEDUP_WINDOW_HOURS)
        .unwrap();
    assert!(!dup.is_new());
    let next = folder_of(&repo, &mail_job("https://example.invalid/3", "PAPADAKI", "<k3@x.invalid>", "C", day(18)));
    assert_eq!(next.0.as_deref(), Some("02_C"), "the duplicate took a number");
}

/// A discarded job does not free its mail's number: the next mail still gets
/// the next one, and the discarded mail read again gets its old folder back.
/// Negative control: compute the next number from `queue` → the third mail gets `02_C`.
#[test]
fn a_discarded_job_never_frees_its_mails_number() {
    let (_d, repo) = repo();
    folder_of(&repo, &mail_job("https://example.invalid/1", "PAPADAKI", "<k1@x.invalid>", "A", day(18)));
    let second = repo
        .enqueue(&mail_job("https://example.invalid/2", "PAPADAKI", "<k2@x.invalid>", "B", day(18)), DEFAULT_DEDUP_WINDOW_HOURS)
        .unwrap()
        .job_id();
    assert_eq!(repo.get_job(second).unwrap().unwrap().mail_folder.as_deref(), Some("02_B"));
    repo.delete_job(second).unwrap();

    let third = folder_of(&repo, &mail_job("https://example.invalid/3", "PAPADAKI", "<k3@x.invalid>", "C", day(18)));
    assert_eq!(third.0.as_deref(), Some("03_C"), "the discarded job's number was handed out again");

    let again = folder_of(&repo, &mail_job("https://example.invalid/2b", "PAPADAKI", "<k2@x.invalid>", "B", day(18)));
    assert_eq!(again, (Some("02_B".into()), Some(day(18))), "the discarded mail read again");
}

/// The nightly retention prunes numbers of mail days older than the keep
/// window, and keeps the recent ones.
#[test]
fn retention_prunes_only_old_mail_folder_numbers() {
    let (_d, repo) = repo();
    let today = chrono::Local::now().date_naive();
    let old = today - chrono::Duration::days(omni_core::repository::MAIL_FOLDER_KEEP_DAYS + 1);
    folder_of(&repo, &mail_job("https://example.invalid/1", "PAPADAKI", "<old@x.invalid>", "A", old));
    folder_of(&repo, &mail_job("https://example.invalid/2", "PAPADAKI", "<new@x.invalid>", "B", today));

    let c = repo.purge_old_records(Utc::now()).unwrap();
    assert_eq!(c.mail_folders, 1, "{c:?}");
    assert!(c.errors.is_empty(), "{:?}", c.errors);
    // The recent mail keeps its folder; the old one's number is gone.
    let recent = folder_of(&repo, &mail_job("https://example.invalid/2b", "PAPADAKI", "<new@x.invalid>", "B", today));
    assert_eq!(recent.0.as_deref(), Some("01_B"));
}
