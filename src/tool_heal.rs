//! yt-dlp heals itself without waiting for 03:00 (plan P18.5).
//!
//! * **A missing yt-dlp** ([`restore_missing_ytdl`]): at start-up, and after a
//!   job when the live build is gone, under the swap lock: the previous build
//!   (`yt-dlp.prev`) when it still starts, else the latest release through the
//!   nightly task's own verified path. Never when `config.json` names a
//!   `ytdl_path`. A job's trigger is debounced to once per [`HEAL_DEBOUNCE`].
//! * **A failed update** ([`after_ytdl_run`]): the run of failed runs is
//!   counted for the `maintenance` line (red from two), and a run that failed
//!   only on the download is tried again 2 h later, at most
//!   [`DOWNLOAD_RETRIES`] times in a row, before the nightly schedule.

use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::Result;
use chrono::{DateTime, Utc};
use omni_core::dependencies::DependencyManager;
use omni_core::repository::Repository;
use omni_core::scheduler::TaskOutcome;
use omni_core::update_gate::UpdateGate;
use tokio::sync::mpsc;
use tracing::{error, info, warn};

use crate::early_update::{UpdateFailure, UpdateRun};

/// A job finding yt-dlp missing asks for a repair at most this often.
pub(crate) const HEAL_DEBOUNCE: Duration = Duration::from_secs(10 * 60);

/// A failed download of the yt-dlp update is tried again this much later.
pub(crate) const RETRY_AFTER: chrono::Duration = chrono::Duration::hours(2);

/// ... at most this many times in a row, then the nightly schedule.
pub(crate) const DOWNLOAD_RETRIES: u32 = 3;

pub(crate) type BoxFut<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// The builds a repair looks at. The daemon's is `bin\` ([`BinYtdl`]); tests fake it.
pub(crate) trait YtdlStore: Send + Sync {
    /// The live yt-dlp is a file.
    fn live_present(&self) -> bool;
    /// The previous build (`yt-dlp.prev`) is there and its `--version` answers.
    fn previous_starts(&self) -> BoxFut<'_, bool>;
    /// Put the previous build live.
    fn restore_previous(&self) -> Result<()>;
    /// Download, verify, prove and put live the latest release; its hash's first 16 characters.
    fn install_latest(&self) -> BoxFut<'_, Result<String>>;
}

/// [`YtdlStore`] over `bin\`.
pub(crate) struct BinYtdl {
    pub(crate) dep: DependencyManager,
    pub(crate) channel: String,
}

impl YtdlStore for BinYtdl {
    fn live_present(&self) -> bool {
        self.dep.ytdl_live().is_file()
    }

    fn previous_starts(&self) -> BoxFut<'_, bool> {
        Box::pin(async move { self.dep.ytdl_previous_version().await.is_some() })
    }

    fn restore_previous(&self) -> Result<()> {
        self.dep.rollback_ytdl().map(|_| ())
    }

    fn install_latest(&self) -> BoxFut<'_, Result<String>> {
        Box::pin(async move {
            // The nightly task's path: SHA2-256SUMS, unpack, `--version` (G3).
            let staged = self.dep.stage_ytdl(&self.channel).await?;
            if let Err(e) = self.dep.apply_staged_ytdl() {
                self.dep.discard_staged_ytdl();
                return Err(e);
            }
            Ok(staged.sha256[..16].to_string())
        })
    }
}

/// What [`restore_missing_ytdl`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Restored {
    /// A yt-dlp is live (or `config.json` names one): nothing to do.
    Present,
    /// The previous build is live again.
    Previous,
    /// The latest release was installed (its hash's first 16 characters).
    Installed(String),
    /// Nothing could be put in place; why.
    Failed(String),
}

/// Put a yt-dlp back when the live one is not a file (P18.5 G1). `overridden`:
/// `config.json` names a `ytdl_path`, and `bin\` is not ours to repair. `auto`
/// (`ytdl_auto_update_nightly`) off: only the previous build, nothing downloaded.
/// Under the swap lock, so no update, rollback or install moves folders
/// meanwhile; the live build is looked at again once the lock is held (an update
/// between its two renames looks like a missing build from outside it).
pub(crate) async fn restore_missing_ytdl(store: &dyn YtdlStore, gate: &UpdateGate, repo: &Repository, auto: bool, overridden: bool) -> Restored {
    if overridden || store.live_present() {
        return Restored::Present;
    }
    let _swap = gate.lock_swaps().await;
    if store.live_present() {
        return Restored::Present;
    }
    if store.previous_starts().await {
        match store.restore_previous() {
            Ok(()) => {
                let msg = "yt-dlp was missing from bin\\; the previous build was put back";
                warn!("{msg}");
                let _ = repo.log_audit("WARN", "TOOLS", msg);
                return Restored::Previous;
            }
            Err(e) => warn!("yt-dlp is missing and the previous build could not be put back: {e:#}"),
        }
    }
    if !auto {
        let msg = "yt-dlp is missing from bin\\ and no previous build starts; automatic updates are off, so nothing was downloaded. Install it from Administration → Download engine";
        error!("{msg}");
        let _ = repo.log_audit("ERROR", "TOOLS", msg);
        return Restored::Failed(msg.to_string());
    }
    match store.install_latest().await {
        Ok(sha16) => {
            let msg = format!("yt-dlp was missing from bin\\; the latest release (sha256 {sha16}) was downloaded, verified and installed");
            info!("{msg}");
            let _ = repo.log_audit("WARN", "TOOLS", &msg);
            Restored::Installed(sha16)
        }
        Err(e) => {
            let msg = format!("yt-dlp is missing from bin\\ and could not be installed: {e:#}");
            error!("{msg}");
            let _ = repo.log_audit("ERROR", "TOOLS", &msg);
            Restored::Failed(msg)
        }
    }
}

