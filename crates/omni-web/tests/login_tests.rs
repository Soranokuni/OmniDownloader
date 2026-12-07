//! Login, sessions and lockout (plan P2.2).

use anyhow::Result;
use axum::body::Body;
use axum::extract::connect_info::MockConnectInfo;
use axum::http::{Request, StatusCode};
use http_body_util::BodyExt;
use serde_json::json;
use std::net::SocketAddr;
use tempfile::TempDir;
use tower::ServiceExt;

use omni_core::config::AppConfig;
use omni_core::models::UserRole;
use omni_core::repository::Repository;
use omni_web::server::WebServer;
use omni_web::state::AppState;

const PASSWORD: &str = "correct-horse-battery-staple";

struct App {
    router: axum::Router,
    repo: Repository,
    _dir: TempDir,
}

fn build(configure: impl FnOnce(&mut AppConfig)) -> Result<App> {
    let dir = TempDir::new()?;
    let repo = Repository::new(dir.path().join("omni.db"))?;
    let mut config = AppConfig::default();
    configure(&mut config);

    repo.create_user(
        "it@example.gr",
        PASSWORD,
        UserRole::Admin,
        "Administrator",
        None,
    )?;
    repo.create_user(
        "reporter@example.gr",
        PASSWORD,
        UserRole::User,
        "Reporter",
        Some("PAPADAKI"),
    )?;

    let state = AppState::new(repo.clone(), config, dir.path().join("config.json"));
    Ok(App {
        router: WebServer::build_router(state),
        repo,
        _dir: dir,
    })
}

async fn login(app: &App, peer: &str, email: &str, password: &str) -> Result<(StatusCode, Option<String>)> {
    let res = app
        .router
        .clone()
        .layer(MockConnectInfo(peer.parse::<SocketAddr>()?))
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/auth/login")
                .header("content-type", "application/json")
                .header("x-omni-request", "1")
                .header("host", "mcr.local")
                .header("origin", "http://mcr.local")
                .body(Body::from(
                    json!({"email": email, "password": password}).to_string(),
                ))?,
        )
        .await?;
    let status = res.status();
    let cookie = res
        .headers()
        .get("set-cookie")
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);
    Ok((status, cookie))
}

#[tokio::test]
async fn a_correct_password_issues_a_hardened_cookie() -> Result<()> {
    let app = build(|_| {})?;
    let (status, cookie) = login(&app, "10.0.0.1:1234", "it@example.gr", PASSWORD).await?;
    assert_eq!(status, StatusCode::OK);

    let cookie = cookie.expect("a session cookie must be set");
    assert!(cookie.contains("HttpOnly"), "{cookie}");
    assert!(cookie.contains("SameSite=Strict"), "{cookie}");
    assert!(cookie.contains("Path=/"), "{cookie}");
    // No TLS configured, so no `Secure`: a Secure cookie over plain HTTP is
    // never sent back, and presents as "login does nothing".
    assert!(!cookie.contains("Secure"), "{cookie}");
    Ok(())
}

#[tokio::test]
async fn an_unknown_account_and_a_wrong_password_are_indistinguishable() -> Result<()> {
    let app = build(|_| {})?;

    let res_unknown = app
        .router
        .clone()
        .layer(MockConnectInfo("10.0.0.1:1".parse::<SocketAddr>()?))
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/auth/login")
                .header("content-type", "application/json")
                .header("x-omni-request", "1")
                .body(Body::from(
                    json!({"email":"nobody@example.gr","password":"whatever"}).to_string(),
                ))?,
        )
        .await?;
    let status_unknown = res_unknown.status();
    let body_unknown = res_unknown.into_body().collect().await?.to_bytes();

    let res_wrong = app
        .router
        .clone()
        .layer(MockConnectInfo("10.0.0.2:1".parse::<SocketAddr>()?))
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/auth/login")
                .header("content-type", "application/json")
                .header("x-omni-request", "1")
                .body(Body::from(
                    json!({"email":"it@example.gr","password":"wrong"}).to_string(),
                ))?,
        )
        .await?;
    let status_wrong = res_wrong.status();
    let body_wrong = res_wrong.into_body().collect().await?.to_bytes();

    assert_eq!(status_unknown, StatusCode::UNAUTHORIZED);
    assert_eq!(status_wrong, StatusCode::UNAUTHORIZED);
    // Byte-identical: the login form must not tell an anonymous caller which
    // newsroom addresses have accounts.
    assert_eq!(body_unknown, body_wrong);
    Ok(())
}

