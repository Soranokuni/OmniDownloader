//! P18.16 (owner 2026-12-11): mail is read only from today 00:00, local time.
//! After an outage, a restart, an upgrade or on a new install, the watcher
//! never fetches or processes mail received before local midnight. Graph is
//! asked for it (`receivedDateTime ge`), and the watcher checks each mail's
//! received time again, for a source that ignores the filter (this one does).
//!
//! The clock is injected; nothing sleeps. All names are invented.

use anyhow::Result;
use async_trait::async_trait;
use chrono::{DateTime, Duration, NaiveTime, TimeZone, Utc};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use omni_core::config::AppConfig;
use omni_core::repository::Repository;
use omni_email::mail::InboundMail;
use omni_email::source::{MailGone, MailHeader, MailHealth, MailOutcome, MailSource};
use omni_email::watcher::{local_midnight, EmailWatcher};

/// Today at `h:m`, local time, in UTC.
fn today_at(h: u32, m: u32) -> DateTime<Utc> {
    let day = Utc::now().with_timezone(&chrono::Local).date_naive();
    chrono::Local
        .from_local_datetime(&day.and_time(NaiveTime::from_hms_opt(h, m, 0).unwrap()))
        .earliest()
        .unwrap()
        .with_timezone(&Utc)
}

/// A mailbox that filters by change time only, like a source that ignores
/// the received-time bound, and records the bounds it was asked for.
#[derive(Default)]
struct Mailbox {
    mails: Mutex<Vec<InboundMail>>,
    /// (since, received_since) of every listing.
    asked: Mutex<Vec<(DateTime<Utc>, DateTime<Utc>)>>,
    /// Every mail was changed at this time too (read in Outlook during the outage).
    touched: Option<DateTime<Utc>>,
    /// Ids whose fetch times out (a temporary error) for now.
    failing: Mutex<Vec<String>>,
}

impl Mailbox {
    fn with(mails: Vec<InboundMail>) -> Arc<Self> {
        Arc::new(Self { mails: Mutex::new(mails), ..Default::default() })
    }
    /// Every mail read in Outlook at `at`: its change time moves, its received time does not.
    fn touched_at(mails: Vec<InboundMail>, at: DateTime<Utc>) -> Arc<Self> {
        Arc::new(Self { mails: Mutex::new(mails), touched: Some(at), ..Default::default() })
    }
    fn header(&self, m: &InboundMail) -> MailHeader {
        MailHeader {
            id: m.id.clone(),
            internet_message_id: m.internet_message_id.clone(),
            subject: m.subject.clone(),
            from_address: m.from_address.clone(),
            received_at: m.received_at,
            // Changed when it arrived, or when someone read it, whichever is later.
            modified_at: self.touched.map_or(m.received_at.unwrap(), |t| t.max(m.received_at.unwrap())),
        }
    }
}

#[async_trait]
impl MailSource for Mailbox {
    fn describe(&self) -> String {
        "mailbox".into()
    }
    fn checkpoint_key(&self) -> String {
        "window:ingest@example.gr".into()
    }
    fn is_configured(&self) -> bool {
        true
    }
    async fn list_changed(&self, since: DateTime<Utc>, _: usize) -> Result<Vec<MailHeader>> {
        let mut out: Vec<MailHeader> = self.mails.lock().unwrap().iter().map(|m| self.header(m)).collect();
        out.retain(|h| h.modified_at >= since);
        out.sort_by_key(|h| h.modified_at);
        Ok(out)
    }
    async fn list_changed_received_since(
        &self,
        since: DateTime<Utc>,
        received_since: DateTime<Utc>,
        max: usize,
    ) -> Result<Vec<MailHeader>> {
        self.asked.lock().unwrap().push((since, received_since));
        // Ignores the received-time bound on purpose: the watcher must check it.
        self.list_changed(since, max).await
    }
    async fn fetch_mail(&self, id: &str) -> Result<InboundMail> {
        if self.failing.lock().unwrap().iter().any(|f| f == id) {
            return Err(anyhow::Error::new(std::io::Error::new(std::io::ErrorKind::TimedOut, "the mailbox timed out")));
        }
        match self.mails.lock().unwrap().iter().find(|m| m.id == id) {
            Some(m) => Ok(m.clone()),
            None => Err(anyhow::Error::new(MailGone(id.to_string()))),
        }
    }
    async fn mark_processed(&self, _: &str, _: MailOutcome) -> Result<()> {
        Ok(())
    }
    async fn download_attachment(&self, _: &str, _: &str, dest: &Path) -> Result<PathBuf> {
        Ok(dest.to_path_buf())
    }
    async fn reply(&self, _: &str, _: &str, _: &str) -> Result<()> {
        Ok(())
    }
    async fn health(&self) -> MailHealth {
        MailHealth { ok: true, detail: "mailbox".into() }
    }
}

