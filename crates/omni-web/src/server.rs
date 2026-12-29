use anyhow::{Context, Result};
use axum::routing::{get, post};
use axum::Router;
use omni_core::task_faults::caught;
use std::net::SocketAddr;
use std::time::{Duration, Instant};
use tokio::sync::broadcast;
use tokio::sync::broadcast::error::TryRecvError;
use tower_http::trace::TraceLayer;
use tracing::{info, warn};

use crate::admin_bench;
use crate::admin_cookies;
use crate::admin_settings;
use crate::admin_sites;
use crate::admin_wizard;
use crate::admin_tools;
use crate::assets::serve_static;
use crate::mail_advice;
use crate::middleware::{csrf_guard, host_guard, security_headers};
use crate::routes::*;
use crate::state::AppState;
use crate::user_jobs;

pub struct WebServer;

impl WebServer {
    /// The route table.
    ///
    /// The access policy lives in each handler's extractor
    /// (`RequireAdmin` / `RequireMcr` / `RequireUser`), not here, so that a
    /// handler cannot be reached without one — a route added to this list with
    /// no extractor is public, and `tests/auth_matrix_tests.rs` walks the whole
    /// table to catch exactly that.
    ///
    /// There is deliberately **no CORS layer**. This is a same-origin app; the
    /// previous `allow_origin(Any)` made every read API scriptable from any
    /// page on the internet that an operator happened to have open.
    pub fn build_router(state: AppState) -> Router {
        Router::new()
            // ---- Public ----
            .route("/", get(handle_root))
            .route("/login", get(view_login))
            .route("/api/health", get(api_health))
            // Off by default (404); on, only `metrics.allow_networks` or an Admin session (P6.5).
            .route("/metrics", get(crate::scrape::api_metrics))
            .route("/api/auth/login", post(api_login))
            .route("/api/auth/logout", post(api_logout))
            // There is no first-run page (P13.3): a new database gets the loopback-only
            // first-run account, and the setup wizard on /admin is the one setup path.
            // ---- Logged in (any role) ----
            .route("/user", get(view_user))
            .route("/api/user/jobs", post(user_jobs::api_user_submit))
            .route("/api/user/jobs/:id/cancel", post(user_jobs::api_user_cancel))
            .route("/api/user/prefs", get(user_jobs::api_get_prefs).put(user_jobs::api_put_prefs))
            .route("/api/auth/me", get(api_me))
            .route("/api/auth/logout-all", post(api_logout_all))
            .route("/api/auth/password", post(api_change_password))
            .route("/api/jobs/mine", get(user_jobs::api_get_my_jobs))
            // The file name a form will give (P12.11): /user, the desk, an allowlisted client.
            .route("/api/slug-preview", get(api_slug_preview))
            // ---- MCR: admin, an MCR account, or an allowlisted client ----
            .route("/mcr", get(view_mcr))
            .route("/board", get(view_board))
            .route("/api/jobs", get(api_get_jobs).post(api_create_job))
            .route("/api/jobs/:id", get(api_get_job))
            .route("/api/jobs/:id/override", post(api_override_job))
            .route("/api/jobs/:id/rename", post(api_rename_job))
            .route("/api/jobs/:id/retry", post(api_retry_job))
            .route("/api/jobs/:id/now", post(api_run_now_job))
            .route("/api/jobs/:id/approve", post(api_approve_job))
            .route("/api/jobs/:id/reject", post(api_reject_job))
            .route("/api/jobs/:id/wrong-video", post(api_wrong_video))
            .route("/api/jobs/:id/next", post(api_next_job))
            .route("/api/jobs/:id/preview/video", get(api_preview_video))
            .route("/api/jobs/:id/preview/contact", get(api_preview_contact))
            .route("/api/jobs/:id/preview/article", get(api_preview_article))
            .route("/api/jobs/:id/preview/frame", get(api_preview_frame))
            // A long video: its source to watch, and the piece chosen (P23.3).
            .route("/api/jobs/:id/clip", post(crate::clip_desk::api_clip_job))
            .route("/api/jobs/:id/source", get(crate::clip_desk::api_source))
            .route("/api/jobs/:id/source/prepare", post(crate::clip_desk::api_source_prepare))
            .route("/api/jobs/:id/source/video", get(crate::clip_desk::api_source_video))
            .route("/api/jobs/:id/source/strip", get(crate::clip_desk::api_source_strip))
            .route("/api/jobs/:id/redownload", post(api_redownload_job))
            .route("/api/jobs/:id/mark-done", post(api_mark_done_job))
            .route("/api/jobs/:id/cancel", post(api_cancel_job))
            .route("/api/jobs/:id/remove", post(api_remove_job))
            .route("/api/jobs/:id/restore", post(api_restore_job))
            .route("/api/jobs/:id/done", post(api_done_job))
            .route("/api/jobs/:id/undone", post(api_undone_job))
            .route("/api/jobs/:id/archive", post(api_archive_job))
            .route("/api/jobs/ingest-state", get(crate::ingest_copy::api_ingest_state))
            .route("/api/jobs/:id/ingested", post(api_ingested_job))
            .route("/api/jobs/:id/uningested", post(api_uningested_job))
            .route("/api/jobs/clear-finished", post(api_clear_finished))
            .route("/api/jobs/review/hide-old", post(api_hide_old_review))
            .route("/api/jobs/:id/offers/queue", post(api_queue_offer))
            .route("/api/jobs/:id/discard", post(api_discard_job))
            .route(
                "/api/journalists",
                get(api_get_journalists).post(api_save_journalist),
            )
            .route("/api/journalists/:surname", post(api_delete_journalist))
            .route("/api/groups", get(api_get_groups).post(api_save_group))
            .route("/api/groups/:code", post(api_delete_group))
            .route("/api/journalists/:surname/groups", post(api_set_journalist_groups))
            .route("/api/system/status", get(api_system_status))
            .route("/api/cookies/waiting", get(api_login_waits))
            .route("/api/held/waiting", get(api_held_waiting))
            .route("/api/events", get(api_events))
            // The mail view (plan P7.8).
            .route("/api/mails", get(api_get_mails))
            .route("/api/mails/settled", get(api_get_mail_settlements))
            .route("/api/mails/view", get(api_get_mail_view))
            .route("/api/mails/queue-link", post(api_mail_queue_link))
            .route("/api/mails/reprocess", post(api_mail_reprocess))
            .route("/api/mails/archive", post(api_mail_archive))
            .route("/api/mails/unarchive", post(api_mail_unarchive))
            // The recommended dismissals and the suggested ignore rules (P22.1).
            .route("/api/mails/dismiss-advised", post(mail_advice::api_mail_dismiss_advised))
            .route("/api/mails/suggestions", get(mail_advice::api_mail_suggestions))
            .route("/api/mails/suggestions/decline", post(mail_advice::api_mail_suggestion_decline))
            .route("/api/mails/archive-finished", post(api_mail_archive_finished))
            .route("/api/mails/unarchive-batch", post(api_mail_unarchive_batch))
            .route("/api/mails/ingested", post(api_mail_ingested))
            .route("/api/mails/remember-sender", post(api_mail_remember_sender))
            .route("/api/mails/ignore-rule", post(api_mail_ignore_rule))
            .route("/api/mails/ignore-rule/preview", post(api_mail_ignore_rule_preview))
            .route("/api/mails/ignore-rule/undo", post(api_mail_ignore_rule_undo))
            // ---- Admin ----
            .route("/admin", get(view_admin))
            .route(
                "/api/admin/users",
                get(api_admin_list_users).post(api_admin_create_user),
            )
            .route("/api/admin/users/:id/password", post(api_admin_update_password))
            .route("/api/admin/users/:id/active", post(api_admin_set_user_active))
            .route("/api/admin/purge", post(api_admin_purge))
            .route("/api/admin/vacuum", post(api_admin_vacuum))
            .route("/api/admin/dependencies", get(api_admin_dependencies))
            // The first-setup wizard and the settings behind it (P7.12).
            .route("/api/setup/wizard/account", post(admin_settings::api_wizard_account))
            .route("/api/admin/settings", get(admin_settings::api_admin_get_settings))
            .route("/api/admin/settings/watchfolder/test", post(admin_settings::api_admin_test_watchfolder))
            .route("/api/admin/settings/watchfolder", post(admin_settings::api_admin_save_watchfolder))
            .route("/api/admin/settings/ingest-copy/test", post(crate::admin_ingest_copy::api_admin_test_ingest_copy))
            .route("/api/admin/settings/ingest-copy", post(crate::admin_ingest_copy::api_admin_save_ingest_copy))
            .route("/api/admin/settings/mail", post(admin_settings::api_admin_save_mail))
            .route("/api/admin/settings/advanced", post(admin_settings::api_admin_save_advanced))
            .route("/api/admin/settings/complete", post(admin_settings::api_admin_complete_setup))
            .route("/api/admin/settings/answer-file", get(admin_settings::api_admin_answer_file))
            // The wizard's last steps (P13.4).
            .route("/api/admin/setup/test-download", post(admin_wizard::api_admin_start_test_download))
            .route("/api/admin/setup/test-download/:id", get(admin_wizard::api_admin_test_download_status))
            .route("/api/admin/journalists/import", post(admin_wizard::api_admin_import_journalists))
            // The Settings section's operation form (P13.5).
            .route("/api/admin/settings/operation", post(crate::admin_operation::api_admin_save_operation))
            // The performance card's speed test (P22.6).
            .route(
                "/api/admin/performance/test",
                get(crate::admin_performance::api_admin_performance_test).post(crate::admin_performance::api_admin_start_performance_test),
            )
            .route("/api/admin/performance/test/cancel", post(crate::admin_performance::api_admin_cancel_performance_test))
            // The diagnostics package (P13.8).
            .route("/api/admin/diagnostics.zip", get(crate::admin_diagnostics::api_admin_diagnostics))
            .route("/api/admin/restart-service", post(crate::admin_delivery::api_admin_restart_service))
            .route("/api/admin/tools", get(admin_tools::api_admin_tools))
            .route("/api/admin/tools/:name/install", post(admin_tools::api_admin_tool_install))
            .route("/api/admin/update-ytdl", post(api_admin_update_ytdl))
            .route("/api/admin/rollback-ytdl", post(api_admin_rollback_ytdl))
            .route("/api/admin/maintenance", get(api_admin_maintenance))
            .route(
                "/api/admin/taxonomy",
                get(api_admin_export_taxonomy).post(api_admin_import_taxonomy),
            )
            .route(
                "/api/admin/taxonomy/backups",
                get(api_admin_taxonomy_backups).post(api_admin_taxonomy_backup_now),
            )
            .route("/api/admin/taxonomy/backups/:name", get(api_admin_taxonomy_backup_get))
            .route("/api/admin/taxonomy/backups/:name/restore", post(api_admin_taxonomy_backup_restore))
            .route("/api/admin/maintenance/:name/run", post(api_admin_run_task))
            .route("/api/admin/selfcheck", get(api_admin_selfcheck))
            .route("/api/admin/selfcheck/links", post(api_admin_selfcheck_add))
            .route("/api/admin/selfcheck/links/:id/delete", post(api_admin_selfcheck_delete))
            .route("/api/admin/sites", get(admin_sites::api_admin_sites))
            .route("/api/admin/sites/:domain/check", post(admin_sites::api_admin_site_check))
            .route("/api/admin/recipes", get(admin_sites::api_admin_recipes))
            .route("/api/admin/recipes/export", get(admin_sites::api_admin_recipes_export))
            .route("/api/admin/recipes/import", post(admin_sites::api_admin_recipes_import))
            .route("/api/admin/recipes/:id/suspend", post(admin_sites::api_admin_recipe_suspend))
            .route("/api/admin/recipes/:id/retire", post(admin_sites::api_admin_recipe_retire))
            .route("/api/admin/player-hosts", get(admin_sites::api_admin_player_hosts))
            .route("/api/admin/player-hosts/:host/forget", post(admin_sites::api_admin_player_host_forget))
            .route("/api/admin/repair-report", get(admin_sites::api_admin_repair_report))
            .route("/api/admin/repair/shadow", get(admin_sites::api_admin_repair_shadow))
            .route("/api/admin/repair/hold", post(admin_sites::api_admin_repair_hold))
            .route("/api/admin/autonomy-report", get(admin_sites::api_admin_autonomy_report))
            .route("/api/admin/test-url", get(admin_sites::api_admin_test_url_info).post(admin_sites::api_admin_test_url))
            .route("/api/admin/cookies", get(admin_cookies::api_admin_cookies).post(admin_cookies::api_admin_cookies_put))
            .route("/api/admin/cookies/:domain/delete", post(admin_cookies::api_admin_cookies_delete))
            .route("/api/admin/cookies/:domain/test", post(admin_cookies::api_admin_cookies_test))
            .route("/api/admin/benchmarks", get(admin_bench::api_admin_benchmarks))
            .route("/api/admin/benchmarks/run", post(admin_bench::api_admin_benchmark_run))
            .route("/api/admin/benchmarks/runs/:id", get(admin_bench::api_admin_benchmark_report))
            .route("/api/secrets", get(api_secrets_status).post(api_secrets_set))
            .route("/api/system/logs", get(api_system_logs))
            .route("/api/system/test-email", post(api_test_email))
            .route("/api/admin/llm", get(api_admin_get_llm).post(api_admin_save_llm))
            .route("/api/admin/llm/test", post(api_admin_test_llm))
            .route("/api/admin/llm/models", post(api_admin_llm_models))
            .route("/api/admin/mail", get(api_admin_mail_history))
            .route("/api/admin/mail/reprocess", post(api_admin_mail_reprocess))
            .route("/api/admin/mail-rules", get(api_admin_mail_rules).post(api_admin_create_mail_rule))
            .route("/api/admin/mail-rules/:id", post(api_admin_update_mail_rule))
            .route("/api/admin/mail-rules/:id/enabled", post(api_admin_mail_rule_enabled))
            .route("/api/admin/mail-rules/:id/delete", post(api_admin_delete_mail_rule))
            // The assist journal (P18.30): read-only.
            .route("/api/admin/assist-journal", get(crate::admin_assist::api_admin_assist_journal))
            .route("/api/admin/assist-journal.csv", get(crate::admin_assist::api_admin_assist_journal_csv))
            // ---- Static assets (public; they contain no data) ----
            .route("/static/*file", get(serve_static))
            .layer(axum::middleware::from_fn(csrf_guard))
            // Outside the CSRF guard, so a wrong Host is refused before anything else looks at it;
            // inside the security headers, so the 421 carries them.
            .layer(axum::middleware::from_fn_with_state(state.clone(), host_guard))
            .layer(axum::middleware::from_fn(security_headers))
            .layer(TraceLayer::new_for_http())
            .with_state(state)
    }

