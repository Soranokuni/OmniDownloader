//! The Email tab's entries, built once and shared (P17.32).
//!
//! Every desk polls `/api/mails` every few seconds and every tab polls
//! `/api/mails/settled`; each call used to read the whole mail window and
//! build every entry again. Here one build serves every caller for at most
//! [`FRESH`]. The entries are the same for every caller (the routes require
//! the MCR role and filter nothing by user), so one shared build leaks nothing.
//!
//! A short time limit covers every writer (worker, watcher, reaper, retention)
//! without a list of them; the desk's own mail actions call [`InboxCache::invalidate`]
//! so the next read shows them at once.

use omni_core::repository::Repository;
use omni_email::inbox::Entry;
use omni_email::parser::ParserConfig;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// How long one build is served.
pub const FRESH: Duration = Duration::from_secs(3);

struct Built {
    at: Instant,
    window_days: i64,
    entries: Arc<Vec<Entry>>,
}

#[derive(Clone)]
pub struct InboxCache {
    /// Held across a build, so a second caller waits for it instead of building again.
    inner: Arc<tokio::sync::Mutex<Option<Built>>>,
    /// Set by [`Self::invalidate`]; the next [`Self::get`] builds again.
    dirty: Arc<AtomicBool>,
    fresh: Duration,
    builds: Arc<AtomicU64>,
}

impl Default for InboxCache {
    fn default() -> Self {
        Self::new()
    }
}

impl InboxCache {
    pub fn new() -> Self {
        Self {
            inner: Arc::new(tokio::sync::Mutex::new(None)),
            dirty: Arc::new(AtomicBool::new(false)),
            fresh: FRESH,
            builds: Arc::new(AtomicU64::new(0)),
        }
    }

    /// Another limit (tests).
    pub fn with_fresh(mut self, fresh: Duration) -> Self {
        self.fresh = fresh;
        self
    }

    /// How many builds ran (tests).
    pub fn builds(&self) -> u64 {
        self.builds.load(Ordering::SeqCst)
    }

    /// The desk changed something the list shows: the next read builds again.
    /// A flag, not the slot, so it also holds against a build in progress
    /// (that build may have read the database before the change).
    pub fn invalidate(&self) {
        self.dirty.store(true, Ordering::SeqCst);
    }

    /// The entries received in the last `window_days` days, newest first:
    /// the shared build while it is fresh, otherwise a new one, read off the
    /// async threads. `parser`: the parser's settings at this request; a new
    /// build uses them, so a settings change shows within [`FRESH`] (P19.2).
    pub async fn get(&self, repo: &Repository, window_days: i64, parser: &ParserConfig) -> anyhow::Result<Arc<Vec<Entry>>> {
        let mut slot = self.inner.lock().await;
        // Read and cleared under the lock: an invalidate after this point marks
        // the build below as possibly stale, and the next caller builds again.
        let dirty = self.dirty.swap(false, Ordering::SeqCst);
        if let Some(b) = slot.as_ref() {
            if !dirty && b.window_days == window_days && b.at.elapsed() < self.fresh {
                return Ok(b.entries.clone());
            }
        }
        // A failed build leaves nothing behind to be served.
        *slot = None;
        let repo = repo.clone();
        let parser = parser.clone();
        let entries = tokio::task::spawn_blocking(move || build(&repo, window_days, &parser))
            .await
            .map_err(|e| anyhow::anyhow!("the mail list build stopped: {e}"))??;
        let entries = Arc::new(entries);
        self.builds.fetch_add(1, Ordering::SeqCst);
        *slot = Some(Built { at: Instant::now(), window_days, entries: entries.clone() });
        Ok(entries)
    }
}

/// The entries of a wider build received at or after `since`, in order: the
/// list a build from `since` itself would give. An entry with no time is
/// outside (the SQL never returns one).
pub fn received_since(all: &[Entry], since: chrono::DateTime<chrono::Utc>) -> Vec<Entry> {
    all.iter().filter(|e| e.at.is_some_and(|at| at >= since)).cloned().collect()
}

