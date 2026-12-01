//! The watcher against a scripted mail source (plan P4.1, P4.8).
//!
//! Regression for E-02: the old IMAP loop marked every message `\Seen` after
//! the processing loop, whether or not processing worked, so a failure lost
//! the journalist's links without trace.
//!
//! The fake behaves like the station's `Mail.Read` mailbox: marking changes
//! nothing it lists. Whatever the watcher knows, it knows from the database.

use anyhow::{bail, Result};
use async_trait::async_trait;
use chrono::{DateTime, Duration, SubsecRound, Utc};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use omni_core::config::AppConfig;
use omni_core::models::JobStatus;
use omni_core::repository::Repository;
use omni_email::mail::{AttachmentMeta, InboundMail};
use omni_email::source::{MailGone, MailHeader, MailHealth, MailOutcome, MailSource};
use omni_email::watcher::{EmailWatcher, FIRST_RUN_LOOKBACK, MAX_PROCESS_ATTEMPTS, URGENT_PRIORITY_BOOST};

struct Entry {
    mail: InboundMail,
    modified_at: DateTime<Utc>,
}

#[derive(Default)]
struct FakeSource {
    inbox: Mutex<Vec<Entry>>,
    marks: Mutex<Vec<(String, MailOutcome)>>,
    fetches: Mutex<Vec<String>>,
    /// `since` of every listing, in order.
    listings: Mutex<Vec<DateTime<Utc>>>,
    fail_downloads: std::sync::atomic::AtomicBool,
    /// Fetching these ids fails (a Graph error for that one message).
    fail_fetch: Mutex<HashSet<String>>,
    /// These ids are listed but gone by the time they are fetched.
    vanished: Mutex<HashSet<String>>,
    /// Fetching these ids panics (a poison mail, P17.3).
    panic_fetch: Mutex<HashSet<String>>,
    /// Every attachment download panics (inside `process_mail`, P17.3).
    panic_downloads: std::sync::atomic::AtomicBool,
    /// Every attachment download writes part of the file, then panics (P17.7).
    partial_downloads: std::sync::atomic::AtomicBool,
    /// Attachment downloads started, whatever their end (P17.7).
    downloads: std::sync::atomic::AtomicUsize,
    /// Set by every fetch: the daemon is asked to stop while a mail is read (P17.7).
    stop_on_fetch: Mutex<Option<Arc<std::sync::atomic::AtomicBool>>>,
}

impl FakeSource {
    fn with(mails: Vec<InboundMail>) -> Arc<Self> {
        let src = Arc::new(Self::default());
        for m in mails {
            src.arrive(m);
        }
        src
    }
    /// A message changes now: it arrives, or is moved into the inbox. Each
    /// change is a second after the previous one, all within the last hour.
    fn arrive(&self, mail: InboundMail) {
        let mut inbox = self.inbox.lock().unwrap();
        let modified_at = inbox
            .iter()
            .map(|e| e.modified_at)
            .max()
            .map(|t| t + Duration::seconds(1))
            .unwrap_or_else(|| (Utc::now() - Duration::hours(1)).trunc_subsecs(0));
        inbox.push(Entry { mail, modified_at });
    }
    fn arrive_at(&self, mail: InboundMail, modified_at: DateTime<Utc>) {
        self.inbox.lock().unwrap().push(Entry { mail, modified_at });
    }
    fn marks(&self) -> Vec<(String, MailOutcome)> {
        self.marks.lock().unwrap().clone()
    }
    fn fetches(&self) -> Vec<String> {
        self.fetches.lock().unwrap().clone()
    }
    /// The server shows a message again under a new provider id (a mail
    /// dragged back to the inbox, a Graph move that failed after queueing).
    fn redeliver(&self, mut mail: InboundMail, new_id: &str) {
        mail.id = new_id.into();
        self.arrive(mail);
    }
}

#[async_trait]
impl MailSource for FakeSource {
    fn describe(&self) -> String {
        "fake".into()
    }
    fn checkpoint_key(&self) -> String {
        "fake:ingest@example.gr".into()
    }
    fn is_configured(&self) -> bool {
        true
    }
    async fn list_changed(&self, since: DateTime<Utc>, max: usize) -> Result<Vec<MailHeader>> {
        self.listings.lock().unwrap().push(since);
        let inbox = self.inbox.lock().unwrap();
        let mut out: Vec<MailHeader> = inbox
            .iter()
            .filter(|e| e.modified_at >= since)
            .map(|e| MailHeader {
                id: e.mail.id.clone(),
                internet_message_id: e.mail.internet_message_id.clone(),
                subject: e.mail.subject.clone(),
                from_address: e.mail.from_address.clone(),
                received_at: e.mail.received_at,
                modified_at: e.modified_at,
            })
            .collect();
        out.sort_by_key(|h| h.modified_at);
        out.truncate(max);
        Ok(out)
    }
    async fn fetch_mail(&self, id: &str) -> Result<InboundMail> {
        self.fetches.lock().unwrap().push(id.to_string());
        if let Some(stop) = self.stop_on_fetch.lock().unwrap().as_ref() {
            stop.store(true, std::sync::atomic::Ordering::SeqCst);
        }
        if self.vanished.lock().unwrap().contains(id) {
            return Err(anyhow::Error::new(MailGone(id.to_string())));
        }
        if self.fail_fetch.lock().unwrap().contains(id) {
            bail!("Graph returned 500 Internal Server Error: fetching {id}");
        }
        // Decided first, so the panic leaves none of the fake's own locks poisoned.
        let poison = self.panic_fetch.lock().unwrap().contains(id);
        if poison {
            panic!("byte index 7 is not a char boundary in the body of {id}");
        }
        let inbox = self.inbox.lock().unwrap();
        match inbox.iter().rev().find(|e| e.mail.id == id) {
            Some(e) => Ok(e.mail.clone()),
            None => Err(anyhow::Error::new(MailGone(id.to_string()))),
        }
    }
    async fn mark_processed(&self, mail_id: &str, outcome: MailOutcome) -> Result<()> {
        // Recorded for the assertions; like Mail.Read, it changes nothing listed.
        self.marks.lock().unwrap().push((mail_id.to_string(), outcome));
        Ok(())
    }
    async fn download_attachment(&self, _: &str, att: &str, dest: &Path) -> Result<PathBuf> {
        self.downloads.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        if self.partial_downloads.load(std::sync::atomic::Ordering::SeqCst) {
            std::fs::create_dir_all(dest.parent().unwrap())?;
            std::fs::write(dest, "vid")?;
            panic!("the service stopped while saving {att}");
        }
        if self.fail_downloads.load(std::sync::atomic::Ordering::SeqCst) {
            bail!("connection reset while downloading {att}");
        }
        if self.panic_downloads.load(std::sync::atomic::Ordering::SeqCst) {
            panic!("attempt to subtract with overflow while saving {att}");
        }
        std::fs::create_dir_all(dest.parent().unwrap())?;
        std::fs::write(dest, format!("video {att}"))?;
        Ok(dest.to_path_buf())
    }
    async fn reply(&self, _: &str, _: &str, _: &str) -> Result<()> {
        Ok(())
    }
    async fn health(&self) -> MailHealth {
        MailHealth { ok: true, detail: "fake".into() }
    }
}

fn mail(id: &str, subject: &str, body: &str) -> InboundMail {
    InboundMail {
        id: id.into(),
        internet_message_id: format!("<{id}@example.gr>"),
        from_address: "a.papadaki@example.gr".into(),
        subject: subject.into(),
        body_text: body.into(),
        ..Default::default()
    }
}

