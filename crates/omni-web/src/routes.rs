use axum::extract::{Path as AxumPath, Query, Request, State};
use axum::http::header::SET_COOKIE;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{sse::Event, IntoResponse, Redirect, Response, Sse};
use axum::Json;
use chrono::Duration as ChronoDuration;
use futures::stream::Stream;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::convert::Infallible;
use std::net::IpAddr;
use std::time::Duration;
use tokio_stream::wrappers::BroadcastStream;
use tokio_stream::StreamExt;

use omni_core::auth::generate_session_token;
use omni_core::dependencies::DependencyManager;
use omni_core::models::{JobStatus, User, UserRole};
use omni_core::repository::{DeskExtras, RunAgain, DEFAULT_ADMIN_LOGIN, DEFAULT_ADMIN_PASSWORD};

use crate::assets::EmbeddedFile;
use crate::auth::{
    build_logout_cookie, build_session_cookie, client_ip, extract_session_token,
    internal_error, LimiterIp, resolve_principal, ApiError, MaybePrincipal, Principal,
    RequireAdmin, RequireAdminAllowDefault, RequireMcr, RequireUser, RequireUserAllowDefault,
};
use crate::ingest_copy;
use crate::mail_advice;
use crate::ratelimit::Decision;
use crate::state::AppState;

type ApiResult<T> = Result<T, ApiError>;
type JsonResult = ApiResult<Json<serde_json::Value>>;

// ==========================================
// Web Page Views
// ==========================================
//
// Pages redirect to /login rather than returning 401, because the visitor is a
// human with a browser. The APIs behind them return the status code; the two
// must not be confused, or the panel shows a JSON blob where a login form
// belongs.

/// A page asked for while the database does not answer (P17.23): a reload
/// during a long compaction must not look like a sign-out.
fn unavailable_page() -> Response {
    (
        StatusCode::SERVICE_UNAVAILABLE,
        [
            (axum::http::header::CONTENT_TYPE, "text/plain; charset=utf-8"),
            (axum::http::header::RETRY_AFTER, "10"),
        ],
        "Η βάση δεδομένων δεν απαντά αυτή τη στιγμή. Ανανεώστε τη σελίδα σε λίγο· η σύνδεσή σας δεν έληξε.",
    )
        .into_response()
}

pub async fn handle_root(State(state): State<AppState>, req: Request) -> Response {
    let (parts, _) = req.into_parts();
    let principal = match resolve_principal(&parts, &state).await {
        Ok(p) => p,
        Err(_) => return unavailable_page(),
    };
    match principal {
        Some(Principal::User(u)) => match u.role {
            UserRole::Admin => Redirect::temporary("/admin").into_response(),
            UserRole::OpenMcr => Redirect::temporary("/mcr").into_response(),
            UserRole::User => Redirect::temporary("/user").into_response(),
        },
        Some(Principal::OpenMcr(_)) => Redirect::temporary("/mcr").into_response(),
        None => Redirect::temporary("/login").into_response(),
    }
}

pub async fn view_login() -> impl IntoResponse {
    EmbeddedFile("login.html")
}

pub async fn view_user(principal: Result<RequireUser, ApiError>) -> Response {
    match principal {
        Ok(_) => EmbeddedFile("user.html").into_response(),
        Err(e) if e.status == StatusCode::SERVICE_UNAVAILABLE => unavailable_page(),
        Err(_) => Redirect::temporary("/login").into_response(),
    }
}

pub async fn view_mcr(
    State(state): State<AppState>,
    principal: Result<MaybePrincipal, ApiError>,
) -> Response {
    desk_page(&state, principal, "mcr.html")
}

/// The wall board (P12.13): a read-only page in large type for a control-room
/// monitor. The same access rule as the desk, since it shows the same work.
pub async fn view_board(
    State(state): State<AppState>,
    principal: Result<MaybePrincipal, ApiError>,
) -> Response {
    desk_page(&state, principal, "board.html")
}

fn desk_page(
    state: &AppState,
    principal: Result<MaybePrincipal, ApiError>,
    page: &'static str,
) -> Response {
    let principal = match principal {
        Ok(p) => p.0,
        Err(_) => return unavailable_page(),
    };
    match principal {
        // The first-run account has only the change-password card, on /admin.
        Some(Principal::User(u)) if state.default_admin_locks(&u) => Redirect::temporary("/admin").into_response(),
        Some(p) if p.is_mcr() => EmbeddedFile(page).into_response(),
        _ => Redirect::temporary("/login").into_response(),
    }
}

pub async fn view_admin(principal: Result<RequireAdminAllowDefault, ApiError>) -> Response {
    match principal {
        Ok(_) => EmbeddedFile("admin.html").into_response(),
        Err(e) if e.status == StatusCode::SERVICE_UNAVAILABLE => unavailable_page(),
        Err(_) => Redirect::temporary("/login").into_response(),
    }
}

// ==========================================
// Authentication API
// ==========================================

#[derive(Deserialize)]
pub struct LoginPayload {
    email: String,
    password: String,
}

#[derive(Serialize)]
pub struct LoginResponse {
    status: String,
    role: String,
    user: User,
    /// True for the first-run account while its default password is live: the
    /// login page then sends it to the change-password card (P2.14).
    password_change_required: bool,
}

pub async fn api_login(State(state): State<AppState>, req: Request) -> Response {
    let (parts, body) = req.into_parts();
    let bytes = match axum::body::to_bytes(body, 64 * 1024).await {
        Ok(b) => b,
        Err(_) => return ApiError::bad_request("Malformed request body.").into_response(),
    };
    let payload: LoginPayload = match serde_json::from_slice(&bytes) {
        Ok(p) => p,
        Err(_) => return ApiError::bad_request("Malformed request body.").into_response(),
    };

    let (trusted, trust_header) = {
        let cfg = state.config.read().await;
        (
            cfg.security.trusted_proxy_networks(),
            cfg.security.trust_proxy_header,
        )
    };
    let ip = client_ip(&parts, &trusted, trust_header);
    // The per-IP lockout bucket still needs a key when the forwarded address is
    // unresolved (`ip` is then `None`): the socket peer. Policy checks keep `ip`.
    let limiter_ip = ip.or_else(|| crate::auth::peer_ip(&parts));
    let ip_str = limiter_ip.map(|i| i.to_string());
    let user_agent = parts
        .headers
        .get(axum::http::header::USER_AGENT)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);

    // Rate limit first, so a locked-out caller never reaches the password
    // comparison and cannot use its timing as an oracle.
    // The attempt is counted here, under the limiter's lock (P2.18): dropping
    // `reservation` on any refusal below leaves it counted as a failure, and only
    // a successful sign-in takes that back.
    let reservation = match state.login_limiter.reserve(limiter_ip, &payload.email) {
        Ok(r) => r,
        Err(Decision::Allow) => return ApiError::internal("Login is unavailable.").into_response(),
        Err(Decision::Deny { retry_after, scope }) => {
            // One audit row and one warning per lockout, not one per denied request.
            if state
                .login_limiter
                .first_denial(limiter_ip, &payload.email, retry_after, scope)
            {
                let _ = state.repo.record_login_attempt(
                    Some(&payload.email),
                    ip_str.as_deref(),
                    false,
                    Some("rate_limited"),
                );
                tracing::warn!(
                    ip = ip_str.as_deref().unwrap_or("unknown"),
                    "Login rate limit hit"
                );
            }
            return rate_limited_response(retry_after);
        }
    };

    let lookup = state.repo.get_user_by_email(&payload.email);
    let user = match lookup {
        Ok(Some(u)) => u,
        Ok(None) => {
            // Same response and same wording as a wrong password: the login
            // form must not tell an anonymous caller which addresses exist.
            // The dummy verification gives it the same cost, too. (An inactive
            // account is not returned by the lookup, so it lands here as well.)
            state.verify_dummy().await;
            let _ = state.repo.record_login_attempt(
                Some(&payload.email),
                ip_str.as_deref(),
                false,
                Some("unknown_account"),
            );
            return invalid_credentials();
        }
        Err(e) => {
            tracing::error!(error = ?e, "Login lookup failed");
            return ApiError::internal("Η σύνδεση δεν είναι διαθέσιμη αυτή τη στιγμή.").into_response();
        }
    };

    if !state
        .verify_and_upgrade(user.id, payload.password.clone(), user.password_hash.clone())
        .await
    {
        let _ = state.repo.record_login_attempt(
            Some(&payload.email),
            ip_str.as_deref(),
            false,
            Some("bad_password"),
        );
        tracing::warn!(
            email = %payload.email,
            ip = ip_str.as_deref().unwrap_or("unknown"),
            "Failed login"
        );
        return invalid_credentials();
    }
    // The first-run password only works on the server itself (P2.14). Refused
    // exactly like a wrong password, so the remote caller learns nothing.
    let default_account = user.email.eq_ignore_ascii_case(DEFAULT_ADMIN_LOGIN);
    let default_login = default_account && payload.password == DEFAULT_ADMIN_PASSWORD;
    if default_account {
        // The password was just verified: that is the freshest answer to "does the
        // default password still work", so it corrects a flag another process
        // (the CLI) or a racing refresh left stale, at no extra Argon2 check.
        state.default_admin_live.store(default_login, std::sync::atomic::Ordering::Relaxed);
    }
    if default_login && !matches!(ip, Some(i) if i.is_loopback()) {
        let _ = state.repo.record_login_attempt(
            Some(&payload.email),
            ip_str.as_deref(),
            false,
            Some("default_admin_remote"),
        );
        let _ = state.repo.log_audit(
            "WARN",
            "AUTH",
            &format!(
                "Sign-in refused: the first-run account works only on the server itself (from {})",
                ip_str.as_deref().unwrap_or("unknown")
            ),
        );
        return invalid_credentials();
    }

    let lifetime = session_lifetime(&state, user.role).await;
    let token = generate_session_token();
    if let Err(e) = state.repo.create_session_with_meta(
        user.id,
        &token,
        lifetime,
        ip_str.as_deref(),
        user_agent.as_deref(),
    ) {
        tracing::error!(error = ?e, "Failed creating session");
        return ApiError::internal("Sign-in is temporarily unavailable.").into_response();
    }

    reservation.succeeded();
    let _ = state
        .repo
        .record_login_attempt(Some(&payload.email), ip_str.as_deref(), true, None);
    let _ = state.repo.log_audit(
        "INFO",
        "AUTH",
        &format!(
            "Signed in: {} from {}",
            user.email,
            ip_str.as_deref().unwrap_or("unknown")
        ),
    );

    let cookie = build_session_cookie(&token, lifetime.num_seconds(), state.tls_enabled);
    let role = user.role.as_str().to_string();
    let password_change_required = state.default_admin_locks(&user);
    let mut response = Json(LoginResponse {
        status: "ok".into(),
        role,
        user,
        password_change_required,
    })
    .into_response();
    response.headers_mut().insert(SET_COOKIE, cookie);
    response
}

/// The 429 answer, with the `Retry-After` the limiter computed.
fn rate_limited_response(retry_after: std::time::Duration) -> Response {
    let mut response = ApiError::new(
        StatusCode::TOO_MANY_REQUESTS,
        "RATE_LIMITED",
        "Πάρα πολλές αποτυχημένες προσπάθειες σύνδεσης. Δοκιμάστε ξανά σε λίγο.",
    )
    .into_response();
    response.headers_mut().insert(
        axum::http::header::RETRY_AFTER,
        axum::http::HeaderValue::from_str(&retry_after.as_secs().max(1).to_string())
            .unwrap_or_else(|_| axum::http::HeaderValue::from_static("60")),
    );
    response
}

fn invalid_credentials() -> Response {
    ApiError::new(
        StatusCode::UNAUTHORIZED,
        "INVALID_CREDENTIALS",
        "Λάθος email ή κωδικός.",
    )
    .into_response()
}

/// Absolute session lifetime for a role (plan P2.2).
async fn session_lifetime(state: &AppState, role: UserRole) -> ChronoDuration {
    let cfg = state.config.read().await;
    match role {
        UserRole::Admin => ChronoDuration::hours(cfg.security.session_hours_admin.max(1)),
        UserRole::OpenMcr => ChronoDuration::days(cfg.security.session_days_mcr.max(1)),
        UserRole::User => ChronoDuration::hours(cfg.security.session_hours_user.max(1)),
    }
}

pub async fn api_logout(headers: HeaderMap, State(state): State<AppState>) -> Response {
    if let Some(token) = extract_session_token(&headers) {
        let _ = state.repo.delete_session(&token);
    }
    let mut response = Json(serde_json::json!({"status": "logged_out"})).into_response();
    response
        .headers_mut()
        .insert(SET_COOKIE, build_logout_cookie(state.tls_enabled));
    response
}

/// End every session for the caller's account, on every device.
pub async fn api_logout_all(RequireUserAllowDefault(user): RequireUserAllowDefault, State(state): State<AppState>) -> Response {
    let ended = state.repo.delete_sessions_for_user(user.id).unwrap_or(0);
    let _ = state.repo.log_audit(
        "INFO",
        "AUTH",
        &format!("{} ended all sessions ({})", user.email, ended),
    );
    let mut response =
        Json(serde_json::json!({"status": "ok", "sessions_ended": ended})).into_response();
    response
        .headers_mut()
        .insert(SET_COOKIE, build_logout_cookie(state.tls_enabled));
    response
}

#[derive(Serialize)]
pub struct MeResponse {
    #[serde(flatten)]
    user: User,
    password_change_required: bool,
}

pub async fn api_me(
    RequireUserAllowDefault(user): RequireUserAllowDefault,
    State(state): State<AppState>,
) -> Json<MeResponse> {
    let password_change_required = state.default_admin_locks(&user);
    Json(MeResponse { user, password_change_required })
}

#[derive(Deserialize)]
pub struct ChangePasswordPayload {
    current_password: String,
    new_password: String,
}

/// Change one's own password. Requires the current password, so a borrowed
/// unlocked workstation cannot be turned into a permanent account takeover.
pub async fn api_change_password(
    RequireUserAllowDefault(user): RequireUserAllowDefault,
    State(state): State<AppState>,
    LimiterIp(limiter_ip): LimiterIp,
    Json(payload): Json<ChangePasswordPayload>,
) -> Response {
    // Guessing the current password is a brute-force path too (P2.18): the same
    // limiter, keyed on the session's login and the caller's address. The attempt
    // is counted up front; only a correct password gives it back.
    let reservation = match state.login_limiter.reserve(limiter_ip, &user.email) {
        Ok(r) => r,
        Err(Decision::Allow) => return ApiError::internal("Could not change the password.").into_response(),
        Err(Decision::Deny { retry_after, .. }) => return rate_limited_response(retry_after),
    };
    if !state
        .verify_password(payload.current_password.clone(), user.password_hash.clone())
        .await
    {
        return ApiError::new(
            StatusCode::FORBIDDEN,
            "INVALID_CREDENTIALS",
            "Current password is incorrect.",
        )
        .into_response();
    }
    reservation.succeeded();
    if let Err(e) = validate_password(&payload.new_password) {
        return ApiError::bad_request(e).into_response();
    }
    // This also ends every session for the account, including this one, so the
    // panel sends the operator back to the login screen afterwards.
    let (user_id, new_password) = (user.id, payload.new_password.clone());
    match state
        .argon(move |s| {
            // The audit row and the default-admin flag go in the same job as the
            // change, so a client that disconnects cannot split them (P2.18).
            let r = s.repo.update_user_password(user_id, &new_password);
            if r.is_ok() {
                s.refresh_default_admin();
            }
            r
        })
        .await
    {
        Ok(()) => {
            let mut response =
                Json(serde_json::json!({"status": "ok", "reauth_required": true})).into_response();
            response
                .headers_mut()
                .insert(SET_COOKIE, build_logout_cookie(state.tls_enabled));
            response
        }
        Err(e) => {
            tracing::error!(error = ?e, "Password change failed");
            ApiError::internal("Could not change the password.").into_response()
        }
    }
}

/// Minimum password policy: one rule for the panels and the CLI.
pub use omni_core::auth::validate_password;

// ==========================================
// Jobs API
// ==========================================

#[derive(Deserialize)]
pub struct JobsQuery {
    journalist: Option<String>,
    /// `live`, `review`, `approval`, `completed` or `late`: one page of an MCR
    /// desk list (plan P7.1). Required: without it, 400 (P17.34c).
    view: Option<omni_core::models::JobsView>,
    page: Option<i64>,
    per_page: Option<i64>,
    q: Option<String>,
    group: Option<String>,
    /// `1`: the review view also lists the jobs MCR hid (plan P7.21).
    hidden: Option<u8>,
    /// `0`: leave the tab badge counts out (P17.31). Default: included.
    counts: Option<u8>,
}

/// The late limits from the live config, read once per request (P11.3b).
async fn late_after(state: &AppState) -> omni_core::models::LateAfter {
    let cfg = state.config.read().await;
    omni_core::models::LateAfter::new(cfg.retry.late_after_mins, cfg.retry.late_after_urgent_mins)
}

/// A job as the MCR desk shows it: the row, plus what its error code means
/// and what to do about it, in the operators' language.
///
/// `late`, `next_try_at` and `wait_reason` (P11.3b) say whether the video is
/// late and what it is waiting for: `delivery` (the watchfolder), `live` (the
/// next check of a stream still live, P11.7), `retry` (a back-off), `running`,
/// `queue`; `null` for a job that is neither waiting nor running.
fn job_for_desk(
    repo: &omni_core::repository::Repository,
    job: &omni_core::models::Job,
    late: omni_core::models::LateAfter,
) -> serde_json::Value {
    let mut v = serde_json::to_value(job).unwrap_or_default();
    let now = chrono::Utc::now();
    let next_try = job.not_before.filter(|t| *t > now);
    v["late"] = serde_json::Value::Bool(job.is_late(now, late));
    v["next_try_at"] = next_try.map(omni_core::timestamps::format).into();
    let reason: Option<&str> = match job.status {
        JobStatus::Pending if job.delivery_wait => Some("delivery"),
        // A stream still live waits for its next check (P11.7).
        JobStatus::Pending if job.waits_for_live_check(now) => Some("live"),
        JobStatus::Pending if next_try.is_some() => Some("retry"),
        JobStatus::Pending => Some("queue"),
        JobStatus::Running => Some("running"),
        _ => None,
    };
    v["wait_reason"] = reason.into();
    // What each video offered from the job's article would be delivered as
    // (P12.11): the same `compose` the queueing uses, by offered index.
    if let Some(offers) = job
        .candidates_json
        .as_deref()
        .and_then(|j| serde_json::from_str::<Vec<omni_broadcast::article::Offered>>(j).ok())
    {
        let names: serde_json::Map<String, serde_json::Value> = offers
            .iter()
            .map(|o| (o.index_str.clone(), omni_core::slug::compose(&o.index_str, &job.journalist, &job.keyword).into()))
            .collect();
        v["offer_slugs"] = names.into();
    }
    // A mail attachment without its file (P25.10). When another job of the mail has it, the
    // card never asks a person to put it into Dalet: it would air twice.
    let no_attachment = job.status == JobStatus::ManualDownload
        && job.source_path.is_none()
        && job.url.starts_with("attachment://")
        && job.url != omni_core::locker::CAPTURE_URL;
    let taken = if no_attachment {
        repo.attachment_taken_by(job.id).unwrap_or_else(|e| {
            tracing::warn!("Job #{}: who has its attachment could not be read: {e:#}", job.id);
            None
        })
    } else {
        None
    };
    if let Some(other) = taken {
        v["hint"] = serde_json::Value::String(omni_broadcast::errors::attachment_taken_hint_el(other));
    } else if let Some(code) = job.error_code.as_deref().and_then(omni_broadcast::errors::ErrorCode::from_code) {
        // A job that stopped retrying must not say a retry is under way (P11.3a); a queued
        // or running one, or a video waiting for the watchfolder, still is. Only the codes
        // whose own hint says so swap it (`uses_exhausted_hint`).
        let stopped = !matches!(job.status, JobStatus::Pending | JobStatus::Running) && !job.delivery_wait;
        let hint = if code.uses_exhausted_hint() && stopped {
            omni_broadcast::errors::stopped_hint_el(code, job.attempts, job.id, &job.url, repo)
        } else {
            // A login wall names the site and says whether its cookies are there (P3.5).
            omni_broadcast::errors::hint_for_job(code, &job.url, repo)
        };
        v["hint"] = serde_json::Value::String(hint);
    } else if no_attachment && job.error_code.is_none() {
        // Tried again by itself, or (no time set) still downloading or parked before
        // such tries existed.
        let hint = match job.not_before {
            Some(_) => {
                let at = next_try.map(|t| t.with_timezone(&chrono::Local).format("%H:%M").to_string());
                omni_broadcast::errors::attachment_retry_hint_el(at.as_deref())
            }
            None => omni_broadcast::errors::ATTACHMENT_HINT_EL.to_string(),
        };
        v["hint"] = serde_json::Value::String(hint);
    }
    v
}

/// No desk page reads these (grep of assets/static/*.js, P17.33); /api/jobs/:id keeps them for support.
const DESK_SERVER_ONLY: &[&str] = &[
    "compliance_json",
    "stage_timings_json",
    "lease_owner",
    "lease_expires_at",
    "source_path",
    "clip_source",
    "ready_path",
    "ready_sha256",
    "url_normalized",
    "email_source",
];

/// Removes [`DESK_SERVER_ONLY`] from a desk list row (P17.33).
fn strip_server_only(v: &mut serde_json::Value) {
    if let Some(map) = v.as_object_mut() {
        for key in DESK_SERVER_ONLY {
            map.remove(*key);
        }
    }
}

/// What the desk needs to approve a held video: the file's SHA-256 (sent
/// back with the approval), its size and its deadline. `null` unless a video
/// is waiting for this job (P10.5). From the page's `extras` (P14.6).
fn held_for_desk(extras: &DeskExtras, job: &omni_core::models::Job) -> serde_json::Value {
    if job.status != JobStatus::AwaitingApproval {
        return serde_json::Value::Null;
    }
    match extras.held.get(&job.id) {
        Some(h) => serde_json::json!({
            "sha256": h.sha256,
            "bytes": h.bytes,
            "duration": h.duration,
            "created_at": h.created_at.map(omni_core::timestamps::format),
            "expires_at": h.expires_at.map(omni_core::timestamps::format),
            // Why it waits (`auto_decision::Why`, P28.2); null: not recorded.
            "why": h.why,
            "preview": std::path::Path::new(&h.path).parent().map(preview_flags),
        }),
        _ => serde_json::Value::Null,
    }
}

/// Which preview files this held video has (P10.6), so the desk knows what to
/// show; the files live next to the held MXF, under fixed names.
fn preview_flags(dir: &std::path::Path) -> serde_json::Value {
    use omni_broadcast::preview::{ARTICLE_FILE, AUDIO_FILE, CONTACT_FILE, FRAME_FILE, VIDEO_FILE};
    let has = |name: &str| dir.join(name).is_file();
    serde_json::json!({
        "video": has(VIDEO_FILE),
        "audio_only": !has(VIDEO_FILE) && has(AUDIO_FILE),
        "contact": has(CONTACT_FILE),
        "article": has(ARTICLE_FILE),
        "frame": has(FRAME_FILE),
    })
}

/// Whether the live config lets MCR ask for the next verified candidate (`repair.mode = hold`).
async fn next_choice_allowed(state: &AppState) -> bool {
    state.config.read().await.repair.mode == omni_core::config::RepairMode::Hold
}

/// How a repaired video was found and why it can be trusted (P10.11b), for the
/// approval card: `null` unless this job's latest held repair attempt exists.
/// From the page's `extras` (P14.6); only «Επόμενη επιλογή»'s count reads more.
fn repair_for_desk(state: &AppState, extras: &DeskExtras, job: &omni_core::models::Job, next_ok: bool) -> serde_json::Value {
    if job.status == JobStatus::Completed {
        return auto_delivered_for_desk(extras, job);
    }
    if job.status != JobStatus::AwaitingApproval {
        return serde_json::Value::Null;
    }
    let Some(attempt) = extras.held_attempts.get(&job.id) else {
        return serde_json::Value::Null;
    };
    let origin = attempt.recipe_id.and_then(|id| extras.origins.get(&id)).map(String::as_str);
    let approvals = extras.approvals_of(attempt.recipe_id, attempt.domain.as_deref());
    // `next_ok`: only `hold` mode lets MCR walk the verified list (P10.13); the handler read the live mode.
    let next_left = if next_ok { state.repo.next_left_of(attempt, chrono::Utc::now()).unwrap_or(0) } else { 0 };
    crate::repair_card::build(attempt, origin, approvals)
        .map(|card| crate::repair_card::with_next_left(card, next_left))
        .unwrap_or(serde_json::Value::Null)
}

