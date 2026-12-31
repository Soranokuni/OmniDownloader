//! The job runner: one leased job through the pipeline (`run_job`), the approved-delivery
//! path, the yt-dlp and browser fallbacks, the failed-page evidence, and the error
//! classification; the lease holder sets every terminal status here.

use anyhow::Result;
use std::collections::VecDeque;
use std::future::Future;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio_util::sync::CancellationToken;
use tracing::{error, info, warn};

use omni_broadcast::auto_decision::{self, Decision, HostStanding, PlayerEvidence, Why};
use omni_broadcast::errors::ErrorCode;
use omni_broadcast::pipeline::BroadcastEngine;
use omni_browser::evidence::{Evidence, EvidenceClass};
use omni_browser::sniffer::{log_addr, StreamSniffer, VendorOutcome, VendorStep};
use omni_core::config::RepairMode;
use omni_core::models::{JobStage, JobStatus};
use omni_core::repository::{DeliverySettled, Repository};
use omni_core::health::HealthState;
use omni_core::site_health::{SiteOutcome, SiteState};
// Shared with the panic hook and the background tasks (P17.3).
use omni_core::task_faults::panic_text;

use crate::{canary, egress, nightly_rung, repair, site_memory};
use wordpress_try::Taken;

// The article's videos by the site's public WordPress interface (P23.5).
#[path = "wordpress_try.rs"]
mod wordpress_try;

/// How long a stop waits for jobs that have reached the watchfolder step.
/// With the runtime's 20 s shutdown it stays inside the service's stop wait
/// hint (`omni_service` STOP_WAIT_HINT, 60 s) and inside the time Windows
/// waits at a restart or shutdown (`omni_service::PRESHUTDOWN_TIMEOUT`, P17.10).
pub(crate) const SHUTDOWN_DELIVERY_BUDGET: Duration = Duration::from_secs(25);

/// A running job at DELIVER or later: stopping it now costs a stale staging
/// file or a second delivery, so a stop waits for it.
fn is_delivering(status: JobStatus, stage: JobStage) -> bool {
    status == JobStatus::Running && matches!(stage, JobStage::Deliver | JobStage::Archive | JobStage::Done)
}

/// Wait until no busy job is delivering, up to `budget`; how many still are.
/// Re-checked every poll, so a job that reaches DELIVER meanwhile is waited for too.
pub(crate) async fn wait_for_deliveries(
    busy: &omni_core::busy::BusyJobs,
    status_of: impl Fn(i64) -> Option<(JobStatus, JobStage)>,
    budget: Duration,
) -> usize {
    let deadline = tokio::time::Instant::now() + budget;
    let mut announced = false;
    loop {
        let delivering = busy
            .ids()
            .into_iter()
            .filter(|id| status_of(*id).is_some_and(|(status, stage)| is_delivering(status, stage)))
            .count();
        if delivering == 0 || tokio::time::Instant::now() >= deadline {
            return delivering;
        }
        if !announced {
            info!("Waiting up to {} s for {delivering} job(s) delivering to the watchfolder", budget.as_secs());
            announced = true;
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
}

/// Lease renewal interval and lease length.
///
/// The lease outlives several missed heartbeats so a momentarily busy machine
/// does not lose a job mid-transcode, but is short enough that a crashed worker
/// is noticed within a couple of minutes rather than at the next restart.
pub(crate) const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(30);
pub(crate) const LEASE_SECS: i64 = 180;
pub(crate) const LEASE_REAP_INTERVAL: Duration = Duration::from_secs(60);

/// Whether this worker still holds the job. A failed check counts as lost:
/// better to stop than to queue or deliver for a job MCR may have cancelled.
pub(crate) fn still_ours(repo: &Repository, job_id: i64, owner: &str) -> bool {
    repo.owns_lease(job_id, owner).unwrap_or(false)
}

/// How long a job run's internal error keeps the `workers` health line amber.
const PANIC_WINDOW: Duration = Duration::from_secs(24 * 60 * 60);

/// A job that hit an internal error on its first attempt is tried once more after this.
const PANIC_RETRY_SECS: i64 = 30;

/// What the worker loop shares with every job run (P11.8).
#[derive(Clone)]
pub(crate) struct JobRunCtx {
    pub(crate) repo: Repository,
    pub(crate) engine: Arc<BroadcastEngine>,
    pub(crate) health: HealthState,
    /// How often a run renews its lease ([`HEARTBEAT_INTERVAL`]; shorter in tests).
    pub(crate) heartbeat_interval: Duration,
    /// When job runs hit an internal error, oldest first.
    panics: Arc<Mutex<VecDeque<Instant>>>,
    /// The heartbeat of each run, so a test can see it has stopped.
    #[cfg(test)]
    heartbeats: Arc<Mutex<Vec<tokio::task::AbortHandle>>>,
}

impl JobRunCtx {
    pub(crate) fn new(repo: Repository, engine: Arc<BroadcastEngine>, health: HealthState) -> Self {
        Self {
            repo,
            engine,
            health,
            heartbeat_interval: HEARTBEAT_INTERVAL,
            panics: Arc::new(Mutex::new(VecDeque::new())),
            #[cfg(test)]
            heartbeats: Arc::new(Mutex::new(Vec::new())),
        }
    }

    fn panics(&self) -> std::sync::MutexGuard<'_, VecDeque<Instant>> {
        self.panics.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Bring the `workers` line up to date: amber while a run hit an internal
    /// error in the last 24 h. Called on every lease, so it turns green again.
    pub(crate) fn refresh_health(&self) {
        let check = workers_check(&mut self.panics(), Instant::now());
        self.health.set_if_changed(omni_core::health::checks::WORKERS, check);
    }

    fn note_panic(&self) {
        self.panics().push_back(Instant::now());
        self.refresh_health();
    }
}

/// The `workers` line for the internal errors in `panics`, dropping those older than 24 h.
fn workers_check(panics: &mut VecDeque<Instant>, now: Instant) -> omni_core::health::Check {
    while panics.front().is_some_and(|t| now.saturating_duration_since(*t) >= PANIC_WINDOW) {
        panics.pop_front();
    }
    match panics.len() {
        0 => omni_core::health::Check::ok("running"),
        n => omni_core::health::Check::degraded(format!("{n} job(s) hit an internal error in the last 24 h")),
    }
}

/// What one leased job holds until its run is over, a panic included.
pub(crate) struct LeasedJob {
    pub(crate) job_id: i64,
    pub(crate) owner: String,
    pub(crate) busy: omni_core::busy::BusyGuard,
    pub(crate) gate_pass: omni_core::update_gate::GatePass,
    pub(crate) job_slot: tokio::sync::OwnedSemaphorePermit,
    pub(crate) download_slot: Option<tokio::sync::OwnedSemaphorePermit>,
}

/// Ends a run's hold on its job when dropped, whichever way the run ends:
/// fires the run's token, stops the lease heartbeat, and stops the job body
/// if the run itself is dropped (a daemon stop) while the body still runs.
struct LeaseKeeper {
    cancel: CancellationToken,
    heartbeat: tokio::task::JoinHandle<()>,
    body: Option<tokio::task::AbortHandle>,
}

impl Drop for LeaseKeeper {
    fn drop(&mut self) {
        self.cancel.cancel();
        self.heartbeat.abort();
        if let Some(body) = &self.body {
            body.abort();
        }
    }
}

/// Keep the lease alive while we work. If it stops succeeding we have lost the
/// job (an operator cancelled it, say) and must stop rather than deliver a file
/// for a job somebody else now owns. A lease that expired meanwhile (the computer
/// slept) is renewed like any other: this daemon's reaper leaves the job to its
/// run while the run is in `BusyJobs` (P25.8).
fn spawn_heartbeat(
    repo: Repository,
    job_id: i64,
    owner: String,
    cancel: CancellationToken,
    every: Duration,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(every);
        tick.tick().await; // fires immediately; skip it
        loop {
            tokio::select! {
                _ = cancel.cancelled() => break,
                _ = tick.tick() => {
                    match repo.heartbeat(job_id, &owner, LEASE_SECS) {
                        Ok(true) => {}
                        Ok(false) => {
                            warn!("Job #{job_id}: lease lost, abandoning work");
                            cancel.cancel();
                            break;
                        }
                        Err(e) => warn!("Job #{job_id}: heartbeat failed: {e:?}"),
                    }
                }
            }
        }
    })
}

/// Run one leased job's `body` (in the daemon, [`run_job`]) under its lease
/// heartbeat, and release everything the job holds when it ends (P11.8).
///
/// The body runs as its own task, so a panic in it is caught here: the
/// heartbeat stops, and a job still ours goes back to the queue once, then to
/// review, instead of staying RUNNING under a lease that never expires.
pub(crate) async fn run_leased_job<F, Fut>(ctx: &JobRunCtx, leased: LeasedJob, body: F)
where
    F: FnOnce(CancellationToken) -> Fut + Send,
    Fut: Future<Output = Result<()>> + Send + 'static,
{
    let LeasedJob { job_id, owner, busy, gate_pass, job_slot, download_slot } = leased;
    // Held for the whole job, including every error path: dropping it is what
    // tells a waiting updater the downloader is idle.
    let _gate_pass = gate_pass;
    // Until this run is done with the job, MCR cannot queue it again (a
    // cancelled job stops only at its next stage). Its token is the job run's:
    // MCR's cancel and a lost lease both fire it, and it kills the running
    // tool (plan P1.15).
    let cancel = busy.token();
    let _busy = busy;
    // Handed back on every exit, a panic in the body included.
    let _slot_guard = download_slot.map(|slot| {
        ctx.engine.hold_download_slot(job_id, &owner, slot);
        ctx.engine.download_slot_guard(job_id, &owner)
    });

    let mut keeper = LeaseKeeper {
        cancel: cancel.clone(),
        heartbeat: spawn_heartbeat(ctx.repo.clone(), job_id, owner.clone(), cancel.clone(), ctx.heartbeat_interval),
        body: None,
    };
    #[cfg(test)]
    ctx.heartbeats.lock().unwrap_or_else(|p| p.into_inner()).push(keeper.heartbeat.abort_handle());
    let task = tokio::spawn(body(cancel));
    keeper.body = Some(task.abort_handle());
    let joined = task.await;
    // The heartbeat stops before anything below releases the lease.
    drop(keeper);

    match joined {
        Ok(Ok(())) => {}
        Ok(Err(e)) => bookkeeping_failed(ctx, job_id, &owner, &e).await,
        Err(join) if join.is_panic() => after_panic(ctx, job_id, &owner, join.into_panic()).await,
        // Cancelled, which only a runtime shutdown does: the row is left RUNNING with
        // its delivery marker for start-up recovery to judge, as a crash would.
        Err(_) => info!("Job #{job_id}: the run was stopped before it finished; left to start-up recovery"),
    }

    drop(job_slot);
}

/// run_job handles its own failures; reaching here means the bookkeeping
/// itself failed (typically a database that timed out), so the job is
/// settled by the rules a panic follows ([`settle_after_internal_error`]):
/// one no longer ours is left as it is, one at DELIVER or later is completed
/// or sent to review to check Dalet and never requeued, any other is tried
/// once more after [`PANIC_RETRY_SECS`], then goes to review (P17.5). The
/// card and the event show the error's readable line ([`readable_cause`]),
/// as for any failed job. Not counted on the `workers` line, which
/// stays about panics.
async fn bookkeeping_failed(ctx: &JobRunCtx, job_id: i64, owner: &str, e: &anyhow::Error) {
    error!("Job #{job_id}: worker bookkeeping failed: {e:?}");
    // The card's own line: the root cause, one line, capped. The full chain is in the log above.
    let line = readable_cause(e);
    settle_after_internal_error(ctx, job_id, owner, &line, &line, &line).await;
}

/// The job's body panicked. One that is no longer ours (cancelled, reaped,
/// finished before the panic) is left as it is. One at DELIVER or later is
/// never requeued: the video may already be on air, so the rule start-up
/// recovery applies decides (completed, or review to check Dalet). Any other
/// is tried once more after [`PANIC_RETRY_SECS`], then goes to review. The
/// job's event is written only after its row was
/// ([`settle_after_internal_error`]).
async fn after_panic(ctx: &JobRunCtx, job_id: i64, owner: &str, payload: Box<dyn std::any::Any + Send>) {
    let text = panic_text(payload.as_ref());
    error!("Job #{job_id}: internal error while running the job: {text}");
    ctx.note_panic();
    settle_after_internal_error(
        ctx,
        job_id,
        owner,
        &text,
        "internal error (panic)",
        &format!("internal error (panic): {text}"),
    )
    .await;
}

/// Settle a run that ended in an internal error, a panic or an `Err`, under
/// the lease `owner` held: a row gone, or no longer RUNNING under `owner`,
/// gets nothing; a row at DELIVER or later, or one that cannot be read, is
/// settled by the delivery marker and the watchfolder (completed, or review
/// to check Dalet), never requeued; any other is requeued after
/// [`PANIC_RETRY_SECS`] with `requeue_message` on its first attempt while it is
/// younger than the engine's `retry_max_age`, or its video is approved (P25.7),
/// else sent to review with `review_message`. One ERROR event ending in `text`
/// follows, only after the row was written.
async fn settle_after_internal_error(
    ctx: &JobRunCtx,
    job_id: i64,
    owner: &str,
    text: &str,
    requeue_message: &str,
    review_message: &str,
) {
    let repo = &ctx.repo;
    // A row that cannot be read is treated as delivering: never a requeue on a guess.
    let (delivering, once_more) = match repo.get_job(job_id) {
        Ok(Some(j)) if j.lease_owner.as_deref() != Some(owner) || j.status != JobStatus::Running => {
            info!("Job #{job_id}: no longer ours after the internal error; nothing written");
            return;
        }
        Ok(Some(j)) => {
            // A video MCR approved has only to be delivered: no age limit, as for the reaper and
            // start-up. In review the held sweep would delete its file, so an unreadable row counts as one.
            let young = || retry_age(&j) < ctx.engine.retry_max_age() || !matches!(repo.approved_held(job_id), Ok(None));
            (is_delivering(j.status, j.stage), j.attempts <= 1 && young())
        }
        Ok(None) => return,
        Err(e) => {
            warn!("Job #{job_id}: the job could not be read after the internal error: {e:#}");
            (true, false)
        }
    };

    let event = if delivering {
        // Looks at the watchfolder, which may be a slow share: off the async threads.
        let settle = {
            let (repo, owner) = (repo.clone(), owner.to_string());
            tokio::task::spawn_blocking(move || repo.settle_after_delivery_panic(job_id, &owner)).await
        };
        match settle {
            Ok(Ok(DeliverySettled::Completed)) => {
                info!("Job #{job_id}: the video was already in the watchfolder; finished, not requeued");
                Some(format!("Internal error while running the job, after the video was delivered: {text}"))
            }
            Ok(Ok(DeliverySettled::Review)) => {
                warn!("Job #{job_id}: internal error while delivering; sent to review, not requeued");
                Some(format!("Internal error while running the job, during delivery: {text}"))
            }
            Ok(Ok(DeliverySettled::NotOurs)) => None,
            Ok(Err(e)) => {
                error!("Job #{job_id}: could not settle the delivery after the internal error: {e:#}");
                None
            }
            Err(e) => {
                error!("Job #{job_id}: could not settle the delivery after the internal error: {e}");
                None
            }
        }
    } else {
        let code = ErrorCode::PipelineFailed.as_str();
        let written = if once_more {
            repo.requeue_after(job_id, owner, chrono::Duration::seconds(PANIC_RETRY_SECS), code, requeue_message)
        } else {
            repo.finish(job_id, owner, JobStatus::RequiresReview, Some(code), Some(review_message), None)
        };
        match written {
            Ok(true) => Some(format!("Internal error while running the job: {text}")),
            Ok(false) => None,
            Err(e) => {
                error!("Job #{job_id}: could not release the job after the internal error: {e:#}");
                None
            }
        }
    };
    match event {
        Some(line) => {
            if let Err(e) = repo.record_event(job_id, "ERROR", None, &line) {
                warn!("Job #{job_id}: the internal error could not be recorded: {e:#}");
            }
        }
        None => info!("Job #{job_id}: no longer ours after the internal error; nothing written"),
    }
}

/// A repaired video a trusted recipe delivered without approval (P10.16a): the
/// pipeline has put it in the watchfolder; the worker holding the lease completes
/// the job with that file, as it does for any delivery (the row keeps the
/// `file_path` the delivery recorded).
fn finish_delivered(repo: &Repository, job_id: i64, owner: &str) -> Result<bool> {
    repo.finish(job_id, owner, JobStatus::Completed, None, None, None)
}

/// An informational line in the job's history. Best effort: a line that
/// cannot be written is a warning, never the run's failure (P17.5).
fn note_event(repo: &Repository, job_id: i64, level: &str, stage: Option<JobStage>, message: &str) {
    if let Err(e) = repo.record_event(job_id, level, stage, message) {
        warn!("Job #{job_id}: an event could not be recorded: {e:#}");
    }
}

/// The waiting job's `error_message` when the engine has no line for it (P11.2a).
const DELIVERY_WAIT_MESSAGE: &str = "Watchfolder not reachable; the finished video waits and will be delivered when it answers";

/// P11.2a: a run whose finished video now waits for the watchfolder (the
/// engine tagged DELIVERY_FAILED and the row has `delivery_wait` = 1) puts
/// the job back in the queue to wait: no attempt spent, never review, however
/// often it repeats. `true` when the run was such a one, whatever the requeue
/// could write (a job that is no longer ours gets nothing); `false` leaves the
/// failure to the normal rules. Called only after the engine returned, so the
/// next lease never shares the waiting file with this run. The delay grows
/// with the job's waits in a row (30 s, 60 s, 2 min, then 5 min), and the
/// `error_message` is the engine's line for the last wait.
pub(crate) fn wait_for_watchfolder(
    repo: &Repository,
    engine: &BroadcastEngine,
    job_id: i64,
    owner: &str,
    code: ErrorCode,
) -> Result<bool> {
    if code != ErrorCode::DeliveryFailed {
        return Ok(false);
    }
    let row = repo.get_job(job_id)?;
    let waits = row
        .as_ref()
        .is_some_and(|j| j.delivery_wait && j.status == JobStatus::Running && j.lease_owner.as_deref() == Some(owner));
    if !waits {
        return Ok(false);
    }
    let backoff = engine.wait_backoff(job_id);
    // No line of the engine's (a stop, or the first try after a restart): the row's own stays.
    let line = engine
        .wait_line(job_id)
        .or_else(|| row.and_then(|j| j.error_message))
        .unwrap_or_else(|| DELIVERY_WAIT_MESSAGE.to_string());
    if repo.requeue_waiting_delivery(job_id, owner, backoff, &line)? {
        info!("Job #{job_id}: the finished video waits for the watchfolder (next try in {} s)", backoff.num_seconds());
    } else {
        warn!("Job #{job_id}: no longer ours; its waiting video is left to whoever holds it");
    }
    Ok(true)
}

/// The age an automatic retry of `job` is judged by: since MCR last started it
/// afresh (`retry_from`), else since it was queued. An unreadable or legacy
/// timestamp is no reason to stop, so it reads as 0: the attempts still bound the job.
fn retry_age(job: &omni_core::models::Job) -> chrono::Duration {
    job.retry_from
        .or(job.created_at)
        .map_or_else(chrono::Duration::zero, |from| chrono::Utc::now() - from)
}

/// The retry policy for a run that failed with `code` (P11.3a), as every
/// failed run's lease holder applies it: `true` when the job goes back to the
/// queue for the code's next wait (whatever the requeue could write: a job
/// that is no longer ours gets nothing), `false` when it goes to review.
///
/// Bounded on every path: a retried code has at most four waits, each
/// spends the attempt its lease took, and a job older than the engine's
/// `retry_max_age` (from `retry_from`, or `created_at`) is not retried at
/// all. LOW_DISK included: a clip too big for the volume fails the same way
/// on every run, so it gets three waits like any other code; a disk that is
/// really full stops the worker loop from leasing instead.
pub(crate) fn retry_by_policy(
    repo: &Repository,
    engine: &BroadcastEngine,
    job_id: i64,
    owner: &str,
    code: ErrorCode,
    message: &str,
) -> Result<bool> {
    let row = repo.get_job(job_id)?;
    let attempts = row.as_ref().map(|j| j.attempts).unwrap_or(1);
    let age = row.as_ref().map_or_else(chrono::Duration::zero, retry_age);
    let (Some(delay), Some(max)) =
        (omni_broadcast::errors::retry_after(code, attempts, age, engine.retry_max_age()), code.retry_max_attempts())
    else {
        return Ok(false);
    };
    info!("Job #{job_id}: {code}, retrying in {} s (attempt {attempts}/{max})", delay.num_seconds());
    repo.requeue_retry(job_id, owner, delay, code.as_str(), message, max)?;
    Ok(true)
}

/// The history's hint for job `job_id` going to review with `code`, as the
/// desk's card shows it: a code whose own hint says a retry is under way
/// gets the exhausted text with the job's attempts instead (P11.3a), since
/// no retry follows, and a rate limit on a platform the site's cookie advice
/// after it ([`omni_broadcast::errors::stopped_hint_el`], the card's helper).
/// Every other code: [`omni_broadcast::errors::hint_for_job`] for `url`.
pub(crate) fn review_hint(repo: &Repository, job_id: i64, code: ErrorCode, url: &str) -> String {
    if code.uses_exhausted_hint() {
        let attempts = repo.get_job(job_id).ok().flatten().map_or(1, |j| j.attempts);
        return omni_broadcast::errors::stopped_hint_el(code, attempts, job_id, url, repo);
    }
    omni_broadcast::errors::hint_for_job(code, url, repo)
}

/// A waiting video the engine would not deliver on its own (P11.2a): its
/// earlier rename may have landed, or the watchfolder changed
/// (DELIVERY_UNCONFIRMED), or its file could not be read for too long
/// (PIPELINE_FAILED, P11.2b). The lease holder sends the job to review with
/// the engine's code, keeping its marker, wait and file. `true` when `e` is
/// such a case (whatever could be written).
fn review_if_needs_check(repo: &Repository, job_id: i64, owner: &str, e: &anyhow::Error) -> Result<bool> {
    let Some(check) = e.downcast_ref::<omni_broadcast::pipeline::DeliveryNeedsCheck>() else {
        return Ok(false);
    };
    if !repo.review_waiting_delivery(job_id, owner, check.code.as_str(), &check.message)? {
        warn!("Job #{job_id}: no longer ours; its delivery is left to whoever holds it");
    }
    Ok(true)
}

/// A job leased with `delivery_wait` = 1 (P11.2a): deliver the finished video
/// that waited for the watchfolder, and nothing else. The terminal status is
/// set here, by the worker holding the lease, as for every other job.
pub(crate) async fn run_waiting_delivery(
    repo: &Repository,
    engine: &Arc<BroadcastEngine>,
    owner: &str,
    job: &omni_core::models::Job,
    cancel: &CancellationToken,
    repair: &repair::RepairCtx,
) -> Result<()> {
    let job_id = job.id;
    let result = engine.deliver_ready(job, owner, Some(cancel.clone())).await;
    if lost_lease(&result) {
        warn!("Job #{job_id}: no longer ours; nothing more to do");
        return Ok(());
    }
    match result {
        Ok(omni_broadcast::pipeline::ReadyOutcome::Delivered) => {
            // A trusted recipe's video that waited: counted and told as delivered without approval, once.
            if finish_delivered(repo, job_id, owner)? {
                repair::after_waiting_delivery(repair, job_id);
            }
        }
        Ok(omni_broadcast::pipeline::ReadyOutcome::Rerun) => {
            // The workspace is gone already; the next lease is a normal one.
            if !repo.requeue_for_rerun(job_id, owner, "The parked video is missing or changed; running the job again")? {
                warn!("Job #{job_id}: no longer ours; not queued to run again");
            }
        }
        Err(e) => {
            if review_if_needs_check(repo, job_id, owner, &e)? {
                return Ok(());
            }
            let code = classify_pipeline_error(&e);
            if wait_for_watchfolder(repo, engine, job_id, owner, code)? {
                return Ok(());
            }
            // Not waiting any more: the next run starts the back-off afresh.
            engine.forget_waits(job_id);
            let message = readable_cause(&e);
            let diagnostic: String = diagnostic_chain(&e).chars().take(8192).collect();
            let _ = repo.record_event(job_id, "DEBUG", None, &diagnostic);
            // A full run next time: the requeue ends the wait.
            if !retry_by_policy(repo, engine, job_id, owner, code, &message)? {
                if still_ours(repo, job_id, owner) {
                    note_event(repo, job_id, "ERROR", None, &review_hint(repo, job_id, code, &job.url));
                }
                repo.finish(job_id, owner, JobStatus::RequiresReview, Some(code.as_str()), Some(&message), None)?;
            }
        }
    }
    Ok(())
}

/// The run holding the lease parks the job for MCR's approval (P10.5): not
/// terminal, no lease, never leased again until approved. `false` when the
/// job is no longer this worker's.
pub(crate) fn finish_held(repo: &Repository, job_id: i64, owner: &str) -> Result<bool> {
    repo.finish(job_id, owner, JobStatus::AwaitingApproval, None, None, None)
}

/// The held video's player (`frame_host`, P21.6e) is marked, then the job is
/// parked: after the park, MCR could decide before the mark lands. A mark
/// that fails is logged and the job is still parked (P21.6e2): the video
/// waits and nothing is learned.
fn park_held(repo: &Repository, job_id: i64, owner: &str, frame_host: Option<&str>) -> Result<bool> {
    if let Some(h) = frame_host {
        match repo.mark_held_frame(job_id, owner, h) {
            Ok(true) => {}
            Ok(false) => warn!("Job #{job_id}: no longer ours; the held video's player is not recorded"),
            Err(_) => warn!("Job #{job_id}: the held video's player at {h} could not be recorded; it waits for MCR"),
        }
    }
    finish_held(repo, job_id, owner)
}

/// The review card's text when the article's own video player could not be
/// read (P18.20c).
pub const VENDOR_UNREAD_EL: &str = "Το βίντεο του άρθρου είναι σε player που δεν διαβάστηκε αυτόματα· δεν παραδόθηκε τίποτα, για να μην πάει λάθος βίντεο. Ανοίξτε τον σύνδεσμο και ελέγξτε το βίντεο. Το «Δοκιμή ξανά» ξαναδιαβάζει τη σελίδα.";

/// The article's own player could not be read (P18.20c): review, nothing
/// delivered. Called right after the sniff, before any candidate is probed
/// or downloaded. A cancelled job is the canceller's (HANDOFF §4.3); a job
/// that is no longer ours gets nothing.
fn finish_vendor_unread(repo: &Repository, job_id: i64, owner: &str, url: &str, step: VendorStep, cancel: &CancellationToken) -> Result<()> {
    if cancel.is_cancelled() {
        return Ok(());
    }
    let step_word = match step {
        VendorStep::EmbedCheck => "embed check",
        VendorStep::SecondLook => "second look",
    };
    warn!("Job #{job_id}: the article's own video player on {} could not be read ({step_word}); to review", log_addr(url));
    if !still_ours(repo, job_id, owner) {
        warn!("Job #{job_id}: no longer ours; not sent to review");
        return Ok(());
    }
    note_event(repo, job_id, "ERROR", Some(JobStage::Extract), VENDOR_UNREAD_EL);
    if !repo.finish(job_id, owner, JobStatus::RequiresReview, Some(ErrorCode::VideoUnresolved.as_str()), Some(VENDOR_UNREAD_EL), None)? {
        warn!("Job #{job_id}: no longer ours; not sent to review");
    }
    Ok(())
}

/// Record how the job's video was found; a failure is a warning only.
fn mark_extraction(repo: &Repository, job_id: i64, owner: &str, method: Option<&str>) {
    if let Err(e) = repo.set_leased_extraction_method(job_id, owner, method) {
        warn!("Job #{job_id}: could not record how its video was found: {e:#}");
    }
}

/// The site shows a robot check instead of the article (P23.5): review with SITE_CHECK, which
/// says so. Not "no video": no retry (a refusal's own came first), no second look, no repair, nothing remembered of the site.
/// A cancelled job is the canceller's; a job that is no longer ours gets nothing.
fn finish_site_check(repo: &Repository, job_id: i64, owner: &str, url: &str, cancel: &CancellationToken) -> Result<()> {
    if cancel.is_cancelled() || !still_ours(repo, job_id, owner) {
        warn!("Job #{job_id}: cancelled or no longer ours; not sent to review");
        return Ok(());
    }
    let code = ErrorCode::SiteCheck;
    warn!("Job #{job_id}: {} shows a robot check instead of the page; to review", log_addr(url));
    note_event(repo, job_id, "ERROR", None, &review_hint(repo, job_id, code, url));
    let cause = "The site shows a robot check instead of the page, and its public interface names no video";
    if !repo.finish(job_id, owner, JobStatus::RequiresReview, Some(code.as_str()), Some(cause), None)? {
        warn!("Job #{job_id}: no longer ours; not sent to review");
    }
    Ok(())
}

/// An approved held video: deliver exactly that file (P10.5). No download,
/// no encode, no site-health or evidence bookkeeping. The terminal status is
/// set here, by the worker holding the lease, as for every other job.
pub(crate) async fn run_approved_delivery(
    repo: &Repository,
    engine: &Arc<BroadcastEngine>,
    owner: &str,
    job: &omni_core::models::Job,
    held: &omni_core::repository::HeldOutput,
    cancel: &CancellationToken,
) -> Result<()> {
    let job_id = job.id;
    let result = engine.deliver_held(job, owner, held, Some(cancel.clone())).await;
    if lost_lease(&result) {
        warn!("Job #{job_id}: no longer ours; nothing more to do");
        return Ok(());
    }
    match result {
        Ok(()) => {
            // The job and the held row finish together; a lost lease marks
            // nothing and keeps the held file.
            if repo.finish_held_delivery(job_id, owner)? {
                engine.discard_held_dir(job_id);
            } else {
                warn!("Job #{job_id}: no longer ours after delivering the approved video; the held file is kept");
            }
        }
        Err(e) => {
            // The approved file's earlier rename needs a person (P11.2a).
            if review_if_needs_check(repo, job_id, owner, &e)? {
                return Ok(());
            }
            let code = classify_pipeline_error(&e);
            // The watchfolder did not answer: the approved file waits for it (P11.2a).
            if wait_for_watchfolder(repo, engine, job_id, owner, code)? {
                return Ok(());
            }
            engine.forget_waits(job_id);
            let message = readable_cause(&e);
            let diagnostic: String = diagnostic_chain(&e).chars().take(8192).collect();
            let _ = repo.record_event(job_id, "DEBUG", None, &diagnostic);
            // A retry keeps the approval: the next lease delivers the same file.
            if !retry_by_policy(repo, engine, job_id, owner, code, &message)? {
                if still_ours(repo, job_id, owner) {
                    note_event(repo, job_id, "ERROR", None, &review_hint(repo, job_id, code, &job.url));
                }
                repo.finish(job_id, owner, JobStatus::RequiresReview, Some(code.as_str()), Some(&message), None)?;
            }
        }
    }
    Ok(())
}

/// A long video waits for the desk's choice (P23.3): the job goes to review as
/// LONG_VIDEO, which is no failure. `false`: it is no longer ours and nothing
/// was written.
pub(crate) fn finish_clip_wait(repo: &Repository, job_id: i64, owner: &str, wait: &omni_broadcast::clip_gate::ClipWait) -> Result<bool> {
    let ours = repo.wait_for_clip(job_id, owner, wait.source.as_deref(), wait.source_secs(), &wait.message())?;
    if !ours {
        warn!("Job #{job_id}: no longer ours; its long video does not wait for the desk");
    }
    Ok(ours)
}

/// The desk chose the whole or a piece of a long video whose file was kept
/// (P23.3): make it from that file. No download, no page scan, and a failure is
/// the encode's: no other video is looked for. The file stays until delivery,
/// so a retry makes it again from there, unless the file itself is what failed.
async fn run_decided_clip(
    repo: &Repository,
    engine: &Arc<BroadcastEngine>,
    owner: &str,
    job: &omni_core::models::Job,
    kept: std::path::PathBuf,
    cancel: &CancellationToken,
) -> Result<()> {
    use omni_broadcast::pipeline::RunOutcome;
    let job_id = job.id;
    let result = engine.process_kept(job.clone(), owner, kept, Some(cancel.clone())).await;
    if lost_lease(&result) {
        warn!("Job #{job_id}: no longer ours; nothing more to do");
        return Ok(());
    }
    match result {
        Ok(RunOutcome::Delivered) => {
            repo.finish(job_id, owner, JobStatus::Completed, None, None, None)?;
        }
        Ok(RunOutcome::ClipWait(wait)) => {
            finish_clip_wait(repo, job_id, owner, &wait)?;
        }
        // Not reachable: this run is never a hold.
        Ok(RunOutcome::Held) => {
            finish_held(repo, job_id, owner)?;
        }
        Err(e) => {
            let code = classify_pipeline_error(&e);
            if wait_for_watchfolder(repo, engine, job_id, owner, code)? {
                return Ok(());
            }
            let message = readable_cause(&e);
            let diagnostic: String = diagnostic_chain(&e).chars().take(8192).collect();
            let _ = repo.record_event(job_id, "DEBUG", None, &diagnostic);
            // The kept file itself is no good: a new download may be, once per choice (the
            // drop succeeds once), at the policy's pace or now where it has none.
            let dropped = omni_broadcast::second_route::applies(&e).is_some()
                && !job.url.starts_with("attachment://")
                && engine.drop_kept_source(job, owner).await?;
            let retried = retry_by_policy(repo, engine, job_id, owner, code, &message)?
                || (dropped && repo.requeue_retry(job_id, owner, chrono::Duration::zero(), code.as_str(), &message, job.attempts + 1)?);
            if !retried {
                if still_ours(repo, job_id, owner) {
                    note_event(repo, job_id, "ERROR", None, &review_hint(repo, job_id, code, &job.url));
                }
                repo.finish(job_id, owner, JobStatus::RequiresReview, Some(code.as_str()), Some(&message), None)?;
            }
        }
    }
    Ok(())
}

/// What the MCR desk is told about a file-locker link a person must fetch
/// (P11.15a): a shared folder, or a locker with no direct address. `None` for
/// a link that is not one, or a share of one file fetched directly.
///
/// With `locker.direct_shares` off a share of one file is sent to the desk as
/// before P11.15a; with `locker.browser_capture` on a locker page is left to
/// the capture (P11.15b), which sends it to the desk itself if it fails.
pub(crate) fn locker_manual_message(locker: &omni_core::locker::Locker, settings: &omni_core::locker::LockerSettings) -> Option<String> {
    use omni_core::locker::Locker;
    match locker {
        Locker::Folder { vendor } => {
            Some(format!("Shared {vendor} folder link: open it and send the video's own link, or download the file and use 'Upload file' on this job."))
        }
        Locker::Manual { .. } if settings.capture.is_some() => None,
        Locker::Manual { vendor } => Some(format!("File-locker link ({vendor}): download the file and use 'Upload file' on this job.")),
        Locker::Direct { vendor, .. } if !settings.direct_shares => Some(format!(
            "File-locker link ({vendor}): direct downloads are switched off (locker.direct_shares); download the file and use 'Upload file' on this job."
        )),
        Locker::Direct { .. } | Locker::No => None,
    }
}

/// The file a locker capture got for job `job_id` (P11.15b2), once the job no
/// longer needs it: delivered, held, sent to the desk or to review, cancelled.
/// Kept while the job waits for a retry (PENDING) or runs (RUNNING: this run,
/// or another worker's after a reaped lease).
pub(crate) fn discard_finished_capture(repo: &Repository, engine: &BroadcastEngine, job_id: i64) {
    if !engine.capture_dir(job_id).exists() {
        return;
    }
    match repo.get_job(job_id) {
        Ok(Some(job)) if matches!(job.status, JobStatus::Pending | JobStatus::Running) => {}
        // Gone, or finished: nothing will come back for the file.
        Ok(_) => engine.discard_capture_dir(job_id),
        // Unknown: the retention sweep decides later.
        Err(e) => warn!("Job #{job_id}: the captured file's job could not be read ({e:#}); kept for now"),
    }
}

/// The longest the page-title naming may hold a job back (P21.4b).
const PAGE_TITLE_BUDGET: Duration = Duration::from_secs(20);
/// yt-dlp's title lookup inside [`PAGE_TITLE_BUDGET`].
const PAGE_TITLE_PROBE_TIMEOUT: Duration = Duration::from_secs(15);
/// The job's history when no title names the video.
pub(crate) const NO_PAGE_TITLE_EVENT: &str = "No page title found; the name stays";

/// Whether the worker asks this job's page for a name (P21.4b): a mail job only
/// its link (or nothing) named, no person acted on, never delivered, with a web
/// link. The repository's guard decides again at the rename.
fn wants_page_title_name(job: &omni_core::models::Job) -> bool {
    job.named_by_link_only()
        && !job.human_touched
        && job.delivered_at.is_none()
        && (job.url.starts_with("http://") || job.url.starts_with("https://"))
}

/// The job's page title, tidied for its site (P21.4): the page's own title
/// (oEmbed / `og:title`, its lookup public addresses only), else yt-dlp's.
/// Nothing is asked about a link whose host is not public (P2.12: the job path
/// judges it right after); yt-dlp is never asked about a file-locker link or
/// an attachment.
async fn page_title_of(repair: &repair::RepairCtx, job: &omni_core::models::Job) -> Option<String> {
    let (parsed, host) = omni_core::net::parse_public_url(&job.url).ok()?;
    let port = parsed.port_or_known_default().unwrap_or(443);
    if host.parse::<std::net::IpAddr>().is_err() && !repair.env.host_is_public(&host, port).await {
        return None;
    }
    let url = job.url.as_str();
    let tidy = |t: &str| Some(omni_email::link_titles::tidy_for(t, url)).filter(|t| !t.is_empty());
    let page = repair.env.titles().lookup(std::slice::from_ref(&job.url)).await;
    if let Some(t) = page.get(url).and_then(|i| i.title.as_deref()).and_then(tidy) {
        return Some(t);
    }
    if matches!(job.extraction_method.as_deref(), Some("locker" | "attachment")) || omni_core::locker::is_locker(url) {
        return None;
    }
    let info = repair.env.ytdl_probe(parsed.as_str(), PAGE_TITLE_PROBE_TIMEOUT).await.ok()?;
    // "Video by someone" is no name: the caption's first words are (P23.2).
    let post = omni_email::link_titles::RawPost { title: info.title, description: info.description, author: info.uploader };
    omni_email::link_titles::info_from_post(&post, url)?.title
}

/// The one lookup [`remember_source_title`] makes (P23.2).
const SOURCE_TITLE_BUDGET: Duration = Duration::from_secs(15);

/// Keep what the job's link calls its video (P23.2), for the desk. Never the
/// title in a log line; a failure is no harm to the job.
fn keep_source_title(repo: &Repository, job_id: i64, url: &str, title: &str) {
    if let Err(e) = repo.set_source_title(job_id, url, title) {
        warn!("Job #{job_id}: its link's title could not be stored: {e:#}");
    }
}

/// What a finished download says of its video, kept for the desk when nothing
/// else gave the job a title (P23.2): of several Instagram links in one mail
/// only the first is asked about beforehand. The row's own link decides: a
/// stream found on a page, a repair's address or a link replaced meanwhile is
/// not it. A title alone, with no account and no text, is a file's name (or
/// what the page lookup gave already).
/// The job's name does not change.
pub(crate) fn source_words_note(repo: Repository) -> omni_broadcast::pipeline::SourceWordsNote {
    Arc::new(move |job_id, url, info| {
        if omni_core::locker::is_locker(url) || (info.uploader.is_none() && info.description.is_none()) {
            return;
        }
        // The first video of an album is downloaded by its place (P25.2): the row's link is the post.
        let sent = omni_core::urlnorm::post_item(url).and_then(|(post, _)| {
            let row = repo.get_job(job_id).ok().flatten()?;
            (omni_core::urlnorm::instagram_post(&row.url).as_deref() == Some(post)).then_some(row.url)
        });
        let url = sent.as_deref().unwrap_or(url);
        let post = omni_email::link_titles::RawPost { title: info.title, description: info.description, author: info.uploader };
        if let Some(title) = omni_email::link_titles::info_from_post(&post, url).and_then(|i| i.title) {
            keep_source_title(&repo, job_id, url, &title);
        }
    })
}

/// A web link whose title nobody has read yet (one added by hand, a video of
/// an article): its page is asked once, beside the job. The job does not wait
/// for it, is not renamed by it and does not fail with it; a daemon stop drops
/// it. No yt-dlp: that would take the job's own turn at the platform.
fn remember_source_title(repo: &Repository, repair: &repair::RepairCtx, job: &omni_core::models::Job) {
    let web = job.url.starts_with("http://") || job.url.starts_with("https://");
    if job.source_title.is_some() || !web || omni_core::locker::is_locker(&job.url) {
        return;
    }
    let Some(titles) = repair.env.source_titles() else {
        return;
    };
    let (repo, job_id, url) = (repo.clone(), job.id, job.url.clone());
    tokio::spawn(async move {
        let found = tokio::time::timeout(SOURCE_TITLE_BUDGET, titles.lookup(std::slice::from_ref(&url))).await;
        if let Some(title) = found.ok().and_then(|mut f| f.remove(&url)).and_then(|i| i.title) {
            keep_source_title(&repo, job_id, &url, &title);
        }
    });
}

/// P21.4b: a mail video whose name came only from its link (or `ASSET`) is
/// named once from its page's title, before extraction. Never fails the job:
/// no title, a timeout or an error leaves the name. Only the lease holder
/// renames, never after a person did, never past EXTRACT; `job` follows the row.
async fn name_from_page_title(
    repo: &Repository,
    repair: &repair::RepairCtx,
    owner: &str,
    job: &mut omni_core::models::Job,
    cancel: &CancellationToken,
) {
    if !wants_page_title_name(job) {
        return;
    }
    let job_id = job.id;
    let Some(title) = until_cancelled(cancel, tokio::time::timeout(PAGE_TITLE_BUDGET, page_title_of(repair, job))).await else {
        return;
    };
    // Tried once (P21.4b): no title, or none that names the video anew, is
    // stored too, so no retry asks again. Only while the lease is ours.
    let tried = |job: &mut omni_core::models::Job| match repo.mark_leased_job_title_tried(job_id, owner) {
        Ok(true) => {
            job.keyword_source = Some(omni_core::models::KEYWORD_SOURCE_PAGE_TITLE_NONE.to_string());
            true
        }
        Ok(false) => false,
        Err(e) => {
            warn!("Job #{job_id}: the page-title lookup could not be recorded: {e:#}");
            false
        }
    };
    let Some(title) = title.ok().flatten() else {
        if tried(job) {
            note_event(repo, job_id, "INFO", Some(JobStage::Extract), NO_PAGE_TITLE_EVENT);
        }
        return;
    };
    keep_source_title(repo, job_id, &job.url, &title);
    let keyword = omni_email::parser::keyword_from_title(&title).filter(|k| !omni_email::parser::is_generic_keyword(k));
    let Some(keyword) = keyword.filter(|k| *k != job.keyword) else {
        tried(job);
        return;
    };
    let slug = omni_core::slug::compose(&job.index_str, &job.journalist, &keyword);
    match repo.rename_leased_job_keyword(job_id, owner, &keyword, &slug) {
        Ok(true) => {
            let old = std::mem::replace(&mut job.slug, slug);
            job.keyword = keyword;
            job.keyword_source = Some(omni_core::models::KEYWORD_SOURCE_PAGE_TITLE.to_string());
            // Slugs only: never the title or the link.
            let line = format!("Named from the page title: {old} -> {}", job.slug);
            info!("Job #{job_id}: {line}");
            note_event(repo, job_id, "INFO", Some(JobStage::Extract), &line);
        }
        // A person renamed it meanwhile, or the lease moved: nothing more is written.
        Ok(false) => info!("Job #{job_id}: not named from the page title (renamed by a person, or no longer ours)"),
        Err(e) => warn!("Job #{job_id}: the name from the page title could not be stored: {e:#}"),
    }
}

/// Run one leased job through the pipeline.
///
/// Extracted from the worker loop so the lease, the heartbeat and the permit are
/// all managed in one place and cannot be forgotten on an early return.
pub(crate) async fn run_job(
    repo: &Repository,
    engine: &Arc<BroadcastEngine>,
    owner: &str,
    job: omni_core::models::Job,
    cancel: CancellationToken,
    evidence_dir: &std::path::Path,
    repair: &repair::RepairCtx,
    health: &HealthState,
    canary: &Arc<canary::CanaryEnv>,
) -> Result<()> {
    let job_id = job.id;
    let result = run_job_steps(repo, engine, owner, job, cancel, evidence_dir, repair, health, canary).await;
    // Whatever way the run ended (P11.15b2).
    discard_finished_capture(repo, engine, job_id);
    result
}

async fn run_job_steps(
    repo: &Repository,
    engine: &Arc<BroadcastEngine>,
    owner: &str,
    job: omni_core::models::Job,
    cancel: CancellationToken,
    evidence_dir: &std::path::Path,
    repair: &repair::RepairCtx,
    health: &HealthState,
    canary: &Arc<canary::CanaryEnv>,
) -> Result<()> {
    // One repair mode for the whole run, the one the panel set last (P11.9).
    let repair = &repair.current();
    let repair_mode = repair.cfg.mode;
    let job_id = job.id;
    let orig_url = job.url.clone();

    // MCR approved the video this job held back: deliver that file, and do
    // nothing of what follows (no download, no page scan, no sniffing).
    if let Some(held) = repo.approved_held(job_id)? {
        return run_approved_delivery(repo, engine, owner, &job, &held, &cancel).await;
    }

    // The finished video waited for the watchfolder (P11.2a): deliver that file,
    // and nothing else (no download, no encode, no page scan).
    if job.delivery_wait {
        return run_waiting_delivery(repo, engine, owner, &job, &cancel, repair).await;
    }

    // The desk chose what of a long video goes to Dalet, and its file is kept
    // (P23.3): make it, and nothing else. Without the file the job runs as any
    // other, and the choice is applied to what it downloads.
    if matches!(job.clip_state.as_deref(), Some(omni_core::clip::CUT | omni_core::clip::WHOLE)) {
        if let Some(kept) = engine.kept_clip_source(&job) {
            return run_decided_clip(repo, engine, owner, &job, kept, &cancel).await;
        }
    }

    // A mail video only its link (or nothing) named takes its page's title now
    // (P21.4b), once, before the article is read: its siblings inherit the name.
    let mut job = job;
    let asked = wants_page_title_name(&job);
    name_from_page_title(repo, repair, owner, &mut job, &cancel).await;
    if !asked {
        remember_source_title(repo, repair, &job);
    }

    // File lockers are never handed to yt-dlp as they are: the link is a landing
    // page, not a media URL. A share of one file the vendor serves directly
    // (Dropbox, Google Drive, OneDrive, SharePoint) is fetched from its direct
    // address below (P11.15a); a folder, and every other locker (WeTransfer and
    // friends), goes to the MCR desk for a person to fetch. Only after the two
    // steps above (P11.15b2): a video MCR approved, or one made and waiting for
    // the watchfolder, is delivered whatever the locker switches say now.
    let locker = omni_core::locker::classify(&orig_url);
    if let Some(message) = locker_manual_message(&locker, engine.locker()) {
        warn!("Job #{job_id} is a file-locker link; routing to the MCR desk.");
        note_event(repo, job_id, "WARN", Some(JobStage::Extract), &message);
        repo.finish(job_id, owner, JobStatus::ManualDownload, Some(ErrorCode::ManualDownload.as_str()), Some(&message), None)?;
        return Ok(());
    }

    // MCR asked for the next verified candidate of this job (P10.13): hold that
    // one, from the list the earlier run already verified. No download of the
    // link, no page scan, no sniffing, no recipes, no model.
    if let Some(attempt) = repair::open_next(repo, job_id)? {
        if !repo.set_stage(job_id, owner, JobStage::Download)? {
            warn!("Job #{job_id}: no longer ours; stopping without the next choice");
            return Ok(());
        }
        // Only `hold` lets MCR walk the verified list; with repair off or in shadow
        // nothing is downloaded and the job goes to review.
        if repair_mode != omni_core::config::RepairMode::Hold {
            let end = omni_core::repository::AttemptEnd {
                rung: Some("next".into()),
                outcome: Some("repair_off".into()),
                domain: attempt.domain.clone(),
                candidates_json: attempt.candidates_json.clone(),
                next_index: attempt.next_index,
                ..Default::default()
            };
            if let Err(e) = repo.finish_attempt(attempt.id, &end, chrono::Utc::now()) {
                warn!("Job #{job_id}: the next-choice attempt could not be closed: {e:#}");
            }
            repo.finish(
                job_id,
                owner,
                JobStatus::RequiresReview,
                Some(ErrorCode::VideoUnresolved.as_str()),
                Some(repair::REPAIR_OFF_EL),
                None,
            )?;
            return Ok(());
        }
        match repair::run_next(repair, &job, owner, evidence_dir, &attempt, &cancel).await {
            repair::NextResult::Held => {
                info!("Job #{job_id}: MCR's next choice is held for approval");
                finish_held(repo, job_id, owner)?;
            }
            repair::NextResult::Lost => warn!("Job #{job_id}: no longer ours; nothing more to do"),
            repair::NextResult::Failed => {
                if !cancel.is_cancelled() && still_ours(repo, job_id, owner) {
                    note_event(repo, job_id, "ERROR", None, ErrorCode::VideoUnresolved.hint_el());
                }
                repo.finish(
                    job_id,
                    owner,
                    JobStatus::RequiresReview,
                    Some(ErrorCode::VideoUnresolved.as_str()),
                    Some(repair::NEXT_FAILED_EL),
                    None,
                )?;
            }
        }
        return Ok(());
    }

    if !repo.set_stage(job_id, owner, JobStage::Download)? {
        warn!("Job #{job_id}: no longer ours; stopping without delivering");
        return Ok(());
    }

    // A word typed onto the end of the link that the parser did not know
    // ("…/arthro/-ΑΠΟΚΛΕΙΣΤΙΚΟ", plan P3.10): used only when the site says
    // the address as given does not exist and confirms the one without it.
    //
    // First the words the parser knows (P3.12): a job queued before P3.9
    // still carries "…-ΒΙΝΤΕΟ", and some sites (amna.gr) answer 200 for the
    // decorated address, so a 404 never says so. The same rule as the
    // parser: no guess, no request.
    // The first request of the job path is the first thing checked (P2.12): a link to a
    // loopback, private, link-local or reserved address ends the job here, before any
    // request of any kind (the dead-link check, the site API, yt-dlp, the browser).
    let egress_allow = &repair.cfg.egress_allow;
    // Every URL but an attachment's is judged by its PARSED form: `HTTP://10.0.0.5/` and
    // `ftp://...` are not skipped for the way they are written. What passes is used from here
    // on as written, trimmed and with the scheme lowercased (not stored: a retry vets it again).
    let orig_url = if orig_url.starts_with("attachment://") {
        orig_url
    } else {
        match egress::vet_url(&orig_url, egress_allow).await {
            Ok(normal) => {
                job.url = normal.clone();
                normal
            }
            Err(why) => return egress::end_job_internal_address(repo, job_id, owner, &why),
        }
    };
    // Video K of an X post with several (P18.29): yt-dlp's download of that one
    // video only. No link correction, no browser, no repair ladder: each would
    // read the post, whose first video is another job's.
    let post_item = omni_core::urlnorm::post_item(&orig_url).is_some();
    let orig_url = if (orig_url.starts_with("http://") || orig_url.starts_with("https://")) && !post_item {
        let known = omni_email::parser::without_annotation(&orig_url);
        let (fixed, why) = if known != orig_url {
            (Some(known.to_string()), "the word the sender glued to it removed")
        } else {
            (omni_browser::pages::repair_dead_link(&orig_url).await, "it does not exist as sent (404); the site has it without the ending the sender added")
        };
        match fixed {
            Some(fixed) => {
                // A replacement address is judged by the same rule before it is used.
                let fixed = match egress::vet_url(&fixed, egress_allow).await {
                    Ok(normal) => normal,
                    Err(why) => return egress::end_job_internal_address(repo, job_id, owner, &why),
                };
                // A file-locker link is named by its site only: its query or path can carry the key (P11.15a4).
                let shown = |u: &str| if omni_core::locker::is_locker(u) { omni_core::urlnorm::site_for_log(u) } else { omni_core::cookies::host_and_path(u) };
                info!("Job #{job_id}: {} -> {}", shown(&orig_url), shown(&fixed));
                let fixed_said = if omni_core::locker::is_locker(&fixed) { omni_core::urlnorm::site_for_log(&fixed) } else { fixed.clone() };
                note_event(repo, job_id, "WARN", Some(JobStage::Extract), &format!("Link corrected, {why}: {fixed_said}"));
                if let Err(e) = repo.set_leased_job_url(job_id, owner, &fixed) {
                    warn!("Job #{job_id}: could not store the corrected link: {e:#}");
                }
                job.url = fixed.clone();
                fixed
            }
            None => orig_url,
        }
    } else {
        orig_url
    };

    // A locker share of one file (P11.15a): from here on the job fetches the
    // vendor's direct address, judged by the same egress rule, and goes through
    // the normal pipeline, transcoded and verified like any video. Not stored:
    // the desk keeps showing the link that was sent, and a retry works it out
    // again. The direct address carries the share's key; it is never logged.
    //
    // P11.15a2: such a job is a download only, as an attachment is: no site API, no
    // page scan, no browser, no page assessment, no repair ladder. Its size is
    // bounded (`locker.max_file_gb`), the direct address's keys are kept out of the
    // log, and every error text says the link that was sent instead of it.
    let sent_link = orig_url.clone();
    let mut locker_direct = false;
    let mut _size_guard: Option<omni_broadcast::pipeline::MaxFilesizeGuard> = None;
    let mut _link_guard: Option<omni_broadcast::pipeline::LockerLinkGuard> = None;
    let mut _redaction: Option<omni_core::logging::TemporaryRedaction> = None;
    // What a log line, an event or an audit row may say of a share: its site,
    // never the sent link (its query or path can carry the key) nor the direct
    // address (P11.15a4).
    let locker_label = omni_core::urlnorm::site_for_log(&sent_link);
    let orig_url = match omni_core::locker::direct_download_if(engine.locker().direct_shares, &orig_url) {
        Some(direct) => {
            // Held for the run, removed when it ends (P11.15a4).
            _redaction = repo.redact_in_logs(omni_core::locker::secret_parts(&direct));
            let direct = match egress::vet_url(&direct, egress_allow).await {
                Ok(normal) => normal,
                Err(why) => return egress::end_job_internal_address(repo, job_id, owner, &why),
            };
            let vendor = match &locker {
                omni_core::locker::Locker::Direct { vendor, .. } => *vendor,
                _ => "file-locker",
            };
            info!("Job #{job_id}: a {vendor} share of one file; downloading it from the direct address");
            note_event(repo, job_id, "INFO", Some(JobStage::Extract), &format!("{vendor} share: the file is downloaded directly"));
            locker_direct = true;
            _size_guard = Some(engine.set_max_filesize(job_id, engine.locker_max_file_bytes()));
            // The engine's own lines say the site too (P11.15a3, P11.15a4).
            _link_guard = Some(engine.set_locker_link(job_id, &locker_label));
            job.url = direct.clone();
            direct
        }
        None => orig_url,
    };

    // A locker page a person would fetch (WeTransfer and the like), with
    // `locker.browser_capture` on (P11.15b): the browser opens it (the link is
    // already judged by the egress rule, and so is every request of the page)
    // and keeps the one file it hands out, in `temp/captures/{id}`, outside the
    // job's workspace: the pipeline's own clean-up of a failed run does not take
    // it, so a retry uses it again instead of opening the page again (P11.15b2).
    // It goes when the job ends ([`discard_finished_capture`]). That file then
    // goes through the pipeline as an attachment does. Any failure ends at the
    // desk, with the service named; nothing retries the capture by itself. A
    // cancel stops it at once (the browser is killed) and writes nothing more.
    // What is written of the page is its site, never its link (P11.15a4).
    let orig_url = match (&locker, engine.locker().capture.clone()) {
        (omni_core::locker::Locker::Manual { vendor }, Some(capturer)) if orig_url.starts_with("http") => {
            let dir = engine.capture_dir(job_id);
            let got = match omni_core::locker::captured_file(&dir) {
                Some(file) => {
                    info!("Job #{job_id}: the {vendor} file the browser downloaded before is used again");
                    note_event(repo, job_id, "INFO", Some(JobStage::Download), &format!("{vendor} page: the file the browser downloaded before is used again"));
                    Ok(file)
                }
                None => {
                    info!("Job #{job_id}: a {vendor} page; the browser tries to download its file");
                    note_event(repo, job_id, "INFO", Some(JobStage::Download), &format!("{vendor} page: the browser tries to download the file"));
                    // Whatever an interrupted capture left.
                    let _ = std::fs::remove_dir_all(&dir);
                    let limits = omni_core::locker::CaptureLimits { budget: omni_core::locker::CAPTURE_BUDGET, max_bytes: engine.locker_max_file_bytes() };
                    let captured = tokio::select! {
                        biased;
                        _ = cancel.cancelled() => None,
                        got = capturer.capture(&orig_url, &dir, limits) => Some(got),
                    };
                    let Some(got) = captured else {
                        info!("Job #{job_id}: cancelled while the browser was on the {vendor} page; stopped");
                        return Ok(());
                    };
                    if got.is_ok() {
                        note_event(repo, job_id, "INFO", Some(JobStage::Download), &format!("{vendor} page: the browser downloaded the file"));
                    }
                    got
                }
            };
            match got {
                Ok(file) => {
                    job.source_path = Some(file.to_string_lossy().into_owned());
                    job.url = omni_core::locker::CAPTURE_URL.to_string();
                    job.url.clone()
                }
                Err(why) => {
                    // The capture names sites only; an address that slipped in is cut to its site too.
                    let why = omni_core::locker::addresses_to_sites(&why);
                    let message = format!("File-locker link ({vendor}): the browser could not get the file ({why}); download it and use 'Upload file' on this job.");
                    warn!("Job #{job_id}: {message}");
                    note_event(repo, job_id, "WARN", Some(JobStage::Download), &message);
                    repo.finish(job_id, owner, JobStatus::ManualDownload, Some(ErrorCode::ManualDownload.as_str()), Some(&message), None)?;
                    return Ok(());
                }
            }
        }
        _ => orig_url,
    };

    // The same video, already delivered for another journalist: its downloaded file, not a
    // second download (P22.4). Not a file-locker link: another file may be behind it by now.
    let mut reused: Option<Result<omni_broadcast::pipeline::RunOutcome>> = None;
    if orig_url.starts_with("http") && locker == omni_core::locker::Locker::No {
        match repo.reusable_source(job_id) {
            Ok(Some((first, file))) => {
                reused = engine.process_reused(&job, owner, first, std::path::Path::new(&file), Some(cancel.clone())).await.transpose();
                // Its own download starts over from the stage it was at.
                if reused.is_none() && !repo.set_stage(job_id, owner, JobStage::Download)? {
                    warn!("Job #{job_id}: no longer ours; not downloading");
                    return Ok(());
                }
            }
            Ok(None) => {}
            Err(e) => warn!("Job #{job_id}: could not look for the same video's file, downloading: {e:#}"),
        }
    }

    // A news page yt-dlp reads as several videos (an article with four
    // Streamable embeds): this job takes the first, the others become
    // sibling jobs or offers, as when the sniffer finds them. Before, all
    // were downloaded into this job and one was delivered.
    // A file-locker share's direct address is a file, not a page (P11.15a2).
    let is_web = (orig_url.starts_with("http://") || orig_url.starts_with("https://")) && !locker_direct;
    // Nor is there a page to read when the video is made already (P22.4).
    let is_web = is_web && reused.is_none();
    let mut page_referer: Option<String> = None;
    // How many videos yt-dlp's page scan named (P10.2).
    let mut scanned_videos = 0usize;
    // The ones queued as this job's siblings, which a later sniff must not take as its own.
    // A retry starts from what an earlier attempt queued: those videos are neither taken nor
    // queued again, whichever of yt-dlp or the browser ranks one first now.
    let mut scan_siblings: Vec<String> = match repo.jobs_with_children(job_id) {
        Ok(jobs) => omni_broadcast::article::queued_children(&jobs, job_id),
        Err(e) => {
            warn!("Job #{job_id}: could not read the siblings already queued: {e:#}");
            Vec::new()
        }
    };
    // Every video the page offers is already queued as this job's sibling.
    let mut siblings_hold_the_rest = false;
    // What the page showed was only the site's furniture (P3.16): the pick yt-dlp made first was refused,
    // the one it made after the browser was refused (`Some`), and the addresses taken out, for the repair ladder.
    let mut pick_refused = false;
    let mut fallback_refused: Option<bool> = None;
    let mut furniture_urls: Vec<String> = Vec::new();
    // Held videos left out when furniture took the article's own: yt-dlp's pick after the browser may not take them.
    let mut refused_held: Vec<String> = Vec::new();
    // An embedded video on another site, whose cookie jar this job also carries (P3.5).
    let mut login_site: Option<String> = None;
    let mut _login_guard: Option<omni_broadcast::pipeline::LoginSiteGuard> = None;

    // A portal whose video one API request names (plan P3.8): no yt-dlp
    // page scan, no browser. A failed request just takes the usual way.
    if is_web {
        match omni_browser::pages::resolve(&orig_url).await {
            Ok(Some(video)) => {
                // The API's answer can name any address: it is judged like the job's own.
                let video = match egress::vet_url(&video, egress_allow).await {
                    Ok(normal) => normal,
                    Err(why) => return egress::end_job_internal_address(repo, job_id, owner, &why),
                };
                info!("Job #{job_id}: the page's own API names {}", omni_core::cookies::host_and_path(&video));
                note_event(repo, job_id, "INFO", Some(JobStage::Extract), &format!("Video named by the site's API: {video}"));
                job.url = video;
                page_referer = Some(orig_url.clone());
            }
            Ok(None) => {}
            Err(e) => warn!("Job #{job_id}: site API lookup failed, trying the usual way: {e:#}"),
        }
    }

    if cancel.is_cancelled() {
        warn!("Job #{job_id}: cancelled; not scanning the page");
        return Ok(());
    }
    // A Facebook post may hold an album, which yt-dlp does not read (P25.3): its page names
    // the videos. An article's child, and a link to one video, are not asked about.
    let mut facebook_album = false;
    let mut facebook_end: Option<anyhow::Error> = None;
    let facebook_post = is_web && job.parent_job_id.is_none() && page_referer.is_none() && omni_browser::facebook::post(&orig_url).is_some();
    if facebook_post {
        let Some(taken) = take_facebook_album(repo, engine, &*repair.env, owner, &mut job, &orig_url, egress_allow, &cancel).await? else {
            return Ok(());
        };
        scan_siblings.extend(taken.items);
        facebook_album = taken.album;
        facebook_end = taken.end;
    }
    // The page scan, for a page neither the site's API nor a video platform named.
    let is_platform = omni_broadcast::downloader::is_video_platform(&orig_url);
    let mut scan = omni_broadcast::downloader::PageScan::default();
    // A stream found in an article (P22.3) is fetched as the article's page would: with
    // the article as its referer. It is a file, not a page to scan.
    let sibling_of = if is_web && !is_platform && !post_item { article_of(repo, &job) } else { None };
    let is_article_file = sibling_of.is_some() && omni_broadcast::downloader::is_direct_media(&orig_url);
    if is_web && page_referer.is_none() && !is_platform && !is_article_file {
        scan = engine.page_videos(job_id, &orig_url).await;
        scanned_videos = scan.videos.len();
    }
    // yt-dlp reads this page only through its generic scan, which does not know
    // where on the page each video sits: the browser chooses (P3.15), and yt-dlp's
    // own pick waits as the fallback.
    // Where the page lands is judged by the egress rule too; an internal landing ends the job.
    let landed_refusal = std::sync::Mutex::new(None);
    // A direct share is yt-dlp's download only: its address is not opened as a page (P11.15a2).
    // For a reused file (P22.4) nothing was scanned, so no page is opened here either.
    let route = if locker_direct {
        omni_broadcast::downloader::FirstAttempt::YtDlp
    } else {
        omni_broadcast::downloader::first_attempt_resolved(
        page_referer.is_some(),
        is_platform,
        job.parent_job_id.is_some(),
        &scan,
        &orig_url,
        |u| {
            let slot = &landed_refusal;
            async move {
                match egress::vet_landing_with(repair::final_page_landing(&u).await, egress_allow, omni_core::net::system_lookup).await {
                    Ok(landed) => landed,
                    Err(why) => {
                        *slot.lock().unwrap_or_else(|p| p.into_inner()) = Some(why);
                        None
                    }
                }
            }
        },
    )
    .await
    };
    if let Some(why) = landed_refusal.into_inner().unwrap_or_else(|p| p.into_inner()) {
        return egress::end_job_internal_address(repo, job_id, owner, &why);
    }
    let sniff_first = route == omni_broadcast::downloader::FirstAttempt::SnifferFirst;
    let mut deferred_scan: Option<omni_broadcast::downloader::PageScan> = None;
    // yt-dlp's failed download of the job's own link, for the nightly build's try (P18.8).
    let mut own_try: Option<nightly_rung::OwnAttempt> = None;
    // The job's own link is an Instagram post whose items were read (P25.2).
    let mut album_read = false;
    let mut process_result = if let Some(made) = reused {
        made
    } else if let Some(end) = facebook_end {
        Err(end)
    } else if sniff_first {
        note_event(
            repo,
            job_id,
            "INFO",
            Some(JobStage::Extract),
            "yt-dlp reaches this page only through its generic scan; the browser chooses the video",
        );
        // The page's one video on another site: its cookie jar joins the job's for the
        // sniffed download too, as in `ytdlp_attempt` (P3.5).
        if let [only] = scan.videos.as_slice() {
            if other_site(&orig_url, only) {
                login_site = Some(only.clone());
                _login_guard = login_site.as_deref().map(|v| engine.set_login_site(job_id, v));
            }
        }
        deferred_scan = Some(scan);
        Err(anyhow::anyhow!("{}: yt-dlp reads the page only generically", ErrorCode::UnsupportedUrl.as_str())
            .context(ErrorCode::UnsupportedUrl.as_str()))
    } else {
        let referer = page_referer.clone().or_else(|| sibling_of.clone());
        match ytdlp_attempt(repo, engine, owner, &mut job, &cancel, &orig_url, &scan_siblings, scan, referer, None, &[], egress_allow).await? {
            None => return Ok(()),
            Some(a) => {
                page_referer = a.page_referer;
                scan_siblings.extend(a.scan_siblings);
                siblings_hold_the_rest = a.siblings_hold_the_rest;
                album_read = is_platform && a.album_read;
                pick_refused = a.only_furniture;
                furniture_urls.extend(a.furniture_urls);
                login_site = a.login_site;
                _login_guard = a.login_guard;
                own_try = nightly_rung::OwnAttempt::of(a.downloaded, page_referer.clone(), &a.result);
                a.result
            }
        }
    };
    // The article's stream expired before this job ran (P22.3): the article is
    // read once more for its new address.
    if let (Some(article), Err(e)) = (&sibling_of, &process_result) {
        if matches!(classify_pipeline_error(e), ErrorCode::Http403 | ErrorCode::PageNotFound) {
            match found_in_article_again(repo, engine, &job, owner, article, &orig_url, egress_allow, &cancel).await {
                Again::Stop => return Ok(()),
                Again::No => {}
                Again::Found(bundle) => {
                    let mut again = job.clone();
                    again.url = bundle.primary_stream.clone();
                    process_result = engine
                        .process_job_mode(
                            again,
                            owner,
                            Some(&bundle.referer),
                            Some(&bundle.user_agent),
                            bundle.cookies.as_deref(),
                            Some(cancel.clone()),
                            omni_broadcast::pipeline::DeliveryMode::Deliver,
                        )
                        .await;
                }
            }
        }
    }
    // The post's other videos are this job's children, queued now or by an earlier
    // attempt (P18.29): the browser, or the repair ladder, could take one of them
    // as this job's video (the sniffed streams are not their addresses). The job
    // ends with its own download's failure, as an item job does. The same when the
    // job's own link is an album, whatever was queued (P25.2): its page plays other
    // posts' videos too. Not for an article that embeds one: its own player may be there.
    // The same for a Facebook album, whose children are watch addresses (P25.3).
    let mut has_post_items = album_read || facebook_album || scan_siblings.iter().any(|u| omni_core::urlnorm::post_item(u).is_some());

    // A direct share's error text says the link that was sent, never the direct address (P11.15a2).
    if locker_direct {
        process_result = process_result.map_err(|e| scrub_locker_error(e, &locker_label));
    }
    if lost_lease(&process_result) {
        warn!("Job #{job_id}: no longer ours; nothing more to do");
        return Ok(());
    }
    // The video was made and verified, and waits for the watchfolder (P11.2a): no
    // sniffing, no second download into the workspace that holds it.
    if let Err(e) = &process_result {
        if wait_for_watchfolder(repo, engine, job_id, owner, classify_pipeline_error(e))? {
            return Ok(());
        }
    }

    // yt-dlp could not resolve the page. For a news portal that is expected:
    // the video is behind an embedded player, so sniff the actual stream and
    // retry with the session context (referer/UA/cookies) it needs to avoid 403.
    // A platform's own page is never sniffed (`should_sniff`, P25.5):
    // it also plays other people's videos.
    // What the browser saw, kept for a job that ends without a video (P10.1).
    let mut snapshot: Option<omni_browser::PageSnapshot> = None;
    let mut sniffed_streams: Vec<String> = Vec::new();
    // The unnamed player pages among them (P21.6a): not a sign of the page's own video.
    let mut frame_streams: Vec<String> = Vec::new();
    // The host of the unnamed player whose video this run holds for MCR (P21.6e): MCR's
    // decision on the held video teaches it.
    let mut held_frame_host: Option<String> = None;
    // The page of the unnamed player this run took, or found nothing readable in, when
    // its frame asked for no stream: opened by itself if yt-dlp cannot read it (P22.3).
    let mut frame_page: Option<String> = None;
    // Every unnamed player page of the article body (P28.2).
    let mut frame_pages: Vec<String> = Vec::new();
    // The article or a player on it asked for video advertising.
    let mut page_asked_ads = false;
    // Every video the sniffer found is already queued as this job's sibling: the
    // job ends as NO_STREAM_FOUND for that reason, without the page assessment or
    // the repair ladder (they would look for, and could repair into, a second copy).
    // The referer the sniffed stream was tried with (the repair ladder does not retry it).
    let mut sniff_referer: Option<String> = None;
    let sniff = sniff_first
        || match &process_result {
            Err(e) => !locker_direct && !post_item && !has_post_items && classify_pipeline_error(e).should_sniff(&orig_url),
            Ok(_) => false,
        };
    // The sniffer, taken first, found no usable video: yt-dlp's own pick is tried (P3.15).
    let mut sniff_end = SniffEnd::NotRun;
    // The browser opened the page and found no video in it (P21.6b), not a timeout
    // or a browser that never started.
    let mut sniff_saw_nothing = false;
    // It found none, and yt-dlp's own failure, which may pass, was kept for its retries (P25.5).
    let mut kept_passing = false;
    // The browser ended on the site's robot check, not on the page (P23.5).
    let mut robot_check = false;
    // yt-dlp was asked first and the browser ended on a video platform's page (P25.5): that
    // page is not opened again, and no repair looks for a video in it.
    let mut left_to_ytdlp = false;
    // The article's text by the site's WordPress interface (P23.5): whether it may be asked, and
    // the videos it named, once it was.
    let mut may_ask_text = false;
    let mut text_named: Option<Vec<String>> = None;
    // Something the browser saw is the text's too: taking it was taking the story's video.
    let mut text_confirmed = false;
    // What the browser saw in other articles' cards, which the text does not bring back (P21.5).
    let mut other_cards: Vec<String> = Vec::new();
    let mut text_failure: Option<wordpress_try::Failure> = None;
    // A sniff's own download is never the nightly build's to try again; a sniff
    // that found nothing leaves yt-dlp's failure, which it is (P18.8).
    if sniff && (orig_url.starts_with("http://") || orig_url.starts_with("https://")) {
        let mut own_before_sniff = own_try.take();
        if sniff_first {
            info!("Job #{job_id}: yt-dlp reads the page only generically; the stream sniffer chooses.");
        } else {
            info!("Job #{job_id}: direct download failed; trying the stream sniffer.");
        }
        if !repo.set_stage(job_id, owner, JobStage::Extract)? {
            warn!("Job #{job_id}: no longer ours; not sniffing");
            return Ok(());
        }
        note_event(
            repo,
            job_id,
            "INFO",
            Some(JobStage::Extract),
            if sniff_first { "Sniffing the page for its video" } else { "Direct download failed; sniffing the page for a stream" },
        );

        if cancel.is_cancelled() {
            return Ok(());
        }
        let Some(sniffed) = until_cancelled(&cancel, StreamSniffer::extract_with_evidence(&orig_url, 25)).await else {
            // The canceller owns the status (HANDOFF §4.3): nothing is written here.
            info!("Job #{job_id}: cancelled while the page was being read; the browser is closed");
            return Ok(());
        };
        let vendor = sniffed.vendor;
        snapshot = Some(sniffed.snapshot);
        #[cfg(test)]
        if let (Some(s), Ok(url)) = (&mut snapshot, LANDED_ON.try_with(String::clone)) {
            s.final_url = Some(url);
        }
        // The article's own player was needed and could not be read (P18.20c):
        // review before anything is probed, downloaded or handed to yt-dlp,
        // which could take the same promo link.
        if let VendorOutcome::Unread(step) = vendor {
            return finish_vendor_unread(repo, job_id, owner, &orig_url, step, &cancel);
        }
        // The browser saw no video of the story: the article's own text, from the site's public
        // WordPress interface, may help (P23.5). Here it is only read: what it confirms is marked
        // below, once the site's furniture is out, and the text's own videos come after everything
        // the usual way tries. A robot check is told, never acted on.
        robot_check = sniffed.media.is_err() && snapshot.as_ref().is_some_and(|s| s.is_site_check());
        let final_url = snapshot.as_ref().and_then(|s| s.final_url.as_deref());
        may_ask_text = job.parent_job_id.is_none() && wordpress_try::asks_wordpress(&orig_url, &sniffed.media, final_url);
        if let (true, Ok(seen)) = (may_ask_text, &sniffed.media) {
            other_cards.extend(seen.meta.iter().filter(|(_, m)| m.elsewhere).map(|(u, _)| u.clone()));
            if seen.all_streams.iter().any(|u| !other_cards.contains(u)) {
                let Some(named) = wordpress_try::read_text(repo, &*repair.env, job_id, &orig_url, &cancel).await else { return Ok(()) };
                text_named = Some(named);
            }
        }
        let early_end = sniff_result_end(
            sniff_first,
            sniffed.media.is_ok(),
            snapshot.as_ref().and_then(|s| s.final_url.as_deref()),
        );
        match sniffed.media {
            _ if early_end == Some(SniffEnd::LandedOnPlatform) => {
                sniff_end = SniffEnd::LandedOnPlatform;
                if !sniff_first {
                    // yt-dlp's own failure stands (P25.5), and what the browser saw is the
                    // platform's page: no evidence of the link's.
                    left_to_ytdlp = true;
                    robot_check = false;
                    snapshot = None;
                    own_try = own_before_sniff.take();
                }
                note_event(
                    repo,
                    job_id,
                    "INFO",
                    Some(JobStage::Extract),
                    if sniff_first { "The browser ended on a video platform's page; leaving the choice to yt-dlp" } else { LANDED_NOT_TAKEN },
                );
            }
            Ok(mut bundle) => {
                // An article's embedded posts are not all videos: the first
                // X post in a news247 article was a photo, became the job's
                // video, and sent the job to review while its two real
                // videos were delivered as siblings (P3.13). Ask yt-dlp
                // about each post first; keep the ones it cannot rule out.
                // Every video the browser saw is remembered for this article of the site,
                // then the ones the site shows on its other articles too (a promo, a show, a
                // recommendation) leave the candidates: never the job's video, never queued,
                // only offered (P3.16). An article's sibling job holds a stream or post, not
                // a page of the site.
                let site_memory::SniffScreen { pool, furniture, removed_own } = site_memory::screen_sniff(
                    repo,
                    &orig_url,
                    // The check's address is no address of the article.
                    snapshot.as_ref().filter(|_| !robot_check),
                    &bundle.all_streams,
                    job.parent_job_id.is_some(),
                    |u| omni_browser::sniffer::is_demoted(&bundle.meta, u),
                );
                furniture_urls.extend(furniture.iter().map(|f| f.url.clone()));
                // A video seen outside the article that its text names too is in it (P23.5). Never
                // furniture: a promo put into the text would push the story's own video out.
                let confirmed = wordpress_try::confirm(&mut bundle, &pool, text_named.as_deref().unwrap_or_default());
                text_confirmed = confirmed > 0;
                if text_confirmed {
                    let event = format!("The article's text names {confirmed} video(s) the browser saw (the site's public WordPress interface)");
                    note_event(repo, job_id, "INFO", Some(JobStage::Extract), &event);
                }
                // An unnamed player page (P21.6a) goes through yt-dlp only as this job's
                // video, held for MCR: never queued as a sibling or offered.
                let is_frame = |u: &str| bundle.meta.get(u).is_some_and(|m| m.frame);
                let offered_furniture = offerable_furniture(&furniture, &bundle.meta);
                // No stream on a loopback, private or reserved address is probed, chosen or
                // downloaded (P2.12). Screened before the first probe of any of them.
                // Nothing public left after dropping internal ones: the job ends here, and yt-dlp is
                // not sent to fetch the same address as its fallback.
                let pool = match egress::screen_candidates(pool, egress_allow).await {
                    egress::Screened::Kept { urls, dropped, unreadable } => {
                        if let Err(e) = egress::record_dropped_hosts(repo, job_id, &dropped, unreadable) {
                            warn!("Job #{job_id}: the dropped streams could not be recorded: {e:#}");
                        }
                        urls
                    }
                    egress::Screened::AllInternal { dropped } => return egress::end_job_internal_hosts(repo, job_id, owner, &dropped),
                };
                // This attempt's probes: a link asked by more than one step is asked of yt-dlp once (P18.23).
                let probes = omni_broadcast::downloader::ProbeCache::new();
                let mut streams = without_videoless_posts(repo, engine, &probes, job_id, &pool, &cancel).await;
                if cancel.is_cancelled() {
                    return Ok(());
                }
                // Not one already queued as this job's sibling: it would air twice.
                let (left, queued_emptied) = omni_broadcast::article::remaining_after_queued(&streams, &scan_siblings);
                streams = left;
                // Furniture took the article's own video and no own one is left: a rail or header video is not
                // the article's either (P3.16).
                let (left, dropped_held) =
                    site_memory::leave_nothing_held(removed_own, streams, |u| omni_browser::sniffer::is_demoted(&bundle.meta, u));
                streams = left;
                furniture_urls.extend(dropped_held.iter().cloned());
                refused_held.extend(dropped_held);
                // A video in a card of another article of the site is that article's (P21.5): never
                // this job's, never queued or offered, and refused if yt-dlp's own pick comes to it.
                // Only the job's events list it. Not furniture: the repair ladder, whose videos always
                // wait for MCR, may still recover one marked so by mistake.
                let (own, other_stories) = split_other_stories(streams, &bundle.meta);
                for u in &other_stories {
                    info!("Job #{job_id}: {} belongs to another article; not taken", omni_core::cookies::host_and_path(u));
                    note_event(repo, job_id, "WARN", Some(JobStage::Extract), &format!("Video of another article on the page, not taken: {u}"));
                }
                let only_other_stories = own.is_empty() && !other_stories.is_empty();
                refused_held.extend(other_stories);
                streams = own;
                // Only what is left after the photo-only posts are dropped
                // says the page has a video.
                sniffed_streams = streams.clone();
                frame_streams = streams.iter().filter(|u| is_frame(u)).cloned().collect();
                let primary = if streams.contains(&bundle.primary_stream) {
                    Some(bundle.primary_stream.clone())
                } else {
                    streams.first().cloned()
                };
                // The job's video among the candidates, in the sniffer's rank
                // order: the page's own first, a held one (outside the article,
                // a link outside its body, a contextual list) only when no
                // other exists, and a live platform video never (P1.18). With
                // nothing live this is the first candidate, as the ranking
                // already made it.
                let mut all_live = false;
                let mut all_dead: Option<ErrorCode> = None;
                let mut primary = primary;
                if primary.is_some() {
                    // Every kind of candidate is asked before the primary is decided (P3.15):
                    // a player page or stream that is gone is skipped for the next one, and
                    // no sibling or offer is planned until the primary is confirmed. With the
                    // sniffer's own session, as the download would have it.
                    let cands = omni_broadcast::downloader::sniffed_cands(&streams, |u| omni_browser::sniffer::is_demoted(&bundle.meta, u));
                    // The candidates were asked with the sniffer's referer: the repair ladder
                    // does not retry them with it again.
                    sniff_referer = Some(bundle.referer.clone());
                    let session = &bundle;
                    let choice = omni_broadcast::downloader::choose_primary(&cands, omni_broadcast::downloader::MAX_LIVE_PROBES, |u| {
                        let cancel = &cancel;
                        let probes = &probes;
                        // The article site's cookies never go to an unnamed player's host (P21.6a).
                        let cookies = frame_cookies(is_frame(&u), session.cookies.as_deref());
                        let referer = stream_referer(session, &u);
                        async move {
                            tokio::select! {
                                p = engine.probe_candidate(probes, job_id, &u, Some(referer), Some(&session.user_agent), cookies) => p,
                                _ = cancel.cancelled() => omni_broadcast::downloader::Probe::Unknown,
                            }
                        }
                    })
                    .await;
                    use omni_broadcast::downloader::Choice;
                    let (live, dead) = match choice {
                        Choice::Primary { url, live, dead } => {
                            primary = Some(url);
                            (live, dead)
                        }
                        Choice::AllLive { live } => {
                            all_live = true;
                            primary = None;
                            (live, Vec::new())
                        }
                        Choice::AllDead { code, live } => {
                            all_dead = Some(code);
                            primary = None;
                            (live, Vec::new())
                        }
                        Choice::Nothing => (Vec::new(), Vec::new()),
                    };
                    for l in &live {
                        info!("Job #{job_id}: {} is live; not taken", omni_core::cookies::host_and_path(l));
                        note_event(repo, job_id, "INFO", Some(JobStage::Extract), &format!("Live stream skipped: {l}"));
                    }
                    for d in &dead {
                        if is_frame(d) && !bundle.frame_of.contains_key(d) {
                            info!("Job #{job_id}: yt-dlp cannot read the player page {}", omni_core::cookies::host_and_path(d));
                            note_event(repo, job_id, "INFO", Some(JobStage::Extract), &format!("yt-dlp cannot read the article's player page: {d}"));
                            continue;
                        }
                        info!("Job #{job_id}: {} is gone; not taken", omni_core::cookies::host_and_path(d));
                        // A warning on the desk, so a video wrongly read as gone is seen.
                        note_event(repo, job_id, "WARN", Some(JobStage::Extract), &format!("Video that is gone skipped: {d}"));
                    }
                    streams.retain(|u| !live.contains(u) && !dead.contains(u));
                    if cancel.is_cancelled() {
                        return Ok(());
                    }
                }
                // The page's own file of its Dailymotion video is only that video's fallback
                // (P21.7): never queued or offered beside it.
                frame_page = unread_frame_page(primary.as_deref(), &frame_streams, &bundle.frame_of);
                frame_pages = bundle.players.frame_pages.clone();
                page_asked_ads = bundle.players.video_ads;
                if let Some(p) = &primary {
                    streams = without_fallbacks(streams, p, &bundle.meta);
                    streams = without_other_frames(streams, p, &bundle.meta);
                }
                // The site's furniture is offered to MCR whatever the job takes; when the job
                // queues the article's siblings they write the offered list first, so then
                // it is done after them.
                if primary.is_none() {
                    omni_broadcast::article::offer_site_wide(repo, &job, &offered_furniture);
                }
                match primary {
                    Some(primary) => {
                        // Found: no fallback even when this download fails. yt-dlp's own pick is
                        // the promo clip the browser was asked to avoid; a retry or review beats it.
                        sniff_end = SniffEnd::Found;
                        // The yt-dlp attempt may have found every scanned video already
                        // queued; the browser found one more, so a failure from here is
                        // that video's own and gets the assessment and the ladder.
                        siblings_hold_the_rest = false;
                        info!("Job #{job_id}: sniffer found {}", omni_core::cookies::host_and_path(&primary));
                        note_event(repo, job_id, "INFO", Some(JobStage::Extract), &format!("Sniffed stream: {primary}"));
                        let mut retry_job = job.clone();
                        if !still_ours(repo, job_id, owner) {
                            warn!("Job #{job_id}: no longer ours; not queuing the article's other videos");
                            return Ok(());
                        }
                        // One video in several files is one video: never a sibling or an offer of itself.
                        let streams = omni_broadcast::article::without_alternatives(&streams, &primary, &bundle.players.alternatives);
                        let facts = article_facts(engine, &probes, &retry_job, &primary, &streams, PageLook::of(&bundle), &cancel).await;
                        if cancel.is_cancelled() || !still_ours(repo, job_id, owner) {
                            warn!("Job #{job_id}: no longer ours; not queuing the article's other videos");
                            return Ok(());
                        }
                        omni_broadcast::article::queue_article_siblings(repo, owner, &mut retry_job, &primary, &streams, &facts);
                        omni_broadcast::article::offer_site_wide(repo, &retry_job, &offered_furniture);
                        // Whether a video taken from an unnamed player page waits for MCR is judged
                        // from the evidence (P28.2).
                        let primary_is_frame = is_frame(&primary);
                        // A stream its frame asked for is judged by the player's page, not by the
                        // server the stream is on, which other sites' players share (P22.3).
                        let player_page = bundle.frame_of.get(&primary).unwrap_or(&primary).clone();
                        let player = primary_is_frame.then_some(PlayerSeen { page: &player_page, stream: &primary, pages: &frame_pages, players: &bundle.players, furniture: &furniture_urls });
                        let Some(delivery) = sniffed_delivery(repo, job_id, owner, &repair.cfg, player) else {
                            warn!("Job #{job_id}: no longer ours; not downloading the player's stream");
                            return Ok(());
                        };
                        held_frame_host = delivery.host.clone();
                        let referer = stream_referer(&bundle, &primary).to_string();
                        if primary_is_frame {
                            mark_from_player(repo, job_id, owner);
                        }
                        retry_job.url = primary;
                        // The article's own video may be an album whose first item is a photo (P25.2).
                        let mut album_unread = None;
                        if let Some(post) = omni_core::urlnorm::instagram_post(&retry_job.url) {
                            let Some(album) = take_album_videos(repo, engine, &probes, owner, &mut retry_job, &post, None, &cancel).await else {
                                return Ok(());
                            };
                            has_post_items |= is_platform && album.read;
                            album_unread = album.unread;
                        }
                        sniff_referer = Some(referer.clone());
                        if !repo.set_stage(job_id, owner, JobStage::Download)? {
                            warn!("Job #{job_id}: no longer ours; not downloading the sniffed stream");
                            return Ok(());
                        }
                        process_result = engine
                            .process_job_mode(
                                retry_job,
                                owner,
                                Some(&referer),
                                Some(&bundle.user_agent),
                                frame_cookies(primary_is_frame, bundle.cookies.as_deref()),
                                Some(cancel.clone()),
                                delivery.mode,
                            )
                            .await;
                        delivery.settle(repo, job_id, owner, &process_result);
                        process_result = or_albums_failure(process_result, album_unread);
                    }
                    None if all_dead.is_some() => {
                        // Every video the browser found is gone: the job ends as a failed
                        // download with that code would, so the page assessment and the repair
                        // ladder see it as before. yt-dlp's own pick is not tried.
                        let code = all_dead.unwrap_or(ErrorCode::NoStreamFound);
                        sniff_end = SniffEnd::AllDead;
                        note_event(
                            repo,
                            job_id,
                            "ERROR",
                            Some(JobStage::Extract),
                            &format!("Every video the browser found is gone ({})", code.as_str()),
                        );
                        process_result = Err(anyhow::anyhow!("{}: every video the browser found is gone", code.as_str())
                            .context(code.as_str()));
                    }
                    None if all_live => {
                        sniff_end = SniffEnd::AllLive;
                        process_result = Err(every_video_is_live(repo, job_id)?);
                    }
                    None if queued_emptied => {
                        sniff_end = SniffEnd::SiblingsHoldTheRest;
                        siblings_hold_the_rest = true;
                        note_event(
                            repo,
                            job_id,
                            "ERROR",
                            Some(JobStage::Extract),
                            "The page's remaining videos are already queued as this job's siblings",
                        );
                        process_result = Err(anyhow::anyhow!(
                            "{}: the page's remaining videos are already queued as siblings",
                            ErrorCode::NoStreamFound.as_str()
                        )
                        .context(ErrorCode::NoStreamFound.as_str()));
                    }
                    None if only_other_stories => {
                        // Every video the browser found is another article's (P21.5). yt-dlp's own pick
                        // is not asked: on such a page it is the same card video under this article's
                        // title. The job goes to review as any NO_STREAM_FOUND.
                        sniff_end = SniffEnd::OtherStories;
                        note_event(
                            repo,
                            job_id,
                            "ERROR",
                            Some(JobStage::Extract),
                            "The only videos on this page belong to other articles",
                        );
                        process_result = Err(anyhow::anyhow!(
                            "{}: the only videos on the page belong to other articles",
                            ErrorCode::NoStreamFound.as_str()
                        )
                        .context(ErrorCode::NoStreamFound.as_str()));
                    }
                    None if site_memory::ends_on_furniture(&furniture, &streams) => {
                        // What the page showed is the site's own furniture (P3.16): no video for
                        // this job. yt-dlp's own pick is asked next (it is refused if it is the same
                        // promo), and a failure after that is assessed and repaired as any other.
                        sniff_end = SniffEnd::SiteWide;
                        note_event(
                            repo,
                            job_id,
                            "ERROR",
                            Some(JobStage::Extract),
                            "The only videos on this page are ones the site shows on its other articles",
                        );
                        process_result = Err(anyhow::anyhow!(
                            "{}: the only videos on the page are ones the site shows on its other articles",
                            ErrorCode::NoStreamFound.as_str()
                        )
                        .context(ErrorCode::NoStreamFound.as_str()));
                    }
                    None => {
                        sniff_end = SniffEnd::PostsHaveNoVideo;
                        note_event(
                            repo,
                            job_id,
                            "ERROR",
                            Some(JobStage::Extract),
                            "The page's embedded posts have no video (photos or text only)",
                        );
                        process_result = Err(anyhow::anyhow!(
                            "{}: the page's embedded posts have no video",
                            ErrorCode::NoStreamFound.as_str()
                        )
                        .context(ErrorCode::NoStreamFound.as_str()));
                    }
                }
            }
            Err(sniff_err) => {
                let busy = browsers_busy(&sniff_err);
                if busy {
                    warn!("Job #{job_id}: no browser was free for the sniff: {sniff_err}");
                    note_event(
                        repo,
                        job_id,
                        "WARN",
                        Some(JobStage::Extract),
                        &format!("Every browser was busy; the page is read again later: {sniff_err}"),
                    );
                } else {
                    warn!("Job #{job_id}: sniffer found nothing: {sniff_err}");
                    note_event(
                        repo,
                        job_id,
                        "ERROR",
                        Some(JobStage::Extract),
                        &format!("Sniffer found no stream: {sniff_err}"),
                    );
                }
                sniff_saw_nothing = sniff_saw_nothing_in(&sniff_err);
                kept_passing = !sniff_first && sniff_saw_nothing && process_result.as_ref().is_err_and(|e| may_pass(classify_pipeline_error(e)));
                let previous = std::mem::replace(&mut process_result, Ok(omni_broadcast::pipeline::RunOutcome::Delivered));
                let (end, result) = after_sniff_error(previous, sniff_err);
                sniff_end = end;
                process_result = result;
                if end == SniffEnd::Error {
                    own_try = own_before_sniff.take();
                }
            }
        }
    }

    // yt-dlp has no extractor for the article's unnamed player and its frame asked for no
    // stream: the player's page is opened by itself, once, with the article as referer
    // (P22.3). Whatever it plays is judged by that player's host, as its frame's would be.
    if let Some(page) = frame_page.take().filter(|_| {
        !cancel.is_cancelled() && process_result.as_ref().is_err_and(|e| classify_pipeline_error(e) == ErrorCode::UnsupportedUrl)
    }) {
        note_event(repo, job_id, "INFO", Some(JobStage::Extract), "yt-dlp cannot read the article's player; opening the player's own page");
        let Some(look) = until_cancelled(&cancel, StreamSniffer::extract_frame(&page, &orig_url, 15)).await else {
            return Ok(());
        };
        let found = match look.media {
            Ok(m) => match egress::screen_candidates(m.all_streams.clone(), egress_allow).await {
                egress::Screened::Kept { urls, .. } => urls.into_iter().next().map(|u| (u, m)),
                egress::Screened::AllInternal { .. } => None,
            },
            Err(e) => {
                info!("Job #{job_id}: the player's own page gave no stream: {e}");
                None
            }
        };
        if let Some((stream, seen)) = found {
            let mut again = job.clone();
            // The name this run may have given it (1 -> 1A).
            if let Ok(Some(row)) = repo.get_job(job_id) {
                (again.index_str, again.slug) = (row.index_str, row.slug);
            }
            note_event(repo, job_id, "INFO", Some(JobStage::Extract), &format!("The player's own page plays: {stream}"));
            let mut players = seen.players.clone();
            players.video_ads |= page_asked_ads;
            let player = PlayerSeen { page: &page, stream: &stream, pages: &frame_pages, players: &players, furniture: &furniture_urls };
            let Some(delivery) = sniffed_delivery(repo, job_id, owner, &repair.cfg, Some(player)) else {
                warn!("Job #{job_id}: no longer ours; not downloading the player's stream");
                return Ok(());
            };
            held_frame_host = delivery.host.clone();
            frame_streams.push(stream.clone());
            again.url = stream;
            mark_from_player(repo, job_id, owner);
            if !repo.set_stage(job_id, owner, JobStage::Download)? {
                warn!("Job #{job_id}: no longer ours; not downloading the player's stream");
                return Ok(());
            }
            process_result = engine
                .process_job_mode(again, owner, Some(&page), Some(&seen.user_agent), frame_cookies(true, None), Some(cancel.clone()), delivery.mode)
                .await;
            delivery.settle(repo, job_id, owner, &process_result);
        } else {
            note_event(repo, job_id, "WARN", Some(JobStage::Extract), "The player's own page showed no video either");
        }
    }

    // The browser, asked first, found no video: yt-dlp's own pick, as it would have
    // been taken before. Its result takes the error handling below; the sniff's
    // snapshot stays as evidence. Not after a live stream, siblings that hold the
    // rest, a cancel or a lost lease.
    let end = if lost_lease(&process_result) {
        SniffEnd::LeaseLost
    } else if cancel.is_cancelled() {
        SniffEnd::Cancelled
    } else {
        sniff_end
    };
    // A link the browser opened as a photo (P15.5) has no video for yt-dlp either.
    if falls_back_to_ytdlp(sniff_first, end) && !is_photo_failure(&process_result) {
        // The browser read the article and found no video, and yt-dlp's generic scan
        // lists several raw videos: they are the page's other stories' (P21.6b), so
        // entry 1 is not taken, nor offered to MCR. The events list them.
        let refused = if end == SniffEnd::Error {
            generic_playlist_refused(sniff_saw_nothing, deferred_scan.as_ref())
        } else {
            None
        };
        if let Some(n) = refused {
            warn!("Job #{job_id}: yt-dlp's generic scan lists {n} videos the browser did not find; none is taken");
            note_event(
                repo,
                job_id,
                "ERROR",
                Some(JobStage::Extract),
                &format!("yt-dlp's generic scan lists {n} videos the browser did not find in the article; none is taken"),
            );
            for u in deferred_scan.as_ref().map(|s| s.videos.as_slice()).unwrap_or_default().iter().take(10) {
                note_event(
                    repo,
                    job_id,
                    "INFO",
                    Some(JobStage::Extract),
                    &format!("Video of yt-dlp's generic scan not taken: {}", log_addr(u)),
                );
            }
            process_result = Err(anyhow::anyhow!(
                "{}: the page's generic video list is not the article's",
                ErrorCode::NoStreamFound.as_str()
            )
            .context(ErrorCode::NoStreamFound.as_str()));
        } else {
            note_event(repo, job_id, "INFO", Some(JobStage::Extract), "The browser found no video; trying yt-dlp's own pick");
            if !repo.set_stage(job_id, owner, JobStage::Download)? {
                warn!("Job #{job_id}: no longer ours; not trying yt-dlp's own pick");
                return Ok(());
            }
            // The login guard is the attempt's to make again; two for one job would drop the new one.
            _login_guard = None;
            let scan = deferred_scan.take().unwrap_or_default();
            match ytdlp_attempt(repo, engine, owner, &mut job, &cancel, &orig_url, &scan_siblings, scan, page_referer.clone(), snapshot.as_ref().and_then(|s| s.final_url.as_deref()), &refused_held, egress_allow).await? {
                None => return Ok(()),
                Some(a) => {
                    page_referer = a.page_referer;
                    siblings_hold_the_rest = a.siblings_hold_the_rest;
                    fallback_refused = Some(a.only_furniture);
                    furniture_urls.extend(a.furniture_urls);
                    login_site = a.login_site;
                    _login_guard = a.login_guard;
                    own_try = nightly_rung::OwnAttempt::of(a.downloaded, page_referer.clone(), &a.result);
                    process_result = a.result;
                }
            }
        }
    }

    // The usual way ended without a video: the ones the article's own text names (P23.5).
    let story_tried = text_confirmed && end == SniffEnd::Found;
    if may_ask_text && !story_tried && !siblings_hold_the_rest && !cancel.is_cancelled() && !lost_lease(&process_result) && wordpress_try::found_no_video(&process_result) {
        let named = match text_named.take() {
            Some(named) => named,
            None => match wordpress_try::read_text(repo, &*repair.env, job_id, &orig_url, &cancel).await {
                Some(named) => named,
                None => return Ok(()),
            },
        };
        let named = named.into_iter().filter(|u| !other_cards.iter().any(|c| wordpress_try::same_video(c, u))).collect();
        let take = wordpress_try::Take {
            repo,
            engine,
            owner,
            url: &orig_url,
            // The check's address is no address of the article.
            snapshot: snapshot.as_ref().filter(|_| !robot_check),
            egress_allow,
            cancel: &cancel,
        };
        match wordpress_try::take_articles_video(&take, &job, named, &mut furniture_urls).await? {
            Taken::Stop => return Ok(()),
            Taken::Nothing => {}
            Taken::Done(result) => (process_result, kept_passing) = (result, false),
            Taken::Failed(failure) => {
                text_failure = Some(failure);
                own_try = wordpress_try::leave_siblings_alone(repo, job_id, &orig_url, own_try, &mut furniture_urls)?;
            }
        }
    }

    if lost_lease(&process_result) {
        warn!("Job #{job_id}: no longer ours; nothing more to do");
        return Ok(());
    }

    // The site's robot check stood in the article's place and nothing else named a video (P23.5).
    if robot_check
        && text_failure.is_none()
        && process_result.as_ref().is_err_and(|e| {
            use ErrorCode::*;
            // A failure kept for its retries (P25.5) too: nobody saw the page, so nobody may say it has no video.
            kept_passing || matches!(classify_pipeline_error(e), NoStreamFound | UnsupportedUrl | Http403 | PipelineFailed)
        })
    {
        // A refusal (403) may pass, as everywhere: its retries come first.
        if let Some(e) = process_result.as_ref().err().filter(|e| classify_pipeline_error(e) == ErrorCode::Http403) {
            let ours = !cancel.is_cancelled() && still_ours(repo, job_id, owner);
            if ours && retry_by_policy(repo, engine, job_id, owner, ErrorCode::Http403, &readable_cause(e))? {
                return Ok(());
            }
        }
        return finish_site_check(repo, job_id, owner, &orig_url, &cancel);
    }

    match process_result {
        Ok(omni_broadcast::pipeline::RunOutcome::Held) => {
            // Made and checked, but held for MCR (P10.5): nothing was delivered.
            park_held(repo, job_id, owner, held_frame_host.as_deref())?;
            Ok(())
        }
        Ok(omni_broadcast::pipeline::RunOutcome::ClipWait(wait)) => {
            // The site gave its video; the desk chooses what of it goes to Dalet (P23.3).
            let ours = finish_clip_wait(repo, job_id, owner, &wait)?;
            if ours && !cancel.is_cancelled() && job.parent_job_id.is_none() && !locker_direct {
                note_site_outcome(repo, health, job_id, &orig_url, SiteOutcome::Success);
            }
            Ok(())
        }
        Ok(omni_broadcast::pipeline::RunOutcome::Delivered) => {
            // The row keeps the `file_path` the delivery recorded.
            let done = repo.finish(job_id, owner, JobStatus::Completed, None, None, None)?;
            if done && !cancel.is_cancelled() {
                // An article's sibling job holds a sniffed stream or post,
                // not a page of the site: it says nothing about the site.
                // Nor does a file-locker share (P11.15a2).
                if job.parent_job_id.is_none() && !locker_direct {
                    note_site_outcome(repo, health, job_id, &orig_url, SiteOutcome::Success);
                }
            }
            Ok(())
        }
        Err(e) => {
            // The classified code decides whether waiting could possibly help
            // (plan P1.9). Retrying a deleted video burns worker slots and
            // delays telling the journalist their link is dead; retrying a
            // dropped connection usually just works.
            let mut code = classify_pipeline_error(&e);
            // The video was made and verified, and waits for the watchfolder (P11.2a).
            if wait_for_watchfolder(repo, engine, job_id, owner, code)? {
                return Ok(());
            }
            let mut message = readable_cause(&e);

            // The full context chain, which carries each stage's stderr tail,
            // into the job's own timeline (plan P6.1). `error_message` is the
            // one line the MCR card shows; this is what an engineer needs an
            // hour later, and putting it on the job means it survives log
            // rotation and does not require finding the right file.
            let diagnostic: String = diagnostic_chain(&e).chars().take(8192).collect();
            let _ = repo.record_event(job_id, "DEBUG", None, &diagnostic);

            // A photo ends here (P15.5): before the retry, the page's second look and the repair ladder.
            if finish_photo(repo, job_id, owner, code, &message)? {
                return Ok(());
            }

            // The page's failure is final, but the article's video by its text may still come (P23.5).
            if let Some((passing, why)) = text_failure.as_ref().filter(|(c, _)| waits_for_text(*c, code, kept_passing)) {
                if retry_by_policy(repo, engine, job_id, owner, *passing, why)? {
                    return Ok(());
                }
            }
            if !retry_by_policy(repo, engine, job_id, owner, code, &message)? {
                // Its retries are over, and the browser saw no video: that is the answer (P25.5).
                if kept_passing {
                    (code, message) = (ErrorCode::NoStreamFound, readable_cause(&no_video_in_page()));
                }
                // yt-dlp could not read the job's own link: one try with its
                // nightly build (P18.8), before the page's second look and the
                // repair ladder. A video it made ends the job here.
                let own = own_try.take().filter(|_| !locker_direct);
                let site = job.parent_job_id.is_none().then_some(orig_url.as_str());
                let store = engine.ytdl_live_bin().map(nightly_rung::BinNightly::new);
                let rerun = |own: nightly_rung::OwnAttempt, exe: std::path::PathBuf| {
                    let cancel = cancel.clone();
                    async move {
                        engine
                            .process_job_with_ytdl(
                                &exe,
                                own.job,
                                owner,
                                own.referer.as_deref(),
                                None,
                                None,
                                Some(cancel),
                                omni_broadcast::pipeline::DeliveryMode::Deliver,
                            )
                            .await
                    }
                };
                let store = store.as_ref().map(|s| s as &dyn nightly_rung::NightlyStore);
                if nightly_try(repo, engine, health, owner, job_id, &cancel, code, own, nightly_rung::rung(), store, site, rerun).await? {
                    return Ok(());
                }
                // MANUAL_DOWNLOAD is not a failure, it is a different workflow.
                let status = match code {
                    ErrorCode::ManualDownload => JobStatus::ManualDownload,
                    _ => JobStatus::RequiresReview,
                };
                // A page that gave no video: what did it show (P10.2)? May
                // name a more exact code, and may look at the page again.
                let original = code;
                if is_web
                    && matches!(code, ErrorCode::NoStreamFound | ErrorCode::UnsupportedUrl | ErrorCode::Http403)
                    && !omni_broadcast::downloader::is_video_platform(&orig_url)
                    && !siblings_hold_the_rest
                    && !left_to_ytdlp
                    && !robot_check
                {
                    // An unnamed player page that failed says nothing of the page's own video (P21.6a).
                    let page_streams = frame_free(&sniffed_streams, &frame_streams);
                    let page = FailedPage {
                        url: &orig_url,
                        mode: repair_mode,
                        snapshot: snapshot.take(),
                        sniffed_streams: &page_streams,
                        original: code,
                        named_by_site: site_named_video(page_referer.is_some(), scanned_videos),
                    };
                    let (exact, line, seen) = assess_failed_page(repo, owner, job_id, &cancel, page).await;
                    code = exact;
                    if let Some(line) = line {
                        message = line;
                    }
                    snapshot = seen;
                }
                let wants_evidence = |code: ErrorCode| {
                    matches!(original, ErrorCode::NoStreamFound | ErrorCode::UnsupportedUrl | ErrorCode::Http403)
                        || matches!(
                            code,
                            ErrorCode::DrmProtected
                                | ErrorCode::NoVideoOnPage
                                | ErrorCode::VideoUnresolved
                                | ErrorCode::RepairExhausted
                        )
                };

                // The page showed a video the normal path could not resolve:
                // the repair ladder (P10.11a). Only here, only for a web page,
                // only with repair on; a held video waits for MCR.
                let tried = repair::Tried::of(&job, &orig_url, page_referer.as_deref(), &sniffed_streams, sniff_referer.as_deref());
                // Never for a file-locker share: its link is not a page (P11.15a2).
                let ladder = if siblings_hold_the_rest || locker_direct || post_item || has_post_items || left_to_ytdlp {
                    None
                } else if !robot_check {
                    repair::after_failure_with(repair, &job, owner, &orig_url, code, &snapshot, tried, furniture_urls.clone(), &cancel).await
                } else {
                    // Behind a robot check the page is not opened again (P23.5).
                    None
                };
                if let Some(ladder) = ladder {
                    match &ladder {
                        repair::LadderResult::ShadowFound { verified } => {
                            info!("Job #{job_id}: repair (shadow) verified {} video(s); the job ends as before", verified.len())
                        }
                        repair::LadderResult::Held { recipe_hash } => {
                            info!("Job #{job_id}: a repaired video is held for MCR (recipe {})", &recipe_hash[..recipe_hash.len().min(8)])
                        }
                        repair::LadderResult::Delivered { recipe_hash } => {
                            info!("Job #{job_id}: a repaired video was delivered without approval (trusted recipe {})", &recipe_hash[..recipe_hash.len().min(8)])
                        }
                        repair::LadderResult::Parked { recipe_hash } => {
                            info!("Job #{job_id}: a repaired video waits for the watchfolder (trusted recipe {})", &recipe_hash[..recipe_hash.len().min(8)])
                        }
                        _ => {}
                    }
                    match repair::disposition(&ladder, repair_mode, repair.cfg.budget) {
                        repair::Disposition::Held => {
                            if let Some(snap) = &snapshot {
                                if wants_evidence(code) && still_ours(repo, job_id, owner) {
                                    save_page_evidence(repo, evidence_dir, job_id, snap).await;
                                }
                            }
                            // Waiting, not failed: no site-health record.
                            finish_held(repo, job_id, owner)?;
                            return Ok(());
                        }
                        repair::Disposition::Delivered => {
                            // Delivered by the pipeline; the worker completes the job. No failure is recorded.
                            finish_delivered(repo, job_id, owner)?;
                            return Ok(());
                        }
                        repair::Disposition::ClipWait(wait) => {
                            // Found, and long (P23.3): waiting, not failed, no site-health record.
                            finish_clip_wait(repo, job_id, owner, &wait)?;
                            return Ok(());
                        }
                        repair::Disposition::Parked => {
                            // A trusted recipe's video waits for the watchfolder (P11.2a); its
                            // automatic-delivery marker stays for the delivery after the wait.
                            if !wait_for_watchfolder(repo, engine, job_id, owner, ErrorCode::DeliveryFailed)? {
                                warn!("Job #{job_id}: the repaired video was to wait for the watchfolder, but the job is no longer ours");
                            }
                            return Ok(());
                        }
                        repair::Disposition::Lost => {
                            warn!("Job #{job_id}: no longer ours; nothing more to do");
                            return Ok(());
                        }
                        repair::Disposition::Finish { code: c, message: m } => {
                            code = c;
                            message = m;
                        }
                        // The model said why nothing can be resolved: MCR reads it on the card.
                        repair::Disposition::Annotate(reason) => message = repair::annotate(&message, &reason),
                        repair::Disposition::Unchanged => {}
                    }
                }

                // The article does have a video, which failed: that says more than "none here" (P23.5).
                if let Some((c, why)) = text_failure.take().filter(|_| wordpress_try::says_little(code)) {
                    (code, message) = (c, why);
                }
                // Nothing more is written for a job that is no longer ours.
                if !cancel.is_cancelled() && still_ours(repo, job_id, owner) {
                    let hint_url = if locker_direct { sent_link.as_str() } else { login_site.as_deref().unwrap_or(&job.url) };
                    note_event(repo, job_id, "ERROR", None, &review_hint(repo, job_id, code, hint_url));
                }
                // Only the job's owner writes evidence: a job MCR cancelled
                // or the reaper gave away has no business leaving a file.
                if let Some(snap) = &snapshot {
                    if wants_evidence(code) && !cancel.is_cancelled() && still_ours(repo, job_id, owner) {
                        save_page_evidence(repo, evidence_dir, job_id, snap).await;
                    }
                }
                let done = repo.finish(
                    job_id,
                    owner,
                    status,
                    Some(code.as_str()),
                    Some(&message),
                    None,
                )?;
                // Site health (P10.3): only a finished job, and only the
                // codes that say something about the site, not this page.
                // A repair that ran out of time counts as the unresolved video it was.
                let site_code = repair::site_code(code);
                // A platform's extractor may have broken: an early yt-dlp update (P11.4d).
                // A file-locker share says nothing about a site or a platform's extractor (P11.15a2).
                let done_for_site = done && !locker_direct;
                note_extraction_trouble(repo, canary, done_for_site, cancel.is_cancelled(), &orig_url, site_code.as_str());
                if site_failure_counts(done_for_site, cancel.is_cancelled(), job.parent_job_id.is_some(), furniture_only_end(pick_refused, end, fallback_refused), site_code.as_str())
                {
                    let noted = note_site_outcome(
                        repo,
                        health,
                        job_id,
                        &orig_url,
                        SiteOutcome::SiteFailure(site_code.as_str().to_string()),
                    );
                    // A site that just started failing: look at its recent
                    // articles in the background (P10.4). Never awaited here.
                    if let Some((domain, before, after)) = noted {
                        if canary::should_trigger(repair_mode, before, after) {
                            canary.trigger(&domain);
                        }
                    }
                }
            }
            Ok(())
        }
    }
}

/// The nightly build's one try for a job whose own link yt-dlp could not read
/// (P18.8, [`nightly_rung`]), with `rerun` as its download with that yt-dlp.
/// `true`: the job was settled here (its video was made, or it is no longer
/// ours, was cancelled, or waits for the watchfolder); `false`: no try, or it
/// did not help, and the job ends as it would have. `rung` is the daemon's
/// [`nightly_rung::rung`] (tests give their own). `store` is `None` when
/// `config.json` names a `ytdl_path`; `site` is the link a success counts for
/// in site health (none for an article's sibling).
pub(crate) async fn nightly_try<F, Fut>(
    repo: &Repository,
    engine: &BroadcastEngine,
    health: &HealthState,
    owner: &str,
    job_id: i64,
    cancel: &CancellationToken,
    code: ErrorCode,
    own: Option<nightly_rung::OwnAttempt>,
    rung: &nightly_rung::Rung,
    store: Option<&dyn nightly_rung::NightlyStore>,
    site: Option<&str>,
    rerun: F,
) -> Result<bool>
where
    F: FnOnce(nightly_rung::OwnAttempt, std::path::PathBuf) -> Fut,
    Fut: Future<Output = Result<omni_broadcast::pipeline::RunOutcome>>,
{
    let (Some(own), Some(store)) = (own, store) else { return Ok(false) };
    // Automatic yt-dlp updates off: a fixed yt-dlp, no nightly build downloaded or run.
    if !engine.nightly_ytdl_try() || cancel.is_cancelled() || !nightly_rung::eligible(code, &own) || nightly_rung::already_tried(repo, job_id) {
        return Ok(false);
    }
    if !repo.set_stage(job_id, owner, JobStage::Download)? {
        warn!("Job #{job_id}: no longer ours; no nightly yt-dlp try");
        return Ok(true);
    }
    let url = own.job.url.clone();
    let tried = nightly_rung::second_try(repo, rung, store, job_id, &url, chrono::Utc::now(), |exe| rerun(own, exe)).await;
    match tried {
        None => Ok(false),
        Some(Ok(omni_broadcast::pipeline::RunOutcome::Held)) => {
            finish_held(repo, job_id, owner)?;
            Ok(true)
        }
        Some(Ok(omni_broadcast::pipeline::RunOutcome::ClipWait(wait))) => {
            if finish_clip_wait(repo, job_id, owner, &wait)? && !cancel.is_cancelled() {
                if let Some(url) = site {
                    note_site_outcome(repo, health, job_id, url, SiteOutcome::Success);
                }
            }
            Ok(true)
        }
        Some(Ok(omni_broadcast::pipeline::RunOutcome::Delivered)) => {
            if finish_delivered(repo, job_id, owner)? && !cancel.is_cancelled() {
                if let Some(url) = site {
                    note_site_outcome(repo, health, job_id, url, SiteOutcome::Success);
                }
            }
            Ok(true)
        }
        Some(Err(e)) => {
            if e.downcast_ref::<omni_broadcast::pipeline::LeaseLost>().is_some() || cancel.is_cancelled() {
                warn!("Job #{job_id}: no longer ours or cancelled after the nightly yt-dlp try; nothing more to do");
                return Ok(true);
            }
            // Its video was made and verified, and waits for the watchfolder (P11.2a).
            wait_for_watchfolder(repo, engine, job_id, owner, classify_pipeline_error(&e))
        }
    }
}

/// A job that ended for good on a platform with an extraction code counts
/// towards an early yt-dlp update (P11.4d). Only a job this worker finished
/// and nobody cancelled; never waits, never changes the job's outcome.
pub(crate) fn note_extraction_trouble(
    repo: &Repository,
    canary: &canary::CanaryEnv,
    done: bool,
    cancelled: bool,
    url: &str,
    code: &str,
) -> bool {
    if !done || cancelled {
        return false;
    }
    canary.early_ytdl().is_some_and(|early| early.note_job_failure(repo, url, code, chrono::Utc::now()))
}

/// Fold a finished job into its site's health (plan P10.3). Bookkeeping only:
/// a database error is a warning and never changes the job's outcome.
fn note_site_outcome(
    repo: &Repository,
    health: &HealthState,
    job_id: i64,
    url: &str,
    outcome: SiteOutcome,
) -> Option<(String, SiteState, SiteState)> {
    let is_platform = omni_broadcast::downloader::is_video_platform(url);
    let domain = omni_core::site_health::site_for_job(url, is_platform)?;
    match repo.record_site_outcome(&domain, outcome) {
        Ok((before, after)) => {
            if before != after {
                let line = match (after, repo.get_site(&domain)) {
                    (SiteState::Healthy, _) => format!("Site {domain} is healthy again"),
                    (state, Ok(Some(row))) => format!(
                        "Site {domain} is now {} ({} failures in a row)",
                        state.as_str(),
                        row.consecutive_fail
                    ),
                    (state, _) => format!("Site {domain} is now {}", state.as_str()),
                };
                info!("Job #{job_id}: {line}");
                let _ = repo.record_event(job_id, "INFO", None, &line);
            }
            omni_core::site_health::refresh_health(repo, health);
            Some((domain, before, after))
        }
        Err(e) => {
            warn!("Job #{job_id}: site health for {domain} not recorded: {e:#}");
            None
        }
    }
}

/// Whether to open the page again with the diagnostic recorders: only when
/// repair is on, for a page (not a platform post), and when the passive look
/// proved nothing (no snapshot at all, weak or none).
fn should_diagnose(mode: RepairMode, passive: Option<EvidenceClass>, is_platform: bool) -> bool {
    mode != RepairMode::Off
        && !is_platform
        && passive.is_none_or(|c| matches!(c, EvidenceClass::Weak | EvidenceClass::None))
}

/// The code and the one-line reason (Greek, for the MCR card) a page's
/// evidence gives a job that failed with `original`. `None` for the line
/// keeps the existing cause text. A "no video" verdict needs the diagnostic
/// run; without it the original code stands, as it does for a weak page.
fn evidence_code(original: ErrorCode, ev: &Evidence) -> (ErrorCode, Option<String>) {
    match ev.class {
        EvidenceClass::Protected => {
            let system = ev.signals.iter().find_map(|s| s.strip_prefix("eme:")).unwrap_or("DRM");
            (ErrorCode::DrmProtected, Some(format!("Το βίντεο έχει DRM ({system})")))
        }
        EvidenceClass::LoginWall => (ErrorCode::LoginRequired, None),
        EvidenceClass::GeoBlocked => (ErrorCode::GeoBlocked, None),
        EvidenceClass::Strong => (
            ErrorCode::VideoUnresolved,
            Some(format!("Βρέθηκε βίντεο στη σελίδα ({}) αλλά δεν κατέβηκε", ev.signals.join(", "))),
        ),
        EvidenceClass::None if ev.diagnosed => {
            (ErrorCode::NoVideoOnPage, Some("Δεν βρέθηκε βίντεο ούτε στον δεύτερο έλεγχο".to_string()))
        }
        EvidenceClass::None | EvidenceClass::Weak => (original, None),
    }
}

/// The card's line (Greek) for a page whose article has an unnamed player
/// that gave no video (P21.6d): it names at most three of its hosts. Only for
/// a job that ends with no video found and no more exact line, or with the
/// diagnostic run's "no video" line. `None` otherwise.
fn frame_player_line_el(code: ErrorCode, line: Option<&str>, hosts: &[String]) -> Option<String> {
    let fits = match code {
        ErrorCode::NoVideoOnPage => true,
        ErrorCode::NoStreamFound | ErrorCode::UnsupportedUrl => line.is_none(),
        _ => false,
    };
    if hosts.is_empty() || !fits {
        return None;
    }
    Some(format!(
        "Το άρθρο έχει player βίντεο από {} που δεν διαβάστηκε αυτόματα. Ανοίξτε τον σύνδεσμο και ελέγξτε το βίντεο· αν είναι το σωστό, κατεβάστε το με το χέρι και χρησιμοποιήστε «Μεταφόρτωση αρχείου» σε αυτή την εργασία.",
        hosts[..hosts.len().min(3)].join(", ")
    ))
}

/// The diagnostic snapshot that replaces the first look's (P21.6d): the
/// diagnostic run does not read the players, so the first look's player
/// hosts stay when it has none of its own.
fn keep_frame_hosts(
    passive: Option<&omni_browser::PageSnapshot>,
    mut diag: omni_browser::PageSnapshot,
) -> omni_browser::PageSnapshot {
    if diag.frame_hosts.is_empty() {
        diag.frame_hosts = passive.map(|s| s.frame_hosts.clone()).unwrap_or_default();
    }
    diag
}

/// What a failed web job's page left behind, for [`assess_failed_page`].
struct FailedPage<'a> {
    url: &'a str,
    mode: RepairMode,
    snapshot: Option<omni_browser::PageSnapshot>,
    sniffed_streams: &'a [String],
    original: ErrorCode,
    /// The site's API or yt-dlp's page scan named a video for this job.
    named_by_site: bool,
}

/// How the sniffer's run ended for a job whose page it was asked about first (P3.15).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SniffEnd {
    /// The sniffer did not run.
    NotRun,
    /// It chose a video; whatever the download does, yt-dlp is not asked.
    Found,
    /// It failed or found no stream.
    Error,
    /// Its streams were embedded posts with no video in them.
    PostsHaveNoVideo,
    /// Every video it found is live.
    AllLive,
    /// Every video it found is gone (probed): the job ends with that code, yt-dlp's pick is not tried.
    AllDead,
    /// What it found is already queued as this job's siblings.
    SiblingsHoldTheRest,
    /// Every video it found is one the site shows on its other articles (P3.16), or only held ones
    /// were left once those were out: none is the job's. yt-dlp's own pick is asked next, and refused
    /// if it is one of them (`guard_scan`).
    SiteWide,
    /// Every video it found sits in a card of another article of the site (P21.5): none is the
    /// job's. yt-dlp's own pick is not asked (it is the same card video); the job ends
    /// NO_STREAM_FOUND and goes to review.
    OtherStories,
    Cancelled,
    LeaseLost,
    /// The browser ended on a video platform's page (a meta refresh or script redirect): yt-dlp
    /// follows it and takes the post itself; when yt-dlp went first, its failure stands (P25.5).
    LandedOnPlatform,
    /// No browser was free in time (P17.18): the page was never read. Neither yt-dlp's pick
    /// nor the page's second look; the job is retried as NETWORK.
    Busy,
}

/// Whether a sniff failed because every browser was busy (P17.18).
fn browsers_busy(sniff_err: &anyhow::Error) -> bool {
    sniff_err.chain().any(|c| c.downcast_ref::<omni_browser::browser::BrowsersBusy>().is_some())
}

/// How a sniff that returned an error ends, and the job's result after it. A
/// sniff that never got a browser (every one busy, P17.18) has read nothing:
/// it is not "no video" and not yt-dlp's failure either, so the job ends this
/// run as NETWORK, the transient code that is retried within minutes, never
/// sent to the page's second look or the repair ladder, and never counted
/// against the site. The earlier failure's text is left out on purpose: its
/// code would otherwise win the classification.
fn after_sniff_error(
    previous: Result<omni_broadcast::pipeline::RunOutcome>,
    sniff_err: anyhow::Error,
) -> (SniffEnd, Result<omni_broadcast::pipeline::RunOutcome>) {
    if browsers_busy(&sniff_err) {
        let code = ErrorCode::Network.as_str();
        return (SniffEnd::Busy, Err(anyhow::anyhow!("{code}: {sniff_err}; the page is read again later").context(code)));
    }
    (SniffEnd::Error, previous.map_err(|p| after_failed_sniff(p, sniff_err)))
}

/// The history line of a link, first tried by yt-dlp, that led the browser to a video
/// platform's page (P25.5).
const LANDED_NOT_TAKEN: &str = "The browser ended on a video platform's page; nothing is taken from it, yt-dlp's answer stands";

#[cfg(test)]
tokio::task_local! {
    /// For tests: where the job's browser says it ended. No test reaches a real platform.
    static LANDED_ON: String;
}

/// How a sniff ends before its streams are looked at: it failed, or it ended on a video
/// platform's page, which also plays other people's videos. Asked first, the browser leaves that
/// page to yt-dlp, which follows it; asked after yt-dlp, it leaves yt-dlp's own answer, with or
/// without a stream seen there (P25.5). `None`: the streams it found are looked at.
fn sniff_result_end(sniff_first: bool, media_ok: bool, final_url: Option<&str>) -> Option<SniffEnd> {
    let landed = omni_broadcast::downloader::landed_on_platform(final_url);
    if !media_ok && (sniff_first || !landed) {
        return Some(SniffEnd::Error);
    }
    landed.then_some(SniffEnd::LandedOnPlatform)
}

/// Whether yt-dlp's own pick is tried after the sniffer, asked first, ended as `end`: only when
/// it found no usable video (its only videos were the site's furniture: yt-dlp's pick is asked, and
/// refused if it is one of them). Never after a live stream, siblings that hold the rest, a video
/// it did choose, a cancel or a lost lease.
fn falls_back_to_ytdlp(sniff_first: bool, end: SniffEnd) -> bool {
    sniff_first && matches!(end, SniffEnd::Error | SniffEnd::PostsHaveNoVideo | SniffEnd::LandedOnPlatform | SniffEnd::SiteWide)
}

/// What yt-dlp's attempt at a web page left: its result, and what the page scan
/// set up for it (the first video's referer, the siblings queued, the other site's login).
struct YtdlpAttempt {
    result: Result<omni_broadcast::pipeline::RunOutcome>,
    page_referer: Option<String>,
    scan_siblings: Vec<String>,
    /// Every video of the page's scan is already queued as a sibling: nothing was downloaded.
    siblings_hold_the_rest: bool,
    /// The page's only videos are the site's furniture (P3.16): not a failure of the site.
    only_furniture: bool,
    /// What was taken out of the scan as the site's furniture.
    furniture_urls: Vec<String>,
    login_site: Option<String>,
    login_guard: Option<omni_broadcast::pipeline::LoginSiteGuard>,
    /// See [`AlbumTake::read`].
    album_read: bool,
    /// The job as yt-dlp downloaded it, when it did (not a verdict on the page scan).
    downloaded: Option<omni_core::models::Job>,
}

/// yt-dlp's own attempt at a job's link: the page scan's pick among several videos
/// (the rest become siblings), or the download of the link itself. Taken first
/// for most links, and after a sniff that found nothing for a page yt-dlp reads
/// only generically (P3.15). `Ok(None)`: the job is no longer ours or was
/// cancelled; nothing more to do.
async fn ytdlp_attempt(
    repo: &Repository,
    engine: &Arc<BroadcastEngine>,
    owner: &str,
    job: &mut omni_core::models::Job,
    cancel: &CancellationToken,
    orig_url: &str,
    queued: &[String],
    mut scan: omni_broadcast::downloader::PageScan,
    page_referer: Option<String>,
    // Where the browser ended, when it looked at the page first (its site is looked up too).
    browser_final: Option<&str>,
    // Held videos the browser's look took out (furniture removed the article's own): not yt-dlp's pick either.
    refused: &[String],
    egress_allow: &omni_core::net::CidrSet,
) -> Result<Option<YtdlpAttempt>> {
    let job_id = job.id;
    // This attempt's probes: a link asked by more than one step is asked of yt-dlp once (P18.23).
    let probes = omni_broadcast::downloader::ProbeCache::new();
    // yt-dlp's page scan names videos by any http(s) address: none on an internal address is probed,
    // queued or downloaded (P2.12). Nothing public left and something refused: the job ends here.
    // yt-dlp's own pick on a single-video page is among `fetch_urls` (every address its result names,
    // uncapped): screened with the videos, and an internal or refused one ends the job before yt-dlp
    // reads the page. Nothing kept and something refused ends it as well: yt-dlp is not sent to pick
    // the same address. No guard around it: with nothing to screen it is `Continue` at once.
    let scan_dropped = match egress::screen_page_scan(std::mem::take(&mut scan.videos), &scan.fetch_urls, egress_allow).await {
        egress::PageScanVerdict::Continue { videos, dropped, unreadable } => {
            if let Err(e) = egress::record_dropped_hosts(repo, job_id, &dropped, unreadable) {
                warn!("Job #{job_id}: the dropped streams could not be recorded: {e:#}");
            }
            scan.videos = videos;
            !dropped.is_empty() || unreadable > 0
        }
        egress::PageScanVerdict::EndInternal { hosts } => {
            egress::end_job_internal_hosts(repo, job_id, owner, &hosts)?;
            return Ok(None);
        }
        egress::PageScanVerdict::EndUnreadable => {
            egress::end_job_unreadable(repo, job_id, owner)?;
            return Ok(None);
        }
    };
    let mut page_referer = page_referer;
    let mut scan_siblings: Vec<String> = Vec::new();
    // An embedded video on another site, whose cookie jar this job also carries (P3.5).
    let mut login_site: Option<String> = None;
    // Every video of the page's scan was live (P1.18).
    let mut all_live_scan = false;
    let known_unsupported = scan.unsupported;
    let scan_count = scan.videos.len();
    // Videos an earlier attempt queued as siblings are neither taken nor queued again.
    let (mut videos, held_by_siblings) = omni_broadcast::article::remaining_after_queued(&scan.videos, queued);
    // A video the site shows on its other articles too is never yt-dlp's pick (P3.16): out of the
    // multi-video choice, and a single result whose media is one is not downloaded. Read only: the
    // browser's sightings are what is remembered.
    let mut furniture: Vec<omni_core::site_videos::Furniture> = Vec::new();
    let mut only_furniture = false;
    if job.parent_job_id.is_none() && page_referer.is_none() {
        let guard = site_memory::guard_scan(repo, orig_url, scan.webpage_url.as_deref(), browser_final, std::mem::take(&mut videos), &scan.media_urls, refused);
        (videos, furniture, only_furniture) = (guard.videos, guard.furniture, guard.only_furniture);
    }
    // One left after the screen took the others out is still a choice among the page's videos: yt-dlp
    // is not sent to read the page itself, where it could pick the refused one.
    if (scan_count > 1 || scan_dropped) && !videos.is_empty() {
        // yt-dlp's page scan says nothing about where on the page a video
        // sat, so the placement rule (R2) is the sniffer's alone; here only
        // a glomex contextual list is known (held), and live videos are
        // skipped: one chosen or queued as a sibling would air twice once
        // the sniffer ran for the failed job (P1.18).
        let (cands, scan_meta) = page_scan_cands(&videos);
        let choice = omni_broadcast::downloader::choose_primary(&cands, omni_broadcast::downloader::MAX_LIVE_PROBES, |u| {
            let cancel = &cancel;
            let probes = &probes;
            async move {
                tokio::select! {
                    i = engine.video_length(probes, job_id, &u) => omni_broadcast::downloader::Probe::from_length(i),
                    _ = cancel.cancelled() => omni_broadcast::downloader::Probe::Unknown,
                }
            }
        })
        .await;
        if cancel.is_cancelled() {
            return Ok(None);
        }
        use omni_broadcast::downloader::Choice;
        let (first, live) = match choice {
            Choice::Primary { url, live, .. } => (Some(url), live),
            Choice::AllLive { live } => (None, live),
            // A length probe never says a video is gone, so this cannot happen here.
            Choice::AllDead { live, .. } => (None, live),
            Choice::Nothing => (None, Vec::new()),
        };
        for l in &live {
            info!("Job #{job_id}: {} is live; not taken", omni_core::cookies::host_and_path(l));
            note_event(repo, job_id, "INFO", Some(JobStage::Extract), &format!("Live stream skipped: {l}"));
        }
        videos.retain(|u| !live.contains(u));
        match first {
            None => {
                all_live_scan = true;
                videos.clear();
            }
            Some(first) => {
                info!("Job #{job_id}: the page holds {} videos; this job takes the first", videos.len());
                note_event(
                    repo,
                    job_id,
                    "INFO",
                    Some(JobStage::Extract),
                    &format!("The page holds {} videos; this job downloads the first: {}", videos.len(), first),
                );
                if !still_ours(repo, job_id, owner) {
                    warn!("Job #{job_id}: no longer ours; not queuing the article's other videos");
                    return Ok(None);
                }
                let look = PageLook { meta: &scan_meta, session: None };
                let facts = article_facts(engine, &probes, job, &first, &videos, look, cancel).await;
                if cancel.is_cancelled() {
                    return Ok(None);
                }
                scan_siblings = omni_broadcast::article::queue_article_siblings(repo, owner, job, &first, &videos, &facts);
                job.url = first;
                page_referer = Some(orig_url.to_string());
            }
        }
    } else if scan_count == 1 && videos.len() == 1 && other_site(orig_url, &videos[0]) {
        // The article's one video is another site's (an X post, say): that site's
        // cookie jar joins the job's, and its name is in the login hint. The
        // download itself is unchanged.
        login_site = Some(videos[0].clone());
    }
    // An X post the journalist sent holds several videos (P18.29): this job takes
    // the first, as before, and videos 2..N are queued now as its children, so
    // they survive a crash and do not wait on this job. One probe, through this
    // attempt's cache. A post inside an article, or one video of a post, is not asked.
    if job.parent_job_id.is_none() && page_referer.is_none() {
        if let Some(post) = omni_core::urlnorm::x_post(&job.url) {
            let counted = tokio::select! {
                biased;
                _ = cancel.cancelled() => return Ok(None),
                n = engine.post_video_count(&probes, job_id, &job.url) => n,
            };
            match counted {
                Ok(n) if n >= 2 => {
                    let others = omni_broadcast::article::x_post_others(&post, n);
                    scan_siblings.extend(omni_broadcast::article::queue_post_items(repo, owner, job, &others, queued));
                }
                // No video in the post: its download says so.
                Ok(_) | Err(ErrorCode::NoStreamFound) => {}
                Err(code) => note_event(
                    repo,
                    job_id,
                    "WARN",
                    Some(JobStage::Extract),
                    &format!("Could not count the videos of the post ({}); this job takes its first video", code.as_str()),
                ),
            }
        }
    }
    // An Instagram post may be an album, its first item a photo (P25.2). Only one the
    // journalist sent has its other videos queued: not an article's, whether it is
    // this sibling job, the page scan's pick, or the one video yt-dlp reads there.
    let own = omni_core::urlnorm::instagram_post(&job.url);
    let sent = own.is_some() && job.parent_job_id.is_none() && page_referer.is_none();
    let only_scanned = videos.first().filter(|_| scan_count == 1).and_then(|u| omni_core::urlnorm::instagram_post(u));
    let mut album = AlbumTake::default();
    if let Some(post) = own.or(only_scanned) {
        let Some(taken) = take_album_videos(repo, engine, &probes, owner, job, &post, sent.then_some(queued), cancel).await else {
            return Ok(None);
        };
        if !sent && omni_core::urlnorm::post_item(&job.url).is_some() {
            page_referer.get_or_insert_with(|| orig_url.to_string());
        }
        scan_siblings.extend(taken.items.iter().cloned());
        album = taken;
    }
    if !still_ours(repo, job_id, owner) {
        warn!("Job #{job_id}: no longer ours; not downloading");
        return Ok(None);
    }
    // After the article's siblings were queued, which write the offered list first.
    omni_broadcast::article::offer_site_wide(repo, job, &furniture);
    let login_guard = login_site.as_deref().map(|v| engine.set_login_site(job_id, v));
    let mut downloaded = None;
    let result = if only_furniture && !all_live_scan && !held_by_siblings {
        note_event(
            repo,
            job_id,
            "ERROR",
            Some(JobStage::Extract),
            "The only videos on this page are ones the site shows on its other articles",
        );
        Err(anyhow::anyhow!(
            "{}: the only videos on the page are ones the site shows on its other articles",
            ErrorCode::NoStreamFound.as_str()
        )
        .context(ErrorCode::NoStreamFound.as_str()))
    } else if all_live_scan {
        Err(every_video_is_live(repo, job_id)?)
    } else if held_by_siblings {
        note_event(
            repo,
            job_id,
            "ERROR",
            Some(JobStage::Extract),
            "The page's remaining videos are already queued as this job's siblings",
        );
        Err(anyhow::anyhow!("{}: the page's remaining videos are already queued as siblings", ErrorCode::NoStreamFound.as_str())
            .context(ErrorCode::NoStreamFound.as_str()))
    } else if known_unsupported {
        note_event(
            repo,
            job_id,
            "INFO",
            Some(JobStage::Extract),
            "yt-dlp has no extractor for this page; going straight to the browser",
        );
        Err(anyhow::anyhow!("{}: yt-dlp has no extractor for the page", ErrorCode::UnsupportedUrl.as_str())
            .context(ErrorCode::UnsupportedUrl.as_str()))
    } else {
        downloaded = Some(job.clone());
        engine
            .process_job_mode(
                job.clone(),
                owner,
                page_referer.as_deref(),
                None,
                None,
                Some(cancel.clone()),
                omni_broadcast::pipeline::DeliveryMode::Deliver,
            )
            .await
    };
    // Only for the post's own job: an article is opened in the browser now, not later (P25.2).
    let unread = album.unread.filter(|_| omni_core::urlnorm::instagram_post(orig_url).is_some());
    let result = or_albums_failure(result, unread);
    Ok(Some(YtdlpAttempt {
        album_read: album.read,
        downloaded,
        result,
        page_referer,
        scan_siblings,
        // Nothing is left to assess or repair into: the page's videos are queued, or are the site's furniture.
        siblings_hold_the_rest: held_by_siblings,
        only_furniture,
        furniture_urls: furniture.iter().map(|f| f.url.clone()).collect(),
        login_site,
        login_guard,
    }))
}

/// The videos of the Instagram post `post` behind `job` (P25.2), whatever their
/// places among its photos: this job takes the first (`job.url` in memory only;
/// the row keeps what was sent) and the others are queued now as its children, as
/// an X post's are, unless `queued` (its children so far) is `None`: an article's
/// post, of which the job only takes the first video. A post with no video, or one
/// that could not be read, is downloaded as it was sent, and yt-dlp says what is
/// wrong with it. `None`: cancelled, or no longer ours; nothing was written.
async fn take_album_videos(
    repo: &Repository,
    engine: &BroadcastEngine,
    probes: &omni_broadcast::downloader::ProbeCache,
    owner: &str,
    job: &mut omni_core::models::Job,
    post: &str,
    queued: Option<&[String]>,
    cancel: &CancellationToken,
) -> Option<AlbumTake> {
    use omni_core::urlnorm::with_post_item;
    let job_id = job.id;
    let album = tokio::select! {
        biased;
        _ = cancel.cancelled() => return None,
        a = engine.album_videos(probes, job_id, post) => a,
    };
    if cancel.is_cancelled() || !still_ours(repo, job_id, owner) {
        warn!("Job #{job_id}: no longer ours; not taking the post's videos");
        return None;
    }
    let say = |line: String| note_event(repo, job_id, "INFO", Some(JobStage::Extract), &line);
    let album = match album {
        Ok(a) => a,
        Err(code) if matches!(code, ErrorCode::Network | ErrorCode::RateLimited | ErrorCode::ExtractTimeout) => {
            let line = format!(
                "Could not count the videos of the post ({}); this job takes its first item, and other videos of the post may be missing",
                code.as_str()
            );
            note_event(repo, job_id, "WARN", Some(JobStage::Extract), &line);
            return Some(AlbumTake { unread: Some(code), ..Default::default() });
        }
        Err(code) => {
            say(format!("Could not count the videos of the post ({}); this job takes its first video", code.as_str()));
            return Some(AlbumTake::default());
        }
    };
    // A post that is one video keeps the fallback of a single post.
    let read = album.items > 1 || album.positions.is_empty();
    let Some((&first, rest)) = album.positions.split_first() else {
        say(format!("The post holds {} items and no video", album.items));
        return Some(AlbumTake { read, ..Default::default() });
    };
    let mut items = Vec::new();
    if let Some(queued) = queued {
        let others: Vec<(u32, String)> = rest.iter().map(|k| (*k, with_post_item(post, *k))).collect();
        items = omni_broadcast::article::queue_post_items(repo, owner, job, &others, queued);
    } else if !rest.is_empty() {
        say(format!("The post holds {} videos; this job downloads the first, the other {} are not queued", rest.len() + 1, rest.len()));
    }
    if first > 1 {
        say(format!("The first video of the post is item {first} of {}; this job downloads it", album.items));
        job.url = with_post_item(post, first);
    }
    Some(AlbumTake { items, read, unread: None })
}

/// The wait before a Facebook post that could not be read is asked for once more (P25.3).
const FACEBOOK_READ_AGAIN: Duration = Duration::from_secs(3);

/// What [`take_facebook_album`] made of a post.
#[derive(Debug, Default)]
struct FacebookTake {
    /// The post holds an album, by its page or by what an earlier attempt queued of it:
    /// never opened for this job's video, neither by the sniffer nor by the repair ladder.
    album: bool,
    /// The addresses of its other videos, queued now or before.
    items: Vec<String>,
    /// The job ends with this failure, and nothing is downloaded.
    end: Option<anyhow::Error>,
}

/// The videos of the Facebook post `sent` that `job` was sent as (P25.3), by the post's own
/// page: this job takes the first that no other job has (`job.url` in memory only; the row
/// keeps what was sent, and the video is claimed, [`Repository::claim_own_video`], so the
/// duplicate rules see it) and the others are queued now as its children, as an Instagram
/// album's are ([`take_album_videos`]). None left: the job ends without a video. A post that
/// is no album, or that could not be read, is yt-dlp's as before, unless an earlier attempt
/// found an album in it. `Ok(None)`: cancelled, no longer ours, or ended; nothing more to do.
async fn take_facebook_album(
    repo: &Repository,
    engine: &BroadcastEngine,
    env: &dyn repair::Env,
    owner: &str,
    job: &mut omni_core::models::Job,
    sent: &str,
    egress_allow: &omni_core::net::CidrSet,
    cancel: &CancellationToken,
) -> Result<Option<FacebookTake>> {
    use omni_browser::facebook::PostRead;
    use omni_core::repository::Claim;
    use omni_core::urlnorm::normalize;
    let job_id = job.id;
    let read = {
        // In line with the yt-dlp runs on Facebook; the turn is given back before this job's own.
        let _turn = match omni_broadcast::pacing::platform_key(sent) {
            Some(key) => match engine.pacer().acquire(key, cancel).await {
                Ok(turn) => Some(turn),
                Err(_) => return Ok(None),
            },
            None => None,
        };
        let twice = async {
            match env.facebook_post(sent).await {
                PostRead::Unknown => {
                    tokio::time::sleep(FACEBOOK_READ_AGAIN).await;
                    env.facebook_post(sent).await
                }
                read => read,
            }
        };
        until_cancelled(cancel, twice).await
    };
    let Some(read) = read.filter(|_| !cancel.is_cancelled() && still_ours(repo, job_id, owner)) else {
        warn!("Job #{job_id}: no longer ours; not taking the post's videos");
        return Ok(None);
    };
    let say = |level: &str, line: String| note_event(repo, job_id, level, Some(JobStage::Extract), &line);
    // This job's children as they are now: a video of theirs, whatever became of it, is not this job's.
    let children: Vec<omni_core::models::Job> =
        repo.jobs_with_children(job_id)?.into_iter().filter(|j| j.parent_job_id == Some(job_id)).collect();
    let queued = omni_broadcast::article::queued_children(&children, job_id);
    let child_with = |key: &str| children.iter().find(|j| normalize(&j.url) == key).map(|j| j.id);
    // An earlier attempt read the album: it queued one of its videos, or took one.
    let own_before = repo.own_video(job_id)?;
    let known = own_before.is_some() || queued.iter().any(|u| normalize(u).starts_with("https://www.facebook.com/watch?v="));
    let ends = |code: ErrorCode, why: &str| {
        let end = Some(anyhow::anyhow!("{}: {why}", code.as_str()).context(code.as_str()));
        Ok(Some(FacebookTake { album: true, end, ..Default::default() }))
    };
    let unread = "the post is an album by an earlier attempt, and its videos could not be read now";
    let (mut videos, items, unseen) = match read {
        PostRead::Album { videos, items, unseen } => (videos, items, unseen),
        PostRead::Unknown if known => return ends(ErrorCode::Network, unread),
        PostRead::Unknown => {
            say("INFO", "The page of the post could not be read; trying yt-dlp".to_string());
            return Ok(Some(FacebookTake::default()));
        }
        // The one video left in it may be another job's.
        PostRead::Other if known => {
            say("WARN", "The post no longer reads as the album an earlier attempt found; nothing is downloaded from it".to_string());
            return ends(ErrorCode::NoStreamFound, "the post no longer reads as the album an earlier attempt found");
        }
        PostRead::Other => return Ok(Some(FacebookTake::default())),
    };
    if unseen > 0 {
        say("WARN", format!("{unseen} of the {items} items of the post could not be looked at, and may hold a video"));
    }
    if videos.is_empty() {
        return match (unseen, known) {
            (0, _) => {
                say("INFO", format!("The post holds {items} photos and no video"));
                ends(ErrorCode::NoStreamFound, "the post holds photos and no video")
            }
            (_, true) => ends(ErrorCode::Network, unread),
            // Only items that could not be looked at: yt-dlp's own answer.
            (_, false) => Ok(Some(FacebookTake { album: true, ..Default::default() })),
        };
    }
    // The page's addresses are judged like the job's own; those over the cap are never requested.
    for video in videos.iter_mut().take(omni_core::urlnorm::MAX_POST_ITEMS as usize) {
        match until_cancelled(cancel, egress::vet_url(video, egress_allow)).await {
            Some(Ok(normal)) => *video = normal,
            Some(Err(why)) => {
                egress::end_job_internal_address(repo, job_id, owner, &why)?;
                return Ok(None);
            }
            None => return Ok(None),
        }
    }
    // The video this row took before, then the others in the post's order, as many as the
    // journalist asked for. Claimed before the others are queued: after a stop in between,
    // the next run takes the same one and queues the rest.
    let keys: Vec<String> = videos.iter().take(omni_core::urlnorm::MAX_POST_ITEMS as usize).map(|v| normalize(v)).collect();
    let before = keys.iter().position(|k| Some(k) == own_before.as_ref());
    let asked = job.max_videos.filter(|n| *n > 0).map_or(keys.len(), |n| keys.len().min(n as usize));
    let mut own = None;
    let mut whose = Vec::new();
    for i in before.into_iter().chain((0..asked).filter(|i| Some(*i) != before)) {
        if let Some(child) = child_with(&keys[i]) {
            whose.push((i, child));
            continue;
        }
        match repo.claim_own_video(job_id, owner, &keys[i], omni_core::repository::DEFAULT_DEDUP_WINDOW_HOURS)? {
            Claim::Taken => {
                own = Some(i);
                break;
            }
            Claim::Held { by } => {
                say("INFO", format!("Video {} of the post is already job #{by}", i + 1));
                whose.push((i, by));
            }
            Claim::NotOurs => {
                warn!("Job #{job_id}: no longer ours; not taking the post's videos");
                return Ok(None);
            }
        }
    }
    let Some(own) = own else {
        whose.sort_unstable();
        let whose: Vec<String> = whose.iter().map(|(i, by)| format!("video {} is job #{by}", i + 1)).collect();
        let rest = if videos.len() > asked { format!("; its videos after number {asked} are not taken") } else { String::new() };
        say("WARN", format!("No video of the post is left for this job: {}{rest}", whose.join(", ")));
        return if unseen > 0 { ends(ErrorCode::Network, unread) } else { ends(ErrorCode::NoStreamFound, "the post's videos are other jobs' already") };
    };
    let photos = items.saturating_sub(unseen).saturating_sub(videos.len() as u32);
    let mine = if own == 0 { "the first video".to_string() } else { format!("video {}", own + 1) };
    say("INFO", format!("The post holds {photos} photos and {} videos; this job downloads {mine}", videos.len()));
    let first = videos[own].clone();
    let others: Vec<(u32, String)> = (1..).zip(videos).filter(|(k, _)| *k as usize != own + 1).collect();
    let items = omni_broadcast::article::queue_post_items(repo, owner, job, &others, &queued);
    job.url = first;
    Ok(Some(FacebookTake { album: true, items, end: None }))
}

/// What [`take_album_videos`] made of a post.
#[derive(Debug, Default, PartialEq)]
struct AlbumTake {
    /// The item URLs of the post's other videos, queued now or before.
    items: Vec<String>,
    /// The post is an album, or has no video. When it is the job's own link, its page
    /// must not be opened for this job's video, neither by the sniffer nor by the repair ladder.
    read: bool,
    /// The passing reason its items could not be read.
    unread: Option<ErrorCode>,
}

/// The download of a post whose items could not be read for a passing reason
/// (P25.2) says "no video" of its first item only: that is the probe's failure,
/// which is tried again, not a verdict on the post.
fn or_albums_failure(
    result: Result<omni_broadcast::pipeline::RunOutcome>,
    unread: Option<ErrorCode>,
) -> Result<omni_broadcast::pipeline::RunOutcome> {
    match (result, unread) {
        (Err(e), Some(code)) if classify_pipeline_error(&e) == ErrorCode::NoStreamFound => {
            Err(anyhow::anyhow!("the first item of the post has no video, and its other items could not be read: {}", readable_cause(&e))
                .context(code.as_str()))
        }
        (result, _) => result,
    }
}

/// The site or yt-dlp's page scan named a video for this job: the API
/// resolved it (a referer is kept), or the scan found at least one.
/// Whether `video` is on another registrable domain than `article`.
fn other_site(article: &str, video: &str) -> bool {
    match (omni_core::urlnorm::registrable_domain(article), omni_core::urlnorm::registrable_domain(video)) {
        (Some(a), Some(v)) => a != v,
        _ => false,
    }
}

fn site_named_video(api_or_sibling: bool, scanned_videos: usize) -> bool {
    api_or_sibling || scanned_videos >= 1
}

/// The passive verdict with "the site itself named a video" added as a strong
/// signal: such a job is never reported as a page without video.
fn with_site_hint(passive: Option<Evidence>, named_by_site: bool) -> Option<Evidence> {
    if !named_by_site {
        return passive;
    }
    let hint = Evidence { class: EvidenceClass::Strong, signals: vec!["named-by-site".into()], diagnosed: false };
    Some(match passive {
        Some(p) => omni_browser::evidence::combine(&hint, &p),
        None => hint,
    })
}

/// Judge a web page that ended without a video from what the browser saw, run
/// the diagnostic second look when that is allowed and needed, and note the
/// verdict on the job. Returns the code to finish with, a replacement cause
/// line, and the snapshot to keep as evidence (the diagnostic one when there
/// is one). Never fails: whatever goes wrong leaves today's outcome.
async fn assess_failed_page(
    repo: &Repository,
    owner: &str,
    job_id: i64,
    cancel: &CancellationToken,
    page: FailedPage<'_>,
) -> (ErrorCode, Option<String>, Option<omni_browser::PageSnapshot>) {
    let FailedPage { url, mode, snapshot, sniffed_streams, original, named_by_site } = page;
    let is_ad = |u: &str| StreamSniffer::is_ad_or_tracking(u);
    let mut snapshot = snapshot;
    let passive = with_site_hint(
        snapshot.as_ref().map(|snap| omni_browser::evidence::classify(snap, sniffed_streams, None, is_ad)),
        named_by_site,
    );
    let mut verdict = passive.clone();

    if should_diagnose(mode, passive.as_ref().map(|e| e.class), false)
        && !cancel.is_cancelled()
        && still_ours(repo, job_id, owner)
    {
        info!("Job #{job_id}: the page showed no video; looking at it once more with the diagnostic run");
        // Dropping the run closes its browser.
        let ran = tokio::select! {
            r = StreamSniffer::diagnose(url, 30) => Some(r),
            _ = cancel.cancelled() => None,
        };
        let Some((diag_snap, diag)) = ran else {
            return (original, None, snapshot);
        };
        if cancel.is_cancelled() || !still_ours(repo, job_id, owner) {
            return (original, None, snapshot);
        }
        let looked = omni_browser::evidence::classify(&diag_snap, sniffed_streams, Some(&diag), is_ad);
        verdict = Some(match &passive {
            Some(p) => omni_browser::evidence::combine(p, &looked),
            None => looked,
        });
        // A run that was blocked or cut short leaves the first look as the evidence.
        if diag.complete || snapshot.is_none() {
            snapshot = Some(keep_frame_hosts(snapshot.as_ref(), diag_snap));
        }
    }

    let Some(ev) = verdict else {
        return (original, None, snapshot);
    };
    if cancel.is_cancelled() || !still_ours(repo, job_id, owner) {
        return (original, None, snapshot);
    }
    let line = format!("Evidence: {} — {}", ev.class.as_str(), ev.signals.join(", "));
    if let Err(e) = repo.record_event(job_id, "INFO", Some(JobStage::Extract), &line) {
        warn!("Job #{job_id}: could not note the page evidence verdict: {e:#}");
    }
    let (code, mut message) = evidence_code(original, &ev);
    let hosts = snapshot.as_ref().map(|s| s.frame_hosts.as_slice()).unwrap_or_default();
    if let Some(el) = frame_player_line_el(code, message.as_deref(), hosts) {
        let note = format!("The article has a video player from {} that was not read", hosts.join(", "));
        if let Err(e) = repo.record_event(job_id, "INFO", Some(JobStage::Extract), &note) {
            warn!("Job #{job_id}: could not note the article's player: {e:#}");
        }
        message = Some(el);
    }
    (code, message, snapshot)
}

/// Largest evidence file written for one job.
const EVIDENCE_MAX_BYTES: usize = 512 * 1024;

/// Write the page evidence of a failed job to `{dir}/{job_id}.json` and note
/// it in the database. A failure here is a warning only: it never changes the
/// job's outcome.
async fn save_page_evidence(
    repo: &Repository,
    dir: &std::path::Path,
    job_id: i64,
    snapshot: &omni_browser::PageSnapshot,
) {
    let path = dir.join(format!("{job_id}.json"));
    let json = snapshot.to_capped_json(EVIDENCE_MAX_BYTES);
    let bytes = json.len() as i64;
    let (dir, file) = (dir.to_path_buf(), path.clone());
    let written = tokio::task::spawn_blocking(move || -> std::io::Result<()> {
        std::fs::create_dir_all(&dir)?;
        std::fs::write(&file, json)
    })
    .await;
    match written {
        Ok(Ok(())) => {}
        Ok(Err(e)) => return warn!("Job #{job_id}: page evidence not written: {e}"),
        Err(e) => return warn!("Job #{job_id}: page evidence not written: {e}"),
    }
    if let Err(e) = repo.record_evidence(job_id, &path.to_string_lossy(), bytes) {
        warn!("Job #{job_id}: page evidence not recorded: {e:#}");
    }
}

/// All the lengths of an article's other videos together (P22.3).
const LENGTHS_LIMIT: std::time::Duration = std::time::Duration::from_secs(45);

/// What is known of the page whose videos [`article_facts`] looks at.
#[derive(Clone, Copy)]
struct PageLook<'a> {
    meta: &'a std::collections::HashMap<String, omni_browser::sniffer::StreamMeta>,
    /// The sniff that found them; `None` for yt-dlp's own page scan.
    session: Option<&'a omni_browser::sniffer::DiscoveredMedia>,
}

impl<'a> PageLook<'a> {
    fn of(bundle: &'a omni_browser::sniffer::DiscoveredMedia) -> Self {
        PageLook { meta: &bundle.meta, session: Some(bundle) }
    }
}

/// What is known about the article's other videos before they are queued
/// (P3.14, P22.3): where on the page each sat (from the sniffer; nothing for
/// yt-dlp's own page scan), and the length of each one that may be queued,
/// asked without downloading: platform posts one after another through the
/// pacer, the site's own players three at a time with the sniffer's session,
/// and the job's own video, which they are compared with. All within
/// [`LENGTHS_LIMIT`]. A post whose length is not had is queued as before; an
/// own player's is offered. When the journalist gave a count, only the page's
/// streams are asked, to tell a second address of one video from a second video,
/// and an address that is gone from a video (P26.2): no length holds back a video
/// they chose.
async fn article_facts(
    engine: &BroadcastEngine,
    probes: &omni_broadcast::downloader::ProbeCache,
    job: &omni_core::models::Job,
    primary: &str,
    streams: &[String],
    look: PageLook<'_>,
    cancel: &CancellationToken,
) -> omni_broadcast::article::Facts {
    use omni_broadcast::article::{ask_lengths, facts_from_placement, facts_key, players_to_ask, probe_siblings, Probed};
    use omni_broadcast::downloader::{is_video_platform, PlatformInfo, Probe, ProbeSession};
    let meta = look.meta;
    let mut facts = facts_from_placement(
        streams.iter().filter_map(|u| meta.get(u).map(|m| (u.as_str(), m.in_article, m.contextual))),
    );
    for u in streams {
        if let (Some(m), Some(f)) = (meta.get(u), facts.get_mut(&facts_key(u))) {
            f.link |= m.link;
            f.embedded |= m.embedded;
            f.elsewhere |= m.elsewhere;
        }
    }
    if let Some(s) = look.session {
        place_script_fed_players(&s.players, &mut facts);
        for f in facts.values_mut() {
            f.near_ads = s.players.video_ads;
        }
    }
    let count = job.max_videos.filter(|n| *n > 0).map(|n| n as usize);
    let probed = |i: PlatformInfo| Probed { duration_secs: i.duration_secs, live: i.live };
    let ask_post = |url: String| async move {
        tokio::select! {
            i = engine.video_length(probes, job.id, &url) => i.map(probed),
            _ = cancel.cancelled() => None,
        }
    };
    let gone = &std::sync::Mutex::new(Vec::new());
    let ask_player = |url: String| async move {
        let session = look.session.map_or(ProbeSession::default(), |s| ProbeSession {
            referer: Some(stream_referer(s, &url)),
            user_agent: Some(&s.user_agent),
            // Only a length is asked: a video that needs the page's cookies is offered.
            cookie_header: None,
        });
        let ask = async {
            let info = engine.stream_length(probes, job.id, &url, session).await;
            if info.is_none() && count.is_some() {
                // Mostly answered from the probe just made.
                let state = engine.probe_candidate(probes, job.id, &url, session.referer, session.user_agent, None).await;
                if matches!(state, Probe::Dead(ErrorCode::PageNotFound | ErrorCode::PrivateOrRemoved)) {
                    gone.lock().unwrap_or_else(|p| p.into_inner()).push(facts_key(&url));
                }
            }
            info.map(probed)
        };
        tokio::select! {
            i = ask => i,
            _ = cancel.cancelled() => None,
        }
    };
    let mut players = players_to_ask(&job.url, primary, streams, count, &facts);
    // The job's own video, when another one is compared with it by length.
    let own_post = is_video_platform(primary) && !players.is_empty();
    let compared = count.is_none() || !players.is_empty();
    if !is_video_platform(primary) && compared && streams.iter().any(|u| facts_key(u) != facts_key(primary)) {
        players.insert(0, primary.to_string());
    }
    let until = tokio::time::Instant::now() + LENGTHS_LIMIT;
    let answers = std::sync::Mutex::new(Vec::new());
    let mut posts = facts.clone();
    let ask_posts = async {
        if own_post {
            if let Some(p) = ask_post(primary.to_string()).await {
                answers.lock().unwrap_or_else(|p| p.into_inner()).push((primary.to_string(), p));
            }
        }
        probe_siblings(&job.url, primary, streams, &job.index_str, count, &mut posts, ask_post).await;
    };
    let (a, b) = tokio::join!(
        tokio::time::timeout_at(until, ask_posts),
        tokio::time::timeout_at(until, ask_lengths(players, &answers, ask_player))
    );
    if a.is_err() || b.is_err() {
        info!("Job #{}: not every video of the article gave its length within {} s", job.id, LENGTHS_LIMIT.as_secs());
    }
    let mut facts = posts;
    for (url, p) in answers.into_inner().unwrap_or_else(|p| p.into_inner()) {
        let f = facts.entry(facts_key(&url)).or_default();
        f.duration_secs = p.duration_secs;
        f.live = p.live;
    }
    for key in gone.lock().unwrap_or_else(|p| p.into_inner()).drain(..) {
        facts.entry(key).or_default().gone = true;
    }
    facts
}

/// The manifests of players a script feeds have no placement of their own. They are the
/// article's players when every visible video element of the page is in the article (the sniffer
/// counts none otherwise) and there are exactly as many of them as elements a script feeds: one
/// more, or one less, and which is an advertisement's or another player's is not known, so none is
/// placed (P22.3). One more also means that some element's own video is a manifest the page asked
/// for while the element still showed a file, a pre-roll as likely as not: then no file counts as a
/// player either.
fn place_script_fed_players(players: &omni_browser::sniffer::ArticlePlayers, facts: &mut omni_broadcast::article::Facts) {
    let mut videos: Vec<&String> = Vec::new();
    for u in &players.streams {
        if !videos.iter().any(|v| omni_broadcast::same_video::one_file(u, v)) {
            videos.push(u);
        }
    }
    if videos.len() > players.bare {
        for (_, f) in facts.iter_mut().filter(|(u, _)| omni_broadcast::downloader::is_direct_media(u)) {
            f.embedded = false;
        }
    }
    if videos.len() != players.bare {
        return;
    }
    for u in &players.streams {
        let f = facts.entry(omni_broadcast::article::facts_key(u)).or_default();
        f.in_article = Some(true);
        f.embedded = true;
    }
}

/// The referer a sniffed stream expects: the page of the player whose frame asked for it
/// (P22.3), else the article.
fn stream_referer<'a>(bundle: &'a omni_browser::sniffer::DiscoveredMedia, url: &str) -> &'a str {
    bundle.frame_of.get(url).unwrap_or(&bundle.referer)
}

/// The unnamed player's page to open by itself when yt-dlp cannot read it (P22.3): the job's
/// `primary` when it is one, or the first one when none of the page's videos could be read. `None`
/// when the job takes another video, or a stream the player's frame asked for.
fn unread_frame_page(primary: Option<&str>, frames: &[String], frame_of: &std::collections::HashMap<String, String>) -> Option<String> {
    let is_page = |u: &str| frames.iter().any(|f| f == u) && !frame_of.contains_key(u);
    match primary {
        Some(p) => is_page(p).then(|| p.to_string()),
        None if frame_of.is_empty() => frames.first().cloned(),
        None => None,
    }
}

/// The article a stream's job came from (P22.3): the link of its parent job, the referer the
/// stream's server may ask for. Read from the parent at each run; `None` for a job of its own, or
/// when the parent is gone.
fn article_of(repo: &Repository, job: &omni_core::models::Job) -> Option<String> {
    let parent = repo.get_job(job.parent_job_id?).ok().flatten()?;
    (parent.id != job.id && parent.url.starts_with("http") && !omni_broadcast::downloader::is_video_platform(&parent.url)).then_some(parent.url)
}

/// What reading the article again for an expired stream came to (P22.3).
enum Again {
    /// The job was cancelled or is no longer ours: nothing more to do.
    Stop,
    /// Not found with certainty: the first failure stands.
    No,
    /// The stream under its new address, the sniff's primary, with its session.
    Found(Box<omni_browser::sniffer::DiscoveredMedia>),
}

/// Read `article` once more for the video that was at `lost` (P22.3). Only an address that is
/// certainly the same video is taken ([`omni_broadcast::same_video::found_again`]), by its length
/// when the address leaves a doubt: the article's other videos are other jobs'. An unnamed player's
/// stream or another article's is not looked at.
async fn found_in_article_again(
    repo: &Repository,
    engine: &BroadcastEngine,
    job: &omni_core::models::Job,
    owner: &str,
    article: &str,
    lost: &str,
    egress_allow: &omni_core::net::CidrSet,
    cancel: &CancellationToken,
) -> Again {
    use omni_broadcast::same_video::{found_again, FoundAgain};
    let job_id = job.id;
    note_event(repo, job_id, "INFO", Some(JobStage::Extract), "The video's address no longer answers; reading its article again for the new one");
    let article = match egress::vet_url(article, egress_allow).await {
        Ok(a) => a,
        Err(_) => return Again::No,
    };
    let Some(sniffed) = until_cancelled(cancel, StreamSniffer::extract_within(&article, 25)).await else { return Again::Stop };
    if cancel.is_cancelled() || !still_ours(repo, job_id, owner) {
        return Again::Stop;
    }
    let Ok(mut bundle) = sniffed.media else { return Again::No };
    let own: Vec<String> =
        bundle.all_streams.iter().filter(|u| !bundle.meta.get(*u).is_some_and(|m| m.frame || m.elsewhere)).cloned().collect();
    let streams = match egress::screen_candidates(own, egress_allow).await {
        egress::Screened::Kept { urls, .. } => urls,
        egress::Screened::AllInternal { .. } => return Again::No,
    };
    // The article's other jobs: their addresses, and their lengths. When they cannot be read, nothing is certain.
    let Some(Ok(family)) = job.parent_job_id.map(|p| repo.jobs_with_children(p)) else { return Again::No };
    let family: Vec<_> = family.into_iter().filter(|j| j.id != job_id).collect();
    let others: Vec<String> = family.iter().map(|j| j.url.clone()).collect();
    let found = match found_again(&streams, lost, &others) {
        FoundAgain::Certain(url) => Some(url),
        FoundAgain::No => None,
        FoundAgain::IfLengthAgrees(url) => {
            let probes = omni_broadcast::downloader::ProbeCache::new();
            let session = omni_broadcast::downloader::ProbeSession {
                referer: Some(&bundle.referer),
                user_agent: Some(&bundle.user_agent),
                cookie_header: None,
            };
            let length = tokio::select! {
                i = engine.stream_length(&probes, job_id, &url, session) => i.and_then(|i| i.duration_secs),
                _ = cancel.cancelled() => return Again::Stop,
            };
            let known: Vec<f64> = family.iter().map(|j| j.video_secs()).collect();
            is_its_length(length, job.video_secs(), &known).then_some(url)
        }
    };
    match found {
        Some(url) => {
            info!("Job #{job_id}: found again in its article at {}", omni_core::cookies::host_and_path(&url));
            note_event(repo, job_id, "INFO", Some(JobStage::Extract), &format!("Found again in the article: {url}"));
            bundle.primary_stream = url;
            Again::Found(Box::new(bundle))
        }
        None => {
            note_event(repo, job_id, "WARN", Some(JobStage::Extract), "The article no longer shows this video with certainty");
            Again::No
        }
    }
}

/// Whether `length` is that of the video queued with length `queued` (0: not known), and nearer to
/// it than to any of the article's `others`.
fn is_its_length(length: Option<f64>, queued: f64, others: &[f64]) -> bool {
    let Some(d) = length.filter(|_| queued > 0.0) else { return false };
    let off = (d - queued).abs();
    off <= omni_broadcast::same_video::SAME_LENGTH_SECS && !others.iter().any(|o| *o > 0.0 && (d - o).abs() <= off)
}

/// The candidates of yt-dlp's page scan for [`omni_broadcast::downloader::choose_primary`],
/// in page order, and the meta that marks the glomex contextual lists (`cl-…`)
/// among them. A contextual list is held: never the job's video while another
/// is on the page. Nothing else is known to be held here (P3.14).
fn page_scan_cands(
    videos: &[String],
) -> (Vec<omni_broadcast::downloader::Cand>, std::collections::HashMap<String, omni_browser::sniffer::StreamMeta>) {
    let contextual = |u: &str| omni_browser::glomex::parse_embed(u).is_some_and(|e| e.is_contextual_list());
    let cands = videos
        .iter()
        .map(|u| omni_broadcast::downloader::Cand {
            url: u.clone(),
            held: contextual(u),
            probe_able: omni_broadcast::downloader::is_video_platform(u),
        })
        .collect();
    let meta = videos
        .iter()
        .filter(|u| contextual(u))
        .map(|u| (u.clone(), omni_browser::sniffer::StreamMeta { in_article: None, contextual: true, link: false, elsewhere: false, declared: false, fallback: false, frame: false, embedded: false }))
        .collect();
    (cands, meta)
}

/// `streams` split into the page's own and those the sniffer found in a card of another article
/// of the site (P21.5), each in the order given.
fn split_other_stories(
    streams: Vec<String>,
    meta: &std::collections::HashMap<String, omni_browser::sniffer::StreamMeta>,
) -> (Vec<String>, Vec<String>) {
    streams.into_iter().partition(|u| !meta.get(u).is_some_and(|m| m.elsewhere))
}

/// `streams` without a fallback the sniffer kept behind the page's Dailymotion video (P21.7),
/// while a Dailymotion video is still among them and the fallback is not the job's own
/// `primary`: the same video, never queued or offered as a second one.
fn without_fallbacks(
    streams: Vec<String>,
    primary: &str,
    meta: &std::collections::HashMap<String, omni_browser::sniffer::StreamMeta>,
) -> Vec<String> {
    // Dailymotion gone (dead or live, already out of `streams`): the page's own file is an
    // ordinary stream again, queued or offered as any other.
    if !streams.iter().any(|u| u.starts_with("https://www.dailymotion.com/video/")) {
        return streams;
    }
    streams.into_iter().filter(|u| u == primary || !meta.get(u).is_some_and(|m| m.fallback)).collect()
}

/// `streams` without an unnamed player page (P21.6a) that is not the job's own `primary`: such
/// a page goes through yt-dlp only as the job's video, held for MCR. As a sibling it would be
/// delivered without approval, so it is never queued or offered.
fn without_other_frames(
    streams: Vec<String>,
    primary: &str,
    meta: &std::collections::HashMap<String, omni_browser::sniffer::StreamMeta>,
) -> Vec<String> {
    streams.into_iter().filter(|u| u == primary || !meta.get(u).is_some_and(|m| m.frame)).collect()
}

/// The site's furniture to offer to MCR: never an unnamed player page (P21.6a).
fn offerable_furniture(
    furniture: &[omni_core::site_videos::Furniture],
    meta: &std::collections::HashMap<String, omni_browser::sniffer::StreamMeta>,
) -> Vec<omni_core::site_videos::Furniture> {
    furniture.iter().filter(|f| !meta.get(&f.url).is_some_and(|m| m.frame)).cloned().collect()
}

/// An unnamed player of the article, and what its page showed.
#[derive(Clone, Copy)]
pub(crate) struct PlayerSeen<'a> {
    pub page: &'a str,
    /// The address the job downloads.
    pub stream: &'a str,
    /// Every unnamed player page of the article body.
    pub pages: &'a [String],
    pub players: &'a omni_browser::sniffer::ArticlePlayers,
    /// What the site shows on its other articles too (P3.16): a player's page may be there
    /// while the stream it played, new for every article, is not.
    pub furniture: &'a [String],
}

/// How the job's sniffed video is delivered.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SniffedDelivery {
    pub mode: omni_broadcast::pipeline::DeliveryMode,
    /// The player's host, which MCR's decision on the video teaches (P21.6e).
    pub host: Option<String>,
    why: Option<Why>,
}

impl SniffedDelivery {
    /// The run of it ended. Unless its video is in the watchfolder, or finished and
    /// waiting for it, the job has delivered nothing of the player; a held one says why.
    fn settle(&self, repo: &Repository, job_id: i64, owner: &str, result: &Result<omni_broadcast::pipeline::RunOutcome>) {
        use omni_broadcast::pipeline::RunOutcome;
        if self.host.is_some() && !matches!(result, Ok(RunOutcome::Delivered)) {
            if let Err(e) = repo.clear_auto_player(job_id, owner) {
                warn!("Job #{job_id}: the mark of a player's delivery could not be cleared: {e:#}");
            }
        }
        if let (Ok(RunOutcome::Held), Some(why)) = (result, self.why) {
            if let Err(e) = repo.set_held_why(job_id, owner, why.as_str()) {
                warn!("Job #{job_id}: why its video waits could not be recorded: {e:#}");
            }
        }
    }
}

/// How the job's sniffed video is delivered: the site's own (`player` is `None`) goes to
/// the watchfolder; one an unnamed player gave is judged ([`auto_decision::judge_player`],
/// P28.2). One that may go by itself is recorded as such first, under the lease. `None`: the
/// lease is gone, nothing may be downloaded or delivered.
pub(crate) fn sniffed_delivery(repo: &Repository, job_id: i64, owner: &str, cfg: &repair::RepairCfg, player: Option<PlayerSeen>) -> Option<SniffedDelivery> {
    use omni_broadcast::pipeline::DeliveryMode;
    let Some(p) = player else { return Some(SniffedDelivery { mode: DeliveryMode::Deliver, host: None, why: None }) };
    let host = omni_core::urlnorm::player_host(p.page);
    let standing = match host.as_deref().map(|h| repo.player_host_approved(h)) {
        Some(Ok(Some(true))) => HostStanding::Approved,
        Some(Ok(Some(false))) => HostStanding::Rejected,
        Some(Ok(None)) => HostStanding::Unknown,
        Some(Err(e)) => {
            warn!("Job #{job_id}: MCR's decisions on the player could not be read; the video waits: {e:#}");
            HostStanding::Unreadable
        }
        None => HostStanding::Unreadable,
    };
    let name = host.as_deref().unwrap_or("an unknown host");
    // MCR refused a video of this job: whatever the player, the next one is shown first.
    let wrong_before = repo.job_had_wrong_video(job_id).unwrap_or_else(|e| {
        warn!("Job #{job_id}: its earlier decisions could not be read; the video waits: {e:#}");
        true
    });
    let page_key = omni_core::site_videos::video_key(p.page);
    let judged = auto_decision::judge_player(&PlayerEvidence {
        auto_approve: cfg.auto_approve,
        host: standing,
        page: p.page,
        stream: p.stream,
        frame_pages: p.pages,
        picture_only: &p.players.picture_only,
        page_on_other_articles: p.furniture.iter().any(|f| omni_core::site_videos::video_key(f) == page_key),
        video_ads: p.players.video_ads,
    });
    let decision = if wrong_before { Decision::Hold(Some(Why::WrongBefore)) } else { judged };
    let hold = |why: Option<Why>| {
        let reason = why.map(|w| format!(" ({})", w.as_str())).unwrap_or_default();
        info!("Job #{job_id}: the video of the player at {name} waits for MCR approval{reason}");
        let line = format!("The video came from the player at {name}; it waits for MCR approval{reason}. MCR's decision counts for the next videos of this player.");
        note_event(repo, job_id, "INFO", Some(JobStage::Extract), &line);
        SniffedDelivery { mode: DeliveryMode::Hold { hold_hours: cfg.hold_hours, held_max_bytes: cfg.held_max_bytes }, host: host.clone(), why }
    };
    let min_secs = match (decision, host.as_deref()) {
        (Decision::Hold(why), _) => return Some(hold(why)),
        (Decision::Auto { .. }, None) => return Some(hold(None)),
        (Decision::Auto { min_secs }, Some(h)) => match repo.set_auto_player(job_id, owner, h) {
            Ok(true) => min_secs,
            Ok(false) => return None,
            Err(e) => {
                // Never delivered without its record: «Λάθος βίντεο» could not reach the player.
                warn!("Job #{job_id}: the player's delivery could not be recorded; the video waits: {e:#}");
                return Some(hold(None));
            }
        },
    };
    let known = if standing == HostStanding::Approved { ", which MCR approved before" } else { "" };
    info!("Job #{job_id}: the video of the player at {name}{known} needs no approval if it has sound and at least {min_secs} s");
    let line = format!("The video came from the player at {name}{known}; it goes to the watchfolder without approval if it has sound and is at least {min_secs} s long");
    note_event(repo, job_id, "INFO", Some(JobStage::Extract), &line);
    let others = p.pages.iter().filter(|u| u.as_str() != p.page).count();
    if others > 0 {
        note_event(repo, job_id, "WARN", Some(JobStage::Extract), &format!("The article has {others} more player(s) that the browser could not name; only the first one's video is taken"));
    }
    Some(SniffedDelivery { mode: DeliveryMode::Judged { min_secs, hold_hours: cfg.hold_hours, held_max_bytes: cfg.held_max_bytes }, host, why: None })
}

/// The browser's cookies for a request: the article site's never go to an unnamed player's
/// host (P21.6a).
fn frame_cookies(is_frame: bool, cookies: Option<&str>) -> Option<&str> {
    if is_frame {
        None
    } else {
        cookies
    }
}

/// Record that the job's video comes from an unnamed player (P22.4): no other job is made from
/// its archived file, whatever MCR decides of that player later.
fn mark_from_player(repo: &Repository, job_id: i64, owner: &str) {
    if let Err(e) = repo.set_leased_extraction_method(job_id, owner, Some("player")) {
        warn!("Job #{job_id}: could not record that its video is a player's: {e:#}");
    }
}

/// The sniffed streams the page assessment counts as the page's video: not an unnamed player
/// page (P21.6a), which says nothing of the page's own video.
fn frame_free(streams: &[String], frames: &[String]) -> Vec<String> {
    streams.iter().filter(|u| !frames.contains(u)).cloned().collect()
}

/// `streams` without the social posts yt-dlp says have no video, in page
/// order (P3.13). YouTube is not asked (it has no photo posts) and raw
/// streams cannot be; a post that cannot be checked (network, login) stays.
/// About a second per post with the folder build of yt-dlp.
async fn without_videoless_posts(
    repo: &Repository,
    engine: &BroadcastEngine,
    probes: &omni_broadcast::downloader::ProbeCache,
    job_id: i64,
    streams: &[String],
    cancel: &CancellationToken,
) -> Vec<String> {
    use omni_broadcast::downloader::{is_video_platform, is_youtube};
    // One post under two addresses (".../visegrad24/status/N" and
    // ".../i/status/N") is asked about, and kept, once.
    let mut seen = std::collections::HashSet::new();
    let once: Vec<(usize, &String)> =
        streams.iter().enumerate().filter(|(_, u)| seen.insert(omni_core::urlnorm::normalize(u))).collect();
    let asked: Vec<String> =
        once.iter().filter(|(i, u)| *i < 12 && is_video_platform(u) && !is_youtube(u)).map(|(_, u)| u.to_string()).collect();
    let answers = omni_broadcast::pacing::ask_together(&asked, |url| async move {
        // Dropping the future kills yt-dlp (run_capture sets kill_on_drop).
        tokio::select! {
            r = engine.post_has_video(probes, job_id, &url) => r,
            _ = cancel.cancelled() => None,
        }
    })
    .await;
    let no_video: std::collections::HashSet<&String> =
        asked.iter().zip(answers).filter(|(_, a)| *a == Some(false)).map(|(u, _)| u).collect();
    let mut kept = Vec::with_capacity(streams.len());
    for (_, url) in once {
        if no_video.contains(url) {
            info!("Job #{job_id}: an embedded post on {} has no video; not a candidate", omni_core::urlnorm::site_for_log(url));
            let _ = repo.record_event(job_id, "INFO", Some(JobStage::Extract), &format!("Embedded post without a video, skipped: {url}"));
            continue;
        }
        kept.push(url.clone());
    }
    kept
}

/// Whether the video named by the article's text, which failed with `text`, sets the job's waits
/// (P23.5): not when the page's own failure `page` may pass, unless the browser saw that the page
/// holds no video (`kept`, P25.5). A stream that is still live is then waited for as one.
fn waits_for_text(text: ErrorCode, page: ErrorCode, kept: bool) -> bool {
    text.is_retryable() && (kept || !page.is_retryable())
}

/// Whether yt-dlp's failure on a page is kept when the browser then saw no video in it.
fn may_pass(code: ErrorCode) -> bool {
    code.is_retryable() && code != ErrorCode::Http403
}

fn no_video_in_page() -> anyhow::Error {
    anyhow::anyhow!("{}: no video found in the page", ErrorCode::NoStreamFound.as_str()).context(ErrorCode::NoStreamFound.as_str())
}

/// The job's failure once the sniffer has also come back empty-handed.
///
/// A page the browser opened and found no video on is reported as that
/// (NO_STREAM_FOUND): yt-dlp's "Unsupported URL" for a news article only
/// means it has no extractor for the portal, which is why the sniffer ran,
/// and told MCR to "try a direct video link" for an article that has none.
/// A browser that never got that far leaves yt-dlp's failure standing.
/// So does a failure that may pass (P25.5), a dropped connection or a timeout: it
/// is not "no video", and its retries come first. Not a refusal (HTTP 403): many
/// sites refuse yt-dlp and show the browser the whole page.
fn after_failed_sniff(previous: anyhow::Error, sniff_err: anyhow::Error) -> anyhow::Error {
    match sniff_err.downcast_ref::<omni_browser::BrowserError>() {
        Some(omni_browser::BrowserError::NoStreamFound(_)) if !may_pass(classify_pipeline_error(&previous)) => no_video_in_page(),
        // The link opened as an image (P15.5): a photo, not a page.
        Some(omni_browser::BrowserError::IsPhoto(_)) => {
            anyhow::anyhow!("{}: the link is a photo, not a video", ErrorCode::IsPhoto.as_str())
                .context(ErrorCode::IsPhoto.as_str())
        }
        _ => previous,
    }
}

/// Whether the browser opened the page and found no video in it (P21.6b): not a
/// timeout, a browser that did not start, a page that did not open, or a photo.
fn sniff_saw_nothing_in(sniff_err: &anyhow::Error) -> bool {
    sniff_err
        .chain()
        .any(|c| matches!(c.downcast_ref::<omni_browser::BrowserError>(), Some(omni_browser::BrowserError::NoStreamFound(_))))
}

/// The number of videos in yt-dlp's generic page scan that are not taken (P21.6b):
/// after the browser read the article and found no video, a generic scan that lists
/// two or more raw videos (none on a video platform) holds the page's other stories,
/// and its entry 1 is not the article's. `None` when yt-dlp's own pick may be tried.
fn generic_playlist_refused(saw_nothing: bool, scan: Option<&omni_broadcast::downloader::PageScan>) -> Option<usize> {
    let scan = scan?;
    let refused = saw_nothing
        && scan.generic_only
        && !scan.hand_off_only
        && scan.videos.len() >= 2
        && scan.videos.iter().all(|u| !omni_broadcast::downloader::is_video_platform(u));
    refused.then_some(scan.videos.len())
}

/// `run`, or `None` when the job's cancel (MCR's cancel, a lost lease) fires
/// first. Dropping `run` closes the browser it started (P17.16).
async fn until_cancelled<T>(cancel: &CancellationToken, run: impl std::future::Future<Output = T>) -> Option<T> {
    tokio::select! {
        r = run => Some(r),
        _ = cancel.cancelled() => None,
    }
}

/// Whether the run's failure is a photo (P15.5).
fn is_photo_failure(result: &Result<omni_broadcast::pipeline::RunOutcome>) -> bool {
    result.as_ref().err().is_some_and(|e| classify_pipeline_error(e) == ErrorCode::IsPhoto)
}

/// A link that turned out to be a photo ends quietly (P15.5): CANCELLED with
/// IS_PHOTO, by the lease holder, with no retry, no second look at the page,
/// no repair and no site-health record. MCR does not take photos, so nothing
/// waits for a person. Returns whether `code` was a photo: the caller is done
/// either way. A job no longer ours gets nothing written (`finish` refuses).
fn finish_photo(repo: &Repository, job_id: i64, owner: &str, code: ErrorCode, message: &str) -> Result<bool> {
    if code != ErrorCode::IsPhoto {
        return Ok(false);
    }
    if repo.finish(job_id, owner, JobStatus::Cancelled, Some(code.as_str()), Some(message), None)? {
        info!("Job #{job_id}: the link is a photo, not a video; closed without review");
    } else {
        warn!("Job #{job_id}: a photo, but the job is no longer ours; nothing written");
    }
    Ok(true)
}

/// Whether the engine stopped because this worker no longer holds the job
/// (P1.14). Nothing more may be written for it: `finish` and `requeue_after`
/// would refuse, but the events and sniffing would not.
/// A file-locker share's failure, with every address in its text replaced by
/// the link that was sent (P11.15a2): what the card, the history and the log
/// show never holds the share's key or a signed download link. The code stays
/// readable in the chain; a lost lease is passed on as it is (it names no address).
pub(crate) fn scrub_locker_error(e: anyhow::Error, sent: &str) -> anyhow::Error {
    if e.downcast_ref::<omni_broadcast::pipeline::LeaseLost>().is_some() {
        return e;
    }
    let cause = omni_core::locker::scrub_addresses(&readable_cause(&e), sent);
    let chain = omni_core::locker::scrub_addresses(&diagnostic_chain(&e), sent);
    anyhow::anyhow!(cause).context(chain)
}

fn lost_lease<T>(result: &anyhow::Result<T>) -> bool {
    matches!(result, Err(e) if e.downcast_ref::<omni_broadcast::pipeline::LeaseLost>().is_some())
}

/// Every video the page offers is live, or a premiere not yet started (P11.7):
/// an INFO line in the history and the failure, whose code travels in the
/// context only, so no text names it twice. The one ERROR line of the failure
/// is the review hint, when it goes to review; a stream checked again later
/// gets the requeue's WARN instead.
fn every_video_is_live(repo: &Repository, job_id: i64) -> Result<anyhow::Error> {
    note_event(repo, job_id, "INFO", Some(JobStage::Extract), "Every video found on the page is a live stream");
    Ok(anyhow::anyhow!("every video on the page is live").context(ErrorCode::LiveStream.as_str()))
}

/// The one readable line for a failure's `error_message` (P7.15): the root
/// cause, without the code strings the pipeline wraps around it.
/// The error chain for the job's DEBUG diagnostic, as `{e:#}` would print it,
/// minus a bare code layer whose next layer already starts with that code: the
/// pipeline adds `.context(code)` to a download error that names its code itself,
/// which printed "LIVE_STREAM: LIVE_STREAM: …" (2026-10-19).
fn diagnostic_chain(e: &anyhow::Error) -> String {
    let parts: Vec<String> = e.chain().map(|c| c.to_string()).collect();
    let mut kept: Vec<&str> = Vec::new();
    for (i, part) in parts.iter().enumerate() {
        let repeated = ErrorCode::from_code(part).is_some()
            && parts.get(i + 1).is_some_and(|next| next.starts_with(part.as_str()));
        if !repeated {
            kept.push(part);
        }
    }
    kept.join(": ")
}

pub(crate) fn readable_cause(e: &anyhow::Error) -> String {
    const CAP: usize = 300;
    const TAIL: &str = ". stderr tail: ";
    let outer = format!("{e}");
    let chain: Vec<String> = e.chain().map(|c| c.to_string()).collect();
    let Some(ri) = chain.iter().rposition(|s| ErrorCode::from_code(s).is_none()) else { return outer };
    let root = &chain[ri];

    let strip = |mut text: &str| -> String {
        loop {
            let before = text;
            if let Some(rest) = text.strip_prefix("ERROR:") {
                text = rest.trim_start();
            }
            for code in ErrorCode::ALL {
                if let Some(rest) = text.strip_prefix(code.as_str()).and_then(|r| r.strip_prefix(':')) {
                    text = rest.trim_start();
                }
            }
            if text == before {
                return text.trim().to_string();
            }
        }
    };

    let text = if let Some((header, tail)) = root.split_once(TAIL) {
        // A tool that failed (omni_core::process): keep "exited / timed out",
        // add the tail's FIRST line that names an error. FFmpeg 7+ follows
        // the cause ("Error while opening encoder - maybe incorrect
        // parameters…") with generic thread-teardown lines that also say
        // "error"; those name nothing (seen with the installed FFmpeg 9).
        const GENERIC: [&str; 5] = [
            "Conversion failed!",
            "Task finished with error code",
            "Terminating thread with return code",
            "Error sending frames to consumers",
            "Nothing was written into output file",
        ];
        let header = strip(header);
        let hit = tail
            .lines()
            .map(|l| without_log_prefixes(l.trim()))
            .find(|l| l.to_ascii_lowercase().contains("error") && !GENERIC.iter().any(|g| l.contains(g)));
        match hit {
            Some(l) => format!("{header}: {}", strip(l)),
            None => header,
        }
    } else {
        // A stderr tail: the ERROR line if there is one, else the last line with text.
        let lines: Vec<&str> = root.lines().map(str::trim).filter(|l| !l.is_empty()).collect();
        let line = lines.iter().rev().find(|l| l.contains("ERROR")).or(lines.last()).copied().unwrap_or("");
        let line = strip(line);
        // A bare OS or serde error says little alone; keep what was being done.
        // The OS error goes first: a parent quoting two long paths
        // ("Failed copying … to …") would otherwise push it past the cap.
        let parent = ri.checked_sub(1).map(|i| chain[i].as_str());
        match parent {
            Some(p) if lines.len() <= 1 && ErrorCode::from_code(p).is_none() && !p.trim().is_empty() && !line.is_empty() => {
                format!("{line} ({})", p.trim())
            }
            _ => line,
        }
    };
    if text.is_empty() {
        return outer;
    }
    if text.chars().count() > CAP {
        let cut: String = text.chars().take(CAP).collect();
        return format!("{}…", cut.trim_end());
    }
    text
}

/// "[vost#0:0/mpeg2video @ 000001] [enc:mpeg2video @ 000002] Error …" ->
/// "Error …": FFmpeg's per-component prefixes carry only addresses.
fn without_log_prefixes(mut line: &str) -> &str {
    while line.starts_with('[') {
        match line.find("] ") {
            Some(end) => line = line[end + 2..].trim_start(),
            None => break,
        }
    }
    line
}

/// Recover the error code the pipeline attached to a failure.
///
/// The pipeline wraps failures with `.context(code.as_str())`, so the code is in
/// the anyhow chain: the first code of `errors::CLASSIFIED` the chain's text
/// names as a whole token (`errors::code_in_text`). Anything unrecognised goes
/// to a human rather than being retried on a guess.
pub(crate) fn classify_pipeline_error(e: &anyhow::Error) -> ErrorCode {
    omni_broadcast::errors::code_in_text(&format!("{e:#}")).unwrap_or(ErrorCode::PipelineFailed)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// P17.10: at a Windows restart the whole stop (the 0.8 s pause, the
    /// delivery wait, the runtime's shutdown, the Event Log and final status)
    /// fits the time Windows waits for the service.
    #[test]
    fn a_windows_restart_waits_long_enough_for_the_whole_stop() {
        let stop = Duration::from_millis(800) + SHUTDOWN_DELIVERY_BUDGET + crate::RUNTIME_SHUTDOWN_BUDGET + Duration::from_secs(5);
        assert!(stop <= omni_service::PRESHUTDOWN_TIMEOUT, "{stop:?} > {:?}", omni_service::PRESHUTDOWN_TIMEOUT);
    }

    /// P2.15: a stop lets a job that reached the watchfolder step finish, so it
    /// leaves neither a stale `.tmp` holding its slug nor a requeue that
    /// delivers it twice; earlier stages are left to recovery at once.
    #[tokio::test]
    async fn a_stop_waits_for_a_delivering_job_and_for_nothing_else() {
        use omni_core::models::{JobStage, JobStatus};
        use std::time::Duration;
        let busy = omni_core::busy::BusyJobs::new();
        let budget = Duration::from_secs(5);

        // Nothing busy, and a job still transcoding: no wait.
        let t = std::time::Instant::now();
        assert_eq!(super::wait_for_deliveries(&busy, |_| None, budget).await, 0);
        let transcoding = busy.guard(1, "w1");
        assert_eq!(super::wait_for_deliveries(&busy, |_| Some((JobStatus::Running, JobStage::Transcode)), budget).await, 0);
        assert!(t.elapsed() < Duration::from_secs(1));

        // A delivering job is waited for until its worker is done with it.
        let delivering = busy.guard(2, "w2");
        let stage = |id: i64| Some((JobStatus::Running, if id == 2 { JobStage::Deliver } else { JobStage::Transcode }));
        let t = std::time::Instant::now();
        let done = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(600)).await;
            drop(delivering);
        });
        assert_eq!(super::wait_for_deliveries(&busy, stage, budget).await, 0);
        assert!(t.elapsed() >= Duration::from_millis(500), "returned before the delivery ended");
        done.await.unwrap();

        // One that never ends is given up on at the budget, and counted.
        let _stuck = busy.guard(3, "w3");
        let t = std::time::Instant::now();
        let left = super::wait_for_deliveries(&busy, |id| Some((JobStatus::Running, if id == 3 { JobStage::Archive } else { JobStage::Transcode })), Duration::from_millis(400)).await;
        assert_eq!(left, 1);
        assert!(t.elapsed() < Duration::from_secs(2));
        drop(transcoding);

        // A job already finished in the database is not waited for.
        assert!(!super::is_delivering(JobStatus::Completed, JobStage::Done));
        assert!(super::is_delivering(JobStatus::Running, JobStage::Deliver));
        assert!(!super::is_delivering(JobStatus::Running, JobStage::Verify));
    }

    #[tokio::test]
    async fn the_page_scan_never_picks_a_contextual_list_or_a_live_video() {
        use omni_broadcast::downloader::{choose_primary, Choice, Probe};
        let cl = "https://player.glomex.com/integration/1/iframe-player.html?integrationId=i1&playlistId=cl-abc".to_string();
        let live = "https://www.youtube.com/watch?v=liveliveli1".to_string();
        let x = "https://x.com/i/status/2".to_string();
        let run = |videos: Vec<String>, live: String| async move {
            let (cands, meta) = page_scan_cands(&videos);
            let l = live.clone();
            (choose_primary(&cands, 3, move |u| {
                let is = u == l;
                async move { if is { Probe::Live } else { Probe::Ok } }
            })
            .await, meta)
        };
        // [cl-, LIVE youtube, x post] -> the x post.
        let (c, meta) = run(vec![cl.clone(), live.clone(), x.clone()], live.clone()).await;
        assert!(matches!(c, Choice::Primary { ref url, .. } if *url == x), "{c:?}");
        assert!(meta[&cl].contextual && meta.len() == 1);
        // [LIVE youtube, cl-] -> all live, not the cl- list.
        let (c, _) = run(vec![live.clone(), cl.clone()], live.clone()).await;
        assert!(matches!(c, Choice::AllLive { .. }), "{c:?}");
        // Nothing live: the first non-contextual, as before; a concrete clip keeps its place.
        let clip = "https://player.glomex.com/integration/1/iframe-player.html?integrationId=i1&playlistId=v-abc".to_string();
        let (c, meta) = run(vec![clip.clone(), x.clone()], String::new()).await;
        assert!(matches!(c, Choice::Primary { ref url, .. } if *url == clip), "{c:?}");
        assert!(meta.is_empty());
        let (c, _) = run(vec![cl.clone(), x.clone()], String::new()).await;
        assert!(matches!(c, Choice::Primary { ref url, .. } if *url == x), "{c:?}");
    }

    #[test]
    fn a_single_video_on_another_site_names_that_site_and_leaves_the_job_alone() {
        assert!(other_site("https://www.news.example/story/1", "https://x.com/a/status/1"));
        assert!(!other_site("https://www.news.example/story/1", "https://cdn.news.example/v/1"));
        // The hint is keyed on the embed's site while the job's own address stays the article.
        let dir = std::env::temp_dir().join(format!("omni-f6-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let repo = Repository::new(dir.join("omni.db")).unwrap();
        let article = "https://www.news.example/story/1";
        let embed = Some("https://x.com/a/status/1".to_string());
        assert_eq!(
            omni_broadcast::errors::hint_for_job(ErrorCode::LoginRequired, embed.as_deref().unwrap_or(article), &repo),
            omni_broadcast::errors::login_hint_el("x.com", false)
        );
        assert_eq!(
            omni_broadcast::errors::hint_for_job(ErrorCode::LoginRequired, None::<String>.as_deref().unwrap_or(article), &repo),
            ErrorCode::LoginRequired.hint_el()
        );
        drop(repo);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A scratch database that removes itself.
    struct ScratchDb(std::path::PathBuf);
    impl ScratchDb {
        fn new() -> (Self, Repository) {
            let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
            let dir = std::env::temp_dir().join(format!("omni-main-test-{}-{nanos}", std::process::id()));
            std::fs::create_dir_all(&dir).unwrap();
            let repo = Repository::new(dir.join("omni.db")).unwrap();
            (Self(dir), repo)
        }
    }
    impl Drop for ScratchDb {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// One leased job's run on a scratch database, with what the worker loop
    /// would hand it (P11.8).
    struct LeasedRun {
        db: ScratchDb,
        ctx: JobRunCtx,
        busy: omni_core::busy::BusyJobs,
        gate: omni_core::update_gate::UpdateGate,
        jobs: Arc<tokio::sync::Semaphore>,
        downloads: Arc<tokio::sync::Semaphore>,
    }

    impl LeasedRun {
        fn new(heartbeat: Duration) -> Self {
            let (db, repo) = ScratchDb::new();
            let engine = Arc::new(BroadcastEngine::new(
                repo.clone(),
                db.0.join("bin").join("yt-dlp.exe"),
                db.0.join("bin").join("ffmpeg.exe"),
                db.0.join("bin").join("ffprobe.exe"),
                db.0.join("bin").join("bmxtranswrap.exe"),
                db.0.join("temp"),
                db.0.join("watch"),
            ));
            let mut ctx = JobRunCtx::new(repo, engine, HealthState::new());
            ctx.heartbeat_interval = heartbeat;
            Self {
                db,
                ctx,
                busy: omni_core::busy::BusyJobs::new(),
                gate: omni_core::update_gate::UpdateGate::new(),
                jobs: Arc::new(tokio::sync::Semaphore::new(1)),
                downloads: Arc::new(tokio::sync::Semaphore::new(1)),
            }
        }

        fn repo(&self) -> &Repository {
            &self.ctx.repo
        }

        /// Queue job `n` and lease it as `owner` for `lease_secs`.
        fn queue_and_lease(&self, n: u32, owner: &str, lease_secs: i64) -> i64 {
            let id = self
                .repo()
                .enqueue(
                    &omni_core::models::NewJob::new(format!("https://example.gr/p118/{n}"), format!("{n}_ELENI_P118"), "ELENI"),
                    omni_core::repository::DEFAULT_DEDUP_WINDOW_HOURS,
                )
                .unwrap()
                .job_id();
            assert_eq!(self.repo().lease_job(owner, lease_secs).unwrap().map(|j| j.id), Some(id));
            id
        }

        /// What the worker loop hands the run of `id`, and the run's token.
        fn leased(&self, id: i64, owner: &str) -> (LeasedJob, CancellationToken) {
            let busy = self.busy.guard(id, owner);
            let token = busy.token();
            let leased = LeasedJob {
                job_id: id,
                owner: owner.to_string(),
                busy,
                gate_pass: self.gate.try_enter().expect("no update pending"),
                job_slot: self.jobs.clone().try_acquire_owned().expect("a job slot"),
                download_slot: Some(self.downloads.clone().try_acquire_owned().expect("a download slot")),
            };
            (leased, token)
        }

        fn job(&self, id: i64) -> omni_core::models::Job {
            self.repo().get_job(id).unwrap().unwrap()
        }

        fn internal_error_lines(&self, id: i64) -> Vec<omni_core::models::JobEvent> {
            self.repo()
                .get_job_events(id, 100)
                .unwrap()
                .into_iter()
                .filter(|e| e.message.starts_with("Internal error while running the job"))
                .collect()
        }

        /// Whether every run's heartbeat task has ended (within a second).
        async fn heartbeats_stopped(&self) -> bool {
            for _ in 0..100 {
                if self.ctx.heartbeats.lock().unwrap().iter().all(|h| h.is_finished()) {
                    return true;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            false
        }

        /// The 30 s back-off is over.
        fn end_backoff(&self, id: i64) {
            rusqlite::Connection::open(self.db.0.join("omni.db"))
                .unwrap()
                .execute("UPDATE queue SET not_before = NULL WHERE id = ?1", rusqlite::params![id])
                .unwrap();
        }
    }

    /// P11.8: a panic in the job's body left the heartbeat renewing the lease
    /// for ever, so the job stayed RUNNING until the daemon restarted.
    #[tokio::test]
    async fn a_panicking_job_goes_back_to_the_queue_and_its_heartbeat_stops() {
        let r = LeasedRun::new(HEARTBEAT_INTERVAL);
        let id = r.queue_and_lease(1, "w1", LEASE_SECS);
        let (leased, token) = r.leased(id, "w1");
        run_leased_job(&r.ctx, leased, |_| async { panic!("the stderr of https://cdn.example.gr/v/1.mp4?sig=SECRET1 ended") }).await;

        assert!(token.is_cancelled(), "the run's token must fire when the run ends");
        assert!(r.heartbeats_stopped().await, "the heartbeat still runs after the job ended");
        let job = r.job(id);
        assert_eq!(job.status, JobStatus::Pending);
        assert_eq!(job.lease_owner, None);
        assert_eq!(job.lease_expires_at, None);
        assert!(job.not_before.is_some_and(|t| t > chrono::Utc::now()), "requeued without a back-off: {:?}", job.not_before);
        assert_eq!(job.attempts, 1);
        assert_eq!(job.error_code.as_deref(), Some(ErrorCode::PipelineFailed.as_str()));
        let lines = r.internal_error_lines(id);
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert_eq!(lines[0].level, "ERROR");
        assert!(lines[0].message.contains("cdn.example.gr/v/1.mp4"), "{}", lines[0].message);
        assert!(!lines[0].message.contains("SECRET1"), "an address's query reached the job: {}", lines[0].message);
    }

    #[tokio::test]
    async fn a_second_panic_sends_the_job_to_review() {
        let r = LeasedRun::new(HEARTBEAT_INTERVAL);
        let id = r.queue_and_lease(1, "w1", LEASE_SECS);
        let (leased, _) = r.leased(id, "w1");
        run_leased_job(&r.ctx, leased, |_| async { panic!("first run") }).await;
        assert_eq!(r.job(id).status, JobStatus::Pending);

        r.end_backoff(id);
        assert_eq!(r.repo().lease_job("w2", LEASE_SECS).unwrap().map(|j| j.id), Some(id));
        let (leased, _) = r.leased(id, "w2");
        let index = 7;
        run_leased_job(&r.ctx, leased, move |_| async move { panic!("index {index} out of range in the second run") }).await;

        let job = r.job(id);
        assert_eq!(job.status, JobStatus::RequiresReview);
        assert_eq!(job.attempts, 2);
        assert_eq!(job.lease_owner, None);
        assert_eq!(job.error_code.as_deref(), Some(ErrorCode::PipelineFailed.as_str()));
        assert_eq!(job.error_message.as_deref(), Some("internal error (panic): index 7 out of range in the second run"));
        assert!(r.heartbeats_stopped().await);
    }

    /// P25.7: the one retry after an internal error has the age limit of every automatic retry.
    #[tokio::test]
    async fn a_first_panic_of_a_job_older_than_the_age_limit_goes_to_review() {
        let ago = |mins: i64| omni_core::timestamps::format(chrono::Utc::now() - chrono::Duration::minutes(mins));
        // (minutes since it was queued, since a person's retry, whether it runs again); the limit is 120.
        for (n, (queued, retried, again)) in [(121, None, false), (118, None, true), (600, Some(5), true)].into_iter().enumerate() {
            let r = LeasedRun::new(HEARTBEAT_INTERVAL);
            let id = r.queue_and_lease(n as u32 + 1, "w1", LEASE_SECS);
            rusqlite::Connection::open(r.db.0.join("omni.db"))
                .unwrap()
                .execute("UPDATE queue SET created_at = ?1, retry_from = ?2 WHERE id = ?3", rusqlite::params![ago(queued), retried.map(ago), id])
                .unwrap();
            let (leased, _) = r.leased(id, "w1");
            run_leased_job(&r.ctx, leased, |_| async { panic!("first run") }).await;

            let job = r.job(id);
            let want = if again { JobStatus::Pending } else { JobStatus::RequiresReview };
            assert_eq!(job.status, want, "queued {queued} minutes ago, retried {retried:?}");
            assert_eq!((job.attempts, job.lease_owner.as_deref()), (1, None));
            assert_eq!(job.error_code.as_deref(), Some(ErrorCode::PipelineFailed.as_str()));
            assert_eq!(r.internal_error_lines(id).len(), 1);
            if !again {
                assert_eq!(job.error_message.as_deref(), Some("internal error (panic): first run"));
                assert!(r.repo().lease_job("w2", LEASE_SECS).unwrap().is_none(), "leased again");
            }
        }
    }

    /// P25.7: an approved video whose run fails before DELIVER keeps its one retry at any
    /// age: in review the held sweep would delete the file MCR approved.
    #[tokio::test]
    async fn a_first_panic_of_an_old_job_with_an_approved_video_is_still_requeued() {
        let r = LeasedRun::new(HEARTBEAT_INTERVAL);
        let id = r.queue_and_lease(1, "w1", LEASE_SECS);
        let (sha, until) = ("a".repeat(64), chrono::Utc::now() + chrono::Duration::hours(24));
        assert!(r.repo().hold_output(id, "w1", "temp/held/1/clip.mxf", 1000, &sha, Some(9.0), until).unwrap());
        assert!(r.repo().finish(id, "w1", JobStatus::AwaitingApproval, None, None, None).unwrap());
        assert!(r.repo().approve_held(id, &sha, "desk 1").unwrap());
        rusqlite::Connection::open(r.db.0.join("omni.db"))
            .unwrap()
            .execute(
                "UPDATE queue SET created_at = ?1, retry_from = ?1 WHERE id = ?2",
                rusqlite::params![omni_core::timestamps::format(chrono::Utc::now() - chrono::Duration::minutes(600)), id],
            )
            .unwrap();
        for want in [JobStatus::Pending, JobStatus::RequiresReview] {
            r.end_backoff(id);
            assert_eq!(r.repo().lease_job("w2", LEASE_SECS).unwrap().map(|j| j.id), Some(id));
            let (leased, _) = r.leased(id, "w2");
            run_leased_job(&r.ctx, leased, |_| async { panic!("before DELIVER") }).await;
            assert_eq!(r.job(id).status, want, "one retry, then review");
            assert!(r.repo().approved_held(id).unwrap().is_some());
        }
    }

    #[tokio::test]
    async fn a_normal_job_body_behaves_as_before() {
        let r = LeasedRun::new(Duration::from_millis(20));

        // Ok: the job is left exactly as the body left it (here: untouched).
        let id = r.queue_and_lease(1, "w1", LEASE_SECS);
        let (leased, token) = r.leased(id, "w1");
        run_leased_job(&r.ctx, leased, |_| async { Ok(()) }).await;
        let job = r.job(id);
        assert_eq!(job.status, JobStatus::Running);
        assert_eq!(job.lease_owner.as_deref(), Some("w1"));
        assert_eq!(job.error_code, None);
        assert!(token.is_cancelled());
        // Ten heartbeat intervals later the lease has not been renewed.
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert_eq!(r.job(id).lease_expires_at, job.lease_expires_at, "the heartbeat renewed a lease after the run ended");
        assert!(r.internal_error_lines(id).is_empty());
        r.repo().finish(id, "w1", JobStatus::Completed, None, None, None).unwrap();

        // Err on the first attempt, before DELIVER: tried once more, as a panic is (P17.5).
        let id = r.queue_and_lease(2, "w1", LEASE_SECS);
        let (leased, _) = r.leased(id, "w1");
        run_leased_job(&r.ctx, leased, |_| async { Err(anyhow::anyhow!("the stage table could not be written")) }).await;
        let job = r.job(id);
        assert_eq!(job.status, JobStatus::Pending);
        assert_eq!(job.lease_owner, None);
        assert_eq!(job.error_code.as_deref(), Some(ErrorCode::PipelineFailed.as_str()));
        assert_eq!(job.error_message.as_deref(), Some("the stage table could not be written"));
        assert_eq!(r.internal_error_lines(id).len(), 1);
        assert!(r.heartbeats_stopped().await);
        assert!(r.ctx.health.get(omni_core::health::checks::WORKERS).is_none(), "no panic, no amber");
    }

    #[tokio::test]
    async fn a_panic_releases_the_slot_and_the_busy_entry() {
        let r = LeasedRun::new(HEARTBEAT_INTERVAL);
        let id = r.queue_and_lease(1, "w1", LEASE_SECS);
        let (leased, _) = r.leased(id, "w1");
        // What the body saw: download slot held, busy entry, update-gate pass, permits taken.
        let seen = Arc::new(Mutex::new(None));
        let (engine, busy, gate, jobs, downloads, sink) =
            (r.ctx.engine.clone(), r.busy.clone(), r.gate.clone(), r.jobs.clone(), r.downloads.clone(), seen.clone());
        run_leased_job(&r.ctx, leased, move |_| async move {
            *sink.lock().unwrap() = Some((
                engine.holds_download_slot(id, "w1"),
                busy.contains(id),
                gate.active(),
                jobs.available_permits(),
                downloads.available_permits(),
            ));
            panic!("after everything was taken")
        })
        .await;

        assert_eq!(*seen.lock().unwrap(), Some((true, true, 1, 0, 0)), "the body did not run holding everything");
        assert!(!r.ctx.engine.holds_download_slot(id, "w1"), "the download slot was kept");
        assert!(!r.busy.contains(id), "the busy entry was kept: MCR could never queue the job again");
        assert_eq!(r.gate.active(), 0, "the update-gate pass was kept: a yt-dlp update would wait for ever");
        assert_eq!(r.jobs.available_permits(), 1, "the in-flight permit was kept");
        assert_eq!(r.downloads.available_permits(), 1, "the download permit was kept");
    }

    #[tokio::test]
    async fn a_panic_after_the_lease_was_lost_writes_nothing() {
        let r = LeasedRun::new(HEARTBEAT_INTERVAL);

        // The reaper took the job back and another worker leased it.
        let id = r.queue_and_lease(1, "w1", -5);
        let (leased, _) = r.leased(id, "w1");
        let repo = r.repo().clone();
        run_leased_job(&r.ctx, leased, move |_| async move {
            assert_eq!(repo.reap_expired_leases().unwrap(), (1, 0));
            assert!(repo.lease_job("w2", LEASE_SECS).unwrap().is_some());
            panic!("after the lease was lost")
        })
        .await;
        let job = r.job(id);
        assert_eq!(job.status, JobStatus::Running);
        assert_eq!(job.lease_owner.as_deref(), Some("w2"));
        assert_eq!(job.attempts, 2);
        assert_eq!(job.not_before, None);
        assert_eq!(job.error_code, None);
        assert!(r.internal_error_lines(id).is_empty());

        // MCR cancelled the job.
        let id = r.queue_and_lease(2, "w1", LEASE_SECS);
        let (leased, _) = r.leased(id, "w1");
        let repo = r.repo().clone();
        run_leased_job(&r.ctx, leased, move |_| async move {
            repo.cancel_job(id).unwrap();
            panic!("after MCR cancelled")
        })
        .await;
        let job = r.job(id);
        assert_eq!(job.status, JobStatus::Cancelled);
        assert_eq!(job.lease_owner, None);
        assert_eq!(job.error_code, None);
        assert_eq!(job.error_message, None);
        assert!(r.internal_error_lines(id).is_empty());
        // Still counted: the code panicked whoever owns the job now.
        assert_eq!(r.ctx.health.get(omni_core::health::checks::WORKERS).unwrap().state, omni_core::health::Health::Degraded);
    }

    /// A run whose body works until the test lets it finish (P25.8).
    struct WorkingRun {
        id: i64,
        token: CancellationToken,
        /// Lets the body finish the job as COMPLETED and return.
        finish: tokio::sync::oneshot::Sender<()>,
        /// What the body's `finish` answered, once the run is over.
        run: tokio::task::JoinHandle<Option<bool>>,
    }

    /// Queue job `n`, lease it as "w1" and start its run; returns once the body works.
    async fn start_working_run(r: &LeasedRun, n: u32) -> WorkingRun {
        let id = r.queue_and_lease(n, "w1", LEASE_SECS);
        let (leased, token) = r.leased(id, "w1");
        let (started, body_works) = tokio::sync::oneshot::channel();
        let (finish, may_finish) = tokio::sync::oneshot::channel::<()>();
        let (ctx, repo) = (r.ctx.clone(), r.repo().clone());
        let run = tokio::spawn(async move {
            let answer = Arc::new(Mutex::new(None));
            let sink = answer.clone();
            run_leased_job(&ctx, leased, move |_| async move {
                started.send(()).unwrap();
                may_finish.await?;
                *sink.lock().unwrap() = Some(repo.finish(id, "w1", JobStatus::Completed, None, None, None)?);
                Ok(())
            })
            .await;
            let answer = *answer.lock().unwrap();
            answer
        });
        body_works.await.expect("the body started");
        WorkingRun { id, token, finish, run }
    }

    /// The computer slept: the lease of `id` expired long ago.
    fn expire_lease(r: &LeasedRun, id: i64) {
        let n = rusqlite::Connection::open(r.db.0.join("omni.db"))
            .unwrap()
            .execute("UPDATE queue SET lease_expires_at = '2000-01-01T00:00:00.000Z' WHERE id = ?1", rusqlite::params![id])
            .unwrap();
        assert_eq!(n, 1);
    }

    /// P25.8: on wake every lease has expired, and the reaper's tick came before the
    /// runs' heartbeats: a second worker leased a job the first still ran. The job
    /// stays with its run, whose next heartbeat renews the lease.
    ///
    /// One thread runs this test and the heartbeat, so no heartbeat comes between
    /// two awaits here: the reaper is always first.
    #[tokio::test]
    async fn after_a_sleep_a_job_stays_with_the_run_that_still_works_on_it() {
        let r = LeasedRun::new(Duration::from_millis(20));
        let w1 = start_working_run(&r, 1).await;
        let id = w1.id;

        expire_lease(&r, id);
        assert_eq!(r.repo().reap_expired_leases_except(&r.busy).unwrap(), (0, 0));
        assert!(r.repo().lease_job("w2", LEASE_SECS).unwrap().is_none(), "a second worker leased a job its first run still works on");
        let job = r.job(id);
        assert_eq!((job.status, job.lease_owner.as_deref(), job.attempts), (JobStatus::Running, Some("w1"), 1));
        assert!(job.lease_expires_at.is_some_and(|t| t < chrono::Utc::now()), "the heartbeat came first: nothing was proved");
        assert!(!w1.token.is_cancelled(), "the run was told to stop");

        // The run's own heartbeat takes the lease up again.
        tokio::time::timeout(Duration::from_secs(10), async {
            while r.job(id).lease_expires_at.is_none_or(|t| t <= chrono::Utc::now()) {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the heartbeat did not renew the expired lease");
        assert!(!w1.token.is_cancelled());

        w1.finish.send(()).unwrap();
        assert_eq!(w1.run.await.unwrap(), Some(true), "the run could not finish its own job");
        let job = r.job(id);
        assert_eq!((job.status, job.lease_owner.as_deref(), job.attempts), (JobStatus::Completed, None, 1));
        let events = r.repo().get_job_events(id, 100).unwrap();
        assert_eq!(events.iter().filter(|e| e.message.starts_with("Leased by")).count(), 1, "{events:?}");
        assert!(events.iter().all(|e| !e.message.contains("Lease expired")), "{events:?}");
        assert!(!r.busy.contains(id));
        assert_eq!(r.repo().reap_expired_leases_except(&r.busy).unwrap(), (0, 0));
        assert!(r.repo().lease_job("w2", LEASE_SECS).unwrap().is_none(), "the finished job ran again");
    }

    /// The same scene with a reaper that does not know of the run, as before P25.8:
    /// what the test above prevents.
    #[tokio::test]
    async fn a_reaper_that_does_not_know_the_run_gives_its_job_to_a_second_worker() {
        let r = LeasedRun::new(Duration::from_millis(20));
        let w1 = start_working_run(&r, 1).await;
        let id = w1.id;

        expire_lease(&r, id);
        assert_eq!(r.repo().reap_expired_leases_except(&omni_core::busy::BusyJobs::new()).unwrap(), (1, 0));
        assert_eq!(r.repo().lease_job("w2", LEASE_SECS).unwrap().map(|j| j.id), Some(id));
        assert!(r.busy.contains(id), "the first run is over: no two workers on one job");
        assert!(!w1.token.is_cancelled(), "the first run already knows");

        // It learns of it only at its next heartbeat, and its body still works then.
        tokio::time::timeout(Duration::from_secs(10), w1.token.cancelled()).await.expect("the lost lease did not stop the run");
        assert!(r.busy.contains(id) && !w1.run.is_finished());

        w1.finish.send(()).unwrap();
        assert_eq!(w1.run.await.unwrap(), Some(false), "a run that lost its lease finished the job");
        let job = r.job(id);
        assert_eq!((job.status, job.lease_owner.as_deref(), job.attempts), (JobStatus::Running, Some("w2"), 2));
    }

    /// P25.8: a run that ended without settling its row is no longer busy with it,
    /// so the reaper takes the job back as before.
    #[tokio::test]
    async fn the_reaper_requeues_a_job_whose_run_ended_without_settling_it() {
        let r = LeasedRun::new(HEARTBEAT_INTERVAL);
        let id = r.queue_and_lease(1, "w1", LEASE_SECS);
        let (leased, _) = r.leased(id, "w1");
        run_leased_job(&r.ctx, leased, |_| async { Ok(()) }).await;
        assert_eq!(r.job(id).status, JobStatus::Running);

        expire_lease(&r, id);
        assert_eq!(r.repo().reap_expired_leases_except(&r.busy).unwrap(), (1, 0));
        let job = r.job(id);
        assert_eq!((job.status, job.lease_owner.as_deref(), job.attempts), (JobStatus::Pending, None, 1));
    }

    #[tokio::test]
    async fn the_workers_line_goes_amber_after_a_panic_and_green_a_day_later() {
        use omni_core::health::{checks, Health};
        let r = LeasedRun::new(HEARTBEAT_INTERVAL);
        r.ctx.refresh_health();
        let line = r.ctx.health.get(checks::WORKERS).expect("a workers line");
        assert_eq!((line.state, line.detail.as_deref()), (Health::Ok, Some("running")));

        let id = r.queue_and_lease(1, "w1", LEASE_SECS);
        let (leased, _) = r.leased(id, "w1");
        run_leased_job(&r.ctx, leased, |_| async { panic!("boom") }).await;
        let line = r.ctx.health.get(checks::WORKERS).unwrap();
        assert_eq!(line.state, Health::Degraded, "amber, never red: other jobs still run");
        assert_eq!(line.detail.as_deref(), Some("1 job(s) hit an internal error in the last 24 h"));
        r.ctx.refresh_health();
        assert_eq!(r.ctx.health.get(checks::WORKERS).unwrap().state, Health::Degraded, "the next lease keeps it amber");

        // The window: two panics an hour ago count; a day later none does.
        let t = Instant::now();
        let mut panics = VecDeque::from([t, t]);
        let c = workers_check(&mut panics, t + Duration::from_secs(3600));
        assert_eq!((c.state, c.detail.as_deref()), (Health::Degraded, Some("2 job(s) hit an internal error in the last 24 h")));
        let c = workers_check(&mut panics, t + PANIC_WINDOW);
        assert_eq!((c.state, c.detail.as_deref()), (Health::Ok, Some("running")));
        assert!(panics.is_empty());
    }

    /// A body that reaches DELIVER, records the marker, optionally puts a file of
    /// that size at the marker's path, and panics (P11.8 review).
    async fn panic_while_delivering(r: &LeasedRun, n: u32, file_there: bool) -> (i64, String) {
        let id = r.queue_and_lease(n, "w1", LEASE_SECS);
        let watch = r.db.0.join("watch");
        std::fs::create_dir_all(&watch).unwrap();
        let path = watch.join(format!("{n}_ELENI_P118.mxf")).to_string_lossy().into_owned();
        let (leased, _) = r.leased(id, "w1");
        let (repo, at) = (r.repo().clone(), path.clone());
        run_leased_job(&r.ctx, leased, move |_| async move {
            assert!(repo.set_stage(id, "w1", JobStage::Deliver).unwrap());
            assert!(repo.mark_delivering(id, "w1", &at, 4096).unwrap());
            if file_there {
                std::fs::write(&at, vec![0u8; 4096]).unwrap();
            }
            panic!("after the rename into the watchfolder")
        })
        .await;
        (id, path)
    }

    /// The review's blocker: a panic after the rename requeued the job, and the
    /// re-run put a second copy (`_1`) on air.
    #[tokio::test]
    async fn a_panic_after_the_rename_finishes_the_job_and_never_requeues_it() {
        let r = LeasedRun::new(HEARTBEAT_INTERVAL);
        let (id, path) = panic_while_delivering(&r, 1, true).await;
        let job = r.job(id);
        assert_eq!(job.status, JobStatus::Completed, "a delivered video was not finished: {:?}", job.status);
        assert_eq!(job.stage, JobStage::Done);
        assert_eq!(job.lease_owner, None);
        assert_eq!(job.attempts, 1);
        assert_eq!(job.not_before, None);
        assert_eq!(job.error_code, None);
        assert_eq!(job.file_path.as_deref(), Some(path.as_str()));
        let lines = r.internal_error_lines(id);
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert!(lines[0].message.contains("after the video was delivered"), "{}", lines[0].message);
        let events = r.repo().get_job_events(id, 100).unwrap();
        assert!(
            events.iter().any(|e| e.message == "Recovered after an internal error: already delivered to the watchfolder as 1_ELENI_P118.mxf; archive skipped"),
            "{events:?}"
        );
        assert!(r.repo().lease_job("w2", LEASE_SECS).unwrap().is_none(), "the job was leased again");
        assert!(std::path::Path::new(&path).exists(), "the delivered file is never touched");
    }

    #[tokio::test]
    async fn a_panic_at_deliver_with_no_file_goes_to_review_never_back_to_the_queue() {
        let r = LeasedRun::new(HEARTBEAT_INTERVAL);
        let (id, _) = panic_while_delivering(&r, 1, false).await;
        let job = r.job(id);
        assert_eq!(job.status, JobStatus::RequiresReview, "{:?}", job.status);
        assert_eq!(job.lease_owner, None);
        assert_eq!(job.not_before, None);
        assert_eq!(job.attempts, 1);
        assert_eq!(job.error_code.as_deref(), Some(ErrorCode::DeliveryUnconfirmed.as_str()));
        assert_eq!(
            job.error_message.as_deref(),
            Some("An internal error happened while delivering 1_ELENI_P118.mxf; check Dalet before retrying")
        );
        let lines = r.internal_error_lines(id);
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert!(lines[0].message.contains("during delivery"), "{}", lines[0].message);
        let events = r.repo().get_job_events(id, 100).unwrap();
        assert!(
            events.iter().any(|e| e.message == "Internal error during delivery of 1_ELENI_P118.mxf; the watchfolder does not have it. Not requeued"),
            "{events:?}"
        );
        assert!(r.repo().lease_job("w2", LEASE_SECS).unwrap().is_none(), "the job was leased again");
    }

    #[tokio::test]
    async fn a_panic_at_archive_after_the_recorded_delivery_finishes_the_job() {
        let r = LeasedRun::new(HEARTBEAT_INTERVAL);
        let id = r.queue_and_lease(1, "w1", LEASE_SECS);
        let watch = r.db.0.join("watch");
        std::fs::create_dir_all(&watch).unwrap();
        let path = watch.join("1_ELENI_P118.mxf").to_string_lossy().into_owned();
        let (leased, _) = r.leased(id, "w1");
        let (repo, at) = (r.repo().clone(), path.clone());
        run_leased_job(&r.ctx, leased, move |_| async move {
            assert!(repo.set_stage(id, "w1", JobStage::Deliver).unwrap());
            assert!(repo.mark_delivering(id, "w1", &at, 4096).unwrap());
            std::fs::write(&at, vec![0u8; 4096]).unwrap();
            assert!(repo.set_delivered_file(id, "w1", &at, 12.0).unwrap());
            assert!(repo.set_stage(id, "w1", JobStage::Archive).unwrap());
            // Dalet has already taken the file: the recorded delivery is the proof.
            std::fs::remove_file(&at).unwrap();
            panic!("while archiving the source")
        })
        .await;
        let job = r.job(id);
        assert_eq!(job.status, JobStatus::Completed, "{:?}", job.status);
        assert_eq!(job.attempts, 1);
        assert_eq!(job.file_path.as_deref(), Some(path.as_str()));
        assert_eq!(r.internal_error_lines(id).len(), 1);
        assert!(r.repo().lease_job("w2", LEASE_SECS).unwrap().is_none());
    }

    #[tokio::test]
    async fn a_panic_at_transcode_is_still_requeued_once() {
        let r = LeasedRun::new(HEARTBEAT_INTERVAL);
        let id = r.queue_and_lease(1, "w1", LEASE_SECS);
        let (leased, _) = r.leased(id, "w1");
        let repo = r.repo().clone();
        run_leased_job(&r.ctx, leased, move |_| async move {
            assert!(repo.set_stage(id, "w1", JobStage::Transcode).unwrap());
            panic!("mid-encode")
        })
        .await;
        let job = r.job(id);
        assert_eq!(job.status, JobStatus::Pending);
        assert!(job.not_before.is_some_and(|t| t > chrono::Utc::now()));
        assert_eq!(job.error_code.as_deref(), Some(ErrorCode::PipelineFailed.as_str()));
        assert_eq!(r.internal_error_lines(id).len(), 1);
    }

    /// What a run's bookkeeping returns when the database timed out (P17.5).
    fn db_locked() -> anyhow::Error {
        anyhow::anyhow!("database is locked")
    }

    /// A body that reaches DELIVER, records the marker, optionally puts a file of
    /// that size at the marker's path and records the delivery, and returns `Err`.
    async fn err_while_delivering(r: &LeasedRun, n: u32, file_there: bool) -> (i64, String) {
        let id = r.queue_and_lease(n, "w1", LEASE_SECS);
        let watch = r.db.0.join("watch");
        std::fs::create_dir_all(&watch).unwrap();
        let path = watch.join(format!("{n}_ELENI_P118.mxf")).to_string_lossy().into_owned();
        let (leased, _) = r.leased(id, "w1");
        let (repo, at) = (r.repo().clone(), path.clone());
        run_leased_job(&r.ctx, leased, move |_| async move {
            assert!(repo.set_stage(id, "w1", JobStage::Deliver).unwrap());
            assert!(repo.mark_delivering(id, "w1", &at, 4096).unwrap());
            if file_there {
                std::fs::write(&at, vec![0u8; 4096]).unwrap();
                assert!(repo.set_delivered_file(id, "w1", &at, 12.0).unwrap());
            }
            Err(db_locked())
        })
        .await;
        (id, path)
    }

    /// P17.5: an `Err` after the rename (the finish timed out) sent a video
    /// already in the watchfolder to review, and MCR's retry aired it twice (`_1`).
    #[tokio::test]
    async fn an_error_after_the_rename_finishes_the_job_and_never_requeues_it() {
        let r = LeasedRun::new(HEARTBEAT_INTERVAL);
        let (id, path) = err_while_delivering(&r, 1, true).await;
        let job = r.job(id);
        assert_eq!(job.status, JobStatus::Completed, "a delivered video was not finished: {:?} {:?}", job.status, job.error_code);
        assert_eq!(job.stage, JobStage::Done);
        assert_eq!(job.file_path.as_deref(), Some(path.as_str()));
        assert_eq!(job.error_code, None);
        assert_eq!(job.attempts, 1);
        assert_eq!(job.lease_owner, None);
        assert_eq!(job.not_before, None);
        let lines = r.internal_error_lines(id);
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert!(lines[0].message.contains("after the video was delivered"), "{}", lines[0].message);
        assert!(lines[0].message.contains("database is locked"), "{}", lines[0].message);
        assert!(r.repo().lease_job("w2", LEASE_SECS).unwrap().is_none(), "the job was leased again");
        assert!(std::path::Path::new(&path).exists(), "the delivered file is never touched");
        assert_eq!(std::fs::metadata(&path).unwrap().len(), 4096);
    }

    #[tokio::test]
    async fn an_error_at_deliver_with_no_file_goes_to_review_never_back_to_the_queue() {
        let r = LeasedRun::new(HEARTBEAT_INTERVAL);
        let (id, _) = err_while_delivering(&r, 1, false).await;
        let job = r.job(id);
        assert_eq!(job.status, JobStatus::RequiresReview, "{:?}", job.status);
        assert_eq!(job.error_code.as_deref(), Some(ErrorCode::DeliveryUnconfirmed.as_str()));
        assert_eq!(
            job.error_message.as_deref(),
            Some("An internal error happened while delivering 1_ELENI_P118.mxf; check Dalet before retrying")
        );
        assert_eq!(job.lease_owner, None);
        assert_eq!(job.not_before, None);
        assert_eq!(job.attempts, 1);
        let lines = r.internal_error_lines(id);
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert!(lines[0].message.contains("during delivery"), "{}", lines[0].message);
        assert!(lines[0].message.contains("database is locked"), "{}", lines[0].message);
        assert!(r.repo().lease_job("w2", LEASE_SECS).unwrap().is_none(), "the job was leased again");
    }

    #[tokio::test]
    async fn an_error_at_archive_after_the_recorded_delivery_finishes_the_job() {
        let r = LeasedRun::new(HEARTBEAT_INTERVAL);
        let id = r.queue_and_lease(1, "w1", LEASE_SECS);
        let watch = r.db.0.join("watch");
        std::fs::create_dir_all(&watch).unwrap();
        let path = watch.join("1_ELENI_P118.mxf").to_string_lossy().into_owned();
        let (leased, _) = r.leased(id, "w1");
        let (repo, at) = (r.repo().clone(), path.clone());
        run_leased_job(&r.ctx, leased, move |_| async move {
            assert!(repo.set_stage(id, "w1", JobStage::Deliver).unwrap());
            assert!(repo.mark_delivering(id, "w1", &at, 4096).unwrap());
            std::fs::write(&at, vec![0u8; 4096]).unwrap();
            assert!(repo.set_delivered_file(id, "w1", &at, 12.0).unwrap());
            assert!(repo.set_stage(id, "w1", JobStage::Archive).unwrap());
            // Dalet has already taken the file: the recorded delivery is the proof.
            std::fs::remove_file(&at).unwrap();
            Err(db_locked())
        })
        .await;
        let job = r.job(id);
        assert_eq!(job.status, JobStatus::Completed, "{:?} {:?}", job.status, job.error_code);
        assert_eq!(job.attempts, 1);
        assert_eq!(job.file_path.as_deref(), Some(path.as_str()));
        assert_eq!(r.internal_error_lines(id).len(), 1);
        assert!(r.repo().lease_job("w2", LEASE_SECS).unwrap().is_none());
    }

    /// The card and the event after an `Err` say the job's readable line, as
    /// every failed job's card does, not the whole chain (P17.5).
    #[tokio::test]
    async fn an_error_with_context_shows_the_readable_line() {
        let r = LeasedRun::new(HEARTBEAT_INTERVAL);
        let id = r.queue_and_lease(1, "w1", LEASE_SECS);
        let (leased, _) = r.leased(id, "w1");
        run_leased_job(&r.ctx, leased, |_| async { Err(anyhow::anyhow!("database is locked").context("Could not finish the job")) }).await;
        let job = r.job(id);
        assert_eq!(job.status, JobStatus::Pending);
        assert_eq!(job.error_message.as_deref(), Some("database is locked (Could not finish the job)"));
        let lines = r.internal_error_lines(id);
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert_eq!(lines[0].message, "Internal error while running the job: database is locked (Could not finish the job)");
    }

    #[tokio::test]
    async fn an_error_at_transcode_is_requeued_once_then_goes_to_review() {
        let r = LeasedRun::new(HEARTBEAT_INTERVAL);
        let id = r.queue_and_lease(1, "w1", LEASE_SECS);
        let body = |repo: Repository, owner: &'static str| {
            move |_: CancellationToken| async move {
                assert!(repo.set_stage(id, owner, JobStage::Transcode).unwrap());
                Err::<(), _>(db_locked())
            }
        };
        let (leased, _) = r.leased(id, "w1");
        run_leased_job(&r.ctx, leased, body(r.repo().clone(), "w1")).await;
        let job = r.job(id);
        assert_eq!(job.status, JobStatus::Pending, "{:?} {:?}", job.status, job.error_code);
        assert!(job.not_before.is_some_and(|t| t > chrono::Utc::now()), "{:?}", job.not_before);
        assert_eq!(job.error_code.as_deref(), Some(ErrorCode::PipelineFailed.as_str()));
        assert_eq!(job.error_message.as_deref(), Some("database is locked"));
        assert_eq!(r.internal_error_lines(id).len(), 1);

        r.end_backoff(id);
        assert_eq!(r.repo().lease_job("w2", LEASE_SECS).unwrap().map(|j| j.id), Some(id));
        let (leased, _) = r.leased(id, "w2");
        run_leased_job(&r.ctx, leased, body(r.repo().clone(), "w2")).await;
        let job = r.job(id);
        assert_eq!(job.status, JobStatus::RequiresReview);
        assert_eq!(job.attempts, 2);
        assert_eq!(job.lease_owner, None);
        assert_eq!(job.error_code.as_deref(), Some(ErrorCode::PipelineFailed.as_str()));
        assert_eq!(job.error_message.as_deref(), Some("database is locked"));
        assert_eq!(r.internal_error_lines(id).len(), 2);
        assert!(r.repo().lease_job("w3", LEASE_SECS).unwrap().is_none(), "the job was leased again");
    }

    #[tokio::test]
    async fn an_error_after_the_job_was_finished_writes_nothing() {
        let r = LeasedRun::new(HEARTBEAT_INTERVAL);
        let id = r.queue_and_lease(1, "w1", LEASE_SECS);
        let (leased, _) = r.leased(id, "w1");
        let repo = r.repo().clone();
        run_leased_job(&r.ctx, leased, move |_| async move {
            assert!(repo.finish(id, "w1", JobStatus::Completed, None, None, None).unwrap());
            Err(db_locked())
        })
        .await;
        let job = r.job(id);
        assert_eq!(job.status, JobStatus::Completed);
        assert_eq!(job.error_code, None);
        assert_eq!(job.error_message, None);
        assert_eq!(job.not_before, None);
        assert!(r.internal_error_lines(id).is_empty());
    }

    /// A database stall the worker settled by itself asks nothing of the
    /// administrator: the `workers` line stays about panics.
    #[tokio::test]
    async fn the_workers_line_stays_green_after_an_error() {
        use omni_core::health::{checks, Health};
        let r = LeasedRun::new(HEARTBEAT_INTERVAL);
        r.ctx.refresh_health();
        let id = r.queue_and_lease(1, "w1", LEASE_SECS);
        let (leased, _) = r.leased(id, "w1");
        run_leased_job(&r.ctx, leased, |_| async { Err(db_locked()) }).await;
        assert_eq!(r.job(id).status, JobStatus::Pending);
        let line = r.ctx.health.get(checks::WORKERS).expect("a workers line");
        assert_eq!((line.state, line.detail.as_deref()), (Health::Ok, Some("running")));
    }

    /// The finish of a delivered job keeps the file the delivery recorded.
    #[tokio::test]
    async fn finish_delivered_keeps_the_recorded_file() {
        let r = LeasedRun::new(HEARTBEAT_INTERVAL);
        let id = r.queue_and_lease(1, "w1", LEASE_SECS);
        let path = r.db.0.join("watch").join("1_ELENI_P118.mxf").to_string_lossy().into_owned();
        assert!(r.repo().set_delivered_file(id, "w1", &path, 12.0).unwrap());
        assert!(finish_delivered(r.repo(), id, "w1").unwrap());
        let job = r.job(id);
        assert_eq!(job.status, JobStatus::Completed);
        assert_eq!(job.file_path.as_deref(), Some(path.as_str()));
    }

    /// Every `{callee}(` call in `code` (comment lines dropped) that is
    /// followed by `?` after its closing parenthesis, whitespace collapsed.
    /// Strings are skipped, so a parenthesis inside one does not count.
    /// Limits: only a `?` directly after the closing parenthesis is flagged (a
    /// `.context(..)?` chain after it is not seen); it reads `src/worker.rs` and `src/egress.rs` only.
    fn calls_ending_in_question_mark(code: &str, callee: &str) -> Vec<String> {
        let code: String = code.lines().filter(|l| !l.trim_start().starts_with("//")).collect::<Vec<_>>().join("\n");
        let needle = format!("{callee}(");
        let mut found = Vec::new();
        for (i, _) in code.match_indices(needle.as_str()) {
            if code[..i].chars().last().is_some_and(|c| c.is_alphanumeric() || c == '_') {
                continue;
            }
            let (mut depth, mut in_str, mut esc, mut close) = (0_i32, false, false, None);
            for (j, c) in code[i + needle.len()..].char_indices() {
                if in_str {
                    match (esc, c) {
                        (true, _) => esc = false,
                        (false, '\\') => esc = true,
                        (false, '"') => in_str = false,
                        _ => {}
                    }
                    continue;
                }
                match c {
                    '"' => in_str = true,
                    '(' | '[' | '{' => depth += 1,
                    ')' if depth == 0 => {
                        close = Some(i + needle.len() + j + 1);
                        break;
                    }
                    ')' | ']' | '}' => depth -= 1,
                    _ => {}
                }
            }
            let close = close.unwrap_or_else(|| panic!("an unclosed {callee}( call"));
            if code[close..].trim_start().starts_with('?') {
                found.push(code[i..close + 1].split_whitespace().collect::<Vec<_>>().join(" "));
            }
        }
        found
    }

    /// P17.5: an informational event the database could not take failed the
    /// run; and an `Err` must be settled by the rules a panic follows.
    #[test]
    fn no_event_can_fail_a_run_and_an_error_is_settled_as_a_panic_is() {
        let src = include_str!("worker.rs");
        let end = src.find("#[cfg(test)]\nmod tests {").or_else(|| src.find("#[cfg(test)]\r\nmod tests {")).expect("test module");
        let src = &src[..end];
        // The scan itself: one line and several lines, a `?` after the call, a string with a parenthesis.
        assert_eq!(calls_ending_in_question_mark("a.record_event(1, \"x)\")?;\nb.record_event(\n  2,\n  f(3),\n)\n  ?;\nc.record_event(4);", "record_event").len(), 2);
        let failing = calls_ending_in_question_mark(src, "record_event");
        assert!(failing.is_empty(), "an event that fails the run: {failing:?}");
        let failing = calls_ending_in_question_mark(src, "record_dropped_hosts");
        assert!(failing.is_empty(), "dropped streams' events that fail the run: {failing:?}");
        // `egress.rs` too, except `record_dropped_hosts`: its `?` is deliberate, it returns the
        // error to its two callers here, which make it a warning.
        let egress = include_str!("egress.rs");
        let end = egress.find("#[cfg(test)]\nmod tests {").or_else(|| egress.find("#[cfg(test)]\r\nmod tests {")).expect("egress test module");
        let egress = &egress[..end];
        let start = egress.find("pub fn record_dropped_hosts(").expect("record_dropped_hosts");
        let len = egress[start..].find("\n}\n").or_else(|| egress[start..].find("\n}\r\n")).expect("its end");
        let outside = format!("{}{}", &egress[..start], &egress[start + len..]);
        assert!(outside.contains("fn end_job_non_public("), "the scan cut away more than record_dropped_hosts");
        let failing = calls_ending_in_question_mark(&outside, "record_event");
        assert!(failing.is_empty(), "an event in egress.rs that fails the run: {failing:?}");
        let start = src.find("pub(crate) async fn run_leased_job").expect("run_leased_job");
        let body = &src[start..start + src[start..].find("\n}\n").or_else(|| src[start..].find("\n}\r\n")).expect("its end")];
        assert!(body.contains("Ok(Err(e)) => bookkeeping_failed(ctx, job_id, &owner, &e).await,"), "{body}");
    }

    /// A daemon stop drops the run: its job body must stop with it, not run on
    /// detached holding the job; the job is left RUNNING for start-up recovery.
    #[tokio::test]
    async fn a_dropped_run_stops_its_job_body() {
        let r = LeasedRun::new(HEARTBEAT_INTERVAL);
        let id = r.queue_and_lease(1, "w1", LEASE_SECS);
        let (leased, token) = r.leased(id, "w1");
        let (started_tx, started_rx) = tokio::sync::oneshot::channel::<()>();
        let (alive_tx, alive_rx) = tokio::sync::oneshot::channel::<()>();
        let ctx = r.ctx.clone();
        let run = tokio::spawn(async move {
            run_leased_job(&ctx, leased, move |_| async move {
                let _alive = alive_tx;
                let _ = started_tx.send(());
                std::future::pending::<()>().await;
                Ok(())
            })
            .await
        });
        started_rx.await.expect("the body started");
        run.abort();
        let _ = run.await;
        assert!(
            tokio::time::timeout(Duration::from_secs(2), alive_rx).await.is_ok_and(|r| r.is_err()),
            "the job body still runs after its run was dropped"
        );
        assert!(token.is_cancelled());
        assert!(r.heartbeats_stopped().await);
        assert!(!r.busy.contains(id));
        assert_eq!(r.jobs.available_permits(), 1);
        assert_eq!(r.job(id).status, JobStatus::Running, "left to start-up recovery, as before");
    }

    #[test]
    fn a_panic_text_names_no_full_address_and_stays_short() {
        assert_eq!(panic_text(&"plain"), "plain");
        assert_eq!(panic_text(&String::from("owned")), "owned");
        assert_eq!(panic_text(&42_u32), "non-string panic payload");
        let t = panic_text(&String::from("of `https://user:pw@news.example.gr/a/1?token=T0K#x` here"));
        assert_eq!(t, "of news.example.gr/a/1 here");
        assert_eq!(panic_text(&"ά".repeat(500)).chars().count(), 300);
        // A JSON-escaped address.
        let t = panic_text(&String::from(r#"bad json {"url":"https:\/\/news.example.gr\/a\/2?token=T1"} end"#));
        assert_eq!(t, "bad json news.example.gr/a/2 end");
        // A `url::Url` printed with `{:?}`.
        let t = panic_text(&String::from(
            r#"Url { scheme: "https", username: "", password: Some("PW1"), host: Some(Domain("news.example.gr")), port: None, path: "/a", query: Some("sig=S1&x=\")y"), fragment: Some("F1") }"#,
        ));
        for secret in ["PW1", "sig=", "S1", ")y", "F1"] {
            assert!(!t.contains(secret), "{secret} in {t}");
        }
        assert!(t.contains(r#"password: Some("…")"#) && t.contains(r#"query: Some("…")"#) && t.contains(r#"fragment: Some("…")"#), "{t}");
        assert!(t.contains("news.example.gr") && t.contains(r#"path: "/a""#), "{t}");
    }

    #[test]
    fn finish_held_parks_the_job_for_its_owner_and_nobody_else() {
        let (_db, repo) = ScratchDb::new();
        let id = repo
            .enqueue(
                &omni_core::models::NewJob::new("https://example.gr/h", "1_ANNA_HELD", "ANNA"),
                omni_core::repository::DEFAULT_DEDUP_WINDOW_HOURS,
            )
            .unwrap()
            .job_id();
        repo.lease_job("w1", 180).unwrap().expect("leased");

        assert!(!finish_held(&repo, id, "w2").unwrap(), "another worker must not park the job");
        assert_eq!(repo.get_job(id).unwrap().unwrap().status, JobStatus::Running);

        assert!(finish_held(&repo, id, "w1").unwrap());
        let job = repo.get_job(id).unwrap().unwrap();
        assert_eq!(job.status, JobStatus::AwaitingApproval);
        assert_eq!(job.lease_owner, None);
        assert!(!finish_held(&repo, id, "w1").unwrap(), "the lease is gone once parked");
        assert!(repo.lease_job("w3", 180).unwrap().is_none(), "a parked job is not leased");
    }

    /// P21.6e2: a player mark that fails does not stop the park: the job still waits for
    /// MCR, and nothing is learned about the player.
    #[test]
    fn a_failed_player_mark_still_parks_the_job_for_mcr() {
        use chrono::{Duration, Utc};
        let (db, repo) = ScratchDb::new();
        let id = repo
            .enqueue(
                &omni_core::models::NewJob::new("https://example.gr/p", "1_ANNA_PLAYER", "ANNA"),
                omni_core::repository::DEFAULT_DEDUP_WINDOW_HOURS,
            )
            .unwrap()
            .job_id();
        repo.lease_job("w1", 180).unwrap().expect("leased");
        let sha = "ab".repeat(32);
        assert!(repo.hold_output(id, "w1", "temp/held/x/clip.mxf", 10, &sha, Some(9.0), Utc::now() + Duration::hours(24)).unwrap());
        // Any write of the player fails.
        rusqlite::Connection::open(db.0.join("omni.db"))
            .unwrap()
            .execute_batch("CREATE TRIGGER fail_frame BEFORE UPDATE OF frame_host ON held_outputs BEGIN SELECT RAISE(ABORT, 'mark refused'); END;")
            .unwrap();
        assert!(repo.mark_held_frame(id, "w1", "player.example-video.test").is_err(), "the mark fails");

        assert!(park_held(&repo, id, "w1", Some("player.example-video.test")).unwrap());
        let job = repo.get_job(id).unwrap().unwrap();
        assert_eq!(job.status, JobStatus::AwaitingApproval);
        assert_eq!(job.lease_owner, None);
        assert!(repo.approve_held(id, &sha, "desk").unwrap());
        assert!(repo.list_player_hosts().unwrap().is_empty(), "nothing learned");
        assert_eq!(repo.player_host_approved("player.example-video.test").unwrap(), None);
    }

    /// P18.20c W1: the article's own player could not be read: review with
    /// VIDEO_UNRESOLVED and the card text, nothing delivered; a job that is not
    /// ours or was cancelled is left exactly as it is.
    #[test]
    fn a_vendor_pass_that_could_not_run_sends_the_job_to_review() {
        let (_db, repo) = ScratchDb::new();
        let enqueue = |url: &str, slug: &str| {
            repo.enqueue(&omni_core::models::NewJob::new(url, slug, "ANNA"), omni_core::repository::DEFAULT_DEDUP_WINDOW_HOURS)
                .unwrap()
                .job_id()
        };
        let live = CancellationToken::new();
        let errors = |id: i64| repo.get_job_events(id, 100).unwrap().into_iter().filter(|e| e.level == "ERROR").collect::<Vec<_>>();

        // (a) Ours: review, the code, the text, no file, one ERROR event.
        let id = enqueue("https://www.news.example/a?x=1", "1_ANNA_VENDOR");
        assert_eq!(repo.lease_job("w1", 180).unwrap().map(|j| j.id), Some(id));
        finish_vendor_unread(&repo, id, "w1", "https://www.news.example/a?x=1", VendorStep::SecondLook, &live).unwrap();
        let job = repo.get_job(id).unwrap().unwrap();
        assert_eq!(job.status, JobStatus::RequiresReview);
        assert_eq!(job.error_code.as_deref(), Some("VIDEO_UNRESOLVED"));
        assert_eq!(job.error_message.as_deref(), Some(VENDOR_UNREAD_EL));
        assert_eq!(job.file_path, None);
        // The card text once (`finish` adds its own "Finished as …" line).
        let ev = errors(id);
        assert_eq!(ev.iter().filter(|e| e.message == VENDOR_UNREAD_EL).count(), 1, "{ev:?}");
        assert!(ErrorCode::VideoUnresolved.retry_delays().is_empty(), "no automatic retry for this code");

        // (b) Leased by another worker: nothing written.
        let id = enqueue("https://www.news.example/b", "2_ANNA_VENDOR");
        assert_eq!(repo.lease_job("w2", 180).unwrap().map(|j| j.id), Some(id));
        finish_vendor_unread(&repo, id, "w1", "https://www.news.example/b", VendorStep::EmbedCheck, &live).unwrap();
        let job = repo.get_job(id).unwrap().unwrap();
        assert_eq!(job.status, JobStatus::Running);
        assert_eq!(job.lease_owner.as_deref(), Some("w2"));
        assert!(errors(id).is_empty());

        // (c) Cancelled: the canceller owns the status; the row is unchanged.
        let id = enqueue("https://www.news.example/c", "3_ANNA_VENDOR");
        assert_eq!(repo.lease_job("w3", 180).unwrap().map(|j| j.id), Some(id));
        let cancelled = CancellationToken::new();
        cancelled.cancel();
        finish_vendor_unread(&repo, id, "w3", "https://www.news.example/c", VendorStep::SecondLook, &cancelled).unwrap();
        let job = repo.get_job(id).unwrap().unwrap();
        assert_eq!(job.status, JobStatus::Running);
        assert_eq!(job.error_code, None);
        assert!(errors(id).is_empty());
    }

    /// P18.20c W2: in the job's run the vendor check comes after the sniff and
    /// before its media is used, and returns at once (the job is settled once).
    #[test]
    fn a_vendor_unread_sniff_settles_before_its_media_is_used() {
        let src = include_str!("worker.rs");
        let src = &src[..src.find("#[cfg(test)]\nmod tests {").or_else(|| src.find("#[cfg(test)]\r\nmod tests {")).expect("test module")];
        let start = src.find("async fn run_job_steps(").expect("run_job_steps");
        let body = &src[start..];
        let sniff = body.find("extract_with_evidence(").expect("the sniff");
        let check = body.find("VendorOutcome::Unread").expect("the vendor check");
        let used = body.find("match sniffed.media").expect("the media");
        assert!(sniff < check && check < used, "sniff {sniff}, check {check}, media {used}");
        assert!(check < body.find("without_videoless_posts(").unwrap());
        assert_eq!(src.matches("return finish_vendor_unread(").count(), 1);
    }

    /// P18.20c W3: the card text is Greek and names the review card's retry button.
    #[test]
    fn the_vendor_unread_text_is_greek_and_names_the_retry_button() {
        assert!(!VENDOR_UNREAD_EL.is_empty());
        assert!(VENDOR_UNREAD_EL.chars().any(|c| ('\u{0370}'..='\u{03FF}').contains(&c)));
        assert!(VENDOR_UNREAD_EL.contains("«Δοκιμή ξανά»"));
    }

    /// P10.5: a changed held file is a terminal, named failure, never "unexpected".
    #[test]
    fn a_changed_held_file_classifies_as_its_own_terminal_code() {
        let e = anyhow::anyhow!("{}: the video changed", ErrorCode::HeldFileChanged.as_str())
            .context(ErrorCode::HeldFileChanged.as_str());
        let code = classify_pipeline_error(&e);
        assert_eq!(code, ErrorCode::HeldFileChanged);
        assert!(!code.is_retryable(), "a file that is not the approved one is never retried into delivery");
    }

    /// P11.1: a failed encode or rewrap keeps its code; it used to read
    /// PIPELINE_FAILED, "unexpected error", as did a full disk in rewrap (job 68).
    #[test]
    fn a_stage_failure_keeps_its_code_and_an_uncoded_one_is_unexpected() {
        let rewrap = anyhow::anyhow!("bmxtranswrap exited with code Some(1). stderr tail: ERROR: BMX exception caught")
            .context("REWRAP_FAILED")
            .context("bmxtranswrap RDD9 failed");
        assert_eq!(classify_pipeline_error(&rewrap), ErrorCode::RewrapFailed);
        let encode = anyhow::anyhow!("ffmpeg exited with code Some(1). stderr tail: Conversion failed!")
            .context("TRANSCODE_FAILED")
            .context("FFmpeg Transcode failed");
        assert_eq!(classify_pipeline_error(&encode), ErrorCode::TranscodeFailed);
        let full = anyhow::anyhow!("bmxtranswrap exited with code Some(1). stderr tail: ERROR: 'mxf_file->write(data, size) == size' check failed")
            .context(ErrorCode::LowDisk.as_str());
        assert_eq!(classify_pipeline_error(&full), ErrorCode::LowDisk);
        assert!(classify_pipeline_error(&full).is_retryable());
        let plain = anyhow::anyhow!("x").context("something went wrong");
        assert_eq!(classify_pipeline_error(&plain), ErrorCode::PipelineFailed);
        // A code inside a longer identifier (a slug in a path) is not that code.
        let slug = anyhow::anyhow!("could not open C:\\temp\\jobs\\9\\3_NETWORK_OUTAGE.mxf");
        assert_eq!(classify_pipeline_error(&slug), ErrorCode::PipelineFailed);
    }

    /// 2026-10-19: a live download's DEBUG line read "LIVE_STREAM: LIVE_STREAM: …".
    /// P11.7: the stored message and the diagnostic name the code at most once,
    /// for the download's failure (a `DownloadError` under the pipeline's code
    /// layer) and the page's (the code in the context only), and both are
    /// still classified LIVE_STREAM.
    #[test]
    fn the_diagnostic_chain_names_a_code_once_and_keeps_every_other_layer() {
        let download = anyhow::Error::from(omni_broadcast::downloader::DownloadError {
            code: ErrorCode::LiveStream,
            message: "the video is live or not yet started; yt-dlp skipped it".into(),
        })
        .context(ErrorCode::LiveStream.as_str());
        let page = anyhow::anyhow!("every video on the page is live").context(ErrorCode::LiveStream.as_str());
        for e in [&download, &page] {
            assert_eq!(classify_pipeline_error(e), ErrorCode::LiveStream, "{e:#}");
            assert!(diagnostic_chain(e).matches("LIVE_STREAM").count() <= 1, "{}", diagnostic_chain(e));
            assert!(!readable_cause(e).contains("LIVE_STREAM"), "{}", readable_cause(e));
        }
        assert_eq!(diagnostic_chain(&download), "LIVE_STREAM: the video is live or not yet started; yt-dlp skipped it");
        assert_eq!(format!("{page:#}"), "LIVE_STREAM: every video on the page is live", "the page's text names the code twice");
        assert_eq!(readable_cause(&page), "every video on the page is live");
        // A code layer over a different message, and plain layers, all stay.
        let e = anyhow::anyhow!("exited with 1. stderr tail: boom").context("transcode failed").context("TRANSCODE_FAILED");
        assert_eq!(diagnostic_chain(&e), format!("{e:#}"));
    }

    /// Job #20 (2026-10-08): the card said PIPELINE_FAILED; the reason was only
    /// in the timeline.
    #[test]
    fn readable_cause_is_the_root_of_the_chain() {
        let e = anyhow::anyhow!("ERROR: [twitter] 2106778297484939750: No video could be found in this tweet")
            .context("PIPELINE_FAILED");
        assert_eq!(readable_cause(&e), "[twitter] 2106778297484939750: No video could be found in this tweet");
    }

    #[test]
    fn readable_cause_prefers_the_error_line_of_a_stderr_tail() {
        let e = anyhow::anyhow!("WARNING: something minor\nERROR: [generic] Unable to download webpage: HTTP Error 404\n\n")
            .context("PAGE_NOT_FOUND");
        assert_eq!(readable_cause(&e), "[generic] Unable to download webpage: HTTP Error 404");
        let plain = anyhow::anyhow!("first\nlast line\n\n").context("NETWORK");
        assert_eq!(readable_cause(&plain), "last line");
    }

    #[test]
    fn readable_cause_of_a_bare_code_is_the_code() {
        let e = anyhow::anyhow!("PIPELINE_FAILED");
        assert_eq!(readable_cause(&e), "PIPELINE_FAILED");
        let repeated = anyhow::anyhow!("PIPELINE_FAILED: PIPELINE_FAILED: boom").context("PIPELINE_FAILED");
        assert_eq!(readable_cause(&repeated), "boom");
    }

    #[test]
    fn readable_cause_keeps_the_header_of_a_tool_failure() {
        let ff = anyhow::anyhow!(
            "ffmpeg exited with code Some(1). stderr tail: frame=0 fps=0.0\n[mpeg2video @ 000001] Error initializing output stream\nError while opening encoder for output stream #0:0 - maybe incorrect parameters\nConversion failed!\n"
        )
        .context("PIPELINE_FAILED");
        let s = readable_cause(&ff);
        assert!(s.starts_with("ffmpeg exited with code Some(1)"), "{s}");
        assert!(s.ends_with(": Error initializing output stream"), "the first error line, without its [… @ addr] prefix: {s}");
        assert!(!s.contains("Conversion failed"), "{s}");

        // The tail the installed FFmpeg 9 writes for an encoder that will not
        // open (VBV buffer too small): the cause comes first, then lines
        // that also say "error" but name nothing.
        let ff9 = anyhow::anyhow!(concat!(
            "ffmpeg exited with code Some(1). stderr tail: ",
            "[mpeg2video @ 0000029b555468c0] VBV buffer too small for bitrate\n",
            "[vost#0:0/mpeg2video @ 0000029b55546680] [enc:mpeg2video @ 0000029b4afd5540] Error while opening encoder - maybe incorrect parameters such as bit_rate, rate, width or height.\n",
            "[vf#0:0 @ 0000029b55549840] Error sending frames to consumers: Invalid argument\n",
            "[vf#0:0 @ 0000029b55549840] Task finished with error code: -22 (Invalid argument)\n",
            "[vost#0:0/mpeg2video @ 0000029b55546680] [enc:mpeg2video @ 0000029b4afd5540] Could not open encoder before EOF\n",
            "[vf#0:0 @ 0000029b55549840] Terminating thread with return code -22 (Invalid argument)\n",
            "[vost#0:0/mpeg2video @ 0000029b55546680] Task finished with error code: -22 (Invalid argument)\n",
            "[vost#0:0/mpeg2video @ 0000029b55546680] Terminating thread with return code -22 (Invalid argument)\n",
            "[out#0/null @ 0000029b55544780] Nothing was written into output file, because at least one of its streams received no packets.\n",
            "frame=    0 fps=0.0 q=0.0 Lsize=       0KiB time=N/A bitrate=N/A speed=N/A elapsed=0:00:00.02\n",
            "Conversion failed!\n",
        ))
        .context("TRANSCODE_FAILED");
        assert_eq!(
            readable_cause(&ff9),
            "ffmpeg exited with code Some(1): Error while opening encoder - maybe incorrect parameters such as bit_rate, rate, width or height."
        );

        let timeout = anyhow::anyhow!("ffmpeg timed out after 3600s; process tree killed. stderr tail: frame=10\nspeed=0.1x\n")
            .context("TRANSCODE_TIMEOUT");
        assert_eq!(readable_cause(&timeout), "ffmpeg timed out after 3600s; process tree killed");

        let ytdlp = anyhow::anyhow!("yt-dlp exited with code Some(1). stderr tail: WARNING: x\nERROR: [twitter] 1: No video could be found\n")
            .context("PIPELINE_FAILED");
        let s = readable_cause(&ytdlp);
        assert!(s.starts_with("yt-dlp exited with code Some(1)"), "{s}");
        assert!(s.ends_with("[twitter] 1: No video could be found"), "{s}");
    }

    #[test]
    fn readable_cause_keeps_the_parent_of_a_bare_os_error() {
        let e = anyhow::anyhow!("The network path was not found. (os error 53)")
            .context("Failed creating the watchfolder")
            .context("DELIVERY_FAILED");
        let s = readable_cause(&e);
        assert!(s.contains("Failed creating the watchfolder") && s.contains("os error 53"), "{s}");
        // Two long quoted paths in the parent must not push the OS error
        // itself past the cap.
        let long = format!("Failed copying \"{}\" to \"{}\"", "C:\\OmniIngest\\temp\\jobs\\42\\x".repeat(6), "\\\\dalet\\watch\\y".repeat(8));
        let e = anyhow::anyhow!("Access is denied. (os error 5)").context(long).context("DELIVERY_FAILED");
        assert!(readable_cause(&e).starts_with("Access is denied. (os error 5)"));
        // A code above the root is not a parent worth quoting.
        let coded = anyhow::anyhow!("boom").context("PIPELINE_FAILED");
        assert_eq!(readable_cause(&coded), "boom");
    }

    #[test]
    fn readable_cause_is_capped_on_a_char_boundary() {
        let e = anyhow::anyhow!("Σφάλμα λήψης βίντεο ".repeat(50)).context("PIPELINE_FAILED");
        let s = readable_cause(&e);
        assert!(s.chars().count() <= 301, "{}", s.chars().count());
        assert!(s.ends_with('…'));
    }

    /// The engine's lost-lease error is recognised by type; a failure that
    /// merely quotes the code in its text (a URL ending in it) is not.
    #[test]
    fn a_lost_lease_is_recognised_by_type_not_by_text() {
        let lost: anyhow::Result<()> = Err(anyhow::Error::new(omni_broadcast::pipeline::LeaseLost { job_id: 7, stage: JobStage::Rewrap })
            .context(ErrorCode::LeaseExpired.as_str()));
        assert!(lost_lease(&lost));

        let quoting: anyhow::Result<()> = Err(anyhow::anyhow!("ERROR: unable to download https://example.gr/LEASE_EXPIRED")
            .context("LEASE_EXPIRED"));
        assert!(!lost_lease(&quoting));
        assert!(!lost_lease(&Ok(())));
    }

    /// neakriti.gr article without a video (2026-10-05): the card said
    /// UNSUPPORTED_URL, "try a direct video link".
    #[test]
    fn a_page_without_a_video_is_reported_as_no_stream_not_unsupported() {
        let yt_dlp = || anyhow::anyhow!("ERROR: Unsupported URL: https://www.neakriti.gr/x").context(ErrorCode::UnsupportedUrl.as_str());

        let empty = anyhow::Error::from(omni_browser::BrowserError::NoStreamFound("https://www.neakriti.gr/x".into()));
        assert_eq!(classify_pipeline_error(&after_failed_sniff(yt_dlp(), empty)), ErrorCode::NoStreamFound);

        let no_browser = anyhow::Error::from(omni_browser::BrowserError::LaunchFailed("no Chrome".into()));
        assert_eq!(classify_pipeline_error(&after_failed_sniff(yt_dlp(), no_browser)), ErrorCode::UnsupportedUrl);
    }

    /// P15.5: four of the first six review jobs of a mail replay were photo
    /// links (images.openai.com, a gstatic thumbnail) the browser opened and
    /// found no video in. A photo ends CANCELLED with IS_PHOTO by the lease
    /// holder: not review, not retried, and yt-dlp is not asked after it.
    #[test]
    fn a_photo_link_ends_cancelled_with_is_photo_and_nothing_else() {
        let yt_dlp = || anyhow::anyhow!("ERROR: Unsupported URL: https://images.example/a").context(ErrorCode::UnsupportedUrl.as_str());
        let photo = || after_failed_sniff(yt_dlp(), anyhow::Error::from(omni_browser::BrowserError::IsPhoto("https://images.example/a".into())));
        let page = || after_failed_sniff(yt_dlp(), anyhow::Error::from(omni_browser::BrowserError::NoStreamFound("https://news.example/a".into())));
        assert_eq!(classify_pipeline_error(&photo()), ErrorCode::IsPhoto);
        assert!(is_photo_failure(&Err(photo())), "yt-dlp's own pick is not tried after a photo");
        assert!(!is_photo_failure(&Err(page())));
        assert!(!is_photo_failure(&Ok(omni_broadcast::pipeline::RunOutcome::Delivered)));

        let r = LeasedRun::new(HEARTBEAT_INTERVAL);
        let id = r.queue_and_lease(1, "w1", LEASE_SECS);
        let e = photo();
        let message = readable_cause(&e);
        assert!(finish_photo(r.repo(), id, "w1", classify_pipeline_error(&e), &message).unwrap(), "the caller stops here");
        let job = r.job(id);
        assert_eq!(job.status, JobStatus::Cancelled);
        assert_eq!(job.error_code.as_deref(), Some("IS_PHOTO"));
        assert_eq!(job.lease_owner, None);
        assert_eq!(job.attempts, 1, "not run again");
        assert_eq!(job.not_before, None, "no retry scheduled");
        assert!(job.completed_at.is_some());
        assert!(r.repo().lease_job("w2", LEASE_SECS).unwrap().is_none(), "nothing left to lease");

        // A page without a video takes the normal path: nothing written here.
        let id = r.queue_and_lease(2, "w1", LEASE_SECS);
        let e = page();
        assert!(!finish_photo(r.repo(), id, "w1", classify_pipeline_error(&e), &readable_cause(&e)).unwrap());
        let job = r.job(id);
        assert_eq!((job.status, job.lease_owner.as_deref(), job.error_code), (JobStatus::Running, Some("w1"), None));

        // A worker that lost the lease writes nothing.
        let e = photo();
        assert!(finish_photo(r.repo(), id, "w-old", classify_pipeline_error(&e), &readable_cause(&e)).unwrap());
        let job = r.job(id);
        assert_eq!((job.status, job.lease_owner.as_deref(), job.error_code), (JobStatus::Running, Some("w1"), None));
    }

    /// P15.5: in the failure path a photo is finished before the retry, the
    /// page's second look and the repair ladder, so none of them runs for it.
    #[test]
    fn a_photo_is_finished_before_retry_recheck_and_repair() {
        let src = include_str!("worker.rs");
        let src = &src[..src.find("#[cfg(test)]\nmod tests {").or_else(|| src.find("#[cfg(test)]\r\nmod tests {")).expect("test module")];
        let body = &src[src.find("let mut code = classify_pipeline_error(&e);").expect("the failure path")..];
        let at = |s: &str| body.find(s).unwrap_or_else(|| panic!("{s}"));
        let photo = at("if finish_photo(repo, job_id, owner, code, &message)? {");
        assert!(photo < at("retry_by_policy(repo, engine, job_id, owner, code, &message)"));
        assert!(photo < at("assess_failed_page("));
        assert!(photo < at("repair::after_failure_with("));
        assert!(src.contains("if falls_back_to_ytdlp(sniff_first, end) && !is_photo_failure(&process_result) {"));
    }

    /// P17.16: MCR's cancel ends the wait for a sniff at once, and the sniff
    /// (with the browser it holds) is dropped.
    #[tokio::test]
    async fn a_cancel_ends_the_wait_for_a_sniff() {
        let token = CancellationToken::new();
        let canceller = token.clone();
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            canceller.cancel();
        });
        let waited = tokio::time::timeout(std::time::Duration::from_secs(1), until_cancelled(&token, std::future::pending::<()>())).await;
        assert_eq!(waited.expect("the cancel was not heard"), None);

        let fresh = CancellationToken::new();
        assert_eq!(until_cancelled(&fresh, async { 7 }).await, Some(7));

        // What the sniff holds is dropped on cancel.
        let token = CancellationToken::new();
        let (held, gone) = tokio::sync::oneshot::channel::<()>();
        let run = async move {
            let _held = held;
            std::future::pending::<()>().await
        };
        let canceller = token.clone();
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            canceller.cancel();
        });
        let wait = tokio::spawn(async move { until_cancelled(&token, run).await });
        let dropped = tokio::time::timeout(std::time::Duration::from_secs(1), gone).await;
        assert!(matches!(dropped, Ok(Err(_))), "the sniff was not dropped: {dropped:?}");
        assert_eq!(wait.await.unwrap(), None);
    }

    /// P18.23: the probe cache lives for one extraction attempt: made once in the
    /// yt-dlp attempt and once in the sniff branch, handed down, never shared across
    /// jobs or attempts (a static would serve one job's stale answer to another, and
    /// a per-run one a link whose download just failed).
    #[test]
    fn a_probe_cache_lives_for_one_attempt() {
        let cut = |s: &'static str| -> &'static str {
            // Up to the file's `mod tests`, which holds this test's own words; the whole file without one.
            &s[..s.find("#[cfg(test)]\nmod tests {").or_else(|| s.find("#[cfg(test)]\r\nmod tests {")).unwrap_or(s.len())]
        };
        let src = cut(include_str!("worker.rs"));
        let body = |name: &str| -> &'static str {
            let start = src.find(&format!("async fn {name}(")).unwrap_or_else(|| panic!("{name}"));
            let len = src[start..].find("\n}\n").or_else(|| src[start..].find("\n}\r\n")).expect("its end");
            &src[start..start + len]
        };
        assert_eq!(body("ytdlp_attempt").matches("ProbeCache::new()").count(), 1, "one cache for the yt-dlp attempt");
        // The second look at an article (P22.3) is a look of its own; the player's own page asks nothing (P28.2).
        assert_eq!(body("run_job_steps").matches("ProbeCache::new()").count(), 1, "one cache for the sniff");
        assert_eq!(body("found_in_article_again").matches("ProbeCache::new()").count(), 1, "one cache for the second look");
        assert_eq!(src.matches("ProbeCache::new()").count(), 3, "no other cache in the worker");
        for name in ["without_videoless_posts", "article_facts"] {
            let b = body(name);
            let signature = &b[..b.find(") ->").expect("signature")];
            assert!(signature.contains("probes: &omni_broadcast::downloader::ProbeCache,"), "{name} takes the attempt's cache: {signature}");
            assert!(!b.contains("ProbeCache::new()"), "{name} makes no cache of its own");
        }
        for (file, code) in [
            ("worker.rs", src),
            ("main.rs", cut(include_str!("main.rs"))),
            ("downloader.rs", cut(include_str!("../crates/omni-broadcast/src/downloader.rs"))),
            ("pipeline.rs", cut(include_str!("../crates/omni-broadcast/src/pipeline.rs"))),
        ] {
            for line in code.lines().filter(|l| !l.trim_start().starts_with("//")) {
                let shared = ["static ", "OnceLock", "Lazy", "thread_local"].iter().any(|w| line.contains(w));
                assert!(!(shared && line.contains("ProbeCache")), "{file}: a ProbeCache outlives its attempt: {line}");
            }
        }
    }

    /// P17.16: the job's sniff is awaited under the job's cancel.
    #[test]
    fn the_job_sniff_hears_the_cancel() {
        let src = include_str!("worker.rs");
        let src = &src[..src.find("#[cfg(test)]\nmod tests {").or_else(|| src.find("#[cfg(test)]\r\nmod tests {")).expect("test module")];
        assert_eq!(src.matches("extract_with_evidence(").count(), 1);
        let line = src.lines().find(|l| l.contains("extract_with_evidence(")).unwrap();
        assert!(line.contains("until_cancelled(&cancel,"), "{line}");
    }

    /// A mistyped YouTube id (2026-10-07): the card said «Απρόβλεπτο
    /// σφάλμα». The downloader's code must come back out of the chain the
    /// pipeline wraps around it.
    #[test]
    fn an_unavailable_video_keeps_its_code_through_the_pipeline() {
        let line = "ERROR: [youtube] zzzzzzzzzz0: This video is unavailable";
        let code = omni_broadcast::errors::classify_download_error(line);
        let e = anyhow::Error::from(omni_broadcast::downloader::DownloadError { code, message: line.into() })
            .context(code.as_str());
        assert_eq!(classify_pipeline_error(&e), ErrorCode::PrivateOrRemoved);
    }

    fn verdict(class: EvidenceClass, signals: &[&str], diagnosed: bool) -> Evidence {
        Evidence { class, signals: signals.iter().map(|s| s.to_string()).collect(), diagnosed }
    }

    #[test]
    fn evidence_names_the_exact_failure() {
        let orig = ErrorCode::NoStreamFound;
        let (c, m) = evidence_code(orig, &verdict(EvidenceClass::None, &[], false));
        assert_eq!((c, m), (orig, None), "not diagnosed: no claim that the page has no video");
        let (c, m) = evidence_code(orig, &verdict(EvidenceClass::None, &[], true));
        assert_eq!(c, ErrorCode::NoVideoOnPage);
        assert_eq!(m.as_deref(), Some("Δεν βρέθηκε βίντεο ούτε στον δεύτερο έλεγχο"));
        assert_eq!(evidence_code(ErrorCode::Http403, &verdict(EvidenceClass::Weak, &["player-container"], true)), (ErrorCode::Http403, None));
        let (c, m) = evidence_code(orig, &verdict(EvidenceClass::Strong, &["og:video", "embed:jwplayer"], false));
        assert_eq!(c, ErrorCode::VideoUnresolved);
        assert_eq!(m.as_deref(), Some("Βρέθηκε βίντεο στη σελίδα (og:video, embed:jwplayer) αλλά δεν κατέβηκε"));
        let (c, m) = evidence_code(orig, &verdict(EvidenceClass::Protected, &["eme:com.widevine.alpha", "mse:video/mp4"], true));
        assert_eq!(c, ErrorCode::DrmProtected);
        assert_eq!(m.as_deref(), Some("Το βίντεο έχει DRM (com.widevine.alpha)"));
        assert_eq!(evidence_code(orig, &verdict(EvidenceClass::LoginWall, &["http-401 cdn.example"], true)), (ErrorCode::LoginRequired, None));
        assert_eq!(evidence_code(orig, &verdict(EvidenceClass::GeoBlocked, &["http-451 cdn.example"], false)), (ErrorCode::GeoBlocked, None));
        // every result is a final code: nothing here sends a job round again
        for class in [EvidenceClass::Protected, EvidenceClass::LoginWall, EvidenceClass::GeoBlocked, EvidenceClass::Strong] {
            let (c, _) = evidence_code(ErrorCode::UnsupportedUrl, &verdict(class, &[], true));
            assert!(!c.is_retryable(), "{c}");
        }
    }

    #[test]
    fn the_card_names_the_articles_unnamed_player() {
        let h = vec!["player.example-video.test".to_string()];
        let line = frame_player_line_el(ErrorCode::NoStreamFound, None, &h).expect("a player line");
        assert!(line.contains("player.example-video.test"), "{line}");
        assert!(line.contains("«Μεταφόρτωση αρχείου»"), "{line}");
        assert!(frame_player_line_el(ErrorCode::UnsupportedUrl, None, &h).is_some());
        assert_eq!(frame_player_line_el(ErrorCode::VideoUnresolved, Some("Βρέθηκε βίντεο"), &h), None);
        assert_eq!(frame_player_line_el(ErrorCode::NoStreamFound, Some("άλλη αιτία"), &h), None);
        assert_eq!(frame_player_line_el(ErrorCode::NoStreamFound, None, &[]), None);
        assert_eq!(frame_player_line_el(ErrorCode::Http403, None, &h), None);
        assert!(frame_player_line_el(ErrorCode::NoVideoOnPage, Some("Δεν βρέθηκε βίντεο ούτε στον δεύτερο έλεγχο"), &h).is_some());
        // At most three hosts are named.
        let four: Vec<String> = (1..=4).map(|i| format!("p{i}.example-video.test")).collect();
        let line = frame_player_line_el(ErrorCode::NoStreamFound, None, &four).unwrap();
        assert!(line.contains("p1.example-video.test, p2.example-video.test, p3.example-video.test"), "{line}");
        assert!(!line.contains("p4.example-video.test"), "{line}");
    }

    #[test]
    fn the_second_look_needs_repair_on_a_page_and_nothing_proven() {
        use EvidenceClass as C;
        for passive in [None, Some(C::Weak), Some(C::None)] {
            assert!(!should_diagnose(RepairMode::Off, passive, false), "off never diagnoses");
            assert!(should_diagnose(RepairMode::Shadow, passive, false));
            assert!(should_diagnose(RepairMode::Hold, passive, false));
            assert!(!should_diagnose(RepairMode::Hold, passive, true), "a platform post is never re-sniffed");
        }
        for passive in [C::Protected, C::LoginWall, C::GeoBlocked, C::Strong] {
            assert!(!should_diagnose(RepairMode::Hold, Some(passive), false), "{passive:?} is already decided");
        }
    }

    /// A job the site itself named a video for can never be "no video on the
    /// page", and needs no second look.
    #[test]
    fn one_scanned_video_counts_as_named_by_the_site() {
        assert!(!site_named_video(false, 0));
        assert!(site_named_video(false, 1), "a single video is enough, not only several");
        assert!(site_named_video(false, 3));
        assert!(site_named_video(true, 0));
    }

    #[test]
    fn a_video_the_site_named_is_never_reported_missing() {
        assert!(with_site_hint(None, false).is_none());
        let named = with_site_hint(None, true).unwrap();
        assert_eq!(named.class, EvidenceClass::Strong);
        assert_eq!(named.signals, vec!["named-by-site"]);
        assert_eq!(evidence_code(ErrorCode::NoStreamFound, &named).0, ErrorCode::VideoUnresolved);
        assert!(!should_diagnose(RepairMode::Hold, Some(named.class), false));
        // over a weak or empty look it wins; over a refusal it does not
        let weak = verdict(EvidenceClass::Weak, &["player-container"], false);
        let both = with_site_hint(Some(weak), true).unwrap();
        assert_eq!(both.class, EvidenceClass::Strong);
        assert!(both.signals.contains(&"player-container".to_string()));
        let drm = with_site_hint(Some(verdict(EvidenceClass::Protected, &["drm:setkeys"], false)), true).unwrap();
        assert_eq!(drm.class, EvidenceClass::Protected);
    }

    /// A job MCR cancelled while the page was judged gets no verdict event and
    /// keeps today's code; the same page for a job still ours gets both.
    #[tokio::test]
    async fn a_cancelled_job_gets_no_evidence_verdict() {
        let db = std::env::temp_dir().join(format!("omni_p102_cancel_{}.db", std::process::id()));
        let _ = std::fs::remove_file(&db);
        let repo = Repository::new(&db).unwrap();
        let id = repo
            .enqueue(&omni_core::models::NewJob::new("https://news.example/a", "slug-a", "Test Person"), 24)
            .unwrap()
            .job_id();
        let job = repo.lease_job("w1", 60).unwrap().expect("leased");
        assert_eq!(job.id, id);
        let page = || {
            let mut snap = omni_browser::PageSnapshot::new("https://news.example/a");
            snap.meta = vec![("og:video".into(), "https://cdn.example/v.mp4".into())];
            FailedPage {
                url: "https://news.example/a",
                mode: RepairMode::Off,
                snapshot: Some(snap),
                sniffed_streams: &[],
                original: ErrorCode::NoStreamFound,
                named_by_site: false,
            }
        };
        let notes = |repo: &Repository| {
            repo.get_job_events(id, 50).unwrap().iter().filter(|e| e.message.starts_with("Evidence:")).count()
        };

        let cancel = CancellationToken::new();
        cancel.cancel();
        let (code, line, _) = assess_failed_page(&repo, "w1", id, &cancel, page()).await;
        assert_eq!((code, line), (ErrorCode::NoStreamFound, None));
        assert_eq!(notes(&repo), 0, "no verdict for a cancelled job");

        let live = CancellationToken::new();
        let (code, line, _) = assess_failed_page(&repo, "w1", id, &live, page()).await;
        assert_eq!(code, ErrorCode::VideoUnresolved);
        assert!(line.is_some());
        assert_eq!(notes(&repo), 1);

        let (code, _, _) = assess_failed_page(&repo, "someone-else", id, &live, page()).await;
        assert_eq!(code, ErrorCode::NoStreamFound, "a lost lease gets no verdict either");
        assert_eq!(notes(&repo), 1);
        drop(repo);
        let _ = std::fs::remove_file(&db);
    }

    /// A page whose only find is an unnamed player (P21.6d): the card names
    /// its host, the job notes it, and the snapshot kept as evidence keeps the
    /// host, also when the diagnostic run's snapshot takes its place.
    #[tokio::test]
    async fn a_failed_page_with_an_unnamed_player_names_its_host_on_the_card() {
        let db = std::env::temp_dir().join(format!("omni_p216d_frame_{}.db", std::process::id()));
        let _ = std::fs::remove_file(&db);
        let repo = Repository::new(&db).unwrap();
        let id = repo
            .enqueue(&omni_core::models::NewJob::new("https://news.example/b", "slug-b", "Test Person"), 24)
            .unwrap()
            .job_id();
        let job = repo.lease_job("w1", 60).unwrap().expect("leased");
        assert_eq!(job.id, id);
        let hosts = vec!["player.example".to_string()];
        let mut snap = omni_browser::PageSnapshot::new("https://news.example/b");
        snap.frame_hosts = hosts.clone();
        let page = FailedPage {
            url: "https://news.example/b",
            mode: RepairMode::Off,
            snapshot: Some(snap.clone()),
            sniffed_streams: &[],
            original: ErrorCode::NoStreamFound,
            named_by_site: false,
        };
        let (code, line, kept) = assess_failed_page(&repo, "w1", id, &CancellationToken::new(), page).await;
        assert_eq!(code, ErrorCode::NoStreamFound, "an unnamed player alone is weak: the code stands");
        assert_eq!(line, frame_player_line_el(ErrorCode::NoStreamFound, None, &hosts));
        assert!(line.as_deref().is_some_and(|l| l.contains("player.example")), "{line:?}");
        assert_eq!(kept.map(|s| s.frame_hosts), Some(hosts.clone()));
        let events = repo.get_job_events(id, 50).unwrap();
        assert!(events.iter().any(|e| e.message == "The article has a video player from player.example that was not read"), "{events:?}");
        assert!(events.iter().any(|e| e.message.contains("frame:player.example")), "{events:?}");

        // The diagnostic snapshot that replaces the first look keeps its hosts.
        let diag = omni_browser::PageSnapshot::new("https://news.example/b");
        assert_eq!(keep_frame_hosts(Some(&snap), diag).frame_hosts, hosts);
        let mut own = omni_browser::PageSnapshot::new("https://news.example/b");
        own.frame_hosts = vec!["other.example".into()];
        assert_eq!(keep_frame_hosts(Some(&snap), own).frame_hosts, vec!["other.example".to_string()]);
        drop(repo);
        let _ = std::fs::remove_file(&db);
    }
}

#[cfg(test)]
mod sniff_fallback_tests {
    use super::{falls_back_to_ytdlp, sniff_result_end, SniffEnd, Why};

    /// P21.6b: after the browser found nothing in the article, yt-dlp's generic scan
    /// that lists several raw videos is not taken; anything else still falls back.
    #[test]
    fn a_generic_playlist_of_raw_videos_is_refused_only_after_the_browser_saw_nothing() {
        use super::generic_playlist_refused;
        use omni_broadcast::downloader::PageScan;
        let mp4 = |n: u32| format!("https://cdn.example-news.gr/media/clip{n}.mp4");
        let generic = |videos: Vec<String>| PageScan { videos, generic_only: true, ..PageScan::default() };
        let three = generic(vec![mp4(1), mp4(2), mp4(3)]);
        assert_eq!(generic_playlist_refused(true, Some(&three)), Some(3));
        assert_eq!(generic_playlist_refused(false, Some(&three)), None, "a timeout or launch failure keeps the fallback");
        assert_eq!(generic_playlist_refused(true, Some(&generic(vec![mp4(1)]))), None, "one html5 entry still falls back");
        assert_eq!(generic_playlist_refused(true, Some(&PageScan { hand_off_only: true, ..three.clone() })), None);
        assert_eq!(generic_playlist_refused(true, Some(&PageScan { generic_only: false, ..three.clone() })), None);
        let with_youtube = generic(vec![mp4(1), "https://www.youtube.com/watch?v=abcdefghijk".to_string(), mp4(3)]);
        assert_eq!(generic_playlist_refused(true, Some(&with_youtube)), None);
        assert_eq!(generic_playlist_refused(true, None), None);
    }

    /// P21.6b: only "the browser opened the page and found nothing" counts.
    #[test]
    fn only_a_browser_that_found_nothing_saw_nothing() {
        use super::sniff_saw_nothing_in;
        use omni_browser::BrowserError;
        let err = |e: BrowserError| anyhow::Error::new(e);
        assert!(sniff_saw_nothing_in(&err(BrowserError::NoStreamFound("x".into()))));
        assert!(sniff_saw_nothing_in(&err(BrowserError::NoStreamFound("x".into())).context("while reading the page")));
        assert!(!sniff_saw_nothing_in(&err(BrowserError::Timeout("x".into()))));
        assert!(!sniff_saw_nothing_in(&err(BrowserError::LaunchFailed("x".into()))));
        assert!(!sniff_saw_nothing_in(&err(BrowserError::IsPhoto("x".into()))));
        assert!(!sniff_saw_nothing_in(&anyhow::anyhow!("the page did not load")));
    }

    /// P21.6b: the refusal is decided before the fallback's yt-dlp attempt, and only
    /// for a sniff that ended in an error.
    #[test]
    fn the_generic_playlist_is_judged_before_yt_dlps_own_pick() {
        let src = include_str!("worker.rs");
        let src = &src[..src.find("#[cfg(test)]\nmod tests {").or_else(|| src.find("#[cfg(test)]\r\nmod tests {")).expect("test module")];
        let body = &src[src.find("async fn run_job_steps(").expect("run_job_steps")..];
        let fallback = body.find("if falls_back_to_ytdlp(sniff_first, end) && !is_photo_failure(&process_result) {").expect("the fallback");
        let judged = body.find(concat!("generic_playlist_", "refused(sniff_saw_nothing, deferred_scan.as_ref())")).expect("the refusal");
        let attempt = body
            .match_indices(concat!("ytdlp_", "attempt("))
            .map(|(i, _)| i)
            .find(|&i| body[i..].split_once('\n').is_some_and(|(l, _)| l.contains("&refused_held")))
            .expect("the fallback's yt-dlp attempt");
        let guard = body[fallback..judged].rfind("if end == SniffEnd::Error {").map(|i| fallback + i).expect("inside end == SniffEnd::Error");
        assert!(fallback < guard && guard < judged && judged < attempt, "fallback {fallback}, guard {guard}, judged {judged}, attempt {attempt}");
        let refusal = judged + body[judged..attempt].rfind("process_result = Err(").expect("the refusal's ending");
        assert!(body[refusal..attempt].contains("} else {"), "yt-dlp's own pick is tried only when nothing was refused");
        assert!(body.contains("sniff_saw_nothing = sniff_saw_nothing_in(&sniff_err);"), "set in the Err arm");
    }


    #[test]
    fn a_sniff_that_ended_on_a_platform_page_is_never_taken() {
        let post = Some("https://www.youtube.com/watch?v=abcdefghijk");
        let page = Some("https://www.example-news.gr/article");
        assert_eq!(sniff_result_end(true, true, post), Some(SniffEnd::LandedOnPlatform));
        assert_eq!(sniff_result_end(true, true, page), None);
        assert_eq!(sniff_result_end(true, true, None), None);
        // yt-dlp went first (P25.5): its answer stands, whether the post showed a stream or none.
        assert_eq!(sniff_result_end(false, true, post), Some(SniffEnd::LandedOnPlatform));
        assert_eq!(sniff_result_end(false, false, post), Some(SniffEnd::LandedOnPlatform));
        assert!(!falls_back_to_ytdlp(false, SniffEnd::LandedOnPlatform), "yt-dlp is not asked twice");
        for page in [page, None] {
            assert_eq!(sniff_result_end(false, true, page), None);
            assert_eq!(sniff_result_end(false, false, page), Some(SniffEnd::Error));
        }
        // Asked first, a browser that failed there is a failed browser, as before.
        assert_eq!(sniff_result_end(true, false, post), Some(SniffEnd::Error));
        assert_eq!(sniff_result_end(true, false, page), Some(SniffEnd::Error));
        assert!(falls_back_to_ytdlp(true, sniff_result_end(true, true, post).unwrap()));
    }

    #[test]
    fn yt_dlp_is_tried_after_the_browser_only_when_it_found_no_usable_video() {
        assert!(falls_back_to_ytdlp(true, SniffEnd::Error));
        assert!(falls_back_to_ytdlp(true, SniffEnd::PostsHaveNoVideo));
        assert!(falls_back_to_ytdlp(true, SniffEnd::LandedOnPlatform));
        assert!(falls_back_to_ytdlp(true, SniffEnd::SiteWide), "yt-dlp's pick may be another video; guard_scan blocks a furniture one");
        for end in [
            SniffEnd::Found,
            SniffEnd::AllLive,
            SniffEnd::AllDead,
            SniffEnd::SiblingsHoldTheRest,
            SniffEnd::Cancelled,
            SniffEnd::LeaseLost,
            SniffEnd::NotRun,
        ] {
            assert!(!falls_back_to_ytdlp(true, end), "{end:?}");
        }
    }

    /// P21.5 KEY: a page whose only videos are other articles' cards does not hand the job to
    /// yt-dlp's own pick, which is the same card video under this article's title.
    #[test]
    fn other_articles_card_videos_do_not_fall_back_to_yt_dlp() {
        assert!(!falls_back_to_ytdlp(true, SniffEnd::OtherStories));
        assert!(!falls_back_to_ytdlp(false, SniffEnd::OtherStories));
    }

    /// P21.5: the cards' videos leave the candidates; the page's own stay, in order.
    #[test]
    fn other_articles_card_videos_are_split_from_the_pages_own() {
        use omni_browser::sniffer::StreamMeta;
        let cards: Vec<String> =
            ["a", "b", "c"].iter().map(|c| format!("http://127.0.0.1:1/media/cards/{c}-hor.mp4")).collect();
        let card = StreamMeta { elsewhere: true, ..Default::default() };
        let mut meta: std::collections::HashMap<String, StreamMeta> = cards.iter().map(|u| (u.clone(), card)).collect();
        let (own, other) = super::split_other_stories(cards.clone(), &meta);
        assert!(own.is_empty());
        assert_eq!(other, cards);
        let dm = "https://www.dailymail.co.uk/embed/video/1234567.html".to_string();
        let net = "https://cdn.news.example/clip.mp4".to_string();
        meta.insert(dm.clone(), StreamMeta { in_article: Some(true), ..Default::default() });
        let mut all = vec![cards[0].clone(), dm.clone()];
        all.extend(cards[1..].iter().cloned());
        all.push(net.clone());
        let (own, other) = super::split_other_stories(all, &meta);
        assert_eq!(own, vec![dm, net], "a stream with no meta is the page's own");
        assert_eq!(other, cards);
    }

    /// P21.7: the page's own file beside its Dailymotion video is the job's video only when
    /// Dailymotion is gone, and is never queued or offered beside it.
    #[tokio::test]
    async fn a_dailymotion_fallback_is_taken_only_when_dailymotion_is_gone() {
        use omni_broadcast::downloader::{choose_primary, sniffed_cands, Choice, Probe, MAX_LIVE_PROBES};
        use omni_browser::sniffer::StreamMeta;
        let dm = "https://www.dailymotion.com/video/x7wwww3".to_string();
        let fhd = "https://video.news.example/mp4/FHD/34/FHD_NEWS_3456789.mp4".to_string();
        let meta: std::collections::HashMap<String, StreamMeta> = [
            (dm.clone(), StreamMeta { in_article: Some(true), ..Default::default() }),
            (fhd.clone(), StreamMeta { in_article: Some(true), declared: true, fallback: true, ..Default::default() }),
        ]
        .into();
        let streams = vec![dm.clone(), fhd.clone()];
        let cands = sniffed_cands(&streams, |u| omni_browser::sniffer::is_demoted(&meta, u));
        let pick = |dm_probe: Probe| {
            let (cands, dm) = (cands.clone(), dm.clone());
            async move {
                match choose_primary(&cands, MAX_LIVE_PROBES, |u| {
                    let p = if u == dm { dm_probe } else { Probe::Unknown };
                    async move { p }
                })
                .await
                {
                    Choice::Primary { url, .. } => url,
                    other => panic!("no primary: {other:?}"),
                }
            }
        };
        // Dailymotion plays: it is the job's video, and its fallback is neither queued nor offered.
        let primary = pick(Probe::Ok).await;
        assert_eq!(primary, dm);
        assert_eq!(super::without_fallbacks(streams.clone(), &primary, &meta), vec![dm.clone()]);
        // Dailymotion is gone: the page's own file is the job's video.
        let primary = pick(Probe::Dead(omni_broadcast::errors::ErrorCode::PrivateOrRemoved)).await;
        assert_eq!(primary, fhd);
        assert_eq!(super::without_fallbacks(vec![fhd.clone()], &primary, &meta), vec![fhd.clone()]);
        // Dailymotion is gone and an in-article YouTube of another clip is the job's video: the
        // page's own file is an ordinary stream again, queued or offered as before.
        let yt = "https://www.youtube.com/watch?v=aBcDeFgHiJk".to_string();
        assert_eq!(super::without_fallbacks(vec![yt.clone(), fhd.clone()], &yt, &meta), vec![yt.clone(), fhd.clone()]);
        // Dailymotion still there beside that YouTube: the file stays out.
        assert_eq!(super::without_fallbacks(vec![yt.clone(), dm.clone(), fhd.clone()], &yt, &meta), vec![yt, dm.clone()]);
    }

    const PLAYER: &str = "player.example-video.test";

    fn scratch() -> (tempfile::TempDir, omni_core::repository::Repository) {
        let dir = tempfile::tempdir().unwrap();
        let repo = omni_core::repository::Repository::new(dir.path().join("omni.db")).unwrap();
        (dir, repo)
    }

    fn repair_cfg(auto_approve: bool) -> crate::repair::RepairCfg {
        crate::repair::RepairCfg {
            mode: omni_core::config::RepairMode::Hold,
            live: None,
            budget: std::time::Duration::from_secs(5),
            hold_hours: 24,
            held_max_bytes: 5_000,
            auto_deliver_after_approvals: 5,
            auto_approve,
            llm: crate::repair::LlmCfg::default(),
            egress_allow: Default::default(),
        }
    }

    /// A job for article `n`, leased by "w".
    fn leased(repo: &omni_core::repository::Repository, n: u32) -> i64 {
        let id = repo
            .enqueue(
                &omni_core::models::NewJob::new(format!("https://www.example-news.gr/a/{n}"), format!("{n}_ANNA_GIORTI"), "ANNA"),
                omni_core::repository::DEFAULT_DEDUP_WINDOW_HOURS,
            )
            .unwrap()
            .job_id();
        assert!(repo.lease_job_by_id(id, "w", 180).unwrap());
        id
    }

    /// MCR decides on a held video of the player.
    fn decide(repo: &omni_core::repository::Repository, n: u32, approve: bool) {
        let (id, sha) = (leased(repo, n), "ab".repeat(32));
        assert!(repo.hold_output(id, "w", "temp/held/x/clip.mxf", 10, &sha, Some(9.0), chrono::Utc::now() + chrono::Duration::hours(24)).unwrap());
        assert!(repo.mark_held_frame(id, "w", PLAYER).unwrap());
        assert!(repo.finish(id, "w", omni_core::models::JobStatus::AwaitingApproval, None, None, None).unwrap());
        assert!(if approve { repo.approve_held(id, &sha, "desk") } else { repo.reject_held(id, "other", "no", "desk") }.unwrap());
    }

    fn marked_host(db: &std::path::Path, id: i64) -> Option<String> {
        rusqlite::Connection::open(db.join("omni.db")).unwrap().query_row("SELECT auto_player_host FROM queue WHERE id = ?", [id], |r| r.get(0)).unwrap()
    }

    /// The delivery of a video that the player's `page` gave to the job leased by `owner`.
    fn judged(repo: &omni_core::repository::Repository, id: i64, owner: &str, auto: bool, page: &str) -> Option<super::SniffedDelivery> {
        let players = omni_browser::sniffer::ArticlePlayers::default();
        let seen = super::PlayerSeen { page, stream: "https://cdn.example-video.test/x.m3u8", pages: &[], players: &players, furniture: &[] };
        super::sniffed_delivery(repo, id, owner, &repair_cfg(auto), Some(seen))
    }

    /// P28.2 (before it, P21.6a: every such video waited): the site's own video is delivered as ever, and
    /// an unnamed player's is judged. With `repair.auto_approve` off it waits as before.
    #[test]
    fn a_video_from_an_unnamed_player_is_judged_and_any_other_is_delivered() {
        use omni_broadcast::pipeline::DeliveryMode;
        let (db, repo) = scratch();
        let id = leased(&repo, 1);
        let own = super::sniffed_delivery(&repo, id, "w", &repair_cfg(true), None).unwrap();
        assert_eq!((own.mode, own.host), (DeliveryMode::Deliver, None));
        assert_eq!(marked_host(db.path(), id), None);

        let page = format!("https://{PLAYER}/e/48213");
        let off = judged(&repo, id, "w", false, &page).unwrap();
        assert_eq!((off.mode, off.why), (DeliveryMode::Hold { hold_hours: 24, held_max_bytes: 5_000 }, None));
        assert_eq!(marked_host(db.path(), id), None, "a held video is no delivery");
        let on = judged(&repo, id, "w", true, &page).unwrap();
        assert_eq!((on.mode, on.host.as_deref()), (DeliveryMode::Judged { min_secs: 5, hold_hours: 24, held_max_bytes: 5_000 }, Some(PLAYER)));
        assert_eq!(marked_host(db.path(), id).as_deref(), Some(PLAYER), "recorded before the pipeline runs");
        // The article site's cookies never go to the player's host.
        assert_eq!(super::frame_cookies(true, Some("sid=1")), None);
        assert_eq!(super::frame_cookies(false, Some("sid=1")), Some("sid=1"));
    }

    /// P21.6e, P28.2: the judge reads MCR's decisions by the exact host. An approved player delivers
    /// whatever its address says, a rejected one waits however good its address is.
    #[test]
    fn a_players_delivery_follows_mcrs_last_decision_on_its_exact_host() {
        use omni_broadcast::pipeline::DeliveryMode;
        let (_db, repo) = scratch();
        decide(&repo, 1, true);
        let id = leased(&repo, 2);
        let judged = |auto: bool, page: &str| judged(&repo, id, "w", auto, page).unwrap();
        let bare = "https://Player.Example-Video.test/player";
        for auto in [true, false] {
            let got = judged(auto, bare);
            assert_eq!((got.mode, got.host.as_deref()), (DeliveryMode::Judged { min_secs: 0, hold_hours: 24, held_max_bytes: 5_000 }, Some(PLAYER)));
        }
        for other in ["https://other-player.test/player", "https://x.player.example-video.test/player", "http://127.0.0.1:5555/player"] {
            let got = judged(true, other);
            assert_eq!((got.mode.may_deliver(), got.why), (false, Some(Why::NoId)), "{other}");
        }
        decide(&repo, 3, false);
        let got = judged(true, "https://player.example-video.test/e/48213");
        assert_eq!((got.mode.may_deliver(), got.why, got.host.as_deref()), (false, Some(Why::RejectedBefore), Some(PLAYER)));
    }

    /// P28.2: what the page showed of the player decides too, and the events name hosts only.
    #[test]
    fn the_article_s_other_players_and_a_picture_alone_are_seen_by_the_judge() {
        let (_db, repo) = scratch();
        let id = leased(&repo, 1);
        let page = format!("https://{PLAYER}/e/48213?token=SECRET");
        let ask = |pages: &[String], picture_only: Vec<String>| {
            let players = omni_browser::sniffer::ArticlePlayers { picture_only, ..Default::default() };
            let seen = super::PlayerSeen { page: &page, stream: "https://cdn.test/480p/video.m3u8?sig=SECRET", pages, players: &players, furniture: &[] };
            super::sniffed_delivery(&repo, id, "w", &repair_cfg(true), Some(seen)).unwrap()
        };
        let events = || repo.get_job_events(id, 100).unwrap().into_iter().map(|e| (e.level, e.message)).collect::<Vec<_>>();
        assert_eq!(ask(&[], vec!["https://cdn.test/480p/video.m3u8?sig=SECRET".into()]).why, Some(Why::PictureOnly));
        assert_eq!(ask(&[page.clone(), "https://another.test/e/77777".into()], vec![]).why, Some(Why::SeveralPlayers));
        assert!(ask(std::slice::from_ref(&page), vec![]).mode.may_deliver());
        assert!(!events().iter().any(|(l, _)| l == "WARN"), "one player");
        assert!(ask(&[page.clone(), format!("https://{PLAYER}/e/77777")], vec![]).mode.may_deliver());
        assert!(events().iter().any(|(l, m)| l == "WARN" && m.contains("1 more player")), "{:?}", events());
        assert!(!events().iter().any(|(_, m)| m.contains("SECRET")), "{:?}", events());
    }

    /// KEY (P28.2): a player's page the site shows on other articles too (a «latest videos» widget)
    /// left the candidates as furniture, its stream did not: the video waits, unless MCR approved
    /// the player.
    #[test]
    fn a_player_page_of_the_sites_other_articles_waits_for_mcr() {
        let (_db, repo) = scratch();
        let id = leased(&repo, 1);
        let page = format!("https://{PLAYER}/widget/48213");
        let players = omni_browser::sniffer::ArticlePlayers::default();
        let ask = |furniture: &[String]| {
            let seen = super::PlayerSeen { page: &page, stream: "https://cdn.example-video.test/x.m3u8", pages: &[], players: &players, furniture };
            super::sniffed_delivery(&repo, id, "w", &repair_cfg(true), Some(seen)).unwrap()
        };
        assert!(ask(&["https://cdn.example-video.test/promo.mp4".into()]).mode.may_deliver());
        // The same page under a tracking parameter.
        let known = [format!("{page}?utm_source=home")];
        let got = ask(&known);
        assert_eq!((got.mode.may_deliver(), got.why), (false, Some(Why::NoId)));
        decide(&repo, 2, true);
        assert!(ask(&known).mode.may_deliver());
    }

    /// KEY (P28.2): «Λάθος βίντεο», then «Νέα λήψη»: the new video is shown to MCR first, even when
    /// the player was approved for another job since; also when the store cannot say.
    #[test]
    fn a_job_with_a_wrong_video_before_waits_whatever_the_player() {
        let (db, repo) = scratch();
        let page = format!("https://{PLAYER}/e/48213");
        let id = leased(&repo, 1);
        assert!(judged(&repo, id, "w", true, &page).unwrap().mode.may_deliver());
        assert!(repo.finish(id, "w", omni_core::models::JobStatus::Completed, None, None, Some("watch/clip.mxf")).unwrap());
        repo.wrong_video_after_auto_delivery(id, "desk", chrono::Utc::now()).unwrap();
        decide(&repo, 2, true);
        assert!(repo.redownload_job(id).unwrap());
        assert!(repo.lease_job_by_id(id, "w2", 180).unwrap());
        for auto in [true, false] {
            let got = judged(&repo, id, "w2", auto, &page).unwrap();
            assert_eq!((got.mode.may_deliver(), got.why, got.host.as_deref()), (false, Some(Why::WrongBefore), Some(PLAYER)));
        }
        assert_eq!(marked_host(db.path(), id), None);
        let other = leased(&repo, 3);
        assert!(judged(&repo, other, "w", true, &page).unwrap().mode.may_deliver(), "another job of the approved player");
        rusqlite::Connection::open(db.path().join("omni.db")).unwrap().execute("ALTER TABLE repair_attempts RENAME TO gone", []).unwrap();
        assert_eq!(judged(&repo, other, "w", true, &page).unwrap().why, Some(Why::WrongBefore));
    }

    /// KEY (P28.2): a lease lost before the player is recorded: no download, nothing delivered.
    #[test]
    fn a_player_s_delivery_is_not_started_without_the_lease() {
        let (db, repo) = scratch();
        let id = leased(&repo, 1);
        let page = format!("https://{PLAYER}/e/48213");
        assert!(judged(&repo, id, "another", true, &page).is_none());
        assert_eq!(marked_host(db.path(), id), None);
        assert!(judged(&repo, id, "w", true, &page).is_some());
    }

    /// P28.2: the mark stays only with a delivery, done or waiting for the watchfolder; a hold says why.
    #[test]
    fn a_player_s_mark_goes_when_its_run_delivers_nothing() {
        use omni_broadcast::pipeline::RunOutcome;
        let (db, repo) = scratch();
        let id = leased(&repo, 1);
        let page = format!("https://{PLAYER}/e/48213");
        let mark = || judged(&repo, id, "w", true, &page).unwrap();
        mark().settle(&repo, id, "w", &Ok(RunOutcome::Delivered));
        assert_eq!(marked_host(db.path(), id).as_deref(), Some(PLAYER));
        mark().settle(&repo, id, "another", &Err(anyhow::anyhow!("x")));
        assert_eq!(marked_host(db.path(), id).as_deref(), Some(PLAYER), "another worker cleared it");
        for ended in [Ok(RunOutcome::Held), Err(anyhow::anyhow!("NETWORK"))] {
            mark().settle(&repo, id, "w", &ended);
            assert_eq!(marked_host(db.path(), id), None, "{ended:?}");
        }
        // Finished and waiting for the watchfolder: an error too, but the delivery is not over.
        let sql = rusqlite::Connection::open(db.path().join("omni.db")).unwrap();
        let waiting = mark();
        sql.execute("UPDATE queue SET delivery_wait = 1 WHERE id = ?", [id]).unwrap();
        waiting.settle(&repo, id, "w", &Err(anyhow::anyhow!("DELIVERY_FAILED")));
        assert_eq!(marked_host(db.path(), id).as_deref(), Some(PLAYER));

        sql.execute("UPDATE queue SET delivery_wait = 0 WHERE id = ?", [id]).unwrap();
        assert!(repo.hold_output(id, "w", "temp/held/x/clip.mxf", 10, "ab", Some(9.0), chrono::Utc::now()).unwrap());
        judged(&repo, id, "w", true, &format!("https://{PLAYER}/player")).unwrap().settle(&repo, id, "w", &Ok(RunOutcome::Held));
        assert_eq!(repo.get_held(id).unwrap().unwrap().why.as_deref(), Some("no_id"));
    }

    /// The code of [`super::run_job_steps`], and its Found arm.
    fn job_steps() -> (&'static str, &'static str) {
        let src = include_str!("worker.rs");
        let src = &src[..src.find("#[cfg(test)]\nmod tests {").or_else(|| src.find("#[cfg(test)]\r\nmod tests {")).expect("test module")];
        let body = &src[src.find("async fn run_job_steps(").expect("run_job_steps")..];
        let found = body.find("sniff_end = SniffEnd::Found;").expect("the Found arm");
        (body, &body[found..found + body[found..].find("None if all_dead.is_some()").expect("the arm's end")])
    }

    /// P21.6e, P28.2: a player's video is judged before the download, by both ways that download one;
    /// the Held arm marks the player before the job is parked; the ladder never reads player trust.
    #[test]
    fn the_player_is_judged_before_the_download_and_marked_before_the_hold_is_parked() {
        let (body, arm) = job_steps();
        let decided = arm.find("= sniffed_delivery(repo, job_id, owner, &repair.cfg, player)").expect("the delivery decided");
        let download = arm.find(".process_job_mode(").expect("the download");
        let settled = arm.find("delivery.settle(repo, job_id, owner, &process_result);").expect("the run settled");
        assert!(decided < download && download < settled, "decided {decided}, download {download}, settled {settled}");
        let own_page = &body[body.find("if let Some((stream, seen)) = found {").expect("the player's own page")..];
        let decided = own_page.find("= sniffed_delivery(repo, job_id, owner, &repair.cfg, Some(player))").expect("the delivery decided");
        let download = own_page.find(".process_job_mode(again, owner,").expect("the download");
        let settled = own_page.find("delivery.settle(repo, job_id, owner, &process_result);").expect("the run settled");
        assert!(decided < download && download < settled);
        assert!(!own_page[..settled].contains("DeliveryMode::Deliver"));

        let held_arm = &body[body.find("match process_result {").expect("the outcome")..];
        held_arm.find(concat!("park_", "held(repo, job_id, owner, held_frame_host.as_deref())")).expect("the Held arm parks through park_held");
        let src = include_str!("worker.rs");
        let helper = &src[src.find("fn park_held(").expect("park_held")..];
        let mark = helper.find(concat!("repo.mark_", "held_frame(job_id, owner, h)")).expect("the mark");
        let park = helper.find(concat!("finish_", "held(repo, job_id, owner)")).expect("the park");
        assert!(mark < park, "mark {mark}, park {park}");
        for ladder in [include_str!("repair.rs"), include_str!("repair_dry.rs")] {
            assert!(!ladder.contains(concat!("player_host_", "approved")), "a player's approval says nothing of a repaired video");
        }
    }

    /// P21.6a: the Found arm downloads and probes with these choices, not around them; its delivery
    /// comes only from the judge (P28.2).
    #[test]
    fn the_found_arm_judges_a_frames_video_and_sends_it_no_cookies() {
        let (body, arm) = job_steps();
        assert!(arm.contains("let player = primary_is_frame.then_some(PlayerSeen { page: &player_page, stream: &primary,"));
        assert!(arm.contains("delivery.mode,"));
        assert!(!arm.contains("DeliveryMode::"), "the Found arm chooses its delivery only through sniffed_delivery");
        assert!(arm.contains("frame_cookies(primary_is_frame, bundle.cookies.as_deref())"));
        assert!(arm.find("without_other_frames(").is_none(), "filtered before the arm");
        let probe = body.find("p = engine.probe_candidate(probes, job_id, &u,").expect("the probe");
        let guard = body.find("let cookies = frame_cookies(is_frame(&u), session.cookies.as_deref());").expect("the probe's cookies");
        assert!(guard < probe && body[probe..].starts_with("p = engine.probe_candidate(probes, job_id, &u, Some(referer), Some(&session.user_agent), cookies)"));
        let filtered = body.find("streams = without_other_frames(streams, p, &bundle.meta);").expect("the frames filtered");
        assert!(filtered < body.find("queue_article_siblings(").unwrap());
        assert_eq!(body.matches("offer_site_wide(repo, &job, &offered_furniture)").count(), 1);
        assert_eq!(body.matches("offer_site_wide(repo, &retry_job, &offered_furniture)").count(), 1);
    }

    /// P21.6a (lead): a page with two unnamed players in its body. The job takes the first,
    /// judged; the second is neither queued as a sibling (it would be delivered without
    /// approval) nor offered.
    #[test]
    fn a_second_unnamed_player_is_never_queued_or_offered() {
        use omni_browser::sniffer::StreamMeta;
        let dir = tempfile::tempdir().unwrap();
        let repo = omni_core::repository::Repository::new(dir.path().join("omni.db")).unwrap();
        let mut j = omni_core::models::NewJob::new("https://www.example-news.gr/a/1", "1_ANNA_GIORTI", "ANNA");
        j.keyword = "GIORTI".into();
        repo.enqueue(&j, omni_core::repository::DEFAULT_DEDUP_WINDOW_HOURS).unwrap();
        let mut job = repo.lease_job("w1", 180).unwrap().expect("leased");
        let (f1, f2) = ("https://player.example-video.test/e/1".to_string(), "https://player.example-video.test/e/2".to_string());
        let frame = StreamMeta { in_article: Some(true), frame: true, ..Default::default() };
        let meta: std::collections::HashMap<String, StreamMeta> = [(f1.clone(), frame), (f2.clone(), frame)].into();

        let streams = super::without_other_frames(vec![f1.clone(), f2.clone()], &f1, &meta);
        assert_eq!(streams, vec![f1.clone()]);
        omni_broadcast::article::queue_article_siblings(&repo, "w1", &mut job, &f1, &streams, &Default::default());
        assert_eq!(repo.get_all_jobs().unwrap().len(), 1, "no sibling job");
        assert!(repo.get_job(job.id).unwrap().unwrap().candidates_json.is_none(), "nothing offered");

        // Nor as the site's furniture.
        let furniture = vec![omni_core::site_videos::Furniture { url: f2.clone(), other_articles: 3 }];
        assert!(super::offerable_furniture(&furniture, &meta).is_empty());
        let other = omni_core::site_videos::Furniture { url: "https://www.youtube.com/watch?v=sItEpRoMo01".into(), other_articles: 3 };
        assert_eq!(super::offerable_furniture(std::slice::from_ref(&other), &meta), vec![other]);
    }

    /// P21.6a: the page assessment does not count a failed unnamed player page as the page's video.
    #[test]
    fn the_page_assessment_does_not_count_frames() {
        let (own, frame) = ("https://cdn.example-news.gr/v.m3u8".to_string(), "https://player.example-video.test/e/1".to_string());
        assert_eq!(super::frame_free(&[frame.clone(), own.clone()], std::slice::from_ref(&frame)), vec![own.clone()]);
        assert_eq!(super::frame_free(std::slice::from_ref(&frame), std::slice::from_ref(&frame)), Vec::<String>::new());
        assert_eq!(super::frame_free(std::slice::from_ref(&own), &[]), vec![own]);
    }

    #[test]
    fn a_page_the_browser_was_not_asked_first_never_falls_back() {
        assert!(!falls_back_to_ytdlp(false, SniffEnd::Error));
        assert!(!falls_back_to_ytdlp(false, SniffEnd::PostsHaveNoVideo));
    }

    /// P17.18: a sniff that never got a browser (every one busy) read nothing.
    /// It is neither "no video" (yt-dlp's own pick, the promo risk) nor the
    /// direct download's failure (review, the page's second look, the repair
    /// ladder): the job is retried as NETWORK, which no site counts.
    #[test]
    fn a_sniff_that_found_every_browser_busy_is_retried_not_judged() {
        use super::{after_sniff_error, classify_pipeline_error, ErrorCode};
        use omni_broadcast::pipeline::RunOutcome;
        let busy = || anyhow::Error::new(omni_browser::browser::BrowsersBusy { waited_secs: 180, limit: 4 });

        // Asked first (no earlier failure): no yt-dlp pick, a retryable code.
        let (end, result) = after_sniff_error(Ok(RunOutcome::Delivered), busy());
        assert_eq!(end, SniffEnd::Busy);
        assert!(!falls_back_to_ytdlp(true, end), "no yt-dlp pick after a sniff that never ran");
        let code = classify_pipeline_error(&result.expect_err("the run is not a success"));
        assert_eq!(code, ErrorCode::Network);
        assert!(code.is_retryable());
        assert!(!omni_core::site_health::counts_against_site(code.as_str()));

        // After a failed direct download: its code does not win, the job is retried.
        let previous = Err(anyhow::anyhow!("UNSUPPORTED_URL: no extractor").context("UNSUPPORTED_URL"));
        let (end, result) = after_sniff_error(previous, busy().context("while reading the page"));
        assert_eq!(end, SniffEnd::Busy);
        assert_eq!(classify_pipeline_error(&result.unwrap_err()), ErrorCode::Network);

        // Control: a browser that ran and found nothing keeps the earlier path.
        let previous = Err(anyhow::anyhow!("UNSUPPORTED_URL: no extractor").context("UNSUPPORTED_URL"));
        let (end, result) = after_sniff_error(previous, anyhow::anyhow!("the page did not load"));
        assert_eq!(end, SniffEnd::Error);
        assert_eq!(classify_pipeline_error(&result.unwrap_err()), ErrorCode::UnsupportedUrl);
        let (end, result) = after_sniff_error(Ok(RunOutcome::Delivered), anyhow::anyhow!("the page did not load"));
        assert_eq!(end, SniffEnd::Error);
        assert!(result.is_ok() && falls_back_to_ytdlp(true, end));
    }
}

/// Whether a failed job's end is written to its site's health (P10.3): only a finished,
/// uncancelled job of its own page, with a code that says something about the site. A page whose
/// only videos are the site's furniture (P3.16) fails the job but says nothing about the site.
fn site_failure_counts(done: bool, cancelled: bool, is_child: bool, furniture_only: bool, code: &str) -> bool {
    done && !cancelled && !is_child && !furniture_only && omni_core::site_health::counts_against_site(code)
}

#[cfg(test)]
mod site_failure_tests {
    use super::*;

    #[test]
    fn a_furniture_only_ending_is_not_a_site_failure_but_a_real_no_stream_found_is() {
        assert!(site_failure_counts(true, false, false, false, "NO_STREAM_FOUND"), "control: counts as before");
        assert!(!site_failure_counts(true, false, false, true, "NO_STREAM_FOUND"));
    }

    #[test]
    fn the_furniture_ending_leaves_the_stored_site_health_unchanged() {
        let (_d, repo) = crate::site_memory::tests::repo();
        let health = HealthState::new();
        let url = "https://www.news.example/a/story-1";
        // As the end of run_job does it: only what site_failure_counts allows is recorded.
        for furniture_only in [true, false] {
            if site_failure_counts(true, false, false, furniture_only, "NO_STREAM_FOUND") {
                note_site_outcome(&repo, &health, 1, url, SiteOutcome::SiteFailure("NO_STREAM_FOUND".into()));
            }
            let row = repo.get_site("news.example").unwrap();
            if furniture_only {
                assert!(row.is_none(), "nothing recorded for the site");
            } else {
                assert_eq!(row.unwrap().consecutive_fail, 1, "a real NO_STREAM_FOUND still counts");
            }
        }
    }
}

/// Whether a failed job ended for lack of a video only because the page's videos are the site's
/// furniture (P3.16), which says nothing about the site: `pick_refused` is yt-dlp's first pick refused
/// as furniture (the route where yt-dlp goes first), `sniff` how the browser's look ended, and
/// `fallback_refused` whether yt-dlp's pick after the browser was refused (`None`: not made).
fn furniture_only_end(pick_refused: bool, sniff: SniffEnd, fallback_refused: Option<bool>) -> bool {
    match sniff {
        SniffEnd::SiteWide => fallback_refused.unwrap_or(true),
        SniffEnd::Error | SniffEnd::PostsHaveNoVideo | SniffEnd::LandedOnPlatform => fallback_refused.unwrap_or(pick_refused),
        SniffEnd::NotRun => pick_refused,
        SniffEnd::Found
        | SniffEnd::AllLive
        | SniffEnd::AllDead
        | SniffEnd::SiblingsHoldTheRest
        | SniffEnd::OtherStories
        | SniffEnd::Busy
        | SniffEnd::Cancelled
        | SniffEnd::LeaseLost => false,
    }
}

#[cfg(test)]
mod furniture_end_tests {
    use super::*;

    #[test]
    fn the_browser_first_route_ends_on_furniture_unless_yt_dlps_own_pick_is_another_video() {
        assert!(furniture_only_end(false, SniffEnd::SiteWide, None), "no pick was made after the browser");
        assert!(furniture_only_end(false, SniffEnd::SiteWide, Some(true)), "the pick was the same promo");
        assert!(!furniture_only_end(false, SniffEnd::SiteWide, Some(false)), "another video that then failed is a real failure");
        assert!(furniture_only_end(false, SniffEnd::Error, Some(true)), "browser found nothing, pick refused");
        assert!(!furniture_only_end(false, SniffEnd::Error, Some(false)));
    }

    #[test]
    fn the_yt_dlp_first_route_keeps_a_refused_pick_through_a_sniff_that_finds_nothing() {
        for end in [SniffEnd::Error, SniffEnd::PostsHaveNoVideo, SniffEnd::SiteWide, SniffEnd::NotRun] {
            assert!(furniture_only_end(true, end, None), "{end:?}");
            assert!(!furniture_only_end(false, end, None) || end == SniffEnd::SiteWide, "{end:?}: no refused pick, a real failure");
        }
    }

    #[test]
    fn a_sniff_that_chose_a_video_or_ended_for_another_reason_is_a_real_ending() {
        for end in [SniffEnd::Found, SniffEnd::AllLive, SniffEnd::AllDead, SniffEnd::SiblingsHoldTheRest, SniffEnd::Cancelled, SniffEnd::LeaseLost] {
            assert!(!furniture_only_end(true, end, Some(true)), "{end:?}");
        }
    }
}

#[cfg(test)]
#[path = "parked_delivery_tests.rs"]
mod parked_delivery_tests;

#[cfg(test)]
#[path = "retry_policy_tests.rs"]
mod retry_policy_tests;

#[cfg(test)]
#[path = "page_title_name_tests.rs"]
mod page_title_name_tests;

#[cfg(test)]
#[path = "article_videos_tests.rs"]
mod article_videos_tests;

#[cfg(test)]
#[path = "clip_job_tests.rs"]
mod clip_job_tests;

#[cfg(test)]
#[path = "wordpress_job_tests.rs"]
mod wordpress_job_tests;

#[cfg(test)]
#[path = "player_job_tests.rs"]
mod player_job_tests;