#[tokio::test]
async fn repeated_failures_from_one_host_are_locked_out_with_retry_after() -> Result<()> {
    let app = build(|c| {
        c.security.login_rate_limit_per_5min = 3;
        c.security.login_rate_limit_per_account_hour = 1000;
    })?;

    for _ in 0..3 {
        let (status, _) = login(&app, "10.0.0.9:1", "it@example.gr", "wrong").await?;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
    }

    // Fourth attempt is refused before the password is even compared, so the
    // correct password does not get in either.
    let res = app
        .router
        .clone()
        .layer(MockConnectInfo("10.0.0.9:1".parse::<SocketAddr>()?))
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/auth/login")
                .header("content-type", "application/json")
                .header("x-omni-request", "1")
                .body(Body::from(
                    json!({"email":"it@example.gr","password": PASSWORD}).to_string(),
                ))?,
        )
        .await?;
    assert_eq!(res.status(), StatusCode::TOO_MANY_REQUESTS);
    assert!(res.headers().get("retry-after").is_some());

    // A different workstation is unaffected.
    let (status, _) = login(&app, "10.0.0.10:1", "it@example.gr", PASSWORD).await?;
    assert_eq!(status, StatusCode::OK);
    Ok(())
}

#[tokio::test]
async fn every_login_attempt_is_recorded() -> Result<()> {
    let app = build(|_| {})?;
    login(&app, "10.0.0.5:1", "it@example.gr", "wrong").await?;
    login(&app, "10.0.0.5:1", "it@example.gr", PASSWORD).await?;

    // Written straight to the table the audit trail reads from. The password
    // itself is never part of the row.
    let conn_check = app.repo.recent_login_attempts(10)?;
    assert_eq!(conn_check.len(), 2);
    assert!(conn_check.iter().any(|a| !a.successful));
    assert!(conn_check.iter().any(|a| a.successful));
    assert!(conn_check.iter().all(|a| a.ip.as_deref() == Some("10.0.0.5")));
    assert!(
        !format!("{conn_check:?}").contains(PASSWORD),
        "a password must never reach the attempt log"
    );
    Ok(())
}

#[tokio::test]
async fn session_lifetime_follows_the_role() -> Result<()> {
    // Admin sessions are the shortest: an admin session can repoint the
    // watchfolder. The MCR desk gets the longest, because a login prompt
    // mid-bulletin is its own kind of outage.
    let app = build(|c| {
        c.security.session_hours_admin = 8;
        c.security.session_hours_user = 12;
    })?;

    let (_, admin_cookie) = login(&app, "10.0.0.1:1", "it@example.gr", PASSWORD).await?;
    let (_, user_cookie) = login(&app, "10.0.0.2:1", "reporter@example.gr", PASSWORD).await?;

    let max_age = |c: Option<String>| -> i64 {
        let c = c.unwrap();
        c.split(';')
            .find_map(|p| p.trim().strip_prefix("Max-Age=").map(str::to_string))
            .unwrap()
            .parse()
            .unwrap()
    };

    assert_eq!(max_age(admin_cookie), 8 * 3600);
    assert_eq!(max_age(user_cookie), 12 * 3600);
    Ok(())
}