fn mail(n: u32, received_at: DateTime<Utc>) -> InboundMail {
    InboundMail {
        id: format!("w{n}"),
        internet_message_id: format!("<w{n}@example.gr>"),
        from_address: "k.stavrou@example.gr".into(),
        subject: format!("Δελτίο {n}"),
        body_text: "Καλημέρα, χωρίς σύνδεσμο σήμερα.".into(),
        received_at: Some(received_at),
        ..Default::default()
    }
}

fn new_repo() -> (tempfile::TempDir, Repository) {
    let dir = tempfile::tempdir().unwrap();
    let repo = Repository::new(dir.path().join("omni.db")).unwrap();
    (dir, repo)
}

fn watcher(repo: &Repository, source: Arc<Mailbox>, now: DateTime<Utc>) -> EmailWatcher {
    let mut config = AppConfig::default();
    config.llm.mode = omni_core::config::LlmMode::Off;
    EmailWatcher::with_source(config, repo.clone(), source).with_poll_clock(Arc::new(move || now))
}

fn handled(repo: &Repository, n: u32) -> bool {
    repo.get_processed_mail(&format!("<w{n}@example.gr>")).unwrap().is_some()
}

/// The 1-day Graph block: the mark is from yesterday, so the old rule caught
/// up from it. Someone read both mails in Outlook at 08:00, so both changed
/// today. A mail of yesterday 23:59 is not read (and not recorded); one
/// of today 00:01 is. Negative control: without `.max(today)` on
/// `received_floor` in `poll_changed`, the 23:59 mail is processed.
#[tokio::test]
async fn after_an_outage_mail_from_before_midnight_is_not_read() {
    let (_d, repo) = new_repo();
    let midnight = today_at(0, 0);
    let source = Mailbox::touched_at(
        vec![mail(1, midnight - Duration::minutes(1)), mail(2, midnight + Duration::minutes(1))],
        today_at(8, 0),
    );
    repo.set_mail_checkpoint("window:ingest@example.gr", midnight - Duration::hours(10)).unwrap();

    let r = watcher(&repo, source.clone(), today_at(9, 0)).poll_once().await.unwrap();
    assert_eq!((r.too_old, r.processed), (1, 1), "{r:?}");
    assert!(!handled(&repo, 1), "yesterday's mail was read");
    assert!(handled(&repo, 2), "today's mail was not read");
}

/// A new install (no mark): the first poll looks back no further than today 00:00.
/// Negative control: without the today floor the first poll's 24 h look-back reads the 23:59 mail.
#[tokio::test]
async fn a_new_install_reads_only_todays_mail() {
    let (_d, repo) = new_repo();
    let midnight = today_at(0, 0);
    let source = Mailbox::with(vec![mail(1, midnight - Duration::minutes(1)), mail(2, midnight + Duration::minutes(1))]);

    let r = watcher(&repo, source.clone(), today_at(9, 0)).poll_once().await.unwrap();
    assert_eq!(r.processed, 1, "{r:?}");
    assert!(!handled(&repo, 1) && handled(&repo, 2));
    let asked = source.asked.lock().unwrap().clone();
    assert_eq!(asked, vec![(midnight, midnight)], "the listing reached back before today 00:00");
}

