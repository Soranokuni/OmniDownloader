use anyhow::Result;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tracing::{debug, error, info, warn};

use omni_core::config::AppConfig;
use omni_core::health::{Check, HealthState};
use omni_core::models::{Enqueued, JobStatus, MailIgnoreRule, NewJob, ProcessedMail};
use omni_core::repository::{Repository, WaitingAttachment, DEFAULT_DEDUP_WINDOW_HOURS, MAIL_KEEP_DAYS};
use omni_core::task_faults::{caught, guarded, TaskFaults};

use crate::assist::{Assist, LiveAssist};
use crate::graph::{GraphMailSource, RetryAfter};
use crate::mail::{AttachmentMeta, InboundMail};
use crate::parser::{ParsedEmail, Tier};
use crate::source::{attachment_failure_passes, temporary_fetch_error, MailGone, MailHeader, MailOutcome, MailSource, Temporary};

/// New messages processed per poll. The rest wait for the next poll, oldest
/// change first; the checkpoint does not pass them.
const FETCH_LIMIT: usize = 20;

/// Headers listed per poll at most. Only reached when a person bulk-edits
/// thousands of mails at once (select all, mark read); they are all already
/// known or too old, so they cost a listing, not a fetch.
pub const LIST_LIMIT: usize = 5000;

/// Each poll lists from this far before the checkpoint, so a message whose
/// change time the server stamps slightly late is not stepped over. Mail seen
/// twice is harmless: `processed_mail` recognises it.
pub const CHECKPOINT_OVERLAP: chrono::Duration = chrono::Duration::minutes(15);

/// First poll of a mailbox (no checkpoint yet): look back this far. Mail the
/// old IMAP build already handled is in `processed_mail` and is not queued
/// again.
pub const FIRST_RUN_LOOKBACK: chrono::Duration = chrono::Duration::hours(24);

/// A mail received this long before the checkpoint is not ingested even when
/// it shows up as changed (someone flagged or moved a month-old mail). The
/// window is now also capped at today 00:00 local time (P18.16, owner
/// 2026-12-11): mail received before today is never read, after an outage or
/// a restart either, nor a mail rescued from Junk days later. A watcher that
/// was reading at midnight finishes yesterday's last minutes (to
/// [`CHECKPOINT_OVERLAP`] before its checkpoint). Only a reading a
/// person asks for (reprocess, `mail-ingest --eml`) is not bounded.
pub const MAX_MAIL_AGE: chrono::Duration = chrono::Duration::hours(72);

/// The start of the local day `now` falls in (P18.16); one rule with the
/// nightly mail archive (P18.15).
pub use omni_core::timestamps::local_midnight;

/// Days short of `MAIL_KEEP_DAYS` that a mail must be received within to be ingested:
/// the handled-mail record that stops a re-ingest is purged after `MAIL_KEEP_DAYS`.
pub const MAIL_RECORD_MARGIN_DAYS: i64 = 7;

/// Consecutive processing failures before a message is given up on and left
/// unread for a human (plan P4.2: "Omni/Failed"). A transient failure (the
/// database briefly locked, the disk full) gets this many polls to clear.
pub const MAX_PROCESS_ATTEMPTS: u32 = 3;

/// `processed_mail.outcome` of a mail an ignore rule matched (P18.13): it queued nothing.
pub const IGNORED_OUTCOME: &str = "IGNORED";

/// What the watcher reads the mailbox with: the source and the day its
/// secret expires. Swapped as one when the administrator saves the mail
/// settings (P11.11c).
#[derive(Clone)]
pub struct MailSettings {
    pub source: Arc<dyn MailSource>,
    pub secret_expires: Option<chrono::NaiveDate>,
}

impl MailSettings {
    /// The Graph mailbox `graph` names.
    pub fn graph(graph: &omni_core::config::GraphConfig) -> Self {
        Self {
            source: Arc::new(GraphMailSource::new(graph.clone())),
            secret_expires: graph.client_secret_expires,
        }
    }
}

/// The mail settings in use, shared by the watcher and the admin panel
/// (P11.11c), and the pending automatic re-read of the mail given up on
/// (P11.11b). Cheap to clone.
///
/// A poll reads the settings once, at its start, and uses them to its end:
/// a header listed in one mailbox is never fetched from another.
#[derive(Clone)]
pub struct LiveMail {
    settings: Arc<tokio::sync::watch::Sender<MailSettings>>,
    /// Why the mail given up on should be read again after the next good
    /// poll: a restart, a tool update. `None`: nothing pending.
    failed_retry: Arc<Mutex<Option<String>>>,
}

impl LiveMail {
    pub fn new(settings: MailSettings) -> Self {
        Self {
            settings: Arc::new(tokio::sync::watch::Sender::new(settings)),
            failed_retry: Arc::new(Mutex::new(None)),
        }
    }

    pub fn current(&self) -> MailSettings {
        self.settings.borrow().clone()
    }

    /// Use `settings` from the next poll on; a waiting watcher polls at once.
    pub fn replace(&self, settings: MailSettings) {
        self.settings.send_replace(settings);
    }

    fn subscribe(&self) -> tokio::sync::watch::Receiver<MailSettings> {
        self.settings.subscribe()
    }

    /// Read the mail given up on again after the next good poll (P11.11b).
    /// `cause` is what made it worth another try, for the audit log.
    pub fn arm_failed_retry(&self, cause: &str) {
        *self.failed_retry.lock().unwrap_or_else(|e| e.into_inner()) = Some(cause.to_string());
    }

    fn take_failed_retry(&self) -> Option<String> {
        self.failed_retry.lock().unwrap_or_else(|e| e.into_inner()).take()
    }
}

/// The cause recorded when the daemon has just started.
pub const RETRY_AFTER_RESTART: &str = "restart";
/// The cause recorded after a tool was updated or installed.
pub const RETRY_AFTER_TOOL_UPDATE: &str = "tool update";

/// The `mail` health line for a client secret that expires on `expires`, as of
/// `today` (P11.11d): amber from `config::SECRET_WARN_DAYS` days before, red from
/// `config::SECRET_RED_DAYS` days before and after. `None`: nothing to say.
pub fn secret_expiry_check(expires: Option<chrono::NaiveDate>, today: chrono::NaiveDate) -> Option<Check> {
    use omni_core::config::{SECRET_RED_DAYS, SECRET_WARN_DAYS};
    let expires = expires?;
    let left = (expires - today).num_days();
    let fix = "create a new client secret in Microsoft Entra and enter it, with its expiry date, under Administration → Mail";
    if left < 0 {
        Some(Check::down(format!("the mailbox client secret expired on {expires}: {fix}")))
    } else if left <= SECRET_RED_DAYS {
        Some(Check::down(format!("the mailbox client secret expires on {expires} (in {left} day(s)): {fix}")))
    } else if left <= SECRET_WARN_DAYS {
        Some(Check::degraded(format!("the mailbox client secret expires on {expires} (in {left} days): {fix}")))
    } else {
        None
    }
}

/// The detail of a failed poll when the client secret's date has passed: "expired
/// on <date>" and the fix, instead of only the sign-in error. `None` otherwise.
fn expired_secret_detail(expires: Option<chrono::NaiveDate>, today: chrono::NaiveDate) -> Option<String> {
    expires
        .filter(|e| *e < today)
        .and_then(|e| secret_expiry_check(Some(e), today))
        .and_then(|c| c.detail)
}

#[derive(Clone)]
pub struct EmailWatcher {
    config: AppConfig,
    repo: Repository,
    /// The source of this poll; [`Self::live`] holds the one in use.
    source: Arc<dyn MailSource>,
    secret_expires: Option<chrono::NaiveDate>,
    live: LiveMail,
    /// Where the poll result is reported (plan P6.2). `None` in tests and in
    /// any caller that does not care.
    health: Option<HealthState>,
    /// The daemon's background-task faults (P17.3): with `health`, a poll runs
    /// under [`guarded`], so a panic in it does not end the loop.
    faults: Option<TaskFaults>,
    /// Failed processing attempts per message id, since start-up.
    attempts: Arc<Mutex<HashMap<String, Attempts>>>,
    /// The messages whose fetch failed with a [`Temporary`] error (P17.8), per
    /// path and message id: when they may be fetched again, and since when they
    /// fail; past `retry.max_age_mins` such an error counts as an attempt.
    /// Forgotten at a restart: a daemon restarted more often than the limit
    /// never counts such a mail. It holds the checkpoint, so the listing keeps
    /// finding it; it is dropped as too old only by the record window
    /// (`MAIL_KEEP_DAYS - MAIL_RECORD_MARGIN_DAYS`), never recorded FAILED.
    temporary_fetches: Arc<Mutex<HashMap<(Lane, String), Paced>>>,
    /// The time used for [`Self::temporary_fetches`] only; `Utc::now` but in tests.
    clock: Arc<dyn Fn() -> DateTime<Utc> + Send + Sync>,
    /// "Now" for a poll's floors (P18.16: today 00:00 local); `Utc::now` but in tests.
    poll_clock: Arc<dyn Fn() -> DateTime<Utc> + Send + Sync>,
    /// When this process last finished a poll without error (P18.16 review):
    /// in memory only, so a restart starts with `None` and the strict floor.
    last_good_poll: Arc<Mutex<Option<DateTime<Utc>>>>,
    /// The local day the "daily limit reached" warning was last written (P23.1): once a day, not per mail.
    capped_warned: Arc<Mutex<Option<chrono::NaiveDate>>>,
    /// Second opinion on journalist and keywords (plan P4.4).
    /// Shared with the admin panel, which may swap it (plan P4.22).
    assist: LiveAssist,
    /// Where video attachments are saved: `{dir}/{job_id}/source.{ext}`.
    /// Not under `temp/jobs`, which start-up sweeps for every job that is
    /// not running — a queued attachment job would lose its only source.
    attachments_dir: PathBuf,
    /// Set when the daemon is stopping (P17.7): a poll finishes the mail in
    /// hand and takes no further one. Never set for a watcher with no signal.
    stop: Arc<AtomicBool>,
    /// The shutdown signal, looked at between mails; given by
    /// [`Self::start_polling_loop`] to each poll it runs.
    stop_signal: Option<Arc<Mutex<tokio::sync::broadcast::Receiver<()>>>>,
}

/// What one poll did, for health and tests.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct PollReport {
    /// Headers the listing returned (changed since the checkpoint).
    pub listed: usize,
    /// Already in `processed_mail`: not fetched again.
    pub already_seen: usize,
    /// Received before the age floor: not ingested.
    pub too_old: usize,
    /// Fetched in full, to be processed.
    pub fetched: usize,
    /// Read again on an operator's request (plan P4.25).
    pub reprocessed: usize,
    pub processed: usize,
    /// Failed this time, will be retried next poll.
    pub retrying: usize,
    /// Gave up: marked failed on the server.
    pub failed: usize,
}

/// A panic while reading one mail, as an ordinary error for that mail (P17.3):
/// its attempt is counted, and after [`MAX_PROCESS_ATTEMPTS`] it is recorded
/// FAILED and shown in the Email tab, instead of the same mail ending every poll.
fn panic_as_error<T>(caught: std::result::Result<Result<T>, String>) -> Result<T> {
    caught.unwrap_or_else(|text| Err(anyhow::anyhow!("internal error while reading this mail: {text}")))
}

/// Reduce an error chain to one line an operator can act on.
///
/// The full chain goes to the log and to `last_error`; this is what the MCR
/// panel shows, so it must be short, must name the *first* cause rather than
/// the outermost wrapper, and must never carry a credential — which is why it
/// takes the anyhow root and not the formatted `{:#}` chain.
fn short_reason(e: &anyhow::Error) -> String {
    let root = e.chain().last().map(|c| c.to_string()).unwrap_or_default();
    let text = if root.is_empty() { e.to_string() } else { root };
    let lower = text.to_ascii_lowercase();

    // The two that matter are worth naming plainly, because the remedy differs
    // and an operator should not have to read an AADSTS code to tell them apart.
    if lower.contains("graph login failed") || lower.contains("aadsts") {
        return "Microsoft sign-in rejected the app credentials".to_string();
    }
    if lower.contains("timed out") || lower.contains("connect") || lower.contains("dns") {
        return "cannot reach the mail server".to_string();
    }
    text.chars().take(120).collect()
}

impl EmailWatcher {
    /// The station mailbox, through Microsoft Graph (defect E-01, plan P4.7).
    pub fn new(config: AppConfig, repo: Repository) -> Self {
        let source: Arc<dyn MailSource> = Arc::new(GraphMailSource::new(config.graph.clone()));
        Self::with_source(config, repo, source)
    }

    /// A watcher over any mail source (Graph, or a test double).
    pub fn with_source(config: AppConfig, repo: Repository, source: Arc<dyn MailSource>) -> Self {
        let attachments_dir = config.resolve_path(&config.temp_path).join("attachments");
        let assist = LiveAssist::new(Assist::from_config(&config));
        let secret_expires = config.graph.client_secret_expires;
        let live = LiveMail::new(MailSettings { source: source.clone(), secret_expires });
        Self {
            attachments_dir,
            assist,
            config,
            repo,
            source,
            secret_expires,
            live,
            health: None,
            faults: None,
            attempts: Arc::new(Mutex::new(HashMap::new())),
            temporary_fetches: Arc::new(Mutex::new(HashMap::new())),
            clock: Arc::new(Utc::now),
            poll_clock: Arc::new(Utc::now),
            last_good_poll: Arc::new(Mutex::new(None)),
            capped_warned: Arc::new(Mutex::new(None)),
            stop: Arc::new(AtomicBool::new(false)),
            stop_signal: None,
        }
    }

    /// Stop taking mails once `stop` is set (P17.7): the mail in hand is
    /// finished first. The daemon's loop sets it from its shutdown signal.
    pub fn with_stop(mut self, stop: Arc<AtomicBool>) -> Self {
        self.stop = stop;
        self
    }

    /// Whether a stop was asked: the flag, or the shutdown signal arrived.
    fn stop_asked(&self) -> bool {
        if self.stop.load(Ordering::SeqCst) {
            return true;
        }
        let Some(signal) = &self.stop_signal else {
            return false;
        };
        let mut rx = signal.lock().unwrap_or_else(|p| p.into_inner());
        match rx.try_recv() {
            Err(tokio::sync::broadcast::error::TryRecvError::Empty) => false,
            // A signal, a lagged one, or a sender gone: the loop's own receiver
            // ends the loop on each of them.
            _ => {
                self.stop.store(true, Ordering::SeqCst);
                true
            }
        }
    }

    /// Read the mailbox through `live`, which the admin panel can swap (P11.11c).
    pub fn with_live_mail(mut self, live: LiveMail) -> Self {
        let now = live.current();
        self.source = now.source;
        self.secret_expires = now.secret_expires;
        self.live = live;
        self
    }

    /// This watcher with the settings in use now, for one poll.
    fn snapshot(&self) -> Self {
        let now = self.live.current();
        let mut w = self.clone();
        w.source = now.source;
        w.secret_expires = now.secret_expires;
        w
    }

    /// Save attachments here instead of `{temp}/attachments`.
    pub fn with_attachments_dir(mut self, dir: PathBuf) -> Self {
        self.attachments_dir = dir;
        self
    }

    /// Use the daemon's live assist, which the admin panel can reconfigure.
    pub fn with_live_assist(mut self, assist: LiveAssist) -> Self {
        self.assist = assist;
        self
    }