    /// Turn the `Host` check on for the daemon: install the discovered allowlist
    /// (loopback, this machine, `web_host`, `security.allowed_hosts`) unless the
    /// caller already injected one. `run` always goes through here, so a
    /// production listener never runs with the check off.
    pub async fn with_host_allowlist(state: AppState, web_host: &str) -> AppState {
        if state.allowed_hosts.is_some() {
            return state;
        }
        let configured = state.config.read().await.security.allowed_hosts.clone();
        state.with_allowed_hosts(crate::middleware::AllowedHosts::discover(web_host, &configured))
    }

    /// Start once and serve until `shutdown_rx` fires.
    pub async fn run(
        state: AppState,
        host: &str,
        port: u16,
        shutdown_rx: broadcast::Receiver<()>,
    ) -> Result<()> {
        Self::bind(state, host, port).await?.serve(shutdown_rx).await
    }

    /// Everything that can fail before serving (P17.4): the address, the TLS
    /// certificate, the listening socket. Nothing is served yet.
    pub async fn bind(state: AppState, host: &str, port: u16) -> Result<Bound> {
        let addr: SocketAddr = format!("{}:{}", host, port)
            .parse()
            .with_context(|| format!("Invalid socket address {}:{}", host, port))?;

        let state = Self::with_host_allowlist(state, host).await;

        // Resolved before the router is built, because the answer decides
        // whether the session cookie is marked `Secure`. Against the daemon's
        // own install (its `--root`/`--config`), never beside whatever binary runs.
        let tls_cert = {
            let cfg = state.config.read().await;
            cfg.tls.resolve(&state.install())?
        };

        let (state, acceptor) = match tls_cert {
            Some(cert) => {
                // An empty passphrase is legitimate for a `.pfx` exported
                // without one, so "not set" is not an error here.
                let password = state
                    .secrets
                    .get_lossy(omni_core::secrets::keys::TLS_PASSWORD)
                    .unwrap_or_default();
                let acceptor = Self::tls_acceptor(&cert, &password).await?;
                (state.with_tls(true), Some(acceptor))
            }
            None => (state.with_tls(false), None),
        };

        let listener = tokio::net::TcpListener::bind(&addr)
            .await
            .with_context(|| format!("Could not listen on {addr}"))?;
        let local = listener
            .local_addr()
            .with_context(|| format!("Could not read the address listened on for {addr}"))?;
        let scheme = if acceptor.is_some() { "https" } else { "http" };
        let url = format!("{scheme}://{local}");
        let app = Self::build_router(state);
        info!("OmniDownloader Web Server listening on {url}");

        Ok(Bound { listener, app, acceptor, url, local })
    }