/// Pinned to 00:30 local: a mail of yesterday 23:59, half an hour before, is
/// not read; one of 00:10 is. The same poll at noon reads the same mail the same way.
#[tokio::test]
async fn at_half_past_midnight_only_the_new_days_mail_is_read() {
    for now in [today_at(0, 30), today_at(12, 0)] {
        let (_d, repo) = new_repo();
        let midnight = today_at(0, 0);
        let source = Mailbox::touched_at(vec![mail(1, midnight - Duration::minutes(1)), mail(2, today_at(0, 10))], today_at(0, 20));
        repo.set_mail_checkpoint("window:ingest@example.gr", midnight - Duration::hours(2)).unwrap();
        let r = watcher(&repo, source, now).poll_once().await.unwrap();
        assert_eq!((r.too_old, r.processed), (1, 1), "at {now}: {r:?}");
        assert!(!handled(&repo, 1) && handled(&repo, 2), "at {now}");
    }
}

/// The source is asked for mail received since today 00:00 (the later of the
/// mark's window and midnight), and Graph's `$filter` carries it as
/// `receivedDateTime ge`. Negative control: `list_filter` without the
/// received clause fails the Graph check.
#[tokio::test]
async fn graph_is_asked_for_mail_received_since_the_later_bound() {
    let (_d, repo) = new_repo();
    let midnight = today_at(0, 0);
    let source = Mailbox::with(vec![]);
    repo.set_mail_checkpoint("window:ingest@example.gr", midnight - Duration::hours(30)).unwrap();
    watcher(&repo, source.clone(), today_at(9, 0)).poll_once().await.unwrap();
    assert_eq!(source.asked.lock().unwrap().clone(), vec![(midnight, midnight)]);

    // A mark from this morning: its window is later than midnight and wins.
    let (_d2, repo2) = new_repo();
    let source2 = Mailbox::with(vec![]);
    let mark = today_at(8, 0);
    repo2.set_mail_checkpoint("window:ingest@example.gr", mark).unwrap();
    watcher(&repo2, source2.clone(), today_at(9, 0)).poll_once().await.unwrap();
    let (since, received) = source2.asked.lock().unwrap()[0];
    assert!(since > midnight && received >= midnight, "{since} {received}");

    let at = |t: DateTime<Utc>| t.to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
    let filter = omni_email::graph::list_filter(midnight - Duration::hours(2), Some(midnight));
    assert_eq!(
        filter,
        format!("lastModifiedDateTime ge {} and receivedDateTime ge {}", at(midnight - Duration::hours(2)), at(midnight))
    );
    assert!(!omni_email::graph::list_filter(midnight, None).contains("receivedDateTime"));
}

/// The start of the local day: 00:00 local of the day `now` falls in.
#[test]
fn local_midnight_is_the_start_of_the_local_day() {
    for now in [today_at(0, 0), today_at(0, 30), today_at(12, 0), today_at(23, 59)] {
        let m = local_midnight(now);
        let local = m.with_timezone(&chrono::Local);
        assert_eq!(local.date_naive(), now.with_timezone(&chrono::Local).date_naive(), "{now}");
        assert_eq!(local.time(), NaiveTime::from_hms_opt(0, 0, 0).unwrap(), "{now}");
    }
}

/// P18.16 review: a watcher that was reading at midnight finishes yesterday's
/// last minutes. Its mark is 23:59 yesterday, a mail arrives at 23:59:50, and
/// the next poll runs at 00:00:10: the mail is read, not settled as too old.
/// Negative control: applying the today floor whatever the mark
/// (`let floor = today;` in `poll_changed`) leaves the mail unread.
#[tokio::test]
async fn a_watcher_reading_at_midnight_reads_the_last_mail_of_yesterday() {
    let (_d, repo) = new_repo();
    let midnight = today_at(0, 0);
    let source = Mailbox::with(vec![mail(1, midnight - Duration::seconds(10))]);
    repo.set_mail_checkpoint("window:ingest@example.gr", midnight - Duration::minutes(1)).unwrap();

    let r = watcher(&repo, source.clone(), midnight + Duration::seconds(10)).poll_once().await.unwrap();
    assert_eq!((r.too_old, r.processed), (0, 1), "{r:?}");
    assert!(handled(&repo, 1), "the mail of 23:59:50 was dropped at midnight");
    let (since, received) = source.asked.lock().unwrap()[0];
    assert!(since < midnight && received < midnight, "{since} {received}");
}

