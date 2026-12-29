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
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use omni_core::config::AppConfig;
use omni_core::models::JobStatus;
use omni_core::repository::Repository;
use omni_email::graph::{AttachmentTooSlow, GraphError, RetryAfter};
use omni_email::mail::{AttachmentMeta, InboundMail};
use omni_email::source::{MailGone, MailHeader, MailHealth, MailOutcome, MailSource};
use omni_email::watcher::{Backoff, EmailWatcher, FIRST_RUN_LOOKBACK, MAX_PROCESS_ATTEMPTS, URGENT_PRIORITY_BOOST};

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
    /// Fetching these ids fails with the error given (P17.8).
    fetch_errors: Mutex<HashMap<String, FetchError>>,
    /// How the next attachment downloads end, in order (P25.10); then as `download_fault` says.
    download_script: Mutex<std::collections::VecDeque<DownloadFault>>,
    /// How every download ends once the script is used up; `None`: it works.
    download_fault: Mutex<Option<DownloadFault>>,
    /// Run inside every download, before it ends: what MCR does meanwhile.
    during_download: Mutex<Option<Box<dyn Fn() + Send + Sync>>>,
    /// The mailbox does not answer a listing.
    fail_listing: std::sync::atomic::AtomicBool,
    /// The mailbox has no credentials.
    unconfigured: std::sync::atomic::AtomicBool,
}

/// How an attachment download ends (P25.10).
#[derive(Clone, Copy)]
enum DownloadFault {
    /// The connection drops in the middle of the file.
    Dropped,
    Refused(FetchError),
    /// Too large for the line: not within its long time.
    TooSlow,
    Panic,
}

/// An error a Graph fetch can end with (P17.8).
#[derive(Clone, Copy)]
enum FetchError {
    /// 429, or 503 with `Retry-After`: wait this many seconds.
    RetryAfter(u64),
    /// Any other error status.
    Status(u16),
}