/// The Completed card's provenance of a video that was delivered without approval, by an
/// unnamed player MCR has not approved (P28.2) or by a recipe (P10.16a): `null` for every
/// other completed job.
fn auto_delivered_for_desk(extras: &DeskExtras, job: &omni_core::models::Job) -> serde_json::Value {
    // The latest run's delivery; an attempt beside it is an earlier run's.
    if let Some(player) = extras.players.get(&job.id) {
        return crate::repair_card::build_player_delivered(player).unwrap_or(serde_json::Value::Null);
    }
    let Some(attempt) = extras.attempts.get(&job.id) else {
        return serde_json::Value::Null;
    };
    if !matches!(attempt.outcome.as_deref(), Some("auto_delivered" | "auto_delivering")) {
        return serde_json::Value::Null;
    }
    let approvals = extras.approvals_of(attempt.recipe_id, attempt.domain.as_deref());
    crate::repair_card::build_auto_delivered(attempt, approvals).unwrap_or(serde_json::Value::Null)
}

/// [`omni_core::repository::Repository::desk_extras`] for `jobs`; empty on a
/// database error (the cards then show no held or repair details, as before).
pub(crate) fn extras_for(state: &AppState, jobs: &[&omni_core::models::Job]) -> DeskExtras {
    state.repo.desk_extras(jobs).unwrap_or_else(|e| {
        tracing::warn!("The desk's held and repair details could not be read: {e:#}");
        DeskExtras::default()
    })
}

/// The directory a job's preview files are in: the parent of the held row's
/// file, while the video waits or is approved and not yet delivered. Never
/// built from the request.
fn preview_dir(state: &AppState, job_id: i64) -> Option<std::path::PathBuf> {
    let row = state.repo.get_held(job_id).ok()??;
    if !matches!(row.decision.as_deref(), None | Some("approved")) {
        return None;
    }
    let dir = std::path::Path::new(&row.path).parent()?.to_path_buf();
    match &state.temp_dir {
        Some(temp) if dir != omni_core::held::held_dir(temp, job_id) => None,
        _ => Some(dir),
    }
}

/// Serve one fixed preview file with Range support, so the desk can seek.
async fn serve_preview(state: &AppState, job_id: i64, names: &[(&str, &'static str)], req: Request) -> Response {
    let Some(dir) = preview_dir(state, job_id) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    for (name, mime) in names {
        let path = dir.join(name);
        if !path.is_file() {
            continue;
        }
        let mut svc = tower_http::services::ServeFile::new(path);
        return match tower::Service::call(&mut svc, req).await {
            Ok(res) => {
                let mut res = res.map(axum::body::Body::new);
                let h = res.headers_mut();
                h.insert(axum::http::header::CONTENT_TYPE, axum::http::HeaderValue::from_static(mime));
                h.insert(axum::http::header::CACHE_CONTROL, axum::http::HeaderValue::from_static("no-store"));
                res
            }
            Err(never) => match never {},
        };
    }
    StatusCode::NOT_FOUND.into_response()
}

/// `GET /api/jobs/:id/preview/video`: the 540p preview (or the audio-only one).
pub async fn api_preview_video(RequireMcr(_p): RequireMcr, AxumPath(id): AxumPath<i64>, State(state): State<AppState>, req: Request) -> Response {
    use omni_broadcast::preview::{AUDIO_FILE, VIDEO_FILE};
    serve_preview(&state, id, &[(VIDEO_FILE, "video/mp4"), (AUDIO_FILE, "audio/mp4")], req).await
}

/// `GET /api/jobs/:id/preview/contact`: the contact sheet.
pub async fn api_preview_contact(RequireMcr(_p): RequireMcr, AxumPath(id): AxumPath<i64>, State(state): State<AppState>, req: Request) -> Response {
    serve_preview(&state, id, &[(omni_broadcast::preview::CONTACT_FILE, "image/jpeg")], req).await
}

/// `GET /api/jobs/:id/preview/article`: the article's picture, when one was kept.
pub async fn api_preview_article(RequireMcr(_p): RequireMcr, AxumPath(id): AxumPath<i64>, State(state): State<AppState>, req: Request) -> Response {
    serve_preview(&state, id, &[(omni_broadcast::preview::ARTICLE_FILE, "image/jpeg")], req).await
}

/// `GET /api/jobs/:id/preview/frame`: the preview frame closest to the article picture.
pub async fn api_preview_frame(RequireMcr(_p): RequireMcr, AxumPath(id): AxumPath<i64>, State(state): State<AppState>, req: Request) -> Response {
    serve_preview(&state, id, &[(omni_broadcast::preview::FRAME_FILE, "image/jpeg")], req).await
}

pub async fn api_get_jobs(
    RequireMcr(_): RequireMcr,
    Query(query): Query<JobsQuery>,
    State(state): State<AppState>,
) -> JsonResult {
    if let Some(view) = query.view {
        let late = late_after(&state).await;
        let filter = omni_core::models::JobsFilter {
            search: query.q.clone().unwrap_or_default(),
            journalist: query.journalist.clone().unwrap_or_default(),
            group: query.group.clone().unwrap_or_default(),
            include_hidden: query.hidden == Some(1),
            late_after: late,
        };
        // The late strip is one short list: at most the first 50, no pager (P11.3b, P17.31).
        let (page_no, per_page) = if view == omni_core::models::JobsView::Late {
            (1, query.per_page.unwrap_or(50).clamp(5, 50))
        } else {
            (query.page.unwrap_or(1), query.per_page.unwrap_or(20))
        };
        let page = state
            .repo
            .list_jobs_page(view, &filter, page_no, per_page)
            .map_err(internal_error("Could not read the job queue."))?;
        // `counts=0`: a list that does not show the tab badges skips them (P17.31).
        let counts = if query.counts == Some(0) {
            None
        } else {
            Some(state.repo.job_counts(late).map_err(internal_error("Could not count the jobs."))?)
        };
        // Which mail each came from, so the desk can open it (plan P7.11).
        let keys: Vec<String> = page.jobs.iter().filter_map(|j| j.email_message_id.clone()).collect();
        let subjects = state.repo.mail_subjects(&keys).unwrap_or_default();
        // Place in the queue, for waiting jobs on the live view (plan P7.19).
        let positions = if view == omni_core::models::JobsView::Live {
            state.repo.pending_positions().unwrap_or_default()
        } else {
            Default::default()
        };
        let next_ok = next_choice_allowed(&state).await;
        // The held and repair details of the whole page, in a few queries (P14.6).
        let extras = extras_for(&state, &page.jobs.iter().collect::<Vec<_>>());
        let jobs: Vec<serde_json::Value> = page
            .jobs
            .iter()
            .map(|j| {
                let mut v = job_for_desk(&state.repo, j, late);
                strip_server_only(&mut v);
                v["held"] = held_for_desk(&extras, j);
                crate::clip_desk::describe(&state, &extras, j, &mut v);
                v["repair"] = repair_for_desk(&state, &extras, j, next_ok);
                if let Some(pos) = positions.get(&j.id) {
                    v["queue_position"] = serde_json::json!(pos);
                }
                if let Some(subject) = j.email_message_id.as_ref().and_then(|k| subjects.get(k)) {
                    v["mail_subject"] = serde_json::Value::String(subject.clone());
                }
                v
            })
            .collect();
        let mut body = serde_json::json!({
            "jobs": jobs,
            "total": page.total,
            "page": page.page,
            "per_page": page.per_page,
        });
        if let Some(counts) = counts {
            body["counts"] = serde_json::json!(counts);
        }
        return Ok(Json(body));
    }
    // No unpaged list of the whole queue (P17.34c): every page asks for a view.
    Err(ApiError::bad_request("A view is required: live, review, approval, completed or late."))
}

/// Whether the desk may choose what of this long video is made (P23.3): the
/// repository's rule, and no worker still stopping on it.
pub(crate) fn can_choose_piece(state: &AppState, extras: &DeskExtras, job: &omni_core::models::Job) -> bool {
    extras.can_choose_piece.contains(&job.id) && !state.busy_jobs.contains(job.id)
}

/// One job as `/api/jobs/:id` gives it, for the answer to a desk's action.
pub(crate) async fn job_as_the_desk_reads_it(state: &AppState, job: &omni_core::models::Job) -> serde_json::Value {
    let extras = extras_for(state, &[job]);
    let mut desk_job = job_for_desk(&state.repo, job, late_after(state).await);
    desk_job["held"] = held_for_desk(&extras, job);
    crate::clip_desk::describe(state, &extras, job, &mut desk_job);
    desk_job["repair"] = repair_for_desk(state, &extras, job, next_choice_allowed(state).await);
    desk_job
}

pub async fn api_get_job(
    RequireMcr(_): RequireMcr,
    AxumPath(job_id): AxumPath<i64>,
    State(state): State<AppState>,
) -> JsonResult {
    let job = state
        .repo
        .get_job(job_id)
        .map_err(internal_error("Could not read the job."))?
        .ok_or_else(ApiError::not_found)?;
    // The timeline the mail view shows for a selected video (plan P7.8).
    let events = state
        .repo
        .recent_job_events(job_id, 80)
        .map_err(internal_error("Could not read the job."))?;
    Ok(Json(serde_json::json!({ "job": job_as_the_desk_reads_it(&state, &job).await, "events": events })))
}

#[derive(Deserialize)]
pub struct CreateJobPayload {
    url: String,
    keyword: Option<String>,
    notes: Option<String>,
    priority: Option<i32>,
    journalist: Option<String>,
    index_str: Option<String>,
    /// Only the first N videos of the article (plan P4.33).
    max_videos: Option<i64>,
}

pub async fn api_create_job(
    RequireMcr(principal): RequireMcr,
    State(state): State<AppState>,
    Json(payload): Json<CreateJobPayload>,
) -> JsonResult {
    let url = payload.url.trim();
    if !is_submittable_url(url) {
        return Err(ApiError::bad_request(
            "Επικολλήστε έναν σύνδεσμο που αρχίζει με http:// ή https://.",
        ));
    }

    let auth_user = principal.user();

    let journalist = if let Some(j) = payload.journalist.as_deref() {
        sanitize_token(j, "MCR")
    } else if let Some(u) = auth_user {
        sanitize_token(u.journalist_surname.as_deref().unwrap_or("MCR"), "MCR")
    } else {
        "MCR".to_string()
    };

    let keyword = sanitize_token(payload.keyword.as_deref().unwrap_or("ASSET"), "ASSET");
    let index_str = typed_index(payload.index_str.as_deref())?;

    // The stored fields keep the identity; only the file name follows the slug rule (P12.11).
    let slug = omni_core::slug::compose(&index_str, &journalist, &keyword);
    let priority = payload.priority.unwrap_or(0).clamp(-100, 100);
    let submitted_by = auth_user.map(|u| u.id);

    let mut new = omni_core::models::NewJob::new(url, slug.clone(), journalist.clone());
    new.keyword = keyword.clone();
    new.index_str = index_str.clone();
    new.priority = priority;
    new.status = JobStatus::Pending;
    new.submitted_by_user_id = submitted_by;
    new.notes = payload.notes.clone();
    new.max_videos = payload.max_videos.filter(|n| (1..=20).contains(n));
    let job_id = state
        .repo
        .enqueue(&new, omni_core::repository::DEFAULT_DEDUP_WINDOW_HOURS)
        .map_err(|e| {
            tracing::error!(error = ?e, "Enqueue failed");
            ApiError::bad_request("Ο σύνδεσμος δεν μπήκε στην ουρά.")
        })?
        .job_id();
    state.inbox.invalidate();

    state.broadcast_job_event("job_created", job_id);
    Ok(Json(
        serde_json::json!({ "status": "ok", "job_id": job_id, "slug": slug }),
    ))
}

/// Accept only what the pipeline can actually be handed.
///
/// `javascript:` and `data:` links are the interesting ones: they are harmless
/// to yt-dlp but become live code the moment a panel renders one as an `href`.
/// Rejecting them at the door is cheaper than trusting every future renderer.
pub(crate) fn is_submittable_url(url: &str) -> bool {
    let lower = url.trim().to_ascii_lowercase();
    (lower.starts_with("http://") || lower.starts_with("https://"))
        && url.len() <= 2048
        && !url.chars().any(|c| c.is_control())
}

/// The story number a person typed (P12.11b), as a form reads it, at most
/// [`omni_core::slug::MAX_TYPED_INDEX`] characters: one fewer than a file
/// name keeps, so the `A`, `B`, `C` of a story's further videos are never cut
/// off. Longer is refused (400), never cut: a cut number is another story's.
pub(crate) fn typed_index(raw: Option<&str>) -> Result<String, ApiError> {
    let index = sanitize_token(raw.unwrap_or("1"), "1");
    if index.chars().count() > omni_core::slug::MAX_TYPED_INDEX {
        return Err(ApiError::bad_request(format!(
            "Ο αριθμός θέματος έχει έως {} χαρακτήρες.",
            omni_core::slug::MAX_TYPED_INDEX
        )));
    }
    Ok(index)
}

/// Reduce an operator-supplied token to what may appear in a filename.
///
/// These three fields become the MXF's name in the playout watchfolder, so they
/// are constrained to `[A-Z0-9-]` — not as an XSS defence (the panels escape
/// separately) but because a slug is a filename and a filename with a quote,
/// a slash or a NUL in it is a delivery failure at best.
pub(crate) fn sanitize_token(raw: &str, fallback: &str) -> String {
    // Greek typed in the form ("Σεισμός") becomes the house Latin form
    // (ELOT 743, as the email parser makes keywords), not a row of dashes.
    let latin = omni_core::translit::translit(raw.trim());
    let cleaned: String = latin
        .trim()
        .to_uppercase()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '-' { c } else { '-' })
        .collect::<String>()
        .trim_matches('-')
        .chars()
        .take(40)
        .collect();
    if cleaned.is_empty() {
        fallback.to_string()
    } else {
        cleaned
    }
}

#[derive(Deserialize)]
pub struct OverridePayload {
    url: String,
}

/// A worker that was cancelled is still stopping: the job must not start again
/// in the same workspace yet (plan P7.20).
pub(crate) fn refuse_while_stopping(state: &AppState, job_id: i64) -> Result<(), ApiError> {
    if state.busy_jobs.contains(job_id) {
        return Err(ApiError::new(
            StatusCode::CONFLICT,
            "STILL_STOPPING",
            "Η προηγούμενη επεξεργασία αυτού του βίντεο σταματά ακόμη· δοκιμάστε ξανά σε λίγα δευτερόλεπτα.",
        ));
    }
    Ok(())
}

pub async fn api_override_job(
    RequireMcr(principal): RequireMcr,
    AxumPath(job_id): AxumPath<i64>,
    State(state): State<AppState>,
    Json(payload): Json<OverridePayload>,
) -> JsonResult {
    if !is_submittable_url(&payload.url) {
        return Err(ApiError::bad_request("Επικολλήστε έναν σύνδεσμο που αρχίζει με http:// ή https://."));
    }
    refuse_while_stopping(&state, job_id)?;
    match state
        .repo
        .retry_job_outcome(job_id, Some(payload.url.trim()))
        .map_err(internal_error("Could not update the job."))?
    {
        RunAgain::Queued => {}
        RunAgain::NotAllowed => return Err(not_retryable()),
        RunAgain::Twin(twin) => return Err(link_has_a_twin(twin)),
    }

    audit_action(&state, &principal, &format!("Job #{job_id}: URL overridden"));
    state.broadcast_job_event("job_updated", job_id);
    Ok(Json(serde_json::json!({ "status": "ok" })))
}

#[derive(Deserialize)]
pub struct RenamePayload {
    keyword: String,
}

/// MCR renames a video before it is made (P7.12): the keyword part of the
/// file name, typed in Greek or Latin, kept in the house form (ELOT 743,
/// letters and digits, at most 20).
pub async fn api_rename_job(
    RequireMcr(principal): RequireMcr,
    AxumPath(job_id): AxumPath<i64>,
    State(state): State<AppState>,
    Json(payload): Json<RenamePayload>,
) -> JsonResult {
    let keyword = house_keyword(&payload.keyword)
        .ok_or_else(|| ApiError::bad_request("Γράψτε μια λέξη-κλειδί με τουλάχιστον 2 γράμματα ή ψηφία."))?;
    let renamed = state
        .repo
        .rename_job_keyword(job_id, &keyword)
        .map_err(internal_error("Could not rename the job."))?;
    let Some((old, new)) = renamed else {
        return Err(ApiError::new(
            StatusCode::CONFLICT,
            "TOO_LATE",
            "Το αρχείο αυτού του βίντεο δημιουργείται ή έχει ήδη παραδοθεί· το όνομά του δεν αλλάζει πια.",
        ));
    };
    let who = principal.audit_label();
    let _ = state
        .repo
        .record_event(job_id, "INFO", None, &format!("Renamed by {who}: {old} → {new}"));
    audit_action(&state, &principal, &format!("Job #{job_id}: renamed {old} → {new}"));
    state.broadcast_job_event("job_updated", job_id);
    Ok(Json(serde_json::json!({ "status": "ok", "slug": new, "keyword": keyword })))
}

/// A keyword as typed by a person: transliterated, letters and digits only,
/// upper case, at most 20; `None` under 2 characters.
fn house_keyword(raw: &str) -> Option<String> {
    let k: String = omni_core::translit::translit(raw.trim())
        .to_uppercase()
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .take(20)
        .collect();
    (k.len() >= 2).then_some(k)
}

#[derive(Deserialize)]
pub struct SlugPreviewQuery {
    index: Option<String>,
    journalist: Option<String>,
    keyword: Option<String>,
    /// `rename`: the keyword is read as the rename stores it ([`house_keyword`]).
    #[serde(rename = "for")]
    purpose: Option<String>,
}

/// The file name a form's fields become (P12.11), for the live previews of
/// the add panel, `/user` and the rename: the same reading of each field
/// the job's creation (or the rename) does, then [`omni_core::slug::compose`],
/// so a preview cannot promise a name the job would not get. Changes
/// nothing. Any signed-in account or an allowlisted client; `slug` is null
/// when a rename's keyword has under 2 letters or digits.
pub async fn api_slug_preview(
    MaybePrincipal(principal): MaybePrincipal,
    State(state): State<AppState>,
    Query(query): Query<SlugPreviewQuery>,
) -> JsonResult {
    match principal {
        Some(Principal::User(u)) if state.default_admin_locks(&u) => return Err(ApiError::password_change_required()),
        Some(_) => {}
        None => return Err(ApiError::unauthorized()),
    }
    // A long paste is cut before the work: no part survives past 60 anyway.
    let field = |v: Option<String>| -> String { v.unwrap_or_default().chars().take(200).collect() };
    let index = sanitize_token(&field(query.index), "1");
    let journalist = sanitize_token(&field(query.journalist), "MCR");
    let keyword = if query.purpose.as_deref() == Some("rename") {
        house_keyword(&field(query.keyword))
    } else {
        Some(sanitize_token(&field(query.keyword), "ASSET"))
    };
    let slug = keyword.as_deref().map(|k| omni_core::slug::compose(&index, &journalist, k));
    Ok(Json(serde_json::json!({ "slug": slug, "keyword": keyword })))
}

#[derive(Deserialize)]
pub struct QueueOfferPayload {
    url: String,
}

/// Queue one of the videos the sniffer found in a job's article and offered
/// to MCR (policy C, `omni_broadcast::article`).
///
/// Only a URL that is on the job's offer list is accepted, and only once: the
/// offer records the job it became. Arbitrary URLs go through the normal
/// "new job" form, not here.
pub async fn api_queue_offer(
    RequireMcr(principal): RequireMcr,
    AxumPath(job_id): AxumPath<i64>,
    State(state): State<AppState>,
    Json(payload): Json<QueueOfferPayload>,
) -> JsonResult {
    use omni_broadcast::article::Offered;

    let job = state
        .repo
        .get_job(job_id)
        .map_err(internal_error("Could not read the job."))?
        .ok_or_else(ApiError::not_found)?;
    let mut offers: Vec<Offered> = job
        .candidates_json
        .as_deref()
        .and_then(|j| serde_json::from_str(j).ok())
        .unwrap_or_default();
    let Some(offer) = offers.iter_mut().find(|o| o.url == payload.url.trim()) else {
        return Err(ApiError::bad_request("Αυτό το βίντεο δεν είναι ανάμεσα στα προτεινόμενα αυτής της εργασίας."));
    };
    if let Some(existing) = offer.queued_job_id {
        return Err(ApiError::bad_request(format!("Έχει ήδη μπει στην ουρά ως εργασία #{existing}.")));
    }

    let mut new = omni_core::models::NewJob::new(
        offer.url.clone(),
        omni_core::slug::compose(&offer.index_str, &job.journalist, &job.keyword),
        job.journalist.clone(),
    );
    new.keyword = job.keyword.clone();
    // Never renamed from its own page (P21.4b): it keeps the article's name.
    new.keyword_source = None;
    new.index_str = offer.index_str.clone();
    new.priority = job.priority;
    new.email_source = job.email_source.clone();
    new.email_message_id = job.email_message_id.clone();
    new.submitted_by_user_id = principal.user().map(|u| u.id).or(job.submitted_by_user_id);
    new.extraction_method = Some("sniffer".into());
    new.group_code = job.group_code.clone();
    new.parent_job_id = Some(job_id);
    new.notes = Some(format!("Offered from the article of job #{job_id}: {}", job.url));
    new.queued_by_operator = true;
    // MCR settles the parent's article: no second chance may re-run it (P11.5).
    // Marked before the offer is queued, so no trigger can move the parent in
    // between; a queuing that then fails leaves it marked (the safe side).
    if let Err(e) = state.repo.mark_acted_on(job_id, "offer") {
        tracing::warn!("Job #{job_id}: not marked as acted on before its offer was queued: {e:#}");
    }
    let result = state
        .repo
        .enqueue(&new, omni_core::repository::DEFAULT_DEDUP_WINDOW_HOURS)
        .map_err(internal_error("Could not queue that video."))?;
    state.inbox.invalidate();
    offer.queued_job_id = Some(result.job_id());
    let index = offer.index_str.clone();

    let json = serde_json::to_string(&offers).map_err(|_| ApiError::internal("Could not save the offer."))?;
    state
        .repo
        .set_candidates(job_id, Some(&json))
        .map_err(internal_error("Could not save the offer."))?;
    let _ = state.repo.record_event(
        job_id,
        "INFO",
        None,
        &format!("Offered video queued by MCR as {index} (job #{}): {}", result.job_id(), payload.url.trim()),
    );
    audit_action(&state, &principal, &format!("Job #{job_id}: offered video queued as job #{}", result.job_id()));
    state.broadcast_job_event("job_updated", job_id);
    Ok(Json(serde_json::json!({ "status": "ok", "job_id": result.job_id(), "index_str": index })))
}

/// A running or delivered job is not retried (P7.13).
fn not_retryable() -> ApiError {
    ApiError::new(
        StatusCode::CONFLICT,
        "NOT_RETRYABLE",
        "Αυτό το βίντεο κατεβαίνει αυτή τη στιγμή ή έχει ήδη παραδοθεί. Για νέο αρχείο από παραδομένο βίντεο, πατήστε «Νέα λήψη».",
    )
}

/// Another job already has the link (P17.63): running this one again would put
/// a second file of the same video on air.
pub(crate) fn link_has_a_twin(twin: i64) -> ApiError {
    ApiError::new(StatusCode::CONFLICT, "DUPLICATE_LINK", format!("Αυτός ο σύνδεσμος είναι ήδη η εργασία #{twin}."))
}

pub async fn api_retry_job(
    RequireMcr(principal): RequireMcr,
    AxumPath(job_id): AxumPath<i64>,
    State(state): State<AppState>,
) -> JsonResult {
    refuse_while_stopping(&state, job_id)?;
    match state
        .repo
        .retry_job_outcome(job_id, None)
        .map_err(internal_error("Could not retry the job."))?
    {
        RunAgain::Queued => {}
        RunAgain::NotAllowed => return Err(not_retryable()),
        RunAgain::Twin(twin) => return Err(link_has_a_twin(twin)),
    }

    audit_action(&state, &principal, &format!("Job #{job_id}: retried"));
    state.broadcast_job_event("job_updated", job_id);
    Ok(Json(serde_json::json!({ "status": "ok" })))
}

/// «Τώρα» was pressed for a video that is not waiting out a retry's back-off (P11.3b).
fn not_waiting_to_retry() -> ApiError {
    ApiError::new(
        StatusCode::CONFLICT,
        "NOT_WAITING_TO_RETRY",
        "Αυτό το βίντεο δεν περιμένει νέα προσπάθεια: ξεκίνησε ήδη, παραδόθηκε, ή περιμένει τον φάκελο παράδοσης. Ανανεώστε τη λίστα.",
    )
}

/// MCR's «Τώρα»: the next free worker takes a job that waits for its next
/// automatic try, instead of waiting out the back-off (P11.3b).
pub async fn api_run_now_job(
    RequireMcr(principal): RequireMcr,
    AxumPath(job_id): AxumPath<i64>,
    State(state): State<AppState>,
) -> JsonResult {
    let started = state
        .repo
        .run_now(job_id)
        .map_err(internal_error("Could not start the job now."))?;
    if !started {
        return Err(not_waiting_to_retry());
    }
    let _ = state.repo.record_event(
        job_id,
        "INFO",
        None,
        &format!("Run now requested by {}", principal.audit_label()),
    );
    audit_action(&state, &principal, &format!("Job #{job_id}: run now"));
    state.broadcast_job_event("job_updated", job_id);
    Ok(Json(serde_json::json!({ "status": "ok" })))
}

/// The video is not waiting for a decision (P10.5): never held, decided
/// already, a different file than the one named, or expired.
fn not_held() -> ApiError {
    ApiError::new(
        StatusCode::CONFLICT,
        "NOT_HELD",
        "Αυτό το βίντεο δεν περιμένει έγκριση: αποφασίστηκε ήδη, έληξε, ή το αρχείο άλλαξε. Ανανεώστε τη λίστα.",
    )
}

#[derive(Deserialize)]
pub struct ApprovePayload {
    /// The SHA-256 the desk was shown: the approval is for exactly that file.
    sha256: String,
}

/// MCR approves the video a job held back; the job goes back to the queue
/// and the worker that takes it delivers exactly the file with this SHA-256.
pub async fn api_approve_job(
    RequireMcr(principal): RequireMcr,
    AxumPath(job_id): AxumPath<i64>,
    State(state): State<AppState>,
    Json(payload): Json<ApprovePayload>,
) -> JsonResult {
    let sha = payload.sha256.trim().to_ascii_lowercase();
    if sha.len() != 64 || !sha.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(ApiError::bad_request("Λάθος αποτύπωμα αρχείου (SHA-256)."));
    }
    let approved = state
        .repo
        .approve_held(job_id, &sha, &principal.audit_label())
        .map_err(internal_error("Could not approve the video."))?;
    if !approved {
        return Err(not_held());
    }
    audit_action(&state, &principal, &format!("Job #{job_id}: held video approved (sha256 {sha})"));
    state.broadcast_job_event("job_updated", job_id);
    Ok(Json(serde_json::json!({ "status": "ok" })))
}