/// After an outage (mark 18:00 yesterday, poll at 09:00) the floor holds:
/// yesterday's evening mail is not read, today's is.
/// Negative control: taking the overlap whatever the mark (`Some(c) if true`) reads
/// yesterday's mail.
#[tokio::test]
async fn after_an_outage_yesterdays_evening_mail_is_not_read() {
    let (_d, repo) = new_repo();
    let midnight = today_at(0, 0);
    let yesterday_evening = midnight - Duration::hours(4);
    let source = Mailbox::with(vec![mail(1, yesterday_evening), mail(2, today_at(8, 30))]);
    repo.set_mail_checkpoint("window:ingest@example.gr", midnight - Duration::hours(6)).unwrap();

    let r = watcher(&repo, source.clone(), today_at(9, 0)).poll_once().await.unwrap();
    assert!(!handled(&repo, 1), "yesterday's mail was read after the outage");
    assert!(handled(&repo, 2), "today's mail was not read");
    assert_eq!(r.processed, 1, "{r:?}");
    assert_eq!(source.asked.lock().unwrap().clone(), vec![(midnight, midnight)]);
}

/// P18.16 review: a quiet mailbox (mark 18:00 yesterday) whose watcher polled
/// well at 23:58 still reads a mail of 23:59:50 at 00:00:10. After a restart
/// (no poll in this process) the same poll does not.
/// Negative control: ignoring the in-memory poll time in `poll_changed`
/// (`_ if false && polled_at_midnight`) leaves the mail unread.
#[tokio::test]
async fn a_quiet_mailbox_polled_at_midnight_reads_the_last_mail_of_yesterday() {
    let midnight = today_at(0, 0);
    let late = mail(1, midnight - Duration::seconds(10));
    for restarted in [false, true] {
        let (_d, repo) = new_repo();
        repo.set_mail_checkpoint("window:ingest@example.gr", midnight - Duration::hours(6)).unwrap();
        let source = Mailbox::with(vec![]);
        let clock = Arc::new(Mutex::new(midnight - Duration::minutes(2)));
        let at = clock.clone();
        let mut config = AppConfig::default();
        config.llm.mode = omni_core::config::LlmMode::Off;
        let w = EmailWatcher::with_source(config, repo.clone(), source.clone()).with_poll_clock(Arc::new(move || *at.lock().unwrap()));
        if !restarted {
            // 23:58: nothing new, the mark stays at 18:00.
            let r = w.poll_once().await.unwrap();
            assert_eq!(r.listed, 0, "{r:?}");
        }
        source.mails.lock().unwrap().push(late.clone());
        *clock.lock().unwrap() = midnight + Duration::seconds(10);
        let r = w.poll_once().await.unwrap();
        if restarted {
            assert!(!handled(&repo, 1), "read after a restart: {r:?}");
            assert_eq!(source.asked.lock().unwrap().clone(), vec![(midnight, midnight)]);
        } else {
            assert!(handled(&repo, 1), "the 23:59:50 mail of a quiet mailbox was dropped: {r:?}");
            let (since, received) = *source.asked.lock().unwrap().last().unwrap();
            assert_eq!((since, received), (midnight - Duration::minutes(15), midnight - Duration::minutes(15)));
        }
    }
}

/// A mail of yesterday 23:35 with a link, from a journalist on the roster.
fn late_mail_with_link(midnight: DateTime<Utc>) -> InboundMail {
    InboundMail {
        body_text: "1. ΣΕΙΣΜΟΣ ΣΤΑ ΧΑΝΙΑ\nhttps://www.youtube.com/watch?v=w0019".into(),
        ..mail(1, midnight - Duration::minutes(25))
    }
}