/// LLM off: these tests are about the watcher, and must not reach a real
/// Ollama that happens to be running on the machine.
fn test_config() -> AppConfig {
    let mut c = AppConfig::default();
    c.llm.mode = omni_core::config::LlmMode::Off;
    c
}

fn repo() -> (tempfile::TempDir, Repository) {
    let dir = tempfile::tempdir().unwrap();
    let repo = Repository::new(dir.path().join("omni.db")).unwrap();
    repo.save_journalist("PAPADAKI", "Anna Papadaki", &["a.papadaki@example.gr".into()], 5)
        .unwrap();
    (dir, repo)
}

/// Break the queue's event table so every `enqueue` fails inside its
/// transaction — the shape of a real mid-processing database failure.
fn break_queue(dir: &tempfile::TempDir) {
    let conn = rusqlite::Connection::open(dir.path().join("omni.db")).unwrap();
    conn.execute_batch("DROP TABLE job_events;").unwrap();
}

const BODY: &str = "1. ΠΑΡΕΛΑΣΗ ΣΤΟ ΗΡΑΚΛΕΙΟ\nhttps://www.youtube.com/watch?v=w0001\n\n2. ΚΑΥΣΩΝΑΣ\nhttps://we.tl/t-w0002";

#[tokio::test]
async fn a_message_that_fails_processing_is_not_marked_until_retries_run_out() {
    let (dir, repo) = repo();
    break_queue(&dir);
    let source = FakeSource::with(vec![mail("m1", "ΘΕΜΑΤΑ", BODY)]);
    let watcher = EmailWatcher::with_source(test_config(), repo.clone(), source.clone());

    for attempt in 1..MAX_PROCESS_ATTEMPTS {
        let r = watcher.poll_once().await.unwrap();
        assert_eq!(r.retrying, 1, "attempt {attempt}");
        assert!(source.marks().is_empty(), "marked after failed attempt {attempt}: {:?}", source.marks());
    }

    let r = watcher.poll_once().await.unwrap();
    assert_eq!(r.failed, 1);
    assert_eq!(source.marks(), vec![("m1".to_string(), MailOutcome::Failed)]);
    assert_eq!(repo.get_processed_mail("<m1@example.gr>").unwrap().unwrap().outcome, "FAILED");

    // Given up on and shown again (someone marked it unread): left alone for
    // the human, not fetched, not retried in a loop, not marked processed.
    source.redeliver(mail("m1", "ΘΕΜΑΤΑ", BODY), "m1-again");
    let r = watcher.poll_once().await.unwrap();
    assert_eq!((r.fetched, r.processed, r.failed, r.retrying), (0, 0, 0, 0));
    assert_eq!(r.already_seen, 2, "{r:?}");
    assert!(!source.fetches().contains(&"m1-again".to_string()));
    assert_eq!(source.marks().len(), 1);
}

#[tokio::test]
async fn a_parsed_message_queues_its_jobs_then_is_marked() {
    let (_dir, repo) = repo();
    let source = FakeSource::with(vec![mail("m1", "ΘΕΜΑΤΑ", BODY)]);
    let watcher = EmailWatcher::with_source(test_config(), repo.clone(), source.clone());

    let r = watcher.poll_once().await.unwrap();
    assert_eq!(r.processed, 1);
    assert_eq!(source.marks(), vec![("m1".to_string(), MailOutcome::Processed)]);

    let mut jobs = repo.get_all_jobs().unwrap();
    jobs.sort_by_key(|j| j.id);
    let slugs: Vec<&str> = jobs.iter().map(|j| j.slug.as_str()).collect();
    assert_eq!(slugs, vec!["1_PAPADAKI_PARELASIIRAKLEIO", "2_PAPADAKI_KAFSONAS"]);
    assert_eq!(jobs[0].status, JobStatus::Pending);
    assert_eq!(jobs[1].status, JobStatus::ManualDownload);
    assert_eq!(jobs[1].extraction_method.as_deref(), Some("locker"));
    assert_eq!(jobs[0].email_message_id.as_deref(), Some("<m1@example.gr>"));
    assert_eq!(jobs[0].email_source.as_deref(), Some("a.papadaki@example.gr"));
    assert_eq!(jobs[0].priority, 5, "journalist default priority");

    let row = repo.get_processed_mail("<m1@example.gr>").unwrap().unwrap();
    assert_eq!(row.outcome, "JOBS");
    let recorded: serde_json::Value = serde_json::from_str(&row.jobs_json).unwrap();
    assert_eq!(recorded.as_array().unwrap().len(), 2);
    assert_eq!(recorded[0]["result"]["outcome"], "created");
}

/// P11.15a: a mailed share of one file the vendor serves directly (here
/// Dropbox) goes to the pipeline like any link, still marked a locker; a
/// WeTransfer link and a shared folder wait for MCR as before.
#[tokio::test]
async fn a_direct_locker_share_is_queued_for_the_pipeline_and_the_others_wait_for_mcr() {
    let (_dir, repo) = repo();
    let body = "1. ΚΑΥΣΩΝΑΣ\nhttps://www.dropbox.com/s/abc123/kafsonas.mp4?dl=0\n\n\
                2. ΠΑΡΕΛΑΣΗ\nhttps://we.tl/t-w0002\n\n\
                3. ΣΕΙΣΜΟΣ\nhttps://www.dropbox.com/sh/folder1/AAB?dl=0";
    let source = FakeSource::with(vec![mail("m1", "ΘΕΜΑΤΑ", body)]);
    let watcher = EmailWatcher::with_source(test_config(), repo.clone(), source.clone());
    assert_eq!(watcher.poll_once().await.unwrap().processed, 1);

    let mut jobs = repo.get_all_jobs().unwrap();
    jobs.sort_by_key(|j| j.id);
    let state: Vec<(JobStatus, Option<&str>)> = jobs.iter().map(|j| (j.status, j.extraction_method.as_deref())).collect();
    assert_eq!(
        state,
        vec![
            (JobStatus::Pending, Some("locker")),
            (JobStatus::ManualDownload, Some("locker")),
            (JobStatus::ManualDownload, Some("locker")),
        ],
        "{jobs:?}"
    );
    // The job keeps the link that was sent; the direct address is worked out when it runs.
    assert_eq!(jobs[0].url, "https://www.dropbox.com/s/abc123/kafsonas.mp4?dl=0");
}

/// E-07: the same message seen again must not queue again — even when URL
/// dedup would let it through because the first job is no longer active.
#[tokio::test]
async fn a_redelivered_message_is_not_queued_twice() {
    let (_dir, repo) = repo();
    let first = mail("m1", "ΘΕΜΑΤΑ", BODY);
    let source = FakeSource::with(vec![first.clone()]);
    let watcher = EmailWatcher::with_source(test_config(), repo.clone(), source.clone());
    watcher.poll_once().await.unwrap();
    assert_eq!(repo.get_all_jobs().unwrap().len(), 2);

    // MCR cancels the video job, then the mail shows up unread again.
    let video = repo.get_all_jobs().unwrap().into_iter().find(|j| j.status == JobStatus::Pending).unwrap();
    repo.update_job_status(video.id, JobStatus::Cancelled, None, None, None).unwrap();
    source.redeliver(first, "m1-again");

    let r = watcher.poll_once().await.unwrap();
    assert_eq!(r.processed, 0);
    assert_eq!(repo.get_all_jobs().unwrap().len(), 2, "re-delivery queued the mail again");
    // Recognised from the listing alone: not even fetched.
    assert!(!source.fetches().contains(&"m1-again".to_string()), "{:?}", source.fetches());
}