    /// Report poll outcomes into the shared health state.
    pub fn with_health(mut self, health: HealthState) -> Self {
        self.health = Some(health);
        self
    }

    /// Note a panic in a poll in the daemon's background-task faults (P17.3).
    pub fn with_task_faults(mut self, faults: TaskFaults) -> Self {
        self.faults = Some(faults);
        self
    }

    /// The failed attempts per message id. A poisoned lock is still used: one
    /// caught panic must not make every later poll panic too (P17.3).
    fn attempts(&self) -> std::sync::MutexGuard<'_, HashMap<String, Attempts>> {
        self.attempts.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Read the time for the limit on temporary fetch errors from `clock` (tests).
    pub fn with_clock(mut self, clock: Arc<dyn Fn() -> DateTime<Utc> + Send + Sync>) -> Self {
        self.clock = clock;
        self
    }

    /// Read "now" for a poll's floors, today 00:00 local among them, from `clock` (tests).
    pub fn with_poll_clock(mut self, clock: Arc<dyn Fn() -> DateTime<Utc> + Send + Sync>) -> Self {
        self.poll_clock = clock;
        self
    }

    /// The paced messages; a poisoned lock is still used, as for [`Self::attempts`].
    fn temporary_fetches(&self) -> std::sync::MutexGuard<'_, HashMap<(Lane, String), Paced>> {
        self.temporary_fetches.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// The message `id` failed temporarily on `lane` and its next try is not
    /// due yet: it is not fetched now.
    fn not_yet_due(&self, lane: Lane, id: &str) -> bool {
        let now = (self.clock)();
        let due = self.temporary_fetches().get(&(lane, id.to_string())).map(|p| p.next_try);
        due.is_some_and(|next| now < next)
    }

    /// How long a message is retried after its first failure: `retry.max_age_mins`,
    /// clamped as the jobs' retries are.
    fn retry_limit(&self) -> chrono::Duration {
        chrono::Duration::minutes(self.config.retry.max_age_mins.clamp(30, 360))
    }

    /// A retry that first failed at `first` is still within [`Self::retry_limit`],
    /// plus the longest pacing wait: the fetch that finds it past the limit and
    /// counts it (so it ends recorded FAILED, not dropped unseen) still runs.
    fn within_retry_limit(&self, first: DateTime<Utc>) -> bool {
        let grace = chrono::Duration::from_std(PACING_MAX).unwrap_or(chrono::Duration::minutes(10));
        (self.clock)() - first <= self.retry_limit() + grace
    }

    /// This process is retrying the listed message `id` (P18.19): a failed
    /// attempt counted, or a temporary fetch error being paced, that first
    /// failed within the retry limit. Past it the mail is not exempt from the
    /// today floor any more, however long the listing has been failing.
    fn retrying(&self, id: &str) -> bool {
        self.attempts().get(id).is_some_and(|a| self.within_retry_limit(a.first))
            || self.temporary_fetches().get(&(Lane::Listing, id.to_string())).is_some_and(|p| self.within_retry_limit(p.first))
    }

    /// This process is retrying any listed message, as [`Self::retrying`].
    fn retrying_any(&self) -> bool {
        self.attempts().values().any(|a| self.within_retry_limit(a.first))
            || self.temporary_fetches().iter().any(|((lane, _), p)| *lane == Lane::Listing && self.within_retry_limit(p.first))
    }

    /// Forget the listed messages past the retry limit that first failed before
    /// `floor` (P18.19): received before their first failure, so before `floor`,
    /// and no longer exempt, they are never read again. A source that filters by
    /// received time (Graph) never lists them again to be dropped when met.
    /// A message still retried on either path keeps both entries: its pacing
    /// entry counts it past the limit.
    fn forget_stale_retries(&self, floor: DateTime<Utc>) {
        let mut ids: Vec<String> = self.attempts().keys().cloned().collect();
        ids.extend(self.temporary_fetches().keys().filter(|(lane, _)| *lane == Lane::Listing).map(|(_, id)| id.clone()));
        for id in ids {
            let firsts = [
                self.attempts().get(&id).map(|a| a.first),
                self.temporary_fetches().get(&(Lane::Listing, id.clone())).map(|p| p.first),
            ];
            if !self.retrying(&id) && firsts.into_iter().flatten().all(|first| first < floor) {
                self.attempts().remove(&id);
                self.forget_temporary(Lane::Listing, &id);
                // Not silently (review C2): the message id only, never its subject or sender.
                let text = format!("Message {id} not read: its retry limit passed before today");
                warn!("EmailWatcher: {text}");
                let _ = self.repo.log_audit("WARN", "EMAIL", &text);
            }
        }
    }

    /// The message `id` was fetched, is gone, or was given up on: no more pacing.
    fn forget_temporary(&self, lane: Lane, id: &str) {
        self.temporary_fetches().remove(&(lane, id.to_string()));
    }

    /// What the fetch error `e` of the message `id` on `lane` is. A temporary
    /// one paces the message (its next try is put off) and, once the message
    /// has failed temporarily for longer than the retry limit
    /// (`retry.max_age_mins`), is counted like any other failure.
    fn fetch_failure(&self, lane: Lane, id: &str, e: &anyhow::Error) -> FetchFailure {
        let Some(t) = temporary_fetch_error(e) else {
            return FetchFailure::Answered;
        };
        let now = (self.clock)();
        let (first, tries) = {
            let mut map = self.temporary_fetches();
            let p = map.entry((lane, id.to_string())).or_insert(Paced { first: now, tries: 0, next_try: now });
            p.tries += 1;
            p.next_try = now + pacing_wait(p.tries, t);
            (p.first, p.tries)
        };
        let limit = self.retry_limit();
        if now - first > limit {
            warn!("EmailWatcher: message {id} has not been readable for over {} min; counted as a failed attempt", limit.num_minutes());
            return FetchFailure::PastLimit;
        }
        FetchFailure::Temporary { t, fresh: tries == 1 }
    }

    /// A temporary fetch error within the limit: no attempt counted. A `fresh`
    /// one (the message's first) ends the poll (`Err`) when the server asked
    /// to wait, or when the fetch before it was a fresh temporary failure too
    /// (`in_a_row`). One of a message already known to fail is only held: it
    /// never ends the poll and neither reads nor sets `in_a_row`, so it cannot
    /// block the mail behind it however the poll's backoff grows.
    fn hold_back(&self, subject: &str, e: anyhow::Error, t: Temporary, fresh: bool, in_a_row: &mut bool) -> Result<()> {
        warn!(
            "EmailWatcher: '{subject}' not read this time ({}); tried again later, no attempt counted",
            short_reason(&e)
        );
        if !fresh {
            return Ok(());
        }
        match t {
            Temporary::RetryAfter(_) => Err(e.context("the mailbox asked to wait; mail not yet read waits for the next poll")),
            Temporary::Other if *in_a_row => {
                Err(e.context("the mailbox is not answering; mail not yet read waits for the next poll"))
            }
            Temporary::Other => {
                *in_a_row = true;
                Ok(())
            }
        }
    }

    /// The mails held for a temporary fetch error (P17.8) for at least
    /// [`HELD_MAIL_VISIBLE_AFTER`], on either lane, as a Degraded line: they
    /// are not on the desk while held. Counts and minutes only.
    fn held_mail_check(&self) -> Option<Check> {
        let now = (self.clock)();
        let visible = chrono::Duration::from_std(HELD_MAIL_VISIBLE_AFTER).unwrap_or(chrono::Duration::minutes(15));
        let map = self.temporary_fetches();
        let held: Vec<DateTime<Utc>> = map.values().map(|p| p.first).filter(|first| now - *first >= visible).collect();
        let oldest = held.iter().min()?;
        Some(Check::degraded(format!(
            "{} mail(s) could not be fetched from the mailbox for {} min; they are tried again by themselves",
            held.len(),
            (now - *oldest).num_minutes()
        )))
    }

    fn report_health(&self, check: Check) {
        if let Some(h) = &self.health {
            // `set_if_changed` keeps `last_ok` meaning "when this last worked".
            // A 20-second poll rewriting an identical success would make the
            // timestamp advance during an outage.
            h.set_if_changed(omni_core::health::checks::MAIL, check);
        }
    }

    pub async fn start_polling_loop(self: Arc<Self>, mut shutdown_rx: tokio::sync::broadcast::Receiver<()>) {
        info!("EmailWatcher: watching {}", self.source.describe());

        let poll_interval = Duration::from_secs(self.config.mail.poll_interval_secs.clamp(10, 3600));
        let mut backoff = Backoff::default();
        let mut settings_rx = self.live.subscribe();
        // The mail given up on before this start gets its one more try (P11.11b).
        self.live.arm_failed_retry(RETRY_AFTER_RESTART);
        let mut idle = false;
        // A poll is never cut in the middle of a mail; it hears a stop between
        // two mails through its own receiver (P17.7), and this loop then ends here.
        let stop_signal = Arc::new(Mutex::new(shutdown_rx.resubscribe()));

        loop {
            let wait = backoff.next_wait(poll_interval);
            tokio::select! {
                _ = shutdown_rx.recv() => {
                    info!("EmailWatcher: Received shutdown signal. Exiting watchdog loop.");
                    break;
                }
                // New settings from the admin panel (P11.11c): poll with them now, and a
                // backoff earned by the old ones no longer applies.
                changed = settings_rx.changed() => {
                    if changed.is_err() {
                        // The sender lives as long as `self.live`; this cannot happen.
                        break;
                    }
                    info!("EmailWatcher: mail settings changed; now watching {}", self.live.current().source.describe());
                    backoff.succeeded();
                }
                _ = tokio::time::sleep(wait) => {}
            }
            let mut poll = self.snapshot();
            poll.stop_signal = Some(stop_signal.clone());
            if !poll.source.is_configured() {
                // Once, not every poll: a station may run without mail for good.
                if !idle {
                    warn!("EmailWatcher: the mailbox is not configured; waiting for its settings");
                    idle = true;
                }
                poll.report_health(Check::disabled("Mailbox"));
                poll.end_overdue_attachments();
                continue;
            }
            idle = false;
            match (&self.faults, &self.health) {
                (Some(faults), Some(health)) => {
                    guarded(faults, health, "mail", poll.poll_and_report(&mut backoff, poll_interval)).await;
                }
                _ => poll.poll_and_report(&mut backoff, poll_interval).await,
            }
        }
    }

    /// One poll of the loop and what it tells the health state.
    async fn poll_and_report(&self, backoff: &mut Backoff, poll_interval: Duration) {
        match self.poll_once().await {
            Err(e) => {
                error!("EmailWatcher error: {:#}", e);
                let _ = self.repo.log_audit("ERROR", "EMAIL", &format!("Mail poll error: {}", short_reason(&e)));
                // The panel used to say "Mail: Active" through
                // exactly this (defect W-09). A short reason, not
                // the whole chain: this string is shown to an
                // operator, and it must not carry a credential.
                if let Some(mut check) = backoff.failed(&e, Instant::now()) {
                    // A secret past its date is the likeliest cause, and the one with a known fix.
                    if let Some(expired) = expired_secret_detail(self.secret_expires, chrono::Local::now().date_naive()) {
                        check.detail = Some(expired);
                    }
                    self.report_health(check.with_error(format!("{e:#}")));
                }
            }
            Ok(_) => {
                backoff.succeeded();
                // Every successful poll, for the metrics' "last poll age" (P6.5).
                if let Some(h) = &self.health {
                    h.note_mail_poll();
                }
                // A secret about to expire outranks "working" (P11.11d): the day it
                // expires, mail stops with no other warning.
                // Then mails held for a temporary fetch error (P17.8b): not on the desk while held.
                let today = chrono::Local::now().date_naive();
                self.report_health(
                    secret_expiry_check(self.secret_expires, today).or_else(|| self.held_mail_check()).unwrap_or_else(
                        || Check::ok(format!("polling {} every {}s", self.source.describe(), poll_interval.as_secs())),
                    ),
                );
                if let Some(cause) = self.live.take_failed_retry() {
                    if let Err(e) = self.request_failed_mail_retry(&cause) {
                        // Kept for the next good poll: the database was busy, not the mail.
                        warn!("EmailWatcher: could not ask for the failed mail to be read again: {e:#}");
                        self.live.arm_failed_retry(&cause);
                    }
                }
            }
        }
    }

    /// Ask for one more reading of every mail given up on (FAILED) that is young
    /// enough (P11.11b); the next poll reads them. Young enough is the window of
    /// the jobs' automatic retries, `retry.max_age_mins`: nothing older is retried
    /// without a person. Returns how many were asked for.
    fn request_failed_mail_retry(&self, cause: &str) -> Result<usize> {
        let window = chrono::Duration::minutes(self.config.retry.max_age_mins.clamp(30, 360));
        let asked = self.repo.request_failed_mail_auto_retry(Utc::now() - window, cause)?;
        for (key, subject) in &asked {
            info!("EmailWatcher: {key} will be read again once ({cause})");
            let _ = self.repo.log_audit(
                "WARN",
                "EMAIL",
                &format!(
                    "Email '{}' that could not be read is read again automatically once (after a {cause})",
                    subject.as_deref().unwrap_or("")
                ),
            );
        }
        Ok(asked.len())
    }

    /// One poll (plan P4.8): list what changed since the checkpoint, fetch
    /// and process only what `processed_mail` has not seen, then move the
    /// checkpoint up to the last message that is settled.
    ///
    /// A message is recorded **only after** what it produced is persisted
    /// (defect E-02 marked everything `\Seen`, success or not, so a failed
    /// parse silently lost the links). The mailbox may be read-only: nothing
    /// here depends on a message being marked.
    ///
    /// The attachments waiting for another try (P25.10): those past the limit are
    /// ended first, so also while the mailbox does not answer; the due ones are
    /// downloaded last, so new mail never waits for them.
    pub async fn poll_once(&self) -> Result<PollReport> {
        self.end_overdue_attachments();
        let mut reprocessed = 0;
        self.reprocess_requested(&mut reprocessed).await?;
        if self.stop_asked() {
            return Ok(PollReport { reprocessed, ..Default::default() });
        }
        let mut report = self.poll_changed().await?;
        report.reprocessed = reprocessed;
        self.retry_attachments().await;
        Ok(report)
    }