    /// Serve until `stop` fires; when it cannot start, or stops by itself, try
    /// again after `retry`'s wait (P17.4). `report` hears every failed attempt
    /// and every start. Returns only when `stop` fires (or its sender is gone).
    ///
    /// `host`/`port` are fixed for the life of the process; the state is cloned
    /// per attempt, so every attempt reads the TLS setting and certificate anew
    /// and never falls back to plain HTTP.
    pub async fn run_until_stopped(
        state: AppState,
        host: &str,
        port: u16,
        mut stop: broadcast::Receiver<()>,
        retry: Retry,
        mut report: impl FnMut(ServeEvent),
    ) {
        let mut delay = retry.first;
        let mut failing_since: Option<Instant> = None;
        let mut attempt: u32 = 0;
        loop {
            // Subscribed BEFORE the look at `stop`: a stop sent at any moment
            // is seen by one of the two receivers.
            let attempt_stop = stop.resubscribe();
            if !matches!(stop.try_recv(), Err(TryRecvError::Empty)) {
                return;
            }
            let started = Instant::now();
            let mut listened = false;
            let outcome = caught(async {
                let bound = Self::bind(state.clone(), host, port).await?;
                listened = true;
                report(ServeEvent::Listening { url: bound.url().to_string() });
                bound.serve(attempt_stop).await
            })
            .await;
            // How long this attempt ran (it may have served for hours), not counting the wait below.
            let attempt_ran = started.elapsed();
            if listened {
                failing_since = None;
                attempt = 0;
            }
            let reason = match outcome {
                Ok(Ok(())) => {
                    if !matches!(stop.try_recv(), Err(TryRecvError::Empty)) {
                        return;
                    }
                    "the web server stopped without being asked".to_string()
                }
                Ok(Err(e)) => format!("{e:#}"),
                Err(panic) => format!("internal error: {panic}"),
            };
            let since = *failing_since.get_or_insert_with(Instant::now);
            attempt += 1;
            let addr = format!("{host}:{port}");
            report(ServeEvent::Failing {
                addr: addr.clone(),
                reason: reason.clone(),
                attempt,
                failing_for: since.elapsed(),
                retry_in: delay,
            });
            let one_line = reason.replace("\r\n", " ").replace(['\r', '\n'], " ");
            warn!(
                "The web server is not serving on {addr} (attempt {attempt}): {one_line}; next try in {:.1} s",
                delay.as_secs_f64()
            );
            tokio::select! {
                _ = tokio::time::sleep(delay) => {}
                _ = stop.recv() => return,
            }
            delay = retry.next(delay, attempt_ran);
        }
    }