#[tokio::test]
async fn an_urgent_subject_raises_priority_above_the_journalist_default() {
    let (_dir, repo) = repo();
    let source = FakeSource::with(vec![mail("m1", "ΕΚΤΑΚΤΟ: σεισμός", "https://youtu.be/w0003")]);
    let watcher = EmailWatcher::with_source(test_config(), repo.clone(), source.clone());
    watcher.poll_once().await.unwrap();
    let jobs = repo.get_all_jobs().unwrap();
    assert_eq!(jobs.len(), 1);
    assert_eq!(jobs[0].priority, 5 + URGENT_PRIORITY_BOOST);
}

#[tokio::test]
async fn a_message_with_no_links_is_still_marked_processed() {
    let (_dir, repo) = repo();
    let source = FakeSource::with(vec![mail("m1", "Καλημέρα", "Θα στείλω τα λινκ αργότερα.")]);
    let watcher = EmailWatcher::with_source(test_config(), repo.clone(), source.clone());
    watcher.poll_once().await.unwrap();
    assert!(repo.get_all_jobs().unwrap().is_empty());
    assert_eq!(source.marks(), vec![("m1".to_string(), MailOutcome::Processed)]);
    assert_eq!(repo.get_processed_mail("<m1@example.gr>").unwrap().unwrap().outcome, "NO_LINKS");
}
fn mail_with_video(id: &str) -> InboundMail {
    let mut m = mail(id, "Βίντεο από το λιμάνι", "");
    m.attachments = vec![AttachmentMeta {
        id: "att/1+x=".into(), // Graph ids carry '/', '+' and '='
        name: "limani_kataplous.MP4".into(),
        content_type: "video/mp4".into(),
        size: 11,
    }];
    m
}

#[tokio::test]
async fn an_attached_video_is_saved_and_its_job_released_to_the_workers() {
    let (dir, repo) = repo();
    let source = FakeSource::with(vec![mail_with_video("m1")]);
    let watcher = EmailWatcher::with_source(test_config(), repo.clone(), source.clone())
        .with_attachments_dir(dir.path().join("attachments"));
    watcher.poll_once().await.unwrap();

    let jobs = repo.get_all_jobs().unwrap();
    assert_eq!(jobs.len(), 1);
    let job = &jobs[0];
    assert_eq!(job.status, JobStatus::Pending, "a saved attachment must be leasable");
    assert_eq!(job.extraction_method.as_deref(), Some("attachment"));
    assert_eq!(job.url, "attachment://m1@example.gr/att/1+x=");
    assert_eq!(job.slug, "1_PAPADAKI_LIMANIKATAPLOUS");
    let saved = PathBuf::from(job.source_path.clone().expect("source_path recorded"));
    assert_eq!(saved, dir.path().join("attachments").join(job.id.to_string()).join("source.mp4"));
    assert_eq!(std::fs::read_to_string(&saved).unwrap(), "video att/1+x=");
    assert_eq!(source.marks(), vec![("m1".to_string(), MailOutcome::Processed)]);

    let row = repo.get_processed_mail("<m1@example.gr>").unwrap().unwrap();
    assert!(row.jobs_json.contains("\"status\":\"PENDING\""), "{}", row.jobs_json);
}

#[tokio::test]
async fn a_failed_attachment_download_leaves_the_job_for_mcr_and_the_mail_processed() {
    let (dir, repo) = repo();
    let source = FakeSource::with(vec![mail_with_video("m1")]);
    source.fail_downloads.store(true, std::sync::atomic::Ordering::SeqCst);
    let watcher = EmailWatcher::with_source(test_config(), repo.clone(), source.clone())
        .with_attachments_dir(dir.path().join("attachments"));
    watcher.poll_once().await.unwrap();

    let jobs = repo.get_all_jobs().unwrap();
    assert_eq!(jobs.len(), 1);
    assert_eq!(jobs[0].status, JobStatus::ManualDownload);
    assert!(jobs[0].source_path.is_none());
    let events = repo.get_job_events(jobs[0].id, 10).unwrap();
    assert!(events.iter().any(|e| e.message.contains("Could not save the attachment")), "{events:?}");
    // The job exists, so retrying the mail would only duplicate it.
    assert_eq!(source.marks(), vec![("m1".to_string(), MailOutcome::Processed)]);
}
// ---------------------------------------------------------------------------
// Read-only mailbox (plan P4.8): the station's Graph app has Mail.Read only.
// ---------------------------------------------------------------------------

fn numbered(n: usize) -> InboundMail {
    mail(&format!("r{n}"), "ΘΕΜΑ", &format!("1. ΤΕΣΤ\nhttps://www.youtube.com/watch?v=ro{n:04}"))
}

/// The P4.2 fetch asked for `isRead eq false`, oldest first, a page at a
/// time. With Mail.Read nothing is ever marked read, so once a page of
/// processed-but-unread mail piled up, every poll saw only that page and new
/// mail was never ingested.
#[tokio::test]
async fn processed_mail_that_stays_unread_does_not_stall_new_mail() {
    let (_dir, repo) = repo();
    let source = FakeSource::with((0..60).map(numbered).collect());
    let watcher = EmailWatcher::with_source(test_config(), repo.clone(), source.clone());

    let mut processed = 0;
    for _ in 0..4 {
        processed += watcher.poll_once().await.unwrap().processed;
    }
    assert_eq!(processed, 60);
    assert_eq!(repo.get_all_jobs().unwrap().len(), 60);

    // Nothing was marked on the server, and a new mail still gets through.
    source.arrive(numbered(60));
    let r = watcher.poll_once().await.unwrap();
    assert_eq!((r.fetched, r.processed), (1, 1), "{r:?}");
    assert_eq!(repo.get_all_jobs().unwrap().len(), 61);

    // A poll lists from just before the checkpoint, not from the beginning.
    let last_since = *source.listings.lock().unwrap().last().unwrap();
    assert!(last_since > Utc::now() - Duration::minutes(75), "listing restarted from {last_since}");
    // Each mail was fetched once in all of that.
    assert_eq!(source.fetches().len(), 61);
}

#[tokio::test]
async fn a_restart_with_the_checkpoint_lost_queues_nothing_twice() {
    let (dir, repo) = repo();
    let source = FakeSource::with((0..5).map(numbered).collect());
    let watcher = EmailWatcher::with_source(test_config(), repo.clone(), source.clone());
    watcher.poll_once().await.unwrap();
    assert_eq!(repo.get_all_jobs().unwrap().len(), 5);

    let conn = rusqlite::Connection::open(dir.path().join("omni.db")).unwrap();
    conn.execute_batch("DELETE FROM mail_checkpoints;").unwrap();
    let watcher = EmailWatcher::with_source(test_config(), repo.clone(), source.clone());
    let r = watcher.poll_once().await.unwrap();
    assert_eq!((r.already_seen, r.fetched), (5, 0), "{r:?}");
    assert_eq!(repo.get_all_jobs().unwrap().len(), 5);
}

#[tokio::test]
async fn the_first_poll_looks_back_a_day_and_no_further() {
    let (_dir, repo) = repo();
    let source = FakeSource::with(vec![]);
    source.arrive_at(numbered(1), Utc::now() - FIRST_RUN_LOOKBACK - Duration::hours(6));
    source.arrive_at(numbered(2), Utc::now() - Duration::hours(2));
    let watcher = EmailWatcher::with_source(test_config(), repo.clone(), source.clone());

    let r = watcher.poll_once().await.unwrap();
    assert_eq!((r.listed, r.processed), (1, 1), "{r:?}");
    assert!(repo.get_processed_mail("<r1@example.gr>").unwrap().is_none());
    assert!(repo.get_processed_mail("<r2@example.gr>").unwrap().is_some());
}