#[derive(Deserialize)]
pub struct RejectPayload {
    reason: String,
    note: Option<String>,
}

/// The job's message for a rejection: what MCR said, in the desk's language.
fn rejection_message(reason: &str, note: Option<&str>) -> Option<String> {
    let base = match reason {
        "wrong_video" => "Το MCR απέρριψε το βίντεο: δεν είναι το σωστό.",
        "not_usable" => "Το MCR απέρριψε το βίντεο: δεν είναι αξιοποιήσιμο.",
        "other" => "Το MCR απέρριψε το βίντεο.",
        _ => return None,
    };
    let note: String = note
        .unwrap_or_default()
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    let note = note.trim();
    Some(if note.is_empty() { base.to_string() } else { format!("{base} Σημείωση: {note}") })
}

/// MCR rejects the video a job held back: the job goes to review, the file
/// is deleted.
pub async fn api_reject_job(
    RequireMcr(principal): RequireMcr,
    AxumPath(job_id): AxumPath<i64>,
    State(state): State<AppState>,
    Json(payload): Json<RejectPayload>,
) -> JsonResult {
    if payload.note.as_deref().is_some_and(|n| n.chars().count() > 300) {
        return Err(ApiError::bad_request("Η σημείωση μπορεί να έχει έως 300 χαρακτήρες."));
    }
    let Some(message) = rejection_message(&payload.reason, payload.note.as_deref()) else {
        return Err(ApiError::bad_request("Άγνωστος λόγος απόρριψης."));
    };
    let rejected = state
        .repo
        .reject_held(job_id, &payload.reason, &message, &principal.audit_label())
        .map_err(internal_error("Could not reject the video."))?;
    if !rejected {
        return Err(not_held());
    }
    // The file goes now; if that fails the sweep tries again.
    if let Some(temp) = state.temp_dir.clone() {
        let _ = tokio::task::spawn_blocking(move || omni_core::held::remove_held_dir(&temp, job_id)).await;
    }
    audit_action(&state, &principal, &format!("Job #{job_id}: held video rejected ({})", payload.reason));
    state.broadcast_job_event("job_updated", job_id);
    Ok(Json(serde_json::json!({ "status": "ok" })))
}

/// «Λάθος βίντεο» on a video a recipe delivered without approval
/// (P10.16a): the recipe is rejected on that site (trust revoked at once) and the
/// address skipped, as for a held video. The file is already in the watchfolder and
/// is never touched here; MCR removes it from Dalet. Pressing again changes nothing.
/// A video of an unnamed player (P28.2): the player's host is rejected instead.
pub async fn api_wrong_video(
    RequireMcr(principal): RequireMcr,
    AxumPath(job_id): AxumPath<i64>,
    State(state): State<AppState>,
) -> JsonResult {
    use omni_core::repository::WrongVideoOutcome;
    let outcome = state
        .repo
        .wrong_video_after_auto_delivery(job_id, &principal.audit_label(), chrono::Utc::now())
        .map_err(internal_error("Could not record the wrong video."))?;
    match outcome {
        WrongVideoOutcome::NotAutoDelivered => Err(ApiError::new(
            StatusCode::CONFLICT,
            "NOT_AUTO_DELIVERED",
            "Αυτό το βίντεο δεν παραδόθηκε χωρίς έγκριση.",
        )),
        WrongVideoOutcome::AlreadyDone => Ok(Json(serde_json::json!({ "status": "ok", "already": true }))),
        WrongVideoOutcome::Recorded => {
            audit_action(&state, &principal, &format!("Job #{job_id}: auto-delivered video called a wrong video"));
            state.broadcast_job_event("job_updated", job_id);
            Ok(Json(serde_json::json!({ "status": "ok", "already": false })))
        }
    }
}

/// MCR's «Επόμενη επιλογή» (P10.13): the held video is the wrong one, and the
/// next candidate the repair already verified is downloaded and held for approval.
/// The file goes now, like a rejection; the page is not searched again.
pub async fn api_next_job(
    RequireMcr(principal): RequireMcr,
    AxumPath(job_id): AxumPath<i64>,
    State(state): State<AppState>,
    Json(payload): Json<ApprovePayload>,
) -> JsonResult {
    let sha = payload.sha256.trim().to_ascii_lowercase();
    if sha.len() != 64 || !sha.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(ApiError::bad_request("Λάθος αποτύπωμα αρχείου (SHA-256)."));
    }
    if state.config.read().await.repair.mode != omni_core::config::RepairMode::Hold {
        return Err(ApiError::new(
            StatusCode::CONFLICT,
            "REPAIR_OFF",
            "Η αυτόματη επισκευή είναι απενεργοποιημένη· η επόμενη επιλογή δεν είναι διαθέσιμη.",
        ));
    }
    let index = state
        .repo
        .next_candidate(job_id, &sha, &principal.audit_label(), chrono::Utc::now())
        .map_err(internal_error("Could not choose the next video."))?;
    let Some(index) = index else {
        return Err(ApiError::new(
            StatusCode::CONFLICT,
            "NO_NEXT",
            "Δεν υπάρχει άλλη επαληθευμένη επιλογή, ή το βίντεο δεν περιμένει πια έγκριση. Ανανεώστε τη λίστα.",
        ));
    };
    if let Some(temp) = state.temp_dir.clone() {
        let _ = tokio::task::spawn_blocking(move || omni_core::held::remove_held_dir(&temp, job_id)).await;
    }
    audit_action(&state, &principal, &format!("Job #{job_id}: held video rejected (wrong video); next choice #{}", index + 1));
    state.broadcast_job_event("job_updated", job_id);
    Ok(Json(serde_json::json!({ "status": "ok", "index": index })))
}

/// Take every delivered job off the live queue. Nothing is deleted.
pub async fn api_clear_finished(RequireMcr(principal): RequireMcr, State(state): State<AppState>) -> JsonResult {
    let cleared = state
        .repo
        .clear_finished_jobs()
        .map_err(internal_error("Could not clear the finished jobs."))?;
    audit_action(&state, &principal, &format!("Cleared {cleared} finished job(s) from the live queue"));
    state.broadcast_event("job_updated");
    Ok(Json(serde_json::json!({ "status": "ok", "cleared": cleared })))
}

#[derive(Deserialize)]
pub struct HideOldBody {
    hours: Option<i64>,
}

/// Tidy the review tab: hide what has waited longer than `hours` (default 72).
/// Nothing is deleted.
pub async fn api_hide_old_review(
    RequireMcr(principal): RequireMcr,
    State(state): State<AppState>,
    body: Option<Json<HideOldBody>>,
) -> JsonResult {
    let hours = body.and_then(|b| b.0.hours).unwrap_or(72).clamp(0, 24 * 365);
    let hidden = state
        .repo
        .hide_old_review(hours)
        .map_err(internal_error("Could not tidy the review list."))?;
    audit_action(&state, &principal, &format!("Hid {hidden} review job(s) older than {hours} h"));
    state.broadcast_event("job_updated");
    Ok(Json(serde_json::json!({ "status": "ok", "hidden": hidden })))
}

/// Download and convert a delivered job again from its link: the file was
/// deleted, or something went wrong with it.
pub async fn api_redownload_job(
    RequireMcr(principal): RequireMcr,
    AxumPath(job_id): AxumPath<i64>,
    State(state): State<AppState>,
) -> JsonResult {
    refuse_while_stopping(&state, job_id)?;
    match state
        .repo
        .redownload_job_outcome(job_id)
        .map_err(internal_error("Could not queue the job again."))?
    {
        RunAgain::Queued => {}
        RunAgain::NotAllowed => {
            return Err(ApiError::bad_request(
                "Νέα λήψη γίνεται μόνο για βίντεο που έχει παραδοθεί. Για ένα που χρειάζεται έλεγχο, πατήστε «Δοκιμή ξανά».",
            ))
        }
        RunAgain::Twin(twin) => return Err(link_has_a_twin(twin)),
    }
    let _ = state.repo.record_event(
        job_id,
        "INFO",
        None,
        &format!("Download again requested by {}", principal.audit_label()),
    );
    audit_action(&state, &principal, &format!("Job #{job_id}: download again"));
    state.broadcast_job_event("job_updated", job_id);
    Ok(Json(serde_json::json!({ "status": "ok" })))
}

/// MCR put the video into Dalet by hand: the job is recorded as done.
pub async fn api_mark_done_job(
    RequireMcr(principal): RequireMcr,
    AxumPath(job_id): AxumPath<i64>,
    State(state): State<AppState>,
) -> JsonResult {
    let done = state
        .repo
        .mark_completed_manually(job_id)
        .map_err(internal_error("Could not mark the job as done."))?;
    if !done {
        return Err(ApiError::new(
            StatusCode::CONFLICT,
            "NOT_MARKABLE",
            "Μόνο ένα βίντεο που περιμένει έλεγχο μπορεί να σημειωθεί ως παραδομένο χειροκίνητα.",
        ));
    }
    let _ = state.repo.record_event(
        job_id,
        "INFO",
        None,
        &format!("Finished as COMPLETED_MANUAL: put into Dalet by hand by {}", principal.audit_label()),
    );
    audit_action(&state, &principal, &format!("Job #{job_id}: marked as put into Dalet by hand"));
    state.broadcast_job_event("job_updated", job_id);
    Ok(Json(serde_json::json!({ "status": "ok" })))
}

/// MCR cancels a video that waits or downloads: the row and its history stay.
pub async fn api_cancel_job(
    RequireMcr(principal): RequireMcr,
    AxumPath(job_id): AxumPath<i64>,
    State(state): State<AppState>,
) -> JsonResult {
    use omni_core::repository::CancelOutcome;
    let outcome = state
        .repo
        .cancel_job(job_id)
        .map_err(internal_error("Could not cancel the job."))?;
    match outcome {
        CancelOutcome::Cancelled => {}
        CancelOutcome::TooLate => {
            return Err(ApiError::new(
                StatusCode::CONFLICT,
                "TOO_LATE",
                "Το αρχείο παραδίδεται αυτή τη στιγμή στο Dalet· δεν ακυρώνεται πια.",
            ));
        }
        CancelOutcome::NotCancellable => {
            return Err(ApiError::new(
                StatusCode::CONFLICT,
                "NOT_CANCELLABLE",
                "Ακυρώνεται μόνο βίντεο που περιμένει ή κατεβαίνει.",
            ));
        }
    }
    // Stop the running tool now, not at the worker's next stage (P1.15).
    state.busy_jobs.cancel(job_id);
    let _ = state
        .repo
        .record_event(job_id, "WARN", None, &format!("Cancelled by {}", principal.audit_label()));
    audit_action(&state, &principal, &format!("Job #{job_id}: cancelled"));
    state.broadcast_job_event("job_updated", job_id);
    Ok(Json(serde_json::json!({ "status": "ok" })))
}

pub async fn api_discard_job(
    RequireMcr(principal): RequireMcr,
    AxumPath(job_id): AxumPath<i64>,
    State(state): State<AppState>,
) -> JsonResult {
    state
        .repo
        .delete_job(job_id)
        .map_err(internal_error("Could not discard the job."))?;
    state.busy_jobs.cancel(job_id);

    audit_action(&state, &principal, &format!("Job #{job_id}: discarded"));
    state.broadcast_job_event("job_deleted", job_id);
    Ok(Json(serde_json::json!({ "status": "ok" })))
}

/// MCR's «Αφαίρεση» (P18.12): cancel and hide, restorable; never a delete.
/// A running job's tool is stopped now and its worker, which lost the lease,
/// removes its own workspace. For a job no worker holds, the workspace and a
/// locker capture go here. The mail attachment (`attachments/{id}/`, the
/// job's only source), a held video (the held sweep supersedes it) and the
/// watchfolder are never touched.
pub async fn api_remove_job(
    RequireMcr(principal): RequireMcr,
    AxumPath(job_id): AxumPath<i64>,
    State(state): State<AppState>,
) -> JsonResult {
    use omni_core::repository::RemoveOutcome;
    let outcome = state
        .repo
        .remove_job(job_id)
        .map_err(internal_error("Could not remove the job."))?;
    let was = match outcome {
        RemoveOutcome::Removed { was } => was,
        RemoveOutcome::TooLate => {
            return Err(ApiError::new(
                StatusCode::CONFLICT,
                "TOO_LATE",
                "Το αρχείο παραδίδεται αυτή τη στιγμή στο Dalet· δεν αφαιρείται πια.",
            ));
        }
        RemoveOutcome::NotRemovable => {
            return Err(ApiError::new(
                StatusCode::CONFLICT,
                "NOT_REMOVABLE",
                "Ένα βίντεο που παραδόθηκε δεν αφαιρείται εδώ· χρησιμοποιήστε «Αφαίρεση παραδοθέντων από τη λίστα».",
            ));
        }
    };
    audit_action(&state, &principal, &format!("Job #{job_id}: removed"));
    after_removal(&state, &principal, job_id, was, "Removed").await;
    // `was`: the status before, so the desk's «Αναίρεση» runs again only a video that was live.
    Ok(Json(serde_json::json!({ "status": "ok", "was": was.as_str() })))
}

/// What follows a removal the repository made, per job (P18.12; the archive
/// of a mail, P18.14, runs it for each job it removed): the running tool is
/// stopped now, the workspace of a job no worker holds is removed, and the
/// job's timeline says who did it.
pub(crate) async fn after_removal(
    state: &AppState,
    principal: &Principal,
    job_id: i64,
    was: omni_core::models::JobStatus,
    verb: &str,
) {
    use omni_core::models::JobStatus;
    // Stop the running tool now, not at the worker's next stage (P1.15).
    state.busy_jobs.cancel(job_id);
    if was != JobStatus::Running && !state.busy_jobs.contains(job_id) {
        if let Some(temp) = state.temp_dir.clone() {
            let _ = tokio::task::spawn_blocking(move || {
                let dir = omni_core::paths::job_temp_in(&temp, job_id);
                if let Err(e) = std::fs::remove_dir_all(&dir) {
                    if e.kind() != std::io::ErrorKind::NotFound {
                        tracing::warn!("Job #{job_id}: the workspace could not be removed yet ({e}); the start-up sweep removes it");
                    }
                }
                omni_core::locker::remove_capture_dir(&temp, job_id);
            })
            .await;
        }
    }
    let _ = state
        .repo
        .record_event(job_id, "WARN", None, &format!("{verb} by {}", principal.audit_label()));
    state.inbox.invalidate();
    state.broadcast_job_event("job_updated", job_id);
}

/// MCR's «Επαναφορά» (P18.12): a removed job is shown again with the status
/// it has. Refused while the worker it was taken from still stops.
pub async fn api_restore_job(
    RequireMcr(principal): RequireMcr,
    AxumPath(job_id): AxumPath<i64>,
    State(state): State<AppState>,
) -> JsonResult {
    refuse_while_stopping(&state, job_id)?;
    let restored = state
        .repo
        .restore_job(job_id)
        .map_err(internal_error("Could not restore the job."))?;
    if !restored {
        return Err(ApiError::new(StatusCode::CONFLICT, "NOT_REMOVED", "Αυτό το βίντεο δεν έχει αφαιρεθεί."));
    }
    let _ = state
        .repo
        .record_event(job_id, "INFO", None, &format!("Restored by {}", principal.audit_label()));
    audit_action(&state, &principal, &format!("Job #{job_id}: restored"));
    state.inbox.invalidate();
    state.broadcast_job_event("job_updated", job_id);
    Ok(Json(serde_json::json!({ "status": "ok" })))
}

/// MCR's «Ολοκληρώθηκε» (P18.17): one button, two meanings, decided by the
/// repository in one transaction. A job that waits for a person is recorded
/// as put into Dalet by hand (`kind: manual_delivery`, as `/mark-done` does);
/// a job that waits, runs or was cancelled is closed (`kind: closed`): it
/// stops as on «Αφαίρεση» (the tool now, the workspace of a job no worker
/// holds), stays on the desk, and `/undone` takes the mark back. The mail
/// attachment, a held video and the watchfolder are never touched.
pub async fn api_done_job(
    RequireMcr(principal): RequireMcr,
    AxumPath(job_id): AxumPath<i64>,
    State(state): State<AppState>,
) -> JsonResult {
    use omni_core::repository::DoneOutcome;
    let outcome = state
        .repo
        .mark_job_done(job_id, &principal.audit_label())
        .map_err(internal_error("Could not mark the job as done."))?;
    match outcome {
        DoneOutcome::ManualDelivery { was } => {
            // What `/mark-done` writes, word for word.
            let _ = state.repo.record_event(
                job_id,
                "INFO",
                None,
                &format!("Finished as COMPLETED_MANUAL: put into Dalet by hand by {}", principal.audit_label()),
            );
            audit_action(&state, &principal, &format!("Job #{job_id}: marked as put into Dalet by hand"));
            state.broadcast_job_event("job_updated", job_id);
            Ok(Json(serde_json::json!({ "status": "ok", "kind": "manual_delivery", "was": was.as_str() })))
        }
        DoneOutcome::Closed { was } => {
            audit_action(&state, &principal, &format!("Job #{job_id}: marked done"));
            after_removal(&state, &principal, job_id, was, "Marked done").await;
            // `was`: the status before, so the desk's «Αναίρεση» runs again only a video that was live.
            Ok(Json(serde_json::json!({ "status": "ok", "kind": "closed", "was": was.as_str() })))
        }
        DoneOutcome::TooLate => Err(ApiError::new(
            StatusCode::CONFLICT,
            "TOO_LATE",
            "Το αρχείο παραδίδεται αυτή τη στιγμή στο Dalet· δεν σημειώνεται πια ως ολοκληρωμένο.",
        )),
        DoneOutcome::NotMarkable => Err(ApiError::new(
            StatusCode::CONFLICT,
            "NOT_MARKABLE",
            "Ένα βίντεο που παραδόθηκε, αφαιρέθηκε ή είναι ήδη ολοκληρωμένο δεν σημειώνεται.",
        )),
    }
}

/// «Αναίρεση» of «Ολοκληρώθηκε» (P18.17): the mark goes, the job stays
/// stopped («Δοκιμή ξανά» runs it). Refused while its worker still stops.
pub async fn api_undone_job(
    RequireMcr(principal): RequireMcr,
    AxumPath(job_id): AxumPath<i64>,
    State(state): State<AppState>,
) -> JsonResult {
    refuse_while_stopping(&state, job_id)?;
    let unmarked = state
        .repo
        .unmark_job_done(job_id, &principal.audit_label())
        .map_err(internal_error("Could not take back the mark."))?;
    if !unmarked {
        return Err(ApiError::new(
            StatusCode::CONFLICT,
            "NOT_DONE",
            "Αυτό το βίντεο δεν είναι σημειωμένο ως ολοκληρωμένο.",
        ));
    }
    let _ = state
        .repo
        .record_event(job_id, "INFO", None, &format!("Unmarked done by {}", principal.audit_label()));
    audit_action(&state, &principal, &format!("Job #{job_id}: unmarked done"));
    state.inbox.invalidate();
    state.broadcast_job_event("job_updated", job_id);
    Ok(Json(serde_json::json!({ "status": "ok" })))
}

/// MCR's «Αρχειοθέτηση» of one job (P18.17): hidden from the lists, nothing
/// stopped or deleted (no workspace cleanup, no tool stopped); only for a
/// job that neither waits nor runs. «Επαναφορά» is `/restore`.
pub async fn api_archive_job(
    RequireMcr(principal): RequireMcr,
    AxumPath(job_id): AxumPath<i64>,
    State(state): State<AppState>,
) -> JsonResult {
    use omni_core::repository::JobArchiveOutcome;
    let outcome = state
        .repo
        .archive_job(job_id)
        .map_err(internal_error("Could not archive the job."))?;
    let was = match outcome {
        JobArchiveOutcome::Archived { was } => was,
        JobArchiveOutcome::InWork => {
            return Err(ApiError::new(
                StatusCode::CONFLICT,
                "IN_WORK",
                "Ένα βίντεο που περιμένει, εκτελείται ή περιμένει έγκριση δεν αρχειοθετείται. Πατήστε «Αφαίρεση» για να σταματήσει, ή περιμένετε να τελειώσει.",
            ));
        }
        JobArchiveOutcome::NotArchivable => {
            return Err(ApiError::new(
                StatusCode::CONFLICT,
                "NOT_ARCHIVABLE",
                "Αυτό το βίντεο είναι ήδη εκτός λίστας (αφαιρέθηκε ή αρχειοθετήθηκε).",
            ));
        }
    };
    let _ = state
        .repo
        .record_event(job_id, "INFO", None, &format!("Archived by {}", principal.audit_label()));
    audit_action(&state, &principal, &format!("Job #{job_id}: archived"));
    state.inbox.invalidate();
    state.broadcast_job_event("job_updated", job_id);
    Ok(Json(serde_json::json!({ "status": "ok", "was": was.as_str() })))
}

// ==========================================
// «Έγινε ingest» (P18.28)
// ==========================================

/// The watchfolder configured now: the live delivery paths, else the config.
pub(crate) async fn current_watchfolder(state: &AppState) -> std::path::PathBuf {
    match &state.delivery {
        Some(live) => live.paths.watchfolder(),
        None => {
            let cfg = state.config.read().await;
            cfg.resolve_path(&cfg.watchfolder_path)
        }
    }
}

pub(crate) fn file_name_of(path: &std::path::Path) -> String {
    path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()
}

/// A path as a person reads it on Windows: one kind of separator (P18.28c).
fn shown_path(path: &std::path::Path) -> String {
    let s = path.to_string_lossy();
    if cfg!(windows) {
        s.replace('/', "\\")
    } else {
        s.into_owned()
    }
}

const INGEST_PENDING: &str = "Η μεταφορά συνεχίζεται. Ανανεώστε σε λίγο.";