#[tokio::test]
async fn an_idle_session_stops_working_even_before_its_absolute_expiry() -> Result<()> {
    let app = build(|c| {
        c.security.session_idle_hours = 1;
    })?;

    let user = app.repo.get_user_by_email("it@example.gr")?.unwrap();
    let token = omni_core::auth::generate_session_token();
    // A 30-day absolute lifetime, so only the idle clock can end this.
    app.repo
        .create_session_with_meta(user.id, &token, chrono::Duration::days(30), None, None)?;

    // Works now.
    let res = app
        .router
        .clone()
        .layer(MockConnectInfo("10.0.0.1:1".parse::<SocketAddr>()?))
        .oneshot(
            Request::builder()
                .uri("/api/auth/me")
                .header("cookie", format!("omni_session={token}"))
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(res.status(), StatusCode::OK);

    // Backdate last use past the idle window, as an unattended browser would.
    app.repo
        .backdate_session_last_seen(&token, chrono::Duration::hours(3))?;

    let res = app
        .router
        .clone()
        .layer(MockConnectInfo("10.0.0.1:1".parse::<SocketAddr>()?))
        .oneshot(
            Request::builder()
                .uri("/api/auth/me")
                .header("cookie", format!("omni_session={token}"))
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(res.status(), StatusCode::UNAUTHORIZED);

    // ...and the row is gone, not merely refused.
    assert!(app.repo.get_user_by_session_token(&token)?.is_none());
    Ok(())
}

#[tokio::test]
async fn changing_a_password_ends_every_session_for_that_account() -> Result<()> {
    let app = build(|_| {})?;

    let (_, cookie_a) = login(&app, "10.0.0.1:1", "reporter@example.gr", PASSWORD).await?;
    let (_, cookie_b) = login(&app, "10.0.0.2:1", "reporter@example.gr", PASSWORD).await?;
    let token_a = session_token(cookie_a.unwrap());
    let token_b = session_token(cookie_b.unwrap());

    let res = app
        .router
        .clone()
        .layer(MockConnectInfo("10.0.0.1:1".parse::<SocketAddr>()?))
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/auth/password")
                .header("content-type", "application/json")
                .header("x-omni-request", "1")
                .header("cookie", format!("omni_session={token_a}"))
                .body(Body::from(
                    json!({
                        "current_password": PASSWORD,
                        "new_password": "a-brand-new-passphrase"
                    })
                    .to_string(),
                ))?,
        )
        .await?;
    assert_eq!(res.status(), StatusCode::OK);

    // The *other* device is logged out too. A password change that leaves old
    // sessions alive has revoked nothing.
    for token in [&token_a, &token_b] {
        let res = app
            .router
            .clone()
            .layer(MockConnectInfo("10.0.0.1:1".parse::<SocketAddr>()?))
            .oneshot(
                Request::builder()
                    .uri("/api/auth/me")
                    .header("cookie", format!("omni_session={token}"))
                    .body(Body::empty())?,
            )
            .await?;
        assert_eq!(res.status(), StatusCode::UNAUTHORIZED);
    }

    // And the new password works.
    let (status, _) = login(
        &app,
        "10.0.0.3:1",
        "reporter@example.gr",
        "a-brand-new-passphrase",
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    Ok(())
}

/// P17.64: «Αποσύνδεση από όλες τις συσκευές» on /user. Every session of the
/// caller's account ends, this one included, and its cookie is cleared; another
/// account's session is kept.
#[tokio::test]
async fn signing_out_everywhere_ends_every_session_of_that_account_and_no_other() -> Result<()> {
    let app = build(|_| {})?;
    let (_, cookie_a) = login(&app, "10.0.0.1:1", "reporter@example.gr", PASSWORD).await?;
    let (_, cookie_b) = login(&app, "10.0.0.2:1", "reporter@example.gr", PASSWORD).await?;
    let (token_a, token_b) = (session_token(cookie_a.unwrap()), session_token(cookie_b.unwrap()));
    let admin = admin_session(&app)?;

    let res = app
        .router
        .clone()
        .layer(MockConnectInfo("10.0.0.1:1".parse::<SocketAddr>()?))
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/auth/logout-all")
                .header("x-omni-request", "1")
                .header("cookie", format!("omni_session={token_a}"))
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(res.status(), StatusCode::OK);
    let cleared = res.headers().get("set-cookie").and_then(|v| v.to_str().ok()).unwrap_or("").to_string();
    assert!(cleared.starts_with("omni_session=;") && cleared.contains("Max-Age=0"), "the cookie is not cleared: {cleared}");
    let body: serde_json::Value = serde_json::from_slice(&res.into_body().collect().await?.to_bytes())?;
    assert_eq!(body["sessions_ended"], json!(2), "{body}");

    for token in [&token_a, &token_b] {
        let (status, body) = get_as(&app, "10.0.0.1:1", "/api/auth/me", Some(token)).await?;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "a session of the account survived: {body}");
        // The page the button sends the browser to: /user now goes to /login.
        let (status, _) = get_as(&app, "10.0.0.1:1", "/user", Some(token)).await?;
        assert_eq!(status, StatusCode::TEMPORARY_REDIRECT);
    }
    let (status, body) = get_as(&app, "10.0.0.3:1", "/api/auth/me", Some(&admin)).await?;
    assert_eq!(status, StatusCode::OK, "another account's session was ended: {body}");
    Ok(())
}

#[tokio::test]
async fn a_password_change_needs_the_current_password() -> Result<()> {
    let app = build(|_| {})?;
    let (_, cookie) = login(&app, "10.0.0.1:1", "reporter@example.gr", PASSWORD).await?;
    let token = session_token(cookie.unwrap());

    let res = app
        .router
        .clone()
        .layer(MockConnectInfo("10.0.0.1:1".parse::<SocketAddr>()?))
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/auth/password")
                .header("content-type", "application/json")
                .header("x-omni-request", "1")
                .header("cookie", format!("omni_session={token}"))
                .body(Body::from(
                    json!({
                        "current_password": "not-it",
                        "new_password": "a-brand-new-passphrase"
                    })
                    .to_string(),
                ))?,
        )
        .await?;
    assert_eq!(res.status(), StatusCode::FORBIDDEN);

    // The old password still works, so nothing was changed.
    let (status, _) = login(&app, "10.0.0.4:1", "reporter@example.gr", PASSWORD).await?;
    assert_eq!(status, StatusCode::OK);
    Ok(())
}

