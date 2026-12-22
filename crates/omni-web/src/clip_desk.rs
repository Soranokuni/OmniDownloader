//! The desk's choice for a long video (P23.3): the whole or a piece of it, and
//! the source to watch while choosing. The files served are found from the
//! job's row, never from the request.

use std::path::{Path, PathBuf};

use axum::extract::{Path as AxumPath, Request, State};
use axum::http::{header, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use omni_broadcast::probe::MAX_SOURCE_SECONDS;
use omni_broadcast::source_preview::{self, SourcePreviews};
use omni_core::clip::{self, ClipDecision, Cut, CutError};
use omni_core::models::{Job, JobStatus};
use omni_core::repository::{DeskExtras, RunAgain};
use omni_core::slug;
use serde::Deserialize;
use serde_json::{json, Value};

use crate::auth::{internal_error, ApiError, RequireMcr};
use crate::routes::{can_choose_piece, extras_for, job_as_the_desk_reads_it, link_has_a_twin, refuse_while_stopping};
use crate::state::AppState;

type JsonResult = Result<Json<Value>, ApiError>;

const MAX_LEN_MS: i64 = (MAX_SOURCE_SECONDS * 1000.0) as i64;

fn job_of(state: &AppState, id: i64) -> Result<Job, ApiError> {
    state.repo.get_job(id).map_err(internal_error("Could not read the job."))?.ok_or_else(ApiError::not_found)
}

fn not_waiting() -> ApiError {
    ApiError::new(
        StatusCode::CONFLICT,
        "NOT_WAITING_FOR_CLIP",
        "Αυτό το βίντεο δεν περιμένει πια επιλογή: κάποιος άλλος αποφάσισε ήδη ή η εργασία άλλαξε. Ανανεώστε τη λίστα.",
    )
}

fn whole_allowed(job: &Job) -> bool {
    job.source_secs.is_none_or(|d| d <= MAX_SOURCE_SECONDS)
}

#[derive(Deserialize)]
pub struct ClipPayload {
    in_ms: Option<i64>,
    out_ms: Option<i64>,
    #[serde(default)]
    whole: bool,
}

fn decision(p: &ClipPayload, job: &Job) -> Result<ClipDecision, ApiError> {
    let bad = |m: &str| Err(ApiError::bad_request(m));
    let (in_ms, out_ms) = match (p.whole, p.in_ms, p.out_ms) {
        (true, None, None) if whole_allowed(job) => return Ok(ClipDecision::Whole),
        (true, None, None) => return bad("Το βίντεο είναι πάνω από 3 ώρες: διαλέξτε ένα κομμάτι του."),
        (true, _, _) => return bad("Διαλέξτε ή ολόκληρο το βίντεο ή ένα κομμάτι, όχι και τα δύο."),
        (false, Some(a), Some(b)) => (a, b),
        _ => return bad("Δώστε την αρχή και το τέλος του κομματιού."),
    };
    let cut = Cut::new(in_ms, out_ms, MAX_LEN_MS).and_then(|c| job.source_secs.map_or(Ok(c), |d| c.within(d)));
    match cut {
        Ok(c) => Ok(ClipDecision::Piece(c)),
        Err(CutError::NegativeIn) => bad("Η αρχή του κομματιού είναι πριν από την αρχή του βίντεο."),
        Err(CutError::OutNotAfterIn) => bad("Το τέλος του κομματιού πρέπει να είναι μετά την αρχή του."),
        Err(CutError::TooShort) => bad("Το κομμάτι πρέπει να είναι τουλάχιστον 1 δευτερόλεπτο."),
        Err(CutError::TooLong { .. }) => bad("Το κομμάτι δεν μπορεί να είναι πάνω από 3 ώρες."),
        Err(CutError::PastTheEnd { .. }) => bad("Το κομμάτι τελειώνει μετά το τέλος του βίντεο."),
    }
}

/// `POST /api/jobs/:id/clip`: the whole video or a piece of it. The job goes
/// back to the queue; the second of two people deciding gets 409.
pub async fn api_clip_job(
    RequireMcr(principal): RequireMcr,
    AxumPath(job_id): AxumPath<i64>,
    State(state): State<AppState>,
    Json(payload): Json<ClipPayload>,
) -> JsonResult {
    let job = job_of(&state, job_id)?;
    if !extras_for(&state, &[&job]).can_choose_piece.contains(&job.id) {
        return Err(not_waiting());
    }
    refuse_while_stopping(&state, job_id)?;
    let decision = decision(&payload, &job)?;
    // The repository checks again under its lock and writes the audit line.
    match state.repo.decide_clip_outcome(job_id, decision, &principal.audit_label()).map_err(internal_error("Could not save the choice."))? {
        RunAgain::Queued => {}
        RunAgain::NotAllowed => return Err(not_waiting()),
        RunAgain::Twin(twin) => return Err(link_has_a_twin(twin)),
    }
    if let Some(p) = &state.previews {
        p.cancel(job_id);
    }
    state.broadcast_job_event("job_updated", job_id);
    let job = job_of(&state, job_id)?;
    Ok(Json(json!({ "status": "ok", "job": job_as_the_desk_reads_it(&state, &job).await })))
}

/// What the desk's cards say of a job's source, for every list that shows jobs
/// (P23.3, P23.4). From the row and the page's `extras`: no disk is read, so a
/// file that is gone early is told by the window, not here.
pub(crate) fn describe(state: &AppState, extras: &DeskExtras, job: &Job, v: &mut Value) {
    v["can_choose_piece"] = can_choose_piece(state, extras, job).into();
    v["has_source"] = has_source(state, extras, job).into();
    v["link_title"] = link_title(job).into();
}

/// Whether there is a source to watch, by the rules that keep one.
fn has_source(state: &AppState, extras: &DeskExtras, job: &Job) -> bool {
    let waits = job.clip_state.as_deref() == Some(clip::WAIT);
    let recent = !job.status.is_terminal() || job.updated_at.is_some_and(|at| (chrono::Utc::now() - at).to_std().unwrap_or_default() < clip::KEEP_SOURCE);
    // Kept while the desk chooses (it goes with the delivery), or a mail's attachment.
    let kept = (job.clip_source.is_some() && job.status != JobStatus::Completed) || job.source_path.is_some();
    if kept && recent {
        return true;
    }
    // The archive's file is of an earlier run, never of the video that waits.
    let Some(archived) = extras.archived.get(&job.id).filter(|_| !waits) else { return false };
    let Some(archive) = state.delivery.as_ref().and_then(|d| d.paths.current().archive) else { return false };
    let oldest = chrono::Local::now().date_naive() - chrono::Duration::days(archive.retention_days);
    archive_day(Path::new(archived)).is_none_or(|day| day >= oldest)
}

/// The day an archived file is kept under: `…/YYYY/MM/DD/{file}`.
fn archive_day(file: &Path) -> Option<chrono::NaiveDate> {
    let mut up = file.parent()?.components().rev().map(|c| c.as_os_str().to_str().and_then(|s| s.parse::<u32>().ok()));
    let (day, month, year) = (up.next()??, up.next()??, up.next()??);
    chrono::NaiveDate::from_ymd_opt(i32::try_from(year).ok()?, month, day)
}

/// The link's own title (P23.2) for the line under the video's name; `None`
/// when the name already says it (every word of it longer than three letters).
fn link_title(job: &Job) -> Option<&str> {
    let title = job.source_title.as_deref().map(str::trim).filter(|t| !t.is_empty())?;
    let (said, name) = (slug::part(title), slug::part(&job.slug));
    let mut words = said.split('_').filter(|w| w.len() > 3).peekable();
    let known = if words.peek().is_some() { words.all(|w| name.split('_').any(|n| n == w)) } else { !said.is_empty() && name.contains(&said) };
    (!known).then_some(title)
}

/// A job's source on disk and the folder its preview is made in.
struct Source {
    file: PathBuf,
    out: PathBuf,
}

/// The file kept while the job waits, else an attachment's own, else the one
/// in the archive; each only inside its own folder. Blocking (the archive can
/// be a share).
fn source_of(state: &AppState, job: &Job) -> Option<Source> {
    let temp = state.temp_dir.as_deref()?;
    let out = temp.join(clip::PREVIEW_SRC_DIR).join(job.id.to_string());
    if let Some(file) = clip::kept_source(temp, job) {
        return Some(Source { file, out: clip::clip_dir(temp, job.id).join(clip::PREVIEW_SUBDIR) });
    }
    let inside = |root: &Path, file: String| {
        let file = PathBuf::from(file);
        omni_core::archive::file_inside(root, &file).ok().map(|_| file)
    };
    if let Some(file) = job.source_path.clone().and_then(|f| inside(&temp.join("attachments"), f)) {
        return Some(Source { file, out });
    }
    // The archive's file is of an earlier run, never of the video that waits.
    if job.clip_state.as_deref() == Some(clip::WAIT) {
        return None;
    }
    let archived = state.repo.archived_source(job.id).ok().flatten()?;
    let root = state.delivery.as_ref()?.paths.current().archive?.root;
    inside(&root, archived).map(|file| Source { file, out })
}

/// Look at the job's source off the async threads.
async fn with_source<T: Send + 'static>(
    state: &AppState,
    job: &Job,
    f: impl FnOnce(&SourcePreviews, &Source) -> T + Send + 'static,
) -> Option<T> {
    let (state, job) = (state.clone(), job.clone());
    let at = tokio::runtime::Handle::current();
    tokio::task::spawn_blocking(move || {
        let source = source_of(&state, &job)?;
        // `prepare` starts its work on this runtime.
        let _in = at.enter();
        let found = f(state.previews.as_ref()?, &source);
        clip::note_used(&source.out);
        Some(found)
    })
    .await
    .ok()
    .flatten()
}