/// What one «Έγινε ingest» answers: `Ok((kind, name))` when the job was
/// marked, `Err` with the refusal, `Ok(("pending", ""))` when the share did
/// not answer in time (the move finishes by itself).
pub(crate) fn ingest_answer(outcome: omni_broadcast::ingest::IngestOutcome, job_id: i64) -> Result<(&'static str, String), ApiError> {
    use omni_broadcast::ingest::IngestOutcome as O;
    match outcome {
        O::Moved { to, .. } => Ok(("moved", file_name_of(&to))),
        O::MarkedMissing { path } => Ok(("missing", file_name_of(&path))),
        O::Pending => Ok(("pending", String::new())),
        O::AlreadyIngested => Err(ApiError::new(
            StatusCode::CONFLICT,
            "ALREADY",
            "Αυτό το βίντεο έχει ήδη σημειωθεί ως ingest.",
        )),
        O::NoFile => Err(ApiError::new(
            StatusCode::CONFLICT,
            "NO_FILE",
            "Μόνο ένα βίντεο που παραδόθηκε από το σύστημα σημειώνεται ως ingest.",
        )),
        O::OutsideRoot => Err(ApiError::new(
            StatusCode::CONFLICT,
            "OUTSIDE",
            "Το αρχείο δεν είναι στον φάκελο παράδοσης που ισχύει τώρα. Μετακινήστε το με το χέρι.",
        )),
        O::Busy => Err(ingest_busy()),
        O::InUse(why) => Err(ingest_in_use(job_id, &why)),
        O::Unreachable(why) => Err(ingest_unreachable(job_id, &why)),
        O::FolderUnusable { folder } => Err(ApiError::new(
            StatusCode::CONFLICT,
            "INGESTED_UNUSABLE",
            format!(
                "Ο φάκελος Ingested στο {} δεν μπορεί να χρησιμοποιηθεί. Ενημερώστε τον διαχειριστή.",
                file_name_of(&folder)
            ),
        )),
        O::Failed(_) => Err(ingest_failed()),
    }
}

/// The blocking work panicked (logged where it ran): a failure, never "pending".
fn ingest_failed() -> ApiError {
    ApiError::new(
        StatusCode::INTERNAL_SERVER_ERROR,
        "FAILED",
        "Η μεταφορά σταμάτησε από σφάλμα. Πατήστε ξανά· αν γίνει πάλι, ενημερώστε τον διαχειριστή.",
    )
}

fn ingest_busy() -> ApiError {
    ApiError::new(StatusCode::CONFLICT, "BUSY", "Η μεταφορά αυτού του βίντεο γίνεται ήδη. Περιμένετε λίγο.")
}

fn ingest_in_use(job_id: i64, why: &str) -> ApiError {
    tracing::warn!("Job #{job_id}: the file could not be moved (open in another program?): {why}");
    ApiError::new(
        StatusCode::CONFLICT,
        "IN_USE",
        "Το αρχείο είναι ανοιχτό σε άλλο πρόγραμμα (π.χ. αντιγράφεται στο Dalet). Περιμένετε να κλείσει και πατήστε ξανά.",
    )
}

fn ingest_unreachable(job_id: i64, why: &str) -> ApiError {
    tracing::warn!("Job #{job_id}: the delivery folder did not answer for «Έγινε ingest»: {why}");
    ApiError::new(
        StatusCode::SERVICE_UNAVAILABLE,
        "UNREACHABLE",
        "Ο φάκελος παράδοσης δεν απαντά. Ελέγξτε το δίκτυο και πατήστε ξανά.",
    )
}

/// After a job was marked or unmarked: audit, the Email tab, the desk.
pub(crate) fn after_ingest_change(state: &AppState, principal: &Principal, job_id: i64, what: &str) {
    audit_action(state, principal, &format!("Job #{job_id}: {what}"));
    refresh_after_ingest(state, job_id);
}

/// The Email tab's cache and the desk's live event for job `job_id`.
pub(crate) fn refresh_after_ingest(state: &AppState, job_id: i64) {
    state.inbox.invalidate();
    state.broadcast_job_event("job_updated", job_id);
}

/// What a press that answered «συνεχίζεται» does when its move ends later:
/// the same audit and refresh as an answer in time.
fn late_ingest(state: &AppState, principal: &Principal, job_id: i64) -> impl FnOnce(&omni_broadcast::ingest::IngestOutcome) + Send + 'static {
    use omni_broadcast::ingest::IngestOutcome as O;
    let (state, principal) = (state.clone(), principal.clone());
    move |outcome| match outcome {
        O::Moved { .. } | O::MarkedMissing { .. } => after_ingest_change(&state, &principal, job_id, "ingest done"),
        _ => refresh_after_ingest(&state, job_id),
    }
}

/// [`late_ingest`] for «Αναίρεση».
fn late_uningest(state: &AppState, principal: &Principal, job_id: i64) -> impl FnOnce(&omni_broadcast::ingest::UningestOutcome) + Send + 'static {
    use omni_broadcast::ingest::UningestOutcome as U;
    let (state, principal) = (state.clone(), principal.clone());
    move |outcome| match outcome {
        U::MovedBack { .. } | U::ClearedLeftInPlace { .. } => after_ingest_change(&state, &principal, job_id, "ingest undone"),
        _ => refresh_after_ingest(&state, job_id),
    }
}

/// MCR's «Έγινε ingest» (P18.28): MCR took the delivered video into Dalet,
/// and its file moves into `Ingested\` beside it. Only the job's own recorded
/// file, only inside the current watchfolder, never over another file. The
/// job's status does not change.
/// With «Ingest στο Dalet» on (P27.1) the file is copied there first, in the background: [`ingest_copy`].
pub async fn api_ingested_job(
    RequireMcr(principal): RequireMcr,
    AxumPath(job_id): AxumPath<i64>,
    State(state): State<AppState>,
    Query(query): Query<HashMap<String, String>>,
) -> ApiResult<(StatusCode, Json<serde_json::Value>)> {
    let mode = query.get("mode").map(String::as_str);
    if let Some(target) = ingest_copy::target_for(&state, mode).await? {
        let again = query.get("again").is_some_and(|v| v == "1");
        return ingest_copy::press(&state, &principal, job_id, &target, again).await;
    }
    let watchfolder = current_watchfolder(&state).await;
    let late = late_ingest(&state, &principal, job_id);
    let outcome = omni_broadcast::ingest::mark_ingested(&state.repo, job_id, &principal.audit_label(), &watchfolder, late)
        .await
        .map_err(internal_error("Could not mark the video as ingested."))?;
    let (kind, name) = ingest_answer(outcome, job_id)?;
    if kind == "pending" {
        return Ok((StatusCode::ACCEPTED, Json(serde_json::json!({ "status": "pending", "message": INGEST_PENDING }))));
    }
    after_ingest_change(&state, &principal, job_id, "ingest done");
    Ok((StatusCode::OK, Json(serde_json::json!({ "status": "ok", "kind": kind, "name": name }))))
}

/// «Αναίρεση» of «Έγινε ingest»: the file goes back to its old name when it
/// is still in `Ingested\` and that name is free. When it cannot go back the
/// answer is a refusal naming where the file is, and the mark stays. A mark
/// with no file moved (or a file gone from both places) just goes: `left`,
/// with `at`. Never overwrites.
pub async fn api_uningested_job(
    RequireMcr(principal): RequireMcr,
    AxumPath(job_id): AxumPath<i64>,
    State(state): State<AppState>,
) -> ApiResult<(StatusCode, Json<serde_json::Value>)> {
    use omni_broadcast::ingest::{KeptWhy, UningestOutcome as U};
    let watchfolder = current_watchfolder(&state).await;
    let late = late_uningest(&state, &principal, job_id);
    let outcome = omni_broadcast::ingest::unmark_ingested(&state.repo, job_id, &principal.audit_label(), &watchfolder, late)
        .await
        .map_err(internal_error("Could not take back the mark."))?;
    let (kind, at) = match outcome {
        U::MovedBack { to } => ("moved_back", file_name_of(&to)),
        U::ClearedLeftInPlace { at, .. } => ("left", shown_path(&at)),
        U::Kept { at, why } => {
            let at = shown_path(&at);
            let message = match why {
                KeptWhy::NameTaken => format!(
                    "Το αρχείο μένει στο {at}: στον φάκελο υπάρχει ήδη αρχείο με το ίδιο όνομα. Η σήμανση ingest μένει."
                ),
                KeptWhy::Outside => format!(
                    "Το αρχείο μένει στο {at}: η ρύθμιση του φακέλου παράδοσης άλλαξε. Η σήμανση ingest μένει."
                ),
            };
            return Err(ApiError::new(StatusCode::CONFLICT, "KEPT", message));
        }
        U::MovedBackJobChanged { to } => {
            refresh_after_ingest(&state, job_id);
            return Err(ApiError::new(
                StatusCode::CONFLICT,
                "JOB_CHANGED",
                format!(
                    "Το αρχείο γύρισε στο {}, αλλά στο μεταξύ η εργασία ξεκίνησε ξανά («Νέα λήψη»).",
                    shown_path(&to)
                ),
            ));
        }
        U::Failed(_) => return Err(ingest_failed()),
        U::Pending => {
            return Ok((StatusCode::ACCEPTED, Json(serde_json::json!({ "status": "pending", "message": INGEST_PENDING }))));
        }
        U::NotIngested => {
            return Err(ApiError::new(
                StatusCode::CONFLICT,
                "NOT_INGESTED",
                "Αυτό το βίντεο δεν είναι σημειωμένο ως ingest.",
            ))
        }
        U::Busy => return Err(ingest_busy()),
        U::InUse(why) => return Err(ingest_in_use(job_id, &why)),
        U::Unreachable(why) => return Err(ingest_unreachable(job_id, &why)),
    };
    after_ingest_change(&state, &principal, job_id, "ingest undone");
    let mut answer = serde_json::json!({ "status": "ok", "kind": kind, "at": at });
    if ingest_copy::copy_stays(&state, job_id) {
        answer["copied"] = serde_json::json!(true);
    }
    Ok((StatusCode::OK, Json(answer)))
}

#[derive(Deserialize)]
pub struct MailIngestPayload {
    key: String,
    /// `copy`: the desk knows that «Ingest στο Dalet» is on (P27.1).
    #[serde(default)]
    mode: Option<String>,
}

/// «Έγινε ingest (n)» on a mail: every shown video of it the system
/// delivered and MCR has not marked yet, one after the other. Each job
/// answers for itself: its `kind`, or the `code` and `message` of its refusal.
pub async fn api_mail_ingested(
    RequireMcr(principal): RequireMcr,
    State(state): State<AppState>,
    Json(payload): Json<MailIngestPayload>,
) -> JsonResult {
    let target = ingest_copy::target_for(&state, payload.mode.as_deref()).await?;
    let key = payload.key.trim();
    state
        .repo
        .get_processed_mail(key)
        .map_err(internal_error("Could not read the mail."))?
        .ok_or_else(ApiError::not_found)?;
    let ids = state.repo.mail_ingest_jobs(key).map_err(internal_error("Could not read the mail's videos."))?;
    if let Some(target) = target {
        let jobs = ingest_copy::press_mail(&state, &principal, ids, &target).await;
        return Ok(Json(serde_json::json!({ "status": "ok", "jobs": jobs })));
    }
    let watchfolder = current_watchfolder(&state).await;
    let mut jobs = Vec::with_capacity(ids.len());
    for id in ids {
        let late = late_ingest(&state, &principal, id);
        let outcome = omni_broadcast::ingest::mark_ingested(&state.repo, id, &principal.audit_label(), &watchfolder, late).await;
        let answer = match outcome {
            Ok(o) => ingest_answer(o, id),
            Err(e) => {
                tracing::warn!("Job #{id}: «Έγινε ingest» of its mail failed: {e:#}");
                Err(ApiError::internal("Could not mark the video as ingested."))
            }
        };
        jobs.push(match answer {
            Ok(("pending", _)) => serde_json::json!({ "id": id, "kind": "pending", "message": INGEST_PENDING }),
            Ok((kind, name)) => {
                after_ingest_change(&state, &principal, id, "ingest done");
                serde_json::json!({ "id": id, "kind": kind, "name": name })
            }
            Err(e) => serde_json::json!({ "id": id, "code": e.code, "message": e.message }),
        });
    }
    Ok(Json(serde_json::json!({ "status": "ok", "jobs": jobs })))
}

/// Record who did a destructive thing.
///
/// An allowlisted client logs as `open-mcr <ip>` — less than a name, but it is
/// the truth about what we know, and "unknown" in an audit row is worse than a
/// narrow fact.
pub(crate) fn audit_action(state: &AppState, principal: &Principal, message: &str) {
    let _ = state.repo.log_audit(
        "INFO",
        "MCR",
        &format!("{} — by {}", message, principal.audit_label()),
    );
}

// ==========================================
// Journalists API
// ==========================================

pub async fn api_get_journalists(
    RequireMcr(_): RequireMcr,
    State(state): State<AppState>,
) -> JsonResult {
    let list = state
        .repo
        .list_journalists()
        .map_err(internal_error("Could not read the journalist roster."))?;
    Ok(Json(serde_json::json!({ "journalists": list })))
}

#[derive(Deserialize)]
pub struct CreateJournalistPayload {
    surname: String,
    full_name: String,
    emails: Vec<String>,
    priority: Option<i32>,
    /// Parser aliases (plan P4.3). Absent leaves the stored ones untouched.
    aliases: Option<Vec<String>>,
}

pub async fn api_save_journalist(
    RequireMcr(principal): RequireMcr,
    State(state): State<AppState>,
    Json(payload): Json<CreateJournalistPayload>,
) -> JsonResult {
    let surname = sanitize_token(&payload.surname, "");
    if surname.is_empty() {
        return Err(ApiError::bad_request("Το επώνυμο είναι υποχρεωτικό."));
    }
    if payload.emails.len() > 20 {
        return Err(ApiError::bad_request("Έως 20 διευθύνσεις ανά δημοσιογράφο."));
    }
    if let Some(aliases) = &payload.aliases {
        if aliases.len() > 30 || aliases.iter().any(|a| a.chars().count() > 40) {
            return Err(ApiError::bad_request("At most 30 aliases of 40 characters each."));
        }
    }
    state
        .repo
        .save_journalist(
            &surname,
            payload.full_name.trim(),
            &payload.emails,
            payload.priority.unwrap_or(0).clamp(-100, 100),
        )
        .map_err(internal_error("Could not save the journalist."))?;
    if let Some(aliases) = &payload.aliases {
        state
            .repo
            .set_journalist_aliases(&surname, aliases)
            .map_err(internal_error("Could not save the journalist's aliases."))?;
    }
    audit_action(&state, &principal, &format!("Journalist {surname} saved"));
    Ok(Json(serde_json::json!({ "status": "ok" })))
}

pub async fn api_delete_journalist(
    RequireMcr(principal): RequireMcr,
    AxumPath(surname): AxumPath<String>,
    State(state): State<AppState>,
) -> JsonResult {
    if surname.trim().eq_ignore_ascii_case("MCR") {
        // MCR is structural: the parser assigns it to everything it cannot
        // resolve and delivery uses it as a folder name.
        return Err(ApiError::bad_request(
            "MCR is the fallback destination and cannot be removed.",
        ));
    }
    state
        .repo
        .backup_taxonomy("before-delete")
        .and_then(|_| state.repo.delete_journalist(&surname))
        .map_err(internal_error("Could not delete the journalist."))?;
    audit_action(&state, &principal, &format!("Journalist {surname} deleted"));
    Ok(Json(serde_json::json!({ "status": "ok" })))
}

// ==========================================
// Taxonomy: groups and membership (plan P4.20)
// ==========================================

/// The groups, for the MCR label and filter and the admin editor. Group
/// names and descriptions are newsroom vocabulary, not personal data.
pub async fn api_get_groups(RequireMcr(_): RequireMcr, State(state): State<AppState>) -> JsonResult {
    let groups = state
        .repo
        .list_groups()
        .map_err(internal_error("Could not read the groups."))?;
    Ok(Json(serde_json::json!({ "groups": groups })))
}

/// Create or update one group. Admin: groups shape what the LLM is told.
pub async fn api_save_group(
    RequireAdmin(admin): RequireAdmin,
    State(state): State<AppState>,
    Json(group): Json<omni_core::taxonomy::Group>,
) -> JsonResult {
    let group = group.normalized();
    group.validate().map_err(ApiError::bad_request)?;
    let saved = state
        .repo
        .save_group(&group)
        .map_err(internal_error("Could not save the group."))?;
    let _ = state
        .repo
        .log_audit("INFO", "ADMIN", &format!("Group {} saved by {}", saved.code, admin.email));
    Ok(Json(serde_json::json!({ "status": "ok", "group": saved })))
}

pub async fn api_delete_group(
    RequireAdmin(admin): RequireAdmin,
    AxumPath(code): AxumPath<String>,
    State(state): State<AppState>,
) -> JsonResult {
    let removed = state
        .repo
        .backup_taxonomy("before-delete")
        .and_then(|_| state.repo.delete_group(&code))
        .map_err(internal_error("Could not delete the group."))?;
    if !removed {
        return Err(ApiError::bad_request("No such group."));
    }
    let _ = state
        .repo
        .log_audit("WARN", "ADMIN", &format!("Group {} deleted by {}", code.to_uppercase(), admin.email));
    Ok(Json(serde_json::json!({ "status": "ok" })))
}

#[derive(Deserialize)]
pub struct JournalistGroupsPayload {
    /// Group codes, the default first.
    groups: Vec<String>,
}

pub async fn api_set_journalist_groups(
    RequireAdmin(admin): RequireAdmin,
    AxumPath(surname): AxumPath<String>,
    State(state): State<AppState>,
    Json(payload): Json<JournalistGroupsPayload>,
) -> JsonResult {
    if payload.groups.len() > 20 {
        return Err(ApiError::bad_request("At most 20 groups per person."));
    }
    let known: Vec<String> = state
        .repo
        .list_groups()
        .map_err(internal_error("Could not read the groups."))?
        .into_iter()
        .map(|g| g.code)
        .collect();
    let codes: Vec<String> = payload.groups.iter().map(|g| g.trim().to_uppercase()).filter(|g| !g.is_empty()).collect();
    if let Some(unknown) = codes.iter().find(|c| !known.contains(c)) {
        return Err(ApiError::bad_request(format!("No group {unknown}.")));
    }
    let surname = surname.trim().to_uppercase();
    if !state
        .repo
        .list_journalists()
        .map_err(internal_error("Could not read the roster."))?
        .iter()
        .any(|j| j.surname == surname)
    {
        return Err(ApiError::bad_request("No such journalist."));
    }
    state
        .repo
        .set_journalist_groups(&surname, &codes)
        .map_err(internal_error("Could not save the groups."))?;
    let _ = state.repo.log_audit(
        "INFO",
        "ADMIN",
        &format!("Groups of {surname} set to [{}] by {}", codes.join(", "), admin.email),
    );
    Ok(Json(serde_json::json!({ "status": "ok" })))
}

/// Taxonomy backups, newest first (plan P4.27).
pub async fn api_admin_taxonomy_backups(RequireAdmin(_): RequireAdmin, State(state): State<AppState>) -> JsonResult {
    let backups = state
        .repo
        .list_taxonomy_backups()
        .map_err(internal_error("Could not list the backups."))?;
    Ok(Json(serde_json::json!({
        "backups": backups,
        "kept": omni_core::repository::TAXONOMY_BACKUPS_KEPT,
    })))
}

pub async fn api_admin_taxonomy_backup_now(RequireAdmin(admin): RequireAdmin, State(state): State<AppState>) -> JsonResult {
    let b = state
        .repo
        .backup_taxonomy("manual")
        .map_err(internal_error("Could not write the backup."))?;
    let _ = state.repo.log_audit("INFO", "ADMIN", &format!("Taxonomy backed up by {}: {}", admin.email, b.name));
    Ok(Json(serde_json::json!({ "status": "ok", "backup": b })))
}

/// One backup, for download.
pub async fn api_admin_taxonomy_backup_get(
    RequireAdmin(_): RequireAdmin,
    AxumPath(name): AxumPath<String>,
    State(state): State<AppState>,
) -> JsonResult {
    let t = state
        .repo
        .read_taxonomy_backup(&name)
        .map_err(|_| ApiError::bad_request("No such backup."))?;
    Ok(Json(serde_json::json!(t)))
}

pub async fn api_admin_taxonomy_backup_restore(
    RequireAdmin(admin): RequireAdmin,
    AxumPath(name): AxumPath<String>,
    State(state): State<AppState>,
) -> JsonResult {
    if state.repo.read_taxonomy_backup(&name).is_err() {
        return Err(ApiError::bad_request("No such backup."));
    }
    let report = state
        .repo
        .restore_taxonomy_backup(&name)
        .map_err(internal_error("Could not restore the backup."))?;
    let _ = state.repo.log_audit(
        "WARN",
        "ADMIN",
        &format!("Taxonomy restored from {name} by {} (the state before was backed up)", admin.email),
    );
    Ok(Json(serde_json::json!({ "status": "ok", "report": report })))
}

/// taxonomy.json, for download. Admin only: it lists staff and addresses.
pub async fn api_admin_export_taxonomy(RequireAdmin(_): RequireAdmin, State(state): State<AppState>) -> JsonResult {
    let t = state
        .repo
        .export_taxonomy()
        .map_err(internal_error("Could not export the taxonomy."))?;
    Ok(Json(serde_json::json!(t)))
}

#[derive(Deserialize)]
pub struct ImportTaxonomyPayload {
    taxonomy: omni_core::taxonomy::Taxonomy,
    /// Also delete groups and people the file does not list.
    #[serde(default)]
    replace: bool,
}

const NOT_A_TAXONOMY: &str = "The file is not a taxonomy export (it needs \"groups\" and \"people\"). A plain list of \
     journalists ([{\"surname\": …, \"full_name\": …, \"emails\": [...]}] or a CSV file) can be imported with the \
     same button: it only adds people.";

/// The body as `{taxonomy, replace}`, or what the admin reads when the file
/// is not a taxonomy export (P18.10). axum's own refusal is plain text, which
/// the panel shows only as "the request failed"; and serde reads a struct
/// from an array too, so a top-level list would import nothing and say "ok".
fn taxonomy_payload(
    body: Result<Json<serde_json::Value>, axum::extract::rejection::JsonRejection>,
) -> Result<ImportTaxonomyPayload, ApiError> {
    use axum::extract::rejection::JsonRejection as R;
    let value = match body {
        Ok(Json(value)) => value,
        Err(rejection @ (R::JsonDataError(_) | R::JsonSyntaxError(_) | R::MissingJsonContentType(_))) => {
            return Err(ApiError::bad_request(format!("{NOT_A_TAXONOMY} Details: {}", rejection.body_text())))
        }
        Err(other) => return Err(ApiError::new(other.status(), "BAD_REQUEST", other.body_text())),
    };
    if !value.get("taxonomy").is_some_and(serde_json::Value::is_object) {
        return Err(ApiError::bad_request(NOT_A_TAXONOMY));
    }
    serde_json::from_value(value).map_err(|e| ApiError::bad_request(format!("{NOT_A_TAXONOMY} Details: {e}")))
}

/// A Greek surname in the file becomes the Latin token the slugs and the
/// journalist list use (`SFAKIOTAKI`), as the roster import makes it, so one
/// person is not stored twice under two spellings. The token is the roster's
/// `sanitize_token` form, so the wizard and the People tab give the same
/// token: a two-word or hyphenated surname («Νέα Κρήτη», `Nea Kriti`,
/// `Nea-Kriti`) becomes `NEA-KRITI` (P18.11). Any other all-Latin surname is
/// left to `Person::normalized`: `sanitize_token` would turn `MAKAKI_2` into
/// `MAKAKI-2`, another person. People refer to groups by code,
/// and groups do not name people, so nothing else needs mapping.
fn latin_surnames(mut taxonomy: omni_core::taxonomy::Taxonomy) -> omni_core::taxonomy::Taxonomy {
    for p in &mut taxonomy.people {
        let trimmed = p.surname.trim();
        if !trimmed.is_ascii() || trimmed.contains(|c: char| c.is_whitespace() || c == '-') {
            // As the roster does: a blank full name keeps the name as written.
            if p.full_name.trim().is_empty() {
                p.full_name = p.surname.trim().to_string();
            }
            p.surname = sanitize_token(&p.surname, "");
        }
    }
    taxonomy
}

