//! The Settings section's «Απόδοση» card (P22.6): the speed test behind its
//! button and in the nightly window, and what its result sets by itself.
//! Admin only. The card's fields are saved by the operation form's route.
//!
//! The result is applied through that form's checks, while the test still
//! holds the encoder slots, and only when the settings it was measured with
//! are still in use. A test without a whole result changes nothing.

use std::sync::Arc;

use anyhow::Context;
use axum::extract::State;
use axum::http::StatusCode;
use axum::Json;
use chrono::{DateTime, Local, Timelike, Utc};

use omni_broadcast::speed_test::{Applied, Ended, Record, Refusal, SpeedReport, SpeedTest, Ticket, Tuning, MAX_TRIES};
use omni_core::config::{AppConfig, CPU_PERCENTS};
use omni_core::process::{cpu_share, logical_processors};
use omni_core::scheduler::TaskOutcome;
use omni_core::update_gate::GatePass;

use crate::admin_operation::{apply, OperationPayload};
use crate::auth::{ApiError, RequireAdmin};
use crate::state::AppState;

type JsonResult = Result<Json<serde_json::Value>, ApiError>;

/// The scheduled test runs only from 02:00 to before 06:00 local time: a run
/// missed overnight comes due at the daemon's start, which is no time for it.
const NIGHT_HOURS: std::ops::Range<u32> = 2..6;

/// The running daemon's side of the card; `AppState` has it once wired.
#[derive(Clone)]
pub struct Performance {
    pub test: Arc<SpeedTest>,
    /// The encoder slots at start: the worker pool lets that many jobs, plus
    /// the downloads, run at once until a restart.
    slots_at_start: usize,
}

impl Performance {
    pub fn new(test: Arc<SpeedTest>) -> Self {
        let slots_at_start = test.slots().total();
        Self { test, slots_at_start }
    }
}

/// The CPU share as this PC has it: its logical processors, and how many each
/// share leaves to the encoder.
pub fn cpu_json() -> serde_json::Value {
    let logical = logical_processors();
    let limits: serde_json::Map<String, serde_json::Value> =
        CPU_PERCENTS.iter().map(|p| (p.to_string(), cpu_share(logical, *p).0.into())).collect();
    serde_json::json!({ "logical": logical, "limits": limits })
}

/// Use `next`'s number of encodes at once from now on. `false`: the
/// number takes full effect only after a restart.
pub fn resize_encoders(state: &AppState, next: &AppConfig) -> bool {
    let n = at_once(next);
    match &state.speed {
        Some(p) => {
            if p.test.slots().total() != n {
                p.test.slots().resize(n);
            }
            n <= p.slots_at_start.max(2)
        }
        None => false,
    }
}

/// The encodes at once as the daemon reads them.
fn at_once(cfg: &AppConfig) -> usize {
    cfg.max_concurrent_transcodes.clamp(1, 8)
}

fn tuning_of(cfg: &AppConfig) -> Tuning {
    Tuning { max_concurrent_transcodes: at_once(cfg) }
}

/// Whether the number of encodes at once was set by hand: it is not the
/// default and no test set it. A record that is missing or unreadable says
/// nothing was tuned, so a doubtful number counts as the station's own.
fn encodes_by_hand(cfg: &AppConfig, record: &Record) -> bool {
    cfg.max_concurrent_transcodes != AppConfig::default().max_concurrent_transcodes
        && record.tuned_encodes != Some(cfg.max_concurrent_transcodes)
}

/// An admin changed the number: forget that a test ever set one.
pub fn encodes_set_by_hand(state: &AppState) {
    let Some(p) = &state.speed else { return };
    if p.test.record().tuned_encodes.is_none() {
        return;
    }
    if let Err(e) = p.test.update_record(|r| r.tuned_encodes = None) {
        tracing::warn!("The speed test's record could not be changed: {e:#}");
    }
}

fn in_words(t: &Tuning) -> String {
    format!("{} encode(s) at once", t.max_concurrent_transcodes)
}

/// Why the test cannot start now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum NotNow {
    Unavailable,
    /// The start-up check has not passed (yet), or a tool is being replaced.
    ToolsBusy,
    Refused(Refusal),
}

impl From<NotNow> for ApiError {
    fn from(n: NotNow) -> Self {
        let (code, message) = match n {
            NotNow::Unavailable => ("UNAVAILABLE", "The speed test is not available here."),
            NotNow::ToolsBusy => ("TOOLS_BUSY", "The encoder check has not passed or a tool is being updated. Try again in a few minutes."),
            NotNow::Refused(Refusal::AlreadyRunning) => ("ALREADY_RUNNING", "A speed test is already running."),
            NotNow::Refused(Refusal::Jobs) => ("JOBS_RUNNING", "A job is waiting, downloading or encoding. Run the test when the queue is empty."),
        };
        ApiError::new(StatusCode::CONFLICT, code, message)
    }
}