fn hints(state: &AppState, job: &Job, duration: Option<f64>) -> Vec<omni_email::timecodes::Hint> {
    let Some(duration) = duration else { return Vec::new() };
    let mail = job.email_message_id.as_deref().and_then(|k| state.repo.get_processed_mail(k).ok().flatten());
    let text = mail.and_then(|m| m.body_text).unwrap_or_default();
    omni_email::timecodes::inside(omni_email::timecodes::find(&text, &job.url), duration)
}

fn source_json(state: &AppState, job: &Job, s: Option<source_preview::Status>) -> Value {
    let duration = s.as_ref().and_then(|s| s.duration_secs).or(job.source_secs);
    json!({
        "state": s.as_ref().map_or(json!("absent"), |s| json!(s.state)),
        "duration_secs": duration,
        "play": s.as_ref().and_then(|s| s.play),
        "percent": s.as_ref().map_or(0, |s| s.percent),
        "strip": s.as_ref().is_some_and(|s| s.strip),
        "busy": s.as_ref().is_some_and(|s| s.busy),
        "error": s.and_then(|s| s.error).map(|e| e.as_str()),
        "clip": {
            "state": job.clip_state,
            "in_ms": job.clip_in_ms,
            "out_ms": job.clip_out_ms,
            "whole_allowed": whole_allowed(job),
            "can_choose_piece": can_choose_piece(state, &extras_for(state, &[job]), job),
            "max_len_ms": MAX_LEN_MS,
        },
        "hints": hints(state, job, duration),
    })
}

