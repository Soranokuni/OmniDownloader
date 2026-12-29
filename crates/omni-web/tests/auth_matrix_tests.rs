//! The Phase 2 acceptance test: every route × every kind of caller.
//!
//! Defects W-01 and W-02 were not subtle bugs — they were routes that nobody
//! had decided a policy for. `POST /api/setup` could repoint the playout
//! watchfolder and `POST /api/system/test-email` was a credential oracle for
//! the station mailbox, both without a session.
//!
//! So this file does two things:
//!
//! 1. Drives every route with each class of caller and asserts the outcome.
//! 2. Reads `src/server.rs` and fails if a route exists that this table does
//!    not mention. A policy hole in a *new* route is the failure mode that
//!    actually recurs; a test that only covers today's routes would not see it.

use anyhow::Result;
use axum::body::Body;
use axum::extract::connect_info::MockConnectInfo;
use axum::http::{Request, StatusCode};
use std::net::SocketAddr;
use tempfile::TempDir;
use tower::ServiceExt;

use omni_core::config::AppConfig;
use omni_core::models::UserRole;
use omni_core::repository::Repository;
use omni_web::server::WebServer;
use omni_web::state::AppState;

/// The client address used for "on the allowlist" cases.
const ALLOWLISTED: &str = "10.20.30.40:51000";
/// ...and for "somewhere else on the network".
const OUTSIDER: &str = "192.0.2.77:51000";
/// The machine the daemon runs on.
const LOOPBACK: &str = "127.0.0.1:51000";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Caller {
    /// No session, not on the allowlist.
    Anonymous,
    /// No session, but on `security.mcr_open_networks`.
    AllowlistedIp,
    /// No session, connecting from this machine.
    Loopback,
    /// A logged-in journalist.
    User,
    /// A logged-in MCR operator.
    Mcr,
    /// A logged-in administrator.
    Admin,
}

use Caller::*;

struct Harness {
    router: axum::Router,
    repo: Repository,
    tokens: Tokens,
    _dir: TempDir,
}

#[derive(Default)]
struct Tokens {
    user: String,
    mcr: String,
    admin: String,
}

impl Harness {
    fn new(with_admin: bool) -> Result<Self> {
        Self::build(with_admin.then_some(("it@example.gr", "correct-horse-battery")))
    }

    /// The Admin caller is the first-run `admin` / `Admin` account (P2.14).
    fn with_default_admin() -> Result<Self> {
        Self::build(Some(("admin", "Admin")))
    }

    fn build(admin: Option<(&str, &str)>) -> Result<Self> {
        let dir = TempDir::new()?;
        let repo = Repository::new(dir.path().join("omni.db"))?;

        let mut config = AppConfig::default();
        // The newsroom subnet, as an operator would configure it.
        config.security.mcr_open_networks = vec!["10.20.0.0/16".to_string()];
        // Big limits: the rate limiter has its own tests, and a matrix run
        // makes far more than five login-shaped requests.
        config.security.login_rate_limit_per_5min = 10_000;
        config.security.login_rate_limit_per_account_hour = 10_000;

        let mut tokens = Tokens::default();

        let user_id = repo.create_user(
            "reporter@example.gr",
            "correct-horse-battery",
            UserRole::User,
            "Reporter",
            Some("PAPADAKI"),
        )?;
        tokens.user = omni_core::auth::generate_session_token();
        repo.create_session(user_id, &tokens.user, 1)?;

        let mcr_id = repo.create_user(
            "desk@example.gr",
            "correct-horse-battery",
            UserRole::OpenMcr,
            "MCR Desk",
            None,
        )?;
        tokens.mcr = omni_core::auth::generate_session_token();
        repo.create_session(mcr_id, &tokens.mcr, 1)?;

        if let Some((login, password)) = admin {
            let admin_id = repo.create_user(
                login,
                password,
                UserRole::Admin,
                "Administrator",
                None,
            )?;
            tokens.admin = omni_core::auth::generate_session_token();
            repo.create_session(admin_id, &tokens.admin, 1)?;
        }

        // Job #1 exists, so "404 because the row is missing" can never be
        // mistaken for "404 because the policy hid the route".
        repo.add_job(
            "https://www.youtube.com/watch?v=matrix",
            "1_PAPADAKI_TEST",
            "PAPADAKI",
            "TEST",
            "1",
            0,
            omni_core::models::JobStatus::Pending,
            Some(user_id),
            None,
            None,
        )?;

        let state = AppState::new(repo.clone(), config, dir.path().join("config.json"));
        let router = WebServer::build_router(state);

        Ok(Self {
            router,
            repo,
            tokens,
            _dir: dir,
        })
    }

    async fn request(&self, method: &str, uri: &str, caller: Caller) -> StatusCode {
        self.request_full(method, uri, caller, "{}").await.0
    }

    async fn request_full(&self, method: &str, uri: &str, caller: Caller, json_body: &str) -> (StatusCode, String) {
        let peer: SocketAddr = match caller {
            AllowlistedIp => ALLOWLISTED.parse().unwrap(),
            Loopback => LOOPBACK.parse().unwrap(),
            _ => OUTSIDER.parse().unwrap(),
        };

        let mut builder = Request::builder().method(method).uri(uri);

        if let Some(token) = match caller {
            Caller::User => Some(&self.tokens.user),
            Caller::Mcr => Some(&self.tokens.mcr),
            Caller::Admin => Some(&self.tokens.admin),
            _ => None,
        } {
            builder = builder.header("cookie", format!("omni_session={}", token));
        }

        let body = if method == "GET" {
            Body::empty()
        } else {
            // A state-changing request from the panel always carries the CSRF
            // marker and a same-origin `Origin`; the CSRF tests below cover
            // what happens when it does not.
            builder = builder
                .header("content-type", "application/json")
                .header("x-omni-request", "1")
                .header("host", "mcr.local:8080")
                .header("origin", "http://mcr.local:8080");
            Body::from(json_body.to_string())
        };

        let res = self
            .router
            .clone()
            .layer(MockConnectInfo(peer))
            .oneshot(builder.body(body).unwrap())
            .await
            .unwrap();
        let status = res.status();
        // A live stream (SSE) never ends; its body is not what is asserted.
        if res.headers().get("content-type").is_some_and(|v| v == "text/event-stream") {
            return (status, String::new());
        }
        let bytes = http_body_util::BodyExt::collect(res.into_body()).await.unwrap().to_bytes();
        (status, String::from_utf8_lossy(&bytes).into_owned())
    }
}

/// What we expect a caller to get.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Expect {
    /// Reached the handler. The handler may still 400 on the empty `{}` body
    /// we send — that is fine and means the policy let it through.
    Reached,
    /// Reached the handler, which answers 404 because there is nothing to
    /// serve for job 1 (preview files, P10.6); the policy still let it in.
    ReachedNoFile,
    /// Turned away: 401, 403 or (for pages) a redirect to /login.
    Denied,
    /// Route is not there for this caller at all.
    NotFound,
}

use Expect::*;

fn assert_outcome(route: &str, caller: Caller, expected: Expect, actual: StatusCode) {
    let ok = match expected {
        Reached => !matches!(
            actual,
            StatusCode::UNAUTHORIZED
                | StatusCode::FORBIDDEN
                | StatusCode::NOT_FOUND
                | StatusCode::TEMPORARY_REDIRECT
        ),
        ReachedNoFile => !matches!(
            actual,
            StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN | StatusCode::TEMPORARY_REDIRECT
        ),
        Denied => matches!(
            actual,
            StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN | StatusCode::TEMPORARY_REDIRECT
        ),
        NotFound => actual == StatusCode::NOT_FOUND,
    };
    assert!(
        ok,
        "{route} as {caller:?}: expected {expected:?}, got {actual}"
    );
}

// ==========================================
// The matrix
// ==========================================