// ------------------------------------------
// P17.23: a database error is "unavailable", not "signed out"
// ------------------------------------------

/// Rename a table behind the app's back, as a locked or broken database
/// presents to the session lookup.
fn rename_table(app: &App, from: &str, to: &str) -> Result<()> {
    let conn = rusqlite::Connection::open(app._dir.path().join("omni.db"))?;
    conn.execute_batch(&format!("ALTER TABLE {from} RENAME TO {to}"))?;
    Ok(())
}

async fn get_as(app: &App, peer: &str, uri: &str, token: Option<&str>) -> Result<(StatusCode, String)> {
    let mut builder = Request::builder().uri(uri);
    if let Some(token) = token {
        builder = builder.header("cookie", format!("omni_session={token}"));
    }
    let res = app
        .router
        .clone()
        .layer(MockConnectInfo(peer.parse::<SocketAddr>()?))
        .oneshot(builder.body(Body::empty())?)
        .await?;
    let status = res.status();
    let bytes = res.into_body().collect().await?.to_bytes();
    Ok((status, String::from_utf8_lossy(&bytes).into_owned()))
}

fn admin_session(app: &App) -> Result<String> {
    let user = app.repo.get_user_by_email("it@example.gr")?.unwrap();
    let token = omni_core::auth::generate_session_token();
    app.repo
        .create_session_with_meta(user.id, &token, chrono::Duration::days(1), None, None)?;
    Ok(token)
}