/// A journalist's mail lands in Junk on Friday; on Monday someone moves it
/// to the Inbox. Its received time is days old; its change time is now.
#[tokio::test]
async fn a_mail_rescued_from_junk_days_later_is_ingested() {
    let (_dir, repo) = repo();
    let source = FakeSource::with(vec![numbered(1)]);
    let watcher = EmailWatcher::with_source(test_config(), repo.clone(), source.clone());
    watcher.poll_once().await.unwrap();

    let mut rescued = numbered(2);
    rescued.received_at = Some(Utc::now() - Duration::days(2));
    source.arrive(rescued);
    let r = watcher.poll_once().await.unwrap();
    assert_eq!(r.processed, 1, "{r:?}");
    assert!(repo.get_processed_mail("<r2@example.gr>").unwrap().is_some());
}

/// Someone flags a month-old mail: it shows as changed, but it is not news.
#[tokio::test]
async fn an_old_mail_that_is_only_touched_is_not_ingested() {
    let (_dir, repo) = repo();
    let source = FakeSource::with(vec![numbered(1)]);
    let watcher = EmailWatcher::with_source(test_config(), repo.clone(), source.clone());
    watcher.poll_once().await.unwrap();

    let mut old = numbered(2);
    old.received_at = Some(Utc::now() - Duration::days(30));
    source.arrive(old);
    let r = watcher.poll_once().await.unwrap();
    assert_eq!((r.too_old, r.fetched), (1, 0), "{r:?}");
    assert_eq!(repo.get_all_jobs().unwrap().len(), 1);
}

#[tokio::test]
async fn a_mail_still_being_retried_holds_the_checkpoint_but_not_the_mail_after_it() {
    let (_dir, repo) = repo();
    let source = FakeSource::with(vec![numbered(1), numbered(2)]);
    source.fail_fetch.lock().unwrap().insert("r1".into());
    let watcher = EmailWatcher::with_source(test_config(), repo.clone(), source.clone());
    let key = source.checkpoint_key();

    let r = watcher.poll_once().await.unwrap();
    assert_eq!((r.retrying, r.processed), (1, 1), "{r:?}");
    assert_eq!(repo.get_mail_checkpoint(&key).unwrap(), None, "the checkpoint passed a mail still being retried");

    for _ in 1..MAX_PROCESS_ATTEMPTS {
        watcher.poll_once().await.unwrap();
    }
    assert_eq!(repo.get_processed_mail("<r1@example.gr>").unwrap().unwrap().outcome, "FAILED");
    let r2_changed = source.inbox.lock().unwrap()[1].modified_at;
    assert_eq!(repo.get_mail_checkpoint(&key).unwrap(), Some(r2_changed));
    // r2 was processed once, on the first poll, and only fetched then.
    assert_eq!(source.fetches().iter().filter(|id| *id == "r2").count(), 1);
    assert_eq!(repo.get_all_jobs().unwrap().len(), 1);
}

#[tokio::test]
async fn a_mail_deleted_between_listing_and_fetch_is_skipped_not_retried() {
    let (_dir, repo) = repo();
    let source = FakeSource::with(vec![numbered(1)]);
    source.vanished.lock().unwrap().insert("r1".into());
    let watcher = EmailWatcher::with_source(test_config(), repo.clone(), source.clone());
    let r = watcher.poll_once().await.unwrap();
    assert_eq!((r.retrying, r.failed, r.processed), (0, 0, 0), "{r:?}");
    assert!(repo.get_mail_checkpoint(&source.checkpoint_key()).unwrap().is_some());
}

/// Plan P4.18: the group is a label on the job, and only a label.
#[tokio::test]
async fn a_queued_job_carries_its_group_label_and_the_same_slug() {
    let (_dir, repo) = repo();
    repo.save_group(&omni_core::taxonomy::Group {
        code: "MORNING".into(),
        name: "Πρωινή εκπομπή".into(),
        kind: "show".into(),
        keywords: vec!["ΠΡΩΙΝΗ".into()],
        description: String::new(),
    })
    .unwrap();
    let source = FakeSource::with(vec![mail("m1", "Για την πρωινή", BODY)]);
    let watcher = EmailWatcher::with_source(test_config(), repo.clone(), source.clone());
    watcher.poll_once().await.unwrap();

    let mut jobs = repo.get_all_jobs().unwrap();
    jobs.sort_by_key(|j| j.id);
    assert!(jobs.iter().all(|j| j.group_code.as_deref() == Some("MORNING")), "{jobs:?}");
    assert_eq!(jobs[0].slug, "1_PAPADAKI_PARELASIIRAKLEIO", "the group must not change the slug");
}


// ---------------------------------------------------------------------------
// Reprocess on request (plan P4.25)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn a_mail_asked_for_again_is_fetched_and_parsed_as_new_adding_only_what_is_missing() {
    let (_dir, repo) = repo();
    let source = FakeSource::with(vec![mail("m1", "ΘΕΜΑ", "1. ΤΕΣΤ\nκαμία σύνδεση ακόμα")]);
    let watcher = EmailWatcher::with_source(test_config(), repo.clone(), source.clone());
    watcher.poll_once().await.unwrap();
    assert_eq!(repo.get_processed_mail("<m1@example.gr>").unwrap().unwrap().outcome, "NO_LINKS");

    // Polls without a request never read it again.
    assert_eq!(watcher.poll_once().await.unwrap().fetched, 0);

    // The mail as the mailbox now serves it (think: a parser that has since
    // learned to read it) has a link.
    source.inbox.lock().unwrap()[0].mail.body_text = "1. ΤΕΣΤ\nhttps://youtu.be/rp0001".into();
    repo.request_mail_reprocess("<m1@example.gr>", "it@station.test").unwrap();
    let r = watcher.poll_once().await.unwrap();
    assert_eq!(r.reprocessed, 1, "{r:?}");
    assert_eq!(repo.get_processed_mail("<m1@example.gr>").unwrap().unwrap().outcome, "JOBS");
    assert_eq!(repo.get_all_jobs().unwrap().len(), 1);
    assert!(repo.pending_mail_reprocess().unwrap().is_empty(), "the request was not cleared");

    // Asked again: the job exists, so nothing is added.
    repo.request_mail_reprocess("<m1@example.gr>", "it@station.test").unwrap();
    assert_eq!(watcher.poll_once().await.unwrap().reprocessed, 1);
    assert_eq!(repo.get_all_jobs().unwrap().len(), 1, "a reprocess duplicated a job");
}

#[tokio::test]
async fn a_reprocess_of_a_mail_that_left_the_mailbox_is_dropped_and_logged() {
    let (_dir, repo) = repo();
    let source = FakeSource::with(vec![mail("m1", "ΘΕΜΑ", BODY)]);
    let watcher = EmailWatcher::with_source(test_config(), repo.clone(), source.clone());
    watcher.poll_once().await.unwrap();
    source.vanished.lock().unwrap().insert("m1".into());
    repo.request_mail_reprocess("<m1@example.gr>", "it@station.test").unwrap();
    assert_eq!(watcher.poll_once().await.unwrap().reprocessed, 0);
    assert!(repo.pending_mail_reprocess().unwrap().is_empty());
    assert_eq!(repo.get_processed_mail("<m1@example.gr>").unwrap().unwrap().outcome, "JOBS", "the old record was lost");
    assert!(repo.request_mail_reprocess("<nope@example.gr>", "x").is_err());
}