    /// Mail an operator asked to have read again (plan P4.25), or the system's
    /// own re-read of a mail it gave up on (P11.11b): fetched by its mailbox id
    /// and parsed as new. For an operator's request only URL dedup applies (a
    /// link whose job is no longer active is queued again); the system's own
    /// re-read also finds the mail's existing jobs (P17.7). A stop asked between
    /// two mails leaves the rest for later.
    async fn reprocess_requested(&self, done: &mut usize) -> Result<()> {
        for (key, source_id, attempts) in self.repo.pending_mail_reprocess()? {
            if self.stop_asked() {
                info!("EmailWatcher: stopping; the other mails asked for again wait for the next start");
                break;
            }
            // Its fetch failed temporarily and the next try is not due (P17.8).
            if self.not_yet_due(Lane::Reread, &source_id) {
                debug!("EmailWatcher: reprocess of {key} waits for its next try");
                continue;
            }
            let give_up = |why: &str| {
                self.forget_temporary(Lane::Reread, &source_id);
                let _ = self.repo.finish_mail_reprocess(&key);
                let _ = self.repo.log_audit("ERROR", "EMAIL", &format!("Could not reprocess {key}: {why}"));
            };
            // A panic while fetching or reading this mail fails this mail only (P17.3).
            let mail = match panic_as_error(caught(self.source.fetch_mail(&source_id)).await) {
                Ok(m) => {
                    self.forget_temporary(Lane::Reread, &source_id);
                    m
                }
                Err(e) if e.chain().any(|c| c.is::<MailGone>()) => {
                    give_up("it is no longer in the mailbox");
                    continue;
                }
                Err(e) => {
                    // The mailbox busy or out of reach (P17.8): no attempt noted, and
                    // only the server's first request to wait for this mail stops the
                    // poll (and the listing); a later one only paces the request.
                    if let FetchFailure::Temporary { t, fresh } = self.fetch_failure(Lane::Reread, &source_id, &e) {
                        warn!(
                            "EmailWatcher: reprocess of {key} not fetched this time ({}); tried again later, no attempt noted",
                            short_reason(&e)
                        );
                        if let (Temporary::RetryAfter(_), true) = (t, fresh) {
                            return Err(e.context("the mailbox asked to wait; mail not yet read waits for the next poll"));
                        }
                        continue;
                    }
                    warn!("EmailWatcher: reprocess of {key} failed to fetch: {e:#}");
                    self.repo.note_mail_reprocess_failure(&key)?;
                    if attempts + 1 >= MAX_PROCESS_ATTEMPTS as i64 {
                        give_up(&short_reason(&e));
                    }
                    continue;
                }
            };
            // The system's own re-read (P11.11b) never delivers a link delivered under any name.
            let reading = if self.repo.mail_reprocess_is_automatic(&key)? {
                Reading::AutomaticAgain
            } else {
                Reading::OperatorAgain
            };
            let previous = self.repo.get_processed_mail(&key)?;
            // MCR archived it while it was being fetched (P18.14): the record is
            // kept, the mail is not read, and the request is closed.
            if !self.repo.forget_processed_mail(&key)? && previous.is_some() {
                info!("EmailWatcher: reprocess of {key} dropped: the mail was archived in the meantime");
                self.repo.finish_mail_reprocess(&key)?;
                continue;
            }
            match panic_as_error(caught(self.process_mail_as(&mail, reading)).await) {
                Ok(_) => {
                    self.repo.finish_mail_reprocess(&key)?;
                    let now = self.repo.get_processed_mail(&key)?;
                    let jobs = now
                        .as_ref()
                        .and_then(|p| serde_json::from_str::<Vec<serde_json::Value>>(&p.jobs_json).ok())
                        .map(|v| v.len())
                        .unwrap_or(0);
                    info!("EmailWatcher: reprocessed '{}': {jobs} job(s)", mail.subject);
                    let _ = self.repo.log_audit(
                        "INFO",
                        "EMAIL",
                        &format!(
                            "Reprocessed email '{}' from {}: {} ({jobs} job(s))",
                            mail.subject,
                            mail.from_address,
                            now.map(|p| p.outcome).unwrap_or_default()
                        ),
                    );
                    *done += 1;
                }
                Err(e) => {
                    // Put the old record back: the mail stays "handled"
                    // rather than being picked up half-done by a listing.
                    if let Some(p) = previous {
                        let _ = self.repo.record_processed_mail(&p);
                    }
                    error!("EmailWatcher: reprocessing '{}' failed: {e:#}", mail.subject);
                    self.repo.note_mail_reprocess_failure(&key)?;
                    if attempts + 1 >= MAX_PROCESS_ATTEMPTS as i64 {
                        give_up(&short_reason(&e));
                    }
                }
            }
        }
        Ok(())
    }

    /// List what changed since the checkpoint and process what is new.
    async fn poll_changed(&self) -> Result<PollReport> {
        let now = (self.poll_clock)();
        let key = self.source.checkpoint_key();
        let checkpoint = self.repo.get_mail_checkpoint(&key)?;
        let (since, received_floor) = match checkpoint {
            Some(c) => (c - CHECKPOINT_OVERLAP, c - MAX_MAIL_AGE),
            None => (now - FIRST_RUN_LOOKBACK, now - FIRST_RUN_LOOKBACK),
        };
        // Handled-mail records are purged after MAIL_KEEP_DAYS; a mail older than
        // the safe part of that window could be re-ingested after its record is gone,
        // however old the checkpoint is (a poll that failed for months).
        let record_floor = now - chrono::Duration::days(MAIL_KEEP_DAYS - MAIL_RECORD_MARGIN_DAYS);
        // With no received time to judge by, a listing that would reach back past
        // that window cannot be trusted either.
        let undated_too_old = since < record_floor;
        // Never mail from before today 00:00 local (P18.16): not after an
        // outage, a restart or an upgrade, and not on a new install. A watcher
        // that was reading at midnight (its checkpoint within the overlap of
        // 00:00) still finishes yesterday's last minutes: the floor moves back
        // to the overlap before its checkpoint, never further. On a quiet
        // mailbox (an old checkpoint) a good poll of this process within the
        // overlap of 00:00 says the same: the floor moves back to the overlap
        // before midnight. Otherwise (an outage, a restart) the full floor.
        let today = local_midnight(now);
        let polled_at_midnight = self
            .last_good_poll
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_some_and(|t| t >= today - CHECKPOINT_OVERLAP);
        let floor = match checkpoint {
            Some(c) if c >= today - CHECKPOINT_OVERLAP => today.min(c - CHECKPOINT_OVERLAP),
            _ if polled_at_midnight => today - CHECKPOINT_OVERLAP,
            _ => today,
        };
        // A mail this process is still retrying is not "mail from before
        // today" (P18.19): it keeps its retries across midnight. Only it is
        // exempt from the today floor; the other floors still apply to it.
        let retry_floor = received_floor.max(record_floor);
        self.forget_stale_retries(floor);
        let (list_since, list_received) = if self.retrying_any() { (since, retry_floor) } else { (since.max(floor), retry_floor.max(floor)) };
        let since = since.max(floor);
        let received_floor = retry_floor.max(floor);
        // The source filters by received time too where it can (Graph); each
        // mail's received time is checked again below, for a source that cannot.
        let headers = self.source.list_changed_received_since(list_since, list_received, LIST_LIMIT).await?;
        let mut report = PollReport {
            listed: headers.len(),
            ..Default::default()
        };
        if headers.len() >= LIST_LIMIT {
            warn!("EmailWatcher: listing hit {LIST_LIMIT} messages changed since {since}; the rest wait for later polls");
        }

        // The checkpoint may pass a message only once it is settled: done,
        // given up on, gone, or too old. One still being retried holds it,
        // though later messages are still processed (and recorded, so the
        // next poll skips them cheaply).
        let mut advance_to = checkpoint;
        let mut held = false;
        // The last fetch failed temporarily (P17.8), and the poll's end if one ends it.
        let mut in_a_row = false;
        let mut ended = None;
        for h in &headers {
            // Between two mails, never inside one (P17.7): what was settled
            // still moves the checkpoint, the rest waits for the next start.
            if self.stop_asked() {
                info!("EmailWatcher: stopping; the mails not yet read wait for the next start");
                break;
            }
            let floor = if self.retrying(&h.id) { retry_floor } else { received_floor };
            let settled = match self.handle(h, floor, undated_too_old, &mut report, &mut in_a_row).await? {
                Step::Settled => true,
                Step::Held => false,
                Step::EndPoll(e) => {
                    ended = Some(e);
                    break;
                }
            };
            if !settled {
                held = true;
            } else if !held && advance_to.is_none_or(|c| h.modified_at > c) {
                advance_to = Some(h.modified_at);
            }
        }
        if advance_to != checkpoint {
            if let Some(t) = advance_to {
                self.repo.set_mail_checkpoint(&key, t)?;
            }
        }
        // The mailbox asked to wait or is not answering: the poll fails, so the
        // loop's backoff applies (and a `RetryAfter` in the chain is honoured).
        if report.too_old > 0 {
            info!(
                "EmailWatcher: {} message(s) skipped as too old (received before {received_floor})",
                report.too_old
            );
        }
        if let Some(e) = ended {
            return Err(e);
        }
        *self.last_good_poll.lock().unwrap_or_else(|e| e.into_inner()) = Some(now);
        if report.fetched > 0 {
            info!(
                "EmailWatcher: {} new message(s); {} processed, {} retrying, {} failed",
                report.fetched, report.processed, report.retrying, report.failed
            );
        }
        Ok(report)
    }

    /// Deal with one listed message: settled (the checkpoint may pass it),
    /// held, or the poll ends here (P17.8). `in_a_row`: the fetch before this
    /// one failed temporarily.
    async fn handle(
        &self,
        h: &MailHeader,
        received_floor: DateTime<Utc>,
        undated_too_old: bool,
        report: &mut PollReport,
        in_a_row: &mut bool,
    ) -> Result<Step> {
        let key = key_for(&h.internet_message_id, &h.id);
        // E-07, and the heart of read-only ingest: seen before, nothing to
        // do, whatever the mailbox says about read state.
        if self.repo.get_processed_mail(&key)?.is_some() {
            report.already_seen += 1;
            // Settled: nothing of it is retried any more (P18.19).
            self.attempts().remove(&h.id);
            self.forget_temporary(Lane::Listing, &h.id);
            return Ok(Step::Settled);
        }
        if h.received_at.map_or(undated_too_old, |r| r < received_floor) {
            // One INFO line per poll counts them (P18.16); the detail is for debugging.
            debug!(
                "EmailWatcher: not ingesting '{}' from {}: received {}, before {received_floor}",
                h.subject,
                h.from_address,
                h.received_at.map(|r| r.to_rfc3339()).unwrap_or_default()
            );
            report.too_old += 1;
            // Settled for good: nothing keeps it on the held line (P18.19).
            self.attempts().remove(&h.id);
            self.forget_temporary(Lane::Listing, &h.id);
            return Ok(Step::Settled);
        }
        // Its fetch failed temporarily and the next try is not due (P17.8):
        // held without a fetch, and no part of "in a row".
        if self.not_yet_due(Lane::Listing, &h.id) {
            debug!("EmailWatcher: '{}' waits for its next try", h.subject);
            return Ok(Step::Held);
        }
        if report.fetched >= FETCH_LIMIT {
            return Ok(Step::Held);
        }

        report.fetched += 1;
        // A panic while fetching or reading this mail fails this mail only (P17.3).
        let result = match panic_as_error(caught(self.source.fetch_mail(&h.id)).await) {
            Ok(mail) => {
                *in_a_row = false;
                self.forget_temporary(Lane::Listing, &h.id);
                panic_as_error(caught(self.process_mail(&mail)).await).map(|handled| (mail, handled))
            }
            Err(e) if e.chain().any(|c| c.is::<MailGone>()) => {
                info!("EmailWatcher: '{}' left the inbox before it was read; skipped", h.subject);
                *in_a_row = false;
                self.attempts().remove(&h.id);
                self.forget_temporary(Lane::Listing, &h.id);
                return Ok(Step::Settled);
            }
            Err(e) => match self.fetch_failure(Lane::Listing, &h.id, &e) {
                // The mailbox busy or out of reach (P17.8): no attempt counted.
                FetchFailure::Temporary { t, fresh } => {
                    report.retrying += 1;
                    return Ok(match self.hold_back(&h.subject, e, t, fresh, in_a_row) {
                        Ok(()) => Step::Held,
                        Err(end) => Step::EndPoll(end),
                    });
                }
                // Still not answering, past the limit: counted, the poll goes on.
                // A mail known to fail, so "in a row" is left as it is.
                FetchFailure::PastLimit => Err(e),
                // The server answered: a failure of the mail.
                FetchFailure::Answered => {
                    *in_a_row = false;
                    Err(e)
                }
            },
        };
        match result {
            Ok((_, Handled::GaveUpEarlier)) => {
                self.attempts().remove(&h.id);
                Ok(Step::Settled)
            }
            Ok((mail, Handled::Done)) => {
                self.attempts().remove(&h.id);
                if let Err(e) = self.source.mark_processed(&mail.id, MailOutcome::Processed).await {
                    // The jobs and the processed_mail row exist; marking is
                    // only a courtesy to people reading the mailbox.
                    warn!("EmailWatcher: could not mark message {} processed: {e:#}", mail.id);
                }
                report.processed += 1;
                Ok(Step::Settled)
            }
            Err(e) => Ok(if self.note_failure(h, &key, &e, report).await { Step::Settled } else { Step::Held }),
        }
    }

    /// Count a failed attempt; after [`MAX_PROCESS_ATTEMPTS`] record the
    /// message as FAILED so it stops holding the checkpoint. Returns whether
    /// it is now settled.
    async fn note_failure(&self, h: &MailHeader, key: &str, e: &anyhow::Error, report: &mut PollReport) -> bool {
        let n = {
            // From the mail's first temporary failure when it has one (P18.19): its
            // exemption from the today floor is bounded once, not restarted here.
            let paced = self.temporary_fetches().get(&(Lane::Listing, h.id.clone())).map(|p| p.first);
            let first = paced.unwrap_or_else(|| (self.clock)());
            let mut attempts = self.attempts();
            let a = attempts.entry(h.id.clone()).or_insert(Attempts { n: 0, first });
            a.n += 1;
            a.n
        };
        error!(
            "EmailWatcher: processing '{}' failed (attempt {n}/{MAX_PROCESS_ATTEMPTS}): {e:#}",
            h.subject
        );
        if n < MAX_PROCESS_ATTEMPTS {
            report.retrying += 1;
            return false;
        }
        let _ = self.repo.log_audit(
            "ERROR",
            "EMAIL",
            &format!("Gave up on email '{}' from {}: {}", h.subject, h.from_address, short_reason(e)),
        );
        if let Err(db) = self.repo.record_processed_mail(&ProcessedMail {
            internet_message_id: key.to_string(),
            source_id: Some(h.id.clone()),
            processed_at: None,
            outcome: MailOutcome::Failed.as_str().into(),
            from_address: Some(h.from_address.clone()),
            subject: Some(h.subject.clone()),
            jobs_json: self.jobs_made_by(key),
            received_at: h.received_at,
            ..Default::default()
        }) {
            // Not recorded: it must keep holding the checkpoint, or it is lost.
            warn!("EmailWatcher: could not record '{}' as failed: {db:#}", h.subject);
            report.retrying += 1;
            return false;
        }
        self.attempts().remove(&h.id);
        self.forget_temporary(Lane::Listing, &h.id);
        if let Err(e) = self.source.mark_processed(&h.id, MailOutcome::Failed).await {
            warn!("EmailWatcher: could not mark message {} failed: {e:#}", h.id);
        }
        report.failed += 1;
        true
    }

    /// The `jobs_json` of a mail given up on (P17.7): the jobs its failed
    /// readings did queue, so the desk sees them under it. `"[]"` when they
    /// cannot be read: the mail must still be recorded FAILED.
    fn jobs_made_by(&self, key: &str) -> String {
        let listed = self.repo.jobs_of_mail(key).and_then(|jobs| {
            let records: Vec<QueuedFromMail> = jobs
                .into_iter()
                .map(|j| QueuedFromMail {
                    index_str: j.index_str,
                    slug: j.slug,
                    url: j.url,
                    status: j.status.as_str().to_string(),
                    result: Enqueued::Created { id: j.id },
                    attachment_id: None,
                })
                .collect();
            Ok(serde_json::to_string(&records)?)
        });
        listed.unwrap_or_else(|e| {
            warn!("EmailWatcher: could not list the jobs of {key}, recorded as failed without them: {e:#}");
            "[]".into()
        })
    }