#[tokio::test]
async fn a_database_error_is_unavailable_not_signed_out() -> Result<()> {
    let app = build(|_| {})?;
    let token = admin_session(&app)?;
    let peer = "10.0.0.1:1";

    let (status, body) = get_as(&app, peer, "/api/jobs?view=live", Some(&token)).await?;
    assert_eq!(status, StatusCode::OK, "{body}");

    rename_table(&app, "sessions", "sessions_gone")?;

    let (status, body) = get_as(&app, peer, "/api/jobs?view=live", Some(&token)).await?;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "a database error must not sign the desk out: {body}");
    let v: serde_json::Value = serde_json::from_str(&body)?;
    assert_eq!(v["error"]["code"], "DATABASE_UNAVAILABLE", "{body}");
    // No SQLite text reaches the client.
    assert!(!body.contains("sessions") && !body.to_lowercase().contains("sql"), "{body}");

    // Pages answer 503 too, not a redirect to /login.
    for page in ["/mcr", "/admin", "/user", "/board", "/"] {
        let (status, body) = get_as(&app, peer, page, Some(&token)).await?;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{page}: {body}");
    }

    rename_table(&app, "sessions_gone", "sessions")?;
    let (status, body) = get_as(&app, peer, "/api/jobs?view=live", Some(&token)).await?;
    assert_eq!(status, StatusCode::OK, "the session must survive the outage: {body}");
    Ok(())
}

#[tokio::test]
async fn a_user_lookup_error_is_unavailable_too() -> Result<()> {
    let app = build(|_| {})?;
    let token = admin_session(&app)?;
    let peer = "10.0.0.1:1";

    // A fresh touch, so the next touch_session reads `sessions` and succeeds.
    let (status, body) = get_as(&app, peer, "/api/auth/me", Some(&token)).await?;
    assert_eq!(status, StatusCode::OK, "{body}");

    rename_table(&app, "users", "users_gone")?;
    let (status, body) = get_as(&app, peer, "/api/auth/me", Some(&token)).await?;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
    assert!(body.contains("DATABASE_UNAVAILABLE"), "{body}");
    Ok(())
}

#[tokio::test]
async fn unknown_and_idle_tokens_are_still_signed_out() -> Result<()> {
    let app = build(|_| {})?;
    let unknown = omni_core::auth::generate_session_token();
    let (status, body) = get_as(&app, "10.0.0.1:1", "/api/jobs?view=live", Some(&unknown)).await?;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
    // And a page still sends the browser to the login form.
    let (status, _) = get_as(&app, "10.0.0.1:1", "/mcr", Some(&unknown)).await?;
    assert_eq!(status, StatusCode::TEMPORARY_REDIRECT);
    Ok(())
}

#[tokio::test]
async fn an_allowlisted_desk_without_a_cookie_needs_no_database() -> Result<()> {
    let app = build(|c| {
        c.security.mcr_open_networks.push("10.9.0.0/16".into());
    })?;
    rename_table(&app, "sessions", "sessions_gone")?;

    let (status, body) = get_as(&app, "10.9.0.5:1", "/api/jobs?view=live", None).await?;
    assert_eq!(status, StatusCode::OK, "{body}");
    Ok(())
}

fn session_token(cookie: String) -> String {
    cookie
        .split(';')
        .next()
        .unwrap()
        .trim()
        .strip_prefix("omni_session=")
        .unwrap()
        .to_string()
}