#[tokio::test]
async fn a_suggested_recipient_reaches_the_job_notes_by_name() {
    let (_dir, repo) = repo();
    let mut m = mail("m1", "VIRAL ΓΙΑ ΕΥΗ", "https://www.facebook.com/reel/sg0001");
    m.from_address = "someone@example.org".into();
    let source = FakeSource::with(vec![m]);
    let watcher = EmailWatcher::with_source(test_config(), repo.clone(), source.clone());
    watcher.poll_once().await.unwrap();
    let job = repo.get_all_jobs().unwrap().pop().unwrap();
    assert!(job.notes.as_deref().unwrap_or("").contains("JOURNALIST_SUGGESTED: ΕΥΗ"), "{:?}", job.notes);
    assert_eq!(job.slug, "1_MCR_VIRAL", "the recipient's name leaked into the slug");
}

/// Plan P7.6: what a handled mail said stays with it, for the MCR mail view.
#[tokio::test]
async fn a_handled_mail_keeps_its_text_headers_attachments_and_the_parsers_decision() {
    let (_dir, repo) = repo();
    let mut m = mail("m1", "ΘΕΜΑΤΑ", BODY);
    m.from_name = "Άννα Παπαδάκη".into();
    m.to = vec!["ingest@example.gr".into()];
    m.cc = vec!["master@example.gr".into()];
    m.received_at = Some(Utc::now() - Duration::minutes(5));
    m.attachments = vec![AttachmentMeta { id: "2".into(), name: "plano.mp4".into(), content_type: "video/mp4".into(), size: 1024 }];
    let source = FakeSource::with(vec![m]);
    let watcher = EmailWatcher::with_source(test_config(), repo.clone(), source.clone());
    watcher.poll_once().await.unwrap();

    let row = repo.get_processed_mail("<m1@example.gr>").unwrap().unwrap();
    assert_eq!(row.body_text.as_deref(), Some(BODY));
    assert_eq!(row.from_name.as_deref(), Some("Άννα Παπαδάκη"));
    assert_eq!((row.to.len(), row.cc.len()), (1, 1));
    assert!(row.received_at.is_some());
    assert!(row.attachments_json.as_deref().unwrap_or("").contains("plano.mp4"));

    let parse: omni_email::mail_view::MailParseSummary = serde_json::from_str(row.parse_json.as_deref().unwrap()).unwrap();
    assert_eq!(parse.journalist, "PAPADAKI");
    assert_eq!(parse.how, omni_email::parser::Resolution::Sender);
    let sections: Vec<&str> = parse.sections.iter().map(|s| s.index_str.as_str()).collect();
    assert_eq!(sections, vec!["1", "2", "3"], "two numbered sections and the attachment's");
    assert_eq!(parse.sections[0].keyword.as_deref(), Some("PARELASIIRAKLEIO"));
}

/// A mail given up on keeps at least when it arrived.
#[tokio::test]
async fn a_mail_given_up_on_keeps_when_it_arrived() {
    let (dir, repo) = repo();
    break_queue(&dir);
    let mut m = mail("m1", "ΘΕΜΑΤΑ", BODY);
    m.received_at = Some(Utc::now() - Duration::minutes(5));
    let source = FakeSource::with(vec![m]);
    let watcher = EmailWatcher::with_source(test_config(), repo.clone(), source.clone());
    for _ in 0..MAX_PROCESS_ATTEMPTS {
        watcher.poll_once().await.unwrap();
    }
    let row = repo.get_processed_mail("<m1@example.gr>").unwrap().unwrap();
    assert_eq!(row.outcome, "FAILED");
    assert!(row.received_at.is_some());
    assert!(row.body_text.is_none(), "a mail that was never read has no text to show");
}

/// Plan P7.9: a saved mail replayed through the watcher's own path queues
/// what the mailbox would have, attachments saved from the file.
#[tokio::test]
async fn a_saved_mail_is_queued_like_one_from_the_mailbox_and_only_once() {
    use omni_email::eml::EmlSource;
    use omni_email::watcher::Ingested;

    let (dir, repo) = repo();
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/11_attachment_only.eml");
    let raw = std::fs::read(&path).unwrap();
    let source = Arc::new(EmlSource::new([("saved.eml".to_string(), raw)]));
    let watcher = EmailWatcher::with_source(test_config(), repo.clone(), source.clone())
        .with_attachments_dir(dir.path().join("attachments"));

    let mail = source.fetch_mail("saved.eml").await.unwrap();
    assert_eq!(watcher.ingest(&mail).await.unwrap(), Ingested::Processed);

    let jobs = repo.get_all_jobs().unwrap();
    assert_eq!(jobs.len(), 2, "two video attachments");
    for j in &jobs {
        assert_eq!(j.status, JobStatus::Pending, "{} waits for a worker with its file saved", j.slug);
        let saved = PathBuf::from(j.source_path.as_deref().unwrap());
        assert!(saved.starts_with(dir.path().join("attachments")) && saved.exists(), "{saved:?}");
    }
    let row = repo.get_processed_mail("<fixture-11@example.gr>").unwrap().unwrap();
    assert!(row.attachments_json.unwrap().contains("limani_kataplous.mp4"));

    assert_eq!(watcher.ingest(&mail).await.unwrap(), Ingested::AlreadyHandled);
    assert_eq!(repo.get_all_jobs().unwrap().len(), 2);
}