/// A repo with the sender on the roster and a mark of 22:00 yesterday; a
/// watcher whose two clocks (pacing and poll) both read `clock`.
fn retry_setup(
    midnight: DateTime<Utc>,
    source: Arc<Mailbox>,
    max_age_mins: i64,
) -> (tempfile::TempDir, Repository, EmailWatcher, Arc<Mutex<DateTime<Utc>>>) {
    let (d, repo) = new_repo();
    repo.save_journalist("STAVROU", "Kostas Stavrou", &["k.stavrou@example.gr".into()], 5).unwrap();
    repo.set_mail_checkpoint("window:ingest@example.gr", midnight - Duration::hours(2)).unwrap();
    let clock = Arc::new(Mutex::new(midnight - Duration::minutes(24)));
    let (a, b) = (clock.clone(), clock.clone());
    let mut config = AppConfig::default();
    config.llm.mode = omni_core::config::LlmMode::Off;
    config.retry.max_age_mins = max_age_mins;
    let w = EmailWatcher::with_source(config, repo.clone(), source)
        .with_clock(Arc::new(move || *a.lock().unwrap()))
        .with_poll_clock(Arc::new(move || *b.lock().unwrap()));
    (d, repo, w, clock)
}

/// P18.19 (T1): a mail of 23:35 whose fetch times out at 23:36 and 23:50 is
/// still being retried when midnight passes; at 00:01 the fetch works, and
/// its job is queued and its mail recorded, not dropped as too old.
/// Negative control: `retrying` and `retrying_any` in watcher.rs returning
/// false (no exemption) leaves the mail unread.
#[tokio::test]
async fn a_mail_held_for_a_temporary_error_before_midnight_is_still_read_after_it() {
    let midnight = today_at(0, 0);
    let source = Mailbox::with(vec![late_mail_with_link(midnight)]);
    source.failing.lock().unwrap().push("w1".into());
    let (_d, repo, w, clock) = retry_setup(midnight, source.clone(), 360);

    let r = w.poll_once().await.unwrap();
    assert_eq!((r.retrying, r.processed), (1, 0), "23:36: {r:?}");
    *clock.lock().unwrap() = midnight - Duration::minutes(10);
    let r = w.poll_once().await.unwrap();
    assert_eq!((r.retrying, r.processed), (1, 0), "23:50: {r:?}");
    assert!(!handled(&repo, 1));

    source.failing.lock().unwrap().clear();
    *clock.lock().unwrap() = midnight + Duration::minutes(1);
    let r = w.poll_once().await.unwrap();
    assert_eq!((r.too_old, r.processed), (0, 1), "00:01: {r:?}");
    assert!(handled(&repo, 1), "the mail retried across midnight was dropped");
    let jobs = repo.get_all_jobs().unwrap();
    assert_eq!(jobs.len(), 1, "{jobs:?}");
    assert_eq!(jobs[0].url, "https://www.youtube.com/watch?v=w0019");
}

/// P18.19 (T2): while a mail is retried across midnight, a mail of yesterday
/// 23:40 that this process never saw (before the 23:45 overlap of a watcher
/// that polled at 23:50) is still skipped at 00:01 (P18.16).
/// Negative control: dropping the today floor for every mail in `handle`
/// (passing `retry_floor` for all) reads it.
#[tokio::test]
async fn a_mail_of_yesterday_never_seen_is_skipped_while_another_is_retried() {
    let midnight = today_at(0, 0);
    let source = Mailbox::with(vec![late_mail_with_link(midnight)]);
    source.failing.lock().unwrap().push("w1".into());
    let (_d, repo, w, clock) = retry_setup(midnight, source.clone(), 360);
    w.poll_once().await.unwrap();
    *clock.lock().unwrap() = midnight - Duration::minutes(10);
    w.poll_once().await.unwrap();

    // Received at 23:40, first listed after midnight (a mailbox slow to show it).
    source.mails.lock().unwrap().push(mail(2, midnight - Duration::minutes(20)));
    source.failing.lock().unwrap().clear();
    *clock.lock().unwrap() = midnight + Duration::minutes(1);
    let r = w.poll_once().await.unwrap();
    assert_eq!((r.too_old, r.processed), (1, 1), "{r:?}");
    assert!(handled(&repo, 1), "the retried mail was dropped");
    assert!(!handled(&repo, 2), "a mail of yesterday never seen before midnight was read");
}