    /// The SChannel acceptor for the `.pfx` at `cert_path`.
    async fn tls_acceptor(cert_path: &std::path::Path, password: &str) -> Result<tokio_native_tls::TlsAcceptor> {
        let pkcs12 = tokio::fs::read(cert_path)
            .await
            .with_context(|| format!("Failed reading the TLS certificate {cert_path:?}"))?;

        let identity = native_tls::Identity::from_pkcs12(&pkcs12, password).with_context(|| {
            format!(
                "Failed opening {cert_path:?} as a PKCS#12 certificate. It must be a .pfx/.p12 \
                 containing the certificate and its private key; the passphrase comes from the \
                 secret store (`omni-ingest secrets set web.tls_password`)."
            )
        })?;

        Ok(tokio_native_tls::TlsAcceptor::from(
            native_tls::TlsAcceptor::new(identity).context("Failed building the TLS acceptor")?,
        ))
    }

    async fn run_plain(
        listener: tokio::net::TcpListener,
        app: Router,
        mut shutdown_rx: broadcast::Receiver<()>,
    ) -> Result<()> {
        // `into_make_service_with_connect_info` is what puts the peer address
        // in the request extensions. Without it every request looks like it has
        // no origin, and the MCR allowlist would never match — losing the
        // feature, not opening a hole, but losing it silently.
        axum::serve(
            listener,
            app.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .with_graceful_shutdown(async move {
            let _ = shutdown_rx.recv().await;
            info!("OmniDownloader Web Server gracefully shutting down.");
        })
        .await
        .context("Error running Axum server")?;

        Ok(())
    }

    /// Serve HTTPS (plan P2.7).
    ///
    /// Optional and off by default: the deployment is a single machine on a
    /// newsroom LAN, where the realistic choice is an IT-issued certificate or
    /// a reverse proxy, not a self-signed one that trains operators to click
    /// through warnings. When it is on, the session cookie gains `Secure`.
    ///
    /// The TLS implementation is **SChannel**, through `native-tls` — the same
    /// stack the HTTP client already uses. The alternative, rustls, needs a C
    /// toolchain at build time for whichever crypto provider it uses (`ring`
    /// wants clang on aarch64-windows; `aws-lc` wants cmake). This project
    /// builds with `cargo build --release` and nothing else, and a TLS option
    /// that breaks the build on the machine that has to produce the binary is
    /// not an option. SChannel is already on every Windows box, and a `.pfx`
    /// is what Windows IT issues anyway.
    async fn run_tls(
        listener: tokio::net::TcpListener,
        app: Router,
        acceptor: tokio_native_tls::TlsAcceptor,
        mut shutdown_rx: broadcast::Receiver<()>,
    ) -> Result<()> {
        use hyper_util::rt::{TokioExecutor, TokioIo};
        use hyper_util::server::conn::auto::Builder as ConnBuilder;
        use tower::Service;

        loop {
            let (stream, peer) = tokio::select! {
                accepted = listener.accept() => match accepted {
                    Ok(pair) => pair,
                    Err(e) => {
                        // One refused connection is not a reason to stop
                        // serving the newsroom.
                        tracing::warn!(error = %e, "Failed accepting a TLS connection");
                        continue;
                    }
                },
                _ = shutdown_rx.recv() => {
                    info!("OmniDownloader Web Server gracefully shutting down.");
                    return Ok(());
                }
            };

            let acceptor = acceptor.clone();
            let app = app.clone();

            tokio::spawn(async move {
                let stream = match acceptor.accept(stream).await {
                    Ok(s) => s,
                    Err(e) => {
                        // A browser that rejected the certificate, a port
                        // scanner, a health check speaking plain HTTP. Common
                        // and uninteresting: debug, not warn.
                        tracing::debug!(error = %e, %peer, "TLS handshake failed");
                        return;
                    }
                };

                // The same `ConnectInfo` the plaintext path gets from
                // `into_make_service_with_connect_info`. Without it the MCR
                // allowlist would never match over HTTPS — and would fail
                // closed and silently, which is the worst way to fail.
                let service = hyper::service::service_fn(move |mut req: axum::http::Request<hyper::body::Incoming>| {
                    req.extensions_mut()
                        .insert(axum::extract::ConnectInfo(peer));
                    app.clone().call(req)
                });

                if let Err(e) = ConnBuilder::new(TokioExecutor::new())
                    .serve_connection_with_upgrades(TokioIo::new(stream), service)
                    .await
                {
                    tracing::debug!(error = %e, %peer, "HTTPS connection ended");
                }
            });
        }
    }
}

/// A listener that is bound and ready, with its router (P17.4).
pub struct Bound {
    listener: tokio::net::TcpListener,
    app: Router,
    /// `Some` when serving HTTPS.
    acceptor: Option<tokio_native_tls::TlsAcceptor>,
    url: String,
    local: SocketAddr,
}

impl Bound {
    /// `http://…` or `https://…` with the address actually listened on.
    pub fn url(&self) -> &str {
        &self.url
    }