/// Reserve the test. The pass keeps ffmpeg from being replaced under it.
fn begin(state: &AppState) -> Result<(Ticket, GatePass), NotNow> {
    let p = state.speed.as_ref().ok_or(NotNow::Unavailable)?;
    let encoder = state.health.get(omni_core::health::checks::ENCODER);
    if encoder.is_some_and(|c| c.state != omni_core::health::Health::Ok) {
        return Err(NotNow::ToolsBusy);
    }
    let pass = state.update_gate.try_enter().ok_or(NotNow::ToolsBusy)?;
    let repo = state.repo.clone();
    // A queue that cannot be read counts as one with jobs in it.
    let jobs = move || {
        repo.queue_watch(Utc::now()).map_or(true, |q| q.waiting + q.running > 0)
            || repo.benchmark_running_count().map_or(true, |n| n > 0)
    };
    let ticket = p.test.begin(Arc::new(jobs)).map_err(NotNow::Refused)?;
    Ok((ticket, pass))
}

/// Run a reserved test and use its result.
async fn run(state: AppState, (ticket, _pass): (Ticket, GatePass)) -> Result<(), Ended> {
    let settings = state.performance.get();
    let result = state.clone();
    ticket.run(settings, move |report| async move { use_result(&result, report).await }).await
}

/// Keep the report, and set what it recommends when the station lets the test
/// do that and nobody changed the settings meanwhile.
async fn use_result(state: &AppState, report: SpeedReport) {
    let Some(p) = &state.speed else { return };
    let mut cfg = state.config.write().await;
    let was = tuning_of(&cfg);
    let by_hand = encodes_by_hand(&cfg, &p.test.record());
    let mut applied = None;
    if cfg.performance.auto_tune && cfg.performance.cpu_percent_used() == report.settings.cpu_percent_used() && was == report.was {
        let mut to = report.recommended;
        if by_hand {
            to.max_concurrent_transcodes = was.max_concurrent_transcodes;
        }
        match set_tuning(state, &mut cfg, to) {
            Ok(()) => applied = Some(Applied { at: Utc::now(), from: was, to }),
            Err(e) => tracing::warn!("The speed test's result was not applied; the settings stay: {e:#}"),
        }
        if applied.is_some() && to != was {
            audit(state, &format!("Performance tuned: {}, from {}", in_words(&to), in_words(&was)));
        }
    }
    drop(cfg);
    let kept = p.test.update_record(|r| {
        if let Some(applied) = applied {
            r.tuned_for = Some(report.hardware.clone());
            if !by_hand {
                r.tuned_encodes = Some(applied.to.max_concurrent_transcodes);
            }
            r.applied = Some(applied);
        }
        r.last = Some(report);
    });
    if let Err(e) = kept {
        tracing::warn!("The speed test's result was not kept: {e:#}");
    }
}

/// Save `to` through the operation form's checks and use it at once. Nobody is
/// at the panel, so config.json must be the file this daemon read or wrote
/// last; one edited since, or one that does not parse, stays as it is and
/// nothing changes. Only the tuned key is written, into the file's own
/// settings: what the daemon holds besides (an environment override) is not.
fn set_tuning(state: &AppState, cfg: &mut AppConfig, to: Tuning) -> anyhow::Result<()> {
    if tuning_of(cfg) == to {
        return Ok(());
    }
    let mut known = state.config_file_seen.lock().unwrap_or_else(|p| p.into_inner());
    let text = std::fs::read(&state.config_path).context("config.json could not be read")?;
    anyhow::ensure!(
        text == *known || text == serde_json::to_vec_pretty(&*cfg)?,
        "config.json was changed on the disk since this program read it"
    );
    // As strict as the start-up read: a file in an old Greek encoding, which the daemon
    // refused, must not come back with its letters replaced.
    let text = std::str::from_utf8(&text).context("config.json is not UTF-8")?;
    let on_disk = omni_core::config_v2::parse(text, &state.config_path)?;
    let next_on_disk = tuned(&on_disk, to)?;
    let next = tuned(cfg, to)?;
    next_on_disk.save_to_file(&state.config_path)?;
    *known = std::fs::read(&state.config_path).unwrap_or_default();
    drop(known);
    resize_encoders(state, &next);
    *cfg = next;
    Ok(())
}