    /// Handle one mail that did not come from a listing, such as a saved
    /// `.eml` (plan P7.9): the same steps as a poll (parse, queue, save the
    /// attachments, record the mail and its text), without touching a
    /// mailbox. A mail handled before is left alone.
    pub async fn ingest(&self, mail: &InboundMail) -> Result<Ingested> {
        if self.repo.get_processed_mail(&mail_key(mail))?.is_some() {
            return Ok(Ingested::AlreadyHandled);
        }
        self.process_mail(mail).await?;
        Ok(Ingested::Processed)
    }

    /// Parse one message and queue its jobs (plan P4.5).
    ///
    /// Returns only after every job is persisted; any error leaves the
    /// message for the next poll. A retry after a partial failure is safe
    /// (P17.7): when the system reads a mail again by itself, a link of that
    /// mail that already has a job gets no second one (found by
    /// [`Repository::job_of_mail`], in any status, and reported as
    /// `DuplicateActive`), and an attachment job still waiting for its file gets it.
    async fn process_mail(&self, mail: &InboundMail) -> Result<Handled> {
        self.process_mail_as(mail, Reading::First).await
    }

    /// [`Self::process_mail`] for one kind of [`Reading`].
    async fn process_mail_as(&self, mail: &InboundMail, reading: Reading) -> Result<Handled> {
        let key = mail_key(mail);

        // E-07: the server can show a message as unread again (a lost flag,
        // a failed move, a journalist dragging it back). Seen before → done.
        if let Some(prev) = self.repo.get_processed_mail(&key)? {
            if prev.outcome == MailOutcome::Failed.as_str() {
                return Ok(Handled::GaveUpEarlier);
            }
            info!("EmailWatcher: {key} was already processed ({}); not queueing again", prev.outcome);
            return Ok(Handled::Done);
        }

        info!("EmailWatcher: processing email from '{}', subject '{}'", mail.from_address, mail.subject);

        let roster = self.repo.list_journalists()?;
        let groups = self.repo.list_groups()?;
        // Where the mail comes from (P18.18): recorded with every mail, so a later
        // copy of it (a forward, a re-send) is told by it.
        let origin = crate::parser::mail_origin(mail, &roster);

        // Mail ignore rules (P18.13), before any job is made and before the LLM. Never on a
        // reading a person asked for («Επεξεργασία κανονικά»), and never on a mail an
        // interrupted reading already queued from: a rule never hides jobs that exist.
        if reading != Reading::OperatorAgain && self.repo.jobs_of_mail(&key)?.is_empty() {
            let rules = self.repo.list_mail_ignore_rules()?;
            let det = crate::parser::parse(mail, &roster, &self.config.parser);
            if let Some(rule) = crate::ignore_rules::first_match(mail, &det, &rules, &roster) {
                return self.record_ignored(mail, &det, rule, origin);
            }
        }

        // Earlier copies of the same mail (P18.18); never on a reading a person asked for.
        let earlier = match (&origin, reading) {
            (Some(o), Reading::First | Reading::AutomaticAgain) => self.earlier_copies(mail, &key, o)?,
            _ => Vec::new(),
        };

        // The assist's daily limit (P23.1) counts by local day.
        let today = (self.poll_clock)().with_timezone(&chrono::Local).date_naive();
        let day = today.format("%Y-%m-%d").to_string();
        let calls_today = self.repo.assist_usage_between(&day, &day).map(|u| u.calls).unwrap_or_else(|e| {
            warn!("EmailWatcher: today's assist calls could not be read, counted as none: {e:#}");
            0
        });
        let (parsed, journal) = crate::assist::interpret_counted(
            mail,
            &roster,
            &groups,
            &self.config.parser,
            Some(self.assist.current().as_ref()),
            u32::try_from(calls_today).unwrap_or(u32::MAX),
        )
        .await;
        // At once: the call was paid for whatever becomes of the mail.
        if let Some(used) = journal.as_ref().and_then(|j| j.usage) {
            if let Err(e) = self.repo.add_assist_usage(&day, &used) {
                warn!("EmailWatcher: the assist call was not counted; the mail goes on: {e:#}");
            }
        }
        if journal.as_ref().is_some_and(|j| j.call_outcome == "capped") {
            let mut warned = self.capped_warned.lock().unwrap_or_else(|p| p.into_inner());
            if *warned != Some(today) {
                *warned = Some(today);
                warn!("LLM assist: the daily limit of calls is reached ({calls_today}); the rules decide alone until tomorrow");
            }
        }
        let default_priority = roster
            .iter()
            .find(|j| j.surname == parsed.journalist.surname)
            .map(|j| j.default_priority)
            .unwrap_or(0);
        // A name written in the mail (subject, «ΣΤΟ ΟΝΟΜΑ», «ΓΙΑ X» in the
        // text, the LLM's confirmed proposal) says whose story this copy is;
        // then only the second rule decides.
        use crate::parser::Resolution;
        let named = matches!(
            parsed.journalist.how,
            Resolution::Subject
                | Resolution::BodyFor
                | Resolution::BodyOverride
                | Resolution::BodyOverrideSender
                | Resolution::LlmAssist
        );
        let owner = StoryOwner {
            in_origin: !named && origin.as_ref().and_then(|o| o.journalist.as_deref()).is_some_and(|j| j != "MCR"),
            journalist: Some(parsed.journalist.surname.clone())
                .filter(|s| s != "MCR" && parsed.journalist.how != crate::parser::Resolution::Unresolved),
        };
        let (mut records, same_as_earlier) = self.enqueue_parsed(mail, &parsed, default_priority, reading, &earlier, &owner)?;
        self.fetch_attachments(mail, &mut records).await;
        if let Some(first) = same_as_earlier.first() {
            // No URL in the log or the audit: the site only, per link.
            let sites: Vec<String> = same_as_earlier
                .iter()
                .map(|s| match &s.url {
                    Some(u) => omni_core::urlnorm::site_for_log(u),
                    None => "attachment".into(),
                })
                .collect();
            info!(
                "EmailWatcher: {key}: {} link(s) same as earlier mail {} ({}), not queued again",
                same_as_earlier.len(),
                first.mail,
                sites.join(", ")
            );
            let _ = self.repo.log_audit(
                "INFO",
                "EMAIL",
                &format!(
                    "Email '{}' from {}: {} link(s) same as earlier mail {}, not queued again",
                    mail.subject,
                    mail.from_address,
                    same_as_earlier.len(),
                    first.mail
                ),
            );
        }

        info!(
            "EmailWatcher: {} → {} ({:?}), {} job(s), {} new",
            key,
            parsed.journalist.surname,
            parsed.journalist.how,
            records.len(),
            records.iter().filter(|r| r.result.is_new()).count()
        );
        if !parsed.warnings.is_empty() {
            let codes: Vec<String> = parsed.warnings.iter().map(warning_label).collect();
            let _ = self.repo.log_audit(
                "WARN",
                "EMAIL",
                &format!("Email '{}' from {}: {}", mail.subject, mail.from_address, codes.join(", ")),
            );
        }

        // The assist journal (P18.30), before the mail's record: a crash in
        // between reads the mail again and updates the same row. Best effort:
        // the mail goes on whatever happens to the journal.
        if let Some(entry) = &journal {
            if let Err(e) = self.repo.record_assist_journal(&key, entry, Utc::now()) {
                warn!("EmailWatcher: assist journal row not written; the mail goes on: {e:#}");
            }
        }

        let outcome = serde_json::to_value(parsed.outcome)?.as_str().unwrap_or("JOBS").to_string();
        let body = crate::mail_view::stored_text(&mail.readable_body());
        // The links the mail view will offer that the summary does not list (P19.2).
        let summary = crate::mail_view::MailParseSummary { origin, same_as_earlier, bulk: mail.is_bulk(), ..crate::mail_view::MailParseSummary::of(&parsed) }
            .with_offers(&body, &mail.subject, &outcome, &records, &self.config.parser);
        self.repo.record_processed_mail(&ProcessedMail {
            internet_message_id: key,
            source_id: Some(mail.id.clone()),
            processed_at: None,
            outcome,
            from_address: Some(mail.from_address.clone()),
            subject: Some(mail.subject.clone()),
            jobs_json: serde_json::to_string(&records)?,
            // What the MCR mail view shows (plan P7.6).
            received_at: mail.received_at,
            from_name: Some(mail.from_name.clone()),
            to: mail.to.clone(),
            cc: mail.cc.clone(),
            body_text: Some(body),
            attachments_json: (!mail.attachments.is_empty())
                .then(|| serde_json::to_string(&mail.attachments))
                .transpose()?,
            parse_json: Some(serde_json::to_string(&summary)?),
            ignored_rule_id: None,
            ignored_rule_name: None,
        })?;
        Ok(Handled::Done)
    }

    /// The recorded mails within [`DEFAULT_DEDUP_WINDOW_HOURS`] of `mail` that
    /// are the same mail (P18.18): their stored origin is the same as
    /// `origin`. Newest first; never `mail` itself (`key`), so a re-read of an
    /// interrupted mail never finds its own links here. A mail recorded before
    /// origins were kept has none and never matches.
    fn earlier_copies(&self, mail: &InboundMail, key: &str, origin: &crate::parser::MailOrigin) -> Result<Vec<EarlierCopy>> {
        // Mail time to mail time, so a replayed `.eml` behaves as in production.
        let at = mail.received_at.unwrap_or_else(|| (self.poll_clock)());
        let near = self.repo.mails_near(at, DEFAULT_DEDUP_WINDOW_HOURS, key)?;
        Ok(near
            .into_iter()
            .filter(|m| {
                m.parse_json
                    .as_deref()
                    .and_then(|p| serde_json::from_str::<crate::mail_view::MailParseSummary>(p).ok())
                    .and_then(|s| s.origin)
                    .is_some_and(|o| o.same_as(origin))
            })
            .map(|m| EarlierCopy {
                from: m.from_name.filter(|n| !n.trim().is_empty()).or(m.from_address),
                at: m.received_at.or(m.processed_at),
                attachments: m.attachments_json.as_deref().and_then(|j| serde_json::from_str(j).ok()).unwrap_or_default(),
                key: m.internet_message_id,
            })
            .collect())
    }

    /// The job an earlier copy of the same mail made for `job` (P18.18): a
    /// link by its address; an attached video by the earlier mail's
    /// attachment of the same file name and size; and only a job `owner`
    /// says is this mail's story too. `None`: queue it as usual.
    fn earlier_job(
        &self,
        mail: &InboundMail,
        job: &crate::parser::ParsedJob,
        earlier: &[EarlierCopy],
        owner: &StoryOwner,
    ) -> Result<Option<crate::mail_view::SameAsEarlier>> {
        let found = |e: &EarlierCopy, job_id: i64, url: Option<String>, attachment_id: Option<String>| {
            crate::mail_view::SameAsEarlier { url, attachment_id, job_id, mail: e.key.clone(), from: e.from.clone(), at: e.at }
        };
        // The earlier job is this mail's story too: the origin names a journalist,
        // or this mail resolves to the journalist of that job.
        let ours = |id: i64| -> Result<bool> {
            Ok(owner.in_origin || self.repo.get_job(id)?.is_some_and(|j| owner.journalist.as_deref() == Some(j.journalist.as_str())))
        };
        match &job.attachment_id {
            None => {
                for e in earlier {
                    if let Some((id, _)) = self.repo.job_of_mail(&e.key, &job.url)? {
                        if ours(id)? {
                            return Ok(Some(found(e, id, Some(job.url.clone()), None)));
                        }
                    }
                }
            }
            Some(att_id) => {
                let Some(meta) = mail.attachments.iter().find(|a| a.id == *att_id) else {
                    return Ok(None);
                };
                for e in earlier {
                    for theirs in e.attachments.iter().filter(|a| a.name == meta.name && a.size == meta.size) {
                        let url = crate::parser::attachment_url(&e.key, &theirs.id);
                        if let Some((id, _)) = self.repo.job_of_mail(&e.key, &url)? {
                            if ours(id)? {
                                return Ok(Some(found(e, id, None, Some(att_id.clone()))));
                            }
                        }
                    }
                }
            }
        }
        Ok(None)
    }

    /// Record `mail` as ignored by `rule` (P18.13): nothing queued, no
    /// attachment downloaded, the mail's text and what the parser saw kept
    /// for the «Αγνοημένα» list, and the rule's count moved on.
    fn record_ignored(
        &self,
        mail: &InboundMail,
        det: &ParsedEmail,
        rule: &MailIgnoreRule,
        origin: Option<crate::parser::MailOrigin>,
    ) -> Result<Handled> {
        info!("EmailWatcher: '{}' from {} ignored by mail rule #{}", mail.subject, mail.from_address, rule.id);
        let body = crate::mail_view::stored_text(&mail.readable_body());
        // The links the mail view will offer that the summary does not list (P19.2).
        let summary = crate::mail_view::MailParseSummary { origin, bulk: mail.is_bulk(), ..crate::mail_view::MailParseSummary::of(det) }
            .with_offers(&body, &mail.subject, IGNORED_OUTCOME, &[], &self.config.parser);
        self.repo.record_processed_mail(&ProcessedMail {
            internet_message_id: mail_key(mail),
            source_id: Some(mail.id.clone()),
            processed_at: None,
            outcome: IGNORED_OUTCOME.into(),
            from_address: Some(mail.from_address.clone()),
            subject: Some(mail.subject.clone()),
            jobs_json: "[]".into(),
            received_at: mail.received_at,
            from_name: Some(mail.from_name.clone()),
            to: mail.to.clone(),
            cc: mail.cc.clone(),
            body_text: Some(body),
            attachments_json: (!mail.attachments.is_empty())
                .then(|| serde_json::to_string(&mail.attachments))
                .transpose()?,
            parse_json: Some(serde_json::to_string(&summary)?),
            ignored_rule_id: Some(rule.id),
            ignored_rule_name: Some(rule.name.clone()),
        })?;
        if let Err(e) = self.repo.note_mail_ignore_rule_match(rule.id, Utc::now()) {
            warn!("EmailWatcher: could not count the match of mail rule #{}: {e:#}", rule.id);
        }
        let _ = self.repo.log_audit(
            "INFO",
            "EMAIL",
            &format!("Email '{}' from {} ignored by rule #{} ({})", mail.subject, mail.from_address, rule.id, rule.name),
        );
        Ok(Handled::Done)
    }