pub async fn api_admin_import_taxonomy(
    RequireAdmin(admin): RequireAdmin,
    State(state): State<AppState>,
    body: Result<Json<serde_json::Value>, axum::extract::rejection::JsonRejection>,
) -> JsonResult {
    let mut payload = taxonomy_payload(body)?;
    payload.taxonomy = latin_surnames(payload.taxonomy);
    // Check first, so a mistake in the file comes back as a list the admin
    // can fix, not as "internal error".
    let known: Vec<String> = if payload.replace {
        Vec::new()
    } else {
        state
            .repo
            .list_groups()
            .map_err(internal_error("Could not read the groups."))?
            .into_iter()
            .map(|g| g.code)
            .collect()
    };
    let checked = payload
        .taxonomy
        .checked(&known)
        .map_err(|problems| ApiError::bad_request(format!("The file was not imported:\n- {}", problems.join("\n- "))))?;
    if !payload.replace {
        // `import_taxonomy` refuses these too; here they come back as a list
        // to fix, not as "internal error".
        let existing: Vec<String> = state
            .repo
            .list_journalists()
            .map_err(internal_error("Could not read the journalists."))?
            .into_iter()
            .map(|j| j.surname)
            .filter(|s| s != "MCR")
            .collect();
        let twins = omni_core::taxonomy::separator_twins(&checked.people, &existing);
        if !twins.is_empty() {
            return Err(ApiError::bad_request(format!("The file was not imported:\n- {}", twins.join("\n- "))));
        }
    }
    if payload.taxonomy.people.iter().any(|p| p.surname.trim().eq_ignore_ascii_case("MCR")) {
        return Err(ApiError::bad_request("The file was not imported: MCR is built in."));
    }
    // What was there before, so an import can be undone from the panel.
    state
        .repo
        .backup_taxonomy("before-import")
        .map_err(internal_error("Could not back up the taxonomy before importing; nothing was imported."))?;
    let report = state
        .repo
        .import_taxonomy(&payload.taxonomy, payload.replace)
        .map_err(internal_error("Could not import the taxonomy."))?;
    let _ = state.repo.log_audit(
        "WARN",
        "ADMIN",
        &format!(
            "Taxonomy imported{} by {}: {} groups and {} people saved, {} groups and {} people removed",
            if payload.replace { " (replace)" } else { "" },
            admin.email,
            report.groups_saved,
            report.people_saved,
            report.groups_removed,
            report.people_removed
        ),
    );
    Ok(Json(serde_json::json!({ "status": "ok", "report": report })))
}

// ==========================================
// Admin API
// ==========================================

pub async fn api_admin_list_users(
    RequireAdminAllowDefault(_): RequireAdminAllowDefault,
    State(state): State<AppState>,
) -> JsonResult {
    let users = state
        .repo
        .list_users()
        .map_err(internal_error("Could not read the user list."))?;
    Ok(Json(serde_json::json!({ "users": users })))
}

#[derive(Deserialize)]
pub struct CreateUserPayload {
    email: String,
    full_name: String,
    password: String,
    role: String,
    journalist_surname: Option<String>,
}

pub async fn api_admin_create_user(
    RequireAdminAllowDefault(admin): RequireAdminAllowDefault,
    State(state): State<AppState>,
    Json(payload): Json<CreateUserPayload>,
) -> JsonResult {
    validate_password(&payload.password).map_err(ApiError::bad_request)?;
    if !payload.email.contains('@') {
        return Err(ApiError::bad_request("A valid email address is required."));
    }
    let role = UserRole::from_str_lossy(&payload.role);
    let (email, password, full_name, surname, admin_email) = (
        payload.email.trim().to_string(),
        payload.password.clone(),
        payload.full_name.trim().to_string(),
        payload.journalist_surname.clone(),
        admin.email.clone(),
    );
    let id = state
        .argon(move |s| {
            let id = s
                .repo
                .create_user(&email, &password, role, &full_name, surname.as_deref())?;
            let _ = s.repo.log_audit(
                "INFO",
                "ADMIN",
                &format!("User {email} created with role {} by {admin_email}", role.as_str()),
            );
            Ok::<_, anyhow::Error>(id)
        })
        .await
        .map_err(|e| {
            tracing::error!(error = ?e, "User creation failed");
            ApiError::bad_request("Could not create the account (is the address already in use?).")
        })?;
    Ok(Json(serde_json::json!({ "status": "ok", "user_id": id })))
}

#[derive(Deserialize)]
pub struct UpdatePasswordPayload {
    password: String,
}

#[derive(Deserialize)]
pub struct UserActivePayload {
    active: bool,
}

/// Deactivate or reactivate an account (plan P2.4). A deactivated account
/// cannot sign in and its sessions end at once. The last active
/// administrator, and your own account, cannot be deactivated here: nobody
/// could administer the station afterwards.
pub async fn api_admin_set_user_active(
    RequireAdmin(admin): RequireAdmin,
    AxumPath(user_id): AxumPath<i64>,
    State(state): State<AppState>,
    Json(payload): Json<UserActivePayload>,
) -> JsonResult {
    let users = state.repo.list_users().map_err(internal_error("Could not read the accounts."))?;
    let Some(target) = users.iter().find(|u| u.id == user_id) else {
        return Err(ApiError::bad_request("No such account."));
    };
    if !payload.active {
        if target.email.eq_ignore_ascii_case(&admin.email) {
            return Err(ApiError::bad_request("You cannot deactivate your own account."));
        }
        let other_admins = users
            .iter()
            .filter(|u| u.id != user_id && u.is_active && u.role == UserRole::Admin)
            .count();
        if target.role == UserRole::Admin && other_admins == 0 {
            return Err(ApiError::bad_request("This is the last active administrator."));
        }
    }
    state
        .repo
        .set_user_active_status(user_id, payload.active)
        .map_err(internal_error("Could not change the account."))?;
    if !payload.active {
        let _ = state.repo.delete_sessions_for_user(user_id);
    }
    let _ = state.repo.log_audit(
        "WARN",
        "ADMIN",
        &format!(
            "Account {} {} by {}",
            target.email,
            if payload.active { "reactivated" } else { "deactivated" },
            admin.email
        ),
    );
    state.refresh_default_admin_blocking().await;
    Ok(Json(serde_json::json!({ "status": "ok" })))
}

pub async fn api_admin_update_password(
    RequireAdmin(admin): RequireAdmin,
    AxumPath(user_id): AxumPath<i64>,
    State(state): State<AppState>,
    Json(payload): Json<UpdatePasswordPayload>,
) -> JsonResult {
    validate_password(&payload.password).map_err(ApiError::bad_request)?;
    let (new_password, admin_email) = (payload.password.clone(), admin.email.clone());
    state
        .argon(move |s| {
            s.repo.update_user_password(user_id, &new_password)?;
            let _ = s.repo.log_audit(
                "WARN",
                "ADMIN",
                &format!("Password for user #{user_id} reset by {admin_email}"),
            );
            s.refresh_default_admin();
            Ok::<_, anyhow::Error>(())
        })
        .await
        .map_err(internal_error("Could not update the password."))?;
    Ok(Json(serde_json::json!({ "status": "ok" })))
}

#[derive(Deserialize)]
pub struct PurgePayload {
    older_than_days: i64,
}

pub async fn api_admin_purge(
    RequireAdmin(admin): RequireAdmin,
    State(state): State<AppState>,
    Json(payload): Json<PurgePayload>,
) -> JsonResult {
    if payload.older_than_days < 1 {
        return Err(ApiError::bad_request(
            "Choose a retention window of at least one day.",
        ));
    }
    // Off the async threads: the batched purge may wait on the busy timeout.
    let repo = state.repo.clone();
    let days = payload.older_than_days;
    let (count, error) = tokio::task::spawn_blocking(move || repo.purge_completed_jobs(days))
        .await
        .map_err(anyhow::Error::from)
        .map_err(internal_error("Could not purge the archive."))?;
    // Each batch commits on its own: the jobs already purged before a failing
    // batch still get their audit row.
    if count > 0 || error.is_none() {
        let _ = state.repo.log_audit(
            "WARN",
            "ADMIN",
            &format!(
                "{} purged {} completed jobs older than {} days{}",
                admin.email,
                count,
                payload.older_than_days,
                if error.is_some() { " before the purge failed" } else { "" }
            ),
        );
    }
    if let Some(e) = error {
        return Err(internal_error("Could not purge the archive.")(e));
    }
    Ok(Json(
        serde_json::json!({ "status": "ok", "purged_count": count }),
    ))
}

pub async fn api_admin_vacuum(
    RequireAdmin(_): RequireAdmin,
    State(state): State<AppState>,
) -> JsonResult {
    // Off the async threads (P11.13): a VACUUM of a large database takes
    // minutes, and the rest of the panel must keep answering meanwhile. Only
    // while no job runs (P17.21): no heartbeat may wait on its write lock.
    match omni_core::maintenance::vacuum_when_idle(&state.repo, &state.update_gate)
        .await
        .map_err(internal_error("Could not compact the database."))?
    {
        omni_core::maintenance::Vacuum::Done => Ok(Json(serde_json::json!({ "status": "ok" }))),
        omni_core::maintenance::Vacuum::JobsRunning => Err(ApiError::new(
            StatusCode::CONFLICT,
            "JOBS_RUNNING",
            "Τρέχουν εργασίες· η συμπίεση της βάσης γίνεται μόνο όταν δεν τρέχει καμία. Δοκιμάστε ξανά αργότερα.",
        )),
    }
}

pub async fn api_admin_dependencies(
    RequireAdmin(_): RequireAdmin,
    State(state): State<AppState>,
) -> JsonResult {
    let channel = state.config.read().await.ytdl_channel.clone();
    let dep_mgr = DependencyManager::new(crate::admin_tools::tool_bin_dir(&state).await);
    // The lookup's errors carry no URL (`without_url`), so logging them is safe.
    let (update_avail, remote_ver, local_ver) = dep_mgr.check_ytdl_update(&channel).await.unwrap_or_else(|e| {
        tracing::warn!("yt-dlp update check failed: {e:#}");
        (false, "Unknown".into(), "Unknown".into())
    });

    Ok(Json(serde_json::json!({
        "ytdl_update_available": update_avail,
        "ytdl_remote": remote_ver,
        "ytdl_installed": local_ver
    })))
}

pub async fn api_admin_update_ytdl(
    RequireAdmin(admin): RequireAdmin,
    State(state): State<AppState>,
) -> JsonResult {
    crate::admin_tools::refuse_during_startup_checks(&state)?;
    let channel = state.config.read().await.ytdl_channel.clone();
    let dep_mgr = DependencyManager::new(crate::admin_tools::tool_bin_dir(&state).await);
    // The same swap lock as the nightly task and the toolchain card: stage under it, pause
    // only around the rename, and no other swapper can reopen the gate meanwhile.
    let mut locks = crate::admin_tools::lock_swaps(&state).await;
    dep_mgr.stage_ytdl(&channel).await.map_err(|e| {
        tracing::error!(error = ?e, "yt-dlp update failed");
        ApiError::internal("yt-dlp update failed; see the log for detail.")
    })?;
    if !locks.swap.drain(crate::admin_tools::LEGACY_DRAIN).await {
        dep_mgr.discard_staged_ytdl();
        return Err(ApiError::new(
            axum::http::StatusCode::CONFLICT,
            "BUSY",
            "Jobs are still running; try again when they have finished.",
        ));
    }
    let path = dep_mgr.apply_staged_ytdl().map_err(|e| {
        dep_mgr.discard_staged_ytdl();
        tracing::error!(error = ?e, "yt-dlp update failed");
        ApiError::internal("yt-dlp update failed; see the log for detail.")
    })?;
    dep_mgr.forget_ytdl_postponed();
    drop(locks);
    let _ = state.repo.log_audit(
        "INFO",
        "ADMIN",
        &format!("{} updated yt-dlp ({} channel)", admin.email, channel),
    );
    state.tools_changed();
    Ok(Json(
        serde_json::json!({ "status": "ok", "path": path.to_string_lossy() }),
    ))
}

/// Put the previous yt-dlp build back (plan P2.9).
///
/// A yt-dlp release that breaks an extractor is an ordinary event, and before
/// this the newsroom's only recourse was finding the old executable by hand
/// while the queue filled up.
pub async fn api_admin_rollback_ytdl(
    RequireAdmin(admin): RequireAdmin,
    State(state): State<AppState>,
) -> JsonResult {
    crate::admin_tools::refuse_during_startup_checks(&state)?;
    let dep_mgr = DependencyManager::new(crate::admin_tools::tool_bin_dir(&state).await);
    let mut locks = crate::admin_tools::lock_swaps(&state).await;
    if !locks.swap.drain(crate::admin_tools::LEGACY_DRAIN).await {
        return Err(ApiError::new(
            axum::http::StatusCode::CONFLICT,
            "BUSY",
            "Jobs are still running; try again when they have finished.",
        ));
    }
    let path = dep_mgr.rollback_ytdl().map_err(|e| {
        tracing::error!(error = ?e, "yt-dlp rollback failed");
        ApiError::bad_request(e.to_string())
    })?;
    let _ = state.repo.log_audit(
        "WARN",
        "ADMIN",
        &format!("{} rolled yt-dlp back to the previous build", admin.email),
    );
    Ok(Json(
        serde_json::json!({ "status": "ok", "path": path.to_string_lossy() }),
    ))
}

/// The maintenance schedule and how each task last went (plan P6.6).
pub async fn api_admin_maintenance(
    RequireAdmin(_): RequireAdmin,
    State(state): State<AppState>,
) -> JsonResult {
    let specs = omni_core::scheduler::default_tasks();
    let tasks = state
        .repo
        .list_scheduled_tasks(&specs)
        .map_err(internal_error("Could not read the maintenance schedule."))?;
    Ok(Json(serde_json::json!({ "tasks": tasks })))
}

/// Bring a task's next run forward to now — the panel's "Run now".
///
/// It does not run the task inline: the scheduler owns execution, so a task
/// cannot end up running twice concurrently because someone clicked while it
/// was already due. The next tick picks it up, within a minute.
pub async fn api_admin_run_task(
    RequireAdmin(admin): RequireAdmin,
    AxumPath(name): AxumPath<String>,
    State(state): State<AppState>,
) -> JsonResult {
    let specs = omni_core::scheduler::default_tasks();
    if !specs.iter().any(|s| s.name == name) {
        return Err(ApiError::bad_request(format!("Unknown task `{name}`.")));
    }

    let scheduled = state
        .repo
        .run_task_now(&name)
        .map_err(internal_error("Could not schedule the task."))?;
    if !scheduled {
        return Err(ApiError::not_found());
    }

    let _ = state.repo.log_audit(
        "INFO",
        "ADMIN",
        &format!("{} requested maintenance task `{name}`", admin.email),
    );
    Ok(Json(serde_json::json!({
        "status": "ok",
        "message": "Scheduled; it will start within a minute."
    })))
}

// ==========================================
// Self-check (plan P6.7)
// ==========================================

/// The self-check links with their last results, and the browser's state.
pub async fn api_admin_selfcheck(RequireAdmin(_): RequireAdmin, State(state): State<AppState>) -> JsonResult {
    let links = state
        .repo
        .list_selfcheck_links()
        .map_err(internal_error("Could not read the self-check links."))?;
    // The recent known-good articles per news site (plan P10.4).
    let canaries: Vec<serde_json::Value> = state
        .repo
        .list_canaries()
        .map_err(internal_error("Could not read the site canaries."))?
        .into_iter()
        .map(|c| {
            serde_json::json!({
                "domain": c.domain,
                "url": c.url,
                "last_ok": c.last_ok,
                "last_checked_at": c.last_checked_at,
                "last_detail": c.last_detail,
            })
        })
        .collect();
    // The overnight self-heal runs of the last 30 days (plan P10.14).
    let selfheal: Vec<serde_json::Value> = state
        .repo
        .selfheal_since(chrono::Utc::now() - chrono::Duration::days(omni_core::repository::SELFHEAL_KEEP_DAYS))
        .map_err(internal_error("Could not read the self-heal reports."))?
        .into_iter()
        .map(|r| {
            serde_json::json!({
                "domain": r.domain,
                "at": r.at,
                "outcome": r.outcome,
                "origin": r.origin,
                "pages": r.pages,
            })
        })
        .collect();
    let checks = state.health.all();
    Ok(Json(serde_json::json!({
        "links": links,
        "canaries": canaries,
        "selfheal": selfheal,
        "summary": checks.get(omni_core::health::checks::SELFCHECK),
        "browser": checks.get(omni_core::health::checks::BROWSER),
    })))
}

#[derive(Deserialize)]
pub struct SelfcheckLinkPayload {
    label: String,
    url: String,
}

pub async fn api_admin_selfcheck_add(
    RequireAdmin(admin): RequireAdmin,
    State(state): State<AppState>,
    Json(payload): Json<SelfcheckLinkPayload>,
) -> JsonResult {
    let url = payload.url.trim();
    let label: String = payload.label.trim().chars().take(80).collect();
    if !is_submittable_url(url) {
        return Err(ApiError::bad_request("Enter an http:// or https:// link."));
    }
    if label.is_empty() {
        return Err(ApiError::bad_request("Give the link a name, such as \"Instagram reel\"."));
    }
    let id = state
        .repo
        .add_selfcheck_link(&label, url)
        .map_err(|e| ApiError::bad_request(e.to_string()))?;
    let _ = state.repo.log_audit("INFO", "ADMIN", &format!("{} added self-check link {label}: {url}", admin.email));
    Ok(Json(serde_json::json!({ "status": "ok", "id": id })))
}

pub async fn api_admin_selfcheck_delete(
    RequireAdmin(admin): RequireAdmin,
    AxumPath(id): AxumPath<i64>,
    State(state): State<AppState>,
) -> JsonResult {
    let removed = state
        .repo
        .delete_selfcheck_link(id)
        .map_err(internal_error("Could not remove the link."))?;
    if !removed {
        return Err(ApiError::not_found());
    }
    let _ = state.repo.log_audit("INFO", "ADMIN", &format!("{} removed self-check link #{id}", admin.email));
    Ok(Json(serde_json::json!({ "status": "ok" })))
}

// ==========================================
// Secrets API (plan P2.6)
// ==========================================

/// Which secrets are configured — **never their values**.
///
/// There is deliberately no read route. An admin session that has been taken
/// over can overwrite the mailbox password (which is loud: mail ingest stops)
/// but cannot walk away with it.
pub async fn api_secrets_status(
    RequireAdmin(_): RequireAdmin,
    State(state): State<AppState>,
) -> JsonResult {
    // The `secrets` line follows the store when the card is opened (P17.9b): a
    // store held for a moment at start, or reset or set from the command line,
    // turns green here without a save or a restart.
    state.health.set_if_changed(omni_core::health::checks::SECRETS, state.secrets.check());
    Ok(Json(serde_json::json!({ "secrets": state.secrets.status() })))
}

#[derive(Deserialize)]
pub struct SetSecretPayload {
    key: String,
    value: String,
}

/// Write a secret (an empty value clears it) and refresh the `secrets` health
/// line, so a store that was reset and filled again goes green without a
/// restart (P17.9b). A store that cannot be opened is not written, and the
/// admin is told why in the store's own words, which name no secret; any
/// other failure answers `failed`. Every handler that writes a secret uses it.
pub(crate) fn save_secret(state: &AppState, key: &str, value: &str, failed: &'static str) -> Result<(), ApiError> {
    match state.secrets.set(key, value) {
        Ok(()) => {
            state.health.set_if_changed(omni_core::health::checks::SECRETS, state.secrets.check());
            Ok(())
        }
        Err(e) => match omni_core::secrets::unreadable_store_message(&e) {
            Some(why) => {
                tracing::error!(error = ?e, "{}", failed);
                // Its own code: a Greek page shows its Greek text, not the
                // generic one it gives every INTERNAL error (app.js `api()`).
                Err(ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, "SECRET_STORE_UNREADABLE", why))
            }
            None => Err(internal_error(failed)(e)),
        },
    }
}

pub async fn api_secrets_set(
    RequireAdmin(admin): RequireAdmin,
    State(state): State<AppState>,
    Json(payload): Json<SetSecretPayload>,
) -> JsonResult {
    if !omni_core::secrets::keys::ALL.contains(&payload.key.as_str()) {
        // Only the known keys, so a typo cannot quietly write a secret that
        // nothing will ever read.
        return Err(ApiError::bad_request(format!(
            "Unknown secret `{}`.",
            payload.key
        )));
    }

    save_secret(&state, &payload.key, payload.value.trim(), "Could not store the secret.")?;

    // The key is logged; the value is not, and never will be.
    let _ = state.repo.log_audit(
        "WARN",
        "ADMIN",
        &format!(
            "Secret `{}` {} by {}",
            payload.key,
            if payload.value.trim().is_empty() { "cleared" } else { "updated" },
            admin.email
        ),
    );

    // Mail uses its secret from the running config, so reflect the change
    // without a restart.
    if payload.key == omni_core::secrets::keys::GRAPH_CLIENT_SECRET {
        let mut cfg = state.config.write().await;
        cfg.graph.client_secret = payload.value.trim().to_string();
        // And to the watcher, which reads with its own copy from the next check (P11.11c).
        state.apply_mail_settings(&cfg.graph);
    }

    Ok(Json(serde_json::json!({ "status": "ok" })))
}

// ==========================================
// System Status & Setup API
// ==========================================

/// Public health, for an external monitor (plan P6.2).
///
/// A verdict and each check's state, and nothing else: no paths, no versions,
/// no error strings. A monitor needs to know *that* something is wrong and who
/// to page; an operator opens the panel to find out what. The route is
/// unauthenticated, so everything it says is said to anyone who can reach the
/// port.
///
/// The status code follows the verdict, because half of monitoring tools only
/// look at that: `down` answers 503 so a health check fails rather than
/// reporting a cheerful 200 with bad news in the body.
pub async fn api_health(State(state): State<AppState>) -> Response {
    let mut body = state.health.summary();
    if let Some(obj) = body.as_object_mut() {
        obj.insert(
            "version".into(),
            serde_json::Value::String(env!("CARGO_PKG_VERSION").to_string()),
        );
        obj.insert(
            "uptime_secs".into(),
            serde_json::Value::from(state.health.uptime_secs()),
        );
    }

    let code = match state.health.overall() {
        omni_core::health::Health::Down => StatusCode::SERVICE_UNAVAILABLE,
        _ => StatusCode::OK,
    };
    (code, Json(body)).into_response()
}

/// One site whose login wall holds jobs in review (P11.12).
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct LoginWaitSite {
    /// The jar domain (`x.com`), never an address.
    pub site: String,
    pub count: usize,
    /// What the site's jar lacks: `missing`, `expired` or `failed`.
    pub jar: omni_core::cookies::JarWant,
    pub newest_job_id: i64,
    pub newest_slug: String,
    pub newest_at: Option<chrono::DateTime<chrono::Utc>>,
}

/// The jobs in review behind a login wall, per site whose jar is missing,
/// expired or failed its last test, the most jobs first (P11.12). `jobs` come
/// newest first. A job whose site the link does not tell (a news article's
/// embedded player) and a site whose jar looks usable are left out.
pub fn login_waits(
    jobs: &[omni_core::repository::LoginWallJob],
    jars: &[omni_core::cookies::CookieJarInfo],
    now: chrono::DateTime<chrono::Utc>,
) -> Vec<LoginWaitSite> {
    let jar_of = |d: &str| jars.iter().find(|j| j.domain == d);
    let mut sites: Vec<LoginWaitSite> = Vec::new();
    for job in jobs {
        let Some((site, _)) = omni_broadcast::errors::login_wall_site(&job.url, |d| jar_of(d).is_some()) else {
            continue;
        };
        let Some(want) = omni_core::cookies::jar_want(jar_of(&site), now) else {
            continue;
        };
        match sites.iter_mut().find(|s| s.site == site) {
            Some(s) => s.count += 1,
            None => sites.push(LoginWaitSite {
                site,
                count: 1,
                jar: want,
                newest_job_id: job.id,
                newest_slug: job.slug.clone(),
                newest_at: job.created_at,
            }),
        }
    }
    sites.sort_by(|a, b| b.count.cmp(&a.count).then_with(|| a.site.cmp(&b.site)));
    sites
}

/// The desk's «N βίντεο περιμένουν σύνδεση στο site» card (P11.12): jobs in
/// review behind a login wall, per site whose jar is missing, expired or
/// failed. Sites and slugs only, never an address or a cookie.
pub async fn api_login_waits(RequireMcr(_): RequireMcr, State(state): State<AppState>) -> JsonResult {
    let jobs = state.repo.login_wall_jobs().map_err(internal_error("Could not read the jobs in review."))?;
    let jars = state.repo.list_cookie_jars().map_err(internal_error("Could not read the cookie jars."))?;
    let sites = login_waits(&jobs, &jars, chrono::Utc::now());
    let total: usize = sites.iter().map(|s| s.count).sum();
    Ok(Json(serde_json::json!({ "total": total, "sites": sites })))
}