/// Plan P2.6: the panel can say whether a secret is set, and replace it, but
/// there is no route that returns one.
#[tokio::test]
async fn the_secrets_api_never_returns_a_value() -> Result<()> {
    let dir = TempDir::new()?;
    let repo = Repository::new(dir.path().join("omni.db"))?;
    let admin = repo.create_user("it@example.gr", PASSWORD, UserRole::Admin, "Admin", None)?;
    let token = omni_core::auth::generate_session_token();
    repo.create_session(admin, &token, 1)?;

    let store = omni_core::secrets::SecretStore::new(dir.path().join("secrets.bin"));
    let state = AppState::new(repo, AppConfig::default(), dir.path().join("config.json"))
        .with_secret_store(store.clone());
    let router = WebServer::build_router(state);

    let send = |method: &'static str, body: Option<serde_json::Value>, token: String| {
        let router = router.clone();
        async move {
            let mut builder = Request::builder()
                .method(method)
                .uri("/api/secrets")
                .header("x-omni-request", "1")
                .header("cookie", format!("omni_session={token}"));
            let body = match body {
                Some(v) => {
                    builder = builder.header("content-type", "application/json");
                    Body::from(v.to_string())
                }
                None => Body::empty(),
            };
            let res = router
                .layer(MockConnectInfo("127.0.0.1:1".parse::<SocketAddr>().unwrap()))
                .oneshot(builder.body(body).unwrap())
                .await
                .unwrap();
            let status = res.status();
            let bytes = res.into_body().collect().await.unwrap().to_bytes();
            (status, String::from_utf8_lossy(&bytes).into_owned())
        }
    };

    // Set it through the API.
    let (status, _) = send(
        "POST",
        Some(json!({"key": "graph.client_secret", "value": "the-actual-mailbox-secret"})),
        token.clone(),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        store.get("graph.client_secret")?.as_deref(),
        Some("the-actual-mailbox-secret")
    );

    // Read it back: only `is_set`.
    let (status, body) = send("GET", None, token.clone()).await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("\"graph.client_secret\":true"), "{body}");
    assert!(
        !body.contains("the-actual-mailbox-secret"),
        "the API handed back the secret itself: {body}"
    );

    // An unknown key is refused rather than silently written somewhere that
    // nothing will ever read.
    let (status, _) = send(
        "POST",
        Some(json!({"key": "made.up", "value": "x"})),
        token.clone(),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    // The audit row names the key and not the value.
    let logs = state_logs(&dir)?;
    assert!(logs.iter().any(|m| m.contains("graph.client_secret")), "{logs:?}");
    assert!(
        !logs.iter().any(|m| m.contains("the-actual-mailbox-secret")),
        "the secret leaked into the audit log: {logs:?}"
    );
    Ok(())
}

/// P17.9b: a save into a store that cannot be opened writes nothing, says why,
/// and leaves the `secrets` line as it is; once the store is set aside a save
/// works and the line goes green without a restart.
#[tokio::test]
async fn a_secret_save_into_a_store_that_cannot_be_opened_says_why_and_writes_nothing() -> Result<()> {
    use omni_core::health::{checks, Health};

    let dir = TempDir::new()?;
    let repo = Repository::new(dir.path().join("omni.db"))?;
    let admin = repo.create_user("it@example.gr", PASSWORD, UserRole::Admin, "Admin", None)?;
    let token = omni_core::auth::generate_session_token();
    repo.create_session(admin, &token, 1)?;

    let path = dir.path().join("secrets.bin");
    let garbage = b"a store from another machine".to_vec();
    std::fs::write(&path, &garbage)?;
    let store = omni_core::secrets::SecretStore::new(&path);
    let state = AppState::new(repo, AppConfig::default(), dir.path().join("config.json"))
        .with_secret_store(store.clone());
    // As run_daemon does at start.
    state.health.set(checks::SECRETS, store.check());
    let line_before = state.health.get(checks::SECRETS).expect("a secrets line");
    assert_eq!(line_before.state, Health::Down);
    let router = WebServer::build_router(state.clone());

    let post = |value: &'static str| {
        let router = router.clone();
        let token = token.clone();
        async move {
            let res = router
                .layer(MockConnectInfo("127.0.0.1:1".parse::<SocketAddr>().unwrap()))
                .oneshot(
                    Request::builder()
                        .method("POST")
                        .uri("/api/secrets")
                        .header("x-omni-request", "1")
                        .header("cookie", format!("omni_session={token}"))
                        .header("content-type", "application/json")
                        .body(Body::from(json!({"key": "llm.api_key", "value": value}).to_string()))
                        .unwrap(),
                )
                .await
                .unwrap();
            let status = res.status();
            let bytes = res.into_body().collect().await.unwrap().to_bytes();
            (status, String::from_utf8_lossy(&bytes).into_owned())
        }
    };

    let (status, body) = post("invented-llm-key-1").await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{body}");
    assert!(body.contains("The secret store cannot be opened, so nothing was written"), "{body}");
    // Its own code, so a Greek page can say it in Greek (not the generic INTERNAL text).
    assert!(body.contains("\"code\":\"SECRET_STORE_UNREADABLE\""), "{body}");
    assert!(body.contains("omni-ingest secrets reset") && !body.contains("invented-llm-key-1"), "{body}");
    assert_eq!(std::fs::read(&path)?, garbage, "the unreadable store was rewritten");
    let line = state.health.get(checks::SECRETS).expect("a secrets line");
    assert_eq!((line.state, line.detail), (line_before.state, line_before.detail.clone()), "a failed save changed the line");

    // `omni-ingest secrets reset`, then the admin enters the key again.
    assert!(store.set_aside_unreadable()?.is_some());
    let (status, body) = post("invented-llm-key-2").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(store.get("llm.api_key")?.as_deref(), Some("invented-llm-key-2"));
    let line = state.health.get(checks::SECRETS).expect("a secrets line");
    assert_eq!((line.state, line.detail.as_deref()), (Health::Ok, Some("the secret store opens")), "the line did not turn green");
    Ok(())
}