    /// Download each newly queued attachment and release its job (plan P4.6).
    ///
    /// Never fails the message: the jobs already exist, and retrying the mail
    /// would only find them again. A failed download leaves its job as
    /// MANUAL_DOWNLOAD with an event saying why, which is where a human looks;
    /// one that may pass is tried again by [`Self::retry_attachments`] (P25.10).
    /// An attachment job an interrupted reading of this mail left without its
    /// file gets it now (P17.7); a download is written over whatever that
    /// reading left at the same path.
    async fn fetch_attachments(&self, mail: &InboundMail, records: &mut [QueuedFromMail]) {
        for rec in records.iter_mut() {
            let Some(att_id) = rec.attachment_id.clone() else {
                continue;
            };
            let Some(id) = self.attachment_job_to_fill(mail, &rec.result) else {
                continue;
            };
            let name = mail
                .attachments
                .iter()
                .find(|a| a.id == att_id)
                .map(|a| a.name.clone())
                .unwrap_or_default();
            match self.save_attachment(&mail.id, &att_id, &name, id).await {
                Ok(true) => rec.status = JobStatus::Pending.as_str().into(),
                Ok(false) => {}
                Err(e) => {
                    let passes = self.source.tries_attachments_again() && attachment_failure_passes(&e);
                    let next = passes.then(|| (self.clock)() + pacing_wait(1, asked_wait(&e)));
                    self.attachment_not_saved(id, &name, &e, next);
                }
            }
        }
    }

    /// Download one attachment and release its job `id`. `Ok(false)`: MCR
    /// changed the job meanwhile, and it is left as it is.
    async fn save_attachment(&self, mail_id: &str, att_id: &str, name: &str, id: i64) -> Result<bool> {
        let path = self.download_for_job(mail_id, att_id, name, id).await?;
        self.release_attachment(name, id, &path)
    }

    /// [`Self::save_attachment`] for a try after the first (P25.10). A person may
    /// have put the same video into Dalet for the other job while this one
    /// downloaded: then this one is final and is not released.
    async fn save_attachment_again(&self, mail_id: &str, att_id: &str, name: &str, id: i64) -> Result<bool> {
        let path = self.download_for_job(mail_id, att_id, name, id).await?;
        if let Some(other) = self.repo.attachment_taken_by(id)? {
            info!("EmailWatcher: the attachment of job #{id} is with job #{other}; not released");
            self.repo.attachment_try_failed(id, &attachment_taken_message(other), None)?;
            return Ok(false);
        }
        self.release_attachment(name, id, &path)
    }

    async fn download_for_job(&self, mail_id: &str, att_id: &str, name: &str, id: i64) -> Result<PathBuf> {
        let dest = self
            .attachments_dir
            .join(id.to_string())
            .join(format!("source.{}", attachment_extension(name)));
        self.source.download_attachment(mail_id, att_id, &dest).await
    }

    fn release_attachment(&self, name: &str, id: i64, path: &std::path::Path) -> Result<bool> {
        let released = self.repo.attach_source(id, &path.to_string_lossy())?;
        if released {
            info!("EmailWatcher: attachment '{name}' saved for job #{id}");
        } else {
            info!("EmailWatcher: job #{id} was changed by MCR before its attachment arrived");
        }
        Ok(released)
    }

    /// Record on the job that its attachment was not saved: tried again at
    /// `next`, or left to a person (P25.10).
    fn attachment_not_saved(&self, id: i64, name: &str, e: &anyhow::Error, next: Option<DateTime<Utc>>) {
        warn!("EmailWatcher: attachment '{name}' for job #{id} not saved: {e:#}");
        let reason = short_reason(e);
        let message = match next {
            Some(_) => format!("Could not save the attachment '{name}' from the email yet ({reason}); it is tried again by itself"),
            None => format!("Could not save the attachment '{name}' from the email ({reason}); download it from the mail by hand"),
        };
        if let Err(e) = self.repo.attachment_try_failed(id, &message, next) {
            warn!("EmailWatcher: the failed attachment of job #{id} was not recorded: {e:#}");
        }
    }

    /// Since when an attachment is being tried: its job's age, or the time of
    /// its next try when that is unknown.
    fn attachment_age(w: &WaitingAttachment, now: DateTime<Utc>) -> chrono::Duration {
        w.created_at.or(w.not_before).map_or(chrono::Duration::zero(), |t| now - t)
    }

    /// Give the attachments that wait past the retry limit, or whose mail has an
    /// other job that has them, to a person (P25.10). Database only: it never fails a poll.
    fn end_overdue_attachments(&self) {
        let waiting = match self.repo.attachments_waiting() {
            Ok(w) => w,
            Err(e) => {
                warn!("EmailWatcher: the attachments waiting for another try could not be read: {e:#}");
                return;
            }
        };
        let (now, limit) = ((self.clock)(), self.retry_limit());
        for w in waiting {
            let message = if let Some(other) = w.other {
                attachment_taken_message(other)
            } else if Self::attachment_age(&w, now) > limit {
                format!("The attachment could not be saved from the email for over {} min; download it from the mail by hand", limit.num_minutes())
            } else {
                continue;
            };
            match self.repo.attachment_try_failed(w.job_id, &message, None) {
                Ok(true) => warn!("EmailWatcher: the attachment of job #{} is not tried again", w.job_id),
                Ok(false) => {}
                Err(e) => warn!("EmailWatcher: the wait of job #{} for its attachment could not be ended: {e:#}", w.job_id),
            }
        }
    }

    /// Download the attachments whose next try is due (P25.10), oldest first,
    /// for at most [`ATTACHMENT_RETRY_BUDGET`] a poll. The list is read again
    /// before each one: MCR, or a reading of this poll, may have changed it. A
    /// job whose attachment another has is never tried, or one video would air twice.
    async fn retry_attachments(&self) {
        let started = Instant::now();
        let mut tried = HashSet::new();
        while !self.stop_asked() && started.elapsed() < ATTACHMENT_RETRY_BUDGET {
            let waiting = match self.repo.attachments_waiting() {
                Ok(w) => w,
                Err(e) => {
                    warn!("EmailWatcher: the attachments waiting for another try could not be read: {e:#}");
                    return;
                }
            };
            let (now, limit) = ((self.clock)(), self.retry_limit());
            let due = |w: &WaitingAttachment| {
                w.other.is_none() && w.not_before.is_some_and(|t| t <= now) && Self::attachment_age(w, now) <= limit
            };
            let Some(w) = waiting.into_iter().find(|w| due(w) && !tried.contains(&w.job_id)) else {
                return;
            };
            tried.insert(w.job_id);
            if !self.retry_attachment(&w).await {
                return;
            }
        }
    }

    /// One more try of a waiting attachment. `false`: no further one in this
    /// poll, the mailbox (or the database) has trouble.
    async fn retry_attachment(&self, w: &WaitingAttachment) -> bool {
        let id = w.job_id;
        let Some(key) = w.email_message_id.as_deref() else {
            return true;
        };
        let mail = match self.repo.get_processed_mail(key) {
            Ok(m) => m,
            Err(e) => {
                warn!("EmailWatcher: the mail of job #{id} could not be read to save its attachment: {e:#}");
                return false;
            }
        };
        // Not recorded: the mail is being read again, and that reading fills the job.
        let Some((mail_id, attachments)) = mail.and_then(|m| Some((m.source_id?, m.attachments_json))) else {
            return true;
        };
        // A mail without a Message-ID has a key of its own but no id in the link.
        let att_id = [key, ""].iter().find_map(|mid| w.url.strip_prefix(&crate::parser::attachment_url(mid, "")));
        let Some(att_id) = att_id else {
            return true;
        };
        let name = attachments
            .and_then(|j| serde_json::from_str::<Vec<AttachmentMeta>>(&j).ok())
            .and_then(|list| list.into_iter().find(|a| a.id == att_id))
            .map(|a| a.name)
            .unwrap_or_default();
        let e = match caught(self.save_attachment_again(&mail_id, att_id, &name, id)).await {
            Ok(Ok(_)) => return true,
            Ok(Err(e)) => e,
            // A panic is this job's own failure and never ends the poll (P17.3).
            Err(text) => {
                self.attachment_not_saved(id, &name, &anyhow::anyhow!("internal error: {text}"), None);
                return true;
            }
        };
        if !attachment_failure_passes(&e) {
            self.attachment_not_saved(id, &name, &e, None);
            return true;
        }
        // As long again as it has been tried so far: the wait doubles with no counter.
        let now = (self.clock)();
        let so_far = Self::attachment_age(w, now).to_std().unwrap_or_default().clamp(PACING_FIRST, PACING_MAX);
        let asked = match asked_wait(&e) {
            Temporary::RetryAfter(d) => d,
            Temporary::Other => Duration::ZERO,
        };
        let wait = chrono::Duration::from_std(so_far.max(asked)).unwrap_or(chrono::Duration::seconds(600));
        self.attachment_not_saved(id, &name, &e, Some(now + wait));
        false
    }

    /// The attachment job whose file is to be downloaded now: one just queued,
    /// or (P17.7) one of this mail still parked as MANUAL_DOWNLOAD with no
    /// source. One that has its source, that MCR moved on, or that another mail
    /// made is left as it is; so is one whose attachment another job of the
    /// mail has (P25.10): the job found is the mail's oldest, not the only one.
    fn attachment_job_to_fill(&self, mail: &InboundMail, result: &Enqueued) -> Option<i64> {
        match result {
            Enqueued::Created { id } => Some(*id),
            Enqueued::DuplicateActive { existing_id } => match self.repo.get_job(*existing_id) {
                Ok(Some(j))
                    if j.status == JobStatus::ManualDownload
                        && j.source_path.is_none()
                        && j.email_message_id.as_deref() == Some(mail_key(mail).as_str()) =>
                {
                    match self.repo.attachment_taken_by(j.id) {
                        Ok(None) => Some(j.id),
                        Ok(Some(other)) => {
                            info!("EmailWatcher: the attachment of job #{} is with job #{other}; not downloaded", j.id);
                            None
                        }
                        Err(e) => {
                            warn!("EmailWatcher: could not check who has the attachment of job #{}; not downloaded: {e:#}", j.id);
                            None
                        }
                    }
                }
                Ok(_) => None,
                Err(e) => {
                    warn!("EmailWatcher: could not read job #{existing_id} to save its attachment: {e:#}");
                    None
                }
            },
            Enqueued::DuplicateRecent { .. } => None,
        }
    }

    fn enqueue_parsed(
        &self,
        mail: &InboundMail,
        parsed: &ParsedEmail,
        default_priority: i32,
        reading: Reading,
        earlier: &[EarlierCopy],
        owner: &StoryOwner,
    ) -> Result<(Vec<QueuedFromMail>, Vec<crate::mail_view::SameAsEarlier>)> {
        let journalist = &parsed.journalist.surname;
        let mut notes = format!("Email: {}", mail.subject);
        if !parsed.warnings.is_empty() {
            let codes: Vec<String> = parsed.warnings.iter().map(warning_label).collect();
            notes.push_str(&format!(" [{}]", codes.join(", ")));
        }
        // Urgent mail goes ahead of the journalist's usual place in the queue.
        let priority = default_priority + if parsed.urgent { URGENT_PRIORITY_BOOST } else { 0 };
        let (folder_subject, folder_day) = mail_folder_inputs(&mail.subject, mail.received_at);

        let mut out = Vec::new();
        let mut same_as_earlier = Vec::new();
        for job in parsed.jobs() {
            let slug = omni_core::slug::compose(&job.index_str, journalist, &job.keyword);
            // Attachment jobs are parked as MANUAL_DOWNLOAD until their file
            // is on disk (`fetch_attachments`), so no worker can lease one
            // first. If the download fails they stay there, for MCR.
            let (status, method) = match job.tier {
                Tier::Attachment => (JobStatus::ManualDownload, Some("attachment")),
                // A locker link a worker can take (P11.15a, P11.15b: a share of one file fetched
                // directly, a locker page the browser opens, each while its switch is on) goes to
                // the pipeline; the others wait for MCR as before.
                Tier::Locker if omni_core::locker::queued_for_a_worker(&job.url, &self.config.locker) => (JobStatus::Pending, Some("locker")),
                Tier::Locker => (job.status, Some("locker")),
                _ => (job.status, None),
            };
            let new = NewJob {
                url: job.url.clone(),
                slug: slug.clone(),
                journalist: journalist.clone(),
                keyword: job.keyword.clone(),
                index_str: job.index_str.clone(),
                priority,
                status,
                submitted_by_user_id: None,
                notes: Some(notes.clone()),
                email_source: Some(mail.from_address.clone()),
                email_message_id: Some(mail_key(mail)),
                extraction_method: method.map(String::from),
                group_code: parsed.group.as_ref().map(|g| g.code.clone()),
                max_videos: job.max_videos.map(i64::from),
                parent_job_id: None,
                queued_by_operator: false,
                mail_subject: Some(folder_subject.clone()),
                mail_day: Some(folder_day),
                // After the assist: a keyword the model or the link's title gave is `llm` / `link_title` (P21.4b).
                keyword_source: Some(job.keyword_from.as_str().to_string()),
                source_title: job.source_title.clone(),
            };
            // When the system reads a mail again by itself, a link of that mail
            // that already has a job gets no second one (P17.7): an interrupted
            // reading (a stop, a crash, a failed record) made it, and `enqueue`
            // would not see it once it left PENDING (a locker link waiting for
            // MCR, an attachment without its file). An operator's reprocess
            // queues as before, with URL dedup only.
            let made = match reading {
                Reading::First | Reading::AutomaticAgain => self.repo.job_of_mail(&mail_key(mail), &job.url)?,
                Reading::OperatorAgain => None,
            };
            // A forward or a re-send of a mail already taken in (P18.18): a link (or
            // attached video) gets no job when an earlier mail of the same origin made
            // one for it, in any status, and that origin names a roster journalist or
            // this mail resolves to the journalist of that job; this mail's own job
            // (above) wins. Only the call to `enqueue` is skipped; no job is made any
            // other way. The check and `enqueue` are not one transaction: a second
            // process reading the other copy at the same moment (`mail-ingest` beside
            // the daemon) can at worst make the one extra job of before, never lose one.
            if made.is_none() {
                if let Some(same) = self.earlier_job(mail, job, earlier, owner)? {
                    info!(
                        "EmailWatcher: a link on {} came with earlier mail {} as job #{}",
                        same.url.as_deref().map(omni_core::urlnorm::site_for_log).unwrap_or_else(|| "attachment".into()),
                        same.mail,
                        same.job_id
                    );
                    same_as_earlier.push(same);
                    continue;
                }
            }
            let (result, status) = match made {
                Some((existing_id, now)) => {
                    info!(
                        "EmailWatcher: a link on {} already queued from this mail as job #{existing_id}",
                        omni_core::urlnorm::site_for_log(&job.url)
                    );
                    (Enqueued::DuplicateActive { existing_id }, now)
                }
                None => {
                    let result = if reading == Reading::AutomaticAgain {
                        self.repo.enqueue_automatic(&new, DEFAULT_DEDUP_WINDOW_HOURS)?
                    } else {
                        self.repo.enqueue(&new, DEFAULT_DEDUP_WINDOW_HOURS)?
                    };
                    match &result {
                        Enqueued::Created { id } => info!("EmailWatcher: queued job #{id} {slug} ({})", status.as_str()),
                        Enqueued::DuplicateActive { existing_id } => {
                            info!("EmailWatcher: a link on {} already queued as job #{existing_id}", omni_core::urlnorm::site_for_log(&job.url))
                        }
                        Enqueued::DuplicateRecent { existing_id } => {
                            info!("EmailWatcher: a link on {} delivered recently as job #{existing_id}", omni_core::urlnorm::site_for_log(&job.url))
                        }
                    }
                    (result, status)
                }
            };
            out.push(QueuedFromMail {
                index_str: job.index_str.clone(),
                slug,
                url: job.url.clone(),
                status: status.as_str().to_string(),
                result,
                attachment_id: job.attachment_id.clone(),
            });
        }
        Ok((out, same_as_earlier))
    }
}