/// The full picture, for the MCR panel (plan P6.2, defect W-09).
///
/// This replaces two hardcoded string literals — `mail_status: "Active"` and
/// `llm_status: "Ready"` — that were true when they were written and never
/// checked again. A panel that reports a healthy mailbox while the mailbox is
/// refusing the password is worse than a panel that reports nothing, because an
/// operator who trusts it stops looking there.
pub async fn api_system_status(
    RequireMcr(_): RequireMcr,
    State(state): State<AppState>,
) -> Json<serde_json::Value> {
    use omni_core::disk_watch::Volume;
    use omni_core::selftest::BYTES_PER_GB;

    let (watchfolder, bin_dir, llm_model, ingest_copy) = {
        let cfg = state.config.read().await;
        (
            cfg.watchfolder_path.clone(),
            cfg.bin_dir.clone(),
            cfg.llm.model.clone(),
            cfg.experimental.ingest_copy_enabled,
        )
    };

    // The sampler's last figures (P17.12): every desk polls this every 5 s,
    // and a share that hangs must not hold a runtime thread. `null` when unknown.
    let disk_of = |v: Volume| {
        state
            .disks
            .latest(v)
            .map(|(free, total)| {
                serde_json::json!({
                    "free_gb": (free as f64 / BYTES_PER_GB * 10.0).round() / 10.0,
                    "total_gb": (total as f64 / BYTES_PER_GB * 10.0).round() / 10.0,
                })
            })
            .unwrap_or(serde_json::Value::Null)
    };

    // `null` when the count failed, never zeros: the desk alerts on a rise in
    // the review count, and zeros followed by the real count would announce
    // the whole backlog as new (P7.14).
    let queue = state.repo.queue_summary(late_after(&state).await).ok();

    let checks = state.health.all();

    // Sites that stopped giving video (P10.3); `null` when the query failed.
    let sites = state.repo.list_sites_not_healthy().ok().map(|rows| {
        rows.into_iter()
            .map(|r| {
                serde_json::json!({
                    "domain": r.domain,
                    "state": r.state.as_str(),
                    "consecutive_fail": r.consecutive_fail,
                    "state_since": r.state_since,
                    "last_code": r.last_code,
                })
            })
            .collect::<Vec<_>>()
    });

    // What last night's self-heal found (P10.14); `null` when the query failed.
    // A host, the time, the outcome and the kind of recipe: never a page address.
    let selfheal = state.repo.selfheal_since(chrono::Utc::now() - chrono::Duration::hours(24)).ok().map(|rows| {
        rows.into_iter()
            .map(|r| serde_json::json!({ "domain": r.domain, "at": r.at, "outcome": r.outcome, "origin": r.origin }))
            .collect::<Vec<_>>()
    });

    Json(serde_json::json!({
        "status": state.health.overall().as_str(),
        "checks": checks,
        "queue": queue,
        "sites": sites,
        "selfheal": selfheal,
        // MCR's Ingest button copies into Dalet first (P27.1).
        "ingest_copy": ingest_copy,
        "disk": {
            "watchfolder": disk_of(Volume::Watchfolder),
            "temp": disk_of(Volume::Temp),
        },
        "service": {
            "version": env!("CARGO_PKG_VERSION"),
            "uptime_secs": state.health.uptime_secs(),
            "started_at": state.health.started_at(),
            "tls": state.tls_enabled,
        },
        "config": {
            "watchfolder_path": watchfolder,
            "bin_dir": bin_dir,
            "llm_model": llm_model,
        },

        // Kept so an older cached panel does not break on upgrade. Derived
        // from the real checks now, not hardcoded.
        "free_disk_gb": state
            .disks
            .free(Volume::Watchfolder)
            .map(|free| free as f64 / BYTES_PER_GB)
            .unwrap_or(0.0),
        "mail_status": legacy_label(&state, omni_core::health::checks::MAIL),
        "llm_status": legacy_label(&state, omni_core::health::checks::LLM),
    }))
}

/// The old two-word status strings, derived from the real check.
fn legacy_label(state: &AppState, check: &str) -> &'static str {
    match state.health.get(check).map(|c| c.state) {
        Some(omni_core::health::Health::Ok) => "Active",
        Some(omni_core::health::Health::Degraded) => "Degraded",
        Some(omni_core::health::Health::Down) => "Down",
        None => "Unknown",
    }
}

pub async fn api_system_logs(
    RequireAdmin(_): RequireAdmin,
    State(state): State<AppState>,
) -> JsonResult {
    let logs = state
        .repo
        .get_recent_audit_logs(50)
        .map_err(internal_error("Could not read the log."))?;
    Ok(Json(serde_json::json!({ "logs": logs })))
}

#[derive(Deserialize, Default)]
#[serde(default)]
pub struct TestEmailPayload {
    tenant_id: String,
    client_id: String,
    mailbox: String,
    /// Blank: test with the stored secret, which is then only ever paired
    /// with the stored tenant and client id, never with typed-in ones.
    client_secret: String,
}

/// Test the Graph mailbox (plan P4.7): sign in and read the inbox.
///
/// Admin-only: unauthenticated, this was a credential oracle — point it at the
/// station's mailbox and the response distinguishes a right password from a
/// wrong one, for free, from anywhere on the LAN.
pub async fn api_test_email(
    RequireAdmin(_): RequireAdmin,
    State(state): State<AppState>,
    Json(payload): Json<TestEmailPayload>,
) -> JsonResult {
    let saved = state.config.read().await.graph.clone();
    let pick = |typed: &str, saved: &str| {
        let typed = typed.trim();
        if typed.is_empty() { saved.to_string() } else { typed.to_string() }
    };
    let mut cfg = saved.clone();
    cfg.mailbox = pick(&payload.mailbox, &saved.mailbox);
    if !payload.client_secret.trim().is_empty() {
        cfg.tenant_id = pick(&payload.tenant_id, &saved.tenant_id);
        cfg.client_id = pick(&payload.client_id, &saved.client_id);
        cfg.client_secret = payload.client_secret.trim().to_string();
    }
    match omni_email::graph::GraphMailSource::new(cfg).test_access().await {
        Ok(detail) => Ok(Json(serde_json::json!({ "status": "ok", "detail": detail }))),
        Err(e) => Err(ApiError::bad_request(e.to_string())),
    }
}

// ==========================================
// MCR mail view (plan P7.8)
// ==========================================

#[derive(Deserialize)]
pub struct MailsQuery {
    #[serde(default)]
    filter: omni_email::inbox::InboxFilter,
    q: Option<String>,
    page: Option<usize>,
    per_page: Option<usize>,
    /// `mail:<Message-ID>` or `manual:<id>`: return the page that holds it.
    focus: Option<String>,
}

/// The days the mail text is kept, and the window of the shared build (P17.32):
/// at least the two days the settlements need.
async fn mail_window(state: &AppState) -> (i64, i64) {
    let days = state.config.read().await.mail_text_retention_days.clamp(1, 3650);
    (days, days.max(2))
}

/// Recent emails (and links added by hand) with whether all their videos
/// have ended (plan P5.4). The desk polls this on every tab and chimes for
/// an entry that turned settled. Two days back: what is still in play.
/// Read from the Email tab's shared build (P17.32).
pub async fn api_get_mail_settlements(RequireMcr(_): RequireMcr, State(state): State<AppState>) -> JsonResult {
    let (_, window) = mail_window(&state).await;
    let parser = state.config.read().await.parser.clone();
    let all = state.inbox.get(&state.repo, window, &parser).await.map_err(internal_error("Could not read the mail list."))?;
    let now = chrono::Utc::now();
    let since = now - chrono::Duration::days(2);
    // Each entry says whether it is the desk's today's (P19.7a), by the Attention chip's rule.
    let today = omni_core::timestamps::desk_today_since(now);
    Ok(Json(serde_json::json!({ "entries": omni_email::inbox::settlements_at(&all, since, today) })))
}

/// One page of the mail view's list: handled mail and links added by hand,
/// newest first, within the days the mail text is kept.
pub async fn api_get_mails(
    RequireMcr(_): RequireMcr,
    Query(query): Query<MailsQuery>,
    State(state): State<AppState>,
) -> JsonResult {
    let (days, window) = mail_window(&state).await;
    // The parser's settings now: the list counts each mail's links still worth a look (P19.2).
    let parser = state.config.read().await.parser.clone();
    let all = state.inbox.get(&state.repo, window, &parser).await.map_err(internal_error("Could not read the mail list."))?;
    let now = chrono::Utc::now();
    let since = now - chrono::Duration::days(days);
    // The Attention chip's today split (P19.7a): one start for the whole page.
    let today = omni_core::timestamps::desk_today_since(now);
    let entries = crate::inbox_cache::received_since(&all, since);
    let page = omni_email::inbox::page_with_focus(
        entries,
        query.filter,
        query.q.as_deref().unwrap_or(""),
        query.page.unwrap_or(1),
        query.per_page.unwrap_or(20),
        query.focus.as_deref(),
        today,
    );

    // Who added a link by hand, by name.
    let names: HashMap<i64, String> = if page.entries.iter().any(|e| e.added_by.is_some()) {
        state
            .repo
            .list_users()
            .map_err(internal_error("Could not read the mail list."))?
            .into_iter()
            .map(|u| (u.id, u.full_name))
            .collect()
    } else {
        HashMap::new()
    };
    let entries: Vec<serde_json::Value> = page
        .entries
        .iter()
        .map(|e| {
            let mut v = serde_json::to_value(e).unwrap_or_default();
            if let Some(name) = e.added_by.and_then(|id| names.get(&id)) {
                v["added_by_name"] = serde_json::Value::String(name.clone());
            }
            v
        })
        .collect();
    let job_counts = state.repo.job_counts(late_after(&state).await).map_err(internal_error("Could not count the jobs."))?;
    Ok(Json(serde_json::json!({
        "entries": entries,
        "total": page.total,
        "page": page.page,
        "per_page": page.per_page,
        "pages": page.pages,
        "sections": page.sections,
        "counts": page.counts,
        "job_counts": job_counts,
        "window_days": days,
    })))
}

#[derive(Deserialize)]
pub struct MailViewQuery {
    /// `mail` (default) or `manual`.
    kind: Option<String>,
    key: String,
    /// `jobs`: only what changes while the mail is open, for the live refresh.
    parts: Option<String>,
}

/// A link added by hand, shaped as a mail whose text is the link, so the
/// desk shows it the way it shows mail.
fn manual_entry_as_mail(root: &omni_core::models::Job) -> omni_core::models::ProcessedMail {
    omni_core::models::ProcessedMail {
        internet_message_id: String::new(),
        outcome: "JOBS".into(),
        subject: Some(root.url.clone()),
        jobs_json: serde_json::json!([{
            "index_str": root.index_str,
            "slug": root.slug,
            "url": root.url,
            "status": root.status.as_str(),
            "result": { "outcome": "created", "id": root.id },
        }])
        .to_string(),
        received_at: root.created_at,
        body_text: Some(root.url.clone()),
        ..Default::default()
    }
}

/// The mail (or manual entry) `key` and its jobs.
fn load_mail(
    state: &AppState,
    kind: Option<&str>,
    key: &str,
) -> Result<(omni_core::models::ProcessedMail, Vec<omni_core::models::Job>), ApiError> {
    if kind == Some("manual") {
        let id: i64 = key.trim().parse().map_err(|_| ApiError::not_found())?;
        let jobs = state.repo.jobs_with_children(id).map_err(internal_error("Could not read the job."))?;
        let root = jobs
            .iter()
            .find(|j| j.id == id && j.email_message_id.is_none())
            .ok_or_else(ApiError::not_found)?;
        return Ok((manual_entry_as_mail(root), jobs));
    }
    let mail = state
        .repo
        .get_processed_mail(key)
        .map_err(internal_error("Could not read the mail."))?
        .ok_or_else(ApiError::not_found)?;
    let pointed_at: Vec<i64> = serde_json::from_str::<Vec<omni_email::watcher::QueuedFromMail>>(&mail.jobs_json)
        .unwrap_or_default()
        .iter()
        .map(|q| q.result.job_id())
        .collect();
    let jobs = state
        .repo
        .jobs_for_mail(&mail.internet_message_id, &pointed_at)
        .map_err(internal_error("Could not read the mail's jobs."))?;
    Ok((mail, jobs))
}

/// The videos an article offered MCR and nobody has queued yet, per job.
fn open_offers(jobs: &[omni_core::models::Job]) -> Vec<serde_json::Value> {
    jobs.iter()
        .flat_map(|j| {
            j.candidates_json
                .as_deref()
                .and_then(|c| serde_json::from_str::<Vec<omni_broadcast::article::Offered>>(c).ok())
                .unwrap_or_default()
                .into_iter()
                .filter(|o| o.queued_job_id.is_none())
                .map(move |o| serde_json::json!({ "job_id": j.id, "url": o.url, "index_str": o.index_str }))
        })
        .collect()
}

pub async fn api_get_mail_view(
    RequireMcr(_): RequireMcr,
    Query(query): Query<MailViewQuery>,
    State(state): State<AppState>,
) -> JsonResult {
    let cfg = state.config.read().await.parser.clone();
    let (mail, jobs) = load_mail(&state, query.kind.as_deref(), &query.key)?;
    let view = omni_email::mail_view::build(&mail, &jobs, &cfg);

    let by_id: HashMap<i64, &omni_core::models::Job> = jobs.iter().map(|j| (j.id, j)).collect();
    // The Email tab's cards say the place in the queue too (plan P7.19).
    let positions = state.repo.pending_positions().unwrap_or_default();
    let next_ok = next_choice_allowed(&state).await;
    let late = late_after(&state).await;
    // The held and repair details of the mail's jobs, in a few queries (P14.6).
    let extras = extras_for(&state, &jobs.iter().collect::<Vec<_>>());
    let desk_jobs: Vec<serde_json::Value> = view
        .jobs
        .iter()
        .filter_map(|p| {
            by_id.get(&p.job_id).map(|j| {
                let mut v = job_for_desk(&state.repo, j, late);
                strip_server_only(&mut v);
                v["held"] = held_for_desk(&extras, j);
                crate::clip_desk::describe(&state, &extras, j, &mut v);
                v["repair"] = repair_for_desk(&state, &extras, j, next_ok);
                if let Some(pos) = positions.get(&j.id) {
                    v["queue_position"] = serde_json::json!(pos);
                }
                v["place"] = serde_json::json!({ "link": p.link, "parent": p.parent, "shared": p.shared });
                v
            })
        })
        .collect();
    let links: Vec<serde_json::Value> = view
        .links
        .iter()
        .map(|l| serde_json::json!({ "id": l.id, "url": l.url, "role": l.role, "jobs": l.jobs, "skip": l.skip }))
        .collect();

    if query.parts.as_deref() == Some("jobs") {
        return Ok(Json(serde_json::json!({
            "jobs": desk_jobs,
            "links": links,
            "attachments": view.attachments,
            "offers": open_offers(&jobs),
            "next_index": view.next_index,
        })));
    }

    let summary = omni_email::mail_view::MailParseSummary::stored(&mail);
    let is_mail = query.kind.as_deref() != Some("manual");
    // Whether «Να το θυμάμαι για αυτή τη διεύθυνση» has anything to remember (P11.11a).
    let sender_on_roster = match mail.from_address.as_deref().filter(|a| is_mail && a.contains('@')) {
        Some(a) => state.repo.find_journalist_by_email(a).map_err(internal_error("Could not read the roster."))?.is_some(),
        None => true,
    };
    // The extra reading of a mail given up on (P11.11b): automatic once
    // (`restart`, `tool update`) or asked by a person (`person`).
    let read_again = if is_mail {
        state.repo.mail_auto_retry(&mail.internet_message_id).ok().flatten()
    } else {
        None
    };
    Ok(Json(serde_json::json!({
        "kind": if is_mail { "mail" } else { "manual" },
        "sender_on_roster": sender_on_roster,
        "needs_person": is_mail && mail.outcome == "FAILED",
        "read_again": read_again.map(|(at, cause)| serde_json::json!({ "at": at, "cause": cause })),
        // The ignore rule that matched it (P18.13), and whether «Επεξεργασία κανονικά» may read it.
        "ignored_rule": (is_mail && mail.outcome == omni_email::watcher::IGNORED_OUTCOME)
            .then(|| serde_json::json!({ "id": mail.ignored_rule_id, "name": mail.ignored_rule_name })),
        "can_reprocess": is_mail && matches!(reprocess_refusal(&state, &mail), Ok(None)),
        // «Απόρριψη» or, once archived, «Επαναφορά» (P18.14).
        "archived_at": if is_mail { state.repo.mail_archived_at(&mail.internet_message_id).ok().flatten() } else { None },
        "key": query.key,
        "subject": mail.subject,
        "from_name": mail.from_name,
        "from_address": mail.from_address,
        "to": mail.to,
        "cc": mail.cc,
        "received_at": mail.received_at,
        "processed_at": mail.processed_at,
        "outcome": mail.outcome,
        "journalist": summary.as_ref().map(|s| s.journalist.clone()).or_else(|| jobs.first().map(|j| j.journalist.clone())),
        "how": summary.as_ref().map(|s| omni_email::mail_view::how_el(s.how)),
        "group_code": summary.as_ref().and_then(|s| s.group.as_ref().map(|g| g.code.clone())),
        "urgent": summary.as_ref().is_some_and(|s| s.urgent),
        // What the journalist asks beyond the links (P23.2), or null.
        "desk_note": summary.as_ref().and_then(|s| s.desk_note.clone()),
        "notes": view.notes,
        "text": view.text,
        "links": links,
        "attachments": view.attachments,
        "jobs": desk_jobs,
        "offers": open_offers(&jobs),
        "next_index": view.next_index,
    })))
}

#[derive(Deserialize)]
pub struct QueueLinkPayload {
    key: String,
    url: String,
}

/// Queue a link from a mail's text that became no job: «Λήψη και αυτού».
///
/// Only a link that is in that mail's stored text, is not already a job,
/// and is not a photo or a document. It is named as the mail's own links
/// are (journalist, the next number, the neighbouring story's keyword) and
/// recorded with the mail, so the desk files the job under that link.
pub async fn api_mail_queue_link(
    RequireMcr(principal): RequireMcr,
    State(state): State<AppState>,
    Json(payload): Json<QueueLinkPayload>,
) -> JsonResult {
    let cfg = state.config.read().await.parser.clone();
    let locker_cfg = state.config.read().await.locker.clone();
    let (mail, jobs) = load_mail(&state, None, &payload.key)?;
    // A video queued from an archived mail (P18.14) would run where nobody looks.
    refuse_while_archived(&state, &mail.internet_message_id)?;
    let view = omni_email::mail_view::build(&mail, &jobs, &cfg);
    let wanted = payload.url.trim();
    let Some(link) = view.links.iter().find(|l| l.url == wanted) else {
        return Err(ApiError::bad_request("Αυτός ο σύνδεσμος δεν υπάρχει στο κείμενο αυτού του email."));
    };
    match &link.skip {
        None => return Err(ApiError::bad_request("Αυτός ο σύνδεσμος έχει ήδη μπει στην ουρά.")),
        Some(s) if !s.can_queue => {
            return Err(ApiError::bad_request("Φωτογραφίες και έγγραφα δεν κατεβαίνουν ως βίντεο."))
        }
        Some(_) => {}
    }
    if !is_submittable_url(&link.url) {
        return Err(ApiError::bad_request("Επικολλήστε έναν σύνδεσμο που αρχίζει με http:// ή https://."));
    }
    let (journalist, keyword, index) = omni_email::mail_view::naming_for_link(&mail, &view, &jobs, &link.id)
        .ok_or_else(|| ApiError::bad_request("Αυτός ο σύνδεσμος δεν υπάρχει στο κείμενο αυτού του email."))?;
    let summary = omni_email::mail_view::MailParseSummary::stored(&mail);
    let subject = mail.subject.clone().unwrap_or_default();
    let slug = omni_core::slug::compose(&index, &journalist, &keyword);

    let locker = omni_email::parser::classify(&link.url, &cfg) == omni_email::parser::Tier::Locker;
    let mut new = omni_core::models::NewJob::new(link.url.clone(), slug.clone(), journalist.clone());
    new.keyword = keyword;
    new.index_str = index.clone();
    // A locker link a worker can take goes to the pipeline (P11.15a, P11.15b), each while its switch is on.
    new.status = if locker && !omni_core::locker::queued_for_a_worker(&link.url, &locker_cfg) { JobStatus::ManualDownload } else { JobStatus::Pending };
    new.extraction_method = locker.then(|| "locker".to_string());
    new.email_message_id = Some(mail.internet_message_id.clone());
    new.email_source = mail.from_address.clone();
    new.group_code = summary
        .as_ref()
        .and_then(|s| s.group.as_ref().map(|g| g.code.clone()))
        .or_else(|| jobs.iter().find_map(|j| j.group_code.clone()));
    new.priority = if summary.as_ref().is_some_and(|s| s.urgent) {
        omni_email::watcher::URGENT_PRIORITY_BOOST
    } else {
        0
    };
    new.submitted_by_user_id = principal.user().map(|u| u.id);
    new.notes = Some(format!("Queued by MCR from the email: {subject}"));
    new.queued_by_operator = true;
    // The mail's folder (P21.1): the one its other jobs have, or a new number when all its
    // links were skipped.
    let (folder_subject, folder_day) = omni_email::watcher::mail_folder_inputs(&subject, mail.received_at);
    new.mail_subject = Some(folder_subject);
    new.mail_day = Some(folder_day);
    let result = state
        .repo
        .enqueue(&new, omni_core::repository::DEFAULT_DEDUP_WINDOW_HOURS)
        .map_err(internal_error("Could not queue that link."))?;
    let appended = state.repo.append_mail_job(
        &mail.internet_message_id,
        &serde_json::json!({
            "index_str": index,
            "slug": slug,
            "url": link.url,
            "status": new.status.as_str(),
            "result": result,
        }),
    );
    // The job is queued even if its mail's record was not updated.
    state.inbox.invalidate();
    appended.map_err(internal_error("Could not record the link with its email."))?;
    let job_id = result.job_id();
    if result.is_new() {
        let _ = state.repo.record_event(
            job_id,
            "INFO",
            None,
            &format!("Queued by {} from the email '{subject}'", principal.audit_label()),
        );
    }
    audit_action(&state, &principal, &format!("Job #{job_id}: queued from the email '{subject}'"));
    state.broadcast_job_event("job_created", job_id);
    Ok(Json(serde_json::json!({
        "status": "ok",
        "job_id": job_id,
        "slug": slug,
        "index_str": index,
        "duplicate": !result.is_new(),
    })))
}

#[derive(Deserialize)]
pub struct MailKeyPayload {
    key: String,
}

/// Why MCR may not ask for `mail` to be read again, or `None` when it may: one
/// the watcher gave up on, or one an ignore rule matched (P18.13) from which
/// nothing is queued. Once MCR queued a link of an ignored mail by hand, a
/// normal reading could queue that video a second time, so it is refused.
fn reprocess_refusal(state: &AppState, mail: &omni_core::models::ProcessedMail) -> Result<Option<&'static str>, ApiError> {
    // An archived mail (P18.14) is read again only after «Επαναφορά».
    if state
        .repo
        .mail_archived_at(&mail.internet_message_id)
        .map_err(internal_error("Could not read the mail."))?
        .is_some()
    {
        return Ok(Some(ARCHIVED_REFUSAL));
    }
    if mail.outcome == "FAILED" {
        return Ok(None);
    }
    if mail.outcome != omni_email::watcher::IGNORED_OUTCOME {
        return Ok(Some("Ξανά διαβάζεται μόνο ένα email που το σύστημα δεν μπόρεσε να διαβάσει."));
    }
    let recorded = mail.jobs_json.trim();
    let queued = !(recorded.is_empty() || recorded == "[]")
        || !state
            .repo
            .jobs_of_mail(&mail.internet_message_id)
            .map_err(internal_error("Could not read the mail's jobs."))?
            .is_empty();
    Ok(queued.then_some(
        "Από αυτό το email μπήκε ήδη βίντεο στην ουρά με το χέρι. Δεν διαβάζεται κανονικά, για να μη μπει το ίδιο βίντεο δεύτερη φορά. Βάλτε στην ουρά με το χέρι όσους άλλους συνδέσμους χρειάζεστε.",
    ))
}