    pub fn local_addr(&self) -> SocketAddr {
        self.local
    }

    /// Serve until `shutdown_rx` fires.
    pub async fn serve(self, shutdown_rx: broadcast::Receiver<()>) -> Result<()> {
        match self.acceptor {
            Some(acceptor) => WebServer::run_tls(self.listener, self.app, acceptor, shutdown_rx).await,
            None => WebServer::run_plain(self.listener, self.app, shutdown_rx).await,
        }
    }
}

/// How the daemon waits between attempts.
#[derive(Debug, Clone, Copy)]
pub struct Retry {
    pub first: Duration,
    pub max: Duration,
}

impl Retry {
    /// 5 s after the first failure, then doubling, at most every 5 minutes.
    pub fn daemon() -> Self {
        Self { first: Duration::from_secs(5), max: Duration::from_secs(300) }
    }

    /// The wait after a failed attempt: `first` when the attempt had run for `max` or longer
    /// (it was serving for a while), otherwise the double of `last`, at most `max`.
    pub fn next(&self, last: Duration, attempt_ran: Duration) -> Duration {
        if attempt_ran >= self.max {
            return self.first;
        }
        last.saturating_mul(2).min(self.max)
    }
}

/// What [`WebServer::run_until_stopped`] reports.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ServeEvent {
    /// One failed attempt. `failing_for` counts from the first failure since the server last listened (0 on that first failure).
    Failing { addr: String, reason: String, attempt: u32, failing_for: Duration, retry_in: Duration },
    Listening { url: String },
}