/// P17.9b: opening the secrets card refreshes the `secrets` line, so a store
/// that was unreadable at start and is good now (reset and set from the
/// command line, or held for a moment) turns green without a save or a restart.
#[tokio::test]
async fn opening_the_secrets_card_refreshes_the_secrets_line() -> Result<()> {
    use omni_core::health::{checks, Health};

    let dir = TempDir::new()?;
    let repo = Repository::new(dir.path().join("omni.db"))?;
    let admin = repo.create_user("it@example.gr", PASSWORD, UserRole::Admin, "Admin", None)?;
    let token = omni_core::auth::generate_session_token();
    repo.create_session(admin, &token, 1)?;

    let path = dir.path().join("secrets.bin");
    std::fs::write(&path, b"a store from another machine")?;
    let store = omni_core::secrets::SecretStore::new(&path);
    let state = AppState::new(repo, AppConfig::default(), dir.path().join("config.json"))
        .with_secret_store(store.clone());
    state.health.set(checks::SECRETS, store.check());
    assert_eq!(state.health.get(checks::SECRETS).expect("a secrets line").state, Health::Down);

    // `omni-ingest secrets reset` and `secrets set` from a console, behind the app.
    assert!(store.set_aside_unreadable()?.is_some());
    store.set("graph.client_secret", "invented-console-secret")?;

    let res = WebServer::build_router(state.clone())
        .layer(MockConnectInfo("127.0.0.1:1".parse::<SocketAddr>().unwrap()))
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/api/secrets")
                .header("x-omni-request", "1")
                .header("cookie", format!("omni_session={token}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let line = state.health.get(checks::SECRETS).expect("a secrets line");
    assert_eq!((line.state, line.detail.as_deref()), (Health::Ok, Some("the secret store opens")), "opening the card did not refresh the line");
    Ok(())
}

fn state_logs(dir: &TempDir) -> Result<Vec<String>> {
    let repo = Repository::new(dir.path().join("omni.db"))?;
    Ok(repo
        .get_recent_audit_logs(50)?
        .into_iter()
        .map(|l| l.message)
        .collect())
}

#[tokio::test]
async fn a_new_installation_can_be_entered_as_admin_admin_only_from_the_server_itself() -> Result<()> {
    // Owner's decision (2026-10-08): a brand-new installation starts with
    // Admin / Admin, typed as a user name, not an email address.
    let dir = TempDir::new()?;
    let repo = Repository::new(dir.path().join("omni.db"))?;
    assert!(repo.ensure_default_admin()?);
    let state = AppState::new(repo.clone(), AppConfig::default(), dir.path().join("config.json"));
    let app = App { router: WebServer::build_router(state), repo, _dir: dir };

    // P2.14 (owner, 2026-11-01): from another host it is refused like a wrong password.
    let (status, cookie) = login(&app, "10.0.0.7:5555", "Admin", "Admin").await?;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "from a desk on the newsroom network");
    assert!(cookie.is_none());
    let (status, cookie) = login(&app, "127.0.0.1:5555", "Admin", "Admin").await?;
    assert_eq!(status, StatusCode::OK, "on the server itself");
    assert!(cookie.is_some());
    assert_eq!(login(&app, "10.0.0.7:5556", "Admin", "admin").await?.0, StatusCode::UNAUTHORIZED, "the password is exact");
    Ok(())
}