impl FetchError {
    fn build(self) -> anyhow::Error {
        match self {
            FetchError::RetryAfter(s) => anyhow::Error::new(RetryAfter(std::time::Duration::from_secs(s))),
            FetchError::Status(code) => anyhow::Error::new(GraphError {
                status: reqwest::StatusCode::from_u16(code).unwrap(),
                message: "Example error message".into(),
            }),
        }
    }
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
            .unwrap_or_else(|| (test_now() - Duration::hours(1)).trunc_subsecs(0));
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
    /// Every fetch of `id` fails with `e` until [`Self::mend`].
    fn fail_with(&self, id: &str, e: FetchError) {
        self.fetch_errors.lock().unwrap().insert(id.into(), e);
    }
    fn mend(&self, id: &str) {
        self.fetch_errors.lock().unwrap().remove(id);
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
        !self.unconfigured.load(std::sync::atomic::Ordering::SeqCst)
    }
    async fn list_changed(&self, since: DateTime<Utc>, max: usize) -> Result<Vec<MailHeader>> {
        self.listings.lock().unwrap().push(since);
        if self.fail_listing.load(std::sync::atomic::Ordering::SeqCst) {
            bail!("operation timed out");
        }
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
        if let Some(e) = self.fetch_errors.lock().unwrap().get(id) {
            return Err(e.build());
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
        if let Some(during) = self.during_download.lock().unwrap().as_ref() {
            during();
        }
        // Taken first, so a panic poisons none of the locks.
        let scripted = self.download_script.lock().unwrap().pop_front();
        let fault = scripted.or(*self.download_fault.lock().unwrap());
        match fault {
            Some(DownloadFault::Dropped) => {
                return Err(anyhow::anyhow!("error decoding response body").context("attachment download interrupted"))
            }
            Some(DownloadFault::Refused(e)) => return Err(e.build()),
            Some(DownloadFault::TooSlow) => return Err(anyhow::Error::new(AttachmentTooSlow { secs: 1500, again: false })),
            Some(DownloadFault::Panic) => panic!("attempt to subtract with overflow while saving {att}"),
            None => {}
        }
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

/// Noon today, local time: the "now" of every poll here and the time base of
/// the fake mailbox, so the suite reads the same day at any hour; a run just
/// after midnight would otherwise see the fake's mail of "an hour ago" as
/// yesterday's (P18.16).
fn test_now() -> DateTime<Utc> {
    use chrono::TimeZone;
    let day = Utc::now().with_timezone(&chrono::Local).date_naive();
    chrono::Local
        .from_local_datetime(&day.and_hms_opt(12, 0, 0).unwrap())
        .earliest()
        .unwrap()
        .with_timezone(&Utc)
}

/// A watcher whose polls read "now" from [`test_now`].
fn watcher_at(config: AppConfig, repo: Repository, source: Arc<dyn MailSource>) -> EmailWatcher {
    EmailWatcher::with_source(config, repo, source).with_poll_clock(Arc::new(test_now))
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
    let watcher = watcher_at(test_config(), repo.clone(), source.clone());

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
    let watcher = watcher_at(test_config(), repo.clone(), source.clone());

    let r = watcher.poll_once().await.unwrap();
    assert_eq!(r.processed, 1);
    assert_eq!(source.marks(), vec![("m1".to_string(), MailOutcome::Processed)]);

    let mut jobs = repo.get_all_jobs().unwrap();
    jobs.sort_by_key(|j| j.id);
    let slugs: Vec<&str> = jobs.iter().map(|j| j.slug.as_str()).collect();
    assert_eq!(slugs, vec!["01_PAPADAKI_PARELASIIRAKLEIO", "02_PAPADAKI_KAFSONAS"]);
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
    let watcher = watcher_at(test_config(), repo.clone(), source.clone());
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
    let watcher = watcher_at(test_config(), repo.clone(), source.clone());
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
    let watcher = watcher_at(test_config(), repo.clone(), source.clone());
    watcher.poll_once().await.unwrap();
    let jobs = repo.get_all_jobs().unwrap();
    assert_eq!(jobs.len(), 1);
    assert_eq!(jobs[0].priority, 5 + URGENT_PRIORITY_BOOST);
}

#[tokio::test]
async fn a_message_with_no_links_is_still_marked_processed() {
    let (_dir, repo) = repo();
    let source = FakeSource::with(vec![mail("m1", "Καλημέρα", "Θα στείλω τα λινκ αργότερα.")]);
    let watcher = watcher_at(test_config(), repo.clone(), source.clone());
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
    let watcher = watcher_at(test_config(), repo.clone(), source.clone())
        .with_attachments_dir(dir.path().join("attachments"));
    watcher.poll_once().await.unwrap();

    let jobs = repo.get_all_jobs().unwrap();
    assert_eq!(jobs.len(), 1);
    let job = &jobs[0];
    assert_eq!(job.status, JobStatus::Pending, "a saved attachment must be leasable");
    assert_eq!(job.extraction_method.as_deref(), Some("attachment"));
    assert_eq!(job.url, "attachment://m1@example.gr/att/1+x=");
    assert_eq!(job.slug, "01_PAPADAKI_LIMANIKATAPLOUS");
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
    let watcher = watcher_at(test_config(), repo.clone(), source.clone())
        .with_attachments_dir(dir.path().join("attachments"));
    watcher.poll_once().await.unwrap();

    let jobs = repo.get_all_jobs().unwrap();
    assert_eq!(jobs.len(), 1);
    assert_eq!(jobs[0].status, JobStatus::ManualDownload);
    assert!(jobs[0].source_path.is_none());
    let events = repo.get_job_events(jobs[0].id, 10).unwrap();
    // The connection may come back: it is tried again (P25.10), no error yet.
    assert!(
        events.iter().any(|e| e.message.contains("Could not save the attachment") && e.message.ends_with("it is tried again by itself")),
        "{events:?}"
    );
    assert!(jobs[0].not_before.is_some() && jobs[0].error_code.is_none(), "{:?}", jobs[0]);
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
    let watcher = watcher_at(test_config(), repo.clone(), source.clone());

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
    assert!(last_since > test_now() - Duration::minutes(75), "listing restarted from {last_since}");
    // Each mail was fetched once in all of that.
    assert_eq!(source.fetches().len(), 61);
}

#[tokio::test]
async fn a_restart_with_the_checkpoint_lost_queues_nothing_twice() {
    let (dir, repo) = repo();
    let source = FakeSource::with((0..5).map(numbered).collect());
    let watcher = watcher_at(test_config(), repo.clone(), source.clone());
    watcher.poll_once().await.unwrap();
    assert_eq!(repo.get_all_jobs().unwrap().len(), 5);

    let conn = rusqlite::Connection::open(dir.path().join("omni.db")).unwrap();
    conn.execute_batch("DELETE FROM mail_checkpoints;").unwrap();
    let watcher = watcher_at(test_config(), repo.clone(), source.clone());
    let r = watcher.poll_once().await.unwrap();
    assert_eq!((r.already_seen, r.fetched), (5, 0), "{r:?}");
    assert_eq!(repo.get_all_jobs().unwrap().len(), 5);
}

#[tokio::test]
async fn the_first_poll_looks_back_a_day_and_no_further() {
    let (_dir, repo) = repo();
    let source = FakeSource::with(vec![]);
    source.arrive_at(numbered(1), test_now() - FIRST_RUN_LOOKBACK - Duration::hours(6));
    source.arrive_at(numbered(2), test_now() - Duration::hours(2));
    let watcher = watcher_at(test_config(), repo.clone(), source.clone());

    let r = watcher.poll_once().await.unwrap();
    assert_eq!((r.listed, r.processed), (1, 1), "{r:?}");
    assert!(repo.get_processed_mail("<r1@example.gr>").unwrap().is_none());
    assert!(repo.get_processed_mail("<r2@example.gr>").unwrap().is_some());
}

/// A mail lands in Junk yesterday; today someone moves it to the Inbox. Its
/// change time is now, but it was received before today 00:00: it is not
/// ingested (P18.16, owner 2026-12-11: never mail from yesterday), and not
/// recorded as handled. Negative control: without the today floor on
/// `received_floor` in `poll_changed` it is processed.
#[tokio::test]
async fn a_mail_rescued_from_junk_but_received_yesterday_is_not_ingested() {
    let (_dir, repo) = repo();
    let source = FakeSource::with(vec![numbered(1)]);
    let watcher = watcher_at(test_config(), repo.clone(), source.clone());
    watcher.poll_once().await.unwrap();

    let mut rescued = numbered(2);
    rescued.received_at = Some(test_now() - Duration::days(1));
    source.arrive(rescued);
    let r = watcher.poll_once().await.unwrap();
    assert_eq!((r.too_old, r.fetched, r.processed), (1, 0, 0), "{r:?}");
    assert!(repo.get_processed_mail("<r2@example.gr>").unwrap().is_none());
}

/// Someone flags a month-old mail: it shows as changed, but it is not news.
#[tokio::test]
async fn an_old_mail_that_is_only_touched_is_not_ingested() {
    let (_dir, repo) = repo();
    let source = FakeSource::with(vec![numbered(1)]);
    let watcher = watcher_at(test_config(), repo.clone(), source.clone());
    watcher.poll_once().await.unwrap();

    let mut old = numbered(2);
    old.received_at = Some(test_now() - Duration::days(30));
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
    let watcher = watcher_at(test_config(), repo.clone(), source.clone());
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
    let watcher = watcher_at(test_config(), repo.clone(), source.clone());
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
    let watcher = watcher_at(test_config(), repo.clone(), source.clone());
    watcher.poll_once().await.unwrap();

    let mut jobs = repo.get_all_jobs().unwrap();
    jobs.sort_by_key(|j| j.id);
    assert!(jobs.iter().all(|j| j.group_code.as_deref() == Some("MORNING")), "{jobs:?}");
    assert_eq!(jobs[0].slug, "01_PAPADAKI_PARELASIIRAKLEIO", "the group must not change the slug");
}


// ---------------------------------------------------------------------------
// Reprocess on request (plan P4.25)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn a_mail_asked_for_again_is_fetched_and_parsed_as_new_adding_only_what_is_missing() {
    let (_dir, repo) = repo();
    let source = FakeSource::with(vec![mail("m1", "ΘΕΜΑ", "1. ΤΕΣΤ\nκαμία σύνδεση ακόμα")]);
    let watcher = watcher_at(test_config(), repo.clone(), source.clone());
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

/// P19.2: every reading stores how many links the mail view will offer that the
/// summary does not list (a quoted reply's): the mailbox's, a saved `.eml`'s
/// (`mail-ingest`), and a reprocess, which counts again.
#[tokio::test]
async fn every_reading_stores_the_offers_the_summary_does_not_list() {
    let offers = |repo: &Repository, key: &str| {
        let row = repo.get_processed_mail(key).unwrap().unwrap();
        omni_email::mail_view::MailParseSummary::stored(&row).unwrap().unread_offers
    };
    let quoted = "Δείτε παρακάτω.\n\nΣτις Τρί 6 Οκτ 2026 στις 19:02, ο/η Master Desk έγραψε:\n> https://www.youtube.com/watch?v=quoted00001";
    let (_dir, repo) = repo();
    let source = FakeSource::with(vec![mail("m1", "RE: θέματα", quoted)]);
    let watcher = watcher_at(test_config(), repo.clone(), source.clone());
    watcher.poll_once().await.unwrap();
    assert_eq!(offers(&repo, "<m1@example.gr>"), Some(1), "the mailbox's reading");

    // Read again with the quoted part gone: counted again, not kept.
    source.inbox.lock().unwrap()[0].mail.body_text = "Δείτε παρακάτω.".into();
    repo.request_mail_reprocess("<m1@example.gr>", "it@station.test").unwrap();
    assert_eq!(watcher.poll_once().await.unwrap().reprocessed, 1);
    assert_eq!(offers(&repo, "<m1@example.gr>"), Some(0), "a reprocess kept the old count");

    // A saved mail (`mail-ingest --eml`).
    watcher.ingest(&mail("m2", "RE: θέματα", quoted)).await.unwrap();
    assert_eq!(offers(&repo, "<m2@example.gr>"), Some(1), "a saved mail's reading");
}

#[tokio::test]
async fn a_reprocess_of_a_mail_that_left_the_mailbox_is_dropped_and_logged() {
    let (_dir, repo) = repo();
    let source = FakeSource::with(vec![mail("m1", "ΘΕΜΑ", BODY)]);
    let watcher = watcher_at(test_config(), repo.clone(), source.clone());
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
    let watcher = watcher_at(test_config(), repo.clone(), source.clone());
    watcher.poll_once().await.unwrap();
    let job = repo.get_all_jobs().unwrap().pop().unwrap();
    assert!(job.notes.as_deref().unwrap_or("").contains("JOURNALIST_SUGGESTED: ΕΥΗ"), "{:?}", job.notes);
    assert_eq!(job.slug, "01_MCR_VIRAL", "the recipient's name leaked into the slug");
}

/// Plan P7.6: what a handled mail said stays with it, for the MCR mail view.
#[tokio::test]
async fn a_handled_mail_keeps_its_text_headers_attachments_and_the_parsers_decision() {
    let (_dir, repo) = repo();
    let mut m = mail("m1", "ΘΕΜΑΤΑ", BODY);
    m.from_name = "Άννα Παπαδάκη".into();
    m.to = vec!["ingest@example.gr".into()];
    m.cc = vec!["master@example.gr".into()];
    m.received_at = Some(test_now() - Duration::minutes(5));
    m.attachments = vec![AttachmentMeta { id: "2".into(), name: "plano.mp4".into(), content_type: "video/mp4".into(), size: 1024 }];
    let source = FakeSource::with(vec![m]);
    let watcher = watcher_at(test_config(), repo.clone(), source.clone());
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
    m.received_at = Some(test_now() - Duration::minutes(5));
    let source = FakeSource::with(vec![m]);
    let watcher = watcher_at(test_config(), repo.clone(), source.clone());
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
    let watcher = watcher_at(test_config(), repo.clone(), source.clone())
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
    let watcher = watcher_at(test_config(), repo.clone(), source.clone());

    let own = source.fetch_mail("own.eml").await.unwrap();
    // P18.13: built-in rule (a) now ignores it, on by default.
    assert_eq!(watcher.ingest(&own).await.unwrap(), Ingested::Processed);
    assert!(repo.get_all_jobs().unwrap().is_empty(), "a notice about our own file queues nothing");
    let row = repo.get_processed_mail("<fixture-32@example.gr>").unwrap().unwrap();
    let receipts = repo.list_mail_ignore_rules().unwrap().into_iter().find(|r| r.builtin.as_deref() == Some("transfer_receipts")).unwrap();
    assert_eq!((row.outcome.as_str(), row.ignored_rule_id), ("IGNORED", Some(receipts.id)));

    // With rule (a) switched off, P15.1 still records it as a mail without links.
    let (_dir2, repo) = self::repo();
    let off = repo.list_mail_ignore_rules().unwrap().into_iter().find(|r| r.builtin.as_deref() == Some("transfer_receipts")).unwrap();
    assert!(repo.set_mail_ignore_rule_enabled(off.id, false, "it@example.gr").unwrap());
    let watcher = watcher_at(test_config(), repo.clone(), source.clone());
    assert_eq!(watcher.ingest(&own).await.unwrap(), Ingested::Processed);
    assert!(repo.get_all_jobs().unwrap().is_empty(), "a notice about our own file queues nothing");
    let row = repo.get_processed_mail("<fixture-32@example.gr>").unwrap().unwrap();
    assert_eq!((row.outcome.as_str(), row.ignored_rule_id), ("NO_LINKS", None));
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
    let watcher = watcher_at(test_config(), repo.clone(), source.clone());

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
    let watcher = watcher_at(test_config(), repo.clone(), source.clone());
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
        let watcher = watcher_at(config, repo.clone(), source.clone());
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
    let watcher = watcher_at(test_config(), repo.clone(), source.clone());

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
    let watcher = watcher_at(test_config(), repo.clone(), source.clone())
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
    let watcher = watcher_at(test_config(), repo.clone(), source.clone());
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
    let watcher = watcher_at(test_config(), repo.clone(), source.clone())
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
    let watcher = watcher_at(test_config(), repo.clone(), source.clone())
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
    let watcher = watcher_at(test_config(), repo.clone(), source.clone())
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
    let watcher = watcher_at(test_config(), repo.clone(), source.clone())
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
    let watcher = watcher_at(test_config(), repo.clone(), source.clone());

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
    let watcher = watcher_at(test_config(), repo.clone(), source.clone());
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
    let watcher = watcher_at(test_config(), repo.clone(), source.clone()).with_stop(stop);

    let r = watcher.poll_once().await.expect("a stop is not a failed poll");
    assert_eq!((r.fetched, r.processed), (1, 1), "{r:?}");
    assert_eq!(source.fetches(), vec!["r1".to_string()]);
    assert!(repo.get_processed_mail("<r1@example.gr>").unwrap().is_some());
    assert!(repo.get_processed_mail("<r2@example.gr>").unwrap().is_none());
    assert_eq!(repo.get_all_jobs().unwrap().len(), 1);
    let r1_changed = source.inbox.lock().unwrap()[0].modified_at;
    assert_eq!(repo.get_mail_checkpoint(&source.checkpoint_key()).unwrap(), Some(r1_changed));
}

// ---------------------------------------------------------------------------
// P17.8: a mailbox blip does not use up a mail's three attempts.
// ---------------------------------------------------------------------------

fn has_retry_after(e: &anyhow::Error) -> bool {
    e.chain().any(|c| c.downcast_ref::<RetryAfter>().is_some())
}

/// A clock the test moves by hand, for the pacing and the retry limit.
struct Clock(Arc<Mutex<DateTime<Utc>>>);

impl Clock {
    fn new() -> Self {
        Self(Arc::new(Mutex::new(Utc::now())))
    }
    fn reader(&self) -> Arc<dyn Fn() -> DateTime<Utc> + Send + Sync> {
        let now = self.0.clone();
        Arc::new(move || *now.lock().unwrap())
    }
    fn advance(&self, by: Duration) {
        *self.0.lock().unwrap() += by;
    }
}

/// Polls `watcher` once and returns how many times `id` was fetched in it.
async fn fetched_in_one_poll(watcher: &EmailWatcher, source: &FakeSource, id: &str) -> usize {
    let before = source.fetches().iter().filter(|f| *f == id).count();
    let _ = watcher.poll_once().await;
    source.fetches().iter().filter(|f| *f == id).count() - before
}

/// Test 1: a mailbox that throttles the fetch for five polls. The first
/// throttled fetch ends its poll with the server's `Retry-After` in the chain,
/// which the backoff honours; later ones only pace the mail (round 3), so the
/// polls after it end `Ok`. Throughout, the mail is fetched at every poll (the
/// clock moves past its pacing), neither counted nor recorded, and holds the
/// checkpoint; once the mailbox answers it is processed as usual.
#[tokio::test]
async fn a_throttled_fetch_counts_no_attempt_and_its_wait_is_honoured() {
    let (_dir, repo) = repo();
    let source = FakeSource::with(vec![numbered(1)]);
    source.fail_with("r1", FetchError::RetryAfter(300));
    let clock = Clock::new();
    let watcher = watcher_at(test_config(), repo.clone(), source.clone()).with_clock(clock.reader());
    let key = source.checkpoint_key();

    let e = watcher.poll_once().await.expect_err("the first throttled fetch did not end the poll");
    assert!(has_retry_after(&e), "{e:#}");
    let mut backoff = Backoff::default();
    backoff.failed(&e, std::time::Instant::now());
    let wait = backoff.next_wait(std::time::Duration::from_secs(20));
    assert!(wait >= std::time::Duration::from_secs(300), "the server's wait was not honoured: {wait:?}");
    for poll in 1..=5 {
        if poll > 1 {
            let r = watcher.poll_once().await.expect("a throttled mail already known ended the poll");
            assert_eq!((r.fetched, r.retrying, r.failed), (1, 1, 0), "poll {poll}: {r:?}");
        }
        clock.advance(Duration::seconds(601));
        assert!(repo.get_processed_mail("<r1@example.gr>").unwrap().is_none(), "poll {poll}: the mail was recorded");
        assert_eq!(repo.get_mail_checkpoint(&key).unwrap(), None, "poll {poll}: the checkpoint passed the mail");
    }
    assert!(source.marks().is_empty(), "{:?}", source.marks());

    source.mend("r1");
    let r = watcher.poll_once().await.unwrap();
    assert_eq!((r.processed, r.failed), (1, 0), "{r:?}");
    assert_eq!(repo.get_processed_mail("<r1@example.gr>").unwrap().unwrap().outcome, "JOBS");
    assert!(repo.get_mail_checkpoint(&key).unwrap().is_some());
}

/// Test 2: one mail the mailbox cannot serve (503) does not block the mail
/// behind it, is never given up on, and holds the checkpoint.
#[tokio::test]
async fn a_mail_the_mailbox_cannot_serve_does_not_block_the_mail_behind_it() {
    let (_dir, repo) = repo();
    let source = FakeSource::with(vec![numbered(1), numbered(2)]);
    source.fail_with("r1", FetchError::Status(503));
    let watcher = watcher_at(test_config(), repo.clone(), source.clone());
    let key = source.checkpoint_key();

    let r = watcher.poll_once().await.expect("one unanswered fetch ended the poll");
    assert_eq!(r.processed, 1, "{r:?}");
    assert!(repo.get_processed_mail("<r2@example.gr>").unwrap().is_some(), "the mail behind it was not processed");
    for poll in 2..=5 {
        let r = watcher.poll_once().await.expect("one unanswered fetch ended the poll");
        assert_eq!(r.failed, 0, "poll {poll}: {r:?}");
    }
    assert!(repo.get_processed_mail("<r1@example.gr>").unwrap().is_none(), "the mail was given up on");
    assert_eq!(repo.get_mail_checkpoint(&key).unwrap(), None, "the checkpoint passed a mail not yet read");
    assert!(!source.marks().iter().any(|(id, _)| id == "r1"), "{:?}", source.marks());
}

/// Test 3: a mailbox that answers 500 to every fetch is asked twice in a poll,
/// not once per listed mail, and the poll fails.
#[tokio::test]
async fn a_mailbox_that_is_not_answering_is_not_asked_for_every_mail() {
    let (_dir, repo) = repo();
    let source = FakeSource::with((1..=3).map(numbered).collect());
    for id in ["r1", "r2", "r3"] {
        source.fail_with(id, FetchError::Status(500));
    }
    let watcher = watcher_at(test_config(), repo.clone(), source.clone());

    let e = watcher.poll_once().await.expect_err("the poll did not fail");
    assert!(format!("{e:#}").contains("not answering"), "{e:#}");
    assert_eq!(source.fetches(), vec!["r1".to_string(), "r2".to_string()]);
    assert_eq!(repo.get_mail_checkpoint(&source.checkpoint_key()).unwrap(), None);
}

/// Test 4: a refused request (400) is a failure of the mail: counted, and
/// FAILED at the third poll, as before. (A plain error: see
/// `a_mail_still_being_retried_holds_the_checkpoint_but_not_the_mail_after_it`.)
#[tokio::test]
async fn a_refused_fetch_still_counts_and_is_given_up_after_its_attempts() {
    let (_dir, repo) = repo();
    let source = FakeSource::with(vec![numbered(1)]);
    source.fail_with("r1", FetchError::Status(400));
    let watcher = watcher_at(test_config(), repo.clone(), source.clone());
    for attempt in 1..MAX_PROCESS_ATTEMPTS {
        let r = watcher.poll_once().await.unwrap();
        assert_eq!((r.retrying, r.failed), (1, 0), "attempt {attempt}: {r:?}");
    }
    let r = watcher.poll_once().await.unwrap();
    assert_eq!(r.failed, 1, "{r:?}");
    assert_eq!(repo.get_processed_mail("<r1@example.gr>").unwrap().unwrap().outcome, "FAILED");
}

/// Test 5: a mail the mailbox cannot serve for longer than the retry limit is
/// counted from then on, and given up on after its three attempts. Each poll
/// is put where the mail's pacing makes it due (round 2): at the third try the
/// wait is 240 s, then 480 s, then 600 s.
#[tokio::test]
async fn a_mail_unreadable_for_longer_than_the_retry_limit_is_counted() {
    let (_dir, repo) = repo();
    let source = FakeSource::with(vec![numbered(1)]);
    source.fail_with("r1", FetchError::Status(503));
    let config = test_config();
    let limit = config.retry.max_age_mins.clamp(30, 360);
    let start = Utc::now();
    let now = Arc::new(Mutex::new(start));
    let clock: Arc<dyn Fn() -> DateTime<Utc> + Send + Sync> = {
        let now = now.clone();
        Arc::new(move || *now.lock().unwrap())
    };
    let watcher = watcher_at(config, repo.clone(), source.clone()).with_clock(clock);

    // Within the limit, to its last minute: nothing counted.
    for minute in [0, limit / 2, limit] {
        *now.lock().unwrap() = start + Duration::minutes(minute);
        let r = watcher.poll_once().await.unwrap();
        assert_eq!((r.fetched, r.failed), (1, 0), "minute {minute}: {r:?}");
    }
    assert!(repo.get_processed_mail("<r1@example.gr>").unwrap().is_none(), "given up on within the limit");

    for (attempt, minute) in (1..MAX_PROCESS_ATTEMPTS).zip([limit + 11, limit + 22]) {
        *now.lock().unwrap() = start + Duration::minutes(minute);
        let r = watcher.poll_once().await.unwrap();
        assert_eq!((r.fetched, r.retrying, r.failed), (1, 1, 0), "attempt {attempt}: {r:?}");
    }
    *now.lock().unwrap() = start + Duration::minutes(limit + 33);
    let r = watcher.poll_once().await.unwrap();
    assert_eq!(r.failed, 1, "{r:?}");
    assert_eq!(repo.get_processed_mail("<r1@example.gr>").unwrap().unwrap().outcome, "FAILED");
}

/// Test 6: a fetch that works between two temporary failures resets "in a row":
/// all three mails are fetched and the poll ends `Ok`.
#[tokio::test]
async fn a_good_fetch_between_two_unanswered_ones_lets_the_poll_go_on() {
    let (_dir, repo) = repo();
    let source = FakeSource::with((1..=3).map(numbered).collect());
    source.fail_with("r1", FetchError::Status(503));
    source.fail_with("r3", FetchError::Status(504));
    let watcher = watcher_at(test_config(), repo.clone(), source.clone());

    let r = watcher.poll_once().await.expect("the poll failed");
    assert_eq!((r.fetched, r.processed), (3, 1), "{r:?}");
    assert_eq!(source.fetches(), vec!["r1".to_string(), "r2".to_string(), "r3".to_string()]);
}

/// Test 7: a re-read whose fetch is throttled notes no attempt; its first
/// throttled fetch ends the poll before the listing, later ones (round 3) only
/// pace it. One whose fetch is refused (400) is counted as before. The clock
/// moves past the request's pacing before each poll, so every poll fetches it.
#[tokio::test]
async fn a_throttled_reread_notes_no_attempt_and_a_refused_one_is_counted() {
    let (_dir, repo) = repo();
    let source = FakeSource::with(vec![mail("m1", "ΘΕΜΑ", BODY), numbered(2)]);
    let clock = Clock::new();
    let watcher = watcher_at(test_config(), repo.clone(), source.clone()).with_clock(clock.reader());
    assert_eq!(watcher.poll_once().await.unwrap().processed, 2);

    source.fail_with("m1", FetchError::RetryAfter(60));
    repo.request_mail_reprocess("<m1@example.gr>", "it@station.test").unwrap();
    for poll in 1..=MAX_PROCESS_ATTEMPTS + 1 {
        let listings = source.listings.lock().unwrap().len();
        let fetches = source.fetches().len();
        let result = watcher.poll_once().await;
        clock.advance(Duration::seconds(601));
        assert_eq!(source.fetches().len(), fetches + 1, "poll {poll}: the request was not fetched");
        if poll == 1 {
            let e = result.expect_err("the first throttled re-read did not end the poll");
            assert!(has_retry_after(&e), "{e:#}");
            assert_eq!(source.listings.lock().unwrap().len(), listings, "listed after the mailbox asked to wait");
        } else {
            result.unwrap_or_else(|e| panic!("poll {poll}: a throttled request already known ended the poll: {e:#}"));
            assert_eq!(source.listings.lock().unwrap().len(), listings + 1, "poll {poll}: not listed");
        }
        let pending = repo.pending_mail_reprocess().unwrap();
        assert_eq!(pending, vec![("<m1@example.gr>".to_string(), "m1".to_string(), 0)], "poll {poll}");
    }

    source.mend("m1");
    source.fail_with("r2", FetchError::Status(400));
    repo.request_mail_reprocess("<r2@example.gr>", "it@station.test").unwrap();
    let r = watcher.poll_once().await.unwrap();
    assert_eq!(r.reprocessed, 1, "{r:?}");
    let pending = repo.pending_mail_reprocess().unwrap();
    assert_eq!(pending, vec![("<r2@example.gr>".to_string(), "r2".to_string(), 1)]);
}

/// Round 2, test A: two mails the mailbox cannot serve, then a good one. The
/// first poll may end at the second bad mail; the next poll reads the good one,
/// because the bad ones are not due again yet. With the clock standing still,
/// each bad mail is fetched once in five polls.
#[tokio::test]
async fn two_mails_the_mailbox_cannot_serve_do_not_block_the_mail_behind_them() {
    let (_dir, repo) = repo();
    let source = FakeSource::with((1..=3).map(numbered).collect());
    source.fail_with("r1", FetchError::Status(503));
    source.fail_with("r2", FetchError::Status(503));
    let clock = Clock::new();
    let watcher = watcher_at(test_config(), repo.clone(), source.clone()).with_clock(clock.reader());

    let _ = watcher.poll_once().await;
    let second = watcher.poll_once().await.expect("the poll failed with nothing due but the good mail");
    assert_eq!(second.processed, 1, "{second:?}");
    assert!(repo.get_processed_mail("<r3@example.gr>").unwrap().is_some(), "the mail behind them was not processed");
    for _ in 3..=5 {
        watcher.poll_once().await.unwrap();
    }
    let count = |id: &str| source.fetches().iter().filter(|f| *f == id).count();
    assert_eq!((count("r1"), count("r2"), count("r3")), (1, 1, 1), "{:?}", source.fetches());
    assert_eq!(repo.get_mail_checkpoint(&source.checkpoint_key()).unwrap(), None, "the checkpoint passed a mail not yet read");
}

/// Round 2, test B: the wait after a temporary failure starts at 60 s, doubles,
/// stops at 600 s, and is never shorter than the server's `Retry-After`.
#[tokio::test]
async fn the_wait_after_a_temporary_failure_grows_to_ten_minutes_and_honours_retry_after() {
    let (_dir, repo) = repo();
    let source = FakeSource::with(vec![numbered(1)]);
    source.fail_with("r1", FetchError::Status(503));
    let clock = Clock::new();
    let watcher = watcher_at(test_config(), repo.clone(), source.clone()).with_clock(clock.reader());

    assert_eq!(fetched_in_one_poll(&watcher, &source, "r1").await, 1, "the first try");
    for wait in [60, 120, 240, 480, 600, 600] {
        clock.advance(Duration::seconds(wait - 1));
        assert_eq!(fetched_in_one_poll(&watcher, &source, "r1").await, 0, "fetched before its {wait} s wait");
        clock.advance(Duration::seconds(1));
        assert_eq!(fetched_in_one_poll(&watcher, &source, "r1").await, 1, "not fetched after its {wait} s wait");
    }

    let (_dir2, repo2) = self::repo();
    let source = FakeSource::with(vec![numbered(1)]);
    source.fail_with("r1", FetchError::RetryAfter(300));
    let clock = Clock::new();
    let watcher = watcher_at(test_config(), repo2, source.clone()).with_clock(clock.reader());
    assert_eq!(fetched_in_one_poll(&watcher, &source, "r1").await, 1);
    clock.advance(Duration::seconds(299));
    assert_eq!(fetched_in_one_poll(&watcher, &source, "r1").await, 0, "fetched before the server's 300 s");
    clock.advance(Duration::seconds(1));
    assert_eq!(fetched_in_one_poll(&watcher, &source, "r1").await, 1);
}

/// Round 2, test C: "in a row" is reset by any fetch the server answered: a
/// mail that is gone, or a refused one (400), between two unanswered ones.
#[tokio::test]
async fn an_answered_fetch_between_two_unanswered_ones_lets_the_poll_go_on() {
    for middle in ["gone", "refused"] {
        let (_dir, repo) = repo();
        let source = FakeSource::with((1..=3).map(numbered).collect());
        source.fail_with("r1", FetchError::Status(503));
        source.fail_with("r3", FetchError::Status(503));
        match middle {
            "gone" => {
                source.vanished.lock().unwrap().insert("r2".into());
            }
            _ => source.fail_with("r2", FetchError::Status(400)),
        }
        let watcher = watcher_at(test_config(), repo.clone(), source.clone());
        let r = watcher.poll_once().await.unwrap_or_else(|e| panic!("{middle}: the poll ended: {e:#}"));
        assert_eq!(r.fetched, 3, "{middle}: {r:?}");
        assert_eq!(source.fetches(), vec!["r1".to_string(), "r2".to_string(), "r3".to_string()], "{middle}");
    }
}

/// Round 2, test D: re-read requests the mailbox cannot serve (503) do not stop
/// the listing; a `Retry-After` on one stops one poll, and the next goes on to
/// the listing because that request is not due again yet.
#[tokio::test]
async fn rereads_the_mailbox_cannot_serve_do_not_stop_the_listing() {
    let (_dir, repo) = repo();
    let source = FakeSource::with(vec![numbered(1), numbered(2)]);
    let clock = Clock::new();
    let watcher = watcher_at(test_config(), repo.clone(), source.clone()).with_clock(clock.reader());
    assert_eq!(watcher.poll_once().await.unwrap().processed, 2);

    for id in ["r1", "r2"] {
        source.fail_with(id, FetchError::Status(503));
        repo.request_mail_reprocess(&format!("<{id}@example.gr>"), "it@station.test").unwrap();
    }
    source.arrive(numbered(3));
    let r = watcher.poll_once().await.expect("failing re-reads stopped the poll");
    assert_eq!(r.processed, 1, "{r:?}");
    assert!(repo.get_processed_mail("<r3@example.gr>").unwrap().is_some(), "the new mail was not processed");
    let attempts: Vec<i64> = repo.pending_mail_reprocess().unwrap().into_iter().map(|(_, _, a)| a).collect();
    assert_eq!(attempts, vec![0, 0], "an attempt was noted for a temporary failure");

    // The server asks to wait: one poll stops before the listing, the next goes on.
    let (_dir2, repo2) = self::repo();
    let source = FakeSource::with(vec![numbered(1)]);
    let clock = Clock::new();
    let watcher = watcher_at(test_config(), repo2.clone(), source.clone()).with_clock(clock.reader());
    watcher.poll_once().await.unwrap();
    source.fail_with("r1", FetchError::RetryAfter(300));
    repo2.request_mail_reprocess("<r1@example.gr>", "it@station.test").unwrap();
    source.arrive(numbered(2));
    let e = watcher.poll_once().await.expect_err("a Retry-After on a re-read did not end the poll");
    assert!(has_retry_after(&e), "{e:#}");
    assert!(repo2.get_processed_mail("<r2@example.gr>").unwrap().is_none(), "listed after the server asked to wait");
    let r = watcher.poll_once().await.expect("the request not yet due stopped the poll");
    assert_eq!(r.processed, 1, "{r:?}");
    assert_eq!(repo2.pending_mail_reprocess().unwrap()[0].2, 0);

    // Round 3: due again and still told to wait; it is fetched, and only paced:
    // the poll goes on to the listing.
    clock.advance(Duration::seconds(301));
    source.arrive(numbered(3));
    let fetches = source.fetches().iter().filter(|f| *f == "r1").count();
    let r = watcher.poll_once().await.expect("a second Retry-After on the same request stopped the listing");
    assert_eq!(source.fetches().iter().filter(|f| *f == "r1").count(), fetches + 1, "the request was not due");
    assert_eq!(r.processed, 1, "{r:?}");
    assert!(repo2.get_processed_mail("<r3@example.gr>").unwrap().is_some());
    assert_eq!(repo2.pending_mail_reprocess().unwrap()[0].2, 0);
}

/// One poll as the daemon's loop runs it: the result goes to `backoff` as
/// `poll_and_report` gives it, and the clock moves by the wait before the next.
async fn poll_like_the_daemon(watcher: &EmailWatcher, backoff: &mut Backoff, clock: &Clock, every: std::time::Duration) -> Result<()> {
    let result = watcher.poll_once().await;
    match &result {
        Err(e) => {
            backoff.failed(e, std::time::Instant::now());
        }
        Ok(_) => backoff.succeeded(),
    }
    clock.advance(Duration::from_std(backoff.next_wait(every)).unwrap());
    result.map(|_| ())
}

/// Round 3, test F: with a 60 s poll interval, every failed poll waits as long
/// as the pacing of two bad mails, so both are due at every poll. Only their
/// first failures can end a poll: the mail behind them is read at the second
/// poll, no later poll fails, and neither bad mail is given up inside the limit.
#[tokio::test]
async fn with_a_slow_poll_the_mail_behind_two_bad_ones_is_still_read() {
    let (_dir, repo) = repo();
    let source = FakeSource::with((1..=3).map(numbered).collect());
    source.fail_with("r1", FetchError::Status(503));
    source.fail_with("r2", FetchError::Status(503));
    let mut config = test_config();
    config.mail.poll_interval_secs = 60;
    let every = std::time::Duration::from_secs(60);
    let clock = Clock::new();
    let watcher = watcher_at(config, repo.clone(), source.clone()).with_clock(clock.reader());
    let mut backoff = Backoff::default();

    for poll in 1..=10 {
        let result = poll_like_the_daemon(&watcher, &mut backoff, &clock, every).await;
        if poll > 1 {
            result.unwrap_or_else(|e| panic!("poll {poll} failed: {e:#}"));
        }
        if poll >= 2 {
            assert!(repo.get_processed_mail("<r3@example.gr>").unwrap().is_some(), "poll {poll}: the mail behind them was not read");
        }
    }
    assert!(repo.get_processed_mail("<r1@example.gr>").unwrap().is_none(), "r1 given up on inside the limit");
    assert!(repo.get_processed_mail("<r2@example.gr>").unwrap().is_none(), "r2 given up on inside the limit");
}

/// Round 3, test G: a mail that always answers `Retry-After` ends only the
/// first poll; the mail behind it is read at the second, and it is fetched
/// only when due.
#[tokio::test]
async fn a_mail_that_always_asks_to_wait_does_not_hold_the_mail_behind_it() {
    let (_dir, repo) = repo();
    let source = FakeSource::with((1..=2).map(numbered).collect());
    source.fail_with("r1", FetchError::RetryAfter(600));
    let every = std::time::Duration::from_secs(20);
    let clock = Clock::new();
    let watcher = watcher_at(test_config(), repo.clone(), source.clone()).with_clock(clock.reader());
    let mut backoff = Backoff::default();

    let e = poll_like_the_daemon(&watcher, &mut backoff, &clock, every).await.expect_err("the first Retry-After did not end the poll");
    assert!(has_retry_after(&e), "{e:#}");
    for poll in 2..=10 {
        poll_like_the_daemon(&watcher, &mut backoff, &clock, every)
            .await
            .unwrap_or_else(|e| panic!("poll {poll} failed: {e:#}"));
        assert!(repo.get_processed_mail("<r2@example.gr>").unwrap().is_some(), "poll {poll}: the mail behind it was not read");
    }
    // At 0 s, then at 600 s (the second poll, after the backoff's 600 s); the
    // next try is due at 1200 s, after these ten polls (the last at 760 s).
    assert_eq!(source.fetches().iter().filter(|f| *f == "r1").count(), 2, "{:?}", source.fetches());
    assert!(repo.get_processed_mail("<r1@example.gr>").unwrap().is_none());
}

/// Round 3, test H: the continuation of test 3. A real outage still stops
/// after two fresh probes; at the next poll the two mails already known to fail
/// are fetched and held, the third is a fresh failure, and with no second fresh
/// one the poll goes on and ends `Ok`.
#[tokio::test]
async fn after_an_outage_the_known_mails_are_held_and_one_fresh_failure_does_not_end_the_poll() {
    let (_dir, repo) = repo();
    let source = FakeSource::with((1..=3).map(numbered).collect());
    for id in ["r1", "r2", "r3"] {
        source.fail_with(id, FetchError::Status(500));
    }
    let clock = Clock::new();
    let watcher = watcher_at(test_config(), repo.clone(), source.clone()).with_clock(clock.reader());

    let e = watcher.poll_once().await.expect_err("the poll did not fail");
    assert!(format!("{e:#}").contains("not answering"), "{e:#}");
    assert_eq!(source.fetches(), vec!["r1".to_string(), "r2".to_string()]);

    clock.advance(Duration::seconds(61));
    let r = watcher.poll_once().await.expect("one fresh failure ended the poll");
    assert_eq!((r.fetched, r.retrying, r.failed), (3, 3, 0), "{r:?}");
    assert_eq!(source.fetches()[2..], ["r1".to_string(), "r2".to_string(), "r3".to_string()]);
    assert_eq!(repo.get_mail_checkpoint(&source.checkpoint_key()).unwrap(), None);
}

/// Round 2, test E: a re-read request and the listing keep their own pacing. A
/// recorded mail still in the listing window (seen again at every poll) whose
/// re-read keeps failing with 503 is counted once past the limit: the listing
/// seeing it does not start the request's limit again.
#[tokio::test]
async fn a_header_already_seen_does_not_reset_the_limit_of_its_reread() {
    let (_dir, repo) = repo();
    let source = FakeSource::with(vec![numbered(1)]);
    let config = test_config();
    let limit = config.retry.max_age_mins.clamp(30, 360);
    let clock = Clock::new();
    let watcher = watcher_at(config, repo.clone(), source.clone()).with_clock(clock.reader());
    watcher.poll_once().await.unwrap();

    source.fail_with("r1", FetchError::Status(503));
    repo.request_mail_reprocess("<r1@example.gr>", "it@station.test").unwrap();
    let r = watcher.poll_once().await.unwrap();
    assert_eq!(r.already_seen, 1, "the mail is not in the listing: {r:?}");
    assert_eq!(repo.pending_mail_reprocess().unwrap()[0].2, 0);

    clock.advance(Duration::minutes(limit + 1));
    watcher.poll_once().await.unwrap();
    assert_eq!(repo.pending_mail_reprocess().unwrap()[0].2, 1, "past the limit the re-read was not counted");
}

/// P17.67: a mail with 105 video links queues the first 100; the record keeps
/// the other 5 for MCR, and a re-read queues no 101st.
#[tokio::test]
async fn a_mail_past_the_link_limit_queues_the_first_hundred_and_a_reread_no_more() {
    let yt = |i: usize| format!("https://www.youtube.com/watch?v=v{i:010}");
    let body = (1..=105).map(yt).collect::<Vec<_>>().join("\n");
    let (_dir, repo) = repo();
    let source = FakeSource::with(vec![mail("m1", "ΘΕΜΑΤΑ", &body)]);
    let watcher = watcher_at(test_config(), repo.clone(), source.clone());
    watcher.poll_once().await.unwrap();

    let own = |repo: &Repository| {
        repo.get_all_jobs().unwrap().into_iter().filter(|j| j.email_message_id.as_deref() == Some("<m1@example.gr>")).count()
    };
    assert_eq!(own(&repo), omni_email::parser::MAX_AUTO_JOBS_PER_MAIL);
    let row = repo.get_processed_mail("<m1@example.gr>").unwrap().unwrap();
    assert_eq!(row.outcome, "JOBS");
    let parse: omni_email::mail_view::MailParseSummary = serde_json::from_str(row.parse_json.as_deref().unwrap()).unwrap();
    assert_eq!(parse.over_limit, (101..=105).map(yt).collect::<Vec<_>>());
    let w = parse.warnings.iter().find(|w| w.code == omni_email::parser::warnings::TOO_MANY_LINKS).expect("warned");
    assert_eq!(w.detail.as_deref(), Some("5"));

    // An operator's re-read decides the same: no 101st job.
    repo.request_mail_reprocess("<m1@example.gr>", "it@station.test").unwrap();
    assert_eq!(watcher.poll_once().await.unwrap().reprocessed, 1);
    assert_eq!(own(&repo), 100, "a re-read queued past the limit");
    assert_eq!(repo.get_all_jobs().unwrap().len(), 100);
}

// ---------------------------------------------------------------------------
// Mail ignore rules (P18.13)
// ---------------------------------------------------------------------------

/// A newsletter from outside the newsroom with a link and an attached video.
fn newsletter(id: &str) -> InboundMail {
    let mut m = mail(id, "Εβδομαδιαίο δελτίο του φορέα", "1. ΕΚΔΗΛΩΣΗ\nhttps://www.youtube.com/watch?v=ig0000001");
    m.from_address = "news@letter.example".into();
    m.attachments = vec![AttachmentMeta {
        id: "att-ig-1".into(),
        name: "ekdilosi.mp4".into(),
        content_type: "video/mp4".into(),
        size: 11,
    }];
    m
}

fn newsletter_rule(repo: &Repository) -> i64 {
    repo.create_mail_ignore_rule(
        &omni_core::models::NewMailIgnoreRule {
            name: "Δελτία του φορέα".into(),
            sender: "news@letter.example".into(),
            sender_is_domain: false,
            subject_phrase: Some("Εβδομαδιαίο δελτίο".into()),
            body_phrase: None,
        },
        "desk@example.gr",
    )
    .unwrap()
}

fn downloads(source: &FakeSource) -> usize {
    source.downloads.load(std::sync::atomic::Ordering::SeqCst)
}

/// 12. A mail an enabled rule matches queues nothing, saves no attachment, and
/// is recorded IGNORED with the rule, its text and what the parser saw; the
/// rule's count moves on. Switched off, the same mail makes its jobs.
#[tokio::test]
async fn an_ignored_mail_queues_nothing_and_saves_no_attachment() {
    let (dir, repo) = repo();
    let rule = newsletter_rule(&repo);
    let source = FakeSource::with(vec![newsletter("m1")]);
    let watcher = watcher_at(test_config(), repo.clone(), source.clone())
        .with_attachments_dir(dir.path().join("attachments"));
    let r = watcher.poll_once().await.unwrap();
    assert_eq!(r.processed, 1, "{r:?}");

    assert!(repo.get_all_jobs().unwrap().is_empty(), "an ignored mail queued a job");
    assert_eq!(downloads(&source), 0, "an ignored mail's attachment was downloaded");
    assert!(!dir.path().join("attachments").exists());
    assert_eq!(source.marks(), vec![("m1".to_string(), MailOutcome::Processed)]);
    let row = repo.get_processed_mail("<m1@example.gr>").unwrap().unwrap();
    assert_eq!(row.outcome, omni_email::watcher::IGNORED_OUTCOME);
    assert_eq!((row.ignored_rule_id, row.ignored_rule_name.as_deref()), (Some(rule), Some("Δελτία του φορέα")));
    assert_eq!(row.jobs_json, "[]");
    assert!(row.body_text.as_deref().is_some_and(|b| b.contains("ig0000001")), "{row:?}");
    assert!(row.attachments_json.as_deref().is_some_and(|a| a.contains("ekdilosi.mp4")), "{row:?}");
    assert!(row.parse_json.is_some());
    let stored = repo.get_mail_ignore_rule(rule).unwrap().unwrap();
    assert_eq!(stored.match_count, 1);
    assert!(stored.last_matched_at.is_some());

    // The same mail with the rule switched off: its link and its attachment are jobs.
    let (dir2, repo2) = self::repo();
    let off = newsletter_rule(&repo2);
    assert!(repo2.set_mail_ignore_rule_enabled(off, false, "desk@example.gr").unwrap());
    let source2 = FakeSource::with(vec![newsletter("m1")]);
    let watcher2 = watcher_at(test_config(), repo2.clone(), source2.clone())
        .with_attachments_dir(dir2.path().join("attachments"));
    watcher2.poll_once().await.unwrap();
    assert_eq!(repo2.get_all_jobs().unwrap().len(), 2);
    assert_eq!(downloads(&source2), 1);
    let row2 = repo2.get_processed_mail("<m1@example.gr>").unwrap().unwrap();
    assert_eq!((row2.outcome.as_str(), row2.ignored_rule_id), ("JOBS", None));
    assert_eq!(repo2.get_mail_ignore_rule(off).unwrap().unwrap().match_count, 0);
}

/// 13. «Επεξεργασία κανονικά»: a reading a person asked for never applies the
/// rules; the mail makes its jobs and loses the ignore mark.
#[tokio::test]
async fn processing_normally_bypasses_the_rules() {
    let (dir, repo) = repo();
    newsletter_rule(&repo);
    let source = FakeSource::with(vec![newsletter("m1")]);
    let watcher = watcher_at(test_config(), repo.clone(), source.clone())
        .with_attachments_dir(dir.path().join("attachments"));
    watcher.poll_once().await.unwrap();
    assert_eq!(repo.get_processed_mail("<m1@example.gr>").unwrap().unwrap().outcome, "IGNORED");

    repo.request_mail_reprocess("<m1@example.gr>", "desk@example.gr").unwrap();
    let r = watcher.poll_once().await.unwrap();
    assert_eq!(r.reprocessed, 1, "{r:?}");
    let row = repo.get_processed_mail("<m1@example.gr>").unwrap().unwrap();
    assert_eq!((row.outcome.as_str(), row.ignored_rule_id, row.ignored_rule_name.as_deref()), ("JOBS", None, None));
    let jobs = repo.get_all_jobs().unwrap();
    assert_eq!(jobs.len(), 2, "{jobs:?}");
    assert_eq!(downloads(&source), 1);
    assert!(jobs.iter().any(|j| j.extraction_method.as_deref() == Some("attachment") && j.status == JobStatus::Pending));
}

/// 14. A rule made later never touches a mail already handled or its jobs; a
/// mail it ignored keeps its record when the rule is deleted.
#[tokio::test]
async fn a_rule_never_touches_existing_jobs() {
    let (dir, repo) = repo();
    let source = FakeSource::with(vec![newsletter("m1")]);
    let watcher = watcher_at(test_config(), repo.clone(), source.clone())
        .with_attachments_dir(dir.path().join("attachments"));
    watcher.poll_once().await.unwrap();
    let before: Vec<(i64, JobStatus)> = repo.get_all_jobs().unwrap().iter().map(|j| (j.id, j.status)).collect();
    assert_eq!(before.len(), 2);

    let rule = newsletter_rule(&repo);
    // Shown again, and ingested again from a file: handled before, so nothing changes.
    source.redeliver(newsletter("m1"), "m1-again");
    watcher.poll_once().await.unwrap();
    assert_eq!(watcher.ingest(&newsletter("m1")).await.unwrap(), omni_email::watcher::Ingested::AlreadyHandled);
    let after: Vec<(i64, JobStatus)> = repo.get_all_jobs().unwrap().iter().map(|j| (j.id, j.status)).collect();
    assert_eq!(before, after, "a rule changed jobs that exist");
    let row = repo.get_processed_mail("<m1@example.gr>").unwrap().unwrap();
    assert_eq!((row.outcome.as_str(), row.ignored_rule_id), ("JOBS", None));

    // A later mail is ignored; deleting the rule leaves that mail ignored, with the name.
    source.arrive(newsletter("m2"));
    watcher.poll_once().await.unwrap();
    assert_eq!(repo.get_processed_mail("<m2@example.gr>").unwrap().unwrap().outcome, "IGNORED");
    assert_eq!(repo.delete_mail_ignore_rule(rule, "it@example.gr").unwrap(), omni_core::repository::RuleChange::Done);
    let m2 = repo.get_processed_mail("<m2@example.gr>").unwrap().unwrap();
    assert_eq!((m2.outcome.as_str(), m2.ignored_rule_id, m2.ignored_rule_name.as_deref()), ("IGNORED", Some(rule), Some("Δελτία του φορέα")));
    assert_eq!(repo.get_all_jobs().unwrap().len(), 2);
}

/// 15. A mail an interrupted reading already queued from (P17.7) is read the
/// normal way even when a rule matches it now: a rule never hides jobs.
#[tokio::test]
async fn a_half_read_mail_is_not_ignored_later() {
    let (dir, repo) = repo();
    newsletter_rule(&repo);
    let mut made = omni_core::models::NewJob::new("https://www.youtube.com/watch?v=ig0000001", "1_MCR_EKDILOSI", "MCR");
    made.email_message_id = Some("<m1@example.gr>".into());
    let first = repo.enqueue(&made, omni_core::repository::DEFAULT_DEDUP_WINDOW_HOURS).unwrap().job_id();

    let source = FakeSource::with(vec![newsletter("m1")]);
    let watcher = watcher_at(test_config(), repo.clone(), source.clone())
        .with_attachments_dir(dir.path().join("attachments"));
    watcher.poll_once().await.unwrap();
    let row = repo.get_processed_mail("<m1@example.gr>").unwrap().unwrap();
    assert_eq!((row.outcome.as_str(), row.ignored_rule_id), ("JOBS", None), "{row:?}");
    let jobs = repo.get_all_jobs().unwrap();
    assert_eq!(jobs.len(), 2, "the link kept its job and the attachment got one: {jobs:?}");
    assert!(jobs.iter().any(|j| j.id == first));
    assert_eq!(downloads(&source), 1);
}

/// P18.13: a Pinterest mail with a link to a pin makes no job (NO_LINKS) and
/// goes to «Αγνοημένα» by the built-in social rule, not to «Όλα». The pin link
/// is on the sender's own site, so it is not a link held for MCR.
#[tokio::test]
async fn a_pinterest_mail_without_jobs_is_ignored_by_the_social_rule() {
    let (_dir, repo) = repo();
    let mut m = mail("pin1", "Ideas for your board Kitchens", "A new pin for you:\nhttps://www.pinterest.com/pin/123456789/");
    m.from_address = "recommendations@explore.pinterest.com".into();
    m.list_unsubscribe = true;
    let source = FakeSource::with(vec![m]);
    let watcher = watcher_at(test_config(), repo.clone(), source.clone());
    let r = watcher.poll_once().await.unwrap();
    assert_eq!(r.processed, 1, "{r:?}");
    assert!(repo.get_all_jobs().unwrap().is_empty());
    let social = repo.list_mail_ignore_rules().unwrap().into_iter().find(|r| r.builtin.as_deref() == Some("social_bulk")).unwrap();
    let row = repo.get_processed_mail("<pin1@example.gr>").unwrap().unwrap();
    assert_eq!((row.outcome.as_str(), row.ignored_rule_id), ("IGNORED", Some(social.id)), "{:?}", row.parse_json);
}

/// P18.14 review: MCR archives a mail while the watcher already holds a
/// re-read request for it (read from the list, then a fetch of seconds). The
/// request is inserted directly, as `request_mail_reprocess` now refuses an
/// archived mail. The re-read must not forget the record: the archive and the
/// jobs it removed are kept, no job is queued again, and the request is closed.
/// Negative control: without `AND archived_at IS NULL` in
/// `forget_processed_mail` the record goes, with the archive, and the links
/// are queued again.
#[tokio::test]
async fn an_archived_mail_with_a_pending_reprocess_is_not_forgotten() {
    let (dir, repo) = repo();
    let key = "<m1@example.gr>";
    let source = FakeSource::with(vec![mail("m1", "ΘΕΜΑ", BODY)]);
    let watcher = watcher_at(test_config(), repo.clone(), source.clone());
    watcher.poll_once().await.unwrap();
    let jobs = repo.get_all_jobs().unwrap().len();
    assert!(jobs > 0);
    match repo.archive_mail(key, "mcr").unwrap() {
        omni_core::repository::ArchiveOutcome::Archived(report) => assert_eq!(report.removed.len(), jobs),
        other => panic!("not archived: {other:?}"),
    }
    let err = repo.request_mail_reprocess(key, "it@station.test").unwrap_err();
    assert!(err.is::<omni_core::repository::MailArchived>(), "{err:#}");
    rusqlite::Connection::open(dir.path().join("omni.db"))
        .unwrap()
        .execute(
            "INSERT INTO mail_reprocess (internet_message_id, source_id, requested_at, requested_by)
             VALUES (?, 'm1', strftime('%Y-%m-%dT%H:%M:%fZ','now'), 'it@station.test')",
            [key],
        )
        .unwrap();

    let r = watcher.poll_once().await.unwrap();
    assert_eq!(r.reprocessed, 0, "{r:?}");
    assert!(repo.pending_mail_reprocess().unwrap().is_empty(), "the request was not closed");
    assert!(repo.mail_archived_at(key).unwrap().is_some(), "the archive was forgotten");
    assert_eq!(repo.mail_archive_job_ids(key).unwrap().len(), jobs, "the archive's jobs were forgotten");
    let all = repo.get_all_jobs().unwrap();
    assert_eq!(all.len(), jobs, "the links were queued again");
    assert!(
        all.iter().all(|j| j.removed_at.is_some() && !matches!(j.status, JobStatus::Pending | JobStatus::Running)),
        "a job came back to life"
    );
}

// ---------------------------------------------------------------------------
// P18.18: a forward or re-send of a mail already taken in queues nothing again.
// ---------------------------------------------------------------------------

const ORIGINAL: &str = "<fixture-49@example.gr>";
const FORWARD: &str = "<fixture-50@example.gr>";
const STORY_VIDEO: &str = "https://www.youtube.com/watch?v=Fixture4901";
const STORY_LOCKER: &str = "https://we.tl/t-Fixture4902";

/// A golden fixture as the mailbox gives it, received `minutes_ago` before [`test_now`].
fn fixture_mail(name: &str, id: &str, minutes_ago: i64) -> InboundMail {
    let raw = std::fs::read(Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures").join(name)).unwrap();
    let mut m = InboundMail::from_rfc822(id, &raw).unwrap();
    m.received_at = Some(test_now() - Duration::minutes(minutes_ago));
    m
}

/// Anna Papadaki's story: a video link and a WeTransfer link.
fn original() -> InboundMail {
    fixture_mail("49_story_from_a_journalist.eml", "f49", 50)
}

/// The same story forwarded by Kostas Dimitriou, on the roster too.
fn forwarded() -> InboundMail {
    fixture_mail("50_same_story_forwarded_by_a_colleague.eml", "f50", 40)
}

fn story_repo() -> (tempfile::TempDir, Repository) {
    let (dir, repo) = repo();
    repo.save_journalist("DIMITRIOU", "Kostas Dimitriou", &["k.dimitriou@example.gr".into()], 0).unwrap();
    (dir, repo)
}

/// What a mail's record says came with an earlier copy: (job id, earlier mail).
fn same_as_earlier(repo: &Repository, key: &str) -> Vec<(i64, String)> {
    let row = repo.get_processed_mail(key).unwrap().expect("the mail is recorded");
    let summary: serde_json::Value = serde_json::from_str(row.parse_json.as_deref().unwrap()).unwrap();
    summary["same_as_earlier"]
        .as_array()
        .map(|list| list.iter().map(|e| (e["job_id"].as_i64().unwrap(), e["mail"].as_str().unwrap().to_string())).collect())
        .unwrap_or_default()
}

fn job_for(jobs: &[omni_core::models::Job], url: &str) -> i64 {
    jobs.iter().find(|j| j.url == url).unwrap_or_else(|| panic!("no job for {url}: {jobs:?}")).id
}

/// The original is taken in, `then` changes its jobs, the forward arrives and
/// is read. Returns the original's jobs as they were before the forward.
async fn forward_after(then: impl Fn(&Repository, &[omni_core::models::Job])) -> (tempfile::TempDir, Repository, Vec<omni_core::models::Job>) {
    let (dir, repo) = story_repo();
    let source = FakeSource::with(vec![original()]);
    let watcher = watcher_at(test_config(), repo.clone(), source.clone());
    assert_eq!(watcher.poll_once().await.unwrap().processed, 1);
    let before = jobs_sorted(&repo);
    assert_eq!(before.len(), 2, "{before:?}");
    then(&repo, &before);
    source.arrive(forwarded());
    assert_eq!(watcher.poll_once().await.unwrap().processed, 1);
    (dir, repo, before)
}

/// P18.18 (T1), the key test: a colleague forwards a mail already taken in
/// whose video waits for review and whose locker link waits for MCR. Both pass
/// `enqueue`'s duplicate rule; the forward still gets no job, and its record
/// names the earlier jobs. The same for every other state the earlier jobs
/// can be in, and for an earlier mail MCR archived.
/// Negative control: with the `earlier_job` check in `enqueue_parsed` off,
/// the forward makes 2 new jobs.
#[tokio::test]
async fn a_forward_of_a_mail_already_taken_in_queues_nothing() {
    let (_d, repo, before) = forward_after(|repo, jobs| {
        repo.update_job_status(job_for(jobs, STORY_VIDEO), JobStatus::RequiresReview, None, None, None).unwrap();
        assert_eq!(repo.get_job(job_for(jobs, STORY_LOCKER)).unwrap().unwrap().status, JobStatus::ManualDownload);
    })
    .await;
    let after = jobs_sorted(&repo);
    assert_eq!(after.len(), 2, "the forward was queued again: {:?}", after.iter().map(|j| (&j.url, j.status)).collect::<Vec<_>>());
    let row = repo.get_processed_mail(FORWARD).unwrap().unwrap();
    assert_eq!((row.outcome.as_str(), row.jobs_json.as_str()), ("JOBS", "[]"));
    let expected = vec![(job_for(&before, STORY_VIDEO), ORIGINAL.to_string()), (job_for(&before, STORY_LOCKER), ORIGINAL.to_string())];
    assert_eq!(same_as_earlier(&repo, FORWARD), expected);

    type SetState = Box<dyn Fn(&Repository, &[omni_core::models::Job])>;
    let status = |s: JobStatus| -> SetState {
        Box::new(move |repo: &Repository, jobs: &[omni_core::models::Job]| {
            for j in jobs {
                repo.update_job_status(j.id, s, None, None, None).unwrap();
            }
        })
    };
    let states: Vec<(&str, SetState)> = vec![
        ("FAILED", status(JobStatus::Failed)),
        ("CANCELLED", status(JobStatus::Cancelled)),
        ("COMPLETED", status(JobStatus::Completed)),
        ("COMPLETED_MANUAL", status(JobStatus::CompletedManual)),
        ("AWAITING_APPROVAL", status(JobStatus::AwaitingApproval)),
        (
            "removed",
            Box::new(|repo: &Repository, jobs: &[omni_core::models::Job]| {
                for j in jobs {
                    assert!(matches!(repo.remove_job(j.id).unwrap(), omni_core::repository::RemoveOutcome::Removed { .. }));
                }
            }),
        ),
        (
            "mail archived",
            Box::new(|repo: &Repository, _: &[omni_core::models::Job]| {
                assert!(matches!(repo.archive_mail(ORIGINAL, "mcr").unwrap(), omni_core::repository::ArchiveOutcome::Archived(_)));
            }),
        ),
    ];
    for (name, set) in states {
        let (_d, repo, before) = forward_after(set).await;
        assert_eq!(jobs_sorted(&repo).len(), 2, "{name}: the forward was queued again");
        assert_eq!(repo.get_processed_mail(FORWARD).unwrap().unwrap().jobs_json, "[]", "{name}");
        let ids: Vec<i64> = same_as_earlier(&repo, FORWARD).into_iter().map(|(id, _)| id).collect();
        assert_eq!(ids, vec![job_for(&before, STORY_VIDEO), job_for(&before, STORY_LOCKER)], "{name}");
    }
}

/// P18.18 (T2): a link the forward adds is a job; the two of the original are not.
#[tokio::test]
async fn a_forward_with_one_new_link_queues_only_that_link() {
    let (_d, repo) = story_repo();
    let source = FakeSource::with(vec![original()]);
    let watcher = watcher_at(test_config(), repo.clone(), source.clone());
    watcher.poll_once().await.unwrap();
    let mut forward = forwarded();
    forward.body_text.push_str("\n3. ΝΕΟ\nhttps://www.youtube.com/watch?v=Fixture5003\n");
    source.arrive(forward);
    assert_eq!(watcher.poll_once().await.unwrap().processed, 1);

    let jobs = jobs_sorted(&repo);
    let new: Vec<&omni_core::models::Job> = jobs.iter().filter(|j| j.email_message_id.as_deref() == Some(FORWARD)).collect();
    assert_eq!(new.len(), 1, "{jobs:?}");
    assert_eq!(new[0].url, "https://www.youtube.com/watch?v=Fixture5003");
    assert_eq!(jobs.len(), 3);
    assert_eq!(recorded_ids(&repo, FORWARD), vec![new[0].id]);
    assert_eq!(same_as_earlier(&repo, FORWARD).len(), 2);
}

/// P18.18 (T3, and B5/B6 test 6): another journalist's own mail (own subject,
/// no forward) with the same link is not the same mail: `enqueue` decides,
/// and another journalist's job never blocks (owner 2026-12-11). Delivered or
/// still queued for the first journalist: a job of the second's own, marked
/// as the same video, nothing shown as skipped. (Until B5 the queued case
/// was `DuplicateActive` with no job.) The desk then forwards the first
/// journalist's mail: nothing new.
#[tokio::test]
async fn the_same_link_in_another_journalists_own_mail_keeps_todays_rule() {
    let own = || {
        let mut m = mail("t3", "ΑΛΛΟ ΘΕΜΑ", &format!("1. ΣΕΙΣΜΟΣ\n{STORY_VIDEO}"));
        m.from_address = "k.dimitriou@example.gr".into();
        m.received_at = Some(test_now() - Duration::minutes(40));
        m
    };
    for delivered in [true, false] {
        let (_d, repo) = story_repo();
        let source = FakeSource::with(vec![original()]);
        let watcher = watcher_at(test_config(), repo.clone(), source.clone());
        watcher.poll_once().await.unwrap();
        let video = job_for(&jobs_sorted(&repo), STORY_VIDEO);
        if delivered {
            repo.update_job_status(video, JobStatus::Completed, None, None, None).unwrap();
        }
        source.arrive(own());
        assert_eq!(watcher.poll_once().await.unwrap().processed, 1);

        let new: Vec<omni_core::models::Job> =
            jobs_sorted(&repo).into_iter().filter(|j| j.email_message_id.as_deref() == Some("<t3@example.gr>")).collect();
        assert!(same_as_earlier(&repo, "<t3@example.gr>").is_empty(), "delivered {delivered}");
        assert_eq!(new.len(), 1, "delivered {delivered}: {new:?}");
        assert_eq!((new[0].journalist.as_str(), new[0].url.as_str()), ("DIMITRIOU", STORY_VIDEO));
        assert_eq!(new[0].same_video_as, Some(video), "delivered {delivered}");
        assert_eq!(recorded_ids(&repo, "<t3@example.gr>"), vec![new[0].id]);

        // The desk forwards the first journalist's mail: her story, nothing new.
        let before = jobs_sorted(&repo).len();
        source.arrive(forwarded());
        assert_eq!(watcher.poll_once().await.unwrap().processed, 1);
        assert_eq!(jobs_sorted(&repo).len(), before, "delivered {delivered}");
        assert_eq!(same_as_earlier(&repo, FORWARD).len(), 2, "delivered {delivered}");
    }
}

/// P18.18 (T4, D1): the same mail sent again by its sender, under a new
/// Message-ID and with no forward header, is the same mail.
#[tokio::test]
async fn an_identical_resend_by_the_same_sender_is_the_same_mail() {
    let (_d, repo) = story_repo();
    let source = FakeSource::with(vec![original()]);
    let watcher = watcher_at(test_config(), repo.clone(), source.clone());
    watcher.poll_once().await.unwrap();
    repo.update_job_status(job_for(&jobs_sorted(&repo), STORY_VIDEO), JobStatus::RequiresReview, None, None, None).unwrap();
    let mut again = fixture_mail("49_story_from_a_journalist.eml", "f49-again", 30);
    again.internet_message_id = "<fixture-49-again@example.gr>".into();
    source.arrive(again);
    assert_eq!(watcher.poll_once().await.unwrap().processed, 1);

    assert_eq!(jobs_sorted(&repo).len(), 2, "the re-send was queued again");
    assert_eq!(same_as_earlier(&repo, "<fixture-49-again@example.gr>").len(), 2);
}

/// P18.18 (T5, D4): mail to mail, 30 hours apart is past the 24-hour window:
/// the forward (replayed with `mail-ingest`) is read as new mail, as before.
#[tokio::test]
async fn a_forward_outside_the_window_is_read_as_new() {
    let (_d, repo) = story_repo();
    let watcher = watcher_at(test_config(), repo.clone(), FakeSource::with(vec![]));
    let forward = forwarded();
    let mut first = original();
    first.received_at = Some(forward.received_at.unwrap() - Duration::hours(30));
    watcher.ingest(&first).await.unwrap();
    repo.update_job_status(job_for(&jobs_sorted(&repo), STORY_VIDEO), JobStatus::RequiresReview, None, None, None).unwrap();
    watcher.ingest(&forward).await.unwrap();

    let jobs = jobs_sorted(&repo);
    let new: Vec<&str> = jobs.iter().filter(|j| j.email_message_id.as_deref() == Some(FORWARD)).map(|j| j.url.as_str()).collect();
    assert_eq!(new, vec![STORY_VIDEO, STORY_LOCKER], "{jobs:?}");
    assert!(same_as_earlier(&repo, FORWARD).is_empty());
}

/// P18.18 (T6): both copies arrive before one poll. In either order the first
/// read makes the jobs and the second records them as the same as it.
#[tokio::test]
async fn original_and_forward_in_one_poll() {
    for (first, second) in [(ORIGINAL, FORWARD), (FORWARD, ORIGINAL)] {
        let (_d, repo) = story_repo();
        let mails = if first == ORIGINAL { vec![original(), forwarded()] } else { vec![forwarded(), original()] };
        let watcher = watcher_at(test_config(), repo.clone(), FakeSource::with(mails));
        assert_eq!(watcher.poll_once().await.unwrap().processed, 2);

        let jobs = jobs_sorted(&repo);
        assert_eq!(jobs.len(), 2, "{first} first: {jobs:?}");
        assert!(jobs.iter().all(|j| j.email_message_id.as_deref() == Some(first)), "{first} first: {jobs:?}");
        let same = same_as_earlier(&repo, second);
        assert_eq!(same, jobs.iter().map(|j| (j.id, first.to_string())).collect::<Vec<_>>(), "{first} first");
        assert_eq!(repo.get_processed_mail(second).unwrap().unwrap().jobs_json, "[]");
    }
}

/// P18.18 (T7): the forward's record fails after its links were found to be
/// the original's (a crash before `processed_mail`). The next reading finds
/// them the same way: no job, one record with the same list.
#[tokio::test]
async fn a_crash_before_the_forward_is_recorded_queues_nothing_on_the_next_reading() {
    let (dir, repo) = story_repo();
    let source = FakeSource::with(vec![original()]);
    let watcher = watcher_at(test_config(), repo.clone(), source.clone());
    watcher.poll_once().await.unwrap();
    let before = jobs_sorted(&repo);

    break_mail_record(&dir);
    source.arrive(forwarded());
    assert_eq!(watcher.poll_once().await.unwrap().retrying, 1);
    assert!(repo.get_processed_mail(FORWARD).unwrap().is_none());
    mend_mail_record(&dir);
    assert_eq!(watcher.poll_once().await.unwrap().processed, 1);

    assert_eq!(jobs_sorted(&repo).len(), 2);
    assert_eq!(repo.get_processed_mail(FORWARD).unwrap().unwrap().jobs_json, "[]");
    let ids: Vec<i64> = same_as_earlier(&repo, FORWARD).into_iter().map(|(id, _)| id).collect();
    assert_eq!(ids, before.iter().map(|j| j.id).collect::<Vec<_>>());
}

/// P18.18 (T8): the original's record fails after its jobs were made; on the
/// next poll the original is read again with the forward behind it. The
/// original's re-read finds its own jobs (never "the same as an earlier
/// mail": a mail is never its own earlier copy) and the forward finds them as
/// the original's: 2 jobs in all.
/// The gap left (fail-open): were the forward read while the original is
/// still unrecorded, it has no origin to match, and a link in MANUAL_DOWNLOAD
/// would get a second card. Never a lost video.
#[tokio::test]
async fn a_crash_before_the_original_is_recorded_makes_no_second_job() {
    let (dir, repo) = story_repo();
    let source = FakeSource::with(vec![original()]);
    let watcher = watcher_at(test_config(), repo.clone(), source.clone());
    break_mail_record(&dir);
    assert_eq!(watcher.poll_once().await.unwrap().retrying, 1);
    let before = jobs_sorted(&repo);
    assert_eq!(before.len(), 2);

    mend_mail_record(&dir);
    source.arrive(forwarded());
    assert_eq!(watcher.poll_once().await.unwrap().processed, 2);

    let jobs = jobs_sorted(&repo);
    assert_eq!(jobs.len(), 2, "{jobs:?}");
    let mut own = recorded_ids(&repo, ORIGINAL);
    own.sort_unstable();
    assert_eq!(own, before.iter().map(|j| j.id).collect::<Vec<_>>());
    assert!(same_as_earlier(&repo, ORIGINAL).is_empty(), "the re-read took its own links for another mail's");
    assert_eq!(same_as_earlier(&repo, FORWARD).len(), 2);
}

/// P18.18 (T9, D2): a forwarded attached video of the same name and size as
/// the original's is not queued or downloaded again; one of another size is.
#[tokio::test]
async fn a_reforwarded_attachment_is_not_downloaded_again() {
    let (dir, repo) = story_repo();
    let mut first = mail_with_video("m1");
    first.received_at = Some(test_now() - Duration::minutes(50));
    let source = FakeSource::with(vec![first]);
    let watcher = watcher_at(test_config(), repo.clone(), source.clone()).with_attachments_dir(dir.path().join("attachments"));
    watcher.poll_once().await.unwrap();
    let original_job = jobs_sorted(&repo)[0].id;

    let forward = |id: &str, size: u64| {
        let mut m = mail(
            id,
            "Πρ: Βίντεο από το λιμάνι",
            "Δείτε το συνημμένο.\n\nΑπό: Anna Papadaki <a.papadaki@example.gr>\nΣτάλθηκε: Πέμπτη\nΠρος: desk@example.test\nΘέμα: Βίντεο από το λιμάνι\n",
        );
        m.from_address = "k.dimitriou@example.gr".into();
        m.received_at = Some(test_now() - Duration::minutes(40));
        m.attachments = vec![AttachmentMeta {
            id: format!("att/{id}="),
            name: "limani_kataplous.MP4".into(),
            content_type: "video/mp4".into(),
            size,
        }];
        m
    };
    source.arrive(forward("m2", 11));
    assert_eq!(watcher.poll_once().await.unwrap().processed, 1);
    assert_eq!(jobs_sorted(&repo).len(), 1, "the forwarded attachment was queued again");
    assert_eq!(source.downloads.load(std::sync::atomic::Ordering::SeqCst), 1, "downloaded again");
    assert_eq!(same_as_earlier(&repo, "<m2@example.gr>"), vec![(original_job, "<m1@example.gr>".to_string())]);

    source.arrive(forward("m3", 12));
    assert_eq!(watcher.poll_once().await.unwrap().processed, 1);
    let jobs = jobs_sorted(&repo);
    assert_eq!(jobs.len(), 2, "another file of the same name was not queued");
    assert_eq!(jobs[1].email_message_id.as_deref(), Some("<m3@example.gr>"));
    assert!(same_as_earlier(&repo, "<m3@example.gr>").is_empty());
}

/// P18.18 (T10): «Επεξεργασία κανονικά» of a forward queues as before, with
/// URL dedup only: the operator asked for it.
#[tokio::test]
async fn an_operators_reading_of_a_forward_queues_as_before() {
    let (_d, repo, _) = forward_after(|repo, jobs| {
        repo.update_job_status(job_for(jobs, STORY_VIDEO), JobStatus::RequiresReview, None, None, None).unwrap();
    })
    .await;
    assert_eq!(jobs_sorted(&repo).len(), 2);
    // The forward is still in the mailbox, under its provider id.
    let source = FakeSource::with(vec![forwarded()]);
    let watcher = watcher_at(test_config(), repo.clone(), source.clone());
    repo.request_mail_reprocess(FORWARD, "it@station.test").unwrap();
    assert_eq!(watcher.poll_once().await.unwrap().reprocessed, 1);

    let new: Vec<String> =
        jobs_sorted(&repo).into_iter().filter(|j| j.email_message_id.as_deref() == Some(FORWARD)).map(|j| j.url).collect();
    assert_eq!(new, vec![STORY_VIDEO.to_string(), STORY_LOCKER.to_string()]);
    assert!(same_as_earlier(&repo, FORWARD).is_empty());
}

/// P18.18 review C1: a colleague forwards a journalist's mail and names
/// himself in it (the subject «ΓΙΑ ΔΗΜΗΤΡΙΟΥ», or «ΣΤΟ ΟΝΟΜΑ ΜΟΥ» in the body):
/// the parser gives it to him, so it is his story too. Each link becomes a
/// job of his own, marked as the same video as hers, nothing shown as
/// skipped; whether her jobs are still queued (C1 d) or delivered (C1 a/b).
/// The same forward with a plain subject queues nothing (T1, C1 c).
/// Negative control: `in_origin` without the `!named` condition skips both
/// links and he gets nothing.
#[tokio::test]
async fn a_colleague_who_names_himself_in_a_forward_gets_the_videos() {
    // P18.27: «ΓΙΑ DHMHTRIOY» in his own text names him too (BodyFor).
    // Negative control: without `BodyFor` in the watcher's `named` those
    // cases get no jobs.
    for (how, delivered) in
        [("subject", true), ("subject", false), ("body", true), ("body", false), ("body-for", true), ("body-for", false)]
    {
        let (_d, repo) = story_repo();
        let source = FakeSource::with(vec![original()]);
        let watcher = watcher_at(test_config(), repo.clone(), source.clone());
        watcher.poll_once().await.unwrap();
        let hers = jobs_sorted(&repo);
        if delivered {
            for j in &hers {
                repo.update_job_status(j.id, JobStatus::Completed, None, None, None).unwrap();
            }
        }
        let mut forward = forwarded();
        if how == "subject" {
            forward.subject = "Πρ: ΣΕΙΣΜΟΣ ΣΤΟ ΗΡΑΚΛΕΙΟ ΓΙΑ ΔΗΜΗΤΡΙΟΥ".into();
        } else if how == "body-for" {
            forward.body_text = forward.body_text.replacen("Το είδατε;", "ΓΙΑ DHMHTRIOY", 1);
            assert!(forward.body_text.contains("ΓΙΑ DHMHTRIOY"));
        } else {
            forward.body_text = forward.body_text.replacen("Το είδατε;", "ΣΤΟ ΟΝΟΜΑ ΜΟΥ", 1);
        }
        source.arrive(forward);
        assert_eq!(watcher.poll_once().await.unwrap().processed, 1);

        let his: Vec<omni_core::models::Job> =
            jobs_sorted(&repo).into_iter().filter(|j| j.email_message_id.as_deref() == Some(FORWARD)).collect();
        let case = format!("{how}, delivered {delivered}");
        assert_eq!(his.len(), 2, "{case}: {his:?}");
        for (j, h) in his.iter().zip(&hers) {
            assert_eq!((j.journalist.as_str(), j.url.as_str()), ("DIMITRIOU", h.url.as_str()), "{case}");
            assert_eq!(j.same_video_as, Some(h.id), "{case}");
        }
        assert!(same_as_earlier(&repo, FORWARD).is_empty(), "{case}");
    }
}

/// P18.27 review: Kostas Dimitriou forwards Anna Papadaki's story and writes
/// «ΓΙΑ STAYRAKAKH» above it: the jobs are Maria Stavrakaki's, each marked as
/// the same video as Anna's.
#[tokio::test]
async fn a_forward_with_gia_a_third_colleague_goes_to_her() {
    let (_d, repo) = story_repo();
    repo.save_journalist("STAVRAKAKI", "Maria Stavrakaki", &["m.stavrakaki@example.gr".into()], 0).unwrap();
    let source = FakeSource::with(vec![original()]);
    let watcher = watcher_at(test_config(), repo.clone(), source.clone());
    watcher.poll_once().await.unwrap();
    let hers = jobs_sorted(&repo);
    let mut forward = forwarded();
    forward.body_text = forward.body_text.replacen("Το είδατε;", "ΓΙΑ STAYRAKAKH", 1);
    assert!(forward.body_text.contains("ΓΙΑ STAYRAKAKH"));
    source.arrive(forward);
    assert_eq!(watcher.poll_once().await.unwrap().processed, 1);
    let theirs: Vec<omni_core::models::Job> =
        jobs_sorted(&repo).into_iter().filter(|j| j.email_message_id.as_deref() == Some(FORWARD)).collect();
    assert_eq!(theirs.len(), 2, "{theirs:?}");
    for (j, h) in theirs.iter().zip(&hers) {
        assert_eq!((j.journalist.as_str(), j.url.as_str()), ("STAVRAKAKI", h.url.as_str()));
        assert_eq!(j.same_video_as, Some(h.id));
    }
}

const PRESS_VIDEO: &str = "https://www.youtube.com/watch?v=Press0001";

/// A press office's mail (not on the roster) as one journalist forwards it.
fn press_forward(id: &str, from: &str, minutes_ago: i64) -> InboundMail {
    let mut m = mail(
        id,
        "Fw: ΔΕΛΤΙΟ ΤΥΠΟΥ ΛΙΜΑΝΙ",
        &format!(
            "Για το δελτίο.\n\nFrom: Press Office <press@office.example.test>\nSent: Thursday\nTo: news@office.example.test\n\
             Subject: ΔΕΛΤΙΟ ΤΥΠΟΥ ΛΙΜΑΝΙ\n\n{PRESS_VIDEO}\n"
        ),
    );
    m.from_address = from.into();
    m.received_at = Some(test_now() - Duration::minutes(minutes_ago));
    m
}

/// P18.18 review B1 (a): a press office not on the roster mails two
/// journalists and each forwards it to the desk. The origin is the same, but
/// it names no journalist and the two forwards resolve to different people:
/// each gets the video under their own name, nothing shown as skipped.
/// Negative control: `earlier_job` taking every earlier job as ours (the
/// owner condition dropped) leaves the second forward with no job.
#[tokio::test]
async fn two_journalists_forwarding_one_press_mail_each_get_the_video() {
    let (_d, repo) = story_repo();
    let source = FakeSource::with(vec![press_forward("pa", "a.papadaki@example.gr", 50)]);
    let watcher = watcher_at(test_config(), repo.clone(), source.clone());
    watcher.poll_once().await.unwrap();
    let anna = jobs_sorted(&repo);
    assert_eq!((anna.len(), anna[0].journalist.as_str()), (1, "PAPADAKI"));
    repo.update_job_status(anna[0].id, JobStatus::Completed, None, None, None).unwrap();
    source.arrive(press_forward("pb", "k.dimitriou@example.gr", 40));
    assert_eq!(watcher.poll_once().await.unwrap().processed, 1);

    let jobs = jobs_sorted(&repo);
    let who: Vec<&str> = jobs.iter().map(|j| j.journalist.as_str()).collect();
    assert_eq!(who, vec!["PAPADAKI", "DIMITRIOU"], "{jobs:?}");
    assert!(same_as_earlier(&repo, "<pb@example.gr>").is_empty());
    assert_eq!(jobs[1].same_video_as, Some(anna[0].id));
}

/// P18.18 review B1 (c): the desk forwards a journalist's forward of a press
/// mail after hers was taken in. The deepest origin is the press office, not
/// on the roster, but the desk's forward resolves to her, the journalist of
/// the earlier job: nothing new.
#[tokio::test]
async fn a_desk_forward_of_a_journalists_forward_of_a_press_mail_queues_nothing() {
    let (_d, repo) = story_repo();
    let source = FakeSource::with(vec![press_forward("pa", "a.papadaki@example.gr", 50)]);
    let watcher = watcher_at(test_config(), repo.clone(), source.clone());
    watcher.poll_once().await.unwrap();
    let anna = jobs_sorted(&repo);
    repo.update_job_status(anna[0].id, JobStatus::RequiresReview, None, None, None).unwrap();

    let mut chain = mail(
        "pc",
        "Fw: Fw: ΔΕΛΤΙΟ ΤΥΠΟΥ ΛΙΜΑΝΙ",
        &format!(
            "Δείτε το.\n\nFrom: Anna Papadaki <a.papadaki@example.gr>\nSent: Thursday\nTo: desk@example.test\n\
             Subject: Fw: ΔΕΛΤΙΟ ΤΥΠΟΥ ΛΙΜΑΝΙ\n\nΓια το δελτίο.\n\n\
             From: Press Office <press@office.example.test>\nSent: Thursday\nTo: news@office.example.test\n\
             Subject: ΔΕΛΤΙΟ ΤΥΠΟΥ ΛΙΜΑΝΙ\n\n{PRESS_VIDEO}\n"
        ),
    );
    chain.from_address = "editor@example.test".into();
    chain.received_at = Some(test_now() - Duration::minutes(40));
    source.arrive(chain);
    assert_eq!(watcher.poll_once().await.unwrap().processed, 1);

    assert_eq!(jobs_sorted(&repo).len(), 1, "{:?}", jobs_sorted(&repo));
    assert_eq!(same_as_earlier(&repo, "<pc@example.gr>"), vec![(anna[0].id, "<pa@example.gr>".to_string())]);
}

/// P18.18 review B1 (d): a sender not on the roster sends the same mail
/// again; both copies resolve to the same journalist: nothing new.
#[tokio::test]
async fn a_resend_by_an_outside_sender_for_the_same_journalist_queues_nothing() {
    let (_d, repo) = story_repo();
    let stringer = |id: &str, minutes_ago: i64| {
        let mut m = mail(id, "ΒΙΝΤΕΟ ΓΙΑ ΠΑΠΑΔΑΚΗ", "https://www.youtube.com/watch?v=Stringer01");
        m.from_address = "stringer@outside.example.test".into();
        m.received_at = Some(test_now() - Duration::minutes(minutes_ago));
        m
    };
    let source = FakeSource::with(vec![stringer("s1", 50)]);
    let watcher = watcher_at(test_config(), repo.clone(), source.clone());
    watcher.poll_once().await.unwrap();
    let first = jobs_sorted(&repo);
    assert_eq!((first.len(), first[0].journalist.as_str()), (1, "PAPADAKI"), "{first:?}");
    repo.update_job_status(first[0].id, JobStatus::RequiresReview, None, None, None).unwrap();
    source.arrive(stringer("s2", 40));
    assert_eq!(watcher.poll_once().await.unwrap().processed, 1);

    assert_eq!(jobs_sorted(&repo).len(), 1);
    assert_eq!(same_as_earlier(&repo, "<s2@example.gr>"), vec![(first[0].id, "<s1@example.gr>".to_string())]);
}

/// P18.18 review B3: the original's record fails while the forward is taken
/// in (and makes jobs of its own, the original's being in review). On the
/// original's next reading its own jobs win: they stay in its record, and
/// nothing of it is shown as the same as the forward's.
/// Negative control: the earlier-copy check before the own-job check in
/// `enqueue_parsed` lists the original's links as the forward's.
#[tokio::test]
async fn a_mails_own_jobs_win_over_an_earlier_copys() {
    let (dir, repo) = story_repo();
    let conn = rusqlite::Connection::open(dir.path().join("omni.db")).unwrap();
    conn.execute_batch(&format!(
        "CREATE TRIGGER b3_no_record BEFORE INSERT ON processed_mail WHEN NEW.internet_message_id = '{ORIGINAL}'
         BEGIN SELECT RAISE(ABORT, 'disk I/O error'); END;"
    ))
    .unwrap();
    let source = FakeSource::with(vec![original()]);
    let watcher = watcher_at(test_config(), repo.clone(), source.clone());
    assert_eq!(watcher.poll_once().await.unwrap().retrying, 1);
    let own = jobs_sorted(&repo);
    for j in &own {
        repo.update_job_status(j.id, JobStatus::RequiresReview, None, None, None).unwrap();
    }
    source.arrive(forwarded());
    let r = watcher.poll_once().await.unwrap();
    assert_eq!((r.processed, r.retrying), (1, 1), "{r:?}");
    let forward_jobs: Vec<i64> =
        jobs_sorted(&repo).into_iter().filter(|j| j.email_message_id.as_deref() == Some(FORWARD)).map(|j| j.id).collect();
    assert_eq!(forward_jobs.len(), 2, "the forward made jobs of its own");

    conn.execute_batch("DROP TRIGGER b3_no_record;").unwrap();
    assert_eq!(watcher.poll_once().await.unwrap().processed, 1);
    let mut ids = recorded_ids(&repo, ORIGINAL);
    ids.sort_unstable();
    assert_eq!(ids, own.iter().map(|j| j.id).collect::<Vec<_>>());
    assert!(same_as_earlier(&repo, ORIGINAL).is_empty(), "{:?}", same_as_earlier(&repo, ORIGINAL));
    assert_eq!(jobs_sorted(&repo).len(), 4);
}

/// A video attached to a mail.
fn attached(id: &str, name: &str, size: u64) -> AttachmentMeta {
    AttachmentMeta { id: id.into(), name: name.into(), content_type: "video/mp4".into(), size }
}

/// P18.18 review B4 (b): the forward adds a video attached of its own (a new
/// name and size): that is a job; the original's links are not.
/// Negative control: the attachment check skipping whenever an earlier copy
/// has an attachment (name and size ignored) leaves it with no job.
#[tokio::test]
async fn a_forward_with_a_new_attached_video_queues_only_that_video() {
    let (dir, repo) = story_repo();
    let mut first = original();
    first.attachments = vec![attached("a49", "seismos.mp4", 11)];
    let source = FakeSource::with(vec![first]);
    let watcher = watcher_at(test_config(), repo.clone(), source.clone()).with_attachments_dir(dir.path().join("attachments"));
    watcher.poll_once().await.unwrap();
    assert_eq!(jobs_sorted(&repo).len(), 3);

    let mut forward = forwarded();
    forward.attachments = vec![attached("a50", "zimies_limani.mp4", 99)];
    source.arrive(forward);
    assert_eq!(watcher.poll_once().await.unwrap().processed, 1);

    let new: Vec<omni_core::models::Job> =
        jobs_sorted(&repo).into_iter().filter(|j| j.email_message_id.as_deref() == Some(FORWARD)).collect();
    assert_eq!(new.len(), 1, "{new:?}");
    assert_eq!(new[0].url, "attachment://fixture-50@example.gr/a50");
    assert_eq!(same_as_earlier(&repo, FORWARD).len(), 2);
    assert_eq!(source.downloads.load(std::sync::atomic::Ordering::SeqCst), 2);
}

/// P18.18 review B4 (c): the forward carries the original's attached video
/// (same name and size, another id) and a second one: only the second is a job.
#[tokio::test]
async fn a_forward_with_the_same_and_a_second_attachment_queues_only_the_second() {
    let (dir, repo) = story_repo();
    let mut first = mail_with_video("m1");
    first.received_at = Some(test_now() - Duration::minutes(50));
    let source = FakeSource::with(vec![first]);
    let watcher = watcher_at(test_config(), repo.clone(), source.clone()).with_attachments_dir(dir.path().join("attachments"));
    watcher.poll_once().await.unwrap();
    let original_job = jobs_sorted(&repo)[0].id;

    let mut forward = mail(
        "m2",
        "Πρ: Βίντεο από το λιμάνι",
        "Και ένα ακόμη.\n\nΑπό: Anna Papadaki <a.papadaki@example.gr>\nΣτάλθηκε: Πέμπτη\nΠρος: desk@example.test\nΘέμα: Βίντεο από το λιμάνι\n",
    );
    forward.from_address = "k.dimitriou@example.gr".into();
    forward.received_at = Some(test_now() - Duration::minutes(40));
    forward.attachments = vec![attached("att/2=", "limani_kataplous.MP4", 11), attached("att/3=", "limani_apo_psila.mp4", 20)];
    source.arrive(forward);
    assert_eq!(watcher.poll_once().await.unwrap().processed, 1);

    let new: Vec<String> =
        jobs_sorted(&repo).into_iter().filter(|j| j.email_message_id.as_deref() == Some("<m2@example.gr>")).map(|j| j.url).collect();
    assert_eq!(new, vec!["attachment://m2@example.gr/att/3=".to_string()]);
    assert_eq!(same_as_earlier(&repo, "<m2@example.gr>"), vec![(original_job, "<m1@example.gr>".to_string())]);
}

/// P18.18 review B4 (e): a forward whose old links the editor removed and
/// that carries only new ones (and a new attached video): every one is a
/// job, nothing is shown as the same as the earlier mail.
#[tokio::test]
async fn a_forward_with_only_new_items_queues_them_all() {
    let (dir, repo) = story_repo();
    let source = FakeSource::with(vec![original()]);
    let watcher = watcher_at(test_config(), repo.clone(), source.clone()).with_attachments_dir(dir.path().join("attachments"));
    watcher.poll_once().await.unwrap();

    let mut forward = forwarded();
    let header_end = forward.body_text.find("1. ΣΕΙΣΜΟΣ").unwrap();
    forward.body_text.truncate(header_end);
    forward.body_text.push_str("1. ΝΕΑ ΠΛΑΝΑ\nhttps://www.youtube.com/watch?v=Fresh0001\n\n2. ΔΗΛΩΣΕΙΣ\nhttps://we.tl/t-Fresh0002\n");
    forward.attachments = vec![attached("a50", "diloseis.mp4", 42)];
    source.arrive(forward);
    assert_eq!(watcher.poll_once().await.unwrap().processed, 1);

    let new: Vec<String> =
        jobs_sorted(&repo).into_iter().filter(|j| j.email_message_id.as_deref() == Some(FORWARD)).map(|j| j.url).collect();
    assert_eq!(new.len(), 3, "{new:?}");
    assert!(new.contains(&"https://www.youtube.com/watch?v=Fresh0001".to_string()));
    assert!(new.contains(&"https://we.tl/t-Fresh0002".to_string()));
    assert!(new.contains(&"attachment://fixture-50@example.gr/a50".to_string()));
    assert!(same_as_earlier(&repo, FORWARD).is_empty());
}

/// P21.1: every job of one mail shares the mail's folder, named by its subject
/// without `FW:`, and the day it arrived (local time); a mail with no received
/// time takes today's local date. The next mail of the day is `02`.
#[tokio::test]
async fn the_jobs_of_a_mail_share_one_numbered_folder_and_the_mails_day() {
    let (_dir, repo) = repo();
    let mut first = mail("m1", "FW: Επίθεση στη Ριαζάν", BODY);
    first.received_at = Some(test_now() - Duration::minutes(5));
    let second = mail("m2", "ΘΕΜΑΤΑ", "1. ΣΕΙΣΜΟΣ\nhttps://www.youtube.com/watch?v=w0003");
    assert!(second.received_at.is_none());
    let source = FakeSource::with(vec![first.clone(), second]);
    let watcher = watcher_at(test_config(), repo.clone(), source.clone());
    watcher.poll_once().await.unwrap();

    let mut jobs = repo.get_all_jobs().unwrap();
    jobs.sort_by_key(|j| j.id);
    let of = |key: &str| jobs.iter().filter(|j| j.email_message_id.as_deref() == Some(key)).collect::<Vec<_>>();
    let m1 = of("<m1@example.gr>");
    assert_eq!(m1.len(), 2, "two links, two jobs");
    let arrived = first.received_at.unwrap().with_timezone(&chrono::Local).date_naive();
    for j in &m1 {
        assert_eq!(j.mail_folder.as_deref(), Some("01_EPITHESI_STI_RIAZAN"), "{}", j.slug);
        assert_eq!(j.mail_day, Some(arrived), "{}", j.slug);
    }
    let m2 = of("<m2@example.gr>");
    assert_eq!(m2.len(), 1);
    assert_eq!(m2[0].mail_day, Some(chrono::Local::now().date_naive()), "no received time: today's local date");
    if m2[0].mail_day == Some(arrived) {
        assert_eq!(m2[0].mail_folder.as_deref(), Some("02_THEMATA"));
    } else {
        assert_eq!(m2[0].mail_folder.as_deref(), Some("01_THEMATA"), "a run across midnight");
    }
}

/// P21.4b: a mail job stores where its keyword came from, so the worker can
/// later name it from its page's title only when its link (or nothing) named
/// it. A job a person queues stores nothing and is never renamed.
#[tokio::test]
async fn a_mail_job_stores_where_its_keyword_came_from() {
    let (_dir, repo) = repo();
    let link_only = mail("m1", "Fw:", "1.\nhttps://www.portal.example/world/fortigo-tonon-epese-sto-pouket");
    let titled = mail("m2", "ΘΕΜΑΤΑ", "1. ΣΕΙΣΜΟΣ ΣΤΗ ΣΗΤΕΙΑ\nhttps://www.youtube.com/watch?v=w0451");
    let source = FakeSource::with(vec![link_only, titled]);
    let watcher = watcher_at(test_config(), repo.clone(), source.clone());
    watcher.poll_once().await.unwrap();

    let jobs = repo.get_all_jobs().unwrap();
    let of = |key: &str| jobs.iter().find(|j| j.email_message_id.as_deref() == Some(key)).unwrap();
    let url_named = of("<m1@example.gr>");
    assert_eq!(url_named.keyword_source.as_deref(), Some("url"), "{}", url_named.slug);
    let numbered = of("<m2@example.gr>");
    assert_eq!(numbered.keyword_source.as_deref(), Some("title"), "{}", numbered.slug);

    let by_hand = repo
        .enqueue(
            &omni_core::models::NewJob::new("https://www.portal.example/world/other-story", "01_PAPADAKI_OTHER", "PAPADAKI"),
            omni_core::repository::DEFAULT_DEDUP_WINDOW_HOURS,
        )
        .unwrap()
        .job_id();
    assert_eq!(repo.get_job(by_hand).unwrap().unwrap().keyword_source, None, "a person's job is never renamed");
}

/// P22.1: what the mail's headers and its whole text say is stored with it,
/// on a normal record and on an ignored one. The request here is past the
/// start of the text the list reads.
/// Negative control: without `bulk: mail.is_bulk()` the first check fails.
#[tokio::test]
async fn a_mail_is_stored_with_whether_it_is_bulk_and_asks() {
    let (_dir, repo) = repo();
    let long = format!("{}\nΣτείλτε το βίντεο", "Δελτίο τύπου ".repeat(500));
    let mut list = mail("list1", "Weekly", &long);
    list.from_address = "news@letter.example".into();
    list.auto_generated = true;
    let mut pin = mail("pin2", "Ideas", "New pins for you");
    pin.from_address = "recommendations@explore.pinterest.com".into();
    pin.list_unsubscribe = true;
    let person = mail("p1", "Τίτλοι", "Καλημέρα");
    let source = FakeSource::with(vec![list, pin, person]);
    watcher_at(test_config(), repo.clone(), source.clone()).poll_once().await.unwrap();
    let got = |key: &str| {
        let row = repo.get_processed_mail(key).unwrap().unwrap();
        let s = omni_email::mail_view::MailParseSummary::stored(&row).unwrap();
        (row.outcome, s.bulk, s.asks)
    };
    assert_eq!(got("<list1@example.gr>"), ("NO_LINKS".into(), true, Some(true)));
    assert_eq!(got("<pin2@example.gr>"), ("IGNORED".into(), true, Some(false)));
    assert_eq!(got("<p1@example.gr>"), ("NO_LINKS".into(), false, Some(false)));
}

// ---------------------------------------------------------------------------
// P25.10: a failed attachment download is tried again.
// ---------------------------------------------------------------------------

/// The watcher these tests use: attachments under `dir`, time from `clock`.
fn attachment_watcher(dir: &tempfile::TempDir, repo: &Repository, source: &Arc<FakeSource>, clock: &Clock) -> EmailWatcher {
    watcher_at(test_config(), repo.clone(), source.clone())
        .with_attachments_dir(dir.path().join("attachments"))
        .with_clock(clock.reader())
}

fn only_job(repo: &Repository) -> omni_core::models::Job {
    let jobs = jobs_sorted(repo);
    assert_eq!(jobs.len(), 1, "{jobs:?}");
    jobs.into_iter().next().unwrap()
}

/// Two mails with a video each; another file, or the second would be a re-send of the first.
fn two_mails_with_video() -> Vec<InboundMail> {
    let mut second = mail_with_video("m2");
    second.attachments[0].name = "diloseis.mp4".into();
    vec![mail_with_video("m1"), second]
}

/// `job` has the whole file and a worker really gets it now.
fn assert_released(repo: &Repository, id: i64) {
    let job = repo.get_job(id).unwrap().unwrap();
    assert_eq!((job.status, job.not_before), (JobStatus::Pending, None), "{job:?}");
    assert_eq!((job.error_code.as_deref(), job.error_message.as_deref()), (None, None));
    assert_eq!(std::fs::read_to_string(job.source_path.expect("source_path recorded")).unwrap(), "video att/1+x=");
    assert_eq!(repo.lease_job("w", 600).unwrap().map(|j| j.id), Some(id), "the job is not leasable");
}

/// 1 KEY: the connection drops once. The job waits for its next try, the mail
/// is processed, nothing is downloaded before the time, and the next try gives
/// the job its file.
#[tokio::test]
async fn a_dropped_attachment_download_is_tried_again() {
    let (dir, repo) = repo();
    let source = FakeSource::with(vec![mail_with_video("m1")]);
    source.download_script.lock().unwrap().push_back(DownloadFault::Dropped);
    let clock = Clock::new();
    let watcher = attachment_watcher(&dir, &repo, &source, &clock);

    assert_eq!(watcher.poll_once().await.unwrap().processed, 1);
    let job = only_job(&repo);
    assert_eq!((job.status, job.source_path.as_deref(), job.error_code.as_deref()), (JobStatus::ManualDownload, None, None));
    assert!(job.not_before.is_some(), "the failed download is not tried again");
    assert_eq!(repo.get_processed_mail("<m1@example.gr>").unwrap().unwrap().outcome, "JOBS");

    clock.advance(Duration::seconds(50));
    watcher.poll_once().await.unwrap();
    assert_eq!(downloads(&source), 1, "tried before its time");

    clock.advance(Duration::seconds(20));
    watcher.poll_once().await.unwrap();
    assert_released(&repo, job.id);
    clock.advance(Duration::minutes(30));
    watcher.poll_once().await.unwrap();
    assert_eq!(downloads(&source), 2);
}

/// 2: the wait lives on the job: a new watcher over the same database (a
/// restart) goes on with it.
#[tokio::test]
async fn a_restart_goes_on_with_the_attachments_that_wait() {
    let (dir, repo) = repo();
    let source = FakeSource::with(vec![mail_with_video("m1")]);
    source.download_script.lock().unwrap().push_back(DownloadFault::Dropped);
    let clock = Clock::new();
    attachment_watcher(&dir, &repo, &source, &clock).poll_once().await.unwrap();
    let id = only_job(&repo).id;

    let watcher = attachment_watcher(&dir, &repo, &source, &clock);
    watcher.poll_once().await.unwrap();
    assert_eq!(downloads(&source), 1, "tried before its time");
    clock.advance(Duration::seconds(70));
    watcher.poll_once().await.unwrap();
    assert_released(&repo, id);
    assert_eq!(downloads(&source), 2);
}

/// `job` was given to a person: the code, the text, and no further try.
fn assert_final(repo: &Repository, id: i64, text: &str) {
    let job = repo.get_job(id).unwrap().unwrap();
    assert_eq!((job.status, job.error_code.as_deref(), job.not_before), (JobStatus::ManualDownload, Some("MANUAL_DOWNLOAD"), None), "{job:?}");
    assert!(job.source_path.is_none());
    assert!(job.error_message.as_deref().unwrap_or_default().contains(text), "{:?}", job.error_message);
    let events = repo.get_job_events(id, 50).unwrap();
    assert!(events.iter().any(|e| e.level == "WARN" && e.message.contains(text)), "{events:?}");
}

/// 3: an attachment that fails for longer than the retry limit is given to a
/// person and never downloaded again. Its tries are spaced further apart.
#[tokio::test]
async fn an_attachment_that_fails_past_the_limit_is_left_to_a_person() {
    let (dir, repo) = repo();
    let source = FakeSource::with(vec![mail_with_video("m1")]);
    *source.download_fault.lock().unwrap() = Some(DownloadFault::Dropped);
    let clock = Clock::new();
    let watcher = attachment_watcher(&dir, &repo, &source, &clock);
    for _ in 0..119 {
        watcher.poll_once().await.unwrap();
        assert!(only_job(&repo).not_before.is_some(), "ended within the limit");
        clock.advance(Duration::minutes(1));
    }
    let tries = downloads(&source);
    assert!((10..=20).contains(&tries), "{tries} tries in two hours");

    *source.download_fault.lock().unwrap() = None;
    clock.advance(Duration::minutes(2));
    watcher.poll_once().await.unwrap();
    assert_final(&repo, only_job(&repo).id, "for over 120 min; download it from the mail by hand");
    clock.advance(Duration::minutes(30));
    watcher.poll_once().await.unwrap();
    assert_eq!(downloads(&source), tries, "downloaded after the limit");
}

/// 3b: the limit also ends the wait while the mailbox does not even list.
#[tokio::test]
async fn the_limit_ends_the_wait_while_the_mailbox_does_not_answer() {
    let (dir, repo) = repo();
    let source = FakeSource::with(vec![mail_with_video("m1")]);
    source.download_script.lock().unwrap().push_back(DownloadFault::Dropped);
    let clock = Clock::new();
    let watcher = attachment_watcher(&dir, &repo, &source, &clock);
    watcher.poll_once().await.unwrap();

    source.fail_listing.store(true, std::sync::atomic::Ordering::SeqCst);
    clock.advance(Duration::minutes(119));
    watcher.poll_once().await.unwrap_err();
    assert!(only_job(&repo).not_before.is_some(), "ended within the limit");
    clock.advance(Duration::minutes(2));
    watcher.poll_once().await.unwrap_err();
    assert_final(&repo, only_job(&repo).id, "for over 120 min");
    assert_eq!(downloads(&source), 1);
}

/// 4: a refusal, or a file too large for the line, is final after one download.
#[tokio::test]
async fn a_refused_attachment_is_final_at_once() {
    for fault in [DownloadFault::Refused(FetchError::Status(404)), DownloadFault::TooSlow] {
        let (dir, repo) = repo();
        let source = FakeSource::with(vec![mail_with_video("m1")]);
        *source.download_fault.lock().unwrap() = Some(fault);
        let clock = Clock::new();
        let watcher = attachment_watcher(&dir, &repo, &source, &clock);
        watcher.poll_once().await.unwrap();
        assert_final(&repo, only_job(&repo).id, "download it from the mail by hand");
        clock.advance(Duration::minutes(20));
        watcher.poll_once().await.unwrap();
        assert_eq!(downloads(&source), 1);
    }
}

/// 4b: a busy server is tried again, and never before the time it asked for,
/// at the first failure and at a later one. A refusal at a retry is final.
#[tokio::test]
async fn a_busy_server_is_tried_again_when_it_asked() {
    let (dir, repo) = repo();
    let source = FakeSource::with(vec![mail_with_video("m1")]);
    source.download_script.lock().unwrap().extend([
        DownloadFault::Refused(FetchError::Status(503)),
        DownloadFault::Refused(FetchError::RetryAfter(300)),
        DownloadFault::Refused(FetchError::Status(404)),
    ]);
    let clock = Clock::new();
    let watcher = attachment_watcher(&dir, &repo, &source, &clock);
    watcher.poll_once().await.unwrap();
    assert!(only_job(&repo).not_before.is_some(), "a 503 is final");
    clock.advance(Duration::seconds(70));
    watcher.poll_once().await.unwrap();
    assert_eq!(downloads(&source), 2);
    clock.advance(Duration::seconds(290));
    watcher.poll_once().await.unwrap();
    assert_eq!(downloads(&source), 2, "tried before the server's time");
    clock.advance(Duration::seconds(20));
    watcher.poll_once().await.unwrap();
    assert_eq!(downloads(&source), 3);
    assert_final(&repo, only_job(&repo).id, "404");

    // At the first failure.
    let (dir, repo) = self::repo();
    let source = FakeSource::with(vec![mail_with_video("m1")]);
    source.download_script.lock().unwrap().push_back(DownloadFault::Refused(FetchError::RetryAfter(300)));
    let clock = Clock::new();
    let watcher = attachment_watcher(&dir, &repo, &source, &clock);
    watcher.poll_once().await.unwrap();
    clock.advance(Duration::seconds(290));
    watcher.poll_once().await.unwrap();
    assert_eq!(downloads(&source), 1, "tried before the server's time");
    clock.advance(Duration::seconds(20));
    watcher.poll_once().await.unwrap();
    assert_released(&repo, only_job(&repo).id);
}

/// 5: new mail goes before a retry; a retry that fails neither fails the poll
/// nor stops new mail, and the other waiting attachments wait for a later poll.
#[tokio::test]
async fn new_mail_goes_before_a_retry_and_a_failed_retry_stops_nothing() {
    let (dir, repo) = repo();
    let source = FakeSource::with(two_mails_with_video());
    *source.download_fault.lock().unwrap() = Some(DownloadFault::Dropped);
    let clock = Clock::new();
    let watcher = attachment_watcher(&dir, &repo, &source, &clock);
    watcher.poll_once().await.unwrap();
    assert_eq!((downloads(&source), jobs_sorted(&repo).len()), (2, 2));

    clock.advance(Duration::seconds(70));
    source.arrive(numbered(1));
    let recorded = Arc::new(Mutex::new(Vec::new()));
    let (log, seen) = (recorded.clone(), repo.clone());
    *source.during_download.lock().unwrap() =
        Some(Box::new(move || log.lock().unwrap().push(seen.get_processed_mail("<r1@example.gr>").unwrap().is_some())));
    let r = watcher.poll_once().await.expect("a failed retry failed the poll");
    assert_eq!(r.processed, 1, "{r:?}");
    assert_eq!(*recorded.lock().unwrap(), vec![true], "one retry, after the new mail");

    source.arrive(numbered(2));
    assert_eq!(watcher.poll_once().await.unwrap().processed, 1);
}

/// 6: a job MCR removed is not tried; restored, it goes on.
#[tokio::test]
async fn a_removed_job_is_not_tried_until_it_is_restored() {
    let (dir, repo) = repo();
    let source = FakeSource::with(vec![mail_with_video("m1")]);
    source.download_script.lock().unwrap().push_back(DownloadFault::Dropped);
    let clock = Clock::new();
    let watcher = attachment_watcher(&dir, &repo, &source, &clock);
    watcher.poll_once().await.unwrap();
    let id = only_job(&repo).id;
    repo.remove_job(id).unwrap();
    clock.advance(Duration::seconds(70));
    watcher.poll_once().await.unwrap();
    assert_eq!(downloads(&source), 1, "downloaded for a removed job");

    assert!(repo.restore_job(id).unwrap());
    watcher.poll_once().await.unwrap();
    assert_released(&repo, id);
}

/// 6b: MCR acts on the job while its file downloads: it is not revived when the
/// download works, nor written on when it fails.
#[tokio::test]
async fn a_job_mcr_changes_during_a_retry_is_left_as_it_is() {
    type Act = fn(&Repository, i64);
    let acts: [(&str, Act); 3] = [
        ("cancelled", |r, id| r.update_job_status(id, JobStatus::Cancelled, None, None, None).unwrap()),
        ("done by hand", |r, id| r.update_job_status(id, JobStatus::CompletedManual, None, None, None).unwrap()),
        ("removed", |r, id| assert!(matches!(r.remove_job(id).unwrap(), omni_core::repository::RemoveOutcome::Removed { .. }))),
    ];
    for (what, act) in acts {
        for fault in [None, Some(DownloadFault::Dropped), Some(DownloadFault::Refused(FetchError::Status(404)))] {
            let (dir, repo) = repo();
            let source = FakeSource::with(vec![mail_with_video("m1")]);
            source.download_script.lock().unwrap().push_back(DownloadFault::Dropped);
            let clock = Clock::new();
            let watcher = attachment_watcher(&dir, &repo, &source, &clock);
            watcher.poll_once().await.unwrap();
            let id = only_job(&repo).id;

            *source.download_fault.lock().unwrap() = fault;
            let desk = repo.clone();
            *source.during_download.lock().unwrap() = Some(Box::new(move || act(&desk, id)));
            clock.advance(Duration::seconds(70));
            watcher.poll_once().await.unwrap();
            assert_eq!(downloads(&source), 2);
            let job = repo.get_job(id).unwrap().unwrap();
            assert_ne!(job.status, JobStatus::Pending, "{what}: revived");
            assert_eq!(job.removed_at.is_some(), what == "removed");
            assert_ne!(job.error_code.as_deref(), Some("MANUAL_DOWNLOAD"), "{what}: written on");
            assert!(repo.lease_job("w", 600).unwrap().is_none(), "{what}: a worker got it");

            *source.during_download.lock().unwrap() = None;
            clock.advance(Duration::minutes(15));
            watcher.poll_once().await.unwrap();
            assert_eq!(downloads(&source), 2, "{what}: downloaded again");
        }
    }
}

/// How many jobs have a file: each is a delivery.
fn with_a_file(repo: &Repository) -> Vec<i64> {
    jobs_sorted(repo).iter().filter(|j| j.source_path.is_some()).map(|j| j.id).collect()
}

/// 7 KEY: an operator has the mail read again while its attachment waits, and
/// the retry is due in the same poll. The new job gets the file, the old one is
/// ended: one video, one delivery.
#[tokio::test]
async fn a_mail_read_again_while_its_attachment_waits_gives_one_file() {
    let (dir, repo) = repo();
    let source = FakeSource::with(vec![mail_with_video("m1")]);
    source.download_script.lock().unwrap().push_back(DownloadFault::Dropped);
    let clock = Clock::new();
    let watcher = attachment_watcher(&dir, &repo, &source, &clock);
    watcher.poll_once().await.unwrap();
    let old = only_job(&repo).id;

    clock.advance(Duration::seconds(70));
    repo.request_mail_reprocess("<m1@example.gr>", "it@station.test").unwrap();
    assert_eq!(watcher.poll_once().await.unwrap().reprocessed, 1);
    let new = jobs_sorted(&repo).iter().map(|j| j.id).max().unwrap();
    assert_ne!(new, old, "the re-read made no job of its own");
    assert_eq!((with_a_file(&repo), downloads(&source)), (vec![new], 2), "both jobs got the file");

    clock.advance(Duration::minutes(15));
    watcher.poll_once().await.unwrap();
    assert_final(&repo, old, &format!("is with job #{new}; this one is not tried again"));
    assert_eq!((with_a_file(&repo), downloads(&source)), (vec![new], 2));
}

/// 7b: the re-read's own download fails too: only the newer job is tried on.
#[tokio::test]
async fn of_two_waiting_jobs_of_one_attachment_only_the_newer_is_tried() {
    let (dir, repo) = repo();
    let source = FakeSource::with(vec![mail_with_video("m1")]);
    source.download_script.lock().unwrap().extend([DownloadFault::Dropped, DownloadFault::Dropped]);
    let clock = Clock::new();
    let watcher = attachment_watcher(&dir, &repo, &source, &clock);
    watcher.poll_once().await.unwrap();
    let old = only_job(&repo).id;
    repo.request_mail_reprocess("<m1@example.gr>", "it@station.test").unwrap();
    watcher.poll_once().await.unwrap();
    let new = jobs_sorted(&repo).iter().map(|j| j.id).max().unwrap();
    clock.advance(Duration::seconds(70));
    watcher.poll_once().await.unwrap();
    assert_eq!((with_a_file(&repo), downloads(&source)), (vec![new], 3));
    assert_final(&repo, old, &format!("is with job #{new}; this one is not tried again"));
}

/// The mail's record failed after its attachment did: the job is not tried from
/// a record that does not exist; the next reading of the mail fills it.
#[tokio::test]
async fn a_mail_not_recorded_fills_its_waiting_job_when_it_is_read_again() {
    let (dir, repo) = repo();
    let source = FakeSource::with(vec![mail_with_video("m1")]);
    source.download_script.lock().unwrap().push_back(DownloadFault::Dropped);
    let clock = Clock::new();
    let watcher = attachment_watcher(&dir, &repo, &source, &clock);
    break_mail_record(&dir);
    assert_eq!(watcher.poll_once().await.unwrap().retrying, 1);
    let id = only_job(&repo).id;
    mend_mail_record(&dir);
    assert_eq!(watcher.poll_once().await.unwrap().processed, 1);
    assert_released(&repo, id);
    clock.advance(Duration::seconds(70));
    watcher.poll_once().await.unwrap();
    assert_eq!(downloads(&source), 2);
}

/// 8: a panic in a retry is final for that job; the poll goes on to the next one.
#[tokio::test]
async fn a_panic_in_a_retry_ends_that_job_only() {
    let (dir, repo) = repo();
    let source = FakeSource::with(two_mails_with_video());
    source
        .download_script
        .lock()
        .unwrap()
        .extend([DownloadFault::Dropped, DownloadFault::Dropped, DownloadFault::Panic]);
    let clock = Clock::new();
    let watcher = attachment_watcher(&dir, &repo, &source, &clock);
    watcher.poll_once().await.unwrap();
    let ids: Vec<i64> = jobs_sorted(&repo).iter().map(|j| j.id).collect();
    clock.advance(Duration::seconds(70));
    watcher.poll_once().await.expect("the panic ended the poll");
    assert_final(&repo, ids[0], "download it from the mail by hand");
    assert_released(&repo, ids[1]);
}

/// A stop is heard between two retries, as between two mails.
#[tokio::test]
async fn a_stop_between_two_retries_leaves_the_rest_waiting() {
    let (dir, repo) = repo();
    let source = FakeSource::with(two_mails_with_video());
    source.download_script.lock().unwrap().extend([DownloadFault::Dropped, DownloadFault::Dropped]);
    let clock = Clock::new();
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let watcher = attachment_watcher(&dir, &repo, &source, &clock).with_stop(stop.clone());
    watcher.poll_once().await.unwrap();
    clock.advance(Duration::seconds(70));
    *source.during_download.lock().unwrap() = Some(Box::new(move || stop.store(true, std::sync::atomic::Ordering::SeqCst)));
    watcher.poll_once().await.unwrap();
    assert_eq!((downloads(&source), with_a_file(&repo).len()), (3, 1));
}

/// A mail without a Message-ID: its link names no mail, its key does.
#[tokio::test]
async fn the_attachment_of_a_mail_without_a_message_id_is_tried_again() {
    let (dir, repo) = repo();
    let mut m = mail_with_video("m1");
    m.internet_message_id = String::new();
    let source = FakeSource::with(vec![m]);
    source.download_script.lock().unwrap().push_back(DownloadFault::Dropped);
    let clock = Clock::new();
    let watcher = attachment_watcher(&dir, &repo, &source, &clock);
    watcher.poll_once().await.unwrap();
    clock.advance(Duration::seconds(70));
    watcher.poll_once().await.unwrap();
    assert_released(&repo, only_job(&repo).id);
}

/// 10: a saved mail file is read once: a failure of its attachment is final.
#[tokio::test]
async fn a_saved_mails_attachment_that_fails_is_final_at_once() {
    use omni_email::eml::EmlSource;
    let (dir, repo) = repo();
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/11_attachment_only.eml");
    let source = Arc::new(EmlSource::new([("saved.eml".to_string(), std::fs::read(path).unwrap())]));
    // The attachments' folder is a file: nothing can be saved under it.
    let blocked = dir.path().join("attachments");
    std::fs::write(&blocked, "x").unwrap();
    let watcher = watcher_at(test_config(), repo.clone(), source.clone()).with_attachments_dir(blocked);
    watcher.ingest(&source.fetch_mail("saved.eml").await.unwrap()).await.unwrap();
    let jobs = jobs_sorted(&repo);
    assert_eq!(jobs.len(), 2);
    for j in jobs {
        assert_final(&repo, j.id, "download it from the mail by hand");
    }
}

/// 3c: the limit also ends the wait while the mailbox has no credentials.
#[tokio::test]
async fn the_limit_ends_the_wait_while_the_mailbox_is_not_configured() {
    use omni_email::watcher::{LiveMail, MailSettings};
    let (dir, repo) = repo();
    let source = FakeSource::with(vec![mail_with_video("m1")]);
    source.download_script.lock().unwrap().push_back(DownloadFault::Dropped);
    let clock = Clock::new();
    attachment_watcher(&dir, &repo, &source, &clock).poll_once().await.unwrap();
    let id = only_job(&repo).id;

    source.unconfigured.store(true, std::sync::atomic::Ordering::SeqCst);
    clock.advance(Duration::minutes(121));
    let settings = MailSettings { source: source.clone(), secret_expires: None };
    let live = LiveMail::new(settings.clone());
    let watcher = Arc::new(attachment_watcher(&dir, &repo, &source, &clock).with_live_mail(live.clone()));
    let (stop, rx) = tokio::sync::broadcast::channel(1);
    let looping = tokio::spawn(watcher.start_polling_loop(rx));
    // Saved settings start a round of the loop at once.
    for _ in 0..100 {
        live.replace(settings.clone());
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        if only_job(&repo).not_before.is_none() {
            break;
        }
    }
    stop.send(()).unwrap();
    looping.await.unwrap();
    assert_final(&repo, id, "for over 120 min");
    assert_eq!(downloads(&source), 1);
}

// One attachment, one delivery (P25.10 review): every case below has two jobs of
// one mail for one attachment.

/// The first job of the mail waits for another try; its watcher and clock.
async fn first_waits(dir: &tempfile::TempDir, repo: &Repository) -> (Arc<FakeSource>, Clock, EmailWatcher, i64) {
    let source = FakeSource::with(vec![mail_with_video("m1")]);
    source.download_script.lock().unwrap().push_back(DownloadFault::Dropped);
    let clock = Clock::new();
    let watcher = attachment_watcher(dir, repo, &source, &clock);
    watcher.poll_once().await.unwrap();
    let id = only_job(repo).id;
    (source, clock, watcher, id)
}

/// An operator has the mail read again; the new job, whose first download ends as `fault` says.
async fn read_again(repo: &Repository, source: &FakeSource, watcher: &EmailWatcher, fault: Option<DownloadFault>) -> i64 {
    source.download_script.lock().unwrap().extend(fault);
    let before = jobs_sorted(repo).len();
    repo.request_mail_reprocess("<m1@example.gr>", "it@station.test").unwrap();
    assert_eq!(watcher.poll_once().await.unwrap().reprocessed, 1);
    let jobs = jobs_sorted(repo);
    assert_eq!(jobs.len(), before + 1, "the re-read made no job of its own");
    jobs.last().unwrap().id
}

fn deliver(repo: &Repository, id: i64) {
    assert!(repo.lease_job_by_id(id, "w", 600).unwrap());
    assert!(repo.finish(id, "w", JobStatus::Completed, None, None, Some("X:/out/a.mxf")).unwrap());
}

/// a: a person put the older job's video into Dalet by hand; the newer job,
/// still waiting, is not downloaded.
#[tokio::test]
async fn an_attachment_put_into_dalet_by_hand_is_not_downloaded_for_the_newer_job() {
    let (dir, repo) = repo();
    let (source, clock, watcher, old) = first_waits(&dir, &repo).await;
    let new = read_again(&repo, &source, &watcher, Some(DownloadFault::Dropped)).await;
    watcher.poll_once().await.unwrap();
    assert_final(&repo, old, &format!("is with job #{new}"));
    repo.mark_job_done(old, "mcr").unwrap();
    assert_eq!(repo.get_job(old).unwrap().unwrap().status, JobStatus::CompletedManual);

    clock.advance(Duration::minutes(5));
    watcher.poll_once().await.unwrap();
    assert_eq!((downloads(&source), with_a_file(&repo)), (2, vec![]), "a second file of a video already in Dalet");
    assert_final(&repo, new, &format!("The attachment of this email is with job #{old}; this one is not tried again"));
}

/// b: the newer job is delivered and archived (hidden); the older one, removed
/// meanwhile and then restored, is not downloaded.
#[tokio::test]
async fn a_restored_job_is_not_downloaded_when_the_archived_one_was_delivered() {
    let (dir, repo) = repo();
    let (source, clock, watcher, old) = first_waits(&dir, &repo).await;
    repo.remove_job(old).unwrap();
    let new = read_again(&repo, &source, &watcher, None).await;
    deliver(&repo, new);
    repo.archive_job(new).unwrap();
    assert!(repo.get_job(new).unwrap().unwrap().removed_at.is_some(), "archiving hides it");

    assert!(repo.restore_job(old).unwrap());
    clock.advance(Duration::minutes(30));
    watcher.poll_once().await.unwrap();
    assert_eq!((downloads(&source), with_a_file(&repo)), (2, vec![new]));
    assert_final(&repo, old, &format!("is with job #{new}"));
}

/// c: the newer job is removed, so the older one gets the file; the newer one,
/// restored, is not downloaded too.
#[tokio::test]
async fn a_restored_newer_job_is_not_downloaded_when_the_older_has_the_file() {
    let (dir, repo) = repo();
    let (source, clock, watcher, old) = first_waits(&dir, &repo).await;
    let new = read_again(&repo, &source, &watcher, Some(DownloadFault::Dropped)).await;
    repo.remove_job(new).unwrap();
    clock.advance(Duration::seconds(70));
    watcher.poll_once().await.unwrap();
    assert_eq!(with_a_file(&repo), vec![old]);

    assert!(repo.restore_job(new).unwrap());
    clock.advance(Duration::minutes(5));
    watcher.poll_once().await.unwrap();
    assert_eq!((downloads(&source), with_a_file(&repo)), (3, vec![old]));
    assert_final(&repo, new, &format!("is with job #{old}"));
}

/// d: a person marks the other job done while the retry downloads: the file is
/// not released.
#[tokio::test]
async fn a_job_marked_done_during_the_others_retry_stops_its_release() {
    let (dir, repo) = repo();
    let (source, clock, watcher, old) = first_waits(&dir, &repo).await;
    let new = read_again(&repo, &source, &watcher, Some(DownloadFault::Dropped)).await;
    watcher.poll_once().await.unwrap();
    let desk = repo.clone();
    *source.during_download.lock().unwrap() = Some(Box::new(move || {
        desk.mark_job_done(old, "mcr").unwrap();
    }));
    clock.advance(Duration::minutes(5));
    watcher.poll_once().await.unwrap();
    assert_eq!((downloads(&source), with_a_file(&repo)), (3, vec![]), "released after the video was put into Dalet");
    assert_final(&repo, new, &format!("is with job #{old}"));
}

/// e: an operator who has a delivered mail read again gets a new file at once.
#[tokio::test]
async fn a_delivered_mail_read_again_by_an_operator_downloads_at_once() {
    let (dir, repo) = repo();
    let source = FakeSource::with(vec![mail_with_video("m1")]);
    let watcher = attachment_watcher(&dir, &repo, &source, &Clock::new());
    watcher.poll_once().await.unwrap();
    let old = only_job(&repo).id;
    deliver(&repo, old);
    // Past the window in which the same address is a duplicate.
    let conn = rusqlite::Connection::open(dir.path().join("omni.db")).unwrap();
    conn.execute("UPDATE queue SET created_at = '2020-01-01T00:00:00.000Z', completed_at = '2020-01-01T00:00:00.000Z', delivered_at = '2020-01-01T00:00:00.000Z', updated_at = '2020-01-01T00:00:00.000Z'", []).unwrap();
    let new = read_again(&repo, &source, &watcher, None).await;
    assert_released(&repo, new);
    assert_eq!(downloads(&source), 2);
}

/// f: the mail's record is lost and the system reads the mail again by itself:
/// it finds the oldest job, whose attachment the newer one already has.
#[tokio::test]
async fn a_reading_does_not_fill_a_job_whose_attachment_another_has() {
    let (dir, repo) = repo();
    let (source, _clock, watcher, old) = first_waits(&dir, &repo).await;
    let new = read_again(&repo, &source, &watcher, None).await;
    let conn = rusqlite::Connection::open(dir.path().join("omni.db")).unwrap();
    assert_eq!(conn.execute("DELETE FROM processed_mail", []).unwrap(), 1);
    assert_eq!(watcher.poll_once().await.unwrap().processed, 1);
    assert_eq!((downloads(&source), with_a_file(&repo)), (2, vec![new]), "both jobs got the file");
    assert_final(&repo, old, &format!("is with job #{new}"));
}

/// g: another job that was cancelled, or removed, and never delivered has not
/// the attachment, even with its file on disk: the waiting one is tried.
#[tokio::test]
async fn an_undelivered_cancelled_or_removed_job_does_not_stop_the_retry() {
    for removed in [false, true] {
        let (dir, repo) = repo();
        let (source, clock, watcher, old) = first_waits(&dir, &repo).await;
        let new = read_again(&repo, &source, &watcher, None).await;
        if removed {
            repo.remove_job(new).unwrap();
        } else {
            repo.cancel_job(new).unwrap();
        }
        clock.advance(Duration::seconds(70));
        watcher.poll_once().await.unwrap();
        assert_released(&repo, old);
        assert_eq!(downloads(&source), 3, "removed: {removed}");
    }
}