#[cfg(test)]
mod tests {
    use super::*;
    use omni_core::config::AppConfig;
    use omni_core::repository::Repository;

    fn state_with(configure: impl FnOnce(&mut AppConfig)) -> (AppState, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let repo = Repository::new(dir.path().join("omni.db")).unwrap();
        let mut config = AppConfig::default();
        configure(&mut config);
        (AppState::new(repo, config, dir.path().join("config.json")), dir)
    }

    #[tokio::test]
    async fn run_turns_the_host_check_on_and_it_refuses_a_foreign_host() {
        let (state, _dir) = state_with(|c| c.security.allowed_hosts = vec!["Alias.Station.Test".into()]);
        assert!(state.allowed_hosts.is_none(), "the harness default is off");

        let state = WebServer::with_host_allowlist(state, "0.0.0.0").await;
        let hosts = state.allowed_hosts.as_ref().expect("installed");
        assert!(hosts.allows("localhost:8080"));
        assert!(hosts.allows("alias.station.test"));
        assert!(!hosts.allows("evil.example"));
        assert!(!hosts.allows("0.0.0.0"), "a wildcard bind names nothing");
    }

    #[tokio::test]
    async fn an_injected_allowlist_is_kept() {
        let (state, _dir) = state_with(|_| {});
        let state = state.with_allowed_hosts(crate::middleware::AllowedHosts::new(["only.test"]));
        let state = WebServer::with_host_allowlist(state, "0.0.0.0").await;
        let hosts = state.allowed_hosts.as_ref().unwrap();
        assert!(hosts.allows("only.test"));
        assert!(!hosts.allows("localhost"));
    }