/// Whose story the mail being read is, for [`EmailWatcher::earlier_job`] (P18.18).
struct StoryOwner {
    /// Its origin names a roster journalist (not the MCR desk): a journalist's
    /// mail re-sent or forwarded, whoever passed it on, and the mail itself
    /// names nobody explicitly (subject, «ΣΤΟ ΟΝΟΜΑ», LLM).
    in_origin: bool,
    /// The journalist the parser resolved for it; `None` when unresolved or the desk.
    journalist: Option<String>,
}

/// A recorded mail that is the same mail as the one being read (P18.18).
struct EarlierCopy {
    key: String,
    /// Its sender's name, else address.
    from: Option<String>,
    /// When it arrived, else when it was handled.
    at: Option<DateTime<Utc>>,
    attachments: Vec<crate::mail::AttachmentMeta>,
}

/// Priority added to jobs from a mail whose subject is urgent (plan P4.5).
/// Defined in omni-core, where the desk's "late" rule needs it too (P11.3b).
pub use omni_core::models::URGENT_PRIORITY_BOOST;

/// Which reading of a mail this is (P17.7).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Reading {
    /// The poll, or `ingest`: a mail not recorded yet (perhaps read before and
    /// interrupted).
    First,
    /// The system's own re-read of a mail it gave up on (P11.11b): queued with
    /// [`Repository::enqueue_automatic`].
    AutomaticAgain,
    /// An operator asked for the mail to be read again (P4.25): queued with
    /// [`Repository::enqueue`], URL dedup only.
    OperatorAgain,
}

enum Handled {
    Done,
    GaveUpEarlier,
}

/// The path a message is fetched on (P17.8): its pacing on one path does not
/// touch the other.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Lane {
    /// The poll's listing ([`EmailWatcher::handle`]).
    Listing,
    /// A request to read a mail again ([`EmailWatcher::reprocess_requested`]).
    Reread,
}

/// The failed processing attempts of a message (P18.19: since when, for the
/// bound on its exemption from the today floor).
#[derive(Debug, Clone, Copy)]
struct Attempts {
    n: u32,
    /// The first failed attempt, on [`EmailWatcher::clock`].
    first: DateTime<Utc>,
}

/// A message whose fetch failed temporarily (P17.8).
#[derive(Debug, Clone, Copy)]
struct Paced {
    /// When it first failed temporarily: the retry limit counts from here.
    first: DateTime<Utc>,
    /// Temporary failures so far.
    tries: u32,
    /// Not fetched again before this.
    next_try: DateTime<Utc>,
}

/// How long a mail is held for a temporary fetch error before the `mail` health
/// line says so (P17.8b): shorter holds are blips the pacing absorbs.
const HELD_MAIL_VISIBLE_AFTER: Duration = Duration::from_secs(15 * 60);

/// The first wait after a temporary fetch failure; it doubles with each one.
const PACING_FIRST: Duration = Duration::from_secs(60);
/// The longest wait between two tries of a message that fails temporarily.
const PACING_MAX: Duration = Duration::from_secs(600);

/// How long a message waits after its `tries`-th temporary failure `t`:
/// 60 s doubling to at most 600 s, and never less than the server asked.
fn pacing_wait(tries: u32, t: Temporary) -> chrono::Duration {
    let doubled = PACING_FIRST.saturating_mul(1u32 << tries.saturating_sub(1).min(10)).min(PACING_MAX);
    let asked = match t {
        Temporary::RetryAfter(d) => d,
        Temporary::Other => Duration::ZERO,
    };
    chrono::Duration::from_std(doubled.max(asked)).unwrap_or(chrono::Duration::seconds(600))
}

/// What a job is told when `other` of the same mail has its attachment (P25.10).
fn attachment_taken_message(other: i64) -> String {
    format!("The attachment of this email is with job #{other}; this one is not tried again")
}

/// The time one poll may spend on attachments tried again (P25.10): new mail is
/// polled between them. A download under way is finished.
const ATTACHMENT_RETRY_BUDGET: Duration = Duration::from_secs(60);

/// How long the server asked to wait, if it did, for [`pacing_wait`].
fn asked_wait(e: &anyhow::Error) -> Temporary {
    e.chain().find_map(|c| c.downcast_ref::<RetryAfter>()).map_or(Temporary::Other, |r| Temporary::RetryAfter(r.0))
}

/// What a failed fetch of a message is (P17.8).
enum FetchFailure {
    /// The server answered (a 4xx, an unreadable message, a panic): a failure
    /// of the message, counted.
    Answered,
    /// Busy, throttled or out of reach, within the retry limit: not counted.
    /// `fresh`: the message's first such failure (it was not paced before);
    /// only a fresh one can end a poll.
    Temporary { t: Temporary, fresh: bool },
    /// Still out of reach, past the retry limit: counted.
    PastLimit,
}

/// What [`EmailWatcher::handle`] did with one listed message.
enum Step {
    /// Done, given up on, gone or too old: the checkpoint may pass it.
    Settled,
    /// To be tried again: it holds the checkpoint.
    Held,
    /// Held, and the poll ends with this error (P17.8): the mailbox asked to
    /// wait or is not answering.
    EndPoll(anyhow::Error),
}

/// What [`EmailWatcher::ingest`] did with a mail.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ingested {
    /// Parsed; its jobs (if any) are queued and the mail is recorded.
    Processed,
    /// Recorded before: nothing was done.
    AlreadyHandled,
}

/// One entry of `processed_mail.jobs_json`: what the summary reply (plan
/// P5.2) tells the journalist about each link.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QueuedFromMail {
    pub index_str: String,
    pub slug: String,
    pub url: String,
    pub status: String,
    pub result: Enqueued,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attachment_id: Option<String>,
}

/// File extension for a saved attachment: the original one when it is a
/// plain short extension, else `bin` (ffprobe identifies content, not names).
fn attachment_extension(name: &str) -> String {
    name.rsplit_once('.')
        .map(|(_, e)| e.to_ascii_lowercase())
        .filter(|e| !e.is_empty() && e.len() <= 5 && e.chars().all(|c| c.is_ascii_alphanumeric()))
        .unwrap_or_else(|| "bin".into())
}

/// A warning for people: the code, and for a suggested recipient the name
/// too ("JOURNALIST_SUGGESTED: Εύη"), which is what MCR acts on.
fn warning_label(w: &crate::parser::Warning) -> String {
    match (&w.detail, w.code.as_str()) {
        (Some(d), crate::parser::warnings::JOURNALIST_SUGGESTED) => format!("{}: {d}", w.code),
        _ => w.code.clone(),
    }
}

/// What a mail's job gives the repository to name and number the mail's
/// folder (P21.1): the subject without its `RE:`/`FW:` prefixes, and the local
/// date the mail arrived (the server is in Athens), so one mail never splits
/// across midnight. With no received time the local date now is taken: it
/// only places the folder and is never shown as the mail's time.
pub fn mail_folder_inputs(subject: &str, received_at: Option<DateTime<Utc>>) -> (String, chrono::NaiveDate) {
    let subject = crate::parser::subject_without_prefixes(&omni_core::translit::translit(subject));
    let day = received_at
        .map(|t| t.with_timezone(&chrono::Local).date_naive())
        .unwrap_or_else(|| chrono::Local::now().date_naive());
    (subject, day)
}

/// Idempotency key: the Message-ID, or the provider id for the rare message
/// that has none (a hand-crafted or broken sender).
pub fn mail_key(mail: &InboundMail) -> String {
    key_for(&mail.internet_message_id, &mail.id)
}

fn key_for(internet_message_id: &str, provider_id: &str) -> String {
    let mid = internet_message_id.trim();
    if mid.is_empty() {
        format!("source:{provider_id}")
    } else {
        mid.to_string()
    }
}
/// Consecutive failures before the mail check turns Degraded (plan P4.2).
/// One failed poll is a blip — a Graph 503, a DNS hiccup — and a panel that
/// flaps on every blip teaches operators to ignore it.
pub const DEGRADED_AFTER_FAILURES: u32 = 3;
/// An outage this long is Down, not Degraded.
pub const DOWN_AFTER: Duration = Duration::from_secs(600);
/// Ceiling for the exponential backoff between failing polls.
pub const MAX_BACKOFF: Duration = Duration::from_secs(600);

/// Poll pacing and health escalation across consecutive failures.
#[derive(Debug, Default)]
pub struct Backoff {
    failures: u32,
    since: Option<Instant>,
    retry_after: Option<Duration>,
}

impl Backoff {
    /// How long to wait before the next poll.
    pub fn next_wait(&self, poll: Duration) -> Duration {
        if self.failures == 0 {
            return poll;
        }
        let exp = poll.saturating_mul(1u32 << self.failures.min(10)).min(MAX_BACKOFF);
        exp.max(self.retry_after.unwrap_or_default())
    }

    /// Record a failure; returns the health to report, if it should change.
    pub fn failed(&mut self, e: &anyhow::Error, now: Instant) -> Option<Check> {
        self.failures += 1;
        let since = *self.since.get_or_insert(now);
        self.retry_after = e.chain().find_map(|c| c.downcast_ref::<RetryAfter>()).map(|r| r.0);
        if now.duration_since(since) >= DOWN_AFTER {
            Some(Check::down(short_reason(e)))
        } else if self.failures >= DEGRADED_AFTER_FAILURES {
            Some(Check::degraded(short_reason(e)))
        } else {
            None
        }
    }