/// Read again a mail the watcher gave up on, or one an ignore rule matched
/// («Επεξεργασία κανονικά», P18.13; a reading a person asks for never applies
/// the rules). Only those: a handled mail read again after a day could queue
/// its delivered links a second time, so that stays with the administrator
/// (plan P4.25).
pub async fn api_mail_reprocess(
    RequireMcr(principal): RequireMcr,
    State(state): State<AppState>,
    Json(payload): Json<MailKeyPayload>,
) -> JsonResult {
    let mail = state
        .repo
        .get_processed_mail(payload.key.trim())
        .map_err(internal_error("Could not read the mail."))?
        .ok_or_else(ApiError::not_found)?;
    if let Some(why) = reprocess_refusal(&state, &mail)? {
        return Err(ApiError::bad_request(why));
    }
    state
        .repo
        .request_mail_reprocess(&mail.internet_message_id, &principal.audit_label())
        .map_err(|e| reprocess_error(e, Some("Αυτό το email δεν μπορεί να διαβαστεί ξανά από το γραμματοκιβώτιο.")))?;
    state.inbox.invalidate();
    audit_action(
        &state,
        &principal,
        &format!("Reprocess of the email '{}' requested", mail.subject.unwrap_or_default()),
    );
    Ok(Json(serde_json::json!({ "status": "ok" })))
}

// ==========================================
// «Απόρριψη» of a whole mail (P18.14)
// ==========================================

const ARCHIVED_REFUSAL: &str = "Αυτό το email είναι στα Αρχειοθετημένα. Πατήστε πρώτα «Επαναφορά».";

/// A refused reprocess request: an archived mail (P18.14) gets its own words
/// and a 409, anything else `otherwise` (or the error itself) as a bad request.
fn reprocess_error(e: anyhow::Error, otherwise: Option<&str>) -> ApiError {
    if e.chain().any(|c| c.is::<omni_core::repository::MailArchived>()) {
        return ApiError::new(StatusCode::CONFLICT, "ARCHIVED", ARCHIVED_REFUSAL);
    }
    ApiError::bad_request(otherwise.map_or_else(|| e.to_string(), str::to_string))
}

/// Refuse an action that would queue or read again the mail `key` while it is archived.
fn refuse_while_archived(state: &AppState, key: &str) -> Result<(), ApiError> {
    let at = state.repo.mail_archived_at(key).map_err(internal_error("Could not read the mail."))?;
    match at {
        Some(_) => Err(ApiError::new(StatusCode::CONFLICT, "ARCHIVED", ARCHIVED_REFUSAL)),
        None => Ok(()),
    }
}

#[derive(Deserialize)]
pub struct MailArchivePayload {
    key: String,
    /// By the row's recommended button (P22.1): recorded with the dismissal.
    #[serde(default)]
    advised: bool,
}

/// «Απόρριψη»: stop and hide every video of the mail and list it under
/// «Αρχειοθετημένα»; nothing is deleted. Each removed job then goes through
/// what a single «Αφαίρεση» does after the repository (its tool stops now,
/// the workspace of a job no worker holds goes). A job already delivering
/// and a delivered one are left alone. `jobs`: each removed job with its
/// status before, so the desk's «Αναίρεση» runs again only what was live.
/// The dismissal is recorded with it (P22.1); `suggestion`: the ignore rule
/// worth offering for this sender now, or null.
pub async fn api_mail_archive(
    RequireMcr(principal): RequireMcr,
    State(state): State<AppState>,
    Json(payload): Json<MailArchivePayload>,
) -> JsonResult {
    use omni_core::repository::ArchiveOutcome;
    let key = payload.key.trim();
    let outcome = mail_advice::dismiss(&state, key, &principal, payload.advised)
        .await
        .map_err(internal_error("Could not archive the mail."))?;
    let report = match outcome {
        ArchiveOutcome::Archived(report) => report,
        ArchiveOutcome::AlreadyArchived => {
            // A second click, or another desk was first: nothing changed.
            return Ok(Json(serde_json::json!({
                "status": "ok", "already": true, "removed": 0, "delivering": 0, "finished": 0, "jobs": [],
                "suggestion": mail_advice::suggestion_after(&state, &[key.to_string()]),
            })));
        }
        ArchiveOutcome::NoSuchMail => return Err(ApiError::not_found()),
    };
    mail_advice::after_archive(&state, &principal, &report).await;
    state.inbox.invalidate();
    let subject = state.repo.get_processed_mail(key).ok().flatten().and_then(|m| m.subject).unwrap_or_default();
    audit_action(
        &state,
        &principal,
        &format!("The email '{subject}' archived: {} videos stopped and hidden", report.removed.len()),
    );
    let jobs: Vec<serde_json::Value> = report
        .removed
        .iter()
        .map(|j| serde_json::json!({ "id": j.id, "was": j.was.as_str() }))
        .collect();
    Ok(Json(serde_json::json!({
        "status": "ok",
        "already": false,
        "removed": report.removed.len(),
        "delivering": report.delivering,
        "finished": report.finished,
        "jobs": jobs,
        "suggestion": mail_advice::suggestion_after(&state, &[key.to_string()]),
    })))
}

/// «Επαναφορά» of an archived mail: it is listed again, and the videos its
/// archive removed are shown again with the status they have (a cancelled
/// one runs again only by «Δοκιμή ξανά»). Refused while one of those videos
/// is still stopping, as a single «Επαναφορά» is.
pub async fn api_mail_unarchive(
    RequireMcr(principal): RequireMcr,
    State(state): State<AppState>,
    Json(payload): Json<MailKeyPayload>,
) -> JsonResult {
    use omni_core::repository::UnarchiveOutcome;
    let key = payload.key.trim();
    for id in state.repo.mail_archive_job_ids(key).map_err(internal_error("Could not read the mail."))? {
        refuse_while_stopping(&state, id)?;
    }
    let outcome = state
        .repo
        .unarchive_mail(key, &principal.audit_label())
        .map_err(internal_error("Could not restore the mail."))?;
    let restored = match outcome {
        UnarchiveOutcome::Unarchived { restored } => restored,
        UnarchiveOutcome::NotArchived => {
            return Err(ApiError::new(StatusCode::CONFLICT, "NOT_ARCHIVED", "Αυτό το email δεν είναι στα Αρχειοθετημένα."));
        }
        UnarchiveOutcome::NoSuchMail => return Err(ApiError::not_found()),
    };
    state.inbox.invalidate();
    for &id in &restored {
        let _ = state
            .repo
            .record_event(id, "INFO", None, &format!("Restored with its email by {}", principal.audit_label()));
        state.broadcast_job_event("job_updated", id);
    }
    let subject = state.repo.get_processed_mail(key).ok().flatten().and_then(|m| m.subject).unwrap_or_default();
    audit_action(&state, &principal, &format!("The email '{subject}' restored from the archive"));
    Ok(Json(serde_json::json!({ "status": "ok", "restored": restored })))
}

#[derive(Deserialize)]
pub struct ArchiveFinishedPayload {
    /// Only count, for the confirmation; nothing changes.
    #[serde(default)]
    preview: bool,
    /// The mails the confirmation counted: only those still finished are
    /// archived, so a mail that got a new video since stays.
    #[serde(default)]
    keys: Option<Vec<String>>,
}

/// «Καθαρισμός λίστας» (P18.15): every finished email of the Email tab's
/// window goes to «Αρχειοθετημένα». Finished: all its videos delivered,
/// cancelled, removed, or failed and cleared, or it made none; the email
/// itself did not fail and has no links waiting past the limit. No video is
/// touched; any other email stays (`kept_open`).
pub async fn api_mail_archive_finished(
    RequireMcr(principal): RequireMcr,
    State(state): State<AppState>,
    Json(payload): Json<ArchiveFinishedPayload>,
) -> JsonResult {
    use omni_core::repository::FinishedScope;
    let (_, window) = mail_window(&state).await;
    let scope = FinishedScope { since: Some(chrono::Utc::now() - chrono::Duration::days(window)), active_before: None };
    if payload.preview {
        let finished = state
            .repo
            .finished_mail(scope, omni_email::inbox::stored_links_wait_past_limit)
            .map_err(internal_error("Could not read the mail list."))?;
        return Ok(Json(serde_json::json!({
            "status": "ok", "finished": finished.keys.len(), "kept_open": finished.kept_open, "keys": finished.keys,
        })));
    }
    let done = state
        .repo
        .archive_finished_mail(scope, payload.keys.as_deref(), &principal.audit_label(), omni_email::inbox::stored_links_wait_past_limit)
        .map_err(internal_error("Could not archive the finished mail."))?;
    state.inbox.invalidate();
    if !done.keys.is_empty() {
        audit_action(&state, &principal, &format!("«Καθαρισμός λίστας»: {} finished emails archived", done.keys.len()));
    }
    Ok(Json(serde_json::json!({
        "status": "ok", "archived": done.keys.len(), "kept_open": done.kept_open, "keys": done.keys,
    })))
}

#[derive(Deserialize)]
pub struct MailKeysPayload {
    keys: Vec<String>,
}

/// «Αναίρεση» of «Καθαρισμός λίστας» (P18.15): the emails of that batch still
/// archived are listed again, with the videos it hid.
pub async fn api_mail_unarchive_batch(
    RequireMcr(principal): RequireMcr,
    State(state): State<AppState>,
    Json(payload): Json<MailKeysPayload>,
) -> JsonResult {
    for key in &payload.keys {
        for id in state.repo.mail_archive_job_ids(key).map_err(internal_error("Could not read the mail."))? {
            refuse_while_stopping(&state, id)?;
        }
    }
    let done = state
        .repo
        .unarchive_mails(&payload.keys, &principal.audit_label())
        .map_err(internal_error("Could not restore the mail."))?;
    state.inbox.invalidate();
    for (_, restored) in &done {
        for &id in restored {
            let _ = state
                .repo
                .record_event(id, "INFO", None, &format!("Restored with its email by {}", principal.audit_label()));
            state.broadcast_job_event("job_updated", id);
        }
    }
    if !done.is_empty() {
        audit_action(&state, &principal, &format!("«Καθαρισμός λίστας» undone: {} emails restored", done.len()));
    }
    Ok(Json(serde_json::json!({ "status": "ok", "restored": done.len() })))
}

#[derive(Deserialize)]
pub struct RememberSenderPayload {
    /// The mail's Message-ID, as the mail view names it.
    key: String,
    /// The journalist MCR filed the mail under.
    surname: String,
}

/// «Να το θυμάμαι για αυτή τη διεύθυνση» (P11.11a): add the sender of the mail
/// `key` to the addresses of `surname`, so their next mail is filed under them.
///
/// Only the mail's own sender, never a typed address; never `MCR`, which is
/// where unknown mail goes; and never an address already on someone, which
/// would silently refile that person's mail. Jobs already made keep their names.
pub async fn api_mail_remember_sender(
    RequireMcr(principal): RequireMcr,
    State(state): State<AppState>,
    Json(payload): Json<RememberSenderPayload>,
) -> JsonResult {
    use omni_core::repository::AddressAdded;
    let mail = state
        .repo
        .get_processed_mail(payload.key.trim())
        .map_err(internal_error("Could not read the mail."))?
        .ok_or_else(ApiError::not_found)?;
    let address = mail.from_address.as_deref().unwrap_or("").trim().to_lowercase();
    if address.is_empty() || !address.contains('@') {
        return Err(ApiError::bad_request("Αυτό το email δεν έχει διεύθυνση αποστολέα για να τη θυμηθεί το σύστημα."));
    }
    let surname = payload.surname.trim().to_uppercase();
    if surname.is_empty() || surname == "MCR" {
        return Err(ApiError::bad_request("Επιλέξτε πρώτα τον δημοσιογράφο του email."));
    }
    let added = state
        .repo
        .add_journalist_email(&surname, &address)
        .map_err(internal_error("Could not save the address."))?;
    state.inbox.invalidate();
    let already = match added {
        AddressAdded::Added => false,
        AddressAdded::AlreadyTheirs => true,
        AddressAdded::TakenBy(other) => {
            return Err(ApiError::new(
                StatusCode::CONFLICT,
                "ADDRESS_TAKEN",
                format!("Η διεύθυνση {address} ανήκει ήδη στον/στην {other}. Αλλάξτε τη στη λίστα δημοσιογράφων, αν χρειάζεται."),
            ))
        }
        AddressAdded::NoSuchJournalist => {
            return Err(ApiError::bad_request("Αυτός ο δημοσιογράφος δεν υπάρχει στη λίστα."))
        }
        AddressAdded::Full => {
            return Err(ApiError::bad_request("Αυτός ο δημοσιογράφος έχει ήδη 20 διευθύνσεις· αφαιρέστε μία στη λίστα δημοσιογράφων."))
        }
    };
    if !already {
        audit_action(&state, &principal, &format!("Journalist {surname}: the address of the email '{}' remembered", mail.subject.unwrap_or_default()));
    }
    Ok(Json(serde_json::json!({ "status": "ok", "surname": surname, "address": address, "already": already })))
}

// ==========================================
// Mail ignore rules (P18.13)
// ==========================================

#[derive(Deserialize)]
pub struct IgnoreRulePayload {
    /// The mail the rule is made from: its sender is the rule's sender.
    key: Option<String>,
    /// Without `key` (the administrator's dialog): the typed sender.
    #[serde(default)]
    sender: Option<String>,
    #[serde(default)]
    whole_domain: bool,
    /// For the preview with `key`: absent (null) asks for the proposed phrase
    /// of the mail's subject; a string, even empty, is used as typed.
    #[serde(default)]
    subject_phrase: Option<String>,
    #[serde(default)]
    body_phrase: Option<String>,
    #[serde(default)]
    name: Option<String>,
    /// The desk's one-click «Απόρριψη και αγνόηση…» (P19.5b): the only thing it
    /// adds is a refusal of a protected sender (the roster, the station's own
    /// addresses and domains), which the dialog, with its preview, still allows.
    #[serde(default)]
    quick: bool,
}

/// A one-click rule for a protected sender (P19.5b): refused, before anything is saved.
const E_PROTECTED: &str = "E_PROTECTED";
fn rule_mail(state: &AppState, key: &str) -> Result<(omni_core::models::ProcessedMail, String), ApiError> {
    let mail = state
        .repo
        .get_processed_mail(key.trim())
        .map_err(internal_error("Could not read the mail."))?
        .ok_or_else(ApiError::not_found)?;
    let address = mail.from_address.as_deref().unwrap_or("").trim().to_lowercase();
    if !address.contains('@') {
        return Err(ApiError::bad_request("Αυτό το email δεν έχει διεύθυνση αποστολέα."));
    }
    Ok((mail, address))
}

/// `rule` validated against the roster; the refusal is the Greek text for the dialog.
fn validated_rule(state: &AppState, rule: &omni_core::models::NewMailIgnoreRule) -> Result<omni_core::models::NewMailIgnoreRule, ApiError> {
    let roster = state.repo.list_journalists().map_err(internal_error("Could not read the roster."))?;
    // A count that cannot be read is None: the rule then needs a phrase.
    let senders = |d: &str| state.repo.mail_senders_in_domain(d).ok();
    omni_email::ignore_rules::validate(rule, &roster, &senders).map_err(ApiError::bad_request)
}

/// «Αγνόηση και των επόμενων»: how many mails of the days the mail text is
/// kept the rule would match, and how many of them made videos. Read-only.
pub async fn api_mail_ignore_rule_preview(
    RequireMcr(_): RequireMcr,
    State(state): State<AppState>,
    Json(payload): Json<IgnoreRulePayload>,
) -> JsonResult {
    let (sender, proposed) = match payload.key.as_deref() {
        Some(key) => {
            let (mail, address) = rule_mail(&state, key)?;
            let proposed = omni_email::ignore_rules::propose_subject_phrase(mail.subject.as_deref().unwrap_or(""));
            (address, Some(proposed))
        }
        None => (payload.sender.clone().unwrap_or_default(), None),
    };
    let subject_phrase = match (&payload.subject_phrase, &proposed) {
        (None, Some(p)) => Some(p.clone()),
        (typed, _) => typed.clone(),
    };
    let rule = validated_rule(
        &state,
        &omni_core::models::NewMailIgnoreRule {
            name: payload.name.clone().unwrap_or_default(),
            sender,
            sender_is_domain: payload.whole_domain,
            subject_phrase,
            body_phrase: payload.body_phrase.clone(),
        },
    )?;
    let (days, _) = mail_window(&state).await;
    let since = chrono::Utc::now() - chrono::Duration::days(days);
    let candidates = state.repo.mail_rule_candidates(since).map_err(internal_error("Could not read the mail."))?;
    let preview = omni_email::ignore_rules::preview(&rule, &candidates);
    Ok(Json(serde_json::json!({
        "matched": preview.matched,
        "with_jobs": preview.with_jobs,
        "examples": preview.examples,
        "days": days,
        "proposed_subject": proposed,
        "sender": rule.sender,
        "name": rule.name,
    })))
}

/// Save a rule made from the mail `key` (P18.13). Its sender is always that
/// mail's sender, never a typed one (as «Να το θυμάμαι», P11.11a). It applies
/// to mail that arrives from now on; no job that exists changes.
pub async fn api_mail_ignore_rule(
    RequireMcr(principal): RequireMcr,
    State(state): State<AppState>,
    Json(payload): Json<IgnoreRulePayload>,
) -> JsonResult {
    let Some(key) = payload.key.as_deref().filter(|k| !k.trim().is_empty()) else {
        return Err(ApiError::bad_request("Ο κανόνας γίνεται από ένα email: ανοίξτε το email και πατήστε «Αγνόηση και των επόμενων»."));
    };
    let (mail, address) = rule_mail(&state, key)?;
    // The watcher's own G1 test, on the roster as it is now (ignore_rules::is_protected).
    if payload.quick {
        let roster = state.repo.list_journalists().map_err(internal_error("Could not read the roster."))?;
        if omni_email::ignore_rules::is_protected(&address, &roster) {
            return Err(ApiError::new(
                StatusCode::BAD_REQUEST,
                E_PROTECTED,
                "Ο αποστολέας είναι του σταθμού ή δημοσιογράφος της λίστας. Για τέτοιον αποστολέα ο κανόνας γίνεται μόνο από το «Κανόνας για τα επόμενα…», όπου φαίνεται τι θα αγνοηθεί.",
            ));
        }
    }
    let rule = validated_rule(
        &state,
        &omni_core::models::NewMailIgnoreRule {
            name: payload.name.clone().unwrap_or_default(),
            sender: address,
            sender_is_domain: payload.whole_domain,
            subject_phrase: payload.subject_phrase.clone(),
            body_phrase: payload.body_phrase.clone(),
        },
    )?;
    let id = state
        .repo
        .create_mail_ignore_rule(&rule, &principal.audit_label())
        .map_err(internal_error("Could not save the rule."))?;
    audit_action(&state, &principal, &format!("Mail rule #{id} created from the email '{}'", mail.subject.unwrap_or_default()));
    let saved = state.repo.get_mail_ignore_rule(id).map_err(internal_error("Could not read the rule."))?;
    Ok(Json(serde_json::json!({ "status": "ok", "rule": saved })))
}

#[derive(Deserialize)]
pub struct RuleUndoPayload {
    id: i64,
}

/// «Αναίρεση» of the ignore rule this desk has just made (P19.5a): only its
/// maker, only while nobody changed it, only in its first minutes; older
/// rules are deleted in /admin. Mail it ignored meanwhile stays ignored
/// (`matched` says how many); nothing is read again.
pub async fn api_mail_ignore_rule_undo(
    RequireMcr(principal): RequireMcr,
    State(state): State<AppState>,
    Json(p): Json<RuleUndoPayload>,
) -> JsonResult {
    use omni_core::repository::RuleUndo;
    let id = p.id;
    let outcome = state
        .repo
        .undo_mail_ignore_rule(id, &principal.audit_label(), chrono::Utc::now())
        .map_err(internal_error("Could not take the rule back."))?;
    let refuse = |code: &'static str, msg: &str| Err(ApiError::new(StatusCode::CONFLICT, code, msg));
    match outcome {
        RuleUndo::Done { name, matched } => {
            audit_action(&state, &principal, &format!("Mail rule #{id} '{name}' taken back"));
            Ok(Json(serde_json::json!({ "status": "ok", "id": id, "name": name, "matched": matched })))
        }
        RuleUndo::Missing => Err(ApiError::not_found()),
        RuleUndo::BuiltIn => refuse("BUILT_IN", "Ένας ενσωματωμένος κανόνας δεν διαγράφεται."),
        RuleUndo::NotYours => {
            refuse("NOT_YOURS", "Αυτόν τον κανόνα τον έφτιαξε άλλος χρήστης. Μόνο ο διαχειριστής μπορεί να τον διαγράψει.")
        }
        RuleUndo::Changed => refuse(
            "CHANGED",
            "Ο διαχειριστής άλλαξε τον κανόνα μετά τη δημιουργία του. Μόνο ο διαχειριστής μπορεί να τον διαγράψει τώρα.",
        ),
        RuleUndo::TooOld => refuse(
            "TOO_LATE",
            "Η αναίρεση γίνεται μόνο στα πρώτα 10 λεπτά. Ο διαχειριστής μπορεί να διαγράψει τον κανόνα στη σελίδα διαχείρισης.",
        ),
    }
}

// ==========================================
// Handled mail and reprocess (plan P4.25)
// ==========================================

pub async fn api_admin_mail_history(RequireAdmin(_): RequireAdmin, State(state): State<AppState>) -> JsonResult {
    let rows = state.repo.list_processed_mail(100).map_err(internal_error("Could not read the mail history."))?;
    let pending: Vec<String> = state
        .repo
        .pending_mail_reprocess()
        .map_err(internal_error("Could not read the mail history."))?
        .into_iter()
        .map(|(k, _, _)| k)
        .collect();
    let mails: Vec<serde_json::Value> = rows
        .into_iter()
        .map(|m| {
            let jobs = serde_json::from_str::<Vec<serde_json::Value>>(&m.jobs_json).map(|v| v.len()).unwrap_or(0);
            // Read again once already, automatically or on request (P11.11b), and still
            // failed: the system leaves it to a person.
            let read_again = m.outcome == "FAILED"
                && state.repo.mail_auto_retry(&m.internet_message_id).ok().flatten().is_some();
            serde_json::json!({
                "read_again": read_again,
                "internet_message_id": m.internet_message_id,
                "subject": m.subject,
                "from_address": m.from_address,
                "outcome": m.outcome,
                "processed_at": m.processed_at,
                "jobs": jobs,
                "reprocess_pending": pending.contains(&m.internet_message_id),
            })
        })
        .collect();
    Ok(Json(serde_json::json!({ "mails": mails })))
}

#[derive(Deserialize)]
pub struct ReprocessPayload {
    internet_message_id: String,
}

pub async fn api_admin_mail_reprocess(
    RequireAdmin(admin): RequireAdmin,
    State(state): State<AppState>,
    Json(payload): Json<ReprocessPayload>,
) -> JsonResult {
    let m = state
        .repo
        .request_mail_reprocess(payload.internet_message_id.trim(), &admin.email)
        .map_err(|e| reprocess_error(e, None))?;
    let _ = state.repo.log_audit(
        "INFO",
        "EMAIL",
        &format!("Reprocess of '{}' requested by {}", m.subject.unwrap_or_default(), admin.email),
    );
    Ok(Json(serde_json::json!({ "status": "ok" })))
}

// ==========================================
// Mail ignore rules in /admin (P18.13)
// ==========================================

fn builtin_refused(what: &str) -> ApiError {
    ApiError::new(StatusCode::CONFLICT, "BUILT_IN", what.to_string())
}

/// Every rule, the built-ins first, with how often and when each last matched.
pub async fn api_admin_mail_rules(RequireAdmin(_): RequireAdmin, State(state): State<AppState>) -> JsonResult {
    let rules = state.repo.list_mail_ignore_rules().map_err(internal_error("Could not read the mail rules."))?;
    Ok(Json(serde_json::json!({ "rules": rules })))
}

/// A rule with a typed sender, validated as the desk's.
pub async fn api_admin_create_mail_rule(
    RequireAdmin(admin): RequireAdmin,
    State(state): State<AppState>,
    Json(payload): Json<omni_core::models::NewMailIgnoreRule>,
) -> JsonResult {
    let rule = validated_rule(&state, &payload)?;
    let id = state.repo.create_mail_ignore_rule(&rule, &admin.email).map_err(internal_error("Could not save the rule."))?;
    let saved = state.repo.get_mail_ignore_rule(id).map_err(internal_error("Could not read the rule."))?;
    Ok(Json(serde_json::json!({ "status": "ok", "rule": saved })))
}