    // ---- P17.4: the server is retried until it listens ----

    fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    async fn next_event(rx: &mut tokio::sync::mpsc::UnboundedReceiver<ServeEvent>) -> ServeEvent {
        tokio::time::timeout(Duration::from_secs(5), rx.recv())
            .await
            .expect("an event within 5 s")
            .expect("the loop is still running")
    }

    #[tokio::test]
    async fn a_taken_port_is_retried_until_it_is_free() {
        let (state, _dir) = state_with(|_| {});
        let holder = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = holder.local_addr().unwrap().port();
        let (stop_tx, stop_rx) = broadcast::channel(1);
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let task = tokio::spawn(WebServer::run_until_stopped(
            state,
            "127.0.0.1",
            port,
            stop_rx,
            // `max` far above any attempt on a loaded machine: the doubling is exact.
            Retry { first: ms(50), max: Duration::from_secs(5) },
            move |e| {
                let _ = tx.send(e);
            },
        ));

        let mut last_for = Duration::ZERO;
        for (i, wait) in [50, 100, 200, 400].into_iter().enumerate() {
            match next_event(&mut rx).await {
                ServeEvent::Failing { addr, reason, attempt, failing_for, retry_in } => {
                    assert_eq!(attempt, i as u32 + 1);
                    assert_eq!(retry_in, ms(wait), "attempt {attempt}");
                    assert_eq!(addr, format!("127.0.0.1:{port}"));
                    assert!(reason.contains(&format!("Could not listen on 127.0.0.1:{port}")), "{reason}");
                    if i == 0 {
                        assert!(failing_for < ms(50), "the first failure counts from itself: {failing_for:?}");
                    }
                    assert!(failing_for >= last_for, "failing_for went down: {failing_for:?} < {last_for:?}");
                    last_for = failing_for;
                }
                other => panic!("the port is still held, yet: {other:?}"),
            }
        }

        drop(holder);
        let mut url = None;
        for _ in 0..20 {
            match next_event(&mut rx).await {
                ServeEvent::Listening { url: u } => {
                    url = Some(u);
                    break;
                }
                ServeEvent::Failing { .. } => continue,
            }
        }
        assert_eq!(url.as_deref(), Some(format!("http://127.0.0.1:{port}").as_str()), "no Listening after the port was freed");
        tokio::time::timeout(Duration::from_secs(2), tokio::net::TcpStream::connect(("127.0.0.1", port)))
            .await
            .expect("connect in time")
            .expect("the server accepts a connection");

        stop_tx.send(()).unwrap();
        tokio::time::timeout(Duration::from_secs(5), task).await.expect("the loop ends on the stop").unwrap();
    }