/// `(method, uri, [(caller, expectation)])`
type Row = (&'static str, &'static str, &'static [(Caller, Expect)]);

const MATRIX: &[Row] = &[
    // ---- Public ----
    ("GET", "/api/health", &[(Anonymous, Reached), (Admin, Reached)]),
    ("GET", "/login", &[(Anonymous, Reached)]),
    // `metrics.enabled` is off in this matrix's config, so the route is not there for
    // anyone, an Admin included; metrics_tests.rs covers it switched on (P6.5).
    (
        "GET",
        "/metrics",
        &[
            (Anonymous, NotFound),
            (AllowlistedIp, NotFound),
            (Loopback, NotFound),
            (Caller::User, NotFound),
            (Mcr, NotFound),
            (Admin, NotFound),
        ],
    ),
    ("POST", "/api/auth/login", &[(Anonymous, Reached)]),
    ("POST", "/api/auth/logout", &[(Anonymous, Reached)]),
    // `/` always answers, but with a redirect that depends on the caller; it
    // carries no data of its own.
    ("GET", "/", &[(Anonymous, Denied), (Admin, Denied)]),
    // ---- MCR gate ----
    (
        "GET",
        "/mcr",
        &[
            (Anonymous, Denied),
            (AllowlistedIp, Reached),
            (Loopback, Denied),
            (Caller::User, Denied),
            (Mcr, Reached),
            (Admin, Reached),
        ],
    ),
    // The wall board (P12.13): the desk's access rule, read-only.
    (
        "GET",
        "/board",
        &[
            (Anonymous, Denied),
            (AllowlistedIp, Reached),
            (Loopback, Denied),
            (Caller::User, Denied),
            (Mcr, Reached),
            (Admin, Reached),
        ],
    ),
    (
        "GET",
        "/api/jobs",
        &[
            (Anonymous, Denied),
            (AllowlistedIp, Reached),
            (Caller::User, Denied),
            (Mcr, Reached),
            (Admin, Reached),
        ],
    ),
    (
        "POST",
        "/api/jobs",
        &[
            (Anonymous, Denied),
            (AllowlistedIp, Reached),
            (Mcr, Reached),
            (Admin, Reached),
        ],
    ),
    (
        "GET",
        "/api/jobs/1",
        &[(Anonymous, Denied), (AllowlistedIp, Reached), (Admin, Reached)],
    ),
    // The file name a video is delivered under: the desk's to fix (P7.12).
    (
        "POST",
        "/api/jobs/1/rename",
        &[
            (Anonymous, Denied),
            (Caller::User, Denied),
            (AllowlistedIp, Reached),
            (Mcr, Reached),
            (Admin, Reached),
        ],
    ),
    // The forms' live file-name preview (P12.11): read-only, for /user and the desk alike.
    (
        "GET",
        "/api/slug-preview",
        &[
            (Anonymous, Denied),
            (Caller::User, Reached),
            (AllowlistedIp, Reached),
            (Mcr, Reached),
            (Admin, Reached),
        ],
    ),
    (
        "POST",
        "/api/jobs/1/override",
        &[
            (Anonymous, Denied),
            (Caller::User, Denied),
            (AllowlistedIp, Reached),
            (Mcr, Reached),
            (Admin, Reached),
        ],
    ),
    (
        "POST",
        "/api/jobs/1/retry",
        &[(Anonymous, Denied), (Caller::User, Denied), (Mcr, Reached)],
    ),
    // The late strip's «Τώρα» (P11.3b).
    (
        "POST",
        "/api/jobs/1/now",
        &[(Anonymous, Denied), (Caller::User, Denied), (Mcr, Reached)],
    ),    // MCR desk (plan P7.1): download a delivered job again; clear the live list.
    // A long video's source and the piece chosen of it (P23.3).
    (
        "POST",
        "/api/jobs/1/clip",
        &[(Anonymous, Denied), (Caller::User, Denied), (AllowlistedIp, Reached), (Mcr, Reached), (Admin, Reached)],
    ),
    (
        "GET",
        "/api/jobs/1/source",
        &[(Anonymous, Denied), (Caller::User, Denied), (AllowlistedIp, Reached), (Mcr, Reached), (Admin, Reached)],
    ),
    (
        "POST",
        "/api/jobs/1/source/prepare",
        &[(Anonymous, Denied), (Caller::User, Denied), (AllowlistedIp, Reached), (Mcr, Reached), (Admin, Reached)],
    ),
    (
        "GET",
        "/api/jobs/1/source/video",
        &[(Anonymous, Denied), (Caller::User, Denied), (Mcr, ReachedNoFile)],
    ),
    (
        "GET",
        "/api/jobs/1/source/strip",
        &[(Anonymous, Denied), (Caller::User, Denied), (Mcr, ReachedNoFile)],
    ),
    // A video held for approval (P10.5): MCR decides, nobody else.
    (
        "GET",
        "/api/jobs/1/preview/video",
        &[(Anonymous, Denied), (Caller::User, Denied), (Mcr, ReachedNoFile)],
    ),
    (
        "GET",
        "/api/jobs/1/preview/contact",
        &[(Anonymous, Denied), (Caller::User, Denied), (Mcr, ReachedNoFile)],
    ),
    (
        "GET",
        "/api/jobs/1/preview/article",
        &[(Anonymous, Denied), (Caller::User, Denied), (Mcr, ReachedNoFile)],
    ),
    (
        "GET",
        "/api/jobs/1/preview/frame",
        &[(Anonymous, Denied), (Caller::User, Denied), (Mcr, ReachedNoFile)],
    ),
    (
        "POST",
        "/api/jobs/1/approve",
        &[(Anonymous, Denied), (Caller::User, Denied), (Mcr, Reached)],
    ),
    (
        "POST",
        "/api/jobs/1/reject",
        &[(Anonymous, Denied), (Caller::User, Denied), (Mcr, Reached)],
    ),
    (
        "POST",
        "/api/jobs/1/next",
        &[(Anonymous, Denied), (Caller::User, Denied), (Mcr, Reached)],
    ),
    (
        "POST",
        "/api/jobs/1/wrong-video",
        &[(Anonymous, Denied), (Caller::User, Denied), (Mcr, Reached)],
    ),
    (
        "POST",
        "/api/jobs/1/redownload",
        &[(Anonymous, Denied), (Caller::User, Denied), (Mcr, Reached)],
    ),
    (
        "POST",
        "/api/jobs/1/mark-done",
        &[(Anonymous, Denied), (Caller::User, Denied), (Mcr, Reached)],
    ),
    (
        "POST",
        "/api/jobs/1/cancel",
        &[(Anonymous, Denied), (Caller::User, Denied), (Mcr, Reached)],
    ),
    (
        "POST",
        "/api/jobs/1/remove",
        &[(Anonymous, Denied), (Caller::User, Denied), (Mcr, Reached)],
    ),
    (
        "POST",
        "/api/jobs/1/restore",
        &[(Anonymous, Denied), (Caller::User, Denied), (Mcr, Reached)],
    ),
    (
        "POST",
        "/api/jobs/1/done",
        &[(Anonymous, Denied), (Caller::User, Denied), (Mcr, Reached)],
    ),
    (
        "POST",
        "/api/jobs/1/undone",
        &[(Anonymous, Denied), (Caller::User, Denied), (Mcr, Reached)],
    ),
    (
        "POST",
        "/api/jobs/1/archive",
        &[(Anonymous, Denied), (Caller::User, Denied), (Mcr, Reached)],
    ),
    // How the copies into Dalet go (P27.1).
    (
        "GET",
        "/api/jobs/ingest-state",
        &[(Anonymous, Denied), (Caller::User, Denied), (AllowlistedIp, Reached), (Mcr, Reached), (Admin, Reached)],
    ),
    // «Έγινε ingest» and its «Αναίρεση» (P18.28).
    (
        "POST",
        "/api/jobs/1/ingested",
        &[(Anonymous, Denied), (Caller::User, Denied), (Mcr, Reached)],
    ),
    (
        "POST",
        "/api/jobs/1/uningested",
        &[(Anonymous, Denied), (Caller::User, Denied), (Mcr, Reached)],
    ),
    (
        "POST",
        "/api/jobs/clear-finished",
        &[(Anonymous, Denied), (Caller::User, Denied), (Mcr, Reached)],
    ),
    (
        "POST",
        "/api/jobs/review/hide-old",
        &[(Anonymous, Denied), (Caller::User, Denied), (Mcr, Reached)],
    ),
    (
        "POST",
        "/api/jobs/1/offers/queue",
        &[(Anonymous, Denied), (Caller::User, Denied), (Mcr, Reached)],
    ),
    (
        "POST",
        "/api/jobs/1/discard",
        &[(Anonymous, Denied), (Caller::User, Denied), (Mcr, Reached)],
    ),
    (
        "GET",
        "/api/journalists",
        &[(Anonymous, Denied), (AllowlistedIp, Reached), (Admin, Reached)],
    ),
    (
        "POST",
        "/api/journalists",
        &[(Anonymous, Denied), (Caller::User, Denied), (Mcr, Reached)],
    ),
    (
        "POST",
        "/api/journalists/PAPADAKI",
        &[(Anonymous, Denied), (Caller::User, Denied), (Mcr, Reached)],
    ),
    // ---- Taxonomy (plan P4.20): read for the MCR label; edits are admin ----
    (
        "GET",
        "/api/groups",
        &[(Anonymous, Denied), (AllowlistedIp, Reached), (Caller::User, Denied), (Mcr, Reached), (Admin, Reached)],
    ),
    ("POST", "/api/groups", &[
            (Anonymous, Denied),
            (AllowlistedIp, Denied),
            (Caller::User, Denied),
            (Mcr, Denied),
            (Admin, Reached),
        ]),
    ("POST", "/api/groups/NEWS", &[
            (Anonymous, Denied),
            (AllowlistedIp, Denied),
            (Caller::User, Denied),
            (Mcr, Denied),
            (Admin, Reached),
        ]),
    ("POST", "/api/journalists/PAPADAKI/groups", &[
            (Anonymous, Denied),
            (AllowlistedIp, Denied),
            (Caller::User, Denied),
            (Mcr, Denied),
            (Admin, Reached),
        ]),
    // taxonomy.json lists staff and their addresses.
    ("GET", "/api/admin/taxonomy", &[
            (Anonymous, Denied),
            (AllowlistedIp, Denied),
            (Caller::User, Denied),
            (Mcr, Denied),
            (Admin, Reached),
        ]),
    ("GET", "/api/admin/taxonomy/backups", &[
            (Anonymous, Denied),
            (AllowlistedIp, Denied),
            (Caller::User, Denied),
            (Mcr, Denied),
            (Admin, Reached),
        ]),
    ("POST", "/api/admin/taxonomy/backups", &[
            (Anonymous, Denied),
            (AllowlistedIp, Denied),
            (Caller::User, Denied),
            (Mcr, Denied),
            (Admin, Reached),
        ]),
    ("GET", "/api/admin/taxonomy/backups/taxonomy-x.json", &[
            (Anonymous, Denied),
            (AllowlistedIp, Denied),
            (Caller::User, Denied),
            (Mcr, Denied),
            (Admin, Reached),
        ]),
    ("POST", "/api/admin/taxonomy/backups/taxonomy-x.json/restore", &[
            (Anonymous, Denied),
            (AllowlistedIp, Denied),
            (Caller::User, Denied),
            (Mcr, Denied),
            (Admin, Reached),
        ]),
    ("POST", "/api/admin/users/1/active", &[
            (Anonymous, Denied),
            (AllowlistedIp, Denied),
            (Caller::User, Denied),
            (Mcr, Denied),
            (Admin, Reached),
        ]),
    ("POST", "/api/admin/taxonomy", &[
            (Anonymous, Denied),
            (AllowlistedIp, Denied),
            (Caller::User, Denied),
            (Mcr, Denied),
            (Admin, Reached),
        ]),
    (
        "GET",
        "/api/system/status",
        &[(Anonymous, Denied), (AllowlistedIp, Reached), (Admin, Reached)],
    ),
    // The desk's reminder of videos waiting for approval (P11.10): MCR, as the job list.
    ("GET", "/api/held/waiting", &[
            (Anonymous, Denied),
            (AllowlistedIp, Reached),
            (Caller::User, Denied),
            (Mcr, Reached),
            (Admin, Reached),
        ]),
    // The desk's «waiting for a login» card (P11.12): MCR, as the job list.
    ("GET", "/api/cookies/waiting", &[
            (Anonymous, Denied),
            (AllowlistedIp, Reached),
            (Caller::User, Denied),
            (Mcr, Reached),
            (Admin, Reached),
        ]),
    (
        "GET",
        "/api/events",
        &[(Anonymous, Denied), (AllowlistedIp, Reached), (Mcr, Reached)],
    ),
    // MCR mail view (plan P7.8): mail text and senders are newsroom data,
    // so the desk policy: never anonymous, never a reporter.
    (
        "GET",
        "/api/mails",
        &[
            (Anonymous, Denied),
            (AllowlistedIp, Reached),
            (Caller::User, Denied),
            (Mcr, Reached),
            (Admin, Reached),
        ],
    ),
    // Subjects and journalists of recent mail: the same policy (plan P5.4).
    (
        "GET",
        "/api/mails/settled",
        &[
            (Anonymous, Denied),
            (AllowlistedIp, Reached),
            (Caller::User, Denied),
            (Mcr, Reached),
            (Admin, Reached),
        ],
    ),
    (
        "GET",
        "/api/mails/view",
        &[
            (Anonymous, Denied),
            (AllowlistedIp, Reached),
            (Caller::User, Denied),
            (Mcr, Reached),
            (Admin, Reached),
        ],
    ),
    (
        "POST",
        "/api/mails/queue-link",
        &[(Anonymous, Denied), (Caller::User, Denied), (AllowlistedIp, Reached), (Mcr, Reached)],
    ),
    (
        "POST",
        "/api/mails/reprocess",
        &[(Anonymous, Denied), (Caller::User, Denied), (AllowlistedIp, Reached), (Mcr, Reached)],
    ),
    // «Απόρριψη» of a whole mail and its «Επαναφορά» (P18.14): the policy of the mail routes.
    (
        "POST",
        "/api/mails/archive",
        &[(Anonymous, Denied), (Caller::User, Denied), (AllowlistedIp, Reached), (Mcr, Reached), (Admin, Reached)],
    ),
    (
        "POST",
        "/api/mails/unarchive",
        &[(Anonymous, Denied), (Caller::User, Denied), (AllowlistedIp, Reached), (Mcr, Reached), (Admin, Reached)],
    ),
    // The recommended dismissals and the suggested ignore rules (P22.1): the policy of the mail
    // routes. The matrix's `{}` is a 422 for the two posts.
    (
        "POST",
        "/api/mails/dismiss-advised",
        &[(Anonymous, Denied), (Caller::User, Denied), (AllowlistedIp, Reached), (Mcr, Reached), (Admin, Reached)],
    ),
    (
        "GET",
        "/api/mails/suggestions",
        &[(Anonymous, Denied), (Caller::User, Denied), (AllowlistedIp, Reached), (Mcr, Reached), (Admin, Reached)],
    ),
    (
        "POST",
        "/api/mails/suggestions/decline",
        &[(Anonymous, Denied), (Caller::User, Denied), (AllowlistedIp, Reached), (Mcr, Reached), (Admin, Reached)],
    ),
    // «Καθαρισμός λίστας» and its «Αναίρεση» (P18.15): the policy of the mail routes.
    (
        "POST",
        "/api/mails/archive-finished",
        &[(Anonymous, Denied), (Caller::User, Denied), (AllowlistedIp, Reached), (Mcr, Reached), (Admin, Reached)],
    ),
    (
        "POST",
        "/api/mails/unarchive-batch",
        &[(Anonymous, Denied), (Caller::User, Denied), (AllowlistedIp, Reached), (Mcr, Reached), (Admin, Reached)],
    ),
    // «Έγινε ingest (n)» of a whole mail (P18.28): the policy of the mail routes.
    (
        "POST",
        "/api/mails/ingested",
        &[(Anonymous, Denied), (Caller::User, Denied), (AllowlistedIp, Reached), (Mcr, Reached), (Admin, Reached)],
    ),
    // «Να το θυμάμαι για αυτή τη διεύθυνση» (P11.11a): the policy of the mail routes.
    (
        "POST",
        "/api/mails/remember-sender",
        &[(Anonymous, Denied), (Caller::User, Denied), (AllowlistedIp, Reached), (Mcr, Reached), (Admin, Reached)],
    ),
    // «Αγνόηση και των επόμενων» (P18.13): as remember-sender (lead decision D3).
    (
        "POST",
        "/api/mails/ignore-rule",
        &[(Anonymous, Denied), (Caller::User, Denied), (AllowlistedIp, Reached), (Mcr, Reached), (Admin, Reached)],
    ),
    (
        "POST",
        "/api/mails/ignore-rule/preview",
        &[(Anonymous, Denied), (Caller::User, Denied), (AllowlistedIp, Reached), (Mcr, Reached), (Admin, Reached)],
    ),
    // P19.5a: the desk takes back its own fresh rule; the matrix's `{}` is a 422 (no id).
    (
        "POST",
        "/api/mails/ignore-rule/undo",
        &[(Anonymous, Denied), (Caller::User, Denied), (AllowlistedIp, Reached), (Mcr, Reached), (Admin, Reached)],
    ),
    // ---- Logged in ----
    (
        "GET",
        "/user",
        &[
            (Anonymous, Denied),
            (AllowlistedIp, Denied),
            (Caller::User, Reached),
            (Admin, Reached),
        ],
    ),
    (
        "GET",
        "/api/auth/me",
        &[(Anonymous, Denied), (AllowlistedIp, Denied), (Caller::User, Reached)],
    ),
    (
        "GET",
        "/api/jobs/mine",
        &[(Anonymous, Denied), (AllowlistedIp, Denied), (Caller::User, Reached)],
    ),
    // The journalist's own panel (P7.3). A plain user reaches all of it; MCR and
    // admin accounts are accounts too. Cancel answers 404 for job 1 (not theirs, or
    // already cancelled or discarded by an earlier row), so it is ReachedNoFile for all.
    (
        "POST",
        "/api/user/jobs",
        &[
            (Anonymous, Denied),
            (AllowlistedIp, Denied),
            (Caller::User, Reached),
            (Mcr, Reached),
            (Admin, Reached),
        ],
    ),
    (
        "POST",
        "/api/user/jobs/1/cancel",
        &[
            (Anonymous, Denied),
            (AllowlistedIp, Denied),
            (Caller::User, ReachedNoFile),
            (Mcr, ReachedNoFile),
            (Admin, ReachedNoFile),
        ],
    ),
    (
        "GET",
        "/api/user/prefs",
        &[(Anonymous, Denied), (AllowlistedIp, Denied), (Caller::User, Reached), (Mcr, Reached)],
    ),
    (
        "PUT",
        "/api/user/prefs",
        &[(Anonymous, Denied), (AllowlistedIp, Denied), (Caller::User, Reached), (Mcr, Reached)],
    ),
    (
        "POST",
        "/api/auth/password",
        &[(Anonymous, Denied), (AllowlistedIp, Denied), (Caller::User, Reached)],
    ),
    // ---- First-setup wizard and settings (P7.12) ----
    ("POST", "/api/setup/wizard/account", &[(Anonymous, Denied), (Caller::User, Denied), (Mcr, Denied), (Admin, Denied)]),
    ("GET", "/api/admin/settings", &[(Anonymous, Denied), (AllowlistedIp, Denied), (Caller::User, Denied), (Mcr, Denied), (Admin, Reached)]),
    ("GET", "/api/admin/settings/answer-file", &[(Anonymous, Denied), (AllowlistedIp, Denied), (Caller::User, Denied), (Mcr, Denied), (Admin, Reached)]),
    ("POST", "/api/admin/settings/watchfolder/test", &[(Anonymous, Denied), (Caller::User, Denied), (Mcr, Denied), (Admin, Reached)]),
    ("POST", "/api/admin/settings/watchfolder", &[(Anonymous, Denied), (Caller::User, Denied), (Mcr, Denied), (Admin, Reached)]),
    ("POST", "/api/admin/settings/ingest-copy/test", &[(Anonymous, Denied), (AllowlistedIp, Denied), (Caller::User, Denied), (Mcr, Denied), (Admin, Reached)]),
    ("POST", "/api/admin/settings/ingest-copy", &[(Anonymous, Denied), (AllowlistedIp, Denied), (Caller::User, Denied), (Mcr, Denied), (Admin, Reached)]),
    ("POST", "/api/admin/settings/mail", &[(Anonymous, Denied), (Caller::User, Denied), (Mcr, Denied), (Admin, Reached)]),
    ("POST", "/api/admin/settings/advanced", &[(Anonymous, Denied), (Caller::User, Denied), (Mcr, Denied), (Admin, Reached)]),
    ("POST", "/api/admin/settings/complete", &[(Anonymous, Denied), (Caller::User, Denied), (Mcr, Denied), (Admin, Reached)]),
    // The wizard's last steps (P13.4): admin only. Job 1 is no test download: 404 for the admin.
    ("POST", "/api/admin/setup/test-download", &[(Anonymous, Denied), (AllowlistedIp, Denied), (Caller::User, Denied), (Mcr, Denied), (Admin, Reached)]),
    ("GET", "/api/admin/setup/test-download/1", &[(Anonymous, Denied), (AllowlistedIp, Denied), (Caller::User, Denied), (Mcr, Denied), (Admin, ReachedNoFile)]),
    ("POST", "/api/admin/journalists/import", &[(Anonymous, Denied), (AllowlistedIp, Denied), (Caller::User, Denied), (Mcr, Denied), (Admin, Reached)]),
    // The operation form (P13.5): admin only.
    ("POST", "/api/admin/settings/operation", &[(Anonymous, Denied), (AllowlistedIp, Denied), (Caller::User, Denied), (Mcr, Denied), (Admin, Reached)]),
    // The speed test (P22.6): admin only. The harness has none, so the start is a 409, which is reaching it.
    ("GET", "/api/admin/performance/test", &[(Anonymous, Denied), (AllowlistedIp, Denied), (Caller::User, Denied), (Mcr, Denied), (Admin, Reached)]),
    ("POST", "/api/admin/performance/test", &[(Anonymous, Denied), (AllowlistedIp, Denied), (Caller::User, Denied), (Mcr, Denied), (Admin, Reached)]),
    ("POST", "/api/admin/performance/test/cancel", &[(Anonymous, Denied), (AllowlistedIp, Denied), (Caller::User, Denied), (Mcr, Denied), (Admin, Reached)]),
    // The diagnostics package (P13.8): admin only; it holds the logs.
    ("GET", "/api/admin/diagnostics.zip", &[(Anonymous, Denied), (AllowlistedIp, Denied), (Caller::User, Denied), (Mcr, Denied), (Admin, Reached)]),
    // «Επανεκκίνηση υπηρεσίας» (P13.2): admin only. The harness has no service, so the
    // admin gets 409 NOT_A_SERVICE, which is reaching it.
    ("POST", "/api/admin/restart-service", &[(Anonymous, Denied), (AllowlistedIp, Denied), (Caller::User, Denied), (Mcr, Denied), (Admin, Reached)]),
    // ---- Admin ----
    (
        "GET",
        "/admin",
        &[
            (Anonymous, Denied),
            (AllowlistedIp, Denied),
            (Caller::User, Denied),
            (Mcr, Denied),
            (Admin, Reached),
        ],
    ),
    (
        "GET",
        "/api/admin/users",
        &[
            (Anonymous, Denied),
            (AllowlistedIp, Denied),
            (Caller::User, Denied),
            (Mcr, Denied),
            (Admin, Reached),
        ],
    ),
    (
        "POST",
        "/api/setup/wizard/account",
        &[(Anonymous, Denied), (Caller::User, Denied), (Mcr, Denied), (Admin, Denied)],
    ),
    (
        "GET",
        "/api/admin/settings",
        &[(Anonymous, Denied), (AllowlistedIp, Denied), (Caller::User, Denied), (Mcr, Denied), (Admin, Reached)],
    ),
    (
        "GET",
        "/api/admin/settings/answer-file",
        &[(Anonymous, Denied), (AllowlistedIp, Denied), (Caller::User, Denied), (Mcr, Denied), (Admin, Reached)],
    ),
    (
        "POST",
        "/api/admin/settings/watchfolder/test",
        &[(Anonymous, Denied), (Caller::User, Denied), (Mcr, Denied), (Admin, Reached)],
    ),
    (
        "POST",
        "/api/admin/settings/watchfolder",
        &[(Anonymous, Denied), (Caller::User, Denied), (Mcr, Denied), (Admin, Reached)],
    ),
    (
        "POST",
        "/api/admin/settings/mail",
        &[(Anonymous, Denied), (Caller::User, Denied), (Mcr, Denied), (Admin, Reached)],
    ),
    (
        "POST",
        "/api/admin/settings/advanced",
        &[(Anonymous, Denied), (Caller::User, Denied), (Mcr, Denied), (Admin, Reached)],
    ),
    (
        "POST",
        "/api/admin/settings/complete",
        &[(Anonymous, Denied), (Caller::User, Denied), (Mcr, Denied), (Admin, Reached)],
    ),
    (
        "POST",
        "/api/admin/users",
        &[(Anonymous, Denied), (Mcr, Denied), (Admin, Reached)],
    ),
    (
        "POST",
        "/api/admin/users/1/password",
        &[(Anonymous, Denied), (Mcr, Denied), (Admin, Reached)],
    ),
    (
        "POST",
        "/api/admin/purge",
        &[(Anonymous, Denied), (Mcr, Denied), (Admin, Reached)],
    ),
    (
        "POST",
        "/api/admin/vacuum",
        &[(Anonymous, Denied), (Mcr, Denied), (Admin, Reached)],
    ),
    (
        "GET",
        "/api/admin/dependencies",
        &[(Anonymous, Denied), (AllowlistedIp, Denied), (Mcr, Denied)],
    ),
    (
        "POST",
        "/api/admin/update-ytdl",
        &[(Anonymous, Denied), (Caller::User, Denied), (Mcr, Denied)],
    ),
    (
        "POST",
        "/api/admin/rollback-ytdl",
        &[(Anonymous, Denied), (Caller::User, Denied), (Mcr, Denied)],
    ),
    // The toolchain card's Install / Repair (P9.3): admin only. An unknown
    // tool name keeps the admin's request from starting a download here (400).
    (
        "GET",
        "/api/admin/tools",
        &[
            (Anonymous, Denied),
            (AllowlistedIp, Denied),
            (Caller::User, Denied),
            (Mcr, Denied),
            (Admin, Reached),
        ],
    ),
    (
        "POST",
        "/api/admin/tools/nosuchtool/install",
        &[
            (Anonymous, Denied),
            (AllowlistedIp, Denied),
            (Caller::User, Denied),
            (Mcr, Denied),
            (Admin, Reached),
        ],
    ),
    (
        "GET",
        "/api/admin/maintenance",
        &[
            (Anonymous, Denied),
            (AllowlistedIp, Denied),
            (Mcr, Denied),
            (Admin, Reached),
        ],
    ),
    (
        "POST",
        "/api/admin/maintenance/vacuum/run",
        &[(Anonymous, Denied), (Caller::User, Denied), (Mcr, Denied)],
    ),
    // Self-check links (plan P6.7): admin only, like the rest of maintenance.
    (
        "GET",
        "/api/admin/selfcheck",
        &[
            (Anonymous, Denied),
            (AllowlistedIp, Denied),
            (Mcr, Denied),
            (Admin, Reached),
        ],
    ),
    (
        "POST",
        "/api/admin/selfcheck/links",
        &[(Anonymous, Denied), (Caller::User, Denied), (Mcr, Denied)],
    ),
    (
        "POST",
        "/api/admin/selfcheck/links/1/delete",
        &[(Anonymous, Denied), (Caller::User, Denied), (Mcr, Denied)],
    ),
    // Sites, recipes and the repair report (P10.15a): admin only.
    ("GET", "/api/admin/sites", &[
            (Anonymous, Denied),
            (AllowlistedIp, Denied),
            (Caller::User, Denied),
            (Mcr, Denied),
            (Admin, Reached),
        ]),
    ("POST", "/api/admin/sites/news.example/check", &[
            (Anonymous, Denied),
            (AllowlistedIp, Denied),
            (Caller::User, Denied),
            (Mcr, Denied),
            (Admin, Reached),
        ]),
    ("GET", "/api/admin/recipes", &[
            (Anonymous, Denied),
            (AllowlistedIp, Denied),
            (Caller::User, Denied),
            (Mcr, Denied),
            (Admin, Reached),
        ]),
    ("GET", "/api/admin/recipes/export", &[
            (Anonymous, Denied),
            (AllowlistedIp, Denied),
            (Caller::User, Denied),
            (Mcr, Denied),
            (Admin, Reached),
        ]),
    ("POST", "/api/admin/recipes/import", &[
            (Anonymous, Denied),
            (AllowlistedIp, Denied),
            (Caller::User, Denied),
            (Mcr, Denied),
            (Admin, Reached),
        ]),
    ("POST", "/api/admin/recipes/1/suspend", &[
            (Anonymous, Denied),
            (AllowlistedIp, Denied),
            (Caller::User, Denied),
            (Mcr, Denied),
            (Admin, Reached),
        ]),
    ("POST", "/api/admin/recipes/1/retire", &[
            (Anonymous, Denied),
            (AllowlistedIp, Denied),
            (Caller::User, Denied),
            (Mcr, Denied),
            (Admin, Reached),
        ]),
    // The players learned from MCR's decisions and their «Forget» (P21.6e): admin only.
    ("GET", "/api/admin/player-hosts", &[
            (Anonymous, Denied),
            (AllowlistedIp, Denied),
            (Caller::User, Denied),
            (Mcr, Denied),
            (Admin, Reached),
        ]),
    // The handler answers 404: the test database has learned no player.
    ("POST", "/api/admin/player-hosts/player.example/forget", &[
            (Anonymous, Denied),
            (AllowlistedIp, Denied),
            (Caller::User, Denied),
            (Mcr, Denied),
            (Admin, ReachedNoFile),
        ]),
    ("GET", "/api/admin/repair-report", &[
            (Anonymous, Denied),
            (AllowlistedIp, Denied),
            (Caller::User, Denied),
            (Mcr, Denied),
            (Admin, Reached),
        ]),
    // What the repair ladder in shadow would have fixed, and the switch to hold (P11.9): admin only.
    ("GET", "/api/admin/repair/shadow", &[
            (Anonymous, Denied),
            (AllowlistedIp, Denied),
            (Caller::User, Denied),
            (Mcr, Denied),
            (Admin, Reached),
        ]),
    ("POST", "/api/admin/repair/hold", &[
            (Anonymous, Denied),
            (AllowlistedIp, Denied),
            (Caller::User, Denied),
            (Mcr, Denied),
            (Admin, Reached),
        ]),
    // The autonomy report (P11.0): admin only.
    ("GET", "/api/admin/autonomy-report", &[
            (Anonymous, Denied),
            (AllowlistedIp, Denied),
            (Caller::User, Denied),
            (Mcr, Denied),
            (Admin, Reached),
        ]),
    // Cookie jars for login-walled sites (P3.5): admin only.
    ("GET", "/api/admin/cookies", &[
            (Anonymous, Denied),
            (AllowlistedIp, Denied),
            (Caller::User, Denied),
            (Mcr, Denied),
            (Admin, Reached),
        ]),
    ("POST", "/api/admin/cookies", &[
            (Anonymous, Denied),
            (AllowlistedIp, Denied),
            (Caller::User, Denied),
            (Mcr, Denied),
            (Admin, Reached),
        ]),
    ("POST", "/api/admin/cookies/x.com/delete", &[
            (Anonymous, Denied),
            (AllowlistedIp, Denied),
            (Caller::User, Denied),
            (Mcr, Denied),
            (Admin, Reached),
        ]),
    ("POST", "/api/admin/cookies/x.com/test", &[
            (Anonymous, Denied),
            (AllowlistedIp, Denied),
            (Caller::User, Denied),
            (Mcr, Denied),
            (Admin, Reached),
        ]),
    // The end-to-end benchmark (P6.4): admin only.
    ("GET", "/api/admin/benchmarks", &[
            (Anonymous, Denied),
            (AllowlistedIp, Denied),
            (Caller::User, Denied),
            (Mcr, Denied),
            (Admin, Reached),
        ]),
    ("POST", "/api/admin/benchmarks/run", &[
            (Anonymous, Denied),
            (AllowlistedIp, Denied),
            (Caller::User, Denied),
            (Mcr, Denied),
            (Admin, Reached),
        ]),
    // ReachedNoFile: the handler answers 404 for a run that does not exist.
    ("GET", "/api/admin/benchmarks/runs/1", &[
            (Anonymous, Denied),
            (AllowlistedIp, Denied),
            (Caller::User, Denied),
            (Mcr, Denied),
            (Admin, ReachedNoFile),
        ]),
    // The admin's Test URL (P10.15b): a dry run, admin only.
    ("GET", "/api/admin/test-url", &[
            (Anonymous, Denied),
            (AllowlistedIp, Denied),
            (Caller::User, Denied),
            (Mcr, Denied),
            (Admin, Reached),
        ]),
    ("POST", "/api/admin/test-url", &[
            (Anonymous, Denied),
            (AllowlistedIp, Denied),
            (Caller::User, Denied),
            (Mcr, Denied),
            (Admin, Reached),
        ]),
    (
        "GET",
        "/api/secrets",
        &[
            (Anonymous, Denied),
            (AllowlistedIp, Denied),
            (Caller::User, Denied),
            (Mcr, Denied),
            (Admin, Reached),
        ],
    ),
    (
        "GET",
        "/api/system/logs",
        &[
            (Anonymous, Denied),
            (AllowlistedIp, Denied),
            (Mcr, Denied),
            (Admin, Reached),
        ],
    ),
    (
        "POST",
        "/api/system/test-email",
        &[
            (Anonymous, Denied),
            (AllowlistedIp, Denied),
            (Caller::User, Denied),
            (Mcr, Denied),
            (Admin, Reached),
        ],
    ),
    // ---- LLM settings (plan P4.22): the key and where mail text goes ----
    ("GET", "/api/admin/llm", &[
            (Anonymous, Denied),
            (AllowlistedIp, Denied),
            (Caller::User, Denied),
            (Mcr, Denied),
            (Admin, Reached),
        ]),
    ("POST", "/api/admin/llm", &[
            (Anonymous, Denied),
            (AllowlistedIp, Denied),
            (Caller::User, Denied),
            (Mcr, Denied),
            (Admin, Reached),
        ]),
    ("POST", "/api/admin/llm/test", &[
            (Anonymous, Denied),
            (AllowlistedIp, Denied),
            (Caller::User, Denied),
            (Mcr, Denied),
            (Admin, Reached),
        ]),
    ("POST", "/api/admin/llm/models", &[
            (Anonymous, Denied),
            (AllowlistedIp, Denied),
            (Caller::User, Denied),
            (Mcr, Denied),
            (Admin, Reached),
        ]),
    // ---- Handled mail (plan P4.25): subjects and senders; reprocess ----
    ("GET", "/api/admin/mail", &[
            (Anonymous, Denied),
            (AllowlistedIp, Denied),
            (Caller::User, Denied),
            (Mcr, Denied),
            (Admin, Reached),
        ]),
    ("POST", "/api/admin/mail/reprocess", &[
            (Anonymous, Denied),
            (AllowlistedIp, Denied),
            (Caller::User, Denied),
            (Mcr, Denied),
            (Admin, Reached),
        ]),
    // Mail ignore rules in /admin (P18.13).
    ("GET", "/api/admin/mail-rules", &[
            (Anonymous, Denied),
            (AllowlistedIp, Denied),
            (Caller::User, Denied),
            (Mcr, Denied),
            (Admin, Reached),
        ]),
    ("POST", "/api/admin/mail-rules", &[
            (Anonymous, Denied),
            (AllowlistedIp, Denied),
            (Caller::User, Denied),
            (Mcr, Denied),
            (Admin, Reached),
        ]),
    ("POST", "/api/admin/mail-rules/1", &[
            (Anonymous, Denied),
            (AllowlistedIp, Denied),
            (Caller::User, Denied),
            (Mcr, Denied),
            (Admin, Reached),
        ]),
    ("POST", "/api/admin/mail-rules/1/enabled", &[
            (Anonymous, Denied),
            (AllowlistedIp, Denied),
            (Caller::User, Denied),
            (Mcr, Denied),
            (Admin, Reached),
        ]),
    ("POST", "/api/admin/mail-rules/1/delete", &[
            (Anonymous, Denied),
            (AllowlistedIp, Denied),
            (Caller::User, Denied),
            (Mcr, Denied),
            (Admin, Reached),
        ]),
    // The assist journal in /admin (P18.30).
    ("GET", "/api/admin/assist-journal", &[
            (Anonymous, Denied),
            (AllowlistedIp, Denied),
            (Caller::User, Denied),
            (Mcr, Denied),
            (Admin, Reached),
        ]),
    ("GET", "/api/admin/assist-journal.csv", &[
            (Anonymous, Denied),
            (AllowlistedIp, Denied),
            (Caller::User, Denied),
            (Mcr, Denied),
            (Admin, Reached),
        ]),
    // ---- The first-run page and its endpoints are gone (P13.3): a 404 for
    //      everyone, an administrator and a loopback client included.
    (
        "GET",
        "/setup",
        &[
            (Anonymous, NotFound),
            (Loopback, NotFound),
            (AllowlistedIp, NotFound),
            (Caller::User, NotFound),
            (Mcr, NotFound),
            (Admin, NotFound),
        ],
    ),
    (
        "POST",
        "/api/setup",
        &[
            (Anonymous, NotFound),
            (Loopback, NotFound),
            (AllowlistedIp, NotFound),
            (Caller::User, NotFound),
            (Mcr, NotFound),
            (Admin, NotFound),
        ],
    ),
    (
        "GET",
        "/api/setup/state",
        &[(Anonymous, NotFound), (Loopback, NotFound), (Admin, NotFound)],
    ),
    // ---- Static assets carry no data ----
    ("GET", "/static/app.css", &[(Anonymous, Reached)]),
    // Last on purpose: a successful call here ends every session for the
    // account, so any row after it would be testing a logged-out caller and
    // failing for the wrong reason.
    (
        "POST",
        "/api/auth/logout-all",
        &[(Anonymous, Denied), (AllowlistedIp, Denied), (Caller::User, Reached)],
    ),
];

#[tokio::test]
async fn every_route_enforces_its_documented_policy() -> Result<()> {
    let h = Harness::new(true)?;

    for (method, uri, cases) in MATRIX {
        for (caller, expected) in cases.iter() {
            let status = h.request(method, uri, *caller).await;
            assert_outcome(&format!("{method} {uri}"), *caller, *expected, status);
        }
    }
    Ok(())
}

/// P2.14: a session of the first-run account, while its password is the default,
/// is refused everywhere except the routes that let it change that password.
/// Driven by MATRIX, so a route added later is restricted until someone decides
/// otherwise.
#[tokio::test]
async fn a_default_admin_session_reaches_only_the_password_change_routes() -> Result<()> {
    let mut h = Harness::with_default_admin()?;
    let admin_id = h.repo.get_user_by_email("admin")?.unwrap().id;

    const ALLOWED: &[(&str, &str)] = &[
        ("GET", "/api/auth/me"),
        ("POST", "/api/auth/password"),
        ("POST", "/api/auth/logout"),
        ("POST", "/api/auth/logout-all"),
        ("POST", "/api/admin/users"),
        ("POST", "/api/setup/wizard/account"),
        ("GET", "/api/admin/users"),
    ];

    let mut checked = 0;
    let mut refused_api = 0;
    for (method, uri, cases) in MATRIX {
        // Public routes need no session at all, so the default account's limit is moot.
        if cases.iter().any(|(c, e)| *c == Anonymous && matches!(e, Reached | ReachedNoFile)) {
            continue;
        }
        {
            // Ends every session of the account; the password change has its own step below.
            if *method == "POST" && *uri == "/api/auth/logout-all" {
                continue;
            }
            // Whatever the row says about Admin: the default session is sent to every
            // non-public row, so a route that bars admins today is still covered.
            let (status, body) = h.request_full(method, uri, Admin, "{}").await;
            checked += 1;
            let route = format!("{method} {uri}");
            if ALLOWED.contains(&(*method, *uri)) {
                assert!(
                    !matches!(status, StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN | StatusCode::NOT_FOUND),
                    "{route}: the default session must reach it, got {status}"
                );
            } else if matches!(*uri, "/api/setup" | "/api/setup/state") {
                // Removed (P13.3): nothing answers there, for anyone.
                assert_eq!(status, StatusCode::NOT_FOUND, "{route}");
            } else if uri.starts_with("/api/") {
                assert_eq!(status, StatusCode::FORBIDDEN, "{route}: {body}");
                assert!(body.contains("PASSWORD_CHANGE_REQUIRED"), "{route}: {body}");
                refused_api += 1;
            } else {
                // Pages: the admin page is served (it shows the change form), the
                // removed first-run page is a 404, everything else bounces.
                match *uri {
                    "/admin" => assert_eq!(status, StatusCode::OK, "{route}"),
                    "/setup" => assert_eq!(status, StatusCode::NOT_FOUND, "{route}"),
                    "/" => assert_eq!(status, StatusCode::TEMPORARY_REDIRECT, "{route}"),
                    _ => assert!(
                        matches!(status, StatusCode::TEMPORARY_REDIRECT | StatusCode::NOT_FOUND),
                        "{route}: {status}"
                    ),
                }
            }
        }
    }
    assert!(checked > 90 && refused_api > 80, "the loop covered too little: {checked} / {refused_api}");

    // The password change itself clears the limit with no restart: a fresh
    // session of the same account then reaches every row an Admin reaches.
    let (status, body) = h
        .request_full(
            "POST",
            "/api/auth/password",
            Admin,
            r#"{"current_password":"Admin","new_password":"a-brand-new-passphrase"}"#,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    h.tokens.admin = omni_core::auth::generate_session_token();
    h.repo.create_session(admin_id, &h.tokens.admin, 1)?;

    for (method, uri, cases) in MATRIX {
        for (caller, expected) in cases.iter() {
            if *caller == Admin {
                let status = h.request(method, uri, Admin).await;
                assert_outcome(&format!("{method} {uri} (after the change)"), Admin, *expected, status);
            }
        }
    }
    Ok(())
}

/// The defects, named, so a regression reads as itself in the test output.
#[tokio::test]
async fn w01_anonymous_callers_cannot_repoint_the_watchfolder() -> Result<()> {
    let h = Harness::new(true)?;

    let payload = serde_json::json!({
        "graph_tenant_id": "attacker-tenant",
        "graph_client_id": "attacker-app",
        "graph_mailbox": "attacker@evil.example",
        "graph_client_secret": "hunter2",
        "ollama_endpoint": "http://evil.example",
        "ollama_model": "x",
        "watchfolder_path": "\\\\attacker\\share"
    });

    for caller in [Anonymous, AllowlistedIp, Loopback, Caller::User, Mcr] {
        let peer: SocketAddr = match caller {
            AllowlistedIp => ALLOWLISTED.parse().unwrap(),
            Loopback => LOOPBACK.parse().unwrap(),
            _ => OUTSIDER.parse().unwrap(),
        };
        let mut builder = Request::builder()
            .method("POST")
            .uri("/api/setup")
            .header("content-type", "application/json")
            .header("x-omni-request", "1")
            .header("host", "mcr.local")
            .header("origin", "http://mcr.local");
        if let Some(token) = match caller {
            Caller::User => Some(&h.tokens.user),
            Mcr => Some(&h.tokens.mcr),
            _ => None,
        } {
            builder = builder.header("cookie", format!("omni_session={}", token));
        }
        let res = h
            .router
            .clone()
            .layer(MockConnectInfo(peer))
            .oneshot(builder.body(Body::from(payload.to_string()))?)
            .await?;
        assert_eq!(
            res.status(),
            StatusCode::NOT_FOUND,
            "{caller:?} must not reach /api/setup: the route is gone (P13.3)"
        );
    }

    // And the config on disk was never written.
    assert!(!h._dir.path().join("config.json").exists());
    Ok(())
}

/// P13.3: a database with no administrator has no first-run page, not even from this
/// machine. The way in is the first-run account the daemon creates on a new database,
/// which signs in from this machine only; the wizard on /admin takes it from there.
#[tokio::test]
async fn a_new_database_has_no_setup_page_and_the_first_run_account_is_the_way_in() -> Result<()> {
    let h = Harness::new(false)?;
    assert!(!h.repo.has_active_admin()?);
    for caller in [Loopback, AllowlistedIp, Anonymous] {
        assert_eq!(h.request("GET", "/setup", caller).await, StatusCode::NOT_FOUND, "{caller:?}");
        assert_eq!(h.request("POST", "/api/setup", caller).await, StatusCode::NOT_FOUND, "{caller:?}");
    }

    // What the daemon does at start on a database with no users and no history.
    let dir = TempDir::new()?;
    let fresh = Repository::new(dir.path().join("omni.db"))?;
    assert!(fresh.ensure_default_admin()?, "a brand-new database gets the first-run account");
    // ...which is how the harness below starts.
    let h = Harness::with_default_admin()?;
    let login = r#"{"email":"admin","password":"Admin"}"#;
    let (status, body) = h.request_full("POST", "/api/auth/login", Loopback, login).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(body.contains(r#""password_change_required":true"#), "{body}");
    // From the newsroom network it is refused like a wrong password.
    let (status, _) = h.request_full("POST", "/api/auth/login", AllowlistedIp, login).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    Ok(())
}

#[tokio::test]
async fn w04_no_default_admin_is_seeded_into_a_fresh_database() -> Result<()> {
    let dir = TempDir::new()?;
    let repo = Repository::new(dir.path().join("omni.db"))?;

    assert!(
        !repo.has_active_admin()?,
        "a fresh database must not come with an administrator"
    );
    assert!(
        repo.get_user_by_email("admin@newsroom.local")?.is_none(),
        "the published default account must not exist"
    );
    assert!(repo.list_users()?.is_empty());
    Ok(())
}

// ==========================================
// CSRF
// ==========================================

async fn post_with(
    h: &Harness,
    headers: &[(&str, &str)],
    caller_token: &str,
) -> StatusCode {
    let mut builder = Request::builder()
        .method("POST")
        .uri("/api/jobs/1/retry")
        .header("cookie", format!("omni_session={}", caller_token));
    for (k, v) in headers {
        builder = builder.header(*k, *v);
    }
    h.router
        .clone()
        .layer(MockConnectInfo(OUTSIDER.parse::<SocketAddr>().unwrap()))
        .oneshot(builder.body(Body::empty()).unwrap())
        .await
        .unwrap()
        .status()
}

#[tokio::test]
async fn w07_state_changing_requests_need_the_panel_marker_and_a_same_origin() -> Result<()> {
    let h = Harness::new(true)?;
    let token = h.tokens.mcr.clone();

    // A cross-site form post: the browser sends the session cookie, but cannot
    // set a custom header.
    assert_eq!(
        post_with(
            &h,
            &[("host", "mcr.local"), ("origin", "https://evil.example")],
            &token
        )
        .await,
        StatusCode::FORBIDDEN
    );

    // Marker present but the origin is someone else's page.
    assert_eq!(
        post_with(
            &h,
            &[
                ("x-omni-request", "1"),
                ("host", "mcr.local"),
                ("origin", "https://evil.example")
            ],
            &token
        )
        .await,
        StatusCode::FORBIDDEN
    );

    // The panel's own request.
    assert_ne!(
        post_with(
            &h,
            &[
                ("x-omni-request", "1"),
                ("host", "mcr.local"),
                ("origin", "http://mcr.local")
            ],
            &token
        )
        .await,
        StatusCode::FORBIDDEN
    );

    // A stripped Origin/Referer (some corporate proxies) is accepted when the
    // marker is there — see the note on `csrf_guard`.
    assert_ne!(
        post_with(&h, &[("x-omni-request", "1"), ("host", "mcr.local")], &token).await,
        StatusCode::FORBIDDEN
    );

    // GET is never blocked by the guard.
    let status = h.request("GET", "/api/jobs?view=live", Mcr).await;
    assert_eq!(status, StatusCode::OK);
    Ok(())
}

/// Approving or rejecting a held video (P10.5) is a state-changing POST: the
/// panel marker is required like on every other one.
#[tokio::test]
async fn approving_or_rejecting_a_held_video_needs_the_csrf_marker() -> Result<()> {
    let h = Harness::new(true)?;
    for uri in ["/api/jobs/1/clip", "/api/jobs/1/source/prepare", "/api/jobs/1/approve", "/api/jobs/1/reject", "/api/jobs/1/next", "/api/jobs/1/wrong-video"] {
        let send = |headers: &[(&str, &str)]| {
            let mut builder = Request::builder()
                .method("POST")
                .uri(uri)
                .header("cookie", format!("omni_session={}", h.tokens.mcr))
                .header("content-type", "application/json");
            for (k, v) in headers {
                builder = builder.header(*k, *v);
            }
            let req = builder.body(Body::from(r#"{"sha256":"x","reason":"other"}"#)).unwrap();
            let router = h.router.clone().layer(MockConnectInfo(OUTSIDER.parse::<SocketAddr>().unwrap()));
            async move { router.oneshot(req).await.unwrap().status() }
        };
        assert_eq!(
            send(&[("host", "mcr.local"), ("origin", "https://evil.example")]).await,
            StatusCode::FORBIDDEN,
            "{uri}: a cross-site post must be refused"
        );
        assert_eq!(
            send(&[("host", "mcr.local"), ("origin", "http://mcr.local")]).await,
            StatusCode::FORBIDDEN,
            "{uri}: no panel marker"
        );
        assert_ne!(
            send(&[("x-omni-request", "1"), ("host", "mcr.local"), ("origin", "http://mcr.local")]).await,
            StatusCode::FORBIDDEN,
            "{uri}: the panel's own request must get through the guard"
        );
    }
    Ok(())
}

#[tokio::test]
async fn responses_carry_the_security_headers() -> Result<()> {
    let h = Harness::new(true)?;
    let res = h
        .router
        .clone()
        .layer(MockConnectInfo(OUTSIDER.parse::<SocketAddr>().unwrap()))
        .oneshot(Request::builder().uri("/login").body(Body::empty())?)
        .await?;

    let headers = res.headers();
    let csp = headers
        .get("content-security-policy")
        .unwrap()
        .to_str()?
        .to_string();
    assert!(csp.contains("default-src 'self'"));
    assert!(csp.contains("script-src 'self'"));
    assert!(csp.contains("frame-ancestors 'none'"));
    assert_eq!(headers.get("x-content-type-options").unwrap(), "nosniff");
    assert_eq!(headers.get("x-frame-options").unwrap(), "DENY");
    assert_eq!(headers.get("referrer-policy").unwrap(), "no-referrer");
    // No CORS layer: the previous `allow_origin(Any)` made every read API
    // scriptable from any page an operator had open.
    assert!(headers.get("access-control-allow-origin").is_none());

    // API responses are additionally uncacheable.
    let api = h
        .router
        .clone()
        .layer(MockConnectInfo(OUTSIDER.parse::<SocketAddr>().unwrap()))
        .oneshot(Request::builder().uri("/api/health").body(Body::empty())?)
        .await?;
    assert_eq!(api.headers().get("cache-control").unwrap(), "no-store");
    Ok(())
}

// ==========================================
// Coverage guard
// ==========================================

/// Fail if `server.rs` declares a route this file never exercises.
///
/// This is the test that would have caught W-01 and W-02 when they were
/// written: both were routes added to the table with no policy decision
/// attached, and no amount of testing the *existing* routes would have noticed.
#[test]
fn no_route_escapes_the_matrix() {
    let source = include_str!("../src/server.rs");

    let mut declared: Vec<String> = Vec::new();
    for line in source.lines() {
        let Some(rest) = line.trim().strip_prefix(".route(\"") else {
            continue;
        };
        let Some(path) = rest.split('"').next() else {
            continue;
        };
        declared.push(path.to_string());
    }
    assert!(
        declared.len() > 20,
        "route extraction broke: found only {} routes",
        declared.len()
    );

    let covered: Vec<&str> = MATRIX.iter().map(|(_, uri, _)| *uri).collect();

    let missing: Vec<&String> = declared
        .iter()
        .filter(|declared_path| {
            !covered
                .iter()
                .any(|tested| paths_match(declared_path, tested))
        })
        .collect();

    assert!(
        missing.is_empty(),
        "these routes have no entry in MATRIX, so nothing asserts who may reach them: {missing:?}"
    );
}

/// Does a concrete tested URI match an axum route pattern (`:id`, `*file`)?
fn paths_match(pattern: &str, actual: &str) -> bool {
    let p: Vec<&str> = pattern.trim_matches('/').split('/').collect();
    let a: Vec<&str> = actual.trim_matches('/').split('/').collect();
    if pattern == "/" {
        return actual == "/";
    }
    let mut ai = a.iter();
    for seg in &p {
        if seg.starts_with('*') {
            return true; // wildcard swallows the rest
        }
        let Some(actual_seg) = ai.next() else {
            return false;
        };
        if seg.starts_with(':') {
            continue;
        }
        if seg != actual_seg {
            return false;
        }
    }
    ai.next().is_none()
}