/// The repair of a missing yt-dlp, asked for at start-up and by the jobs.
pub(crate) struct YtdlHealer {
    bin_dir: PathBuf,
    /// When the last repair was asked for; `None` before the first.
    last: Mutex<Option<Instant>>,
    requests: mpsc::Sender<()>,
}

impl YtdlHealer {
    /// The healer and the repair task's end of its request channel.
    pub(crate) fn new(bin_dir: PathBuf) -> (Arc<Self>, mpsc::Receiver<()>) {
        // One slot: a second request while one waits is the same request.
        let (tx, rx) = mpsc::channel(1);
        (Arc::new(Self { bin_dir, last: Mutex::new(None), requests: tx }), rx)
    }

    /// The start-up repair: counts as an attempt for the debounce.
    pub(crate) async fn at_start(&self, store: &dyn YtdlStore, gate: &UpdateGate, repo: &Repository, auto: bool) -> Restored {
        *self.last.lock().unwrap_or_else(|p| p.into_inner()) = Some(Instant::now());
        restore_missing_ytdl(store, gate, repo, auto, false).await
    }

    /// After a job: when the live yt-dlp of `bin\` is missing, ask for a repair,
    /// at most once per [`HEAL_DEBOUNCE`]. True when one was asked for.
    pub(crate) fn after_job(&self) -> bool {
        if omni_core::dependencies::ytdl_exe_in(&self.bin_dir).is_file() {
            return false;
        }
        self.nudge(Instant::now())
    }

    /// Ask for a repair at `now`, unless one was asked for less than [`HEAL_DEBOUNCE`] before.
    pub(crate) fn nudge(&self, now: Instant) -> bool {
        let mut last = self.last.lock().unwrap_or_else(|p| p.into_inner());
        if last.is_some_and(|t| now.saturating_duration_since(t) < HEAL_DEBOUNCE) {
            return false;
        }
        *last = Some(now);
        match self.requests.try_send(()) {
            Ok(()) => {
                warn!("A job found yt-dlp missing from bin\\; repairing it now");
                true
            }
            Err(_) => false,
        }
    }
}

/// After a run of the yt-dlp update (nightly or early): count it toward the
/// `maintenance` line's run of failures in `bin_dir` (a rolled-back build is
/// not counted, the old one still works), and when it failed only on the
/// download, move `ytdl_update`'s next run to `now` + [`RETRY_AFTER`] (never
/// later than it already is), the first [`DOWNLOAD_RETRIES`] failures in a
/// row. Returns the retry time it set.
pub(crate) fn after_ytdl_run(repo: &Repository, bin_dir: &Path, run: &UpdateRun, now: DateTime<Utc>) -> Option<DateTime<Utc>> {
    let failed = match (run.outcome, run.failure) {
        (TaskOutcome::Failed, Some(UpdateFailure::RolledBack)) => None,
        (TaskOutcome::Failed, _) => Some(true),
        (TaskOutcome::Ok, _) => Some(false),
        (TaskOutcome::Skipped, _) => None,
    };
    let streak = omni_core::maintenance::note_ytdl_run(bin_dir, failed);
    if run.failure != Some(UpdateFailure::Download) || streak == 0 || streak > DOWNLOAD_RETRIES {
        return None;
    }
    let at = now + RETRY_AFTER;
    let task = omni_core::maintenance::YTDL_TASK;
    let next = repo
        .list_scheduled_tasks(&omni_core::scheduler::default_tasks())
        .ok()
        .and_then(|tasks| tasks.into_iter().find(|t| t.name == task))
        .and_then(|t| t.next_run);
    if next.is_some_and(|n| n <= at) {
        return None;
    }
    match repo.set_task_next_run(task, at) {
        Ok(true) => {
            let msg = format!("yt-dlp update: the download failed; tried again in 2 h (attempt {streak} of {DOWNLOAD_RETRIES})");
            info!("{msg}");
            let _ = repo.log_audit("INFO", "SYSTEM", &msg);
            Some(at)
        }
        Ok(false) => None,
        Err(e) => {
            warn!("yt-dlp update: the retry could not be scheduled: {e:#}");
            None
        }
    }
}

#[cfg(test)]
#[path = "tool_heal_tests.rs"]
mod tests;