    pub fn succeeded(&mut self) {
        *self = Self::default();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use omni_core::health::Health;

    /// A mailbox that lists nothing, or fails to list.
    struct ScriptedSource {
        fail: std::sync::atomic::AtomicBool,
    }

    #[async_trait::async_trait]
    impl MailSource for ScriptedSource {
        fn describe(&self) -> String {
            "scripted".into()
        }
        fn checkpoint_key(&self) -> String {
            "scripted:test".into()
        }
        fn is_configured(&self) -> bool {
            true
        }
        async fn list_changed(&self, _: DateTime<Utc>, _: usize) -> Result<Vec<MailHeader>> {
            if self.fail.load(std::sync::atomic::Ordering::SeqCst) {
                anyhow::bail!("cannot reach the mailbox");
            }
            Ok(Vec::new())
        }
        async fn fetch_mail(&self, id: &str) -> Result<InboundMail> {
            anyhow::bail!("no mail {id}")
        }
        async fn mark_processed(&self, _: &str, _: MailOutcome) -> Result<()> {
            Ok(())
        }
        async fn download_attachment(&self, _: &str, _: &str, _: &std::path::Path) -> Result<PathBuf> {
            anyhow::bail!("none")
        }
        async fn reply(&self, _: &str, _: &str, _: &str) -> Result<()> {
            Ok(())
        }
        async fn health(&self) -> crate::source::MailHealth {
            crate::source::MailHealth { ok: true, detail: "scripted".into() }
        }
    }

    #[tokio::test]
    async fn a_successful_poll_stamps_the_poll_time_and_a_failed_one_does_not() {
        let dir = tempfile::tempdir().unwrap();
        let repo = Repository::new(dir.path().join("omni.db")).unwrap();
        let health = HealthState::new();
        let source = Arc::new(ScriptedSource { fail: std::sync::atomic::AtomicBool::new(true) });
        let watcher = EmailWatcher::with_source(AppConfig::default(), repo, source.clone()).with_health(health.clone());
        let mut backoff = Backoff::default();
        let every = Duration::from_secs(30);

        watcher.poll_and_report(&mut backoff, every).await;
        assert_eq!(health.last_mail_poll(), None, "a failed poll is not a poll");

        source.fail.store(false, std::sync::atomic::Ordering::SeqCst);
        watcher.poll_and_report(&mut backoff, every).await;
        let first = health.last_mail_poll().expect("a successful poll stamps the time");

        source.fail.store(true, std::sync::atomic::Ordering::SeqCst);
        watcher.poll_and_report(&mut backoff, every).await;
        assert_eq!(health.last_mail_poll(), Some(first), "a failed poll leaves it as it was");
    }

    /// Lists the given headers; every fetch says the mail is gone, so a mail that
    /// passes the age gate shows up as `fetched` and nothing else happens to it.
    struct ListSource {
        headers: Vec<MailHeader>,
    }

    #[async_trait::async_trait]
    impl MailSource for ListSource {
        fn describe(&self) -> String {
            "list".into()
        }
        fn checkpoint_key(&self) -> String {
            "list:test".into()
        }
        fn is_configured(&self) -> bool {
            true
        }
        async fn list_changed(&self, _: DateTime<Utc>, _: usize) -> Result<Vec<MailHeader>> {
            Ok(self.headers.clone())
        }
        async fn fetch_mail(&self, id: &str) -> Result<InboundMail> {
            Err(MailGone(id.to_string()).into())
        }
        async fn mark_processed(&self, _: &str, _: MailOutcome) -> Result<()> {
            Ok(())
        }
        async fn download_attachment(&self, _: &str, _: &str, _: &std::path::Path) -> Result<PathBuf> {
            anyhow::bail!("none")
        }
        async fn reply(&self, _: &str, _: &str, _: &str) -> Result<()> {
            Ok(())
        }
        async fn health(&self) -> crate::source::MailHealth {
            crate::source::MailHealth { ok: true, detail: "list".into() }
        }
    }

    /// Noon today, local time: the "now" of the tests that poll, so a run just
    /// after midnight finds the same day as one at noon (P18.16).
    fn noon() -> DateTime<Utc> {
        use chrono::TimeZone;
        let day = Utc::now().with_timezone(&chrono::Local).date_naive();
        chrono::Local.from_local_datetime(&day.and_hms_opt(12, 0, 0).unwrap()).earliest().unwrap().with_timezone(&Utc)
    }

    fn header(n: u32, received_ago: Option<chrono::Duration>) -> MailHeader {
        MailHeader {
            id: format!("id{n}"),
            internet_message_id: format!("<m{n}@news.example>"),
            subject: format!("Subject {n}"),
            from_address: "sender@news.example".into(),
            received_at: received_ago.map(|a| noon() - a),
            modified_at: noon(),
        }
    }

    /// One poll over `headers` with a checkpoint `checkpoint_age` old; the report.
    async fn poll_with(headers: Vec<MailHeader>, checkpoint_age: chrono::Duration) -> PollReport {
        let dir = tempfile::tempdir().unwrap();
        let repo = Repository::new(dir.path().join("omni.db")).unwrap();
        repo.set_mail_checkpoint("list:test", noon() - checkpoint_age).unwrap();
        let watcher = EmailWatcher::with_source(AppConfig::default(), repo, Arc::new(ListSource { headers }))
            .with_poll_clock(Arc::new(noon));
        watcher.poll_changed().await.unwrap()
    }

    /// P17.7: the daemon's shutdown signal reaches a poll between two mails
    /// through the receiver the loop gives it; with no signal, never a stop.
    #[tokio::test]
    async fn the_shutdown_signal_is_heard_between_mails_and_only_once_sent() {
        let dir = tempfile::tempdir().unwrap();
        let repo = Repository::new(dir.path().join("omni.db")).unwrap();
        let headers = vec![header(1, Some(chrono::Duration::minutes(1)))];
        let mut watcher = EmailWatcher::with_source(AppConfig::default(), repo, Arc::new(ListSource { headers }));
        assert!(!watcher.stop_asked(), "a watcher with no signal stopped");

        let (tx, rx) = tokio::sync::broadcast::channel::<()>(1);
        watcher.stop_signal = Some(Arc::new(Mutex::new(rx)));
        assert!(!watcher.stop_asked(), "stopped before the signal");
        tx.send(()).unwrap();
        assert!(watcher.stop_asked());
        assert!(watcher.stop_asked(), "a stop heard once is kept");
        // The headers after it are not taken.
        let r = watcher.poll_changed().await.unwrap();
        assert_eq!(r.fetched, 0);
    }

    #[tokio::test]
    async fn after_a_long_outage_a_mail_older_than_the_record_window_is_not_ingested() {
        // Checkpoint 100 days old: the old floor (checkpoint - 72 h) would accept a mail 95 days old.
        let r = poll_with(vec![header(1, Some(chrono::Duration::days(95)))], chrono::Duration::days(100)).await;
        assert_eq!((r.too_old, r.fetched), (1, 0));
    }

    #[tokio::test]
    async fn after_a_long_outage_an_undated_header_is_not_ingested() {
        let r = poll_with(vec![header(2, None)], chrono::Duration::days(100)).await;
        assert_eq!((r.too_old, r.fetched), (1, 0));
    }

    #[tokio::test]
    async fn after_a_long_outage_a_fresh_mail_is_still_ingested() {
        let r = poll_with(vec![header(3, Some(chrono::Duration::hours(2)))], chrono::Duration::days(100)).await;
        assert_eq!((r.too_old, r.fetched), (0, 1));
    }

    #[tokio::test]
    async fn with_a_recent_checkpoint_nothing_changes() {
        let hour = chrono::Duration::hours(1);
        let r = poll_with(
            vec![
                header(4, Some(chrono::Duration::hours(2))),
                header(5, Some(chrono::Duration::days(5))),
                header(6, None),
            ],
            hour,
        )
        .await;
        // 2 h old: in; 5 days old: past the 72 h age; undated: still let in, as before.
        assert_eq!((r.too_old, r.fetched), (1, 2));
    }

    #[test]
    fn the_secret_expiry_turns_the_mail_line_amber_at_thirty_days_and_red_at_seven() {
        let today = chrono::NaiveDate::from_ymd_opt(2026, 11, 19).unwrap();
        let state = |days: i64| secret_expiry_check(Some(today + chrono::Duration::days(days)), today).map(|c| c.state);
        assert_eq!(secret_expiry_check(None, today).map(|c| c.state), None, "no date, nothing to say");
        assert_eq!(state(31), None);
        assert_eq!(state(30), Some(Health::Degraded));
        assert_eq!(state(8), Some(Health::Degraded));
        assert_eq!(state(7), Some(Health::Down));
        assert_eq!(state(0), Some(Health::Down));
        let expired = secret_expiry_check(Some(today - chrono::Duration::days(1)), today).unwrap();
        assert_eq!(expired.state, Health::Down);
        assert!(expired.detail.unwrap().contains("expired on 2026-11-18"));
    }

    /// A mailbox that names itself and counts its listings.
    struct Named {
        name: &'static str,
        listed: std::sync::atomic::AtomicUsize,
    }

    #[async_trait::async_trait]
    impl MailSource for Named {
        fn describe(&self) -> String {
            self.name.into()
        }
        fn checkpoint_key(&self) -> String {
            format!("named:{}", self.name)
        }
        fn is_configured(&self) -> bool {
            true
        }
        async fn list_changed(&self, _: DateTime<Utc>, _: usize) -> Result<Vec<MailHeader>> {
            self.listed.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(Vec::new())
        }
        async fn fetch_mail(&self, id: &str) -> Result<InboundMail> {
            anyhow::bail!("no mail {id}")
        }
        async fn mark_processed(&self, _: &str, _: MailOutcome) -> Result<()> {
            Ok(())
        }
        async fn download_attachment(&self, _: &str, _: &str, _: &std::path::Path) -> Result<PathBuf> {
            anyhow::bail!("none")
        }
        async fn reply(&self, _: &str, _: &str, _: &str) -> Result<()> {
            Ok(())
        }
        async fn health(&self) -> crate::source::MailHealth {
            crate::source::MailHealth { ok: true, detail: self.name.into() }
        }
    }

    fn named(name: &'static str) -> Arc<Named> {
        Arc::new(Named { name, listed: std::sync::atomic::AtomicUsize::new(0) })
    }

    #[tokio::test]
    async fn new_mail_settings_are_used_from_the_next_poll_and_a_poll_keeps_its_own() {
        let dir = tempfile::tempdir().unwrap();
        let repo = Repository::new(dir.path().join("omni.db")).unwrap();
        let (old, new) = (named("old-box"), named("new-box"));
        let live = LiveMail::new(MailSettings { source: old.clone(), secret_expires: None });
        let watcher = EmailWatcher::with_source(AppConfig::default(), repo, named("unused")).with_live_mail(live.clone());

        let running = watcher.snapshot();
        live.replace(MailSettings { source: new.clone(), secret_expires: chrono::NaiveDate::from_ymd_opt(2030, 1, 1) });
        // The poll that started before the save ends with the mailbox it started with.
        running.poll_once().await.unwrap();
        assert_eq!(running.source.describe(), "old-box");
        assert_eq!(old.listed.load(std::sync::atomic::Ordering::SeqCst), 1);

        let next = watcher.snapshot();
        next.poll_once().await.unwrap();
        assert_eq!(next.source.describe(), "new-box");
        assert_eq!(next.secret_expires, chrono::NaiveDate::from_ymd_opt(2030, 1, 1));
        assert_eq!(new.listed.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(old.listed.load(std::sync::atomic::Ordering::SeqCst), 1, "the old mailbox is not read again");
    }

    fn record_failed(repo: &Repository, key: &str, received_ago: chrono::Duration) {
        repo.record_processed_mail(&ProcessedMail {
            internet_message_id: key.into(),
            source_id: Some(format!("id-{key}")),
            outcome: MailOutcome::Failed.as_str().into(),
            subject: Some("Πλάνα".into()),
            received_at: Some(Utc::now() - received_ago),
            ..Default::default()
        })
        .unwrap();
    }

    #[tokio::test]
    async fn a_failed_mail_is_asked_for_again_after_the_first_good_poll_and_only_once() {
        let dir = tempfile::tempdir().unwrap();
        let repo = Repository::new(dir.path().join("omni.db")).unwrap();
        record_failed(&repo, "<young@news.example>", chrono::Duration::minutes(20));
        record_failed(&repo, "<old@news.example>", chrono::Duration::hours(3));
        let source = Arc::new(ScriptedSource { fail: std::sync::atomic::AtomicBool::new(true) });
        let watcher = EmailWatcher::with_source(AppConfig::default(), repo.clone(), source.clone());
        let pending = || repo.pending_mail_reprocess().unwrap().into_iter().map(|(k, _, _)| k).collect::<Vec<_>>();
        let (mut backoff, every) = (Backoff::default(), Duration::from_secs(30));

        watcher.live.arm_failed_retry(RETRY_AFTER_RESTART);
        watcher.poll_and_report(&mut backoff, every).await;
        assert!(pending().is_empty(), "a failed poll asks for nothing");

        source.fail.store(false, std::sync::atomic::Ordering::SeqCst);
        watcher.poll_and_report(&mut backoff, every).await;
        // Older than retry.max_age_mins (2 h): left for a person.
        assert_eq!(pending(), vec!["<young@news.example>"]);

        // The reading fails again (this mailbox has no such mail) and gives up; a tool
        // update later does not give it a second chance.
        for _ in 0..MAX_PROCESS_ATTEMPTS {
            watcher.poll_and_report(&mut backoff, every).await;
        }
        assert!(pending().is_empty());
        assert_eq!(repo.get_processed_mail("<young@news.example>").unwrap().unwrap().outcome, "FAILED");
        watcher.live.arm_failed_retry(RETRY_AFTER_TOOL_UPDATE);
        watcher.poll_and_report(&mut backoff, every).await;
        assert!(pending().is_empty(), "once per mail");
    }

    /// Lists nothing; fetching any id returns `mail`.
    struct OneMail {
        mail: InboundMail,
    }

    #[async_trait::async_trait]
    impl MailSource for OneMail {
        fn describe(&self) -> String {
            "one".into()
        }
        fn checkpoint_key(&self) -> String {
            "one:test".into()
        }
        fn is_configured(&self) -> bool {
            true
        }
        async fn list_changed(&self, _: DateTime<Utc>, _: usize) -> Result<Vec<MailHeader>> {
            Ok(Vec::new())
        }
        async fn fetch_mail(&self, _: &str) -> Result<InboundMail> {
            Ok(self.mail.clone())
        }
        async fn mark_processed(&self, _: &str, _: MailOutcome) -> Result<()> {
            Ok(())
        }
        async fn download_attachment(&self, _: &str, _: &str, _: &std::path::Path) -> Result<PathBuf> {
            anyhow::bail!("none")
        }
        async fn reply(&self, _: &str, _: &str, _: &str) -> Result<()> {
            Ok(())
        }
        async fn health(&self) -> crate::source::MailHealth {
            crate::source::MailHealth { ok: true, detail: "one".into() }
        }
    }

    /// Review round 2: MCR queued the failed mail's link by hand under the journalist and it
    /// was delivered; the system's re-read (which files the mail under MCR) makes no second job.
    #[tokio::test]
    async fn an_automatic_re_read_does_not_deliver_a_link_mcr_already_delivered() {
        let dir = tempfile::tempdir().unwrap();
        let repo = Repository::new(dir.path().join("omni.db")).unwrap();
        let url = "https://www.youtube.com/watch?v=handqueued01";
        let key = "<retry@news.example>";
        record_failed(&repo, key, chrono::Duration::minutes(20));
        let id = repo.enqueue(&NewJob::new(url, "1_NIKOLAOU_LIMANI", "NIKOLAOU"), 24).unwrap().job_id();
        assert!(repo.lease_job_by_id(id, "host:1:0", 180).unwrap());
        assert!(repo.finish(id, "host:1:0", JobStatus::Completed, None, None, None).unwrap());

        let mail = InboundMail {
            id: format!("id-{key}"),
            internet_message_id: key.into(),
            from_address: "stranger@elsewhere.example".into(),
            subject: "Πλάνα".into(),
            received_at: Some(Utc::now()),
            body_text: format!("1. ΛΙΜΑΝΙ\n{url}\n"),
            ..Default::default()
        };
        let watcher = EmailWatcher::with_source(AppConfig::default(), repo.clone(), Arc::new(OneMail { mail }));
        let (mut backoff, every) = (Backoff::default(), Duration::from_secs(30));
        watcher.live.arm_failed_retry(RETRY_AFTER_RESTART);
        watcher.poll_and_report(&mut backoff, every).await; // asks for the re-read
        watcher.poll_and_report(&mut backoff, every).await; // re-reads it

        let read = repo.get_processed_mail(key).unwrap().unwrap();
        assert_ne!(read.outcome, "FAILED", "the mail was read again");
        assert!(read.jobs_json.contains("duplicate_recent"), "{}", read.jobs_json);
        assert_eq!(repo.get_all_jobs().unwrap().len(), 1, "no second job, so no second file");
    }

    #[tokio::test]
    async fn a_failed_poll_with_an_expired_secret_says_so() {
        let dir = tempfile::tempdir().unwrap();
        let repo = Repository::new(dir.path().join("omni.db")).unwrap();
        let health = HealthState::new();
        let source = Arc::new(ScriptedSource { fail: std::sync::atomic::AtomicBool::new(true) });
        let past = chrono::Local::now().date_naive() - chrono::Duration::days(2);
        let live = LiveMail::new(MailSettings { source, secret_expires: Some(past) });
        let watcher = EmailWatcher::with_source(AppConfig::default(), repo, named("unused"))
            .with_live_mail(live)
            .with_health(health.clone());
        let mut backoff = Backoff::default();
        for _ in 0..DEGRADED_AFTER_FAILURES {
            watcher.poll_and_report(&mut backoff, Duration::from_secs(30)).await;
        }
        let check = health.all().into_iter().find(|(n, _)| n == omni_core::health::checks::MAIL).unwrap().1;
        assert!(check.detail.as_deref().unwrap_or("").contains(&format!("expired on {past}")), "{check:?}");
        assert!(check.last_error.is_some(), "the sign-in error is still kept");
    }

    #[tokio::test]
    async fn a_good_poll_with_a_secret_about_to_expire_is_reported_red() {
        let dir = tempfile::tempdir().unwrap();
        let repo = Repository::new(dir.path().join("omni.db")).unwrap();
        let health = HealthState::new();
        let source = Arc::new(ScriptedSource { fail: std::sync::atomic::AtomicBool::new(false) });
        let soon = chrono::Local::now().date_naive() + chrono::Duration::days(3);
        let live = LiveMail::new(MailSettings { source, secret_expires: Some(soon) });
        let watcher = EmailWatcher::with_source(AppConfig::default(), repo, named("unused"))
            .with_live_mail(live)
            .with_health(health.clone());
        watcher.poll_and_report(&mut Backoff::default(), Duration::from_secs(30)).await;
        let check = health.all().into_iter().find(|(n, _)| n == omni_core::health::checks::MAIL).unwrap().1;
        assert_eq!(check.state, Health::Down, "{check:?}");
        assert!(health.last_mail_poll().is_some(), "the poll itself worked");
    }

    #[test]
    fn backoff_escalates_and_honours_retry_after() {
        let poll = Duration::from_secs(30);
        let t0 = Instant::now();
        let mut b = Backoff::default();
        let err = anyhow::anyhow!("cannot reach Graph");

        assert_eq!(b.next_wait(poll), poll);
        assert!(b.failed(&err, t0).is_none(), "one blip must not flip the panel");
        assert_eq!(b.next_wait(poll), Duration::from_secs(60));
        assert!(b.failed(&err, t0).is_none());
        assert_eq!(b.failed(&err, t0).unwrap().state, Health::Degraded);
        assert!(b.next_wait(poll) <= MAX_BACKOFF);

        assert_eq!(b.failed(&err, t0 + DOWN_AFTER).unwrap().state, Health::Down);

        // A throttle longer than the backoff wins.
        let throttled = anyhow::Error::new(RetryAfter(Duration::from_secs(900))).context("fetch");
        b.failed(&throttled, t0 + DOWN_AFTER);
        assert_eq!(b.next_wait(poll), Duration::from_secs(900));

        b.succeeded();
        assert_eq!(b.next_wait(poll), poll);
    }

    /// Lists one mail; its fetch answers 503 while `down` is set (P17.8b).
    struct Flaky {
        mail: InboundMail,
        modified_at: DateTime<Utc>,
        down: std::sync::atomic::AtomicBool,
    }

    #[async_trait::async_trait]
    impl MailSource for Flaky {
        fn describe(&self) -> String {
            "flaky".into()
        }
        fn checkpoint_key(&self) -> String {
            "flaky:test".into()
        }
        fn is_configured(&self) -> bool {
            true
        }
        async fn list_changed(&self, since: DateTime<Utc>, _: usize) -> Result<Vec<MailHeader>> {
            if self.modified_at < since {
                return Ok(Vec::new());
            }
            Ok(vec![MailHeader {
                id: self.mail.id.clone(),
                internet_message_id: self.mail.internet_message_id.clone(),
                subject: self.mail.subject.clone(),
                from_address: self.mail.from_address.clone(),
                received_at: self.mail.received_at,
                modified_at: self.modified_at,
            }])
        }
        async fn fetch_mail(&self, _: &str) -> Result<InboundMail> {
            if self.down.load(std::sync::atomic::Ordering::SeqCst) {
                return Err(crate::graph::GraphError {
                    status: reqwest::StatusCode::SERVICE_UNAVAILABLE,
                    message: "Example error message".into(),
                }
                .into());
            }
            Ok(self.mail.clone())
        }
        async fn mark_processed(&self, _: &str, _: MailOutcome) -> Result<()> {
            Ok(())
        }
        async fn download_attachment(&self, _: &str, _: &str, _: &std::path::Path) -> Result<PathBuf> {
            anyhow::bail!("none")
        }
        async fn reply(&self, _: &str, _: &str, _: &str) -> Result<()> {
            Ok(())
        }
        async fn health(&self) -> crate::source::MailHealth {
            crate::source::MailHealth { ok: true, detail: "flaky".into() }
        }
    }

    /// A clock the test moves by hand.
    type Clock = Arc<dyn Fn() -> DateTime<Utc> + Send + Sync>;
    fn hand_clock() -> (Arc<Mutex<DateTime<Utc>>>, Clock) {
        let now = Arc::new(Mutex::new(Utc::now()));
        let reader = now.clone();
        (now, Arc::new(move || *reader.lock().unwrap()))
    }

    fn mail_line(health: &HealthState) -> Check {
        health.all().into_iter().find(|(n, _)| n == omni_core::health::checks::MAIL).unwrap().1
    }

    /// P17.8b: a mail held for a temporary fetch error is not on the desk, so the
    /// `mail` line turns Degraded once it has been held for 15 minutes, and Ok again
    /// once it is read.
    #[tokio::test]
    async fn a_mail_held_for_a_temporary_error_shows_on_the_mail_line_after_fifteen_minutes() {
        let dir = tempfile::tempdir().unwrap();
        let repo = Repository::new(dir.path().join("omni.db")).unwrap();
        let health = HealthState::new();
        let mail = InboundMail {
            id: "held-1".into(),
            internet_message_id: "<held-1@news.example>".into(),
            from_address: "stranger@elsewhere.example".into(),
            subject: "Πλάνα".into(),
            received_at: Some(noon() - chrono::Duration::minutes(5)),
            body_text: "Καλημέρα\n".into(),
            ..Default::default()
        };
        let source = Arc::new(Flaky {
            mail,
            modified_at: noon() - chrono::Duration::minutes(5),
            down: std::sync::atomic::AtomicBool::new(true),
        });
        let (now, clock) = hand_clock();
        let watcher = EmailWatcher::with_source(AppConfig::default(), repo.clone(), source.clone())
            .with_health(health.clone())
            .with_clock(clock)
            .with_poll_clock(Arc::new(noon));
        let (mut backoff, every) = (Backoff::default(), Duration::from_secs(30));
        let start = *now.lock().unwrap();

        watcher.poll_and_report(&mut backoff, every).await;
        assert_eq!(mail_line(&health).state, Health::Ok, "{:?}", mail_line(&health));

        *now.lock().unwrap() = start + chrono::Duration::minutes(14);
        watcher.poll_and_report(&mut backoff, every).await;
        assert_eq!(mail_line(&health).state, Health::Ok, "a 14-minute hold is not shown: {:?}", mail_line(&health));

        *now.lock().unwrap() = start + chrono::Duration::minutes(16);
        watcher.poll_and_report(&mut backoff, every).await;
        let line = mail_line(&health);
        assert_eq!(line.state, Health::Degraded, "{line:?}");
        assert_eq!(
            line.detail.as_deref(),
            Some("1 mail(s) could not be fetched from the mailbox for 16 min; they are tried again by themselves")
        );

        source.down.store(false, std::sync::atomic::Ordering::SeqCst);
        *now.lock().unwrap() = start + chrono::Duration::minutes(30);
        watcher.poll_and_report(&mut backoff, every).await;
        assert!(repo.get_processed_mail("<held-1@news.example>").unwrap().is_some(), "the mail was read");
        watcher.poll_and_report(&mut backoff, every).await;
        assert_eq!(mail_line(&health).state, Health::Ok, "{:?}", mail_line(&health));
    }

    fn hold(watcher: &EmailWatcher, lane: Lane, id: &str, since: DateTime<Utc>) {
        watcher.temporary_fetches().insert((lane, id.into()), Paced { first: since, tries: 3, next_try: since });
    }

    #[tokio::test]
    async fn a_secret_about_to_expire_outranks_a_held_mail() {
        let dir = tempfile::tempdir().unwrap();
        let repo = Repository::new(dir.path().join("omni.db")).unwrap();
        let health = HealthState::new();
        let source = Arc::new(ScriptedSource { fail: std::sync::atomic::AtomicBool::new(false) });
        let soon = chrono::Local::now().date_naive() + chrono::Duration::days(20);
        let live = LiveMail::new(MailSettings { source, secret_expires: Some(soon) });
        let (now, clock) = hand_clock();
        let watcher = EmailWatcher::with_source(AppConfig::default(), repo, named("unused"))
            .with_live_mail(live)
            .with_health(health.clone())
            .with_clock(clock);
        let t = *now.lock().unwrap();
        hold(&watcher, Lane::Listing, "id1", t - chrono::Duration::minutes(40));
        assert!(watcher.held_mail_check().is_some(), "both apply");

        watcher.poll_and_report(&mut Backoff::default(), Duration::from_secs(30)).await;
        let line = mail_line(&health);
        let detail = line.detail.unwrap_or_default();
        assert!(detail.contains("client secret expires"), "{detail}");
        assert!(!detail.contains("could not be fetched"), "{detail}");
    }

    /// P18.19 (T3): a mail this process was retrying that is still too old by
    /// the floors it is not exempt from (here received 4 days ago, before the
    /// mark's 72 h window) is settled as too old, and leaves no attempts or
    /// pacing entry behind: the `mail` line does not stay amber for it.
    /// Negative control: without the two removals in the too-old branch of
    /// `handle`, `held_mail_check` still reports the mail.
    #[tokio::test]
    async fn a_mail_dropped_as_too_old_leaves_no_held_line() {
        let dir = tempfile::tempdir().unwrap();
        let repo = Repository::new(dir.path().join("omni.db")).unwrap();
        repo.set_mail_checkpoint("list:test", noon() - chrono::Duration::hours(1)).unwrap();
        let headers = vec![header(1, Some(chrono::Duration::days(4)))];
        let watcher = EmailWatcher::with_source(AppConfig::default(), repo, Arc::new(ListSource { headers }))
            .with_poll_clock(Arc::new(noon))
            .with_clock(Arc::new(noon));
        hold(&watcher, Lane::Listing, "id1", noon() - chrono::Duration::minutes(40));
        watcher.attempts().insert("id1".into(), Attempts { n: 1, first: noon() - chrono::Duration::minutes(40) });
        assert!(watcher.held_mail_check().is_some(), "the hold is shown");

        let r = watcher.poll_changed().await.unwrap();
        assert_eq!((r.too_old, r.fetched), (1, 0), "{r:?}");
        assert!(watcher.held_mail_check().is_none(), "a mail dropped as too old is still shown as held");
        assert!(watcher.attempts().is_empty());
        assert!(watcher.temporary_fetches().is_empty());
    }

    /// Lists one mail whatever the bounds asked (a source that filters by
    /// nothing); the listing fails while `listing_down`, the fetch times out
    /// while `fetch_down` (P18.19).
    struct Night {
        mail: InboundMail,
        listing_down: std::sync::atomic::AtomicBool,
        fetch_down: std::sync::atomic::AtomicBool,
    }

    #[async_trait::async_trait]
    impl MailSource for Night {
        fn describe(&self) -> String {
            "night".into()
        }
        fn checkpoint_key(&self) -> String {
            "night:test".into()
        }
        fn is_configured(&self) -> bool {
            true
        }
        async fn list_changed(&self, _: DateTime<Utc>, _: usize) -> Result<Vec<MailHeader>> {
            if self.listing_down.load(std::sync::atomic::Ordering::SeqCst) {
                anyhow::bail!("the listing failed");
            }
            Ok(vec![MailHeader {
                id: self.mail.id.clone(),
                internet_message_id: self.mail.internet_message_id.clone(),
                subject: self.mail.subject.clone(),
                from_address: self.mail.from_address.clone(),
                received_at: self.mail.received_at,
                modified_at: self.mail.received_at.unwrap(),
            }])
        }
        async fn fetch_mail(&self, _: &str) -> Result<InboundMail> {
            if self.fetch_down.load(std::sync::atomic::Ordering::SeqCst) {
                return Err(anyhow::Error::new(std::io::Error::new(std::io::ErrorKind::TimedOut, "the mailbox timed out")));
            }
            Ok(self.mail.clone())
        }
        async fn mark_processed(&self, _: &str, _: MailOutcome) -> Result<()> {
            Ok(())
        }
        async fn download_attachment(&self, _: &str, _: &str, _: &std::path::Path) -> Result<PathBuf> {
            anyhow::bail!("none")
        }
        async fn reply(&self, _: &str, _: &str, _: &str) -> Result<()> {
            Ok(())
        }
        async fn health(&self) -> crate::source::MailHealth {
            crate::source::MailHealth { ok: true, detail: "night".into() }
        }
    }

    /// P18.19 review A1: a mail of 23:35 whose fetch timed out at 23:36, then
    /// every listing from 23:51 to 09:00 failed (so no fetch ran and the retry
    /// limit was never checked). At 09:00, past the limit, it is not exempt from
    /// the today floor any more: counted too old, not read, nothing left held.
    /// Negative control: `within_retry_limit` always true reads it at 09:00.
    #[tokio::test]
    async fn a_retry_exempts_from_the_today_floor_only_within_the_retry_limit() {
        let dir = tempfile::tempdir().unwrap();
        let repo = Repository::new(dir.path().join("omni.db")).unwrap();
        let midnight = local_midnight(noon());
        repo.set_mail_checkpoint("night:test", midnight - chrono::Duration::hours(2)).unwrap();
        let source = Arc::new(Night {
            mail: InboundMail {
                id: "night-1".into(),
                internet_message_id: "<night-1@news.example>".into(),
                from_address: "stranger@elsewhere.example".into(),
                subject: "Πλάνα".into(),
                received_at: Some(midnight - chrono::Duration::minutes(25)),
                body_text: "Καλημέρα\n".into(),
                ..Default::default()
            },
            listing_down: std::sync::atomic::AtomicBool::new(false),
            fetch_down: std::sync::atomic::AtomicBool::new(true),
        });
        let (now, clock) = hand_clock();
        let mut config = AppConfig::default();
        config.llm.mode = omni_core::config::LlmMode::Off;
        config.retry.max_age_mins = 360;
        let watcher = EmailWatcher::with_source(config, repo.clone(), source.clone()).with_clock(clock.clone()).with_poll_clock(clock);
        let at = |t: DateTime<Utc>| *now.lock().unwrap() = t;

        at(midnight - chrono::Duration::minutes(24));
        assert_eq!(watcher.poll_changed().await.unwrap().retrying, 1);
        at(midnight - chrono::Duration::minutes(10));
        watcher.poll_changed().await.unwrap();
        source.listing_down.store(true, std::sync::atomic::Ordering::SeqCst);
        for minutes in (-9..=9 * 60).step_by(60) {
            at(midnight + chrono::Duration::minutes(minutes));
            assert!(watcher.poll_changed().await.is_err());
        }

        source.listing_down.store(false, std::sync::atomic::Ordering::SeqCst);
        source.fetch_down.store(false, std::sync::atomic::Ordering::SeqCst);
        at(midnight + chrono::Duration::hours(9));
        let r = watcher.poll_changed().await.unwrap();
        assert_eq!((r.too_old, r.fetched, r.processed), (1, 0, 0), "{r:?}");
        assert!(repo.get_processed_mail("<night-1@news.example>").unwrap().is_none(), "read 9 hours late");
        assert!(repo.get_all_jobs().unwrap().is_empty());
        assert!(watcher.attempts().is_empty() && watcher.temporary_fetches().is_empty());
        assert!(watcher.held_mail_check().is_none());
    }

    /// P18.19 review A2: a mail met as already handled leaves no retry entry
    /// behind, and an entry past the retry limit no longer keeps the listing wide.
    #[tokio::test]
    async fn a_settled_or_stale_retry_no_longer_counts() {
        let dir = tempfile::tempdir().unwrap();
        let repo = Repository::new(dir.path().join("omni.db")).unwrap();
        repo.set_mail_checkpoint("list:test", noon() - chrono::Duration::hours(1)).unwrap();
        repo.record_processed_mail(&ProcessedMail {
            internet_message_id: "<m1@news.example>".into(),
            outcome: "JOBS".into(),
            ..Default::default()
        })
        .unwrap();
        let headers = vec![header(1, Some(chrono::Duration::minutes(30)))];
        let watcher = EmailWatcher::with_source(AppConfig::default(), repo, Arc::new(ListSource { headers }))
            .with_poll_clock(Arc::new(noon))
            .with_clock(Arc::new(noon));
        hold(&watcher, Lane::Listing, "id1", noon() - chrono::Duration::minutes(20));
        watcher.attempts().insert("id1".into(), Attempts { n: 1, first: noon() - chrono::Duration::minutes(20) });
        assert!(watcher.retrying_any());
        let r = watcher.poll_changed().await.unwrap();
        assert_eq!(r.already_seen, 1, "{r:?}");
        assert!(watcher.attempts().is_empty() && watcher.temporary_fetches().is_empty());
        assert!(!watcher.retrying_any());

        // Past the limit (2 h by default): kept for its own count, but no longer retrying.
        hold(&watcher, Lane::Listing, "id9", noon() - chrono::Duration::hours(3));
        watcher.attempts().insert("id8".into(), Attempts { n: 1, first: noon() - chrono::Duration::hours(3) });
        assert!(!watcher.retrying_any() && !watcher.retrying("id9") && !watcher.retrying("id8"));
        hold(&watcher, Lane::Listing, "id7", noon() - chrono::Duration::minutes(5));
        assert!(watcher.retrying_any() && watcher.retrying("id7"));
    }

    #[test]
    fn only_the_mails_held_past_the_threshold_are_counted() {
        let dir = tempfile::tempdir().unwrap();
        let repo = Repository::new(dir.path().join("omni.db")).unwrap();
        let (now, clock) = hand_clock();
        let watcher = EmailWatcher::with_source(AppConfig::default(), repo, named("unused")).with_clock(clock);
        let t = *now.lock().unwrap();
        assert!(watcher.held_mail_check().is_none(), "nothing held");
        hold(&watcher, Lane::Listing, "id1", t - chrono::Duration::minutes(2));
        assert!(watcher.held_mail_check().is_none(), "a 2-minute hold is not shown");
        hold(&watcher, Lane::Reread, "id2", t - chrono::Duration::minutes(20));
        let check = watcher.held_mail_check().unwrap();
        assert_eq!(check.state, Health::Degraded);
        assert_eq!(
            check.detail.as_deref(),
            Some("1 mail(s) could not be fetched from the mailbox for 20 min; they are tried again by themselves")
        );
    }
}