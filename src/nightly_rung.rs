//! A link yt-dlp could not read gets one more try with yt-dlp's nightly build
//! (plan P18.8): extractor fixes reach the nightly builds days before a
//! release. Only after the retry policy has given up on the job and before the
//! page assessment and the repair ladder; only on the yt-dlp attempt at the
//! job's own link (never a sniffed stream); once per job, which the job's
//! history records (it survives a restart and a retry).
//!
//! The nightly build lives in `bin\yt-dlp.nightly\`, apart from the live,
//! staged and previous builds: it is never the live build, never swapped and
//! never on the update's rejected list. It is downloaded only when a job asks
//! for it, at most once per [`RESTAGE_AFTER`] (a marker file in `bin\` keeps
//! the time across restarts), and never while a job runs it. The self-check
//! and every other job keep the live build.

use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use anyhow::Result;
use chrono::{DateTime, Utc};
use omni_broadcast::errors::ErrorCode;
use omni_broadcast::pipeline::RunOutcome;
use omni_core::dependencies::DependencyManager;
use omni_core::models::{Job, JobStage};
use omni_core::repository::Repository;
use tokio::sync::{RwLock, RwLockReadGuard};
use tracing::{info, warn};

use crate::tool_heal::BoxFut;

/// A nightly build is downloaded again at most this often.
pub(crate) const RESTAGE_AFTER: chrono::Duration = chrono::Duration::hours(6);

/// In `bin\`: when the nightly build was last downloaded (or tried).
pub(crate) const STAGED_AT_MARKER: &str = "yt-dlp.nightly.staged-at";

/// The job's history line that says its one try was taken.
pub(crate) const TRIED_EVENT: &str = "yt-dlp could not read this link; trying yt-dlp's nightly build once";

/// What yt-dlp's attempt at the job's own link ran and how it failed.
#[derive(Clone)]
pub(crate) struct OwnAttempt {
    /// The job as it was downloaded (its link may be the page scan's pick).
    pub(crate) job: Job,
    pub(crate) referer: Option<String>,
    pub(crate) code: ErrorCode,
    /// A PIPELINE_FAILED that is yt-dlp's extractor's own error.
    pub(crate) extractor: bool,
}

impl OwnAttempt {
    /// The failed download of `ran` (`None`: nothing was downloaded, the
    /// failure was the worker's own verdict on the page scan).
    pub(crate) fn of(ran: Option<Job>, referer: Option<String>, result: &Result<RunOutcome>) -> Option<Self> {
        let (Some(job), Err(e)) = (ran, result) else { return None };
        Some(Self { job, referer, code: crate::worker::classify_pipeline_error(e), extractor: extractor_failure(e) })
    }
}

/// A code that says yt-dlp could not read the link: NO_STREAM_FOUND,
/// UNSUPPORTED_URL, VIDEO_UNRESOLVED, and PIPELINE_FAILED from the extractor.
/// Never HTTP_403, GEO_BLOCKED, SOURCE_TOO_LONG, RATE_LIMITED or any other.
fn reads_badly(code: ErrorCode, extractor: bool) -> bool {
    matches!(code, ErrorCode::NoStreamFound | ErrorCode::UnsupportedUrl | ErrorCode::VideoUnresolved)
        || (code == ErrorCode::PipelineFailed && extractor)
}

/// Whether the job ending with `code` after `own` gets the nightly build's try:
/// yt-dlp's own failure and the job's end both say the link could not be read.
pub(crate) fn eligible(code: ErrorCode, own: &OwnAttempt) -> bool {
    reads_badly(own.code, own.extractor)
        && matches!(code, ErrorCode::NoStreamFound | ErrorCode::UnsupportedUrl | ErrorCode::VideoUnresolved | ErrorCode::PipelineFailed)
}

/// yt-dlp's own `ERROR: [extractor] …` line, classified as PIPELINE_FAILED.
pub(crate) fn extractor_failure(e: &anyhow::Error) -> bool {
    e.chain()
        .find_map(|c| c.downcast_ref::<omni_broadcast::downloader::DownloadError>())
        .is_some_and(|d| d.code == ErrorCode::PipelineFailed && d.message.trim_start().starts_with("ERROR: ["))
}

/// Whether job `job_id` already had its try (its history says so). Unreadable: yes.
pub(crate) fn already_tried(repo: &Repository, job_id: i64) -> bool {
    match repo.get_job_events(job_id, 100_000) {
        Ok(events) => events.iter().any(|e| e.message == TRIED_EVENT),
        Err(e) => {
            warn!("Job #{job_id}: its history could not be read; no nightly yt-dlp try: {e:#}");
            true
        }
    }
}

/// The nightly build's folder. The daemon's is `bin\` ([`BinNightly`]); tests fake it.
pub(crate) trait NightlyStore: Send + Sync {
    /// The `bin\` that holds [`STAGED_AT_MARKER`].
    fn bin_dir(&self) -> &Path;
    /// The nightly build's yt-dlp, when one is there.
    fn exe(&self) -> Option<PathBuf>;
    /// Download, verify and prove the latest nightly build; its yt-dlp.
    fn stage(&self) -> BoxFut<'_, Result<PathBuf>>;
}

/// [`NightlyStore`] over `bin\`.
pub(crate) struct BinNightly {
    bin: PathBuf,
    dep: DependencyManager,
}

impl BinNightly {
    pub(crate) fn new(bin: &Path) -> Self {
        Self { bin: bin.to_path_buf(), dep: DependencyManager::new(bin) }
    }
}