/// Change a rule a person made; a built-in is only switched on or off.
pub async fn api_admin_update_mail_rule(
    RequireAdmin(admin): RequireAdmin,
    AxumPath(id): AxumPath<i64>,
    State(state): State<AppState>,
    Json(payload): Json<omni_core::models::NewMailIgnoreRule>,
) -> JsonResult {
    use omni_core::repository::RuleChange;
    let existing = state.repo.get_mail_ignore_rule(id).map_err(internal_error("Could not read the rule."))?;
    match existing {
        None => return Err(ApiError::not_found()),
        Some(r) if r.builtin.is_some() => {
            return Err(builtin_refused("Ένας ενσωματωμένος κανόνας δεν αλλάζει. Μπορείτε να τον απενεργοποιήσετε."))
        }
        Some(_) => {}
    }
    let rule = validated_rule(&state, &payload)?;
    match state.repo.update_mail_ignore_rule(id, &rule, &admin.email).map_err(internal_error("Could not save the rule."))? {
        RuleChange::Done => {}
        RuleChange::Missing => return Err(ApiError::not_found()),
        RuleChange::BuiltIn => {
            return Err(builtin_refused("Ένας ενσωματωμένος κανόνας δεν αλλάζει. Μπορείτε να τον απενεργοποιήσετε."))
        }
    }
    let saved = state.repo.get_mail_ignore_rule(id).map_err(internal_error("Could not read the rule."))?;
    Ok(Json(serde_json::json!({ "status": "ok", "rule": saved })))
}

#[derive(Deserialize)]
pub struct RuleEnabledPayload {
    enabled: bool,
}

/// Switch a rule on or off, a built-in too.
pub async fn api_admin_mail_rule_enabled(
    RequireAdmin(admin): RequireAdmin,
    AxumPath(id): AxumPath<i64>,
    State(state): State<AppState>,
    Json(payload): Json<RuleEnabledPayload>,
) -> JsonResult {
    let found = state
        .repo
        .set_mail_ignore_rule_enabled(id, payload.enabled, &admin.email)
        .map_err(internal_error("Could not save the rule."))?;
    if !found {
        return Err(ApiError::not_found());
    }
    Ok(Json(serde_json::json!({ "status": "ok", "enabled": payload.enabled })))
}

/// Delete a rule a person made. The mails it ignored stay under «Αγνοημένα».
pub async fn api_admin_delete_mail_rule(
    RequireAdmin(admin): RequireAdmin,
    AxumPath(id): AxumPath<i64>,
    State(state): State<AppState>,
) -> JsonResult {
    use omni_core::repository::RuleChange;
    match state.repo.delete_mail_ignore_rule(id, &admin.email).map_err(internal_error("Could not delete the rule."))? {
        RuleChange::Done => Ok(Json(serde_json::json!({ "status": "ok" }))),
        RuleChange::Missing => Err(ApiError::not_found()),
        RuleChange::BuiltIn => {
            Err(builtin_refused("Ένας ενσωματωμένος κανόνας δεν διαγράφεται. Μπορείτε να τον απενεργοποιήσετε."))
        }
    }
}

// ==========================================
// LLM settings (plan P4.22)
// ==========================================

/// The LLM card of the admin panel: what is being saved, tested or asked
/// for its model list. Nothing here is applied until it is saved.
#[derive(Deserialize)]
pub struct LlmSettingsPayload {
    #[serde(default)]
    mode: omni_core::config::LlmMode,
    #[serde(default)]
    provider: String,
    base_url: String,
    #[serde(default)]
    model: String,
    #[serde(default)]
    auth: omni_core::config::LlmAuth,
    /// Blank: keep the stored key, which is then only ever sent to the
    /// stored base URL, never to a typed-in one.
    #[serde(default)]
    api_key: String,
    #[serde(default)]
    clear_key: bool,
    #[serde(default = "default_llm_timeout_payload")]
    timeout_secs: u64,
    #[serde(default = "default_llm_tokens_payload")]
    max_tokens: u32,
    #[serde(default = "default_true_payload")]
    disable_thinking: bool,
    /// The LLM writes every section's keyword, not only those the parser
    /// could not make.
    #[serde(default)]
    keyword_polish: bool,
    /// Left out (a page from before P23.1): the saved limit stays.
    #[serde(default)]
    max_calls_per_day: Option<u32>,
    /// Left out (a page from before P23.2): the saved choice stays.
    #[serde(default)]
    names_from_links: Option<bool>,
}

fn default_llm_timeout_payload() -> u64 {
    30
}
fn default_llm_tokens_payload() -> u32 {
    400
}
fn default_true_payload() -> bool {
    true
}

fn same_base(a: &str, b: &str) -> bool {
    a.trim().trim_end_matches('/').eq_ignore_ascii_case(b.trim().trim_end_matches('/'))
}

/// Endpoint, model and LLM config for `p`, on top of the saved config.
fn llm_settings(
    p: &LlmSettingsPayload,
    saved: &omni_core::config::AppConfig,
) -> Result<(String, String, omni_core::config::LlmConfig), ApiError> {
    let base = p.base_url.trim().to_string();
    omni_email::llm::check_base_url(&base).map_err(ApiError::bad_request)?;
    let key = if !p.api_key.trim().is_empty() {
        p.api_key.trim().to_string()
    } else if p.clear_key {
        String::new()
    } else if same_base(&base, &saved.llm.endpoint) {
        saved.llm.api_key.clone()
    } else {
        String::new()
    };
    let model: String = p.model.trim().chars().take(200).collect();
    let cfg = omni_core::config::LlmConfig {
        endpoint: base.clone(),
        model: model.clone(),
        mode: p.mode,
        timeout_secs: p.timeout_secs.clamp(5, 300),
        max_tokens: p.max_tokens.clamp(50, 8000),
        keyword_polish: p.keyword_polish,
        max_calls_per_day: p.max_calls_per_day.unwrap_or(saved.llm.max_calls_per_day).min(100_000),
        names_from_links: p.names_from_links.unwrap_or(saved.llm.names_from_links),
        provider: {
            let v = p.provider.trim().to_lowercase();
            if v.is_empty() { "custom".into() } else { v.chars().take(30).collect() }
        },
        auth: p.auth,
        disable_thinking: p.disable_thinking,
        api_key: key,
    };
    Ok((base, model, cfg))
}

pub async fn api_admin_get_llm(RequireAdmin(_): RequireAdmin, State(state): State<AppState>) -> JsonResult {
    let cfg = state.config.read().await;
    Ok(Json(serde_json::json!({
        "mode": cfg.llm.mode,
        "provider": cfg.llm.provider,
        "base_url": cfg.llm.endpoint,
        "model": cfg.llm.model,
        "auth": cfg.llm.auth,
        "timeout_secs": cfg.llm.timeout_secs,
        "max_tokens": cfg.llm.max_tokens,
        "disable_thinking": cfg.llm.disable_thinking,
        "keyword_polish": cfg.llm.keyword_polish,
        "max_calls_per_day": cfg.llm.max_calls_per_day,
        "names_from_links": cfg.llm.names_from_links,
        "key_set": !cfg.llm.api_key.is_empty(),
        "online": !omni_email::llm::is_local_endpoint(&cfg.llm.endpoint),
        "in_use": state.llm.current().describe(),
    })))
}

/// Save and apply: the watcher uses the new settings from its next mail.
pub async fn api_admin_save_llm(
    RequireAdmin(admin): RequireAdmin,
    State(state): State<AppState>,
    Json(payload): Json<LlmSettingsPayload>,
) -> JsonResult {
    let mut cfg = state.config.write().await;
    let (base, model, llm) = llm_settings(&payload, &cfg)?;
    if llm.mode != omni_core::config::LlmMode::Off && model.is_empty() {
        return Err(ApiError::bad_request("Choose a model (Load models lists what the server offers)."));
    }
    // The key first: if it cannot be stored, nothing changes.
    let key_key = omni_core::secrets::keys::LLM_API_KEY;
    if !payload.api_key.trim().is_empty() {
        save_secret(&state, key_key, payload.api_key.trim(), "Could not store the API key.")?;
    } else if payload.clear_key {
        save_secret(&state, key_key, "", "Could not clear the API key.")?;
    } else if !same_base(&base, &cfg.llm.endpoint) && !cfg.llm.api_key.is_empty() {
        // A new provider does not inherit the old one's key.
        save_secret(&state, key_key, "", "Could not clear the API key.")?;
    }
    cfg.llm = llm;
    cfg.save_to_file(&state.config_path).map_err(internal_error("Could not save the configuration."))?;
    // The daemon's assist: page titles with the model off too (P21.4).
    // The new one looks links up as the old one did (P23.2: the social lookup is set once, at start).
    let assist = omni_email::assist::Assist::from_config(&cfg).with_titles_when_off().with_titles(state.llm.current().titles());
    let described = assist.describe();
    state.llm.replace(assist);
    let _ = state.repo.log_audit(
        "WARN",
        "ADMIN",
        &format!("LLM settings changed by {}: {:?}, {described}", admin.email, cfg.llm.mode),
    );
    Ok(Json(serde_json::json!({ "status": "ok", "in_use": described })))
}

/// A real, small JSON request with the unsaved settings, timed.
pub async fn api_admin_test_llm(
    RequireAdmin(_): RequireAdmin,
    State(state): State<AppState>,
    Json(payload): Json<LlmSettingsPayload>,
) -> JsonResult {
    let saved = state.config.read().await.clone();
    let (base, model, llm) = llm_settings(&payload, &saved)?;
    if model.is_empty() {
        return Err(ApiError::bad_request("Choose a model first."));
    }
    let max_tokens = llm.max_tokens;
    let client = omni_email::llm::LlmClient::from_settings(&base, &model, &llm);
    let schema = serde_json::json!({
        "type": "object",
        "properties": { "word": { "type": "string" } },
        "required": ["word"],
        "additionalProperties": false
    });
    let started = std::time::Instant::now();
    let answer = client
        .chat_json(
            "Answer with one JSON object and nothing else: {\"word\": string}.",
            "Transliterate the Greek word ΛΙΜΑΝΙ to uppercase Latin letters.",
            &schema,
            max_tokens,
        )
        .await
        .map_err(|e| ApiError::bad_request(format!("{e:#}")))?;
    Ok(Json(serde_json::json!({
        "status": "ok",
        "seconds": (started.elapsed().as_secs_f64() * 10.0).round() / 10.0,
        "answer": answer,
        "online": client.is_online(),
    })))
}

/// What models the server offers, with the unsaved settings.
pub async fn api_admin_llm_models(
    RequireAdmin(_): RequireAdmin,
    State(state): State<AppState>,
    Json(payload): Json<LlmSettingsPayload>,
) -> JsonResult {
    let saved = state.config.read().await.clone();
    let (base, model, llm) = llm_settings(&payload, &saved)?;
    let models = omni_email::llm::LlmClient::from_settings(&base, &model, &llm)
        .list_models()
        .await
        .map_err(|e| ApiError::bad_request(format!("{e:#}")))?;
    Ok(Json(serde_json::json!({ "models": models })))
}

// ==========================================
// Real-Time Server-Sent Events (SSE)
// ==========================================

/// The text of one stream item. A desk that fell behind lost events: it is told so
/// and reloads, instead of silently showing a stale card.
fn sse_payload(msg: Result<String, tokio_stream::wrappers::errors::BroadcastStreamRecvError>) -> String {
    msg.unwrap_or_else(|_| r#"{"type":"lagged"}"#.to_string())
}

#[derive(Debug, Default, Deserialize)]
pub struct EventsQuery {
    /// `1` from the MCR desk (P11.10): while such a stream is open, the held
    /// videos' approval clocks run. Other panels (admin) leave it out.
    #[serde(default)]
    pub desk: Option<String>,
}

pub async fn api_events(
    RequireMcr(_): RequireMcr,
    Query(query): Query<EventsQuery>,
    State(state): State<AppState>,
) -> Sse<impl Stream<Item = Result<Event, Infallible>>> {
    let rx = state.events.subscribe();
    // Held by the stream: when the tab closes, the stream is dropped and the desk with it.
    let desk = (query.desk.as_deref() == Some("1")).then(|| state.desks.connect());
    let stream = BroadcastStream::new(rx).map(move |msg| {
        let _desk = &desk;
        Ok(Event::default().data(sse_payload(msg)))
    });
    Sse::new(stream).keep_alive(axum::response::sse::KeepAlive::new().interval(Duration::from_secs(15)))
}

/// Minutes between the desk's reminders while a video waits for approval (P11.10).
pub const HELD_REMIND_EVERY_MINS: i64 = 30;

/// What the desk needs for its reminder (P11.10): how many videos wait for
/// approval, since when the oldest, the soonest expiry (moved on while no desk
/// is connected), how often to remind, and whether the clock runs now.
pub async fn api_held_waiting(RequireMcr(_): RequireMcr, State(state): State<AppState>) -> JsonResult {
    let w = state.repo.held_waiting().map_err(internal_error("Could not read the held videos."))?;
    let desks = state.desks.connected();
    Ok(Json(serde_json::json!({
        "count": w.count,
        "oldest_held_at": w.oldest_held_at.map(omni_core::timestamps::format),
        "soonest_expires_at": w.soonest_expires_at.map(omni_core::timestamps::format),
        "remind_every_mins": HELD_REMIND_EVERY_MINS,
        "desks_connected": desks,
        "clock_running": desks > 0,
    })))
}

// ==========================================
// Helpers
// ==========================================


/// Exposed for tests that need the same address parsing the extractors use.
#[doc(hidden)]
pub fn parse_ip(s: &str) -> Option<IpAddr> {
    s.parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_lagged_stream_item_becomes_a_lagged_event() {
        use tokio_stream::wrappers::errors::BroadcastStreamRecvError::Lagged;
        let v: serde_json::Value = serde_json::from_str(&sse_payload(Err(Lagged(7)))).unwrap();
        assert_eq!(v, serde_json::json!({"type": "lagged"}));
        assert_eq!(sse_payload(Ok("{\"type\":\"x\"}".into())), "{\"type\":\"x\"}");
    }

    #[test]
    fn slug_tokens_are_reduced_to_filename_safe_text() {
        assert_eq!(sanitize_token("papadaki", "MCR"), "PAPADAKI");
        assert_eq!(sanitize_token("  1a  ", "1"), "1A");
        // A slug becomes a filename in the playout watchfolder: separators and
        // quotes must never survive into it.
        assert_eq!(sanitize_token("../../etc", "MCR"), "ETC");
        assert_eq!(sanitize_token("a\"b", "MCR"), "A-B");
        assert_eq!(sanitize_token("", "MCR"), "MCR");
        assert_eq!(sanitize_token("Σεισμός", "ASSET"), "SEISMOS");
        assert_eq!(sanitize_token("Παπαδάκη", "MCR"), "PAPADAKI");
        assert_eq!(sanitize_token("---", "MCR"), "MCR");
        assert_eq!(sanitize_token(&"X".repeat(200), "MCR").len(), 40);
    }

    #[test]
    fn only_http_urls_are_submittable() {
        assert!(is_submittable_url("https://www.youtube.com/watch?v=abc"));
        assert!(is_submittable_url("http://neakriti.gr/video/1"));
        assert!(!is_submittable_url("javascript:alert(1)"));
        assert!(!is_submittable_url("data:text/html,<script>"));
        assert!(!is_submittable_url("file:///C:/Windows/System32"));
        assert!(!is_submittable_url(""));
        assert!(!is_submittable_url(&format!("https://x/{}", "a".repeat(3000))));
        assert!(!is_submittable_url("https://x/\u{0}evil"));
    }

    /// P25.10: what the card says for a mail attachment that did not download,
    /// waiting for its next try or final; a locker link keeps its own text.
    #[test]
    fn a_mail_attachments_card_says_whether_it_is_tried_again() {
        use omni_broadcast::errors::{ErrorCode, ATTACHMENT_HINT_EL};
        use omni_core::models::{LateAfter, NewJob};
        let dir = tempfile::tempdir().unwrap();
        let repo = omni_core::repository::Repository::new(dir.path().join("omni.db")).unwrap();
        let parked = |url: &str| {
            let mut new = NewJob::new(url, "1_ANNA_TEST", "ANNA");
            new.status = JobStatus::ManualDownload;
            repo.enqueue(&new, omni_core::repository::DEFAULT_DEDUP_WINDOW_HOURS).unwrap().job_id()
        };
        let card = |id: i64| job_for_desk(&repo, &repo.get_job(id).unwrap().unwrap(), LateAfter::default());
        let id = parked("attachment://m1@example.gr/a1");
        assert_eq!(card(id)["hint"], ATTACHMENT_HINT_EL, "a row from before the tries");

        let at = chrono::Utc::now() + chrono::Duration::minutes(5);
        assert!(repo.attachment_try_failed(id, "not yet", Some(at)).unwrap());
        let v = card(id);
        let clock = at.with_timezone(&chrono::Local).format("%H:%M");
        assert_eq!(
            v["hint"].as_str().unwrap(),
            format!("Το συνημμένο του email δεν κατέβηκε ακόμα. Το σύστημα δοκιμάζει ξανά μόνο του στις {clock}. Δεν χρειάζεται να κάνετε κάτι.")
        );
        assert_eq!((&v["late"], &v["wait_reason"]), (&serde_json::json!(false), &serde_json::Value::Null));

        assert!(repo.attachment_try_failed(id, "not yet", Some(chrono::Utc::now() - chrono::Duration::minutes(1))).unwrap());
        assert!(card(id)["hint"].as_str().unwrap().contains("δοκιμάζει ξανά μόνο του σε λίγο. Δεν"));
        assert!(repo.attachment_try_failed(id, "by hand", None).unwrap());
        assert_eq!(card(id)["hint"], ATTACHMENT_HINT_EL);

        let locker = parked("https://we.tl/t-abc123");
        assert!(card(locker)["hint"].is_null(), "a locker link without a code: the page's own text");
        assert!(repo.retry_job(locker, None).unwrap());
        assert!(repo.lease_job_by_id(locker, "w", 600).unwrap());
        assert!(repo.finish(locker, "w", JobStatus::ManualDownload, Some("MANUAL_DOWNLOAD"), None, None).unwrap());
        assert_eq!(card(locker)["hint"], ErrorCode::ManualDownload.hint_el());
    }

    /// P25.10: a job whose attachment another job of the mail has never asks a
    /// person to put the file into Dalet: it would air twice.
    #[test]
    fn a_card_names_the_job_that_has_the_same_attachment() {
        use omni_broadcast::errors::ATTACHMENT_HINT_EL;
        use omni_core::models::{LateAfter, NewJob};
        let dir = tempfile::tempdir().unwrap();
        let repo = omni_core::repository::Repository::new(dir.path().join("omni.db")).unwrap();
        let parked = |n: u32| {
            let mut new = NewJob::new("attachment://m1@example.gr/a1", format!("{n}_ANNA_TEST"), "ANNA");
            new.status = JobStatus::ManualDownload;
            new.email_message_id = Some("<m1@example.gr>".into());
            repo.enqueue(&new, omni_core::repository::DEFAULT_DEDUP_WINDOW_HOURS).unwrap().job_id()
        };
        let card = |id: i64| job_for_desk(&repo, &repo.get_job(id).unwrap().unwrap(), LateAfter::default())["hint"].as_str().unwrap().to_string();
        let taken = |n: i64| format!("Το ίδιο συνημμένο το έχει η εργασία #{n}. Εδώ δεν χρειάζεται να κάνετε κάτι· πατήστε «Αφαίρεση».");
        let (old, new) = (parked(1), parked(2));
        assert_eq!(card(new), ATTACHMENT_HINT_EL, "the older one has no file");
        let at = chrono::Utc::now() + chrono::Duration::minutes(5);
        for id in [old, new] {
            assert!(repo.attachment_try_failed(id, "not yet", Some(at)).unwrap());
        }
        assert_eq!(card(old), taken(new), "waiting");
        assert!(card(new).contains("δοκιμάζει ξανά μόνο του"));
        assert!(repo.attachment_try_failed(old, "by hand", None).unwrap());
        assert_eq!(card(old), taken(new), "final");

        // Put into Dalet by hand: now the newer one's card says so, waiting and final.
        repo.mark_job_done(old, "mcr").unwrap();
        assert_eq!(card(new), taken(old), "waiting");
        assert!(repo.attachment_try_failed(new, "by hand", None).unwrap());
        assert_eq!(card(new), taken(old), "final");
    }

    /// P11.3a: a NETWORK job that went to review says how many tries it had
    /// and what to do, not that a retry is under way; one still queued keeps
    /// the code's own hint; a login wall keeps its site hint; DELIVERY_FAILED,
    /// HTTP_403 and LOW_DISK keep their own advice in review.
    #[test]
    fn the_desk_hint_says_when_automatic_retries_have_stopped() {
        use omni_broadcast::errors::{exhausted_hint_el, ErrorCode};
        use omni_core::models::NewJob;
        let dir = tempfile::tempdir().unwrap();
        let repo = omni_core::repository::Repository::new(dir.path().join("omni.db")).unwrap();
        let queued = |n: u32, url: &str| {
            repo.enqueue(&NewJob::new(url, format!("{n}_ANNA_TEST"), "ANNA"), omni_core::repository::DEFAULT_DEDUP_WINDOW_HOURS)
                .unwrap()
                .job_id()
        };
        let hint = |id: i64| {
            let job = repo.get_job(id).unwrap().unwrap();
            job_for_desk(&repo, &job, omni_core::models::LateAfter::default())["hint"].as_str().map(str::to_string)
        };

        // Five runs, the last one sent to review.
        let failed = queued(1, "https://news.example/story/1");
        for _ in 0..4 {
            assert_eq!(repo.lease_job("w", 600).unwrap().unwrap().id, failed);
            assert!(repo.requeue_after(failed, "w", chrono::Duration::seconds(-1), "NETWORK", "reset").unwrap());
        }
        assert_eq!(repo.lease_job("w", 600).unwrap().unwrap().id, failed);
        assert!(repo.finish(failed, "w", JobStatus::RequiresReview, Some("NETWORK"), Some("reset"), None).unwrap());
        assert_eq!(repo.get_job(failed).unwrap().unwrap().attempts, 5);
        assert_eq!(hint(failed), Some(exhausted_hint_el(5)));
        assert!(hint(failed).unwrap().contains("μετά από 5 προσπάθειες"));

        // Queued for its next try: the code's own hint.
        let waiting = queued(2, "https://news.example/story/2");
        assert_eq!(repo.lease_job("w", 600).unwrap().unwrap().id, waiting);
        assert!(repo.requeue_after(waiting, "w", chrono::Duration::minutes(5), "NETWORK", "reset").unwrap());
        assert_eq!(hint(waiting).as_deref(), Some(ErrorCode::Network.hint_el()));

        // Not a retried code: unchanged, the login wall naming its site.
        let login = queued(3, "https://twitter.com/someone/status/1");
        assert_eq!(repo.lease_job("w", 600).unwrap().unwrap().id, login);
        assert!(repo.finish(login, "w", JobStatus::RequiresReview, Some("LOGIN_REQUIRED"), Some("login"), None).unwrap());
        assert_eq!(hint(login), Some(omni_broadcast::errors::login_hint_el("x.com", false)));

        // Retried codes whose own hint is the advice MCR needs keep it in review:
        // the share and its rights, a 403's own words, a full disk for the administrator.
        for (n, code) in [(4, ErrorCode::DeliveryFailed), (5, ErrorCode::Http403), (6, ErrorCode::LowDisk)] {
            let id = queued(n, &format!("https://news.example/story/{n}"));
            assert_eq!(repo.lease_job("w", 600).unwrap().unwrap().id, id);
            assert!(repo.finish(id, "w", JobStatus::RequiresReview, Some(code.as_str()), Some("x"), None).unwrap());
            assert_eq!(hint(id).as_deref(), Some(code.hint_el()), "{code}");
        }

        // One run and no retry (the age limit): never «1 προσπάθειες».
        let old = queued(7, "https://news.example/story/7");
        assert_eq!(repo.lease_job("w", 600).unwrap().unwrap().id, old);
        assert!(repo.finish(old, "w", JobStatus::RequiresReview, Some("DOWNLOAD_TIMEOUT"), Some("x"), None).unwrap());
        assert_eq!(hint(old), Some(exhausted_hint_el(1)));
        assert!(hint(old).unwrap().contains("δεν ξαναδοκιμάστηκε αυτόματα"));
    }

    #[test]
    fn password_policy_is_length_based() {
        assert!(validate_password("short").is_err());
        assert!(validate_password("correct-horse-battery").is_ok());
        assert!(validate_password(&"x".repeat(300)).is_err());
    }
}
