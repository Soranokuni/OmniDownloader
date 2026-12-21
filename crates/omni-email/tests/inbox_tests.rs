//! The MCR mail view's list (plan P7.7): entries, their state, the filter
//! chips, the search and the pages, against a real database.
//!
//! All names and addresses are invented (the repository is public).

use chrono::{Duration, Utc};

use omni_core::models::{JobStatus, NewJob, ProcessedMail};
use omni_core::repository::{Repository, DEFAULT_DEDUP_WINDOW_HOURS};
use omni_email::inbox::{self, EntryKind, EntryState, InboxFilter};
use omni_email::novideo::Section;
use omni_email::parser::ParserConfig;

fn repo() -> (tempfile::TempDir, Repository) {
    let dir = tempfile::tempdir().unwrap();
    let repo = Repository::new(dir.path().join("omni.db")).unwrap();
    (dir, repo)
}

/// A handled mail `minutes_ago`, with one job per `(url, status)`.
fn mail(repo: &Repository, key: &str, subject: &str, minutes_ago: i64, jobs: &[(&str, JobStatus)]) -> Vec<i64> {
    let mut ids = Vec::new();
    let mut records = Vec::new();
    for (i, (url, status)) in jobs.iter().enumerate() {
        let index = (i + 1).to_string();
        let slug = format!("{index}_GEORGIOU_{}", key.trim_matches(['<', '>']).replace('@', "-").to_uppercase());
        let mut new = NewJob::new(*url, slug.clone(), "GEORGIOU");
        new.index_str = index.clone();
        new.email_message_id = Some(key.into());
        let result = repo.enqueue(&new, DEFAULT_DEDUP_WINDOW_HOURS).unwrap();
        let id = result.job_id();
        set_status(repo, id, *status);
        records.push(serde_json::json!({
            "index_str": index, "slug": slug, "url": url,
            "status": "PENDING", "result": result,
        }));
        ids.push(id);
    }
    repo.record_processed_mail(&ProcessedMail {
        internet_message_id: key.into(),
        outcome: if jobs.is_empty() { "PHOTOS_ONLY".into() } else { "JOBS".into() },
        from_address: Some("e.georgiou@example.gr".into()),
        from_name: Some("Ελένη Γεωργίου".into()),
        subject: Some(subject.into()),
        jobs_json: serde_json::Value::Array(records).to_string(),
        received_at: Some(Utc::now() - Duration::minutes(minutes_ago)),
        body_text: Some(format!("Καλησπέρα,\n1. {subject}\n{}", jobs.first().map(|j| j.0).unwrap_or(""))),
        parse_json: Some(r#"{"journalist":"GEORGIOU","how":"sender","outcome":"JOBS","urgent":true}"#.into()),
        ..Default::default()
    })
    .unwrap();
    ids
}

fn set_status(repo: &Repository, id: i64, status: JobStatus) {
    if status != JobStatus::Pending {
        repo.update_job_status(id, status, None, None, None).unwrap();
    }
}

fn list(repo: &Repository) -> Vec<inbox::Entry> {
    let since = Utc::now() - Duration::days(30);
    let mails = repo.inbox_mail_rows(since).unwrap();
    let extra = inbox::referenced_job_ids(&mails);
    let jobs = repo.inbox_job_rows(since, &extra).unwrap();
    inbox::entries(mails, jobs, since, &ParserConfig::default())
}

#[test]
fn each_mail_is_one_entry_with_the_state_of_its_videos() {
    let (_d, repo) = repo();
    mail(&repo, "<done@x>", "ΚΑΙΡΟΣ", 50, &[("https://youtu.be/d1", JobStatus::Completed)]);
    mail(&repo, "<busy@x>", "ΣΕΙΣΜΟΣ", 40, &[("https://youtu.be/b1", JobStatus::Completed), ("https://youtu.be/b2", JobStatus::Pending)]);
    mail(&repo, "<bad@x>", "ΠΥΡΚΑΓΙΑ", 30, &[("https://youtu.be/x1", JobStatus::RequiresReview)]);
    mail(&repo, "<none@x>", "ΔΕΛΤΙΟ ΤΥΠΟΥ", 20, &[]);

    let entries = list(&repo);
    let states: Vec<(&str, EntryState)> = entries.iter().map(|e| (e.key.as_str(), e.state)).collect();
    assert_eq!(
        states,
        vec![
            ("<none@x>", EntryState::Empty),
            ("<bad@x>", EntryState::Attention),
            ("<busy@x>", EntryState::Active),
            ("<done@x>", EntryState::Done),
        ],
        "newest first, each with the state of its videos"
    );
    let busy = entries.iter().find(|e| e.key == "<busy@x>").unwrap();
    assert_eq!(busy.jobs.len(), 2);
    assert_eq!(busy.journalist.as_deref(), Some("GEORGIOU"));
    assert_eq!(busy.how.as_deref(), Some("από τη διεύθυνση του αποστολέα"));
    assert!(busy.urgent);
    assert_eq!(busy.preview, "Καλησπέρα, 1. ΣΕΙΣΜΟΣ youtu.be/b1");

    let page = inbox::page(entries, InboxFilter::All, "", 1, 20);
    assert_eq!((page.counts.all, page.counts.active, page.counts.attention, page.counts.done, page.counts.empty), (4, 1, 1, 1, 1));
}

#[test]
fn a_held_video_gives_the_mail_its_own_state_that_still_needs_attention() {
    let (_d, repo) = repo();
    mail(&repo, "<held@x>", "ΚΑΙΡΟΣ", 30, &[("https://youtu.be/h1", JobStatus::AwaitingApproval)]);
    // A failure beside a held video is the louder state.
    mail(&repo, "<both@x>", "ΣΕΙΣΜΟΣ", 20, &[("https://youtu.be/h2", JobStatus::AwaitingApproval), ("https://youtu.be/h3", JobStatus::Failed)]);
    // A video still downloading does not hide a held one.
    mail(&repo, "<mix@x>", "ΠΥΡΚΑΓΙΑ", 10, &[("https://youtu.be/h4", JobStatus::AwaitingApproval), ("https://youtu.be/h5", JobStatus::Pending)]);

    let entries = list(&repo);
    let state = |k: &str| entries.iter().find(|e| e.key == k).unwrap().state;
    assert_eq!(state("<held@x>"), EntryState::Approval);
    assert_eq!(state("<both@x>"), EntryState::Attention);
    assert_eq!(state("<mix@x>"), EntryState::Approval);

    let page = inbox::page(entries, InboxFilter::Attention, "", 1, 20);
    assert_eq!(page.total, 3, "held videos are under «needs attention»");
    assert_eq!(page.counts.attention, 3);
}

#[test]
fn a_link_added_by_hand_is_an_entry_with_its_article_videos() {
    let (_d, repo) = repo();
    let root = repo
        .enqueue(&NewJob::new("https://www.ertnews.gr/video/kairos/", "1_MCR_KAIROS", "MCR"), DEFAULT_DEDUP_WINDOW_HOURS)
        .unwrap()
        .job_id();
    let mut child = NewJob::new("https://x.com/i/status/9", "1B_MCR_KAIROS", "MCR");
    child.parent_job_id = Some(root);
    child.index_str = "1B".into();
    repo.enqueue(&child, DEFAULT_DEDUP_WINDOW_HOURS).unwrap();

    let entries = list(&repo);
    assert_eq!(entries.len(), 1, "the article's video is not an entry of its own");
    let e = &entries[0];
    assert_eq!((e.kind, e.key.as_str()), (EntryKind::Manual, root.to_string().as_str()));
    assert_eq!(e.jobs.len(), 2);
    assert_eq!(e.subject, "ertnews.gr/video/kairos/");
    assert_eq!(e.state, EntryState::Active);
}

#[test]
fn a_mail_that_could_not_be_read_needs_attention() {
    let (_d, repo) = repo();
    repo.record_processed_mail(&ProcessedMail {
        internet_message_id: "<failed@x>".into(),
        outcome: "FAILED".into(),
        subject: Some("Πλάνα λιμάνι".into()),
        received_at: Some(Utc::now()),
        ..Default::default()
    })
    .unwrap();
    let entries = list(&repo);
    assert_eq!(entries[0].state, EntryState::Failed);
    let page = inbox::page(entries, InboxFilter::Attention, "", 1, 20);
    assert_eq!(page.total, 1, "a failed mail is under «needs attention»");
}

/// P19.2: each entry says how many of its links that became no job its view
/// offers, read from the stored summary (`mail_view::link_counts`): `open`
/// (MCR may well want them) and `other` (offered, unlikely). A summary stored
/// before the offer count, or no summary and no job, is never "nothing to
/// see"; a photo is offered nowhere; a manual entry has none.
#[test]
fn an_entry_counts_the_links_its_view_offers() {
    let (_d, repo) = repo();
    let stored = |key: &str, parse_json: Option<String>| {
        repo.record_processed_mail(&ProcessedMail {
            internet_message_id: key.into(),
            outcome: "NO_LINKS".into(),
            jobs_json: "[]".into(),
            received_at: Some(Utc::now()),
            parse_json,
            ..Default::default()
        })
        .unwrap();
    };
    // `offers`: the stored count of offers the summary does not list; `None` = stored before it.
    let summary = |ignored: &[&str], warnings: &str, offers: Option<u32>| {
        Some(format!(
            r#"{{"journalist":"MCR","how":"unresolved","outcome":"NO_LINKS","ignored_urls":{},"warnings":{warnings}{}}}"#,
            serde_json::to_string(ignored).unwrap(),
            offers.map(|n| format!(r#","unread_offers":{n}"#)).unwrap_or_default()
        ))
    };
    stored("<photo@x>", summary(&["https://www.example.org/p/one.jpg"], "[]", Some(0)));
    stored("<front@x>", summary(&["https://www.front-only.example/", "https://www.example.org/p/two.jpg"], "[]", Some(0)));
    stored(
        "<held@x>",
        summary(&["https://www.held-site.example/news/one"], r#"[{"code":"OUTSIDER_UNKNOWN_SITES"}]"#, Some(0)),
    );
    stored("<quoted@x>", summary(&[], "[]", Some(2)));
    stored("<older@x>", summary(&[], "[]", None));
    stored("<bare@x>", None);
    repo.enqueue(&NewJob::new("https://www.ertnews.gr/video/manual/", "1_MCR_MANUAL", "MCR"), DEFAULT_DEDUP_WINDOW_HOURS).unwrap();

    let entries = list(&repo);
    let counts = |key: &str| {
        let e = entries.iter().find(|e| e.key == key).unwrap_or_else(|| panic!("{key}"));
        (e.open_links, e.other_links)
    };
    assert_eq!(counts("<photo@x>"), (0, 0), "a photo is offered nowhere: nothing to see");
    assert_eq!(counts("<front@x>"), (0, 1), "a front page is offered: unlikely, but not nothing");
    assert_eq!(counts("<held@x>"), (1, 0), "a link held for an unknown site is worth a look");
    assert_eq!(counts("<quoted@x>"), (2, 0), "the offers the summary does not list");
    // Unknown: never folded, but nothing claimed. The 1 is in the quiet count, which the row's
    // words never read (only `open_links` says «N σύνδεσμοι δεν κατέβηκαν»).
    assert_eq!(counts("<older@x>"), (0, 1), "stored before the offer count: unknown, quiet");
    assert_eq!(counts("<bare@x>"), (0, 1), "no summary and no job: unknown, quiet");
    let manual = entries.iter().find(|e| e.kind == EntryKind::Manual).unwrap();
    assert_eq!((manual.open_links, manual.other_links), (0, 0));
    // Both go out with the entry.
    let json = serde_json::to_value(entries.iter().find(|e| e.key == "<front@x>").unwrap()).unwrap();
    assert_eq!((&json["open_links"], &json["other_links"]), (&serde_json::json!(0), &serde_json::json!(1)));
}

/// P19.2: the list counts from the stored summary, never from the whole kept
/// text: its query reads only the head of the text, for the preview.
#[test]
fn the_list_never_reads_the_whole_mail_text() {
    let sql = omni_core::repository::INBOX_MAIL_SQL;
    assert!(sql.contains("substr(body_text, 1, 4000) AS body_head"), "{sql}");
    assert!(!sql.replace("substr(body_text, 1, 4000)", "").contains("body_text"), "the list reads the whole text: {sql}");
}

#[test]
fn search_finds_greek_with_or_without_accents_and_in_latin() {
    let (_d, repo) = repo();
    mail(&repo, "<a@x>", "Σεισμός στο Ηράκλειο", 10, &[("https://youtu.be/s1", JobStatus::Pending)]);
    mail(&repo, "<b@x>", "Καιρός", 5, &[("https://youtu.be/k1", JobStatus::Pending)]);

    for q in ["σεισμος", "ΣΕΙΣΜΌΣ", "seismos", "youtu.be/s1", "1_GEORGIOU"] {
        let page = inbox::page(list(&repo), InboxFilter::All, q, 1, 20);
        let keys: Vec<&str> = page.entries.iter().map(|e| e.key.as_str()).collect();
        if q == "1_GEORGIOU" {
            assert_eq!(keys.len(), 2, "{q}: {keys:?}");
        } else {
            assert_eq!(keys, vec!["<a@x>"], "{q}");
        }
    }
    assert_eq!(inbox::page(list(&repo), InboxFilter::All, "ηφαίστειο", 1, 20).total, 0);
}

#[test]
fn filters_and_pages_cut_the_list_without_changing_the_counts() {
    let (_d, repo) = repo();
    for i in 0..12 {
        mail(&repo, &format!("<m{i:02}@x>"), "ΘΕΜΑ", 100 - i, &[(&format!("https://youtu.be/p{i}"), JobStatus::Pending)]);
    }
    mail(&repo, "<bad@x>", "ΘΕΜΑ", 1, &[("https://youtu.be/bad", JobStatus::Failed)]);

    let first = inbox::page(list(&repo), InboxFilter::Active, "", 1, 5);
    assert_eq!((first.total, first.entries.len(), first.page), (12, 5, 1));
    assert_eq!(first.entries[0].key, "<m11@x>");
    let last = inbox::page(list(&repo), InboxFilter::Active, "", 3, 5);
    assert_eq!(last.entries.len(), 2);
    let beyond = inbox::page(list(&repo), InboxFilter::Active, "", 99, 5);
    assert_eq!(beyond.page, 3, "a page past the end shows the last one");
    assert_eq!((first.counts.all, first.counts.active, first.counts.attention), (13, 12, 1));
}

#[test]
fn a_duplicate_link_shows_the_job_that_does_the_work_even_when_older_than_the_window() {
    let (_d, repo) = repo();
    let old = repo
        .enqueue(&NewJob::new("https://youtu.be/olddup", "1_MCR_OLD", "MCR"), DEFAULT_DEDUP_WINDOW_HOURS)
        .unwrap()
        .job_id();
    // Make the existing job older than the list's window.
    let conn = rusqlite::Connection::open(_d.path().join("omni.db")).unwrap();
    conn.execute("UPDATE queue SET created_at = '2020-01-01T00:00:00.000Z' WHERE id = ?", [old]).unwrap();
    mail(&repo, "<dup@x>", "ΘΕΜΑ", 5, &[("https://youtu.be/olddup", JobStatus::Pending)]);

    let entries = list(&repo);
    let dup = entries.iter().find(|e| e.key == "<dup@x>").unwrap();
    assert_eq!(dup.jobs.iter().map(|j| j.id).collect::<Vec<_>>(), vec![old]);
    assert!(entries.iter().all(|e| e.kind == EntryKind::Mail), "the old job is not listed on its own");
}

/// Plan P7.11: opening a mail from a video lands on the page that holds it.
#[test]
fn the_page_that_holds_an_entry_is_found_by_its_id() {
    let (_d, repo) = repo();
    for i in 0..12 {
        mail(&repo, &format!("<f{i:02}@x>"), "ΘΕΜΑ", 100 - i, &[(&format!("https://youtu.be/f{i}"), JobStatus::Pending)]);
    }
    // Newest first: <f11@x> is on page 1, <f00@x> on page 3 of 5 per page.
    // None of them is today's here: today's all go on page 1 (P22.1).
    let today = Utc::now() + Duration::minutes(1);
    let p = inbox::page_with_focus(list(&repo), InboxFilter::All, "", 1, 5, Some("mail:<f00@x>"), today);
    assert_eq!(p.page, 3);
    assert!(p.entries.iter().any(|e| e.key == "<f00@x>"));
    assert_eq!(p.entries.iter().find(|e| e.key == "<f00@x>").unwrap().id(), "mail:<f00@x>");
    // Not in the list: the page asked for.
    let p = inbox::page_with_focus(list(&repo), InboxFilter::All, "", 2, 5, Some("mail:<gone@x>"), today);
    assert_eq!(p.page, 2);
}

/// P19.7a: the «Θέλουν προσοχή» count splits into today's and older ones by
/// when its waiting videos were made or MCR last retried them; an entry with
/// no waiting video (a failed mail) by when it came in.
/// Negative control: deciding from `e.at` only fails on `<retried@x>`.
/// Yesterday's mail that MCR retried today stays in today's list whatever its video does next, and
/// so does a mail of today whose link is an older video still waiting. The chime's count is not the list's.
/// Negative control: `Entry::today` from `is_todays` alone fails for PENDING, RUNNING, COMPLETED and the re-sent mail.
#[test]
fn a_mail_worked_on_today_is_listed_today() {
    let (d, repo) = repo();
    let since = Utc::now() - Duration::hours(5);
    let conn = rusqlite::Connection::open(d.path().join("omni.db")).unwrap();
    let url = "https://youtu.be/w1";
    let id = mail(&repo, "<y@x>", "ΣΕΙΣΜΟΣ", 30 * 60, &[(url, JobStatus::AwaitingApproval)])[0];
    let yesterday = omni_core::timestamps::format(Utc::now() - Duration::hours(30));
    conn.execute("UPDATE queue SET created_at = ? WHERE id = ?", rusqlite::params![yesterday, id]).unwrap();
    let today = |key: &str| {
        let p = inbox::page_with_focus(list(&repo), InboxFilter::All, "", 1, 20, None, since);
        let e = p.entries.iter().find(|e| e.key == key).unwrap();
        (e.today, e.section, p.counts.attention_today)
    };
    assert_eq!(today("<y@x>"), (false, Section::Needs, 0));
    // The same link again today: this mail points at yesterday's waiting video.
    mail(&repo, "<again@x>", "ΣΕΙΣΜΟΣ ΞΑΝΑ", 0, &[(url, JobStatus::AwaitingApproval)]);
    assert_eq!(today("<again@x>"), (true, Section::Needs, 0));
    assert!(!today("<y@x>").0);

    set_status(&repo, id, JobStatus::RequiresReview);
    assert!(repo.retry_job(id, None).unwrap());
    for (status, section) in [
        (JobStatus::Pending, Section::Active),
        (JobStatus::Running, Section::Active),
        (JobStatus::RequiresReview, Section::Needs),
        (JobStatus::Completed, Section::Ready),
    ] {
        set_status(&repo, id, status);
        let (listed, now, _) = today("<y@x>");
        assert!(listed, "{status:?} went back to yesterday");
        assert!(now == section || status == JobStatus::Completed, "{status:?}: {now:?}");
    }
}

#[test]
fn the_attention_count_splits_today_and_older() {
    let (d, repo) = repo();
    let since = Utc::now() - Duration::hours(5);
    let conn = rusqlite::Connection::open(d.path().join("omni.db")).unwrap();
    let age = |id: i64| {
        conn.execute(
            "UPDATE queue SET created_at = ? WHERE id = ?",
            rusqlite::params![omni_core::timestamps::format(Utc::now() - Duration::hours(30)), id],
        )
        .unwrap();
    };
    let failed_mail = |key: &str, minutes_ago: i64| {
        repo.record_processed_mail(&ProcessedMail {
            internet_message_id: key.into(),
            outcome: "FAILED".into(),
            subject: Some("Πλάνα λιμάνι".into()),
            received_at: Some(Utc::now() - Duration::minutes(minutes_ago)),
            ..Default::default()
        })
        .unwrap();
    };
    mail(&repo, "<new@x>", "ΚΑΙΡΟΣ", 0, &[("https://youtu.be/t1", JobStatus::RequiresReview)]);
    let old = mail(&repo, "<old@x>", "ΣΕΙΣΜΟΣ", 30 * 60, &[("https://youtu.be/t2", JobStatus::RequiresReview)]);
    age(old[0]);
    let retried = mail(&repo, "<retried@x>", "ΠΥΡΚΑΓΙΑ", 30 * 60, &[("https://youtu.be/t3", JobStatus::RequiresReview)]);
    age(retried[0]);
    assert!(repo.retry_job(retried[0], None).unwrap());
    set_status(&repo, retried[0], JobStatus::Failed);
    failed_mail("<failed-now@x>", 0);
    failed_mail("<failed-old@x>", 30 * 60);
    let held = mail(&repo, "<held@x>", "ΧΙΟΝΙ", 30 * 60, &[("https://youtu.be/t4", JobStatus::AwaitingApproval)]);
    age(held[0]);

    let p = inbox::page_with_focus(list(&repo), InboxFilter::All, "", 1, 20, None, since);
    let c = &p.counts;
    assert_eq!(c.attention, 6, "{c:?}");
    assert_eq!(c.attention, c.attention_today + c.attention_older);
    assert_eq!((c.attention_today, c.attention_older), (3, 3), "{c:?}");
    // The split never goes out with an entry: the entry's JSON is unchanged.
    let json = serde_json::to_value(p.entries.iter().find(|e| e.key == "<retried@x>").unwrap()).unwrap();
    assert!(json.get("waits").is_none() && json.get("waiting_from").is_none(), "{json}");
}

#[test]
fn a_mail_is_settled_only_when_none_of_its_videos_waits_or_runs() {
    // P5.4: the desk chimes when a whole email is done. A mail with one
    // video in review and another still downloading needs attention but is
    // not done yet, so it must not chime until the second one ends.
    let (_d, repo) = repo();
    mail(&repo, "<done@x>", "ΚΑΙΡΟΣ", 50, &[("https://youtu.be/d1", JobStatus::Completed), ("https://youtu.be/d2", JobStatus::Completed)]);
    let mixed = mail(&repo, "<mixed@x>", "ΣΕΙΣΜΟΣ", 40, &[("https://youtu.be/m1", JobStatus::RequiresReview), ("https://youtu.be/m2", JobStatus::Running)]);
    mail(&repo, "<none@x>", "ΔΕΛΤΙΟ ΤΥΠΟΥ", 20, &[]);
    mail(&repo, "<old@x>", "ΠΑΛΙΟ", 60 * 72, &[("https://youtu.be/o1", JobStatus::Completed)]);

    let since = Utc::now() - Duration::hours(48);
    let s = inbox::settlements(&list(&repo), since);
    let by = |id: &str| s.iter().find(|x| x.id == id).cloned();

    let done = by("mail:<done@x>").expect("a recent mail with videos is reported");
    assert!(done.settled && done.ok, "{done:?}");
    assert_eq!((done.delivered, done.total), (2, 2));
    assert!(!by("mail:<mixed@x>").unwrap().settled, "a video is still running");
    assert!(by("mail:<none@x>").is_none(), "nothing to chime for in a mail without videos");
    assert!(by("mail:<old@x>").is_none(), "older than `since`");

    set_status(&repo, mixed[1], JobStatus::Completed);
    let s = inbox::settlements(&list(&repo), since);
    let mixed = s.iter().find(|x| x.id == "mail:<mixed@x>").unwrap();
    assert!(mixed.settled && !mixed.ok, "settled, but one video needs MCR: {mixed:?}");
    assert_eq!((mixed.delivered, mixed.total), (1, 2));
}

/// P15.5: a mail whose only link turned out to be a photo is done, not
/// waiting for a person: the worker closed the job as CANCELLED / IS_PHOTO.
#[test]
fn a_mail_whose_only_link_was_a_photo_is_done_not_attention() {
    let (_d, repo) = repo();
    let ids = mail(&repo, "<ph@x>", "ΛΙΜΑΝΙ", 10, &[("https://images.example/static/a1", JobStatus::Pending)]);
    assert_eq!(repo.lease_job("w1", 120).unwrap().map(|j| j.id), Some(ids[0]));
    assert!(repo.finish(ids[0], "w1", JobStatus::Cancelled, Some("IS_PHOTO"), Some("IS_PHOTO: a photo"), None).unwrap());

    let entries = list(&repo);
    let entry = entries.iter().find(|e| e.key == "<ph@x>").unwrap();
    assert_eq!(entry.state, EntryState::Done);
    // The list carries the code, or the Email tab cannot colour it as a photo.
    assert_eq!(entry.jobs[0].error_code.as_deref(), Some("IS_PHOTO"));
    let s = inbox::settlements(&entries, Utc::now() - Duration::hours(48));
    let ph = s.iter().find(|x| x.id == "mail:<ph@x>").unwrap();
    assert!(ph.settled, "{ph:?}");
}

#[test]
fn a_cancelled_video_is_an_operator_decision_not_a_failure() {
    // P7.20: MCR cancels one of two videos; the other is delivered. The mail
    // is settled and ok. A video in review beside a cancelled one is not ok.
    let (_d, repo) = repo();
    mail(&repo, "<cx@x>", "ΚΑΙΡΟΣ", 30, &[("https://youtu.be/c1", JobStatus::Completed), ("https://youtu.be/c2", JobStatus::Cancelled)]);
    mail(&repo, "<cy@x>", "ΣΕΙΣΜΟΣ", 20, &[("https://youtu.be/y1", JobStatus::Cancelled), ("https://youtu.be/y2", JobStatus::RequiresReview)]);

    let entries = list(&repo);
    let state = |k: &str| entries.iter().find(|e| e.key == k).unwrap().state;
    assert_eq!(state("<cx@x>"), EntryState::Done);
    assert_eq!(state("<cy@x>"), EntryState::Attention);

    let s = inbox::settlements(&entries, Utc::now() - Duration::hours(48));
    let cx = s.iter().find(|x| x.id == "mail:<cx@x>").unwrap();
    assert!(cx.settled && cx.ok, "{cx:?}");
    assert_eq!((cx.delivered, cx.total), (1, 2));
    let cy = s.iter().find(|x| x.id == "mail:<cy@x>").unwrap();
    assert!(cy.settled && !cy.ok, "{cy:?}");
}

/// P17.67: a mail whose queued videos are all delivered is not done while
/// links past the per-mail limit still wait for MCR; once MCR has queued
/// them (here delivered too), it is done as before. «Καθαρισμός λίστας»
/// keeps it open by the same rule (P18.15). Negative control:
/// `stored_links_wait_past_limit` returning `false` fails the first check.
#[test]
fn a_mail_with_links_past_the_limit_is_not_done_until_mcr_queues_them() {
    let (_d, repo) = repo();
    let key = "<flood@x>";
    mail(&repo, key, "ΠΟΛΛΑ ΒΙΝΤΕΟ", 30, &[("https://youtu.be/f1", JobStatus::Completed), ("https://youtu.be/f2", JobStatus::Completed)]);
    let mut row = repo.get_processed_mail(key).unwrap().unwrap();
    row.parse_json = Some(
        serde_json::json!({ "journalist": "GEORGIOU", "how": "sender", "outcome": "JOBS",
                            "warnings": [{ "code": "TOO_MANY_LINKS", "detail": "1" }],
                            "over_limit": ["https://youtu.be/f3"] })
        .to_string(),
    );
    repo.record_processed_mail(&row).unwrap();
    let since = Utc::now() - Duration::hours(48);
    let state = |repo: &Repository| list(repo).into_iter().find(|e| e.key == key).unwrap().state;

    assert_eq!(state(&repo), EntryState::Attention, "a link past the limit still waits");
    // «Καθαρισμός λίστας» and the night keep it open by the same rule (P18.15).
    let finished = |repo: &Repository| {
        repo.finished_mail(omni_core::repository::FinishedScope::default(), inbox::stored_links_wait_past_limit).unwrap().keys.contains(&key.to_string())
    };
    assert!(!finished(&repo), "a mail with links waiting would be archived");
    let s = inbox::settlements(&list(&repo), since);
    assert!(!s.iter().find(|x| x.id == "mail:<flood@x>").unwrap().ok, "no «done» chime");

    // MCR queues the waiting link from the mail; it is delivered.
    let mut new = NewJob::new("https://youtu.be/f3", "3_GEORGIOU_FLOOD", "GEORGIOU");
    new.index_str = "3".into();
    new.email_message_id = Some(key.into());
    let result = repo.enqueue(&new, DEFAULT_DEDUP_WINDOW_HOURS).unwrap();
    set_status(&repo, result.job_id(), JobStatus::Completed);
    repo.append_mail_job(
        key,
        &serde_json::json!({ "index_str": "3", "slug": "3_GEORGIOU_FLOOD", "url": "https://youtu.be/f3", "status": "PENDING", "result": result }),
    )
    .unwrap();
    assert_eq!(state(&repo), EntryState::Done, "every link past the limit has a job");
    assert!(finished(&repo), "every link past the limit has a job: finished");
    let s = inbox::settlements(&list(&repo), since);
    assert!(s.iter().find(|x| x.id == "mail:<flood@x>").unwrap().ok);
}

/// P18.12: a video MCR removed leaves its mail's entry: it is not listed, it is counted, and
/// a removed failure no longer puts the mail under «Θέλουν προσοχή».
#[test]
fn a_removed_video_leaves_the_mail_entry() {
    let (_d, repo) = repo();
    let ids = mail(&repo, "<rm@x>", "ΠΛΗΜΜΥΡΑ", 10, &[("https://youtu.be/r1", JobStatus::Failed), ("https://youtu.be/r2", JobStatus::Completed)]);
    let entry = || list(&repo).into_iter().find(|e| e.key == "<rm@x>").expect("the mail is listed");
    assert_eq!(entry().state, EntryState::Attention, "before: the failure needs a person");

    assert!(matches!(repo.remove_job(ids[0]).unwrap(), omni_core::repository::RemoveOutcome::Removed { .. }));
    let e = entry();
    assert_eq!(e.jobs.iter().map(|j| j.id).collect::<Vec<_>>(), vec![ids[1]]);
    assert_eq!(e.removed, 1);
    assert_eq!(e.state, EntryState::Done, "the state comes from the video still listed");

    assert!(repo.restore_job(ids[0]).unwrap());
    let e = entry();
    assert_eq!((e.jobs.len(), e.removed, e.state), (2, 0, EntryState::Attention));
}

/// P18.12: when MCR removed every video of a mail or of a link added by hand, the entry was
/// decided by a person: Done, not «no video» (Empty).
#[test]
fn an_entry_whose_every_video_was_removed_is_done() {
    let (_d, repo) = repo();
    let ids = mail(&repo, "<allrm@x>", "ΧΙΟΝΙ", 10, &[("https://youtu.be/a1", JobStatus::Failed)]);
    let manual = repo
        .enqueue(&NewJob::new("https://news.example/v/hand", "1_MCR_HAND", "MCR"), DEFAULT_DEDUP_WINDOW_HOURS)
        .unwrap()
        .job_id();
    for id in [ids[0], manual] {
        assert!(matches!(repo.remove_job(id).unwrap(), omni_core::repository::RemoveOutcome::Removed { .. }));
    }
    let entries = list(&repo);
    let of = |key: &str| entries.iter().find(|e| e.key == key).unwrap_or_else(|| panic!("no entry {key}"));
    for key in ["<allrm@x>".to_string(), manual.to_string()] {
        let e = of(&key);
        assert_eq!((e.jobs.len(), e.removed, e.state), (0, 1, EntryState::Done), "{key}");
    }
}

/// A mail an ignore rule matched (P18.13).
fn ignored_mail(repo: &Repository, key: &str, minutes_ago: i64, jobs_json: &str) {
    repo.record_processed_mail(&ProcessedMail {
        internet_message_id: key.into(),
        outcome: "IGNORED".into(),
        from_address: Some("news@letter.example".into()),
        subject: Some("Εβδομαδιαίο δελτίο".into()),
        jobs_json: jobs_json.into(),
        received_at: Some(Utc::now() - Duration::minutes(minutes_ago)),
        body_text: Some("Δείτε https://www.youtube.com/watch?v=ig0000002".into()),
        ignored_rule_id: Some(5),
        ignored_rule_name: Some("Δελτία του φορέα".into()),
        ..Default::default()
    })
    .unwrap();
}

/// P18.13: an ignored mail is kept apart: not in «Όλα» nor its count, only in
/// «Αγνοημένα»; once MCR queues a link from it by hand, its job decides and it
/// is back in «Όλα». Negative control: «Όλα» admitting Ignored fails the first check.
#[test]
fn an_ignored_mail_is_listed_only_under_ignored() {
    let (_d, repo) = repo();
    mail(&repo, "<busy@x>", "ΣΕΙΣΜΟΣ", 40, &[("https://youtu.be/ig1", JobStatus::Pending)]);
    ignored_mail(&repo, "<ign@x>", 30, "[]");

    let all = inbox::page(list(&repo), InboxFilter::All, "", 1, 20);
    assert_eq!(all.entries.iter().map(|e| e.key.as_str()).collect::<Vec<_>>(), ["<busy@x>"]);
    assert_eq!((all.total, all.counts.all, all.counts.ignored), (1, 1, 1));
    let ignored = inbox::page(list(&repo), InboxFilter::Ignored, "", 1, 20);
    assert_eq!(ignored.entries.len(), 1);
    let e = &ignored.entries[0];
    assert_eq!((e.key.as_str(), e.state, e.ignored_rule.as_deref()), ("<ign@x>", EntryState::Ignored, Some("Δελτία του φορέα")));
    assert!(inbox::settlements(&list(&repo), Utc::now() - Duration::days(1)).iter().all(|s| s.id != "mail:<ign@x>"), "an ignored mail chimes");
    for f in [InboxFilter::Active, InboxFilter::Attention, InboxFilter::Done, InboxFilter::Empty] {
        assert!(inbox::page(list(&repo), f, "", 1, 20).entries.iter().all(|e| e.key != "<ign@x>"), "{f:?}");
    }

    // MCR queues a link from it by hand: its job decides, and «Όλα» lists it again.
    let mut new = NewJob::new("https://www.youtube.com/watch?v=ig0000002", "1_MCR_DELTIO", "MCR");
    new.email_message_id = Some("<ign2@x>".into());
    let result = repo.enqueue(&new, DEFAULT_DEDUP_WINDOW_HOURS).unwrap();
    let records = serde_json::json!([{ "index_str": "1", "slug": "1_MCR_DELTIO", "url": "https://www.youtube.com/watch?v=ig0000002", "status": "PENDING", "result": result }]);
    ignored_mail(&repo, "<ign2@x>", 20, &records.to_string());
    let all = inbox::page(list(&repo), InboxFilter::All, "", 1, 20);
    let e = all.entries.iter().find(|e| e.key == "<ign2@x>").expect("a hand-queued ignored mail is in «Όλα»");
    assert_eq!((e.state, e.jobs.len()), (EntryState::Active, 1));
    assert_eq!((all.counts.all, all.counts.ignored), (2, 1));
}

/// P18.14: an archived mail is listed only under «Αρχειοθετημένα», whatever
/// its videos do (a delivered one stays) and whatever it was (an ignored or a
/// failed mail too); it is in no other count, the counts still add up, and it
/// never chimes. «Επαναφορά» puts it back where its videos say.
/// Negative control: «Όλα» admitting Archived fails the first check; the
/// `archived_at` branch of `entries` removed fails the state checks.
#[test]
fn an_archived_mail_is_listed_only_under_archived() {
    let (_d, repo) = repo();
    mail(&repo, "<busy@x>", "ΣΕΙΣΜΟΣ", 50, &[("https://youtu.be/ar1", JobStatus::Pending)]);
    let done = mail(&repo, "<done@x>", "ΚΑΙΡΟΣ", 40, &[("https://youtu.be/ar2", JobStatus::Completed), ("https://youtu.be/ar3", JobStatus::Pending)]);
    mail(&repo, "<none@x>", "ΔΕΛΤΙΟ", 35, &[]);
    ignored_mail(&repo, "<ign@x>", 30, "[]");
    mail(&repo, "<bad@x>", "ΠΥΡΚΑΓΙΑ", 20, &[("https://youtu.be/ar4", JobStatus::RequiresReview)]);
    for key in ["<done@x>", "<ign@x>", "<bad@x>"] {
        assert!(matches!(repo.archive_mail(key, "mcr").unwrap(), omni_core::repository::ArchiveOutcome::Archived(_)), "{key}");
    }

    let all = inbox::page(list(&repo), InboxFilter::All, "", 1, 20);
    // Both today's: what is in work is listed before a mail with no video (P22.1).
    assert_eq!(all.entries.iter().map(|e| e.key.as_str()).collect::<Vec<_>>(), ["<busy@x>", "<none@x>"]);
    let c = &all.counts;
    assert_eq!((c.all, c.active, c.attention, c.done, c.empty, c.ignored, c.archived), (2, 1, 0, 0, 1, 0, 3));
    assert_eq!(c.active + c.attention + c.done + c.empty, c.all, "the chips of «Όλα» do not add up");
    assert_eq!(c.all + c.ignored + c.archived, list(&repo).len(), "an entry is in no count");

    let archived = inbox::page(list(&repo), InboxFilter::Archived, "", 1, 20);
    let keys: Vec<(&str, EntryState)> = archived.entries.iter().map(|e| (e.key.as_str(), e.state)).collect();
    assert_eq!(keys, [("<bad@x>", EntryState::Archived), ("<ign@x>", EntryState::Archived), ("<done@x>", EntryState::Archived)]);
    // The delivered video stays with its mail; the stopped one is behind «Εμφάνιση αφαιρεμένων».
    let e = archived.entries.iter().find(|e| e.key == "<done@x>").unwrap();
    assert_eq!((e.jobs.iter().map(|j| j.id).collect::<Vec<_>>(), e.removed), (vec![done[0]], 1));
    for f in [InboxFilter::Active, InboxFilter::Attention, InboxFilter::Done, InboxFilter::Empty, InboxFilter::Ignored] {
        let page = inbox::page(list(&repo), f, "", 1, 20);
        assert!(page.entries.iter().all(|e| e.state != EntryState::Archived), "{f:?} lists an archived mail");
    }
    let since = Utc::now() - Duration::days(1);
    assert!(inbox::settlements(&list(&repo), since).iter().all(|s| s.id != "mail:<done@x>"), "an archived mail chimes");

    repo.unarchive_mail("<bad@x>", "mcr").unwrap();
    let all = inbox::page(list(&repo), InboxFilter::All, "", 1, 20);
    let e = all.entries.iter().find(|e| e.key == "<bad@x>").expect("back in «Όλα»");
    assert_eq!(e.state, EntryState::Attention);
    assert_eq!((all.counts.all, all.counts.archived), (3, 2));
}

/// P18.18 (T12): a forward whose every link came in with the earlier mail has
/// no job of its own: it is Done (not Empty, "no links"), needs no person,
/// never chimes, and «Καθαρισμός λίστας» counts it as finished.
#[test]
fn a_mail_whose_links_all_came_with_an_earlier_copy_is_done() {
    let (_d, repo) = repo();
    let ids = mail(&repo, "<orig@x>", "ΣΕΙΣΜΟΣ", 50, &[("https://youtu.be/s1", JobStatus::RequiresReview)]);
    let same = serde_json::json!({
        "journalist": "GEORGIOU", "how": "forwarded", "outcome": "JOBS",
        "same_as_earlier": [{"url": "https://youtu.be/s1", "job_id": ids[0], "mail": "<orig@x>", "from": "Ελένη Γεωργίου"}],
    });
    let record = |key: &str, parse_json: String| {
        repo.record_processed_mail(&ProcessedMail {
            internet_message_id: key.into(),
            outcome: "JOBS".into(),
            from_address: Some("k.dimitriou@example.gr".into()),
            subject: Some("Πρ: ΣΕΙΣΜΟΣ".into()),
            jobs_json: "[]".into(),
            received_at: Some(Utc::now() - Duration::minutes(40)),
            parse_json: Some(parse_json),
            ..Default::default()
        })
        .unwrap()
    };
    record("<fwd@x>", same.to_string());
    // The same record without the field: no links found, as before.
    record("<plain@x>", r#"{"journalist":"GEORGIOU","how":"sender","outcome":"JOBS"}"#.into());

    let entries = list(&repo);
    let state = |k: &str| entries.iter().find(|e| e.key == k).unwrap().state;
    assert_eq!(state("<fwd@x>"), EntryState::Done);
    assert_eq!(state("<plain@x>"), EntryState::Empty);
    assert_eq!(state("<orig@x>"), EntryState::Attention, "the earlier mail keeps its own state");
    let page = inbox::page(entries.clone(), InboxFilter::All, "", 1, 20);
    assert_eq!((page.counts.attention, page.counts.done), (1, 1), "{:?}", page.counts);
    let since = Utc::now() - Duration::days(1);
    assert!(inbox::settlements(&entries, since).iter().all(|s| s.id != "mail:<fwd@x>"), "a forward with no job chimes");
    let finished =
        repo.finished_mail(omni_core::repository::FinishedScope::default(), inbox::stored_links_wait_past_limit).unwrap();
    assert!(finished.keys.contains(&"<fwd@x>".to_string()), "{:?}", finished.keys);
    assert!(!finished.keys.contains(&"<orig@x>".to_string()));
}

// ---- P18.17: «Ολοκληρώθηκε» and «Αρχειοθέτηση» ----

/// A mail is done by itself when every video is delivered; a video MCR closed
/// with «Ολοκληρώθηκε» counts as done too, never as waiting.
/// Negative control: making `state_of` say Done only when some video has
/// `done_at` turns the all-delivered mail Active... and this test fails.
#[test]
fn an_entry_is_done_by_itself_when_every_video_is_delivered() {
    let (_d, repo) = repo();
    mail(&repo, "<half@x>", "ΚΑΙΡΟΣ", 50, &[("https://youtu.be/h1", JobStatus::Completed), ("https://youtu.be/h2", JobStatus::Running)]);
    mail(&repo, "<all@x>", "ΣΕΙΣΜΟΣ", 40, &[("https://youtu.be/a1", JobStatus::Completed), ("https://youtu.be/a2", JobStatus::Completed)]);
    let closed = mail(&repo, "<closed@x>", "ΠΥΡΚΑΓΙΑ", 30, &[("https://youtu.be/c1", JobStatus::Completed), ("https://youtu.be/c2", JobStatus::Pending)]);
    assert!(matches!(
        repo.mark_job_done(closed[1], "mcr-test").unwrap(),
        omni_core::repository::DoneOutcome::Closed { .. }
    ));
    let entries = list(&repo);
    let state = |key: &str| entries.iter().find(|e| e.key == key).unwrap().state;
    assert_eq!(state("<half@x>"), EntryState::Active);
    assert_eq!(state("<all@x>"), EntryState::Done, "every video delivered: done with nobody pressing anything");
    assert_eq!(state("<closed@x>"), EntryState::Done);
    let e = entries.iter().find(|e| e.key == "<closed@x>").unwrap();
    assert!(e.jobs.iter().any(|j| j.done_at.is_some()), "the entry's job carries done_at");
}

/// A mail whose every visible video MCR archived is listed under
/// «Αρχειοθετημένα» (by computation: the mail row is not archived).
#[test]
fn an_entry_whose_visible_videos_are_all_archived_is_listed_as_archived() {
    use omni_core::repository::JobArchiveOutcome;
    let (_d, repo) = repo();
    let one = mail(&repo, "<one@x>", "ΚΑΙΡΟΣ", 50, &[("https://youtu.be/o1", JobStatus::Completed)]);
    let two = mail(&repo, "<two@x>", "ΣΕΙΣΜΟΣ", 40, &[("https://youtu.be/t1", JobStatus::Completed), ("https://youtu.be/t2", JobStatus::Running)]);
    let rm = mail(&repo, "<rm@x>", "ΠΥΡΚΑΓΙΑ", 30, &[("https://youtu.be/r1", JobStatus::RequiresReview)]);
    for id in [one[0], two[0]] {
        assert!(matches!(repo.archive_job(id).unwrap(), JobArchiveOutcome::Archived { .. }));
    }
    assert!(matches!(repo.remove_job(rm[0]).unwrap(), omni_core::repository::RemoveOutcome::Removed { .. }));
    let manual = repo.enqueue(&NewJob::new("https://www.ertnews.gr/video/x/", "1_MCR_X", "MCR"), DEFAULT_DEDUP_WINDOW_HOURS).unwrap().job_id();
    set_status(&repo, manual, JobStatus::Completed);
    assert!(matches!(repo.archive_job(manual).unwrap(), JobArchiveOutcome::Archived { .. }));

    let entries = list(&repo);
    let get = |key: &str| entries.iter().find(|e| e.key == key).unwrap().clone();
    let e = get("<one@x>");
    assert_eq!((e.state, e.mail_archived, e.archived_jobs, e.removed, e.jobs.len()), (EntryState::Archived, false, 1, 0, 0));
    for filter in [InboxFilter::All, InboxFilter::Active, InboxFilter::Attention, InboxFilter::Done, InboxFilter::Empty, InboxFilter::Ignored] {
        assert!(!filter.admits(e.state), "{filter:?} lists it");
    }
    assert!(InboxFilter::Archived.admits(e.state));
    let e = get("<two@x>");
    assert_eq!((e.state, e.jobs.len(), e.archived_jobs), (EntryState::Active, 1, 1));
    let e = get("<rm@x>");
    assert_eq!((e.state, e.removed, e.archived_jobs), (EntryState::Done, 1, 0), "P18.12 unchanged");
    let e = get(&manual.to_string());
    assert_eq!((e.kind, e.state, e.mail_archived), (EntryKind::Manual, EntryState::Archived, false));

    let page = inbox::page(list(&repo), InboxFilter::All, "", 1, 20);
    assert_eq!(page.counts.all, 2, "{:?}", page.counts);
    assert_eq!(page.counts.archived, 2);

    // Links still waiting past the limit: the mail waits for MCR, archived videos or not.
    let mut row = repo.get_processed_mail("<one@x>").unwrap().unwrap();
    row.parse_json = Some(
        serde_json::json!({ "journalist": "GEORGIOU", "how": "sender", "outcome": "JOBS",
                            "warnings": [{ "code": "TOO_MANY_LINKS", "detail": "1" }],
                            "over_limit": ["https://youtu.be/o9"] })
        .to_string(),
    );
    repo.record_processed_mail(&row).unwrap();
    assert_eq!(list(&repo).into_iter().find(|e| e.key == "<one@x>").unwrap().state, EntryState::Attention);
}

/// A mail with a video MCR closed never chimes, even when the rest is delivered.
#[test]
fn a_marked_done_video_never_chimes() {
    let (_d, repo) = repo();
    let closed = mail(&repo, "<closed@x>", "ΚΑΙΡΟΣ", 50, &[("https://youtu.be/c1", JobStatus::Completed), ("https://youtu.be/c2", JobStatus::Pending)]);
    repo.mark_job_done(closed[1], "mcr-test").unwrap();
    mail(&repo, "<ok@x>", "ΣΕΙΣΜΟΣ", 40, &[("https://youtu.be/k1", JobStatus::Completed)]);
    let s = inbox::settlements(&list(&repo), Utc::now() - Duration::hours(48));
    assert!(s.iter().all(|x| x.id != "mail:<closed@x>"), "{s:?}");
    let ok = s.iter().find(|x| x.id == "mail:<ok@x>").expect("a delivered mail still chimes");
    assert!(ok.settled && ok.ok);
}

/// «Έγινε ingest (n)» (P18.28): an entry counts its shown videos the system
/// delivered, still to mark and marked. Not one that runs, one put into Dalet
/// by hand, a delivered row with no file, or a removed one. The mark does not
/// change the entry's state, and each video carries its `ingested_at`.
/// Negative control: counting every COMPLETED row (dropping `j.has_file`)
/// gives `to_ingest` 3.
#[test]
fn to_ingest_and_ingested_counts() {
    let (_d, repo) = repo();
    let ids = mail(
        &repo,
        "<ing@x>",
        "ΚΑΙΡΟΣ",
        10,
        &[
            ("https://youtu.be/i1", JobStatus::Pending),
            ("https://youtu.be/i2", JobStatus::Pending),
            ("https://youtu.be/i3", JobStatus::Pending),
            ("https://youtu.be/i4", JobStatus::Pending),
            ("https://youtu.be/i5", JobStatus::Completed),
            ("https://youtu.be/i6", JobStatus::CompletedManual),
        ],
    );
    let file = |n: usize| format!("W:/watch/GEORGIOU_2026-12-11/{n}_GEORGIOU_ING.mxf");
    for (n, &id) in ids.iter().enumerate().take(4) {
        assert!(repo.lease_job_by_id(id, "host:1:0", 120).unwrap());
        assert!(repo.finish(id, "host:1:0", JobStatus::Completed, None, None, Some(&file(n))).unwrap());
    }
    let moved = "W:/watch/GEORGIOU_2026-12-11/Ingested/1_GEORGIOU_ING.mxf";
    assert!(repo.finish_ingest(ids[1], "desk@example.gr", &file(1), Some(moved), "moved").unwrap());
    // A delivered video is hidden by «Αρχειοθέτηση» (it cannot be removed).
    assert!(matches!(repo.archive_job(ids[3]).unwrap(), omni_core::repository::JobArchiveOutcome::Archived { .. }));

    let entries = list(&repo);
    let e = entries.iter().find(|e| e.key == "<ing@x>").unwrap();
    // 1 and 3 to mark, 2 marked; 4 archived, 5 has no file, 6 was put in by hand.
    assert_eq!((e.to_ingest, e.ingested), (2, 1), "only the shown, system-delivered videos count: {:?}", e.jobs);
    assert_eq!(e.state, EntryState::Done, "the mark changed the entry's state");
    let marked = e.jobs.iter().find(|j| j.id == ids[1]).unwrap();
    assert!(marked.ingested_at.is_some());
    assert!(e.jobs.iter().filter(|j| j.id != ids[1]).all(|j| j.ingested_at.is_none()));
}

// ---- P22.1: the advice, the sections and today's page ----

/// The list with the advice context the desk's build reads.
fn advised_list(repo: &Repository) -> Vec<inbox::Entry> {
    let since = Utc::now() - Duration::days(30);
    let mails = repo.inbox_mail_rows(since).unwrap();
    let jobs = repo.inbox_job_rows(since, &inbox::referenced_job_ids(&mails)).unwrap();
    let ctx = inbox::AdviceContext {
        roster: repo.list_journalists().unwrap(),
        senders: repo.dismissed_senders().unwrap(),
        dismissals: repo.mail_dismissals_since(since).unwrap().into_iter().map(|d| (d.key.clone(), d)).collect(),
    };
    inbox::entries_advised(mails, jobs, since, &ParserConfig::default(), &ctx)
}

/// A mail read from its headers and text as the watcher reads it, with its
/// jobs ended as given (`None`: as the parser left them).
async fn read(repo: &Repository, key: &str, headers: &str, body: &str, end: Option<(JobStatus, &str)>) {
    let raw = format!("Message-ID: {key}\r\nDate: {}\r\n{headers}\r\n\r\n{body}", Utc::now().to_rfc2822());
    let mail = omni_email::InboundMail::from_rfc822(key, raw.as_bytes()).unwrap();
    let source = std::sync::Arc::new(omni_email::eml::EmlSource::new([(key.to_string(), raw.into_bytes())]));
    let watcher = omni_email::EmailWatcher::with_source(omni_core::config::AppConfig::default(), repo.clone(), source);
    watcher.ingest(&mail).await.unwrap();
    if let Some((status, code)) = end {
        for j in repo.jobs_for_mail(key, &[]).unwrap() {
            assert!(repo.lease_job_by_id(j.id, "host:1:0", 120).unwrap());
            assert!(repo.finish(j.id, "host:1:0", status, Some(code), Some("ended"), None).unwrap());
        }
    }
}

/// The spec's cases, from the raw mail to the row's advice and section.
#[tokio::test]
async fn real_kinds_of_mail_get_their_advice_and_section() {
    use omni_email::novideo::{AdviceCode, Section};
    let (_d, repo) = repo();
    repo.save_journalist("GEORGIOU", "Eleni Georgiou", &["e.georgiou@station.example".into()], 0).unwrap();
    // The built-in rule for bulk mail would keep the newsletters off the list.
    for r in repo.list_mail_ignore_rules().unwrap() {
        repo.set_mail_ignore_rule_enabled(r.id, false, "test").unwrap();
    }
    let text = "Content-Type: text/plain; charset=utf-8";
    let staff = "From: Eleni <e.georgiou@station.example>";
    let links: String = (1..=7).map(|n| format!("https://www.casino.example/offers/spring-{n}-bonus-for-you\n")).collect();

    read(&repo, "<staff-news@x>", &format!("{staff}\r\nSubject: Weekly\r\nList-Id: <all.station.example>\r\n{text}"), "Τίτλοι ημέρας", None).await;
    read(&repo, "<casino@x>", &format!("From: N <news@casino.example>\r\nSubject: Bonus\r\nPrecedence: bulk\r\n{text}"), &links, None).await;
    read(
        &repo,
        "<audio@x>",
        "From: P <p@press.example>\r\nSubject: =?utf-8?B?zqTOr8+EzrvOv865?=\r\nContent-Type: audio/mpeg; name=\"d.mp3\"\r\nContent-Disposition: attachment; filename=\"d.mp3\"",
        "AAAA",
        None,
    )
    .await;
    read(
        &repo,
        "<transfer@x>",
        &format!("From: T <noreply@wetransfer.com>\r\nSubject: a@b.example sent you files via WeTransfer\r\nPrecedence: bulk\r\n{text}"),
        "a@b.example sent you 1 item",
        None,
    )
    .await;
    read(&repo, "<archive@x>", &format!("{staff}\r\nSubject: x\r\n{text}"), "Να βρεθούν από το αρχείο μας", None).await;
    read(&repo, "<photos@x>", &format!("{staff}\r\nSubject: x\r\n{text}"), "Σας στέλνω φωτογραφίες", None).await;
    read(&repo, "<titles@x>", &format!("From: P <p@press.example>\r\nSubject: x\r\n{text}"), "Δελτίο τύπου", None).await;
    let link = |n: u32| format!("https://www.youtube.com/watch?v=abcdefgh{n:03}");
    let outside = format!("From: P <p@press.example>\r\nSubject: Δελτίο\r\n{text}");
    read(&repo, "<login@x>", &outside, &link(1), Some((JobStatus::RequiresReview, "LOGIN_REQUIRED"))).await;
    read(&repo, "<none@x>", &outside, &link(2), Some((JobStatus::RequiresReview, "NO_VIDEO_ON_PAGE"))).await;

    let entries = advised_list(&repo);
    let got = |key: &str| {
        let e = entries.iter().find(|e| e.key == key).unwrap_or_else(|| panic!("{key} is not listed"));
        (e.advice.map(|a| (a.code, a.sure)), e.section)
    };
    assert_eq!(got("<staff-news@x>"), (None, Section::NoVideo), "staff mail is never advised");
    assert_eq!(got("<casino@x>"), (Some((AdviceCode::Bulk, true)), Section::NoVideo));
    assert_eq!(got("<audio@x>").0, None, "an attached sound");
    assert_eq!(got("<transfer@x>").0, None, "files sent to us");
    assert_eq!(got("<archive@x>"), (None, Section::Ask));
    assert_eq!(got("<photos@x>"), (None, Section::NoVideo));
    assert_eq!(got("<titles@x>"), (Some((AdviceCode::OutsideNoLink, false)), Section::NoVideo));
    assert_eq!(got("<login@x>"), (None, Section::Needs));
    assert_eq!(got("<none@x>"), (Some((AdviceCode::NoVideoFound, true)), Section::NoVideo));
    // Without the roster nobody is known to be outside.
    assert!(list(&repo).iter().all(|e| e.advice.is_none()));
}

/// A mail recorded by 1.3.0 (no `bulk`, no `asks`): read from the start of its
/// text; a text cut at that start may ask further down, so it stays in sight.
#[test]
fn a_mail_recorded_before_the_advice_still_gets_a_section() {
    use omni_email::novideo::{AdviceCode, Section};
    let (_d, repo) = repo();
    repo.save_journalist("GEORGIOU", "Eleni Georgiou", &["e.georgiou@station.example".into()], 0).unwrap();
    let stored = |key: &str, body: &str, offers: &str| {
        repo.record_processed_mail(&ProcessedMail {
            internet_message_id: key.into(),
            outcome: "NO_LINKS".into(),
            jobs_json: "[]".into(),
            from_address: Some("p@press.example".into()),
            subject: Some("Τίτλοι".into()),
            received_at: Some(Utc::now()),
            body_text: Some(body.into()),
            parse_json: Some(format!(r#"{{"journalist":"MCR","how":"unresolved","outcome":"NO_LINKS"{offers}}}"#)),
            ..Default::default()
        })
        .unwrap();
    };
    stored("<short@x>", "Δελτίο τύπου", r#","unread_offers":0"#);
    stored("<asks@x>", "Θέλετε το βίντεο;", r#","unread_offers":0"#);
    stored("<long@x>", &"Δελτίο ".repeat(900), r#","unread_offers":0"#);
    stored("<unknown@x>", "Δελτίο τύπου", "");
    let entries = advised_list(&repo);
    let got = |key: &str| {
        let e = entries.iter().find(|e| e.key == key).unwrap();
        (e.advice.map(|a| a.code), e.section)
    };
    assert_eq!(got("<short@x>"), (Some(AdviceCode::OutsideNoLink), Section::NoVideo));
    assert_eq!(got("<asks@x>"), (None, Section::Ask));
    assert_eq!(got("<long@x>"), (None, Section::Ask));
    assert_eq!(got("<unknown@x>"), (None, Section::NoVideo), "links never counted: no advice");
}

/// 45 of today and 70 older, 20 to a page: page 1 is all of today by section,
/// each page after it 20 older ones; nothing twice, nothing missing.
/// Negative control: `first = per_page` fails the page 1 check.
#[test]
fn today_is_all_on_page_one_and_no_entry_is_lost_between_pages() {
    use omni_email::novideo::Section;
    let (_d, repo) = repo();
    for i in 0..45i64 {
        let key = format!("<t{i:02}@x>");
        match i % 3 {
            0 => mail(&repo, &key, "ΘΕΜΑ", i, &[]),
            1 => mail(&repo, &key, "ΘΕΜΑ", i, &[(&format!("https://youtu.be/t{i}"), JobStatus::Pending)]),
            _ => mail(&repo, &key, "ΘΕΜΑ", i, &[(&format!("https://youtu.be/t{i}"), JobStatus::RequiresReview)]),
        };
    }
    for i in 0..70i64 {
        mail(&repo, &format!("<o{i:02}@x>"), "ΘΕΜΑ", 3 * 24 * 60 + i, &[]);
    }
    let today = Utc::now() - Duration::minutes(90);
    let get = |filter, q: &str, page, focus: Option<&str>| inbox::page_with_focus(list(&repo), filter, q, page, 20, focus, today);

    let first = get(InboxFilter::All, "", 1, None);
    assert_eq!((first.total, first.pages, first.entries.len()), (115, 5, 45));
    assert!(first.entries.iter().all(|e| e.today));
    let order: Vec<Section> = first.entries.iter().map(|e| e.section).collect();
    assert!(order.is_sorted(), "{order:?}");
    for pair in first.entries.windows(2) {
        assert!(pair[0].section != pair[1].section || pair[0].at >= pair[1].at, "not newest first in its section");
    }
    let s = &first.sections;
    assert_eq!((s.needs, s.active, s.ask + s.novideo, s.ready + s.finished), (15, 15, 15, 0), "{s:?}");

    let mut keys: Vec<String> = Vec::new();
    for p in 1..=first.pages {
        let page = get(InboxFilter::All, "", p, None);
        assert_eq!((page.page, page.total, page.pages), (p, 115, 5));
        assert_eq!(page.entries.len(), [45, 20, 20, 20, 10][p - 1], "page {p}");
        keys.extend(page.entries.into_iter().map(|e| e.key));
    }
    assert_eq!(keys.len(), 115);
    assert_eq!(keys[45], "<o00@x>", "older mail newest first");
    let distinct: std::collections::HashSet<&String> = keys.iter().collect();
    assert_eq!(distinct.len(), 115, "an entry is on two pages");
    // A page past the end is the last one; focus finds the page of each.
    assert_eq!(get(InboxFilter::All, "", 9, None).page, 5);
    for (key, page) in [("<t44@x>", 1), ("<o00@x>", 2), ("<o19@x>", 2), ("<o20@x>", 3), ("<o69@x>", 5)] {
        let p = get(InboxFilter::All, "", 1, Some(&format!("mail:{key}")));
        assert_eq!(p.page, page, "{key}");
        assert!(p.entries.iter().any(|e| e.key == key), "{key}");
    }

    // A filter or a search: newest first and 20 to a page, as before.
    let search = get(InboxFilter::All, "θεμα", 1, None);
    assert_eq!((search.entries.len(), search.pages, search.entries[0].key.as_str()), (20, 6, "<t00@x>"));
    let empty = get(InboxFilter::Empty, "", 1, None);
    assert_eq!((empty.entries.len(), empty.total, empty.pages), (20, 85, 5));

    // Fewer of today than a page (the 15 in review, by when their videos were made, and the
    // 4 newest others): an older one fills it.
    let later = inbox::page_with_focus(list(&repo), InboxFilter::All, "", 1, 20, None, Utc::now() - Duration::seconds(270));
    assert_eq!((later.entries.len(), later.entries.iter().filter(|e| e.today).count(), later.pages), (20, 19, 6));
}