/// P18.19 (T4, reworked by review C2/C3): a mail of 23:35 that keeps timing
/// out across midnight is not retried for ever. Its exemption from the today
/// floor ends once, at its first failure + the retry limit + the longest
/// pacing wait; then it is dropped as mail from before today, with a WARN
/// audit row naming only its message id, never read, and left alone. (Before
/// C3 the conversion to counted attempts restarted the bound and it ended
/// recorded FAILED after midnight.) Polls 11 and 15 minutes apart.
#[tokio::test]
async fn a_mail_that_keeps_failing_across_midnight_is_dropped_with_an_audit_row() {
    for every in [11, 15] {
        let midnight = today_at(0, 0);
        let source = Mailbox::with(vec![late_mail_with_link(midnight)]);
        source.failing.lock().unwrap().push("w1".into());
        let (_d, repo, w, clock) = retry_setup(midnight, source.clone(), 30);
        let first_failure = *clock.lock().unwrap();
        let bound = first_failure + Duration::minutes(30 + 10);

        let dropped = |repo: &Repository| {
            repo.get_recent_audit_logs(50)
                .unwrap()
                .into_iter()
                .find(|a| a.message == "Message w1 not read: its retry limit passed before today")
        };
        let mut dropped_at = None;
        for poll in 0..30 {
            let r = w.poll_once().await.unwrap();
            assert_eq!((r.processed, r.failed), (0, 0), "every {every}, poll {poll}: {r:?}");
            if let Some(row) = dropped(&repo) {
                assert_eq!((row.level.as_str(), row.category.as_str()), ("WARN", "EMAIL"));
                dropped_at = Some(*clock.lock().unwrap());
                break;
            }
            *clock.lock().unwrap() += Duration::minutes(every);
        }
        let at = dropped_at.expect("the mail was retried for ever, or dropped without an audit row");
        assert!(at > bound && at - bound <= Duration::minutes(every), "every {every}: dropped at {at}, bound {bound}");
        assert!(!handled(&repo, 1), "every {every}: read after midnight");
        assert!(repo.get_all_jobs().unwrap().is_empty());

        *clock.lock().unwrap() += Duration::minutes(every);
        let r = w.poll_once().await.unwrap();
        assert_eq!((r.fetched, r.failed, r.retrying), (0, 0, 0), "every {every}: {r:?}");
    }
}

/// P18.19 review C3: a mail whose fetch first failed at 23:50 and whose
/// failures became counted attempts after midnight is exempt from the today
/// floor only until 23:50 + the limit + the longest pacing wait, once: at the
/// first poll past that it is counted too old and never read, even though the
/// mailbox answers again.
/// Negative control: seeding the attempts' first failure with "now" in
/// `note_failure` keeps it exempt and reads it.
#[tokio::test]
async fn counted_attempts_do_not_restart_the_exemption() {
    let midnight = today_at(0, 0);
    let mut late = late_mail_with_link(midnight);
    // Received before the 15-minute overlap of midnight; listed late, first fetched at 23:50.
    late.received_at = Some(midnight - Duration::minutes(30));
    let source = Arc::new(Mailbox { mails: Mutex::new(vec![late]), touched: Some(midnight - Duration::minutes(5)), ..Default::default() });
    source.failing.lock().unwrap().push("w1".into());
    let (_d, repo, w, clock) = retry_setup(midnight, source.clone(), 90);
    let first_failure = midnight - Duration::minutes(10);
    let bound = first_failure + Duration::minutes(90 + 10);

    let mut t = first_failure;
    // Every 10 minutes: paced; at 01:30 (past the 90-minute limit) counted.
    while t <= bound {
        *clock.lock().unwrap() = t;
        let r = w.poll_once().await.unwrap();
        assert_eq!((r.processed, r.failed, r.too_old), (0, 0, 0), "{t}: {r:?}");
        t += Duration::minutes(10);
    }
    source.failing.lock().unwrap().clear();
    *clock.lock().unwrap() = bound + Duration::minutes(1);
    let r = w.poll_once().await.unwrap();
    assert_eq!((r.too_old, r.processed), (1, 0), "{r:?}");
    assert!(!handled(&repo, 1), "read the morning after");
    assert!(repo.get_all_jobs().unwrap().is_empty());
}