impl NightlyStore for BinNightly {
    fn bin_dir(&self) -> &Path {
        &self.bin
    }

    fn exe(&self) -> Option<PathBuf> {
        self.dep.ytdl_nightly()
    }

    fn stage(&self) -> BoxFut<'_, Result<PathBuf>> {
        Box::pin(self.dep.stage_ytdl_nightly())
    }
}

/// Runs of the nightly build hold it for reading; a download replaces it only
/// while none runs.
pub(crate) struct Rung {
    lock: RwLock<()>,
}

impl Rung {
    pub(crate) fn new() -> Self {
        Self { lock: RwLock::new(()) }
    }
}

/// The daemon's one [`Rung`].
pub(crate) fn rung() -> &'static Rung {
    static RUNG: OnceLock<Rung> = OnceLock::new();
    RUNG.get_or_init(Rung::new)
}

fn staged_at(bin: &Path) -> Option<DateTime<Utc>> {
    omni_core::timestamps::parse(std::fs::read_to_string(bin.join(STAGED_AT_MARKER)).ok()?.trim())
}

/// What to do for a job asking for the nightly build.
#[derive(Debug, PartialEq, Eq)]
enum Plan {
    Use(PathBuf),
    Stage,
    /// Tried less than [`RESTAGE_AFTER`] ago and nothing is there.
    Skip,
}

/// A download less than [`RESTAGE_AFTER`] ago (not in the future: a clock set
/// back does not hold it off) is not repeated: its build, if any, is used.
fn plan(last: Option<DateTime<Utc>>, exe: Option<PathBuf>, now: DateTime<Utc>) -> Plan {
    match last {
        Some(at) if at <= now && now - at < RESTAGE_AFTER => exe.map_or(Plan::Skip, Plan::Use),
        _ => Plan::Stage,
    }
}

/// The nightly build to run, held for reading until the guard drops: the one
/// there, or a new download when the last is [`RESTAGE_AFTER`] old and no
/// job runs it. `None`: none can be had now.
async fn nightly_exe<'r>(rung: &'r Rung, store: &dyn NightlyStore, now: DateTime<Utc>) -> Option<(PathBuf, RwLockReadGuard<'r, ()>)> {
    let bin = store.bin_dir();
    if plan(staged_at(bin), store.exe(), now) == Plan::Stage {
        // Another job runs it or downloads it: that build is used.
        if let Ok(write) = rung.lock.try_write() {
            // Looked at again under the lock: another job may just have downloaded it.
            if plan(staged_at(bin), store.exe(), now) == Plan::Stage {
                let marker = bin.join(STAGED_AT_MARKER);
                if let Err(e) = std::fs::write(&marker, omni_core::timestamps::format(now)) {
                    warn!("Could not write {marker:?}: {e}");
                }
                match store.stage().await {
                    Ok(exe) => info!("yt-dlp's nightly build downloaded for a job's second try: {exe:?}"),
                    Err(e) => warn!("yt-dlp's nightly build could not be downloaded: {e:#}"),
                }
            }
            drop(write);
        }
    }
    let guard = rung.lock.read().await;
    store.exe().map(|exe| (exe, guard))
}

/// Job `job_id`'s one try with the nightly build: `rerun` is its download of
/// the same link with that yt-dlp. `None`: no try (taken before, or no
/// nightly build can be had); the job goes on as it would have. On success the
/// audit log names the platform (`url`'s).
pub(crate) async fn second_try<F, Fut>(
    repo: &Repository,
    rung: &Rung,
    store: &dyn NightlyStore,
    job_id: i64,
    url: &str,
    now: DateTime<Utc>,
    rerun: F,
) -> Option<Result<RunOutcome>>
where
    F: FnOnce(PathBuf) -> Fut,
    Fut: Future<Output = Result<RunOutcome>>,
{
    if already_tried(repo, job_id) {
        return None;
    }
    // Written first: a try cut short by a crash or a stop still counts.
    if let Err(e) = repo.record_event(job_id, "INFO", Some(JobStage::Download), TRIED_EVENT) {
        warn!("Job #{job_id}: no nightly yt-dlp try, its history could not be written: {e:#}");
        return None;
    }
    let Some((exe, _running)) = nightly_exe(rung, store, now).await else {
        let _ = repo.record_event(job_id, "INFO", Some(JobStage::Download), "yt-dlp's nightly build is not available now");
        return None;
    };
    info!("Job #{job_id}: trying yt-dlp's nightly build {exe:?}");
    let result = rerun(exe).await;
    match &result {
        Ok(_) => {
            let platform = omni_broadcast::pacing::platform_key(url)
                .map(str::to_string)
                .or_else(|| omni_core::urlnorm::registrable_domain(url))
                .unwrap_or_else(|| "an unknown site".into());
            let line = format!("Job #{job_id}: nightly yt-dlp used for {platform}");
            info!("{line}");
            let _ = repo.log_audit("INFO", "TOOLS", &line);
            let _ = repo.record_event(job_id, "INFO", Some(JobStage::Download), "yt-dlp's nightly build read the link");
        }
        Err(e) => {
            let _ = repo.record_event(
                job_id,
                "INFO",
                Some(JobStage::Download),
                &format!("yt-dlp's nightly build did not help: {}", crate::worker::readable_cause(e)),
            );
        }
    }
    Some(result)
}

#[cfg(test)]
#[path = "nightly_rung_tests.rs"]
mod tests;