    #[tokio::test]
    async fn a_stop_during_the_wait_ends_it_at_once() {
        let (state, _dir) = state_with(|_| {});
        let holder = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = holder.local_addr().unwrap().port();
        let (stop_tx, stop_rx) = broadcast::channel(1);
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let task = tokio::spawn(WebServer::run_until_stopped(
            state,
            "127.0.0.1",
            port,
            stop_rx,
            Retry { first: Duration::from_secs(30), max: Duration::from_secs(30) },
            move |e| {
                let _ = tx.send(e);
            },
        ));
        assert!(matches!(next_event(&mut rx).await, ServeEvent::Failing { attempt: 1, .. }));
        stop_tx.send(()).unwrap();
        tokio::time::timeout(Duration::from_secs(2), task).await.expect("the stop ends the 30 s wait at once").unwrap();
        drop(holder);
    }

    #[tokio::test]
    async fn a_stop_sent_before_the_loop_looks_is_not_lost() {
        let (state, _dir) = state_with(|_| {});
        let (stop_tx, stop_rx) = broadcast::channel(1);
        stop_tx.send(()).unwrap();
        let mut events = Vec::new();
        tokio::time::timeout(
            Duration::from_secs(2),
            WebServer::run_until_stopped(state, "127.0.0.1", 0, stop_rx, Retry { first: ms(50), max: ms(200) }, |e| events.push(e)),
        )
        .await
        .expect("a stop sent before the start ends it");
        assert!(!events.iter().any(|e| matches!(e, ServeEvent::Listening { .. })), "{events:?}");
        drop(stop_tx);
    }

    /// The wait between attempts is not time the attempt ran: otherwise every
    /// wait of `max` would start the back-off over at `first` (5, 10, …, 300,
    /// 5, …). Checked in the source, where it is exact; a timed test of it
    /// fails on a loaded machine, and std's `Instant` ignores a paused clock.
    #[test]
    fn the_wait_is_not_counted_as_time_the_attempt_ran() {
        let src = include_str!("server.rs");
        let src = &src[..src.find("#[cfg(test)]").expect("the test module")];
        let start = src.find("pub async fn run_until_stopped(").expect("run_until_stopped");
        let end = start + src[start..].find("async fn tls_acceptor(").expect("the next fn");
        let body = &src[start..end];
        let measured = body.find("let attempt_ran = started.elapsed();").expect("attempt_ran is measured from `started`");
        let wait = body.find("tokio::select!").expect("the wait");
        let next = body.find("delay = retry.next(delay, attempt_ran);").expect("the next delay is computed from attempt_ran");
        assert!(measured < wait && wait < next, "attempt_ran must be measured before the wait and used after it");
        assert_eq!(body.matches("started.elapsed()").count(), 1, "`started` is read once, before the wait");
    }

    #[test]
    fn retry_doubles_stops_at_max_and_starts_over_after_a_long_run() {
        let r = Retry { first: Duration::from_secs(5), max: Duration::from_secs(300) };
        let s = Duration::from_secs;
        assert_eq!(r.next(s(5), Duration::ZERO), s(10));
        assert_eq!(r.next(s(10), s(1)), s(20));
        assert_eq!(r.next(s(160), s(1)), s(300));
        assert_eq!(r.next(s(300), s(1)), s(300));
        assert_eq!(r.next(s(300), s(299)), s(300));
        assert_eq!(r.next(s(300), s(300)), s(5), "an attempt that served for `max` starts over");
        assert_eq!(r.next(s(160), s(3600)), s(5));
        let d = Retry::daemon();
        assert_eq!((d.first, d.max), (s(5), s(300)));
    }

    /// The `.pfx` is looked for in the daemon's install (`--root`/`--config`),
    /// not beside the test binary or the working directory.
    #[tokio::test]
    async fn the_certificate_is_looked_for_in_the_daemons_install() {
        let (state, dir) = state_with(|c| c.tls.cert_path = Some("certs/panel.pfx".into()));
        let root = dir.path().join("install");
        std::fs::create_dir_all(root.join("certs")).unwrap();
        std::fs::write(root.join("certs").join("panel.pfx"), b"not a certificate").unwrap();
        let live = crate::admin_delivery::LiveDelivery::new(
            omni_broadcast::pipeline::DeliveryPaths::new(dir.path().join("watch"), None),
            omni_core::paths::AppPaths::with_root(&root, "sub/config.json"),
        );
        let err = match WebServer::bind(state.with_delivery(live), "127.0.0.1", 0).await {
            Ok(bound) => panic!("a garbage certificate was accepted on {}", bound.url()),
            Err(e) => format!("{e:#}"),
        };
        assert!(err.contains("PKCS#12"), "{err}");
        assert!(!err.contains("does not exist"), "{err}");
    }
}