/// P15.1: a transfer service's notice about a file we sent queues nothing and
/// is recorded as a mail without links; a delivery to us queues its share link
/// for MCR, never for a worker, under the default switches.
#[tokio::test]
async fn a_transfer_notice_queues_nothing_and_a_delivery_waits_for_mcr() {
    use omni_email::eml::EmlSource;
    use omni_email::watcher::Ingested;

    let fixture = |name: &str| std::fs::read(Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures").join(name)).unwrap();
    let (_dir, repo) = repo();
    let source = Arc::new(EmlSource::new([
        ("own.eml".to_string(), fixture("32_transfernow_own_file_sent.eml")),
        ("delivery.eml".to_string(), fixture("34_swisstransfer_delivery.eml")),
    ]));
    let watcher = EmailWatcher::with_source(test_config(), repo.clone(), source.clone());

    let own = source.fetch_mail("own.eml").await.unwrap();
    assert_eq!(watcher.ingest(&own).await.unwrap(), Ingested::Processed);
    assert!(repo.get_all_jobs().unwrap().is_empty(), "a notice about our own file queues nothing");
    let row = repo.get_processed_mail("<fixture-32@example.gr>").unwrap().unwrap();
    assert_eq!(row.outcome, "NO_LINKS");
    assert!(row.parse_json.unwrap().contains("LOCKER_NOTICE"));

    let delivery = source.fetch_mail("delivery.eml").await.unwrap();
    assert_eq!(watcher.ingest(&delivery).await.unwrap(), Ingested::Processed);
    let jobs = repo.get_all_jobs().unwrap();
    assert_eq!(jobs.len(), 1, "only the share link: {:?}", jobs.iter().map(|j| &j.url).collect::<Vec<_>>());
    assert!(jobs[0].url.starts_with("https://www.swisstransfer.com/d/"));
    assert_eq!(jobs[0].status, JobStatus::ManualDownload, "a SwissTransfer page waits for MCR");
    assert_eq!(jobs[0].extraction_method.as_deref(), Some("locker"));
}

/// P15.2: an outsider's link to an unknown site is not fetched; a colleague's
/// (an address on the roster's domain) still is.
#[tokio::test]
async fn an_outsiders_unknown_site_is_held_and_a_colleagues_is_tried() {
    use omni_email::eml::EmlSource;
    use omni_email::watcher::Ingested;

    let fixture = |name: &str| std::fs::read(Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures").join(name)).unwrap();
    let (_dir, repo) = repo();
    let source = Arc::new(EmlSource::new([
        ("outsider.eml".to_string(), fixture("41_outsider_press_office_unknown_site.eml")),
        ("staff.eml".to_string(), fixture("42_staff_not_on_roster_unknown_site.eml")),
    ]));
    let watcher = EmailWatcher::with_source(test_config(), repo.clone(), source.clone());

    let outsider = source.fetch_mail("outsider.eml").await.unwrap();
    assert_eq!(watcher.ingest(&outsider).await.unwrap(), Ingested::Processed);
    assert!(repo.get_all_jobs().unwrap().is_empty(), "an outsider's unknown site is not fetched");
    let row = repo.get_processed_mail("<fixture-41@example.gr>").unwrap().unwrap();
    assert_eq!(row.outcome, "NO_LINKS");
    assert!(row.parse_json.unwrap().contains("OUTSIDER_UNKNOWN_SITES"));

    let staff = source.fetch_mail("staff.eml").await.unwrap();
    assert_eq!(watcher.ingest(&staff).await.unwrap(), Ingested::Processed);
    let jobs = repo.get_all_jobs().unwrap();
    assert_eq!(jobs.len(), 1);
    assert_eq!(jobs[0].status, JobStatus::Pending, "a colleague's unknown site is tried, as before");
}

/// P15.1 must not change a Dropbox share on `dl.dropbox.com`: as before, it is
/// a direct share a worker fetches.
#[tokio::test]
async fn a_dl_dropbox_share_is_still_a_direct_locker_job() {
    let (_dir, repo) = repo();
    let source = FakeSource::with(vec![mail("m1", "ΘΕΜΑΤΑ", "1. ΚΑΥΣΩΝΑΣ\nhttps://dl.dropbox.com/s/abc123/kafsonas.mp4")]);
    let watcher = EmailWatcher::with_source(test_config(), repo.clone(), source.clone());
    assert_eq!(watcher.poll_once().await.unwrap().processed, 1);
    let jobs = repo.get_all_jobs().unwrap();
    assert_eq!(jobs.len(), 1);
    assert_eq!((jobs[0].status, jobs[0].extraction_method.as_deref()), (JobStatus::Pending, Some("locker")));
}

/// P11.15b: the `locker` switches decide which locker links a worker takes:
/// with `direct_shares` off a share waits for MCR; with `browser_capture` on a
/// WeTransfer page is queued for the browser; a folder always waits.
#[tokio::test]
async fn the_locker_switches_decide_what_a_worker_takes() {
    let body = "1. ΚΑΥΣΩΝΑΣ\nhttps://www.dropbox.com/s/abc123/kafsonas.mp4?dl=0\n\n\
                2. ΠΑΡΕΛΑΣΗ\nhttps://we.tl/t-w0002\n\n\
                3. ΣΕΙΣΜΟΣ\nhttps://www.dropbox.com/sh/folder1/AAB?dl=0";
    for (direct_shares, browser_capture, want) in [
        (false, false, [JobStatus::ManualDownload, JobStatus::ManualDownload, JobStatus::ManualDownload]),
        (true, true, [JobStatus::Pending, JobStatus::Pending, JobStatus::ManualDownload]),
        (false, true, [JobStatus::ManualDownload, JobStatus::Pending, JobStatus::ManualDownload]),
    ] {
        let (_dir, repo) = repo();
        let mut config = test_config();
        config.locker.direct_shares = direct_shares;
        config.locker.browser_capture = browser_capture;
        let source = FakeSource::with(vec![mail("m1", "ΘΕΜΑΤΑ", body)]);
        let watcher = EmailWatcher::with_source(config, repo.clone(), source.clone());
        assert_eq!(watcher.poll_once().await.unwrap().processed, 1);
        let mut jobs = repo.get_all_jobs().unwrap();
        jobs.sort_by_key(|j| j.id);
        let got: Vec<JobStatus> = jobs.iter().map(|j| j.status).collect();
        assert_eq!(got, want.to_vec(), "direct_shares {direct_shares}, browser_capture {browser_capture}");
        assert!(jobs.iter().all(|j| j.extraction_method.as_deref() == Some("locker")));
    }
}

// ---------------------------------------------------------------------------
// P17.3: a mail that makes the daemon panic fails that mail, not the poll.
// ---------------------------------------------------------------------------

/// A poison mail: every fetch of it panics. Each poll still ends `Ok`, the
/// healthy mail beside it is processed, and after MAX_PROCESS_ATTEMPTS the
/// poison one is recorded FAILED (it shows in the Email tab) instead of ending
/// every poll for ever. A later poll is not tripped by a poisoned lock.
#[tokio::test]
async fn a_mail_that_panics_is_counted_and_given_up_while_the_others_go_on() {
    let (_dir, repo) = repo();
    let source = FakeSource::with(vec![mail("p1", "ΘΕΜΑ", BODY), numbered(1)]);
    source.panic_fetch.lock().unwrap().insert("p1".into());
    let watcher = EmailWatcher::with_source(test_config(), repo.clone(), source.clone());

    let first = watcher.poll_once().await.expect("the panic left the poll");
    assert_eq!((first.processed, first.retrying), (1, 1), "{first:?}");
    assert!(repo.get_processed_mail("<r1@example.gr>").unwrap().is_some(), "the healthy mail was not processed");
    for attempt in 2..MAX_PROCESS_ATTEMPTS {
        let r = watcher.poll_once().await.expect("the panic left the poll");
        assert_eq!(r.retrying, 1, "attempt {attempt}: {r:?}");
    }
    let last = watcher.poll_once().await.expect("the panic left the poll");
    assert_eq!(last.failed, 1, "{last:?}");
    assert_eq!(repo.get_processed_mail("<p1@example.gr>").unwrap().unwrap().outcome, "FAILED");
    assert!(source.marks().contains(&("p1".to_string(), MailOutcome::Failed)), "{:?}", source.marks());

    // Settled: not fetched again, and the next poll works.
    let fetches = source.fetches().len();
    let after = watcher.poll_once().await.expect("a later poll failed");
    assert_eq!((after.fetched, after.failed, after.retrying), (0, 0, 0), "{after:?}");
    assert_eq!(source.fetches().len(), fetches);
}

/// A panic inside `process_mail` (here the attachment download) is an ordinary
/// failure of that mail: the poll ends `Ok`, the attempt is counted, the mail
/// beside it is processed, and after MAX_PROCESS_ATTEMPTS it is recorded FAILED.
#[tokio::test]
async fn a_panic_while_reading_a_mail_fails_that_mail_only() {
    let (dir, repo) = repo();
    let source = FakeSource::with(vec![mail_with_video("v1"), numbered(2)]);
    source.panic_downloads.store(true, std::sync::atomic::Ordering::SeqCst);
    let watcher = EmailWatcher::with_source(test_config(), repo.clone(), source.clone())
        .with_attachments_dir(dir.path().join("attachments"));

    let first = watcher.poll_once().await.expect("the panic left the poll");
    assert_eq!((first.fetched, first.processed, first.retrying), (2, 1, 1), "{first:?}");
    assert!(repo.get_processed_mail("<v1@example.gr>").unwrap().is_none(), "recorded as handled after a panic");
    assert!(repo.get_processed_mail("<r2@example.gr>").unwrap().is_some(), "the healthy mail was not processed");

    for attempt in 2..MAX_PROCESS_ATTEMPTS {
        let r = watcher.poll_once().await.expect("the panic left the poll");
        assert_eq!(r.retrying, 1, "attempt {attempt}: {r:?}");
    }
    let last = watcher.poll_once().await.expect("the panic left the poll");
    assert_eq!(last.failed, 1, "{last:?}");
    assert_eq!(repo.get_processed_mail("<v1@example.gr>").unwrap().unwrap().outcome, "FAILED");
    let after = watcher.poll_once().await.expect("a later poll failed");
    assert_eq!((after.fetched, after.failed, after.retrying), (0, 0, 0), "{after:?}");
}

/// A re-read an operator asked for (P4.25) whose fetch panics is counted like
/// a failed fetch: the old record stays, and after MAX_PROCESS_ATTEMPTS the
/// request is dropped.
#[tokio::test]
async fn a_reread_that_panics_keeps_the_old_record_and_is_dropped_after_its_attempts() {
    let (_dir, repo) = repo();
    let source = FakeSource::with(vec![mail("m1", "ΘΕΜΑ", BODY)]);
    let watcher = EmailWatcher::with_source(test_config(), repo.clone(), source.clone());
    watcher.poll_once().await.unwrap();
    source.panic_fetch.lock().unwrap().insert("m1".into());
    repo.request_mail_reprocess("<m1@example.gr>", "it@station.test").unwrap();
    for attempt in 1..=MAX_PROCESS_ATTEMPTS {
        let r = watcher.poll_once().await.expect("the panic left the poll");
        assert_eq!(r.reprocessed, 0, "attempt {attempt}");
    }
    assert!(repo.pending_mail_reprocess().unwrap().is_empty(), "the request was not dropped");
    assert_eq!(repo.get_processed_mail("<m1@example.gr>").unwrap().unwrap().outcome, "JOBS", "the old record was lost");
}

// ---------------------------------------------------------------------------
// P17.7: a mail that is read again does not duplicate its jobs.
// ---------------------------------------------------------------------------

/// A locker link a worker does not take (MANUAL_DOWNLOAD under the default
/// switches) and a video attachment.
fn mail_with_locker_and_video(id: &str) -> InboundMail {
    let mut m = mail_with_video(id);
    m.body_text = "1. ΚΑΥΣΩΝΑΣ\nhttps://we.tl/t-p177w001".into();
    m
}

/// The record step fails: what a crash between queueing and recording leaves.
fn break_mail_record(dir: &tempfile::TempDir) {
    let conn = rusqlite::Connection::open(dir.path().join("omni.db")).unwrap();
    conn.execute_batch(
        "CREATE TRIGGER p177_no_record BEFORE INSERT ON processed_mail BEGIN SELECT RAISE(ABORT, 'disk I/O error'); END;",
    )
    .unwrap();
}

fn mend_mail_record(dir: &tempfile::TempDir) {
    let conn = rusqlite::Connection::open(dir.path().join("omni.db")).unwrap();
    conn.execute_batch("DROP TRIGGER p177_no_record;").unwrap();
}

fn jobs_sorted(repo: &Repository) -> Vec<omni_core::models::Job> {
    let mut jobs = repo.get_all_jobs().unwrap();
    jobs.sort_by_key(|j| j.id);
    jobs
}

/// The job ids a mail's record lists.
fn recorded_ids(repo: &Repository, key: &str) -> Vec<i64> {
    let row = repo.get_processed_mail(key).unwrap().expect("the mail is recorded");
    let list: Vec<serde_json::Value> = serde_json::from_str(&row.jobs_json).unwrap();
    list.iter().map(|q| q["result"]["id"].as_i64().or(q["result"]["existing_id"].as_i64()).unwrap()).collect()
}

/// Test 1: the jobs were queued, then recording the mail failed. The next
/// reading finds them: no second job for the locker link or the attachment.
#[tokio::test]
async fn a_mail_read_again_after_its_record_failed_queues_nothing_twice() {
    let (dir, repo) = repo();
    let source = FakeSource::with(vec![mail_with_locker_and_video("m1")]);
    let watcher = EmailWatcher::with_source(test_config(), repo.clone(), source.clone())
        .with_attachments_dir(dir.path().join("attachments"));

    break_mail_record(&dir);
    let first = watcher.poll_once().await.unwrap();
    assert_eq!(first.retrying, 1, "{first:?}");
    assert!(repo.get_processed_mail("<m1@example.gr>").unwrap().is_none());
    let before = jobs_sorted(&repo);
    assert_eq!(before.len(), 2);

    mend_mail_record(&dir);
    let second = watcher.poll_once().await.unwrap();
    assert_eq!(second.processed, 1, "{second:?}");

    let jobs = jobs_sorted(&repo);
    assert_eq!(jobs.len(), 2, "a second reading queued again: {:?}", jobs.iter().map(|j| (&j.url, j.status)).collect::<Vec<_>>());
    let locker = jobs.iter().find(|j| j.extraction_method.as_deref() == Some("locker")).unwrap();
    let video = jobs.iter().find(|j| j.extraction_method.as_deref() == Some("attachment")).unwrap();
    assert_eq!((locker.status, locker.updated_at), (JobStatus::ManualDownload, before[0].updated_at), "the locker job was touched");
    assert_eq!(video.status, JobStatus::Pending);
    assert!(PathBuf::from(video.source_path.as_deref().unwrap()).exists());
    assert_eq!(source.downloads.load(std::sync::atomic::Ordering::SeqCst), 1, "a job with its file was downloaded again");

    let mut ids = recorded_ids(&repo, "<m1@example.gr>");
    ids.sort_unstable();
    assert_eq!(ids, vec![jobs[0].id, jobs[1].id]);
    let row = repo.get_processed_mail("<m1@example.gr>").unwrap().unwrap();
    let list: Vec<serde_json::Value> = serde_json::from_str(&row.jobs_json).unwrap();
    let statuses: Vec<&str> = list.iter().map(|q| q["status"].as_str().unwrap()).collect();
    assert!(statuses.contains(&"MANUAL_DOWNLOAD") && statuses.contains(&"PENDING"), "{statuses:?}");
}

/// Test 2: the service stopped in the middle of the attachment's download (here
/// a panic after part of the file was written). The next reading finishes that
/// job: the whole file, not the part, and the job released to the workers.
#[tokio::test]
async fn an_attachment_job_left_without_its_file_gets_it_on_the_next_reading() {
    let (dir, repo) = repo();
    let source = FakeSource::with(vec![mail_with_video("m1")]);
    source.partial_downloads.store(true, std::sync::atomic::Ordering::SeqCst);
    let watcher = EmailWatcher::with_source(test_config(), repo.clone(), source.clone())
        .with_attachments_dir(dir.path().join("attachments"));

    assert_eq!(watcher.poll_once().await.unwrap().retrying, 1);
    let jobs = jobs_sorted(&repo);
    assert_eq!((jobs.len(), jobs[0].status), (1, JobStatus::ManualDownload));
    let dest = dir.path().join("attachments").join(jobs[0].id.to_string()).join("source.mp4");
    assert_eq!(std::fs::read_to_string(&dest).unwrap(), "vid", "the fake left its part");

    source.partial_downloads.store(false, std::sync::atomic::Ordering::SeqCst);
    assert_eq!(watcher.poll_once().await.unwrap().processed, 1);
    let jobs = jobs_sorted(&repo);
    assert_eq!(jobs.len(), 1, "the attachment was queued twice");
    assert_eq!(jobs[0].status, JobStatus::Pending, "the job was left without its file");
    let saved = PathBuf::from(jobs[0].source_path.clone().expect("source_path recorded"));
    assert_eq!(saved, dest);
    assert_eq!(std::fs::read_to_string(&saved).unwrap(), "video att/1+x=", "the job got the part");
    let row = repo.get_processed_mail("<m1@example.gr>").unwrap().unwrap();
    assert!(row.jobs_json.contains("\"status\":\"PENDING\""), "{}", row.jobs_json);
}

/// Test 3: an attachment job MCR acted on between two readings (here: cancelled)
/// is reported as it is, and its file is not fetched for it. (One that already
/// has its file: test 1 counts its downloads.)
#[tokio::test]
async fn an_attachment_job_mcr_changed_is_not_downloaded_again() {
    let (dir, repo) = repo();
    let source = FakeSource::with(vec![mail_with_video("m1")]);
    source.panic_downloads.store(true, std::sync::atomic::Ordering::SeqCst);
    let watcher = EmailWatcher::with_source(test_config(), repo.clone(), source.clone())
        .with_attachments_dir(dir.path().join("attachments"));
    assert_eq!(watcher.poll_once().await.unwrap().retrying, 1);
    let id = jobs_sorted(&repo)[0].id;
    repo.update_job_status(id, JobStatus::Cancelled, None, None, None).unwrap();

    source.panic_downloads.store(false, std::sync::atomic::Ordering::SeqCst);
    assert_eq!(watcher.poll_once().await.unwrap().processed, 1);
    assert_eq!(source.downloads.load(std::sync::atomic::Ordering::SeqCst), 1, "downloaded for a cancelled job");
    let jobs = jobs_sorted(&repo);
    assert_eq!(jobs.len(), 1, "a cancelled attachment was queued again");
    assert_eq!((jobs[0].status, jobs[0].source_path.as_deref()), (JobStatus::Cancelled, None));
    let row = repo.get_processed_mail("<m1@example.gr>").unwrap().unwrap();
    assert!(row.jobs_json.contains("\"status\":\"CANCELLED\""), "{}", row.jobs_json);
}

/// Test 4: three readings that each queue and then fail. The jobs do not grow
/// from one reading to the next, and the mail given up on lists them.
#[tokio::test]
async fn a_mail_given_up_on_lists_the_jobs_it_made_and_made_them_once() {
    let (dir, repo) = repo();
    let mut m = mail_with_video("m1");
    m.body_text = "1. ΣΕΙΣΜΟΣ\nhttps://www.youtube.com/watch?v=p177g001".into();
    let source = FakeSource::with(vec![m]);
    source.panic_downloads.store(true, std::sync::atomic::Ordering::SeqCst);
    let watcher = EmailWatcher::with_source(test_config(), repo.clone(), source.clone())
        .with_attachments_dir(dir.path().join("attachments"));
    for _ in 0..MAX_PROCESS_ATTEMPTS {
        watcher.poll_once().await.unwrap();
    }
    let row = repo.get_processed_mail("<m1@example.gr>").unwrap().unwrap();
    assert_eq!(row.outcome, "FAILED");
    let jobs = jobs_sorted(&repo);
    assert_eq!(jobs.len(), 2, "the readings queued again: {:?}", jobs.iter().map(|j| (&j.url, j.status)).collect::<Vec<_>>());
    assert_eq!(recorded_ids(&repo, "<m1@example.gr>"), vec![jobs[0].id, jobs[1].id]);
}

/// Test 5a: the system's second reading of an interrupted mail names another
/// journalist (here the sender joined the roster in between; the LLM assist can
/// do the same). The mail and the link identify the job: no second one.
#[tokio::test]
async fn a_second_reading_by_the_system_under_another_journalist_makes_no_second_job() {
    let (dir, repo) = repo();
    let mut m = mail("m1", "ΘΕΜΑΤΑ", "1. ΚΑΥΣΩΝΑΣ\nhttps://we.tl/t-p177j001");
    m.from_address = "e.mavraki@example.org".into();
    let source = FakeSource::with(vec![m]);
    let watcher = EmailWatcher::with_source(test_config(), repo.clone(), source.clone());

    break_mail_record(&dir);
    assert_eq!(watcher.poll_once().await.unwrap().retrying, 1);
    let jobs = jobs_sorted(&repo);
    assert_eq!(jobs.len(), 1, "{jobs:?}");
    assert_eq!((jobs[0].journalist.as_str(), jobs[0].status), ("MCR", JobStatus::ManualDownload));

    mend_mail_record(&dir);
    repo.save_journalist("MAVRAKI", "Eleni Mavraki", &["e.mavraki@example.org".into()], 0).unwrap();
    assert_eq!(watcher.poll_once().await.unwrap().processed, 1);
    let jobs = jobs_sorted(&repo);
    let names: Vec<&str> = jobs.iter().map(|j| j.journalist.as_str()).collect();
    assert_eq!(names, vec!["MCR"], "a second job for the same link of the same mail");
    let parse = repo.get_processed_mail("<m1@example.gr>").unwrap().unwrap().parse_json.unwrap();
    assert!(parse.contains("MAVRAKI"), "the second reading did not name the new journalist: {parse}");
    assert_eq!(recorded_ids(&repo, "<m1@example.gr>"), vec![jobs[0].id]);
}

/// Test 5b: an operator's reprocess (P4.25) queues as it always did, with URL
/// dedup only: a link whose job waits for MCR (MANUAL_DOWNLOAD) gets a second job.
#[tokio::test]
async fn an_operators_reprocess_queues_as_before() {
    let (_dir, repo) = repo();
    let source = FakeSource::with(vec![mail("m1", "ΘΕΜΑΤΑ", "1. ΚΑΥΣΩΝΑΣ\nhttps://we.tl/t-p177o001")]);
    let watcher = EmailWatcher::with_source(test_config(), repo.clone(), source.clone());
    assert_eq!(watcher.poll_once().await.unwrap().processed, 1);
    let first = jobs_sorted(&repo);
    assert_eq!((first.len(), first[0].status), (1, JobStatus::ManualDownload));

    repo.request_mail_reprocess("<m1@example.gr>", "it@station.test").unwrap();
    assert_eq!(watcher.poll_once().await.unwrap().reprocessed, 1);
    let jobs = jobs_sorted(&repo);
    assert_eq!(jobs.len(), 2, "an operator's reprocess no longer queues as before: {jobs:?}");
    assert!(jobs.iter().all(|j| j.url == "https://we.tl/t-p177o001"));
}

/// Test 7: a stop asked while the first of three mails is read. That mail is
/// finished and recorded; the other two are not fetched; the checkpoint covers
/// only the first; the poll ends `Ok`.
#[tokio::test]
async fn a_stop_between_mails_finishes_the_mail_in_hand_and_takes_no_other() {
    let (_dir, repo) = repo();
    let source = FakeSource::with((1..=3).map(numbered).collect());
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    *source.stop_on_fetch.lock().unwrap() = Some(stop.clone());
    let watcher = EmailWatcher::with_source(test_config(), repo.clone(), source.clone()).with_stop(stop);

    let r = watcher.poll_once().await.expect("a stop is not a failed poll");
    assert_eq!((r.fetched, r.processed), (1, 1), "{r:?}");
    assert_eq!(source.fetches(), vec!["r1".to_string()]);
    assert!(repo.get_processed_mail("<r1@example.gr>").unwrap().is_some());
    assert!(repo.get_processed_mail("<r2@example.gr>").unwrap().is_none());
    assert_eq!(repo.get_all_jobs().unwrap().len(), 1);
    let r1_changed = source.inbox.lock().unwrap()[0].modified_at;
    assert_eq!(repo.get_mail_checkpoint(&source.checkpoint_key()).unwrap(), Some(r1_changed));
}