/// Read the window and build its entries (blocking).
fn build(repo: &Repository, window_days: i64, parser: &ParserConfig) -> anyhow::Result<Vec<Entry>> {
    let since = chrono::Utc::now() - chrono::Duration::days(window_days);
    let mails = repo.inbox_mail_rows(since)?;
    let extra = omni_email::inbox::referenced_job_ids(&mails);
    // A day of slack for jobs: a mail's received time is the server's clock.
    let jobs = repo.inbox_job_rows(since - chrono::Duration::days(1), &extra)?;
    // What the desk advises for each mail (P22.1).
    let ctx = crate::mail_advice::advice_context(repo, window_days)?;
    Ok(omni_email::inbox::entries_advised(mails, jobs, since, parser, &ctx))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn repo() -> (tempfile::TempDir, Repository) {
        let dir = tempfile::TempDir::new().unwrap();
        let repo = Repository::new(dir.path().join("omni.db")).unwrap();
        (dir, repo)
    }

    fn manual_job(repo: &Repository, n: u32) {
        let new = omni_core::models::NewJob::new(format!("https://example.gr/c{n}"), format!("{n}_ANNA_CACHE"), "ANNA");
        repo.enqueue(&new, 24).unwrap();
    }

    #[tokio::test]
    async fn an_invalidate_during_a_build_makes_the_next_read_build_again() {
        let (_dir, repo) = repo();
        let cache = InboxCache::new().with_fresh(Duration::from_secs(60));
        let cfg = ParserConfig::default();
        assert_eq!(cache.get(&repo, 30, &cfg).await.unwrap().len(), 0);
        // The desk's write lands and invalidates while the lock is held (a build in progress).
        let guard = cache.inner.lock().await;
        manual_job(&repo, 1);
        cache.invalidate();
        drop(guard);
        assert_eq!(cache.get(&repo, 30, &cfg).await.unwrap().len(), 1, "the invalidate was lost");
        assert_eq!(cache.builds(), 2);
        // And then it is served again.
        cache.get(&repo, 30, &cfg).await.unwrap();
        assert_eq!(cache.builds(), 2);
    }

    /// An entry received exactly at the start of the window is in it, as it is
    /// in a build from that time (`>=` in the SQL and in `inbox::entries`).
    #[test]
    fn an_entry_at_the_window_edge_is_kept() {
        let now = chrono::Utc::now();
        let since = now - chrono::Duration::days(30);
        let row = |key: &str, at| omni_core::models::InboxMailRow {
            internet_message_id: key.into(),
            received_at: Some(at),
            outcome: "NO_LINKS".into(),
            jobs_json: "[]".into(),
            ..Default::default()
        };
        let all = omni_email::inbox::entries(
            vec![
                row("<inside@example.gr>", now),
                row("<edge@example.gr>", since),
                row("<before@example.gr>", since - chrono::Duration::milliseconds(1)),
            ],
            vec![],
            since - chrono::Duration::days(1),
            &ParserConfig::default(),
        );
        let keys: Vec<String> = received_since(&all, since).into_iter().map(|e| e.key).collect();
        assert_eq!(keys, ["<inside@example.gr>", "<edge@example.gr>"]);
    }

    #[tokio::test]
    async fn another_window_builds_again() {
        let (_dir, repo) = repo();
        let cache = InboxCache::new().with_fresh(Duration::from_secs(60));
        cache.get(&repo, 30, &ParserConfig::default()).await.unwrap();
        cache.get(&repo, 2, &ParserConfig::default()).await.unwrap();
        assert_eq!(cache.builds(), 2);
    }

    /// P19.2: the parser's settings are the request's, used by the next build;
    /// a fresh build is served as it is (for at most [`FRESH`]), then rebuilt
    /// with the settings of that time. Nothing keeps the first settings for ever.
    #[tokio::test]
    async fn a_parser_settings_change_shows_at_the_next_build() {
        let (_dir, repo) = repo();
        repo.record_processed_mail(&omni_core::models::ProcessedMail {
            internet_message_id: "<front@example.gr>".into(),
            outcome: "NO_LINKS".into(),
            jobs_json: "[]".into(),
            received_at: Some(chrono::Utc::now()),
            parse_json: Some(
                serde_json::json!({ "journalist": "MCR", "how": "unresolved", "outcome": "NO_LINKS",
                                    "ignored_urls": ["https://www.portal-cache.example/"], "unread_offers": 0 })
                .to_string(),
            ),
            ..Default::default()
        })
        .unwrap();
        let fresh = Duration::from_millis(300);
        let cache = InboxCache::new().with_fresh(fresh);
        let plain = ParserConfig::default();
        let mut known = ParserConfig::default();
        known.tier2_domains.push("portal-cache.example".into());
        let counts = |e: &Entry| (e.open_links, e.other_links);
        // An unknown site's front page: offered, but unlikely.
        assert_eq!(counts(&cache.get(&repo, 30, &plain).await.unwrap()[0]), (0, 1));
        // Within the limit the shared build is served whatever the settings.
        assert_eq!(counts(&cache.get(&repo, 30, &known).await.unwrap()[0]), (0, 1));
        tokio::time::sleep(fresh + Duration::from_millis(100)).await;
        assert_eq!(counts(&cache.get(&repo, 30, &known).await.unwrap()[0]), (1, 0), "the old settings outlived the limit");
    }
}