/// `cfg` with the tuned number. The form takes a change as an admin's
/// own choice; this one is not, so `auto_tune` stays.
fn tuned(cfg: &AppConfig, to: Tuning) -> anyhow::Result<AppConfig> {
    let encodes = (to.max_concurrent_transcodes != at_once(cfg)).then_some(to.max_concurrent_transcodes);
    let mut next = apply(cfg, &OperationPayload::tuning(encodes)).map_err(|e| anyhow::anyhow!(e.message))?;
    next.performance.auto_tune = cfg.performance.auto_tune;
    Ok(next)
}

fn audit(state: &AppState, text: &str) {
    tracing::info!("{text}");
    let _ = state.repo.log_audit("WARN", "ADMIN", text);
}

/// The scheduled task: once per hardware, at night, on an empty queue. A night
/// with jobs is not counted; a test that started is, before it starts, so one
/// that takes the PC down is not repeated for ever.
pub async fn nightly(state: &AppState, now: DateTime<Local>) -> TaskOutcome {
    let Some(p) = &state.speed else { return TaskOutcome::Skipped };
    let settings = state.performance.get();
    if !settings.auto_tune || !NIGHT_HOURS.contains(&now.hour()) {
        return TaskOutcome::Skipped;
    }
    let hardware = p.test.hardware(&settings).await;
    let record = p.test.record();
    if record.tuned_for.as_deref() == Some(hardware.as_str()) {
        return TaskOutcome::Ok;
    }
    let tries = if record.tries_for.as_deref() == Some(hardware.as_str()) { record.tries } else { 0 };
    if tries >= MAX_TRIES {
        tracing::info!("The speed test was tried on {MAX_TRIES} nights; it waits for the button in Admin");
        return TaskOutcome::Skipped;
    }
    let reserved = match begin(state) {
        Ok(r) => r,
        Err(why) => {
            tracing::info!("The speed test does not run tonight ({why:?})");
            return TaskOutcome::Skipped;
        }
    };
    let counted = p.test.update_record(|r| {
        r.tries_for = Some(hardware);
        r.tries = tries + 1;
    });
    if let Err(e) = counted {
        tracing::warn!("The speed test does not run: its record cannot be written: {e:#}");
        return TaskOutcome::Failed;
    }
    match run(state.clone(), reserved).await {
        Ok(()) => TaskOutcome::Ok,
        Err(Ended::Failed(_)) => TaskOutcome::Failed,
        Err(_) => TaskOutcome::Skipped,
    }
}

/// For the life of the daemon: say once each time GPU decoding switched itself
/// off. It stays off until the next save in the card or the next start;
/// config.json keeps what the admin chose.
pub async fn watch_gpu(state: AppState) {
    loop {
        state.performance.gpu_gave_up().await;
        audit(&state, "GPU decoding is off until the next start or save of the performance card: 3 encodes in a row failed with it and worked without it");
    }
}

pub async fn api_admin_performance_test(RequireAdmin(_): RequireAdmin, State(state): State<AppState>) -> JsonResult {
    let mut doc = {
        let cfg = state.config.read().await;
        let by_hand = state.speed.as_ref().is_some_and(|p| encodes_by_hand(&cfg, &p.test.record()));
        serde_json::json!({ "available": state.speed.is_some(), "auto_tune": cfg.performance.auto_tune, "current": tuning_of(&cfg), "encodes_by_hand": by_hand, "gpu_off_by_itself": state.performance.gpu_off_by_itself() })
    };
    if let Some(p) = &state.speed {
        let record = p.test.record();
        doc["progress"] = serde_json::json!(p.test.progress());
        doc["last"] = serde_json::json!(record.last);
        doc["applied"] = serde_json::json!(record.applied);
    }
    Ok(Json(doc))
}

/// Starts the test and answers at once; the panel asks for its progress.
pub async fn api_admin_start_performance_test(RequireAdmin(admin): RequireAdmin, State(state): State<AppState>) -> JsonResult {
    let reserved = begin(&state)?;
    let _ = state.repo.log_audit("INFO", "ADMIN", &format!("Speed test started by {}", admin.email));
    tokio::spawn(run(state, reserved));
    Ok(Json(serde_json::json!({ "status": "started" })))
}

pub async fn api_admin_cancel_performance_test(RequireAdmin(_): RequireAdmin, State(state): State<AppState>) -> JsonResult {
    let running = state.speed.as_ref().is_some_and(|p| p.test.cancel());
    Ok(Json(serde_json::json!({ "status": if running { "cancelling" } else { "not_running" } })))
}