/// `GET /api/jobs/:id/source`: whether the source can be watched, and the choice so far.
pub async fn api_source(RequireMcr(_): RequireMcr, AxumPath(id): AxumPath<i64>, State(state): State<AppState>) -> JsonResult {
    let job = job_of(&state, id)?;
    let s = with_source(&state, &job, move |p, s| p.status(id, &s.file, &s.out)).await;
    Ok(Json(source_json(&state, &job, s)))
}

#[derive(Deserialize)]
pub struct PreparePayload {
    /// The browser could not play what it got.
    #[serde(default)]
    proxy: bool,
}

/// `POST /api/jobs/:id/source/prepare`: start what is missing; asked twice, it starts once.
pub async fn api_source_prepare(
    RequireMcr(_): RequireMcr,
    AxumPath(id): AxumPath<i64>,
    State(state): State<AppState>,
    Json(payload): Json<PreparePayload>,
) -> JsonResult {
    let job = job_of(&state, id)?;
    let secs = job.source_secs;
    let s = with_source(&state, &job, move |p, s| p.prepare(id, &s.file, &s.out, secs, payload.proxy)).await;
    Ok(Json(source_json(&state, &job, s)))
}

async fn serve(file: Option<(PathBuf, &'static str)>, req: Request) -> Response {
    let Some((path, mime)) = file else { return StatusCode::NOT_FOUND.into_response() };
    match tower::Service::call(&mut tower_http::services::ServeFile::new(path), req).await {
        Ok(res) => {
            let mut res = res.map(axum::body::Body::new);
            res.headers_mut().insert(header::CONTENT_TYPE, HeaderValue::from_static(mime));
            res.headers_mut().insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
            res
        }
        Err(never) => match never {},
    }
}

/// `GET /api/jobs/:id/source/video`, with Range, so the desk can seek.
pub async fn api_source_video(RequireMcr(_): RequireMcr, AxumPath(id): AxumPath<i64>, State(state): State<AppState>, req: Request) -> Response {
    let Ok(job) = job_of(&state, id) else { return StatusCode::NOT_FOUND.into_response() };
    serve(with_source(&state, &job, move |p, s| p.video(id, &s.file, &s.out)).await.flatten(), req).await
}

/// `GET /api/jobs/:id/source/strip`: the row of frames.
pub async fn api_source_strip(RequireMcr(_): RequireMcr, AxumPath(id): AxumPath<i64>, State(state): State<AppState>, req: Request) -> Response {
    let Ok(job) = job_of(&state, id) else { return StatusCode::NOT_FOUND.into_response() };
    let strip = with_source(&state, &job, move |p, s| {
        p.status(id, &s.file, &s.out).strip.then(|| (s.out.join(source_preview::STRIP_FILE), "image/jpeg"))
    });
    serve(strip.await.flatten(), req).await
}
