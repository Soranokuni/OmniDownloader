//! Functional coverage of the JSON API.
//!
//! These tests were originally written against an API with no authentication
//! at all, so every request here now carries a session and the CSRF marker the
//! panel sends. Who is *allowed* to call what is not this file's job — that is
//! `auth_matrix_tests.rs`. This one checks that the calls do the right thing
//! once they are through the door.

use anyhow::Result;
use axum::body::Body;
use axum::extract::connect_info::MockConnectInfo;
use axum::http::{Request, StatusCode};
use http_body_util::BodyExt;
use serde_json::{json, Value};
use std::net::SocketAddr;
use tempfile::TempDir;
use tower::ServiceExt;

use omni_core::config::AppConfig;
use omni_core::models::{JobStatus, UserRole};
use omni_core::repository::Repository;
use omni_web::server::WebServer;
use omni_web::state::AppState;

const PEER: &str = "127.0.0.1:50000";

struct App {
    router: axum::Router,
    repo: Repository,
    mcr_token: String,
    user_token: String,
    admin_token: String,
    busy: omni_core::busy::BusyJobs,
    /// The router's disk figures (P17.12): clones share them.
    disks: omni_core::disk_watch::DiskWatch,
    _dir: TempDir,
}

impl App {
    fn new() -> Result<Self> {
        Self::with_repair_mode(omni_core::config::RepairMode::Hold)
    }

    fn with_repair_mode(mode: omni_core::config::RepairMode) -> Result<Self> {
        Self::with_config(|config| config.repair.mode = mode)
    }

    fn with_config(tweak: impl FnOnce(&mut AppConfig)) -> Result<Self> {
        let dir = TempDir::new()?;
        let repo = Repository::new(dir.path().join("omni.db"))?;
        let mut config = AppConfig::default();
        tweak(&mut config);

        let mcr_id = repo.create_user(
            "desk@example.gr",
            "correct-horse-battery",
            UserRole::OpenMcr,
            "MCR Desk",
            None,
        )?;
        let mcr_token = omni_core::auth::generate_session_token();
        repo.create_session(mcr_id, &mcr_token, 1)?;

        let user_id = repo.create_user(
            "reporter@example.gr",
            "correct-horse-battery",
            UserRole::User,
            "Reporter",
            Some("PAPADAKI"),
        )?;
        let user_token = omni_core::auth::generate_session_token();
        repo.create_session(user_id, &user_token, 1)?;

        let admin_id = repo.create_user(
            "it@example.gr",
            "correct-horse-battery",
            UserRole::Admin,
            "Administrator",
            None,
        )?;
        let admin_token = omni_core::auth::generate_session_token();
        repo.create_session(admin_id, &admin_token, 1)?;

        let state = AppState::new(repo.clone(), config, dir.path().join("config.json"))
            .with_temp_dir(dir.path().join("temp"));
        let busy = state.busy_jobs.clone();
        let disks = state.disks.clone();
        let router = WebServer::build_router(state);

        Ok(Self {
            router,
            repo,
            mcr_token,
            user_token,
            admin_token,
            busy,
            disks,
            _dir: dir,
        })
    }

    async fn send(
        &self,
        method: &str,
        uri: &str,
        token: &str,
        body: Option<Value>,
    ) -> Result<(StatusCode, Value)> {
        let mut builder = Request::builder()
            .method(method)
            .uri(uri)
            .header("cookie", format!("omni_session={}", token))
            .header("host", "mcr.local")
            .header("x-omni-request", "1")
            .header("origin", "http://mcr.local");

        let body = match body {
            Some(v) => {
                builder = builder.header("content-type", "application/json");
                Body::from(serde_json::to_vec(&v)?)
            }
            None => Body::empty(),
        };

        let res = self
            .router
            .clone()
            .layer(MockConnectInfo(PEER.parse::<SocketAddr>().unwrap()))
            .oneshot(builder.body(body)?)
            .await?;
        let status = res.status();
        let bytes = res.into_body().collect().await?.to_bytes();
        let json = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
        Ok((status, json))
    }
}

#[tokio::test]
async fn system_status_reports_disk_space() -> Result<()> {
    let app = App::new()?;
    let (status, json) = app
        .send("GET", "/api/system/status", &app.mcr_token, None)
        .await?;

    assert_eq!(status, StatusCode::OK);
    assert!(json.get("free_disk_gb").is_some());
    Ok(())
}

/// P17.12: the status every desk polls reads the sampler's figures and never
/// asks a volume (a share that hangs would hold a runtime thread).
#[tokio::test]
async fn the_status_reads_disk_figures_from_the_watch() -> Result<()> {
    use omni_core::disk_watch::Volume;
    const GB: u64 = 1024 * 1024 * 1024;

    // Configured paths that exist (an inline read of them would answer), but nothing
    // sampled yet: unknown, never the real disk's numbers.
    let here = std::env::temp_dir().to_string_lossy().into_owned();
    let app = App::with_config(|c| {
        c.watchfolder_path = here.clone();
        c.temp_path = here.clone();
    })?;
    let (status, json) = app.send("GET", "/api/system/status", &app.mcr_token, None).await?;
    assert_eq!(status, StatusCode::OK);
    assert!(json["disk"]["watchfolder"].is_null(), "{}", json["disk"]);
    assert!(json["disk"]["temp"].is_null(), "{}", json["disk"]);
    assert_eq!(json["free_disk_gb"].as_f64(), Some(0.0));

    let now = std::time::Instant::now();
    app.disks.record(Volume::Watchfolder, Some((50 * GB, 100 * GB)), now);
    app.disks.record(Volume::Temp, Some((7 * GB + GB / 4, 200 * GB)), now);
    let (_, json) = app.send("GET", "/api/system/status", &app.mcr_token, None).await?;
    assert_eq!(json["disk"]["watchfolder"]["free_gb"].as_f64(), Some(50.0));
    assert_eq!(json["disk"]["watchfolder"]["total_gb"].as_f64(), Some(100.0));
    assert_eq!(json["disk"]["temp"]["free_gb"].as_f64(), Some(7.3), "rounded to 0.1 GB as before");
    assert_eq!(json["disk"]["temp"]["total_gb"].as_f64(), Some(200.0));
    assert_eq!(json["free_disk_gb"].as_f64(), Some(50.0));
    Ok(())
}

#[tokio::test]
async fn health_is_public_and_says_nothing_about_the_station() -> Result<()> {
    let app = App::new()?;
    let res = app
        .router
        .clone()
        .layer(MockConnectInfo(PEER.parse::<SocketAddr>().unwrap()))
        .oneshot(Request::builder().uri("/api/health").body(Body::empty())?)
        .await?;
    assert_eq!(res.status(), StatusCode::OK);

    let bytes = res.into_body().collect().await?.to_bytes();
    let json: Value = serde_json::from_slice(&bytes)?;
    assert_eq!(json.get("status").unwrap(), "ok");
    // Disk, mailbox and queue depth belong behind the MCR gate.
    assert!(json.get("free_disk_gb").is_none());
    assert!(json.get("mail_status").is_none());
    Ok(())
}

/// P15.12a: a photo link the worker closed (CANCELLED + IS_PHOTO) takes
/// «Άλλος σύνδεσμος»: the override requeues it with the new link.
#[tokio::test]
async fn a_photo_job_takes_another_link() -> Result<()> {
    let app = App::new()?;
    let (status, json) = app
        .send("POST", "/api/jobs", &app.mcr_token, Some(json!({"url": "https://news.example/gallery/abc"})))
        .await?;
    assert_eq!(status, StatusCode::OK);
    let id = json["job_id"].as_i64().unwrap();
    assert_eq!(app.repo.lease_job("w1", 120)?.map(|j| j.id), Some(id));
    assert!(app.repo.finish(id, "w1", JobStatus::Cancelled, Some("IS_PHOTO"), Some("a photo"), None)?);

    let (status, _) = app
        .send("POST", &format!("/api/jobs/{id}/override"), &app.mcr_token, Some(json!({"url": "https://www.youtube.com/watch?v=pHoToNeXt01"})))
        .await?;
    assert_eq!(status, StatusCode::OK);
    let job = app.repo.get_job(id)?.unwrap();
    assert_eq!((job.url.as_str(), job.status), ("https://www.youtube.com/watch?v=pHoToNeXt01", JobStatus::Pending));
    Ok(())
}

/// P17.34c: no unpaged list of the whole queue; every caller names a view.
#[tokio::test]
async fn a_job_list_needs_a_view() -> Result<()> {
    let app = App::new()?;
    let (status, _) = app.send("GET", "/api/jobs", &app.mcr_token, None).await?;
    assert_eq!(status, StatusCode::BAD_REQUEST, "GET /api/jobs without a view");
    let (status, _) = app.send("GET", "/api/jobs?my=true", &app.mcr_token, None).await?;
    assert_eq!(status, StatusCode::BAD_REQUEST, "the old my=true list is gone");
    let (status, _) = app.send("GET", "/api/jobs?journalist=NOBODY", &app.mcr_token, None).await?;
    assert_eq!(status, StatusCode::BAD_REQUEST, "the old journalist= list is gone");
    let (status, json) = app.send("GET", "/api/jobs?view=live", &app.mcr_token, None).await?;
    assert_eq!(status, StatusCode::OK);
    assert!(json["jobs"].is_array());
    Ok(())
}

#[tokio::test]
async fn jobs_api_full_lifecycle() -> Result<()> {
    let app = App::new()?;

    // 1. Create
    let (status, json) = app
        .send(
            "POST",
            "/api/jobs",
            &app.mcr_token,
            Some(json!({
                "url": "https://www.youtube.com/watch?v=sample123",
                "notes": "ΓΙΑ ΠΛΑΝΑ",
                "priority": 10
            })),
        )
        .await?;
    assert_eq!(status, StatusCode::OK);
    let job_id = json.get("job_id").unwrap().as_i64().unwrap();
    assert!(job_id > 0);
    // The desk's add form is the normal start of a job, not a touch (P11.0).
    let made = app.repo.get_job(job_id)?.unwrap();
    assert_eq!((made.human_touched, made.touch_reason), (false, None));

    // 2. List (the pending job is on the live view)
    let (status, json) = app.send("GET", "/api/jobs?view=live", &app.mcr_token, None).await?;
    assert_eq!(status, StatusCode::OK);
    let jobs = json.get("jobs").unwrap().as_array().unwrap();
    assert!(jobs
        .iter()
        .any(|j| j.get("id").unwrap().as_i64().unwrap() == job_id));

    // 3. Override
    let (status, _) = app
        .send(
            "POST",
            &format!("/api/jobs/{}/override", job_id),
            &app.mcr_token,
            Some(json!({"url": "https://www.youtube.com/watch?v=new_sample"})),
        )
        .await?;
    assert_eq!(status, StatusCode::OK);

    let updated = app.repo.get_job(job_id)?.expect("Job must exist");
    assert_eq!(updated.url, "https://www.youtube.com/watch?v=new_sample");
    assert_eq!(updated.status, JobStatus::Pending);

    // 4. Retry
    app.repo
        .update_job_status(job_id, JobStatus::Failed, Some("Simulated fail"), None, None)?;
    let (status, _) = app
        .send(
            "POST",
            &format!("/api/jobs/{}/retry", job_id),
            &app.mcr_token,
            None,
        )
        .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        app.repo.get_job(job_id)?.unwrap().status,
        JobStatus::Pending
    );

    // 4b. A running job is not retried or overridden
    app.repo.lease_job("test-worker", 180)?.expect("pending job leases");
    for (path, body) in [
        ("retry", None),
        ("override", Some(json!({"url": "https://www.youtube.com/watch?v=other"}))),
    ] {
        let (status, json) = app
            .send("POST", &format!("/api/jobs/{}/{}", job_id, path), &app.mcr_token, body)
            .await?;
        assert_eq!(status, StatusCode::CONFLICT, "{path}");
        assert_eq!(json["error"]["code"], "NOT_RETRYABLE", "{path}");
        let row = app.repo.get_job(job_id)?.unwrap();
        assert_eq!(row.status, JobStatus::Running);
        assert_eq!(row.lease_owner.as_deref(), Some("test-worker"));
    }

    // 5. Discard
    let (status, _) = app
        .send(
            "POST",
            &format!("/api/jobs/{}/discard", job_id),
            &app.mcr_token,
            None,
        )
        .await?;
    assert_eq!(status, StatusCode::OK);
    assert!(app.repo.get_job(job_id)?.is_none());

    Ok(())
}

#[tokio::test]
async fn a_job_url_must_be_http_or_https() -> Result<()> {
    let app = App::new()?;

    for bad in [
        "javascript:alert(document.cookie)",
        "data:text/html;base64,PHNjcmlwdD4=",
        "file:///C:/Windows/System32/config",
        "",
    ] {
        let (status, _) = app
            .send("POST", "/api/jobs", &app.mcr_token, Some(json!({"url": bad})))
            .await?;
        assert_eq!(
            status,
            StatusCode::BAD_REQUEST,
            "{bad} must be refused at the API, not left for a renderer to make safe"
        );
    }
    assert!(app.repo.get_all_jobs()?.is_empty());
    Ok(())
}

#[tokio::test]
async fn journalists_api_crud() -> Result<()> {
    let app = App::new()?;

    let (status, _) = app
        .send(
            "POST",
            "/api/journalists",
            &app.mcr_token,
            Some(json!({
                "surname": "PAPADOPOULOS",
                "full_name": "Nikos Papadopoulos",
                "emails": ["npapadopoulos@example.gr", "nikos.p@example.gr"],
                "priority": 15
            })),
        )
        .await?;
    assert_eq!(status, StatusCode::OK);

    assert_eq!(
        app.repo
            .find_journalist_by_email("npapadopoulos@example.gr")?
            .as_deref(),
        Some("PAPADOPOULOS")
    );

    let (status, _) = app
        .send(
            "POST",
            "/api/journalists/PAPADOPOULOS",
            &app.mcr_token,
            None,
        )
        .await?;
    assert_eq!(status, StatusCode::OK);
    assert!(app
        .repo
        .find_journalist_by_email("npapadopoulos@example.gr")?
        .is_none());

    Ok(())
}

#[tokio::test]
async fn the_mcr_fallback_journalist_cannot_be_deleted() -> Result<()> {
    // MCR is where every unresolved job is filed and is a delivery folder
    // name. Deleting it does not fail loudly; it silently breaks routing.
    let app = App::new()?;
    let (status, _) = app
        .send("POST", "/api/journalists/MCR", &app.mcr_token, None)
        .await?;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(app
        .repo
        .list_journalists()?
        .iter()
        .any(|j| j.surname == "MCR"));
    Ok(())
}

#[tokio::test]
async fn html_pages_render_for_the_roles_that_may_see_them() -> Result<()> {
    let app = App::new()?;

    for (uri, token, needle) in [
        ("/mcr", &app.mcr_token, "MCR"),
        // The wall board (P12.13), marked by its own script.
        ("/board", &app.mcr_token, "/static/board.js?v="),
        // Its words come from the dictionary since P12.10: the page's own script marks it.
        ("/user", &app.user_token, "/static/user.js?v="),
        // Its words come from the admin dictionaries since P13.6: the page's own script marks it.
        ("/admin", &app.admin_token, "/static/admin.js?v="),
    ] {
        let res = app
            .router
            .clone()
            .layer(MockConnectInfo(PEER.parse::<SocketAddr>().unwrap()))
            .oneshot(
                Request::builder()
                    .uri(uri)
                    .header("cookie", format!("omni_session={}", token))
                    .body(Body::empty())?,
            )
            .await?;
        assert_eq!(res.status(), StatusCode::OK, "{uri}");
        let body = res.into_body().collect().await?.to_bytes();
        let text = String::from_utf8_lossy(&body);
        assert!(text.contains(needle), "{uri} did not render its own page");
    }

    // /login is public.
    let res = app
        .router
        .clone()
        .layer(MockConnectInfo(PEER.parse::<SocketAddr>().unwrap()))
        .oneshot(Request::builder().uri("/login").body(Body::empty())?)
        .await?;
    assert_eq!(res.status(), StatusCode::OK);

    Ok(())
}

#[tokio::test]
async fn a_user_sees_only_their_own_jobs() -> Result<()> {
    let app = App::new()?;
    let reporter = app
        .repo
        .get_user_by_email("reporter@example.gr")?
        .unwrap();

    app.repo.add_job(
        "https://www.youtube.com/watch?v=mine",
        "1_PAPADAKI_MINE",
        "PAPADAKI",
        "MINE",
        "1",
        0,
        JobStatus::Pending,
        Some(reporter.id),
        None,
        None,
    )?;
    app.repo.add_job(
        "https://www.youtube.com/watch?v=theirs",
        "2_GEORGIOU_THEIRS",
        "GEORGIOU",
        "THEIRS",
        "2",
        0,
        JobStatus::Pending,
        None,
        None,
        None,
    )?;

    let (status, json) = app
        .send("GET", "/api/jobs/mine", &app.user_token, None)
        .await?;
    assert_eq!(status, StatusCode::OK);
    let jobs = json.get("jobs").unwrap().as_array().unwrap();
    assert_eq!(jobs.len(), 1);
    assert_eq!(jobs[0].get("keyword").unwrap(), "MINE");
    Ok(())
}

/// Policy C: MCR queues a video the sniffer offered from a job's article —
/// only one that is on the offer list, and only once.
#[tokio::test]
async fn an_offered_article_video_can_be_queued_once_and_nothing_else() -> Result<()> {
    let app = App::new()?;
    let mut parent = omni_core::models::NewJob::new("https://www.portal.example/story/1", "1A_MCR_SEISMOS", "MCR");
    parent.keyword = "SEISMOS".into();
    parent.index_str = "1A".into();
    let id = app.repo.enqueue(&parent, 24)?.job_id();
    let raw = "https://cdn.portal.example/video/master.m3u8";
    app.repo.set_candidates(
        id,
        Some(&json!([{ "url": raw, "index_str": "1D", "queued_job_id": null }]).to_string()),
    )?;
    let uri = format!("/api/jobs/{id}/offers/queue");

    // Not on the list: refused, nothing queued.
    let (status, _) = app
        .send("POST", &uri, &app.mcr_token, Some(json!({ "url": "https://evil.example/x.mp4" })))
        .await?;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(app.repo.get_all_jobs()?.len(), 1);

    // On the list: queued with the offered index, journalist and keyword.
    let (status, body) = app.send("POST", &uri, &app.mcr_token, Some(json!({ "url": raw }))).await?;
    assert_eq!(status, StatusCode::OK, "{body}");
    let new_id = body["job_id"].as_i64().unwrap();
    let queued = app.repo.get_job(new_id)?.unwrap();
    assert_eq!((queued.url.as_str(), queued.slug.as_str()), (raw, "01D_MCR_SEISMOS"));
    assert_eq!(queued.status, JobStatus::Pending);
    assert_eq!(queued.parent_job_id, Some(id), "the mail view files it under its article (plan P7.6)");
    // MCR had to queue it by hand (P11.0), and so acted on the article's own job too
    // (P11.5 review): no second chance may re-run it.
    assert_eq!((queued.human_touched, queued.touch_reason.as_deref()), (true, Some("queued")));
    let parent = app.repo.get_job(id)?.unwrap();
    assert_eq!((parent.human_touched, parent.touch_reason.as_deref()), (true, Some("offer")));

    // Twice: refused, and the offer remembers the job it became.
    let (status, body) = app.send("POST", &uri, &app.mcr_token, Some(json!({ "url": raw }))).await?;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    let offers: Value = serde_json::from_str(app.repo.get_job(id)?.unwrap().candidates_json.as_deref().unwrap())?;
    assert_eq!(offers[0]["queued_job_id"], json!(new_id));

    // A reporter cannot use it.
    let (status, _) = app.send("POST", &uri, &app.user_token, Some(json!({ "url": raw }))).await?;
    assert!(status == StatusCode::FORBIDDEN || status == StatusCode::UNAUTHORIZED, "{status}");
    Ok(())
}

/// P11.5 review (F2): MCR queued an offered video from a job waiting in
/// review; a later yt-dlp update must not re-run that job, and the autonomy
/// report counts it as one a person acted on.
#[tokio::test]
async fn a_job_whose_offer_mcr_queued_gets_no_second_chance() -> Result<()> {
    let app = App::new()?;
    let since = chrono::Utc::now() - chrono::Duration::minutes(1);
    let id = app.repo.enqueue(&omni_core::models::NewJob::new("https://www.portal.example/story/2", "1A_MCR_SEISMOS", "MCR"), 24)?.job_id();
    assert!(app.repo.lease_job_by_id(id, "host:1:0", 180)?);
    assert!(app.repo.finish(id, "host:1:0", JobStatus::RequiresReview, Some("NO_STREAM_FOUND"), Some("x"), None)?);
    let raw = "https://cdn.portal.example/video/other.m3u8";
    app.repo.set_candidates(id, Some(&json!([{ "url": raw, "index_str": "1B", "queued_job_id": null }]).to_string()))?;

    let (status, body) = app.send("POST", &format!("/api/jobs/{id}/offers/queue"), &app.mcr_token, Some(json!({ "url": raw }))).await?;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(omni_core::second_chance::after_ytdlp_update(&app.repo, "0123456789abcdef"), 0);
    assert_eq!(app.repo.get_job(id)?.unwrap().status, JobStatus::RequiresReview, "a job MCR settled was re-queued");

    assert!(app.repo.mark_completed_manually(id)?);
    let report = app.repo.autonomy_report(since)?;
    assert_eq!((report.totals.delivered_manual, report.totals.delivered_untouched), (1, 0));
    assert!(report.by_touch_reason.iter().any(|c| c.key == "offer"), "{:?}", report.by_touch_reason);
    Ok(())
}
// ==========================================
// MCR mail view (plan P7.8)
// ==========================================

/// A Message-ID in a query string.
fn q(key: &str) -> String {
    key.replace('%', "%25").replace('<', "%3C").replace('>', "%3E").replace('@', "%40").replace('+', "%2B")
}

/// A handled mail from GEORGIOU whose first link became a job; returns the job id.
fn seed_mail(app: &App, key: &str, body: &str, job_url: &str) -> Result<i64> {
    let mut new = omni_core::models::NewJob::new(job_url, "1_GEORGIOU_SEISMOS", "GEORGIOU");
    new.keyword = "SEISMOS".into();
    new.email_message_id = Some(key.into());
    let result = app.repo.enqueue(&new, omni_core::repository::DEFAULT_DEDUP_WINDOW_HOURS)?;
    app.repo.record_processed_mail(&omni_core::models::ProcessedMail {
        internet_message_id: key.into(),
        source_id: Some("AAMk-graph-id".into()),
        outcome: "JOBS".into(),
        from_address: Some("e.georgiou@example.gr".into()),
        from_name: Some("Ελένη Γεωργίου".into()),
        subject: Some("ΘΕΜΑΤΑ ΕΛΕΝΗΣ".into()),
        jobs_json: json!([{ "index_str": "1", "slug": "1_GEORGIOU_SEISMOS", "url": job_url, "status": "PENDING", "result": result }])
            .to_string(),
        received_at: Some(chrono::Utc::now()),
        body_text: Some(body.into()),
        parse_json: Some(
            json!({ "journalist": "GEORGIOU", "how": "sender", "outcome": "JOBS",
                    "sections": [{ "index_str": "1", "keyword": "SEISMOS" }] })
            .to_string(),
        ),
        ..Default::default()
    })?;
    Ok(result.job_id())
}

#[tokio::test]
async fn the_mail_view_lists_a_mail_and_shows_its_text_links_and_jobs() -> Result<()> {
    let app = App::new()?;
    let body = "1. ΣΕΙΣΜΟΣ\nhttps://www.youtube.com/watch?v=api00000001\nΔείτε και https://www.portal-news.example/";
    let id = seed_mail(&app, "<m1@example.gr>", body, "https://www.youtube.com/watch?v=api00000001")?;

    let (status, list) = app.send("GET", "/api/mails", &app.mcr_token, None).await?;
    assert_eq!(status, StatusCode::OK, "{list}");
    assert_eq!(list["entries"][0]["key"], "<m1@example.gr>");
    assert_eq!(list["entries"][0]["state"], "active");
    assert_eq!(list["entries"][0]["jobs"][0]["id"], id);
    assert_eq!(list["counts"]["all"], 1);
    assert!(list["job_counts"]["active"].as_i64().is_some());

    let uri = format!("/api/mails/view?key={}", q("<m1@example.gr>"));
    let (status, view) = app.send("GET", &uri, &app.mcr_token, None).await?;
    assert_eq!(status, StatusCode::OK, "{view}");
    assert_eq!(view["from_name"], "Ελένη Γεωργίου");
    assert_eq!(view["how"], "από τη διεύθυνση του αποστολέα");
    assert_eq!(view["links"][0]["jobs"], json!([id]));
    assert_eq!(view["links"][1]["skip"]["can_queue"], true);
    assert_eq!(view["jobs"][0]["id"], id);
    assert_eq!(view["jobs"][0]["place"]["link"], "l1");
    assert_eq!(view["next_index"], "2");
    assert_eq!(view["text"][0]["role"], "read");

    // The live refresh carries what changes, not the text.
    let (_, part) = app.send("GET", &format!("{uri}&parts=jobs"), &app.mcr_token, None).await?;
    assert!(part.get("text").is_none() && part["jobs"][0]["id"] == id, "{part}");

    let (status, _) = app.send("GET", "/api/mails/view?key=%3Cnope%40x%3E", &app.mcr_token, None).await?;
    assert_eq!(status, StatusCode::NOT_FOUND);
    Ok(())
}

/// P23.2: the desk gets what the link calls the video with each job, and the
/// note the assist read in the mail; `null` when there is none.
#[tokio::test]
async fn the_mail_view_gives_the_links_title_and_the_desk_note() -> Result<()> {
    let app = App::new()?;
    let link = "https://www.youtube.com/watch?v=api0000note";
    let id = seed_mail(&app, "<n1@example.gr>", &format!("1. ΣΕΙΣΜΟΣ\n{link}"), link)?;
    let uri = format!("/api/mails/view?key={}", q("<n1@example.gr>"));
    let (_, view) = app.send("GET", &uri, &app.mcr_token, None).await?;
    assert!(view.as_object().unwrap().contains_key("desk_note") && view["desk_note"].is_null(), "{view}");
    assert!(view["jobs"][0]["source_title"].is_null());

    assert!(app.repo.set_source_title(id, link, "Σεισμός 4,8 Ρίχτερ στη Σητεία")?);
    let mut mail = app.repo.get_processed_mail("<n1@example.gr>")?.unwrap();
    let mut parse: Value = serde_json::from_str(mail.parse_json.as_deref().unwrap())?;
    parse["desk_note"] = json!("Μόνο το πρώτο λεπτό");
    mail.parse_json = Some(parse.to_string());
    app.repo.record_processed_mail(&mail)?;
    let (_, view) = app.send("GET", &uri, &app.mcr_token, None).await?;
    assert_eq!(view["desk_note"], "Μόνο το πρώτο λεπτό");
    assert_eq!(view["jobs"][0]["source_title"], "Σεισμός 4,8 Ρίχτερ στη Σητεία");
    Ok(())
}

/// The mail's text reaches the panel as JSON strings, never as markup.
#[tokio::test]
async fn a_hostile_mail_text_is_returned_as_data() -> Result<()> {
    let app = App::new()?;
    let body = "<img src=x onerror=alert(1)>\nhttps://www.youtube.com/watch?v=xss00000002\n</div><script>alert(2)</script>";
    seed_mail(&app, "<x1@example.gr>", body, "https://www.youtube.com/watch?v=xss00000002")?;
    let res = app
        .router
        .clone()
        .layer(MockConnectInfo(PEER.parse::<SocketAddr>().unwrap()))
        .oneshot(
            Request::builder()
                .uri(format!("/api/mails/view?key={}", q("<x1@example.gr>")))
                .header("cookie", format!("omni_session={}", app.mcr_token))
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(res.headers()["content-type"], "application/json");
    let view: Value = serde_json::from_slice(&res.into_body().collect().await?.to_bytes())?;
    assert_eq!(view["text"][0]["lines"][0][0]["t"], "<img src=x onerror=alert(1)>");
    assert_eq!(view["text"][0]["lines"][2][0]["t"], "</div><script>alert(2)</script>");
    Ok(())
}

#[tokio::test]
async fn a_skipped_link_can_be_queued_from_its_mail_once() -> Result<()> {
    let app = App::new()?;
    let body = "1. ΣΕΙΣΜΟΣ\nhttps://www.youtube.com/watch?v=api00000003\nΔείτε και https://www.portal-news.example/\nΦωτο: https://www.example.gr/photo.jpg";
    seed_mail(&app, "<m3@example.gr>", body, "https://www.youtube.com/watch?v=api00000003")?;
    let send = |url: &str| json!({ "key": "<m3@example.gr>", "url": url });

    // Not in this mail: refused.
    let (status, _) = app
        .send("POST", "/api/mails/queue-link", &app.mcr_token, Some(send("https://evil.example/x")))
        .await?;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    // A photo: refused.
    let (status, _) = app
        .send("POST", "/api/mails/queue-link", &app.mcr_token, Some(send("https://www.example.gr/photo.jpg")))
        .await?;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    let (status, body) = app
        .send("POST", "/api/mails/queue-link", &app.mcr_token, Some(send("https://www.portal-news.example/")))
        .await?;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["slug"], "02_GEORGIOU_SEISMOS", "next number, the mail's journalist, the story next to it");
    let job = app.repo.get_job(body["job_id"].as_i64().unwrap())?.unwrap();
    assert_eq!(job.email_message_id.as_deref(), Some("<m3@example.gr>"));
    assert_eq!(job.status, JobStatus::Pending);
    // MCR queued a link the parser skipped (P11.0): touched. The mail's own job is not.
    assert_eq!((job.human_touched, job.touch_reason.as_deref()), (true, Some("queued")));
    let from_mail = app.repo.get_all_jobs()?.into_iter().find(|j| j.slug == "1_GEORGIOU_SEISMOS").unwrap();
    assert_eq!((from_mail.human_touched, from_mail.touch_reason), (false, None));

    // Filed under its link in the view; a second click is refused.
    let (_, view) = app
        .send("GET", &format!("/api/mails/view?key={}", q("<m3@example.gr>")), &app.mcr_token, None)
        .await?;
    assert_eq!(view["links"][1]["jobs"], json!([job.id]), "{view}");
    let (status, _) = app
        .send("POST", "/api/mails/queue-link", &app.mcr_token, Some(send("https://www.portal-news.example/")))
        .await?;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    Ok(())
}

fn yt167(i: usize) -> String {
    format!("https://www.youtube.com/watch?v=v{i:010}")
}

/// P17.67: a handled mail of 105 links whose first 100 were queued; its kept
/// text shows the first `shown` links.
fn seed_over_limit_mail(app: &App, key: &str, shown: usize) -> Result<()> {
    let yt = yt167;
    let mut records = Vec::new();
    for i in 1..=100 {
        let slug = format!("1{}_GEORGIOU_SEISMOS", i);
        let mut new = omni_core::models::NewJob::new(yt(i), slug.clone(), "GEORGIOU");
        new.keyword = "SEISMOS".into();
        new.email_message_id = Some(key.into());
        let result = app.repo.enqueue(&new, omni_core::repository::DEFAULT_DEDUP_WINDOW_HOURS)?;
        records.push(json!({ "index_str": "1", "slug": slug, "url": yt(i), "status": "PENDING", "result": result }));
    }
    app.repo.record_processed_mail(&omni_core::models::ProcessedMail {
        internet_message_id: key.into(),
        outcome: "JOBS".into(),
        from_address: Some("e.georgiou@example.gr".into()),
        subject: Some("ΘΕΜΑΤΑ ΕΛΕΝΗΣ".into()),
        jobs_json: json!(records).to_string(),
        received_at: Some(chrono::Utc::now()),
        body_text: Some(format!("1. ΣΕΙΣΜΟΣ\n{}", (1..=shown).map(yt).collect::<Vec<_>>().join("\n"))),
        parse_json: Some(
            json!({ "journalist": "GEORGIOU", "how": "sender", "outcome": "JOBS",
                    "warnings": [{ "code": "TOO_MANY_LINKS", "detail": "5" }],
                    "over_limit": (101..=105).map(yt).collect::<Vec<_>>(),
                    "sections": [{ "index_str": "1", "keyword": "SEISMOS" }] })
            .to_string(),
        ),
        ..Default::default()
    })?;
    Ok(())
}

/// P17.67: a link past the per-mail limit is queued from its mail by MCR,
/// once; a link the watcher queued is refused.
#[tokio::test]
async fn a_link_past_the_limit_can_be_queued_from_its_mail_once() -> Result<()> {
    let app = App::new()?;
    let key = "<m167@example.gr>";
    let yt = yt167;
    seed_over_limit_mail(&app, key, 105)?;
    let send = |url: String| json!({ "key": key, "url": url });

    let (status, body) = app.send("POST", "/api/mails/queue-link", &app.mcr_token, Some(send(yt(101)))).await?;
    assert_eq!(status, StatusCode::OK, "{body}");
    let job = app.repo.get_job(body["job_id"].as_i64().unwrap())?.unwrap();
    assert_eq!((job.url.as_str(), job.email_message_id.as_deref()), (yt(101).as_str(), Some(key)));
    assert_eq!(app.repo.get_all_jobs()?.len(), 101);

    let (status, _) = app.send("POST", "/api/mails/queue-link", &app.mcr_token, Some(send(yt(101)))).await?;
    assert_eq!(status, StatusCode::BAD_REQUEST, "a second click");
    let (status, body) = app.send("POST", "/api/mails/queue-link", &app.mcr_token, Some(send(yt(1)))).await?;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(body.to_string().contains("έχει ήδη μπει στην ουρά"), "{body}");
    assert_eq!(app.repo.get_all_jobs()?.len(), 101);
    Ok(())
}

/// P17.67: a link past the limit that the kept text no longer shows (the text
/// is cut at 256 KiB) can still be queued from its mail.
#[tokio::test]
async fn a_link_past_the_limit_missing_from_the_kept_text_can_be_queued() -> Result<()> {
    let app = App::new()?;
    let key = "<m167cut@example.gr>";
    seed_over_limit_mail(&app, key, 100)?;
    let (_, view) = app.send("GET", &format!("/api/mails/view?key={}", q(key)), &app.mcr_token, None).await?;
    let listed = view["links"].as_array().unwrap().iter().find(|l| l["url"] == yt167(103)).cloned().expect("listed");
    assert_eq!(listed["skip"]["can_queue"], true, "{listed}");

    let send = json!({ "key": key, "url": yt167(103) });
    let (status, body) = app.send("POST", "/api/mails/queue-link", &app.mcr_token, Some(send.clone())).await?;
    assert_eq!(status, StatusCode::OK, "{body}");
    let job = app.repo.get_job(body["job_id"].as_i64().unwrap())?.unwrap();
    assert_eq!(job.url, yt167(103));
    let (status, _) = app.send("POST", "/api/mails/queue-link", &app.mcr_token, Some(send)).await?;
    assert_eq!(status, StatusCode::BAD_REQUEST, "a second click");
    Ok(())
}

/// P11.15a: from the mail view, a locker share of one file fetched directly
/// is queued for the pipeline; a locker a person must fetch waits for MCR.
#[tokio::test]
async fn a_direct_locker_link_from_a_mail_is_queued_for_the_pipeline() -> Result<()> {
    let app = App::new()?;
    let body = "1. ΣΕΙΣΜΟΣ\nhttps://www.youtube.com/watch?v=api00000004\n\
                Το βίντεο: https://drive.google.com/file/d/1AbC_dEf-GhIjKlMn/view?usp=sharing\n\
                Και εδώ: https://we.tl/t-desk00001";
    seed_mail(&app, "<m4@example.gr>", body, "https://www.youtube.com/watch?v=api00000004")?;
    let send = |url: &str| json!({ "key": "<m4@example.gr>", "url": url });
    let mut queued = Vec::new();
    for url in ["https://drive.google.com/file/d/1AbC_dEf-GhIjKlMn/view?usp=sharing", "https://we.tl/t-desk00001"] {
        let (status, body) = app.send("POST", "/api/mails/queue-link", &app.mcr_token, Some(send(url))).await?;
        assert_eq!(status, StatusCode::OK, "{url}: {body}");
        queued.push(app.repo.get_job(body["job_id"].as_i64().unwrap())?.unwrap());
    }
    assert_eq!((queued[0].status, queued[0].extraction_method.as_deref()), (JobStatus::Pending, Some("locker")));
    assert_eq!((queued[1].status, queued[1].extraction_method.as_deref()), (JobStatus::ManualDownload, Some("locker")));
    Ok(())
}

/// P17.7: the watcher's "this mail already made this job" rule is not MCR's.
/// A link whose job of the same mail is not filed under it in the view (here a
/// locker job waiting for MCR, missing from the mail's record) is queued again
/// when MCR asks: a new job, not the old one.
#[tokio::test]
async fn mcr_queueing_a_link_of_a_mail_that_has_a_job_for_it_still_makes_a_job() -> Result<()> {
    let app = App::new()?;
    let body = "1. ΣΕΙΣΜΟΣ\nhttps://www.youtube.com/watch?v=api00000017\nΚαι εδώ: https://we.tl/t-desk00017";
    seed_mail(&app, "<m17@example.gr>", body, "https://www.youtube.com/watch?v=api00000017")?;
    let mut old = omni_core::models::NewJob::new("https://we.tl/t-desk00017", "2_GEORGIOU_SEISMOS", "GEORGIOU");
    old.status = JobStatus::ManualDownload;
    old.email_message_id = Some("<m17@example.gr>".into());
    let old_id = app.repo.enqueue(&old, omni_core::repository::DEFAULT_DEDUP_WINDOW_HOURS)?.job_id();
    assert_eq!(
        app.repo.job_of_mail("<m17@example.gr>", "https://we.tl/t-desk00017")?,
        Some((old_id, JobStatus::ManualDownload))
    );

    let (status, body) = app
        .send("POST", "/api/mails/queue-link", &app.mcr_token, Some(json!({ "key": "<m17@example.gr>", "url": "https://we.tl/t-desk00017" })))
        .await?;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["duplicate"], false, "{body}");
    let new_id = body["job_id"].as_i64().unwrap();
    assert_ne!(new_id, old_id, "MCR's queue-link reused the mail's old job");
    assert_eq!(app.repo.get_job(new_id)?.unwrap().email_message_id.as_deref(), Some("<m17@example.gr>"));
    Ok(())
}

#[tokio::test]
async fn only_a_mail_the_watcher_gave_up_on_can_be_read_again_from_the_desk() -> Result<()> {
    let app = App::new()?;
    seed_mail(&app, "<ok@example.gr>", "x https://youtu.be/okokokok", "https://youtu.be/okokokok")?;
    app.repo.record_processed_mail(&omni_core::models::ProcessedMail {
        internet_message_id: "<failed@example.gr>".into(),
        source_id: Some("AAMk-failed".into()),
        outcome: "FAILED".into(),
        subject: Some("Πλάνα λιμάνι".into()),
        ..Default::default()
    })?;
    let ask = |key: &str| json!({ "key": key });

    let (status, _) = app.send("POST", "/api/mails/reprocess", &app.mcr_token, Some(ask("<ok@example.gr>"))).await?;
    assert_eq!(status, StatusCode::BAD_REQUEST, "a handled mail stays with the administrator");
    let (status, _) = app.send("POST", "/api/mails/reprocess", &app.mcr_token, Some(ask("<nope@example.gr>"))).await?;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, body) =
        app.send("POST", "/api/mails/reprocess", &app.mcr_token, Some(ask("<failed@example.gr>"))).await?;
    assert_eq!(status, StatusCode::OK, "{body}");
    let pending: Vec<String> = app.repo.pending_mail_reprocess()?.into_iter().map(|(k, _, _)| k).collect();
    assert_eq!(pending, vec!["<failed@example.gr>"]);
    Ok(())
}

/// P11.11a: MCR filed a mail from an unknown sender under a journalist and asks the
/// system to remember the address. The next mail from it is filed under them; an
/// address that is someone else's is never moved.
#[tokio::test]
async fn mcr_remembers_an_unknown_sender_for_the_journalist_it_chose() -> Result<()> {
    let app = App::new()?;
    app.repo.save_journalist("GEORGIOU", "Eleni Georgiou", &["e.georgiou@example.gr".into()], 0)?;
    app.repo.save_journalist("NIKOLAOU", "Giorgos Nikolaou", &[], 0)?;
    let mail = |key: &str, from: &str| omni_core::models::ProcessedMail {
        internet_message_id: key.into(),
        source_id: Some("AAMk-x".into()),
        outcome: "JOBS".into(),
        from_address: Some(from.into()),
        subject: Some("Πλάνα".into()),
        ..Default::default()
    };
    app.repo.record_processed_mail(&mail("<new@example.gr>", "Freelance.Crew@Example.net"))?;
    app.repo.record_processed_mail(&mail("<known@example.gr>", "e.georgiou@example.gr"))?;
    let view = |key: &str| format!("/api/mails/view?key={}", q(key));
    let ask = |key: &str, surname: &str| json!({ "key": key, "surname": surname });

    let (_, v) = app.send("GET", &view("<new@example.gr>"), &app.mcr_token, None).await?;
    assert_eq!(v["sender_on_roster"], false, "the desk offers the button: {v}");

    // MCR is where unknown mail goes, never a journalist to remember.
    let (status, _) = app.send("POST", "/api/mails/remember-sender", &app.mcr_token, Some(ask("<new@example.gr>", "MCR"))).await?;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let (status, _) = app.send("POST", "/api/mails/remember-sender", &app.mcr_token, Some(ask("<nope@example.gr>", "NIKOLAOU"))).await?;
    assert_eq!(status, StatusCode::NOT_FOUND);

    let (status, body) =
        app.send("POST", "/api/mails/remember-sender", &app.mcr_token, Some(ask("<new@example.gr>", "nikolaou"))).await?;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!((body["surname"].as_str(), body["already"].as_bool()), (Some("NIKOLAOU"), Some(false)));
    assert_eq!(app.repo.find_journalist_by_email("freelance.crew@example.net")?.as_deref(), Some("NIKOLAOU"));
    let (_, v) = app.send("GET", &view("<new@example.gr>"), &app.mcr_token, None).await?;
    assert_eq!(v["sender_on_roster"], true);
    // A second click changes nothing.
    let (status, body) =
        app.send("POST", "/api/mails/remember-sender", &app.mcr_token, Some(ask("<new@example.gr>", "NIKOLAOU"))).await?;
    assert_eq!((status, body["already"].as_bool()), (StatusCode::OK, Some(true)));

    // GEORGIOU's address is not moved to NIKOLAOU.
    let (status, body) =
        app.send("POST", "/api/mails/remember-sender", &app.mcr_token, Some(ask("<known@example.gr>", "NIKOLAOU"))).await?;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(app.repo.find_journalist_by_email("e.georgiou@example.gr")?.as_deref(), Some("GEORGIOU"));
    let nikolaou = app.repo.list_journalists()?.into_iter().find(|j| j.surname == "NIKOLAOU").unwrap();
    assert_eq!(nikolaou.emails, vec!["freelance.crew@example.net"]);
    Ok(())
}

#[tokio::test]
async fn a_link_added_by_hand_is_an_entry_of_its_own_with_a_timeline() -> Result<()> {
    let app = App::new()?;
    let (status, created) = app
        .send(
            "POST",
            "/api/jobs",
            &app.mcr_token,
            Some(json!({ "url": "https://www.ertnews.gr/video/kairos/", "journalist": "MCR", "keyword": "KAIROS" })),
        )
        .await?;
    assert_eq!(status, StatusCode::OK, "{created}");
    let id = created["job_id"].as_i64().unwrap();

    let (_, list) = app.send("GET", "/api/mails", &app.mcr_token, None).await?;
    assert_eq!(list["entries"][0]["kind"], "manual");
    assert_eq!(list["entries"][0]["key"], id.to_string());
    assert_eq!(list["entries"][0]["added_by_name"], "MCR Desk");

    let (status, view) =
        app.send("GET", &format!("/api/mails/view?kind=manual&key={id}"), &app.mcr_token, None).await?;
    assert_eq!(status, StatusCode::OK, "{view}");
    assert_eq!(view["links"][0]["jobs"], json!([id]));
    assert_eq!(view["jobs"][0]["place"]["shared"], false);

    let (status, detail) = app.send("GET", &format!("/api/jobs/{id}"), &app.mcr_token, None).await?;
    assert_eq!(status, StatusCode::OK);
    assert!(detail["events"][0]["message"].as_str().unwrap_or("").starts_with("Queued as"), "{detail}");
    Ok(())
}

/// Plan P7.11: a video on the desk says which mail it came from, and the
/// mail list can be asked for the page that holds that mail.
#[tokio::test]
async fn a_video_on_the_desk_names_its_mail_and_the_list_finds_it() -> Result<()> {
    let app = App::new()?;
    let id = seed_mail(&app, "<m9@example.gr>", "1. Α\nhttps://youtu.be/m9m9m9m9", "https://youtu.be/m9m9m9m9")?;
    let (status, page) = app.send("GET", "/api/jobs?view=live", &app.mcr_token, None).await?;
    assert_eq!(status, StatusCode::OK);
    let job = page["jobs"].as_array().unwrap().iter().find(|j| j["id"] == id).unwrap();
    assert_eq!(job["mail_subject"], "ΘΕΜΑΤΑ ΕΛΕΝΗΣ");
    assert_eq!(job["email_message_id"], "<m9@example.gr>");

    let (status, list) = app
        .send("GET", &format!("/api/mails?per_page=5&focus=mail%3A{}", q("<m9@example.gr>")), &app.mcr_token, None)
        .await?;
    assert_eq!(status, StatusCode::OK, "{list}");
    assert_eq!(list["page"], 1);
    assert_eq!(list["entries"][0]["key"], "<m9@example.gr>");
    Ok(())
}

/// Plan P7.19: a waiting video says its place; one in back-off has none.
#[tokio::test]
async fn waiting_videos_get_a_queue_position_and_back_off_ones_do_not() -> Result<()> {
    let app = App::new()?;
    let new = |n: u32| omni_core::models::NewJob::new(format!("https://example.gr/q{n}"), format!("{n}_ANNA_QUEUE"), "ANNA");
    let backoff = app.repo.enqueue(&new(1), 24)?.job_id();
    app.repo.lease_job("W", 180)?.expect("leasable");
    assert!(app.repo.requeue_after(backoff, "W", chrono::Duration::minutes(5), "E_TEST", "later")?);
    let first = app.repo.enqueue(&new(2), 24)?.job_id();
    let second = app.repo.enqueue(&new(3), 24)?.job_id();

    let (status, page) = app.send("GET", "/api/jobs?view=live", &app.mcr_token, None).await?;
    assert_eq!(status, StatusCode::OK);
    let find = |id: i64| page["jobs"].as_array().unwrap().iter().find(|j| j["id"] == id).unwrap().clone();
    assert_eq!(find(first)["queue_position"], 1);
    assert_eq!(find(second)["queue_position"], 2);
    assert!(find(backoff).get("queue_position").is_none(), "{}", find(backoff));
    Ok(())
}

#[tokio::test]
async fn the_mail_view_gives_a_queue_position_to_ready_videos_only() -> Result<()> {
    let app = App::new()?;
    let ready = seed_mail(&app, "<m19@example.gr>", "1. Α\nhttps://example.gr/q19a", "https://example.gr/q19a")?;
    let mut other = omni_core::models::NewJob::new("https://example.gr/q19b", "2_GEORGIOU_SEISMOS", "GEORGIOU");
    other.email_message_id = Some("<m19@example.gr>".into());
    let waiting = app.repo.enqueue(&other, 24)?.job_id();
    // Lease the second one by hand so it can go into back-off.
    app.repo.lease_job("W", 180)?; // takes `ready`
    app.repo.lease_job("W2", 180)?; // takes `waiting`
    assert!(app.repo.requeue_after(waiting, "W2", chrono::Duration::minutes(5), "E_TEST", "later")?);
    assert!(app.repo.requeue_after(ready, "W", chrono::Duration::seconds(-1), "E_TEST", "later")?);

    let uri = format!("/api/mails/view?key={}", q("<m19@example.gr>"));
    let (status, view) = app.send("GET", &uri, &app.mcr_token, None).await?;
    assert_eq!(status, StatusCode::OK, "{view}");
    let find = |id: i64| view["jobs"].as_array().unwrap().iter().find(|j| j["id"] == id).unwrap().clone();
    assert_eq!(find(ready)["queue_position"], 1, "{view}");
    assert!(find(waiting).get("queue_position").is_none(), "{view}");
    Ok(())
}

#[tokio::test]
async fn mcr_can_mark_a_review_video_as_put_into_dalet_once() -> Result<()> {
    let app = App::new()?;
    let id = app
        .repo
        .enqueue(
            &omni_core::models::NewJob::new("https://example.gr/locker", "1_NIKOLAOU_LOCKER", "NIKOLAOU"),
            omni_core::repository::DEFAULT_DEDUP_WINDOW_HOURS,
        )?
        .job_id();
    app.repo.lease_job("test-worker", 180)?.expect("pending job leases");

    // A running job is refused.
    let uri = format!("/api/jobs/{id}/mark-done");
    let (status, json) = app.send("POST", &uri, &app.mcr_token, None).await?;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(json["error"]["code"], "NOT_MARKABLE");
    assert_eq!(app.repo.get_job(id)?.unwrap().status, JobStatus::Running);

    app.repo
        .finish(id, "test-worker", JobStatus::RequiresReview, Some("E_TEST"), Some("why"), None)?;
    let (status, _) = app.send("POST", &uri, &app.mcr_token, None).await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(app.repo.get_job(id)?.unwrap().status, JobStatus::CompletedManual);
    let events = app.repo.get_job_events(id, 100)?;
    assert!(
        events.iter().any(|e| e.message.starts_with("Finished as COMPLETED_MANUAL: put into Dalet by hand")),
        "no event recorded"
    );

    let (status, json) = app.send("POST", &uri, &app.mcr_token, None).await?;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(json["error"]["code"], "NOT_MARKABLE");
    Ok(())
}

#[tokio::test]
async fn mcr_cancels_a_waiting_video_and_it_stays_in_the_list() -> Result<()> {
    let app = App::new()?;
    let id = app
        .repo
        .enqueue(
            &omni_core::models::NewJob::new("https://example.gr/cancel", "1_NIKOLAOU_CANCEL", "NIKOLAOU"),
            omni_core::repository::DEFAULT_DEDUP_WINDOW_HOURS,
        )?
        .job_id();
    let uri = format!("/api/jobs/{id}/cancel");
    let (status, json) = app.send("POST", &uri, &app.mcr_token, None).await?;
    assert_eq!(status, StatusCode::OK, "{json}");
    assert_eq!(app.repo.get_job(id)?.unwrap().status, JobStatus::Cancelled);
    let events = app.repo.get_job_events(id, 100)?;
    assert!(events.iter().any(|e| e.level == "WARN" && e.message.starts_with("Cancelled by")), "no event");

    let (status, json) = app.send("POST", &uri, &app.mcr_token, None).await?;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(json["error"]["code"], "NOT_CANCELLABLE");
    Ok(())
}

#[tokio::test]
async fn a_video_that_is_delivering_is_too_late_to_cancel() -> Result<()> {
    let app = App::new()?;
    let id = app
        .repo
        .enqueue(
            &omni_core::models::NewJob::new("https://example.gr/late", "1_NIKOLAOU_LATE", "NIKOLAOU"),
            omni_core::repository::DEFAULT_DEDUP_WINDOW_HOURS,
        )?
        .job_id();
    app.repo.lease_job("test-worker", 180)?.expect("pending job leases");
    assert!(app.repo.set_stage(id, "test-worker", omni_core::models::JobStage::Deliver)?);

    let (status, json) = app.send("POST", &format!("/api/jobs/{id}/cancel"), &app.mcr_token, None).await?;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(json["error"]["code"], "TOO_LATE");
    assert_eq!(app.repo.get_job(id)?.unwrap().status, JobStatus::Running);
    Ok(())
}

#[tokio::test]
async fn cancel_and_discard_fire_the_running_workers_token() -> Result<()> {
    let app = App::new()?;
    for (n, discard) in [(1, false), (2, true)] {
        let id = app
            .repo
            .enqueue(
                &omni_core::models::NewJob::new(format!("https://example.gr/kill{n}"), format!("{n}_NIKOLAOU_KILL"), "NIKOLAOU"),
                omni_core::repository::DEFAULT_DEDUP_WINDOW_HOURS,
            )?
            .job_id();
        app.repo.lease_job("test-worker", 180)?.expect("pending job leases");
        let guard = app.busy.guard(id, "test-worker");
        let token = guard.token();
        assert!(!token.is_cancelled());

        let (status, json) = if discard {
            app.send("POST", &format!("/api/jobs/{id}/discard"), &app.mcr_token, None).await?
        } else {
            app.send("POST", &format!("/api/jobs/{id}/cancel"), &app.mcr_token, None).await?
        };
        assert_eq!(status, StatusCode::OK, "{json}");
        assert!(token.is_cancelled(), "the worker's tool would run on (discard={discard})");
    }
    Ok(())
}

#[tokio::test]
async fn a_job_whose_worker_is_still_stopping_is_not_queued_again() -> Result<()> {
    let app = App::new()?;
    let id = app
        .repo
        .enqueue(
            &omni_core::models::NewJob::new("https://example.gr/stop", "1_NIKOLAOU_STOP", "NIKOLAOU"),
            omni_core::repository::DEFAULT_DEDUP_WINDOW_HOURS,
        )?
        .job_id();
    app.repo.lease_job("test-worker", 180)?.expect("pending job leases");
    assert!(app.repo.cancel_job(id)? == omni_core::repository::CancelOutcome::Cancelled);
    let busy_guard = app.busy.guard(id, "test-worker");

    for (uri, body) in [
        (format!("/api/jobs/{id}/retry"), None),
        (format!("/api/jobs/{id}/override"), Some(serde_json::json!({ "url": "https://example.gr/other" }))),
        (format!("/api/jobs/{id}/redownload"), None),
    ] {
        let (status, json) = app.send("POST", &uri, &app.mcr_token, body).await?;
        assert_eq!(status, StatusCode::CONFLICT, "{uri}: {json}");
        assert_eq!(json["error"]["code"], "STILL_STOPPING", "{uri}");
    }
    let row = app.repo.get_job(id)?.unwrap();
    assert_eq!(row.status, JobStatus::Cancelled, "the row must not be touched");

    drop(busy_guard);
    let (status, json) = app.send("POST", &format!("/api/jobs/{id}/retry"), &app.mcr_token, None).await?;
    assert_eq!(status, StatusCode::OK, "{json}");
    assert_eq!(app.repo.get_job(id)?.unwrap().status, JobStatus::Pending);
    Ok(())
}

/// P17.63: «Δοκιμή ξανά», «Χρήση αυτού του συνδέσμου» and «Νέα λήψη» on a job whose
/// link another job already has answer 409 with the twin's number, and change nothing.
#[tokio::test]
async fn running_a_job_again_whose_link_has_a_twin_is_refused_with_its_number() -> Result<()> {
    let app = App::new()?;
    let queue = |url: &str, n: u32, status: JobStatus| -> Result<i64> {
        let id = app
            .repo
            .enqueue(&omni_core::models::NewJob::new(url, format!("{n}_NIKOLAOU_TWIN"), "NIKOLAOU"), 0)?
            .job_id();
        app.repo.update_job_status(id, status, None, None, None)?;
        Ok(id)
    };
    let review = queue("https://example.gr/twin/a", 1, JobStatus::RequiresReview)?;
    let delivered = queue("https://example.gr/twin/b", 2, JobStatus::Completed)?;
    let twin_a = queue("https://example.gr/twin/a", 3, JobStatus::Completed)?;
    let twin_b = queue("https://example.gr/twin/b", 4, JobStatus::Pending)?;

    for (uri, body, twin, id) in [
        (format!("/api/jobs/{review}/retry"), None, twin_a, review),
        (
            format!("/api/jobs/{review}/override"),
            Some(serde_json::json!({ "url": "https://example.gr/twin/b" })),
            twin_b,
            review,
        ),
        (format!("/api/jobs/{delivered}/redownload"), None, twin_b, delivered),
    ] {
        let before = app.repo.get_job(id)?.unwrap();
        let (status, json) = app.send("POST", &uri, &app.mcr_token, body).await?;
        assert_eq!(status, StatusCode::CONFLICT, "{uri}: {json}");
        assert_eq!(json["error"]["code"], "DUPLICATE_LINK", "{uri}");
        assert_eq!(json["error"]["message"], format!("Αυτός ο σύνδεσμος είναι ήδη η εργασία #{twin}."), "{uri}");
        let after = app.repo.get_job(id)?.unwrap();
        assert_eq!((after.status, after.url), (before.status, before.url), "{uri}: the row changed");
    }

    // Without the twins the same actions work as before.
    app.repo.update_job_status(twin_a, JobStatus::Failed, None, None, None)?;
    app.repo.update_job_status(twin_b, JobStatus::Cancelled, None, None, None)?;
    let (status, json) = app.send("POST", &format!("/api/jobs/{review}/retry"), &app.mcr_token, None).await?;
    assert_eq!(status, StatusCode::OK, "{json}");
    let (status, json) = app.send("POST", &format!("/api/jobs/{delivered}/redownload"), &app.mcr_token, None).await?;
    assert_eq!(status, StatusCode::OK, "{json}");
    Ok(())
}

#[tokio::test]
async fn mcr_can_hide_old_review_videos_and_show_them_again() -> Result<()> {
    let app = App::new()?;
    let id = app
        .repo
        .enqueue(
            &omni_core::models::NewJob::new("https://example.gr/old", "1_NIKOLAOU_OLD", "NIKOLAOU"),
            omni_core::repository::DEFAULT_DEDUP_WINDOW_HOURS,
        )?
        .job_id();
    app.repo.lease_job("test-worker", 180)?.expect("pending job leases");
    app.repo.finish(id, "test-worker", JobStatus::RequiresReview, Some("E_TEST"), Some("why"), None)?;

    // The default (72 h) leaves a fresh job alone.
    let (status, json) = app.send("POST", "/api/jobs/review/hide-old", &app.mcr_token, None).await?;
    assert_eq!(status, StatusCode::OK, "{json}");
    assert_eq!(json["hidden"], 0);

    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    let (status, json) = app
        .send("POST", "/api/jobs/review/hide-old", &app.mcr_token, Some(json!({ "hours": 0 })))
        .await?;
    assert_eq!(status, StatusCode::OK, "{json}");
    assert_eq!(json["hidden"], 1);

    let (_, page) = app.send("GET", "/api/jobs?view=review", &app.mcr_token, None).await?;
    assert_eq!(page["total"], 0, "{page}");
    assert_eq!(page["counts"]["review"], 0);
    assert_eq!(page["counts"]["review_hidden"], 1);
    assert!(page["counts"]["completed_today"].as_i64().is_some(), "{page}");

    let (_, page) = app.send("GET", "/api/jobs?view=review&hidden=1", &app.mcr_token, None).await?;
    assert_eq!(page["total"], 1, "{page}");
    assert!(page["jobs"][0]["cleared_at"].is_string(), "the card can say it is hidden: {page}");
    Ok(())
}

/// P19.7a: the status, the job list and the mail list carry the desk's
/// today split; `oldest_today_at` is null while nothing waits today.
#[tokio::test]
async fn the_status_and_the_lists_carry_the_today_split() -> Result<()> {
    let app = App::new()?;
    let (_, st) = app.send("GET", "/api/system/status", &app.mcr_token, None).await?;
    let q = &st["queue"];
    assert_eq!((&q["waiting_today"], &q["waiting_older"]), (&json!(0), &json!(0)), "{q}");
    assert!(q["oldest_today_at"].is_null(), "nothing waits, yet a time: {q}");
    let since = chrono::DateTime::parse_from_rfc3339(q["today_since"].as_str().expect("today_since"))?;
    // min(local midnight, now - 2 h), within the request's second.
    let now = chrono::Utc::now();
    let want = omni_core::timestamps::local_midnight(now).min(now - chrono::Duration::hours(2));
    assert!((since.with_timezone(&chrono::Utc) - want).num_seconds().abs() <= 1, "{since} vs {want}");

    let id = app
        .repo
        .enqueue(
            &omni_core::models::NewJob::new("https://example.gr/today", "1_NIKOLAOU_TODAY", "NIKOLAOU"),
            omni_core::repository::DEFAULT_DEDUP_WINDOW_HOURS,
        )?
        .job_id();
    app.repo.lease_job("test-worker", 180)?.expect("pending job leases");
    app.repo.finish(id, "test-worker", JobStatus::RequiresReview, Some("E_TEST"), Some("why"), None)?;

    let (_, st) = app.send("GET", "/api/system/status", &app.mcr_token, None).await?;
    let q = &st["queue"];
    assert_eq!((&q["waiting_today"], &q["waiting_older"]), (&json!(1), &json!(0)), "{q}");
    assert!(q["oldest_today_at"].is_string(), "{q}");
    let (_, page) = app.send("GET", "/api/jobs?view=review", &app.mcr_token, None).await?;
    assert_eq!((&page["counts"]["review_today"], &page["counts"]["review_older"]), (&json!(1), &json!(0)), "{page}");
    let (_, mails) = app.send("GET", "/api/mails", &app.mcr_token, None).await?;
    assert_eq!(mails["counts"]["attention_today"], 1, "{}", mails["counts"]);
    assert_eq!(mails["counts"]["attention_older"], 0, "{}", mails["counts"]);
    assert_eq!(mails["job_counts"]["review_older"], 0, "{}", mails["job_counts"]);
    assert_eq!(mails["job_counts"]["review_today"], 1, "{}", mails["job_counts"]);
    Ok(())
}

#[tokio::test]
async fn the_self_check_panel_lists_thirty_days_of_self_heal() -> Result<()> {
    let app = App::new()?;
    let (_, json) = app.send("GET", "/api/admin/selfcheck", &app.admin_token, None).await?;
    assert_eq!(json["selfheal"], json!([]));

    let now = chrono::Utc::now();
    app.repo.record_selfheal("old.example", "nothing", None, None, 0, None, now - chrono::Duration::days(31))?;
    app.repo.record_selfheal("news.example", "found", Some("0123abcd"), Some("llm"), 3, None, now - chrono::Duration::days(3))?;
    let (_, json) = app.send("GET", "/api/admin/selfcheck", &app.admin_token, None).await?;
    let rows = json["selfheal"].as_array().expect("selfheal array");
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!((rows[0]["domain"].as_str(), rows[0]["outcome"].as_str(), rows[0]["origin"].as_str()), (Some("news.example"), Some("found"), Some("llm")));
    assert_eq!(rows[0]["pages"], 3);
    Ok(())
}

#[tokio::test]
async fn the_self_check_panel_lists_the_site_canaries() -> Result<()> {
    let app = App::new()?;
    let (status, json) = app.send("GET", "/api/admin/selfcheck", &app.admin_token, None).await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(json["canaries"], json!([]));

    app.repo.add_canary("news.example", "https://news.example/a", None, chrono::Utc::now())?;
    let id = app.repo.list_canaries()?[0].id;
    app.repo.record_canary_result(id, false, "no video found on the page")?;
    let (_, json) = app.send("GET", "/api/admin/selfcheck", &app.admin_token, None).await?;
    let rows = json["canaries"].as_array().expect("canaries array");
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0]["domain"], "news.example");
    assert_eq!(rows[0]["url"], "https://news.example/a");
    assert_eq!(rows[0]["last_ok"], false);
    assert_eq!(rows[0]["last_detail"], "no video found on the page");
    assert!(rows[0]["last_checked_at"].is_string());
    // The existing fields are still there.
    assert!(json["links"].is_array());
    Ok(())
}

// ---- videos held for approval (P10.5) ----

const HELD_SHA: &str = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";

/// A job held for approval, with a file in its held directory.
fn held_job(app: &App, n: u32) -> Result<i64> {
    let id = app
        .repo
        .enqueue(
            &omni_core::models::NewJob::new(format!("https://example.gr/h{n}"), format!("{n}_NIKOLAOU_HELD"), "NIKOLAOU"),
            omni_core::repository::DEFAULT_DEDUP_WINDOW_HOURS,
        )?
        .job_id();
    app.repo.lease_job("test-worker", 180)?.expect("pending job leases");
    let dir = omni_core::held::held_dir(&app._dir.path().join("temp"), id);
    std::fs::create_dir_all(&dir)?;
    std::fs::write(dir.join("clip.mxf"), b"abc")?;
    assert!(app.repo.hold_output(
        id,
        "test-worker",
        &dir.join("clip.mxf").to_string_lossy(),
        3,
        HELD_SHA,
        Some(2.0),
        chrono::Utc::now() + chrono::Duration::hours(24),
    )?);
    assert!(app.repo.finish(id, "test-worker", JobStatus::AwaitingApproval, None, None, None)?);
    Ok(id)
}

#[tokio::test]
async fn the_approval_view_lists_only_held_jobs_with_their_held_block() -> Result<()> {
    let app = App::new()?;
    let held = held_job(&app, 1)?;
    // A job in review must not show up in the approval view.
    let other = app
        .repo
        .enqueue(
            &omni_core::models::NewJob::new("https://example.gr/r1", "2_NIKOLAOU_REVIEW", "NIKOLAOU"),
            omni_core::repository::DEFAULT_DEDUP_WINDOW_HOURS,
        )?
        .job_id();
    app.repo.lease_job("test-worker", 180)?.expect("pending job leases");
    app.repo.finish(other, "test-worker", JobStatus::RequiresReview, Some("E_TEST"), Some("why"), None)?;

    let (status, page) = app.send("GET", "/api/jobs?view=approval", &app.mcr_token, None).await?;
    assert_eq!(status, StatusCode::OK, "{page}");
    assert_eq!(page["total"], 1, "{page}");
    assert_eq!(page["jobs"][0]["id"], held, "{page}");
    assert_eq!(page["jobs"][0]["held"]["sha256"], HELD_SHA, "{page}");
    assert_eq!(page["counts"]["approval"], 1, "{page}");
    assert_eq!(page["counts"]["review"], 1, "{page}");

    // The review list does not contain the held job.
    let (_, review) = app.send("GET", "/api/jobs?view=review", &app.mcr_token, None).await?;
    assert_eq!(review["total"], 1, "{review}");
    assert_eq!(review["jobs"][0]["id"], other, "{review}");
    Ok(())
}

#[tokio::test]
async fn the_desk_sees_the_held_file_and_approves_exactly_that_sha() -> Result<()> {
    let app = App::new()?;
    let id = held_job(&app, 1)?;

    let (status, json) = app.send("GET", &format!("/api/jobs/{id}"), &app.mcr_token, None).await?;
    assert_eq!(status, StatusCode::OK, "{json}");
    let held = &json["job"]["held"];
    assert_eq!(held["sha256"], HELD_SHA, "{json}");
    assert_eq!(held["bytes"], 3);
    assert!(held["expires_at"].is_string() && held["created_at"].is_string(), "{held}");

    // The wrong file, and a malformed hash, change nothing.
    let (status, json) = app
        .send("POST", &format!("/api/jobs/{id}/approve"), &app.mcr_token, Some(json!({ "sha256": "0".repeat(64) })))
        .await?;
    assert_eq!(status, StatusCode::CONFLICT, "{json}");
    assert_eq!(json["error"]["code"], "NOT_HELD");
    let (status, _) = app
        .send("POST", &format!("/api/jobs/{id}/approve"), &app.mcr_token, Some(json!({ "sha256": "xyz" })))
        .await?;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(app.repo.get_job(id)?.unwrap().status, JobStatus::AwaitingApproval);

    let (status, json) = app
        .send("POST", &format!("/api/jobs/{id}/approve"), &app.mcr_token, Some(json!({ "sha256": HELD_SHA.to_uppercase() })))
        .await?;
    assert_eq!(status, StatusCode::OK, "{json}");
    assert_eq!(app.repo.get_job(id)?.unwrap().status, JobStatus::Pending);
    assert!(app.repo.approved_held(id)?.is_some());

    // Once decided, the job JSON carries no held block and a second approval is a 409.
    let (_, json) = app.send("GET", &format!("/api/jobs/{id}"), &app.mcr_token, None).await?;
    assert!(json["job"]["held"].is_null(), "{json}");
    let (status, json) = app
        .send("POST", &format!("/api/jobs/{id}/approve"), &app.mcr_token, Some(json!({ "sha256": HELD_SHA })))
        .await?;
    assert_eq!((status, json["error"]["code"].as_str()), (StatusCode::CONFLICT, Some("NOT_HELD")), "{json}");
    Ok(())
}

#[tokio::test]
async fn rejecting_sends_the_job_to_review_and_deletes_the_held_file() -> Result<()> {
    let app = App::new()?;
    let id = held_job(&app, 1)?;
    let held_dir = omni_core::held::held_dir(&app._dir.path().join("temp"), id);
    assert!(held_dir.exists());

    // An unknown reason and an over-long note are refused before anything changes.
    let (status, _) = app
        .send("POST", &format!("/api/jobs/{id}/reject"), &app.mcr_token, Some(json!({ "reason": "because" })))
        .await?;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let (status, _) = app
        .send(
            "POST",
            &format!("/api/jobs/{id}/reject"),
            &app.mcr_token,
            Some(json!({ "reason": "other", "note": "x".repeat(301) })),
        )
        .await?;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(app.repo.get_job(id)?.unwrap().status, JobStatus::AwaitingApproval);
    assert!(held_dir.exists());

    let (status, json) = app
        .send(
            "POST",
            &format!("/api/jobs/{id}/reject"),
            &app.mcr_token,
            Some(json!({ "reason": "wrong_video", "note": "άλλο θέμα" })),
        )
        .await?;
    assert_eq!(status, StatusCode::OK, "{json}");
    let job = app.repo.get_job(id)?.unwrap();
    assert_eq!(job.status, JobStatus::RequiresReview);
    assert_eq!(job.error_code.as_deref(), Some("REJECTED_BY_MCR"));
    assert!(job.error_message.as_deref().unwrap().contains("άλλο θέμα"));
    assert!(!held_dir.exists(), "the held directory must be removed");
    assert_eq!(app.repo.get_held(id)?.unwrap().reason.as_deref(), Some("wrong_video"));

    // A job that is not held: 409 NOT_HELD, nothing touched.
    let (status, json) = app
        .send("POST", &format!("/api/jobs/{id}/reject"), &app.mcr_token, Some(json!({ "reason": "other" })))
        .await?;
    assert_eq!((status, json["error"]["code"].as_str()), (StatusCode::CONFLICT, Some("NOT_HELD")), "{json}");
    Ok(())
}

// ---- preview of a held video (P10.6) ----

impl App {
    /// A GET with optional extra headers; the status, headers and raw body.
    async fn get_raw(&self, uri: &str, token: &str, headers: &[(&str, &str)]) -> Result<(StatusCode, axum::http::HeaderMap, Vec<u8>)> {
        let mut builder = Request::builder()
            .method("GET")
            .uri(uri)
            .header("cookie", format!("omni_session={token}"))
            .header("host", "mcr.local");
        for (k, v) in headers {
            builder = builder.header(*k, *v);
        }
        let res = self
            .router
            .clone()
            .layer(MockConnectInfo(PEER.parse::<SocketAddr>().unwrap()))
            .oneshot(builder.body(Body::empty())?)
            .await?;
        let (status, headers) = (res.status(), res.headers().clone());
        let bytes = res.into_body().collect().await?.to_bytes().to_vec();
        Ok((status, headers, bytes))
    }
}

/// A held job whose directory also holds a 1000-byte "preview.mp4" and a contact sheet.
fn held_job_with_preview(app: &App) -> Result<(i64, std::path::PathBuf)> {
    let id = held_job(app, 1)?;
    let dir = omni_core::held::held_dir(&app._dir.path().join("temp"), id);
    let data: Vec<u8> = (0..1000u32).map(|i| (i % 251) as u8).collect();
    std::fs::write(dir.join("_preview.mp4"), &data)?;
    std::fs::write(dir.join("_contact.jpg"), b"jpegbytes")?;
    Ok((id, dir))
}

#[tokio::test]
async fn the_desk_seeks_in_the_preview_with_a_range_request() -> Result<()> {
    let app = App::new()?;
    let (id, _dir) = held_job_with_preview(&app)?;

    let (status, headers, body) = app.get_raw(&format!("/api/jobs/{id}/preview/video"), &app.mcr_token, &[("range", "bytes=0-99")]).await?;
    assert_eq!(status, StatusCode::PARTIAL_CONTENT);
    assert_eq!(headers["content-range"], "bytes 0-99/1000");
    assert_eq!(body.len(), 100);
    assert_eq!(headers["content-type"], "video/mp4");
    assert_eq!(headers["cache-control"], "no-store");

    let (status, headers, body) = app.get_raw(&format!("/api/jobs/{id}/preview/video"), &app.mcr_token, &[("range", "bytes=900-")]).await?;
    assert_eq!((status, body.len()), (StatusCode::PARTIAL_CONTENT, 100));
    assert_eq!(headers["content-range"], "bytes 900-999/1000");

    let (status, _, body) = app.get_raw(&format!("/api/jobs/{id}/preview/video"), &app.mcr_token, &[]).await?;
    assert_eq!((status, body.len()), (StatusCode::OK, 1000));

    let (status, headers, body) = app.get_raw(&format!("/api/jobs/{id}/preview/contact"), &app.mcr_token, &[]).await?;
    assert_eq!((status, body.as_slice()), (StatusCode::OK, b"jpegbytes".as_slice()));
    assert_eq!(headers["content-type"], "image/jpeg");

    // No article picture yet: 404, not an empty 200.
    let (status, _, _) = app.get_raw(&format!("/api/jobs/{id}/preview/article"), &app.mcr_token, &[]).await?;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // The job JSON says what is there.
    let (_, json) = app.send("GET", &format!("/api/jobs/{id}"), &app.mcr_token, None).await?;
    assert_eq!(
        json["job"]["held"]["preview"],
        json!({ "video": true, "audio_only": false, "contact": true, "article": false, "frame": false }),
        "{json}"
    );
    Ok(())
}

#[tokio::test]
async fn an_audio_only_preview_is_served_as_audio() -> Result<()> {
    let app = App::new()?;
    let (id, dir) = held_job_with_preview(&app)?;
    std::fs::remove_file(dir.join("_preview.mp4"))?;
    std::fs::write(dir.join("_preview.m4a"), b"audio")?;
    let (status, headers, _) = app.get_raw(&format!("/api/jobs/{id}/preview/video"), &app.mcr_token, &[]).await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(headers["content-type"], "audio/mp4");
    let (_, json) = app.send("GET", &format!("/api/jobs/{id}"), &app.mcr_token, None).await?;
    assert_eq!(json["job"]["held"]["preview"]["audio_only"], true, "{json}");
    assert_eq!(json["job"]["held"]["preview"]["video"], false, "{json}");
    Ok(())
}

#[tokio::test]
async fn there_is_no_preview_without_a_live_held_row_and_the_request_picks_no_file() -> Result<()> {
    let app = App::new()?;
    // A job with no held row at all, though a file sits where one would be.
    let id = app
        .repo
        .enqueue(
            &omni_core::models::NewJob::new("https://example.gr/p9", "9_NIKOLAOU_NOROW", "NIKOLAOU"),
            omni_core::repository::DEFAULT_DEDUP_WINDOW_HOURS,
        )?
        .job_id();
    let dir = omni_core::held::held_dir(&app._dir.path().join("temp"), id);
    std::fs::create_dir_all(&dir)?;
    std::fs::write(dir.join("_preview.mp4"), b"x")?;
    let (status, _, _) = app.get_raw(&format!("/api/jobs/{id}/preview/video"), &app.mcr_token, &[]).await?;
    assert_eq!(status, StatusCode::NOT_FOUND);

    let app = App::new()?;
    // A delivered video no longer has a preview, even if its files linger.
    let (held_id, held_dir) = held_job_with_preview(&app)?;
    let sha = app.repo.waiting_held(held_id)?.unwrap().sha256;
    assert!(app.repo.approve_held(held_id, &sha, "desk")?);
    let (status, _, _) = app.get_raw(&format!("/api/jobs/{held_id}/preview/video"), &app.mcr_token, &[]).await?;
    assert_eq!(status, StatusCode::OK, "an approved video still waits for delivery");
    let job = app.repo.lease_job("w2", 180)?.expect("approved job is leased");
    assert_eq!(job.id, held_id);
    assert!(app.repo.record_held_delivery(held_id, "w2", "C:/watch/x.mxf", 2.0)?);
    assert!(app.repo.finish_held_delivery(held_id, "w2")?);
    assert_eq!(app.repo.get_held(held_id)?.unwrap().decision.as_deref(), Some("delivered"));
    assert!(held_dir.join("_preview.mp4").is_file());
    let (status, _, _) = app.get_raw(&format!("/api/jobs/{held_id}/preview/video"), &app.mcr_token, &[]).await?;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // Only the three fixed names are routes: nothing in the request names a file.
    {
        let app2 = App::new()?;
        let r = held_job_with_preview(&app2)?;
        for uri in [
            format!("/api/jobs/{}/preview/..%2F{}.mxf", r.0, "1_NIKOLAOU_HELD"),
            format!("/api/jobs/{}/preview/_preview.mp4", r.0),
            format!("/api/jobs/{}/preview/../preview/video/x", r.0),
            format!("/api/jobs/{}/preview/clip.mxf", r.0),
        ] {
            let (status, _, body) = app2.get_raw(&uri, &app2.mcr_token, &[]).await?;
            assert!(
                status == StatusCode::NOT_FOUND || status == StatusCode::BAD_REQUEST,
                "{uri} -> {status}"
            );
            assert!(body != b"abc", "{uri} served the held MXF");
        }
    }
    Ok(())
}

#[tokio::test]
async fn a_held_row_outside_the_jobs_held_directory_serves_no_preview() -> Result<()> {
    let app = App::new()?;
    let id = app
        .repo
        .enqueue(
            &omni_core::models::NewJob::new("https://example.gr/e1", "1_NIKOLAOU_ELSEWHERE", "NIKOLAOU"),
            omni_core::repository::DEFAULT_DEDUP_WINDOW_HOURS,
        )?
        .job_id();
    app.repo.lease_job("test-worker", 180)?.expect("pending job leases");
    let elsewhere = app._dir.path().join("elsewhere");
    std::fs::create_dir_all(&elsewhere)?;
    std::fs::write(elsewhere.join("clip.mxf"), b"abc")?;
    std::fs::write(elsewhere.join("_preview.mp4"), b"secret")?;
    assert!(app.repo.hold_output(
        id,
        "test-worker",
        &elsewhere.join("clip.mxf").to_string_lossy(),
        3,
        HELD_SHA,
        Some(2.0),
        chrono::Utc::now() + chrono::Duration::hours(24),
    )?);
    let (status, _, body) = app.get_raw(&format!("/api/jobs/{id}/preview/video"), &app.mcr_token, &[]).await?;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_ne!(body, b"secret");
    Ok(())
}

// ---- the approval card's evidence (P10.11b) ----

#[tokio::test]
async fn the_closest_frame_is_served_to_mcr_only_when_it_exists() -> Result<()> {
    let app = App::new()?;
    let (id, dir) = held_job_with_preview(&app)?;
    let uri = format!("/api/jobs/{id}/preview/frame");

    let (status, _, _) = app.get_raw(&uri, &app.mcr_token, &[]).await?;
    assert_eq!(status, StatusCode::NOT_FOUND, "no frame yet: 404, not an empty 200");
    let (_, json) = app.send("GET", &format!("/api/jobs/{id}"), &app.mcr_token, None).await?;
    assert_eq!(json["job"]["held"]["preview"]["frame"], false, "{json}");

    std::fs::write(dir.join("_frame.jpg"), b"framebytes")?;
    let (status, headers, body) = app.get_raw(&uri, &app.mcr_token, &[]).await?;
    assert_eq!((status, body.as_slice()), (StatusCode::OK, b"framebytes".as_slice()));
    assert_eq!(headers["content-type"], "image/jpeg");
    assert_eq!(headers["cache-control"], "no-store");
    let (_, json) = app.send("GET", &format!("/api/jobs/{id}"), &app.mcr_token, None).await?;
    assert_eq!(json["job"]["held"]["preview"]["frame"], true, "{json}");

    // Who may ask is the MATRIX row of the route.
    Ok(())
}

/// A held job whose repair attempt is on record: found by an admin recipe that
/// MCR approved twice, the held candidate the second one, a picture compared.
fn held_repaired_job(app: &App) -> Result<i64> {
    use omni_core::recipe_score::{Event, NewRecipe, Origin, ScopeKind};
    let id = app
        .repo
        .enqueue(
            &omni_core::models::NewJob::new("https://news.example.gr/story/1", "1_NIKOLAOU_REPAIR", "NIKOLAOU"),
            omni_core::repository::DEFAULT_DEDUP_WINDOW_HOURS,
        )?
        .job_id();
    app.repo.lease_job("test-worker", 180)?.expect("pending job leases");
    let now = chrono::Utc::now();
    let recipe = NewRecipe {
        scope_kind: ScopeKind::Site,
        scope_key: "example.gr".into(),
        family: None,
        recipe_json: "{}".into(),
        hash: "h-admin-1".into(),
        steps_hash: "s-admin-1".into(),
        dsl_version: 1,
        origin: Origin::Admin,
    };
    let rid = match app.repo.insert_recipe(&recipe, now)? {
        omni_core::recipe_score::InsertOutcome::Inserted(id) => id,
        other => panic!("{other:?}"),
    };
    app.repo.recipe_event(rid, "example.gr", Event::Approval, now)?;
    app.repo.recipe_event(rid, "example.gr", Event::Approval, now)?;
    // Approvals on another domain must not count.
    app.repo.recipe_event(rid, "other.example", Event::Approval, now)?;

    let attempt = app.repo.start_attempt(id, "hold", now)?;
    let list = json!([
        {"url": "https://cdn.news.example.gr/first.mp4", "duration_secs": 30.0, "checks": [{"name": "probe", "ok": false, "detail": "x"}]},
        {"url": "https://cdn.news.example.gr/second.mp4", "duration_secs": 118.0, "checks": [
            {"name": "egress", "ok": true, "detail": "Δημόσιος κόμβος"},
            {"name": "length", "ok": true, "detail": "Ταιριάζει με τα 120 δλ της σελίδας"}
        ]}
    ]);
    let end = omni_core::repository::AttemptEnd {
        rung: Some("recipes".into()),
        outcome: Some("held".into()),
        recipe_id: Some(rid),
        recipe_hash: Some("h-admin-1".into()),
        domain: Some("example.gr".into()),
        candidates_json: Some(list.to_string()),
        held_url: Some("https://cdn.news.example.gr/second.mp4?sig=abc".into()),
        next_index: 1,
        expected_secs: Some(120.0),
        ..Default::default()
    };
    app.repo.finish_attempt(attempt, &end, now)?;
    assert!(app.repo.record_card_evidence(attempt, id, "test-worker", Some(4), Some(7.0), Some("img.news.example.gr"))?);

    let dir = omni_core::held::held_dir(&app._dir.path().join("temp"), id);
    std::fs::create_dir_all(&dir)?;
    std::fs::write(dir.join("clip.mxf"), b"abc")?;
    assert!(app.repo.hold_output(id, "test-worker", &dir.join("clip.mxf").to_string_lossy(), 3, HELD_SHA, Some(118.0), now + chrono::Duration::hours(24))?);
    assert!(app.repo.finish(id, "test-worker", JobStatus::AwaitingApproval, None, None, None)?);
    Ok(id)
}

#[tokio::test]
async fn the_approval_view_carries_the_repair_card_of_the_held_candidate() -> Result<()> {
    let app = App::new()?;
    let id = held_repaired_job(&app)?;
    let (status, page) = app.send("GET", "/api/jobs?view=approval", &app.mcr_token, None).await?;
    assert_eq!(status, StatusCode::OK, "{page}");
    let r = &page["jobs"][0]["repair"];
    assert_eq!(page["jobs"][0]["id"], id);
    assert_eq!(r["found"], "recipe", "{page}");
    assert_eq!(r["recipe_approvals"], 2, "only this domain's approvals count: {page}");
    assert_eq!(r["source_host"], "cdn.news.example.gr");
    assert_eq!((r["duration_secs"].as_f64(), r["expected_secs"].as_f64()), (Some(118.0), Some(120.0)));
    let names: Vec<&str> = r["checks"].as_array().unwrap().iter().map(|c| c["name"].as_str().unwrap()).collect();
    assert_eq!(names, ["egress", "length"], "the held candidate's checks, not the first one's");
    assert_eq!(r["short_clip"], false);
    assert_eq!(r["image"], json!({ "distance": 4, "frame_secs": 7.0, "match": true }), "{page}");
    assert!(!r.to_string().contains("sig=abc") && !r.to_string().contains("second.mp4"), "hosts only: {r}");
    // The single-job view the mail panel uses says the same.
    let (_, one) = app.send("GET", &format!("/api/jobs/{id}"), &app.mcr_token, None).await?;
    assert_eq!(one["job"]["repair"], *r);
    Ok(())
}

#[tokio::test]
async fn a_held_job_without_a_repair_attempt_has_a_null_repair() -> Result<()> {
    let app = App::new()?;
    held_job(&app, 1)?;
    let (_, page) = app.send("GET", "/api/jobs?view=approval", &app.mcr_token, None).await?;
    assert_eq!(page["total"], 1, "{page}");
    assert!(page["jobs"][0]["repair"].is_null(), "{page}");
    assert!(page["jobs"][0]["held"].is_object());
    Ok(())
}

// ---- «Επόμενη επιλογή» (P10.13) ----

/// A held job (see `held_job`) whose repair attempt verified `urls` and held `urls[index]`.
fn held_with_candidates(app: &App, n: u32, urls: &[&str], index: usize) -> Result<i64> {
    let id = held_job(app, n)?;
    let now = chrono::Utc::now();
    let attempt = app.repo.start_attempt(id, "hold", now)?;
    let list: Vec<serde_json::Value> =
        urls.iter().map(|u| json!({"url": u, "origin": "recipe:abcd1234", "duration_secs": 60.0, "checks": []})).collect();
    let end = omni_core::repository::AttemptEnd {
        rung: Some("recipes".into()),
        outcome: Some("held".into()),
        domain: Some("example.gr".into()),
        candidates_json: Some(serde_json::Value::Array(list).to_string()),
        held_url: Some(urls[index].to_string()),
        next_index: index as i64,
        ..Default::default()
    };
    app.repo.finish_attempt(attempt, &end, now)?;
    Ok(id)
}

const NEXT_URLS: [&str; 3] = [
    "https://cdn.news.example.gr/a.mp4",
    "https://cdn.news.example.gr/b.mp4",
    "https://cdn.news.example.gr/c.mp4",
];

#[tokio::test]
async fn the_repair_card_says_how_many_next_choices_are_left() -> Result<()> {
    let app = App::new()?;
    held_with_candidates(&app, 1, &NEXT_URLS, 0)?;
    let (_, page) = app.send("GET", "/api/jobs?view=approval", &app.mcr_token, None).await?;
    assert_eq!(page["jobs"][0]["repair"]["next_left"], 2, "{page}");
    let last = held_with_candidates(&app, 2, &NEXT_URLS, 2)?;
    let (_, one) = app.send("GET", &format!("/api/jobs/{last}"), &app.mcr_token, None).await?;
    assert_eq!(one["job"]["repair"]["next_left"], 0, "the last candidate has nothing after it: {one}");
    Ok(())
}

#[tokio::test]
async fn the_next_choice_needs_the_held_file_and_a_verified_candidate_after_it() -> Result<()> {
    let app = App::new()?;
    let id = held_with_candidates(&app, 1, &NEXT_URLS, 0)?;
    let last = held_with_candidates(&app, 2, &NEXT_URLS, 2)?;
    let held_dir = omni_core::held::held_dir(&app._dir.path().join("temp"), id);
    let post = |sha: String| {
        let uri = format!("/api/jobs/{id}/next");
        let token = app.mcr_token.clone();
        let app = &app;
        async move { app.send("POST", &uri, &token, Some(json!({ "sha256": sha }))).await }
    };

    // A malformed or other file's SHA: nothing changes.
    let (status, _) = post("xyz".into()).await?;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let (status, json) = post("0".repeat(64)).await?;
    assert_eq!((status, json["error"]["code"].as_str()), (StatusCode::CONFLICT, Some("NO_NEXT")), "{json}");
    assert_eq!(app.repo.get_job(id)?.unwrap().status, JobStatus::AwaitingApproval);
    assert!(held_dir.exists());

    let (status, json) = post(HELD_SHA.to_uppercase()).await?;
    assert_eq!(status, StatusCode::OK, "{json}");
    assert_eq!(json["index"], 1);
    assert_eq!(app.repo.get_job(id)?.unwrap().status, JobStatus::Pending);
    assert!(!held_dir.exists(), "the rejected file goes now");
    let attempt = app.repo.latest_attempt(id)?.unwrap();
    assert_eq!((attempt.rung.as_deref(), attempt.outcome.as_deref(), attempt.next_index), (Some("next"), None, 1));
    // The job is not held any more: a second press is a 409.
    let (status, _) = post(HELD_SHA.to_string()).await?;
    assert_eq!(status, StatusCode::CONFLICT);

    // Nothing left after the last candidate: 409, the video stays held.
    let (status, json) = app
        .send("POST", &format!("/api/jobs/{last}/next"), &app.mcr_token, Some(json!({ "sha256": HELD_SHA })))
        .await?;
    assert_eq!((status, json["error"]["code"].as_str()), (StatusCode::CONFLICT, Some("NO_NEXT")), "{json}");
    assert_eq!(app.repo.get_job(last)?.unwrap().status, JobStatus::AwaitingApproval);
    assert!(app.repo.waiting_held(last)?.is_some());
    Ok(())
}

#[tokio::test]
async fn the_next_choice_is_only_for_hold_mode() -> Result<()> {
    for mode in [omni_core::config::RepairMode::Off, omni_core::config::RepairMode::Shadow] {
        let app = App::with_repair_mode(mode)?;
        let id = held_with_candidates(&app, 1, &NEXT_URLS, 0)?;
        let (_, page) = app.send("GET", "/api/jobs?view=approval", &app.mcr_token, None).await?;
        assert_eq!(page["jobs"][0]["repair"]["next_left"], 0, "{mode:?}: the button is hidden: {page}");
        let (status, json) = app
            .send("POST", &format!("/api/jobs/{id}/next"), &app.mcr_token, Some(json!({ "sha256": HELD_SHA })))
            .await?;
        assert_eq!((status, json["error"]["code"].as_str()), (StatusCode::CONFLICT, Some("REPAIR_OFF")), "{mode:?}: {json}");
        assert!(json["error"]["message"].as_str().unwrap().contains("απενεργοποιημένη"));
        assert_eq!(app.repo.get_job(id)?.unwrap().status, JobStatus::AwaitingApproval, "{mode:?}: nothing changed");
        assert!(app.repo.waiting_held(id)?.is_some());
    }
    Ok(())
}

#[tokio::test]
async fn the_mcr_form_keeps_the_journalist_identity_and_the_slug_matches_the_stored_fields() -> Result<()> {
    let app = App::new()?;
    let (status, json) = app
        .send(
            "POST",
            "/api/jobs",
            &app.mcr_token,
            Some(json!({
                "url": "https://example.test/slug/1",
                "keyword": "fire-in-the-hills",
                "journalist": "Papa-Daki",
                "index_str": "2-B"
            })),
        )
        .await?;
    assert_eq!(status, StatusCode::OK);
    let job = app.repo.get_job(json["job_id"].as_i64().unwrap())?.unwrap();
    // The identity is what the roster knows, as at base.
    assert_eq!(job.journalist, "PAPA-DAKI");
    // The stored fields keep the form's reading; the file name follows the slug rule (P12.11).
    assert_eq!((job.index_str.as_str(), job.keyword.as_str()), ("2-B", "FIRE-IN-THE-HILLS"));
    // The invariant the article code (`house_slug`) relies on.
    assert_eq!(job.slug, omni_core::slug::compose(&job.index_str, &job.journalist, &job.keyword));
    assert_eq!(job.slug, "02_B_PAPA_DAKI_FIRE_IN_THE_HILLS");
    Ok(())
}

/// P12.11b: a typed story number is at most `MAX_TYPED_INDEX` characters, so the A/B/C of a
/// story's further videos always survive in the file name. Longer is refused with a Greek
/// message and nothing is queued; the forms do not let it be typed.
#[tokio::test]
async fn a_story_number_longer_than_a_file_name_keeps_is_refused() -> Result<()> {
    use omni_core::slug::MAX_TYPED_INDEX;
    let app = App::new()?;
    let longest = "9".repeat(MAX_TYPED_INDEX);
    let (status, ok) = app
        .send("POST", "/api/jobs", &app.mcr_token, Some(json!({ "url": "https://example.test/idx/1", "keyword": "kw", "index_str": longest })))
        .await?;
    assert_eq!(status, StatusCode::OK, "{ok}");
    let (status, refused) = app
        .send("POST", "/api/jobs", &app.mcr_token, Some(json!({ "url": "https://example.test/idx/2", "keyword": "kw", "index_str": format!("{longest}9") })))
        .await?;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(refused.to_string().contains("έως 9 χαρακτήρες"), "{refused}");
    assert!(!app.repo.get_all_jobs()?.iter().any(|j| j.url == "https://example.test/idx/2"), "a refused link was queued");

    for page in ["mcr.html", "user.html"] {
        let html = omni_web::assets::WebAssets::get(page).expect("page shipped");
        let html = String::from_utf8_lossy(&html.data).to_string();
        assert!(html.contains(&format!("required maxlength=\"{MAX_TYPED_INDEX}\"")), "{page}: the story number has no limit");
    }
    Ok(())
}

/// P12.11: the forms' live preview promises exactly the name the job then gets, Greek and
/// signs included; for a rename it reads the keyword as the rename stores it.
#[tokio::test]
async fn the_file_name_preview_is_the_name_the_job_gets() -> Result<()> {
    let app = App::new()?;
    // Percent-encode every byte but letters and digits (Greek included).
    let q = |s: &str| s.bytes().map(|b| if b.is_ascii_alphanumeric() { (b as char).to_string() } else { format!("%{b:02X}") }).collect::<String>();
    for (n, (index, journalist, keyword)) in [
        ("2-B", "Papa-Daki", "fire in the hills"),
        ("1", "Παπαδάκη", "Σεισμός Ηράκλειο"),
        ("", "", ""),
        ("3", "MCR", &*"K".repeat(90)),
    ]
    .into_iter()
    .enumerate()
    {
        let (status, preview) = app
            .send(
                "GET",
                &format!("/api/slug-preview?index={}&journalist={}&keyword={}", q(index), q(journalist), q(keyword)),
                &app.mcr_token,
                None,
            )
            .await?;
        assert_eq!(status, StatusCode::OK);
        let (status, created) = app
            .send(
                "POST",
                "/api/jobs",
                &app.mcr_token,
                Some(json!({ "url": format!("https://example.test/preview/{n}"), "keyword": keyword, "journalist": journalist, "index_str": index })),
            )
            .await?;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(preview["slug"], created["slug"], "{index}/{journalist}/{keyword}");
        assert!(preview["slug"].as_str().unwrap().len() <= omni_core::slug::MAX_LEN);
    }
    let (_, r) = app.send("GET", "/api/slug-preview?index=1&journalist=MCR&keyword=fire%20in&for=rename", &app.mcr_token, None).await?;
    assert_eq!(r["slug"], "01_MCR_FIREIN", "a rename's keyword keeps letters and digits only");
    let (_, r) = app.send("GET", "/api/slug-preview?index=1&journalist=MCR&keyword=x&for=rename", &app.mcr_token, None).await?;
    assert!(r["slug"].is_null(), "a rename of one letter promises a name");
    Ok(())
}

// ---- «Λάθος βίντεο» on a video delivered without approval (P10.16a) ----

/// A COMPLETED job whose latest repair attempt delivered without approval from a recipe
/// with 5 approvals on `news.example`, and the file it left in a stand-in watchfolder.
fn auto_delivered_job(app: &App, outcome: &str) -> Result<(i64, i64, String, std::path::PathBuf)> {
    use omni_core::recipe_score::{Event, InsertOutcome, NewRecipe, Origin, ScopeKind};
    let recipe = NewRecipe {
        scope_kind: ScopeKind::Site,
        scope_key: "news.example".into(),
        family: None,
        recipe_json: "{}".into(),
        hash: format!("hash-{outcome}"),
        steps_hash: format!("steps-{outcome}"),
        dsl_version: 1,
        origin: Origin::Admin,
    };
    let InsertOutcome::Inserted(rid) = app.repo.insert_recipe(&recipe, chrono::Utc::now())? else { panic!("recipe not stored") };
    for _ in 0..5 {
        app.repo.recipe_event(rid, "news.example", Event::Approval, chrono::Utc::now())?;
    }
    let id = app
        .repo
        .enqueue(
            &omni_core::models::NewJob::new("https://news.example/story-1", "1_NIKOLAOU_AUTO", "NIKOLAOU"),
            omni_core::repository::DEFAULT_DEDUP_WINDOW_HOURS,
        )?
        .job_id();
    app.repo.lease_job("test-worker", 180)?.expect("pending job leases");
    let at = app.repo.start_attempt(id, "hold", chrono::Utc::now())?;
    app.repo.finish_attempt(
        at,
        &omni_core::repository::AttemptEnd {
            rung: Some("recipes".into()),
            outcome: Some(outcome.into()),
            recipe_id: Some(rid),
            recipe_hash: Some(recipe.hash.clone()),
            domain: Some("news.example".into()),
            held_url: Some("https://cdn.news.example/v/a.mp4?token=abc".into()),
            ..Default::default()
        },
        chrono::Utc::now(),
    )?;
    let file = app._dir.path().join("watch").join("1_NIKOLAOU_AUTO.mxf");
    std::fs::create_dir_all(file.parent().unwrap())?;
    std::fs::write(&file, b"on air")?;
    assert!(app.repo.finish(id, "test-worker", JobStatus::Completed, None, None, Some(&file.to_string_lossy()))?);
    Ok((id, rid, recipe.hash, file))
}

#[tokio::test]
async fn wrong_video_revokes_the_trust_once_and_never_touches_the_delivered_file() -> Result<()> {
    let app = App::new()?;
    let (id, rid, hash, file) = auto_delivered_job(&app, "auto_delivered")?;

    // The card says so before MCR presses anything.
    let (_, json) = app.send("GET", &format!("/api/jobs/{id}"), &app.mcr_token, None).await?;
    let card = &json["job"]["repair"];
    assert_eq!((card["auto_delivered"].clone(), card["recipe_approvals"].clone(), card["wrong_video"].clone()), (json!(true), json!(5), json!(false)), "{json}");
    assert_eq!(card["source_host"], "cdn.news.example");
    assert!(app.repo.recipe_trusted_on(rid, &hash, "news.example", 5)?);

    let (status, json) = app.send("POST", &format!("/api/jobs/{id}/wrong-video"), &app.mcr_token, None).await?;
    assert_eq!((status, json["already"].clone()), (StatusCode::OK, json!(false)), "{json}");
    assert!(!app.repo.recipe_trusted_on(rid, &hash, "news.example", 5)?, "trust is gone at once");
    assert_eq!(std::fs::read(&file)?, b"on air", "the delivered file is untouched");
    let job = app.repo.get_job(id)?.unwrap();
    assert_eq!(job.status, JobStatus::Completed);
    assert_eq!(job.file_path.as_deref(), Some(file.to_string_lossy().as_ref()));
    assert!(app.repo.get_recent_audit_logs(5)?.iter().any(|a| a.message.contains(&format!("Job #{id}")) && a.message.contains("wrong video")));
    assert!(app.repo.get_job_events(id, 50)?.iter().any(|e| e.message.contains("φάκελο παράδοσης")));

    // Pressed again, nothing more happens; the card now says it was pressed.
    let events_before = app.repo.get_job_events(id, 50)?.len();
    let (status, json) = app.send("POST", &format!("/api/jobs/{id}/wrong-video"), &app.admin_token, None).await?;
    assert_eq!((status, json["already"].clone()), (StatusCode::OK, json!(true)), "{json}");
    assert_eq!(app.repo.get_job_events(id, 50)?.len(), events_before);
    let (_, json) = app.send("GET", &format!("/api/jobs/{id}"), &app.mcr_token, None).await?;
    assert_eq!(json["job"]["repair"]["wrong_video"], true, "{json}");
    Ok(())
}

#[tokio::test]
async fn wrong_video_on_a_job_nobody_delivered_automatically_is_a_conflict() -> Result<()> {
    let app = App::new()?;
    let (id, rid, hash, file) = auto_delivered_job(&app, "held")?;
    let (status, json) = app.send("POST", &format!("/api/jobs/{id}/wrong-video"), &app.mcr_token, None).await?;
    assert_eq!((status, json["error"]["code"].as_str()), (StatusCode::CONFLICT, Some("NOT_AUTO_DELIVERED")), "{json}");
    let (_, json) = app.send("GET", &format!("/api/jobs/{id}"), &app.mcr_token, None).await?;
    assert!(json["job"]["repair"].is_null(), "no auto-delivery card: {json}");
    assert!(app.repo.recipe_trusted_on(rid, &hash, "news.example", 5)?, "nothing was learned");
    assert_eq!(std::fs::read(&file)?, b"on air");
    // A job that does not exist.
    let (status, _) = app.send("POST", "/api/jobs/9999/wrong-video", &app.mcr_token, None).await?;
    assert_eq!(status, StatusCode::CONFLICT);
    // A plain user is refused.
    let (status, _) = app.send("POST", &format!("/api/jobs/{id}/wrong-video"), &app.user_token, None).await?;
    assert_eq!(status, StatusCode::FORBIDDEN);
    Ok(())
}

#[tokio::test]
async fn a_completed_job_marked_auto_delivering_gets_the_card_and_wrong_video_works() -> Result<()> {
    // A crash after the delivery left the marker the ladder wrote before the pipeline ran (P10.16b).
    let app = App::new()?;
    let (id, rid, hash, file) = auto_delivered_job(&app, "auto_delivering")?;
    let (_, json) = app.send("GET", &format!("/api/jobs/{id}"), &app.mcr_token, None).await?;
    let card = &json["job"]["repair"];
    assert_eq!((card["auto_delivered"].clone(), card["wrong_video"].clone()), (json!(true), json!(false)), "{json}");
    let (status, json) = app.send("POST", &format!("/api/jobs/{id}/wrong-video"), &app.mcr_token, None).await?;
    assert_eq!((status, json["already"].clone()), (StatusCode::OK, json!(false)), "{json}");
    assert!(!app.repo.recipe_trusted_on(rid, &hash, "news.example", 5)?);
    assert_eq!(std::fs::read(&file)?, b"on air");
    Ok(())
}

/// P11.4 review round 1: a RATE_LIMITED job on a platform that ran out of
/// retries shows the exhausted text followed by the site's cookie advice (the
/// helper the worker's history line uses too); one still queued keeps the
/// code's own «Γίνεται αυτόματη επανάληψη».
#[tokio::test]
async fn a_rate_limit_that_ran_out_of_retries_on_a_platform_shows_the_cookie_advice() -> Result<()> {
    use omni_broadcast::errors::{exhausted_hint_el, login_hint_el, ErrorCode};
    let app = App::new()?;
    let new = |url: &str, slug: &str| {
        app.repo
            .enqueue(&omni_core::models::NewJob::new(url, slug, "NIKOLAOU"), omni_core::repository::DEFAULT_DEDUP_WINDOW_HOURS)
            .map(|e| e.job_id())
    };
    let id = new("https://x.com/someone/status/1", "1_NIKOLAOU_POST")?;
    for _ in 0..4 {
        assert_eq!(app.repo.lease_job("W", 180)?.unwrap().id, id);
        assert!(app.repo.requeue_after(id, "W", chrono::Duration::seconds(-1), "RATE_LIMITED", "limited")?);
    }
    assert_eq!(app.repo.lease_job("W", 180)?.unwrap().id, id);
    assert!(app.repo.finish(id, "W", JobStatus::RequiresReview, Some("RATE_LIMITED"), Some("limited"), None)?);
    let (status, json) = app.send("GET", &format!("/api/jobs/{id}"), &app.mcr_token, None).await?;
    assert_eq!(status, StatusCode::OK, "{json}");
    assert_eq!(json["job"]["hint"], json!(format!("{} {}", exhausted_hint_el(5), login_hint_el("x.com", false))));

    let waiting = new("https://x.com/someone/status/2", "2_NIKOLAOU_POST")?;
    assert_eq!(app.repo.lease_job("W", 180)?.unwrap().id, waiting);
    assert!(app.repo.requeue_after(waiting, "W", chrono::Duration::minutes(2), "RATE_LIMITED", "limited")?);
    let (_, json) = app.send("GET", &format!("/api/jobs/{waiting}"), &app.mcr_token, None).await?;
    assert_eq!(json["job"]["hint"], json!(ErrorCode::RateLimited.hint_el()));
    Ok(())
}

// ---- P11.3b: late videos on the desk, and «Τώρα» ----

fn sql(app: &App, query: &str, params: impl rusqlite::Params) {
    rusqlite::Connection::open(app._dir.path().join("omni.db")).unwrap().execute(query, params).unwrap();
}

/// A PENDING job `mins` old.
fn aged_job(app: &App, n: u32, mins: i64) -> Result<i64> {
    let new = omni_core::models::NewJob::new(format!("https://example.gr/late{n}"), format!("{n}_ANNA_LATE"), "ANNA");
    let id = app.repo.enqueue(&new, 24)?.job_id();
    let at = omni_core::timestamps::format(chrono::Utc::now() - chrono::Duration::minutes(mins));
    sql(app, "UPDATE queue SET created_at = ? WHERE id = ?", rusqlite::params![at, id]);
    Ok(id)
}

#[tokio::test]
async fn the_desk_says_what_a_late_or_waiting_video_waits_for() -> Result<()> {
    let app = App::new()?;
    let queued = aged_job(&app, 1, 12)?;
    let backoff = aged_job(&app, 2, 30)?;
    let parked = aged_job(&app, 3, 20)?;
    let running = aged_job(&app, 4, 15)?;
    let young = aged_job(&app, 5, 1)?;
    let done = aged_job(&app, 6, 60)?;

    // Lease order is by priority then age; take them by id instead of relying on it.
    sql(&app, "UPDATE queue SET status = 'RUNNING', lease_owner = 'W' WHERE id = ?", rusqlite::params![running]);
    let later = omni_core::timestamps::format(chrono::Utc::now() + chrono::Duration::minutes(5));
    sql(&app, "UPDATE queue SET not_before = ?, error_code = 'NETWORK' WHERE id = ?", rusqlite::params![later, backoff]);
    sql(&app, "UPDATE queue SET not_before = ?, delivery_wait = 1 WHERE id = ?", rusqlite::params![later, parked]);
    sql(&app, "UPDATE queue SET status = 'COMPLETED' WHERE id = ?", rusqlite::params![done]);

    let (status, page) = app.send("GET", "/api/jobs?view=live", &app.mcr_token, None).await?;
    assert_eq!(status, StatusCode::OK, "{page}");
    let find = |id: i64| page["jobs"].as_array().unwrap().iter().find(|j| j["id"] == id).unwrap().clone();
    let facts = |id: i64| {
        let j = find(id);
        (j["late"].clone(), j["wait_reason"].clone(), j["next_try_at"].is_null())
    };
    assert_eq!(facts(queued), (json!(true), json!("queue"), true));
    assert_eq!(facts(backoff), (json!(true), json!("retry"), false));
    assert_eq!(facts(parked), (json!(true), json!("delivery"), false), "the watchfolder wait wins over the back-off");
    assert_eq!(facts(running), (json!(true), json!("running"), true));
    assert_eq!(facts(young), (json!(false), json!("queue"), true));
    assert_eq!(facts(done), (json!(false), json!(null), true));
    assert!(find(backoff)["next_try_at"].as_str().unwrap().ends_with('Z'));
    Ok(())
}

/// P11.7: a stream still live that waits for its next check is late from the
/// first check, says `live` with the check's time, and is in the late list
/// and its count, though younger than the late limit.
#[tokio::test]
async fn a_live_stream_waiting_for_its_next_check_is_late_and_says_live() -> Result<()> {
    let app = App::new()?;
    let live = aged_job(&app, 1, 2)?;
    let young = aged_job(&app, 2, 2)?;
    let later = omni_core::timestamps::format(chrono::Utc::now() + chrono::Duration::minutes(10));
    sql(&app, "UPDATE queue SET not_before = ?, error_code = 'LIVE_STREAM' WHERE id = ?", rusqlite::params![later, live]);
    sql(&app, "UPDATE queue SET not_before = ?, error_code = 'NETWORK' WHERE id = ?", rusqlite::params![later, young]);

    let (status, page) = app.send("GET", "/api/jobs?view=live", &app.mcr_token, None).await?;
    assert_eq!(status, StatusCode::OK, "{page}");
    let find = |id: i64| page["jobs"].as_array().unwrap().iter().find(|j| j["id"] == id).unwrap().clone();
    assert_eq!((find(live)["late"].clone(), find(live)["wait_reason"].clone()), (json!(true), json!("live")), "{page}");
    assert_eq!(find(live)["next_try_at"].as_str(), Some(later.as_str()));
    assert_eq!((find(young)["late"].clone(), find(young)["wait_reason"].clone()), (json!(false), json!("retry")));

    let (status, page) = app.send("GET", "/api/jobs?view=late", &app.mcr_token, None).await?;
    assert_eq!(status, StatusCode::OK, "{page}");
    let ids: Vec<i64> = page["jobs"].as_array().unwrap().iter().map(|j| j["id"].as_i64().unwrap()).collect();
    assert_eq!(ids, vec![live], "{page}");
    assert_eq!(page["counts"]["late"], 1);
    assert_eq!(page["jobs"][0]["wait_reason"], "live");
    let (_, st) = app.send("GET", "/api/system/status", &app.mcr_token, None).await?;
    assert_eq!(st["queue"]["late"], 1, "{st}");
    Ok(())
}

#[tokio::test]
async fn the_late_view_lists_the_late_jobs_oldest_first_and_the_counts_say_how_many() -> Result<()> {
    let app = App::new()?;
    let newer = aged_job(&app, 1, 12)?;
    let older = aged_job(&app, 2, 50)?;
    let _young = aged_job(&app, 3, 2)?;
    let urgent = aged_job(&app, 4, 6)?;
    sql(&app, "UPDATE queue SET priority = ? WHERE id = ?", rusqlite::params![15, urgent]);

    let (status, page) = app.send("GET", "/api/jobs?view=late", &app.mcr_token, None).await?;
    assert_eq!(status, StatusCode::OK, "{page}");
    let ids: Vec<i64> = page["jobs"].as_array().unwrap().iter().map(|j| j["id"].as_i64().unwrap()).collect();
    assert_eq!(ids, vec![older, newer, urgent], "{page}");
    assert_eq!(page["counts"]["late"], 3);
    assert!(page["jobs"][0]["late"].as_bool().unwrap());

    // The status payload the desk polls carries the same number.
    let (status, st) = app.send("GET", "/api/system/status", &app.mcr_token, None).await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(st["queue"]["late"], 3, "{st}");

    // The limits are the live config's: a user is not allowed here at all.
    let (status, _) = app.send("GET", "/api/jobs?view=late", &app.user_token, None).await?;
    assert_ne!(status, StatusCode::OK);
    Ok(())
}

/// P17.31: a list that does not show the tab badges asks without them, and the
/// late strip may ask for fewer rows while `total` stays the whole late count.
#[tokio::test]
async fn counts_zero_leaves_the_counts_out() -> Result<()> {
    let app = App::new()?;
    for n in 0..12 {
        aged_job(&app, n, 30 + i64::from(n))?;
    }
    let (status, page) = app.send("GET", "/api/jobs?view=late&counts=0", &app.mcr_token, None).await?;
    assert_eq!(status, StatusCode::OK, "{page}");
    assert!(page.get("counts").is_none(), "{page}");
    assert_eq!(page["total"], 12);

    let (_, page) = app.send("GET", "/api/jobs?view=late", &app.mcr_token, None).await?;
    assert_eq!(page["counts"]["late"], 12, "the default still counts");

    let (_, page) = app.send("GET", "/api/jobs?view=late&per_page=10&counts=0", &app.mcr_token, None).await?;
    assert_eq!((page["jobs"].as_array().unwrap().len(), page["total"].clone()), (10, json!(12)), "{page}");
    let (_, page) = app.send("GET", "/api/jobs?view=late&per_page=1", &app.mcr_token, None).await?;
    assert_eq!(page["jobs"].as_array().unwrap().len(), 5, "at least the strip's five rows");
    Ok(())
}

#[tokio::test]
async fn run_now_ends_a_back_off_once_and_leaves_the_audit_trail() -> Result<()> {
    let app = App::new()?;
    let id = aged_job(&app, 1, 12)?;
    let later = omni_core::timestamps::format(chrono::Utc::now() + chrono::Duration::minutes(5));
    sql(&app, "UPDATE queue SET not_before = ? WHERE id = ?", rusqlite::params![later, id]);

    let (status, json) = app.send("POST", &format!("/api/jobs/{id}/now"), &app.mcr_token, None).await?;
    assert_eq!(status, StatusCode::OK, "{json}");
    assert!(app.repo.get_job(id)?.unwrap().not_before.is_none());
    assert!(app.repo.get_job_events(id, 50)?.iter().any(|e| e.message.starts_with("Run now requested by")));
    assert!(app.repo.get_recent_audit_logs(5)?.iter().any(|a| a.message.contains(&format!("Job #{id}")) && a.message.contains("run now")));

    // Pressed again: nothing to clear, so a conflict with the project's error shape.
    let events = app.repo.get_job_events(id, 50)?.len();
    let (status, json) = app.send("POST", &format!("/api/jobs/{id}/now"), &app.mcr_token, None).await?;
    assert_eq!(status, StatusCode::CONFLICT, "{json}");
    assert_eq!(json["error"]["code"], "NOT_WAITING_TO_RETRY", "{json}");
    assert_eq!(app.repo.get_job_events(id, 50)?.len(), events, "a refused click records nothing");

    // A video waiting for the watchfolder is not released by the click.
    let parked = aged_job(&app, 2, 12)?;
    sql(&app, "UPDATE queue SET not_before = ?, delivery_wait = 1 WHERE id = ?", rusqlite::params![later, parked]);
    let (status, _) = app.send("POST", &format!("/api/jobs/{parked}/now"), &app.mcr_token, None).await?;
    assert_eq!(status, StatusCode::CONFLICT);
    assert!(app.repo.get_job(parked)?.unwrap().not_before.is_some());
    Ok(())
}

#[tokio::test]
async fn the_late_limits_are_the_configured_ones() -> Result<()> {
    let app = App::with_config(|c| {
        c.retry.late_after_mins = 30;
        c.retry.late_after_urgent_mins = 20;
    })?;
    let young = aged_job(&app, 1, 12)?;
    let old = aged_job(&app, 2, 31)?;

    let (_, page) = app.send("GET", "/api/jobs?view=late", &app.mcr_token, None).await?;
    let ids: Vec<i64> = page["jobs"].as_array().unwrap().iter().map(|j| j["id"].as_i64().unwrap()).collect();
    assert_eq!(ids, vec![old], "{page}");
    assert_eq!(page["counts"]["late"], 1);

    let (_, live) = app.send("GET", "/api/jobs?view=live", &app.mcr_token, None).await?;
    let late_of = |id: i64| live["jobs"].as_array().unwrap().iter().find(|j| j["id"] == id).unwrap()["late"].clone();
    assert_eq!((late_of(young), late_of(old)), (json!(false), json!(true)), "{live}");

    let (_, st) = app.send("GET", "/api/system/status", &app.mcr_token, None).await?;
    assert_eq!(st["queue"]["late"], 1, "{st}");
    Ok(())
}

/// P12.4: the inline rename field's live preview names the file the rename then gives. Same
/// keyword (Greek transliterated, upper case, letters and digits), and nothing under two of them.
/// The preview is `/api/slug-preview?for=rename` (P17.50 removed `/api/keyword-preview`).
#[tokio::test]
async fn the_keyword_preview_is_the_keyword_the_rename_stores() -> Result<()> {
    let app = App::new()?;
    let (status, created) = app
        .send("POST", "/api/jobs", &app.mcr_token, Some(json!({ "url": "https://www.youtube.com/watch?v=preview1" })))
        .await?;
    assert_eq!(status, StatusCode::OK, "{created}");
    let id = created["job_id"].as_i64().unwrap();
    // Percent-encode every byte that is not a plain letter or digit.
    let encode = |s: &str| -> String {
        s.bytes()
            .map(|b| if b.is_ascii_alphanumeric() { (b as char).to_string() } else { format!("%{b:02X}") })
            .collect()
    };

    for (typed, want) in [("σεισμός σητεία", Some("SEISMOSSITEIA")), ("Fire-Heraklion 2", Some("FIREHERAKLION2")), ("ά!", None)] {
        let (status, preview) = app
            .send("GET", &format!("/api/slug-preview?for=rename&keyword={}", encode(typed)), &app.mcr_token, None)
            .await?;
        assert_eq!(status, StatusCode::OK, "{preview}");
        assert_eq!(preview["keyword"].as_str(), want, "preview of {typed:?}");
        let (status, renamed) = app
            .send("POST", &format!("/api/jobs/{id}/rename"), &app.mcr_token, Some(json!({ "keyword": typed })))
            .await?;
        match want {
            Some(k) => {
                assert_eq!(status, StatusCode::OK, "{renamed}");
                assert_eq!(renamed["keyword"], k, "the rename stored another keyword than the preview showed");
                assert!(renamed["slug"].as_str().unwrap().ends_with(&format!("_{k}")), "{renamed}");
            }
            None => assert_eq!(status, StatusCode::BAD_REQUEST, "{renamed}"),
        }
    }
    // A long paste is cut, never refused.
    let long = "a".repeat(5000);
    let (status, preview) = app.send("GET", &format!("/api/slug-preview?for=rename&keyword={long}"), &app.mcr_token, None).await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(preview["keyword"].as_str().map(str::len), Some(20));
    Ok(())
}

/// P17.33: the desk lists leave out the columns no page reads (the lease
/// holder, the compliance report, ...), keep what the cards read, and the job
/// drawer still has the whole row.
#[tokio::test]
async fn a_desk_row_carries_no_server_only_fields() -> Result<()> {
    const SERVER_ONLY: [&str; 9] = [
        "compliance_json",
        "stage_timings_json",
        "lease_owner",
        "lease_expires_at",
        "source_path",
        "ready_path",
        "ready_sha256",
        "url_normalized",
        "email_source",
    ];
    let app = App::new()?;
    // A running job of a mail, with offers and a hint.
    let running = seed_mail(&app, "<slim1@example.gr>", "1. ΣΕΙΣΜΟΣ\nhttps://www.youtube.com/watch?v=slim0000001", "https://www.youtube.com/watch?v=slim0000001")?;
    assert_eq!(app.repo.lease_job("host:1:0", 180)?.map(|j| j.id), Some(running));
    app.repo.set_candidates(running, Some(&json!([{ "url": "https://cdn.portal.example/v.m3u8", "index_str": "1B", "queued_job_id": null }]).to_string()))?;
    sql(
        &app,
        "UPDATE queue SET compliance_json = '{}', stage_timings_json = '{}', source_path = 'C:/src.mp4',
                          email_source = 'x@example.gr', error_code = 'NETWORK' WHERE id = ?",
        rusqlite::params![running],
    );
    // A delivered job, still on the live view.
    let done = app.repo.enqueue(&omni_core::models::NewJob::new("https://example.gr/slim/2", "2_ANNA_SLIM", "ANNA"), 24)?.job_id();
    assert_eq!(app.repo.lease_job("host:1:0", 180)?.map(|j| j.id), Some(done));
    assert!(app.repo.finish(done, "host:1:0", JobStatus::Completed, None, None, Some("W:/watch/2_ANNA_SLIM.mxf"))?);

    let has_none = |row: &Value| {
        for key in SERVER_ONLY {
            assert!(row.get(key).is_none(), "{key} is on a desk row: {row}");
        }
    };
    let (status, page) = app.send("GET", "/api/jobs?view=live", &app.mcr_token, None).await?;
    assert_eq!(status, StatusCode::OK, "{page}");
    let find = |id: i64| page["jobs"].as_array().unwrap().iter().find(|j| j["id"] == id).unwrap().clone();
    let row = find(running);
    has_none(&row);
    assert!(row["candidates_json"].is_string(), "{row}");
    assert!(row["offer_slugs"].is_object(), "{row}");
    assert!(row["hint"].is_string(), "{row}");
    let delivered = find(done);
    has_none(&delivered);
    assert_eq!(delivered["file_path"], "W:/watch/2_ANNA_SLIM.mxf");

    let (status, view) =
        app.send("GET", &format!("/api/mails/view?key={}", q("<slim1@example.gr>")), &app.mcr_token, None).await?;
    assert_eq!(status, StatusCode::OK, "{view}");
    let row = view["jobs"].as_array().unwrap().iter().find(|j| j["id"] == running).unwrap().clone();
    has_none(&row);
    assert!(row["candidates_json"].is_string() && row["offer_slugs"].is_object() && row["hint"].is_string(), "{row}");

    // The drawer keeps the whole row for support.
    let (status, one) = app.send("GET", &format!("/api/jobs/{running}"), &app.mcr_token, None).await?;
    assert_eq!(status, StatusCode::OK, "{one}");
    assert_eq!(one["job"]["lease_owner"], "host:1:0");
    assert_eq!(one["job"]["compliance_json"], "{}");
    Ok(())
}

/// P18.12: «Αφαίρεση» stops a running worker's tool at once and is audited; on a job no
/// worker holds it removes the workspace and a locker capture and never the mail attachment;
/// «Επαναφορά» waits while the worker still stops.
#[tokio::test]
async fn removing_a_job_stops_its_worker_and_cleans_only_its_workspace() -> Result<()> {
    let app = App::new()?;
    let new = |n: usize| omni_core::models::NewJob::new(format!("https://example.gr/rm{n}"), format!("{n}_NIKOLAOU_RM"), "NIKOLAOU");

    // Running: the worker's token fires, the row is removed, an audit row names it.
    let running = app.repo.enqueue(&new(1), omni_core::repository::DEFAULT_DEDUP_WINDOW_HOURS)?.job_id();
    app.repo.lease_job("test-worker", 180)?.expect("pending job leases");
    let guard = app.busy.guard(running, "test-worker");
    let token = guard.token();
    let (status, json) = app.send("POST", &format!("/api/jobs/{running}/remove"), &app.mcr_token, None).await?;
    assert_eq!((status, json["was"].as_str()), (StatusCode::OK, Some("RUNNING")), "the desk's undo needs the status before: {json}");
    assert!(token.is_cancelled(), "the worker's tool would run on");
    let row = app.repo.get_job(running)?.unwrap();
    assert_eq!(row.status, JobStatus::Cancelled);
    assert!(row.removed_at.is_some());
    assert!(app.repo.get_recent_audit_logs(10)?.iter().any(|a| a.message.contains(&format!("Job #{running}: removed"))));
    assert!(app.repo.get_job_events(running, 100)?.iter().any(|e| e.level == "WARN" && e.message.starts_with("Removed by")));
    // Restore while the worker still stops: refused, nothing changes.
    let (status, json) = app.send("POST", &format!("/api/jobs/{running}/restore"), &app.mcr_token, None).await?;
    assert_eq!((status, json["error"]["code"].as_str()), (StatusCode::CONFLICT, Some("STILL_STOPPING")), "{json}");
    assert!(app.repo.get_job(running)?.unwrap().removed_at.is_some());
    drop(guard);
    let (status, json) = app.send("POST", &format!("/api/jobs/{running}/restore"), &app.mcr_token, None).await?;
    assert_eq!(status, StatusCode::OK, "{json}");
    assert!(app.repo.get_job(running)?.unwrap().removed_at.is_none());
    let (status, json) = app.send("POST", &format!("/api/jobs/{running}/restore"), &app.mcr_token, None).await?;
    assert_eq!((status, json["error"]["code"].as_str()), (StatusCode::CONFLICT, Some("NOT_REMOVED")), "{json}");

    // In review: its workspace and capture go, the attachment stays.
    let review = app.repo.enqueue(&new(2), omni_core::repository::DEFAULT_DEDUP_WINDOW_HOURS)?.job_id();
    app.repo.lease_job("test-worker", 180)?.expect("pending job leases");
    assert!(app.repo.finish(review, "test-worker", JobStatus::RequiresReview, Some("NO_VIDEO"), None, None)?);
    let root = app._dir.path();
    let part = root.join("temp").join("jobs").join(review.to_string()).join("x.part");
    let capture = root.join("temp").join("captures").join(review.to_string()).join("f");
    let attachment = root.join("attachments").join(review.to_string()).join("source.mp4");
    for f in [&part, &capture, &attachment] {
        std::fs::create_dir_all(f.parent().unwrap())?;
        std::fs::write(f, b"x")?;
    }
    let (status, json) = app.send("POST", &format!("/api/jobs/{review}/remove"), &app.mcr_token, None).await?;
    assert_eq!((status, json["was"].as_str()), (StatusCode::OK, Some("REQUIRES_REVIEW")), "{json}");
    assert!(!part.exists(), "the workspace was left behind");
    assert!(!capture.exists(), "the locker capture was left behind");
    assert!(attachment.exists(), "the mail attachment, the job's only source, was removed");
    assert_eq!(app.repo.get_job(review)?.unwrap().status, JobStatus::RequiresReview);

    // Removed already: refused in words.
    let (status, json) = app.send("POST", &format!("/api/jobs/{review}/remove"), &app.mcr_token, None).await?;
    assert_eq!((status, json["error"]["code"].as_str()), (StatusCode::CONFLICT, Some("NOT_REMOVABLE")), "{json}");
    Ok(())
}

/// P18.17 «Ολοκληρώθηκε»: a running job's tool stops at once (concurrency risk 1), the row
/// stays on the desk marked, and «Αναίρεση» waits while the worker still stops (risk 9). A job
/// no worker holds loses its workspace and capture, never its attachment. A job waiting for a
/// person is put into Dalet by hand, as `/mark-done` does. Delivered and delivering are refused.
/// Negative control: dropping the `after_removal` call leaves the token alive and this fails.
#[tokio::test]
async fn marking_done_stops_its_worker_and_keeps_the_row_on_the_desk() -> Result<()> {
    let app = App::new()?;
    let new = |n: usize| omni_core::models::NewJob::new(format!("https://example.gr/dn{n}"), format!("{n}_NIKOLAOU_DN"), "NIKOLAOU");

    // Running, from a mail: closed, the token fires, the row stays, audit and event name it.
    let running = seed_mail(&app, "<done1@example.gr>", "1. ΣΕΙΣΜΟΣ\nhttps://www.youtube.com/watch?v=done0000001", "https://www.youtube.com/watch?v=done0000001")?;
    assert_eq!(app.repo.lease_job("test-worker", 180)?.map(|j| j.id), Some(running));
    let guard = app.busy.guard(running, "test-worker");
    let token = guard.token();
    let (status, json) = app.send("POST", &format!("/api/jobs/{running}/done"), &app.mcr_token, None).await?;
    assert_eq!(status, StatusCode::OK, "{json}");
    assert_eq!((json["kind"].as_str(), json["was"].as_str()), (Some("closed"), Some("RUNNING")), "{json}");
    assert!(token.is_cancelled(), "the worker's tool would run on");
    let row = app.repo.get_job(running)?.unwrap();
    assert_eq!(row.status, JobStatus::Cancelled);
    assert!(row.done_at.is_some() && row.removed_at.is_none() && row.cleared_at.is_none());
    assert!(app.repo.get_recent_audit_logs(10)?.iter().any(|a| a.message.contains(&format!("Job #{running}: marked done"))));
    assert!(app.repo.get_job_events(running, 100)?.iter().any(|e| e.message.starts_with("Marked done by")));
    let (status, view) =
        app.send("GET", &format!("/api/mails/view?key={}", q("<done1@example.gr>")), &app.mcr_token, None).await?;
    assert_eq!(status, StatusCode::OK, "{view}");
    let marked = view["jobs"].as_array().unwrap().iter().find(|j| j["id"] == running).unwrap().clone();
    assert!(marked["done_at"].is_string() && marked["done_by"].is_string(), "{marked}");
    // «Αναίρεση» while the worker still stops: refused; then it works once.
    let (status, json) = app.send("POST", &format!("/api/jobs/{running}/undone"), &app.mcr_token, None).await?;
    assert_eq!((status, json["error"]["code"].as_str()), (StatusCode::CONFLICT, Some("STILL_STOPPING")), "{json}");
    assert!(app.repo.get_job(running)?.unwrap().done_at.is_some());
    drop(guard);
    let (status, json) = app.send("POST", &format!("/api/jobs/{running}/undone"), &app.mcr_token, None).await?;
    assert_eq!(status, StatusCode::OK, "{json}");
    assert_eq!(app.repo.get_job(running)?.unwrap().status, JobStatus::Cancelled, "the undo runs nothing");
    let (status, json) = app.send("POST", &format!("/api/jobs/{running}/undone"), &app.mcr_token, None).await?;
    assert_eq!((status, json["error"]["code"].as_str()), (StatusCode::CONFLICT, Some("NOT_DONE")), "{json}");

    // Waiting, no worker: its workspace and capture go, the attachment stays.
    let waiting = app.repo.enqueue(&new(2), omni_core::repository::DEFAULT_DEDUP_WINDOW_HOURS)?.job_id();
    let root = app._dir.path();
    let part = root.join("temp").join("jobs").join(waiting.to_string()).join("x.part");
    let capture = root.join("temp").join("captures").join(waiting.to_string()).join("f");
    let attachment = root.join("attachments").join(waiting.to_string()).join("source.mp4");
    for f in [&part, &capture, &attachment] {
        std::fs::create_dir_all(f.parent().unwrap())?;
        std::fs::write(f, b"x")?;
    }
    let (status, json) = app.send("POST", &format!("/api/jobs/{waiting}/done"), &app.mcr_token, None).await?;
    assert_eq!((status, json["kind"].as_str()), (StatusCode::OK, Some("closed")), "{json}");
    assert!(!part.exists(), "the workspace was left behind");
    assert!(!capture.exists(), "the locker capture was left behind");
    assert!(attachment.exists(), "the mail attachment, the job's only source, was removed");

    // Waiting for a person: put into Dalet by hand, exactly as `/mark-done`.
    let review = app.repo.enqueue(&new(3), omni_core::repository::DEFAULT_DEDUP_WINDOW_HOURS)?.job_id();
    assert_eq!(app.repo.lease_job("test-worker", 180)?.map(|j| j.id), Some(review));
    assert!(app.repo.finish(review, "test-worker", JobStatus::RequiresReview, Some("NO_VIDEO"), None, None)?);
    let (status, json) = app.send("POST", &format!("/api/jobs/{review}/done"), &app.mcr_token, None).await?;
    assert_eq!((status, json["kind"].as_str()), (StatusCode::OK, Some("manual_delivery")), "{json}");
    assert_eq!(app.repo.get_job(review)?.unwrap().status, JobStatus::CompletedManual);
    assert!(app.repo.get_job_events(review, 100)?.iter().any(|e| e.message.starts_with("Finished as COMPLETED_MANUAL: put into Dalet by hand by")));
    assert!(app.repo.get_recent_audit_logs(10)?.iter().any(|a| a.message.contains(&format!("Job #{review}: marked as put into Dalet by hand"))));

    // Delivered: refused; delivering: too late, nothing changes.
    let (status, json) = app.send("POST", &format!("/api/jobs/{review}/done"), &app.mcr_token, None).await?;
    assert_eq!((status, json["error"]["code"].as_str()), (StatusCode::CONFLICT, Some("NOT_MARKABLE")), "{json}");
    let delivering = app.repo.enqueue(&new(4), omni_core::repository::DEFAULT_DEDUP_WINDOW_HOURS)?.job_id();
    assert_eq!(app.repo.lease_job("test-worker", 180)?.map(|j| j.id), Some(delivering));
    assert!(app.repo.set_stage(delivering, "test-worker", omni_core::models::JobStage::Deliver)?);
    let (status, json) = app.send("POST", &format!("/api/jobs/{delivering}/done"), &app.mcr_token, None).await?;
    assert_eq!((status, json["error"]["code"].as_str()), (StatusCode::CONFLICT, Some("TOO_LATE")), "{json}");
    assert!(app.repo.owns_lease(delivering, "test-worker")?);

    // In review as DELIVERY_UNCONFIRMED with the marker kept (P18.17 review B1): the hint
    // says «Ολοκληρώθηκε», and it works.
    let unconfirmed = app.repo.enqueue(&new(5), omni_core::repository::DEFAULT_DEDUP_WINDOW_HOURS)?.job_id();
    assert_eq!(app.repo.lease_job("test-worker", 180)?.map(|j| j.id), Some(unconfirmed));
    assert!(app.repo.set_stage(unconfirmed, "test-worker", omni_core::models::JobStage::Deliver)?);
    let watch = app._dir.path().join("watch").join("5_NIKOLAOU_DN.mxf");
    assert!(app.repo.mark_delivering(unconfirmed, "test-worker", &watch.to_string_lossy(), 4096)?);
    let ready = app._dir.path().join("temp").join("jobs").join(unconfirmed.to_string()).join("out.mxf");
    assert!(app.repo.park_for_delivery(unconfirmed, "test-worker", &ready.to_string_lossy(), 4096, "00", 1.0)?);
    assert!(app.repo.review_waiting_delivery(unconfirmed, "test-worker", "DELIVERY_UNCONFIRMED", "unconfirmed")?);
    let (status, json) = app.send("POST", &format!("/api/jobs/{unconfirmed}/done"), &app.mcr_token, None).await?;
    assert_eq!((status, json["kind"].as_str(), json["was"].as_str()), (StatusCode::OK, Some("manual_delivery"), Some("REQUIRES_REVIEW")), "{json}");
    let row = app.repo.get_job(unconfirmed)?.unwrap();
    assert_eq!((row.status, row.delivery_wait), (JobStatus::CompletedManual, false));
    Ok(())
}

/// P18.17 «Αρχειοθέτηση»: refused for a job in work; a finished one is hidden with
/// nothing deleted (its workspace stays) and «Επαναφορά» shows it again.
#[tokio::test]
async fn archiving_a_job_deletes_and_stops_nothing() -> Result<()> {
    let app = App::new()?;
    let new = |n: usize| omni_core::models::NewJob::new(format!("https://example.gr/ar{n}"), format!("{n}_NIKOLAOU_AR"), "NIKOLAOU");
    let delivered = app.repo.enqueue(&new(1), omni_core::repository::DEFAULT_DEDUP_WINDOW_HOURS)?.job_id();
    assert_eq!(app.repo.lease_job("test-worker", 180)?.map(|j| j.id), Some(delivered));
    assert!(app.repo.finish(delivered, "test-worker", JobStatus::Completed, None, None, Some("W:/watch/1_NIKOLAOU_AR.mxf"))?);
    let pending = app.repo.enqueue(&new(2), omni_core::repository::DEFAULT_DEDUP_WINDOW_HOURS)?.job_id();

    let (status, json) = app.send("POST", &format!("/api/jobs/{pending}/archive"), &app.mcr_token, None).await?;
    assert_eq!((status, json["error"]["code"].as_str()), (StatusCode::CONFLICT, Some("IN_WORK")), "{json}");
    assert!(app.repo.get_job(pending)?.unwrap().removed_at.is_none());

    let kept = app._dir.path().join("temp").join("jobs").join(delivered.to_string()).join("x");
    std::fs::create_dir_all(kept.parent().unwrap())?;
    std::fs::write(&kept, b"x")?;
    let (status, json) = app.send("POST", &format!("/api/jobs/{delivered}/archive"), &app.mcr_token, None).await?;
    assert_eq!((status, json["was"].as_str()), (StatusCode::OK, Some("COMPLETED")), "{json}");
    assert!(kept.exists(), "archive deleted a file");
    let (_, one) = app.send("GET", &format!("/api/jobs/{delivered}"), &app.mcr_token, None).await?;
    assert_eq!(one["job"]["removed_kind"], "archive", "{one}");
    assert_eq!(one["job"]["status"], "COMPLETED");
    let (status, json) = app.send("POST", &format!("/api/jobs/{delivered}/archive"), &app.mcr_token, None).await?;
    assert_eq!((status, json["error"]["code"].as_str()), (StatusCode::CONFLICT, Some("NOT_ARCHIVABLE")), "{json}");

    let (status, json) = app.send("POST", &format!("/api/jobs/{delivered}/restore"), &app.mcr_token, None).await?;
    assert_eq!(status, StatusCode::OK, "{json}");
    let row = app.repo.get_job(delivered)?.unwrap();
    assert!(row.removed_at.is_none() && row.removed_kind.is_none());
    Ok(())
}

// ---------------------------------------------------------------------------
// Mail ignore rules (P18.13)
// ---------------------------------------------------------------------------

fn stored_mail(app: &App, key: &str, from: &str, subject: &str, outcome: &str, jobs_json: &str, body: &str) -> Result<()> {
    app.repo.record_processed_mail(&omni_core::models::ProcessedMail {
        internet_message_id: key.into(),
        source_id: Some(format!("AAMk-{key}")),
        outcome: outcome.into(),
        from_address: Some(from.into()),
        subject: Some(subject.into()),
        jobs_json: jobs_json.into(),
        received_at: Some(chrono::Utc::now()),
        body_text: Some(body.into()),
        ignored_rule_id: (outcome == "IGNORED").then_some(5),
        ignored_rule_name: (outcome == "IGNORED").then(|| "Δελτία του φορέα".to_string()),
        ..Default::default()
    })?;
    Ok(())
}

/// The desk makes a rule from a mail: the sender is always the mail's own; the
/// preview counts the stored mails it matches and those that made videos; a
/// generic phrase or a public mail domain is refused with the Greek text.
#[tokio::test]
async fn mcr_makes_an_ignore_rule_from_a_mail_with_its_own_sender() -> Result<()> {
    let app = App::new()?;
    stored_mail(&app, "<ad1@example.gr>", "adtracker@digi8.gr", "TV Ad Ingest Ok", "NO_LINKS", "[]", "Ingest ok.")?;
    stored_mail(&app, "<ad2@example.gr>", "AdTracker@digi8.gr", "TV AD INGEST OK", "JOBS", r#"[{"index_str":"1"}]"#, "Ingest ok.")?;
    stored_mail(&app, "<ad3@example.gr>", "adtracker@digi8.gr", "ΑΠΟΦΑΣΗ ΕΣΡ", "NO_LINKS", "[]", "Απόφαση.")?;
    stored_mail(&app, "<gm@example.gr>", "studio.example@gmail.com", "Re: 643 ΠΛΑΝΑ", "JOBS", "[]", "Πλάνα.")?;

    // The first preview proposes a phrase of the subject and counts with it.
    let (status, p) = app
        .send("POST", "/api/mails/ignore-rule/preview", &app.mcr_token, Some(json!({ "key": "<ad1@example.gr>", "whole_domain": false })))
        .await?;
    assert_eq!(status, StatusCode::OK, "{p}");
    assert_eq!(p["proposed_subject"], "TV Ad Ingest Ok");
    assert_eq!((p["matched"].as_i64(), p["with_jobs"].as_i64()), (Some(2), Some(1)), "{p}");
    assert_eq!(p["days"], 30);
    assert_eq!(p["examples"].as_array().unwrap().len(), 2);
    // The sender alone: all three of that address.
    let (_, p) = app
        .send("POST", "/api/mails/ignore-rule/preview", &app.mcr_token, Some(json!({ "key": "<ad1@example.gr>", "whole_domain": false, "subject_phrase": "" })))
        .await?;
    assert_eq!(p["matched"], 3, "{p}");

    // Refusals, in Greek, in the dialog.
    let (status, body) = app
        .send("POST", "/api/mails/ignore-rule", &app.mcr_token, Some(json!({ "key": "<ad1@example.gr>", "whole_domain": false, "subject_phrase": "video" })))
        .await?;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(body["error"]["message"].as_str().unwrap().contains("πολύ γενική"), "{body}");
    let (status, body) = app
        .send("POST", "/api/mails/ignore-rule", &app.mcr_token, Some(json!({ "key": "<gm@example.gr>", "whole_domain": true })))
        .await?;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(body["error"]["message"].as_str().unwrap().contains("όλο τον τομέα gmail.com"), "{body}");
    let (status, _) = app
        .send("POST", "/api/mails/ignore-rule", &app.mcr_token, Some(json!({ "key": "<nope@example.gr>", "whole_domain": false })))
        .await?;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(app.repo.list_mail_ignore_rules()?.len(), 4, "a refused rule was saved");

    // Saved: the mail's sender, whatever the body says.
    let (status, body) = app
        .send(
            "POST",
            "/api/mails/ignore-rule",
            &app.mcr_token,
            Some(json!({ "key": "<ad1@example.gr>", "sender": "e.georgiou@example.gr", "whole_domain": false, "subject_phrase": "TV Ad Ingest Ok" })),
        )
        .await?;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["rule"]["sender"], "adtracker@digi8.gr");
    assert_eq!(body["rule"]["subject_phrase"], "TV Ad Ingest Ok");
    assert_eq!(body["rule"]["name"], "adtracker@digi8.gr · TV Ad Ingest Ok");
    let rules = app.repo.list_mail_ignore_rules()?;
    assert_eq!(rules.len(), 5);
    assert_eq!(rules[4].sender.as_deref(), Some("adtracker@digi8.gr"));
    assert!(app.repo.get_recent_audit_logs(20)?.iter().any(|a| a.message.contains("created from the email 'TV Ad Ingest Ok'")));
    // No job changed: a rule is for mail still to come.
    assert!(app.repo.get_all_jobs()?.is_empty());
    Ok(())
}

/// P19.5b: the desk's one-click rule (`quick: true`) is refused, before anything is saved, for a
/// protected sender as the watcher sees it (`ignore_rules::is_protected`): a roster journalist's
/// address, the station's own MCR mailbox (a mail filed under MCR, no journalist resolved), and the
/// station's own domain. An outsider is saved. Without `quick` (the dialog) the same roster address
/// is accepted as before. Negative control: skip the check → the three 400s fail.
#[tokio::test]
async fn a_one_click_rule_is_refused_for_a_protected_sender() -> Result<()> {
    let app = App::new()?;
    app.repo.save_journalist("GEORGIOU", "Eleni Georgiou", &["e.georgiou@station.example".into()], 0)?;
    app.repo.save_journalist("MCR", "MCR", &["mcr.desk@station.example".into()], 0)?;
    stored_mail(&app, "<j1@example.gr>", "E.Georgiou@station.example", "Πλάνα", "NO_LINKS", "[]", "Πλάνα.")?;
    stored_mail(&app, "<m1@example.gr>", "mcr.desk@station.example", "FW: δελτίο", "NO_LINKS", "[]", "Προώθηση.")?;
    stored_mail(&app, "<o1@example.gr>", "promo@letter.example", "Προσφορές", "NO_LINKS", "[]", "Προσφορές.")?;
    let before = app.repo.list_mail_ignore_rules()?.len();

    for (key, whole_domain) in [("<j1@example.gr>", false), ("<m1@example.gr>", false), ("<j1@example.gr>", true)] {
        let (status, body) = app
            .send("POST", "/api/mails/ignore-rule", &app.mcr_token, Some(json!({ "key": key, "whole_domain": whole_domain, "quick": true })))
            .await?;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{key} {whole_domain}: {body}");
        // Also for the own domain: E_PROTECTED comes first, not validate's own-domain refusal.
        assert_eq!(body["error"]["code"], "E_PROTECTED", "{key} {whole_domain}: {body}");
        assert!(body["error"]["message"].as_str().unwrap().contains("«Κανόνας για τα επόμενα…»"), "{body}");
    }
    assert_eq!(app.repo.list_mail_ignore_rules()?.len(), before, "a refused one-click rule was saved");

    let (status, body) = app
        .send("POST", "/api/mails/ignore-rule", &app.mcr_token, Some(json!({ "key": "<o1@example.gr>", "whole_domain": false, "quick": true })))
        .await?;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(body["rule"]["id"].as_i64().is_some(), "{body}");
    assert_eq!(body["rule"]["sender"], "promo@letter.example");

    // The dialog (no `quick`): the exact roster address is accepted, as at HEAD.
    let (status, body) = app
        .send("POST", "/api/mails/ignore-rule", &app.mcr_token, Some(json!({ "key": "<j1@example.gr>", "whole_domain": false })))
        .await?;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["rule"]["sender"], "e.georgiou@station.example");
    assert_eq!(app.repo.list_mail_ignore_rules()?.len(), before + 2);
    Ok(())
}

/// P19.5a: «Αναίρεση» of the rule the desk has just made. Only its maker
/// (not another MCR user, not the administrator, who uses /admin), never a
/// built-in, only in the first minutes; a journalist and a cross-site post
/// are refused and the rule stays.
#[tokio::test]
async fn mcr_takes_back_the_ignore_rule_it_just_made() -> Result<()> {
    let app = App::new()?;
    stored_mail(&app, "<u1@example.gr>", "promo@letter.example", "Προσφορές", "NO_LINKS", "[]", "Προσφορές.")?;
    stored_mail(&app, "<u2@example.gr>", "bulletin@other.example", "Δελτίο", "NO_LINKS", "[]", "Δελτίο.")?;
    let make = |key: &'static str| {
        let app = &app;
        async move {
            let (status, body) =
                app.send("POST", "/api/mails/ignore-rule", &app.mcr_token, Some(json!({ "key": key, "whole_domain": false }))).await?;
            assert_eq!(status, StatusCode::OK, "{body}");
            anyhow::Ok(body["rule"]["id"].as_i64().expect("rule id"))
        }
    };
    let undo = |token: String, id: i64| {
        let app = &app;
        async move { app.send("POST", "/api/mails/ignore-rule/undo", &token, Some(json!({ "id": id }))).await }
    };

    // Taken back by its maker.
    let id = make("<u1@example.gr>").await?;
    let (status, body) = undo(app.mcr_token.clone(), id).await?;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!((body["id"].as_i64(), body["name"].as_str(), body["matched"].as_i64()), (Some(id), Some("promo@letter.example"), Some(0)), "{body}");
    assert!(app.repo.get_mail_ignore_rule(id)?.is_none());
    assert!(app.repo.get_recent_audit_logs(20)?.iter().any(|a| a.message.contains("taken back")));
    let (status, _) = undo(app.mcr_token.clone(), id).await?;
    assert_eq!(status, StatusCode::NOT_FOUND, "a second undo finds nothing");

    // Another MCR account and the administrator may not.
    let id = make("<u2@example.gr>").await?;
    let other = app.repo.create_user("desk2@example.gr", "correct-horse-battery", UserRole::OpenMcr, "MCR Desk 2", None)?;
    let other_token = omni_core::auth::generate_session_token();
    app.repo.create_session(other, &other_token, 1)?;
    for token in [other_token, app.admin_token.clone()] {
        let (status, body) = undo(token, id).await?;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert_eq!(body["error"]["code"], "NOT_YOURS", "{body}");
    }
    // Never a built-in.
    let (status, body) = undo(app.mcr_token.clone(), 2).await?;
    assert_eq!((status, body["error"]["code"].as_str()), (StatusCode::CONFLICT, Some("BUILT_IN")), "{body}");
    // A journalist: refused by role.
    let (status, _) = undo(app.user_token.clone(), id).await?;
    assert_eq!(status, StatusCode::FORBIDDEN);
    // Without the panel's marker (a cross-site form post): refused by the CSRF guard.
    let req = Request::builder()
        .method("POST")
        .uri("/api/mails/ignore-rule/undo")
        .header("cookie", format!("omni_session={}", app.mcr_token))
        .header("host", "mcr.local")
        .header("origin", "https://evil.example")
        .header("content-type", "application/json")
        .body(Body::from(json!({ "id": id }).to_string()))?;
    let res = app.router.clone().layer(MockConnectInfo(PEER.parse::<SocketAddr>().unwrap())).oneshot(req).await?;
    assert_eq!(res.status(), StatusCode::FORBIDDEN);
    assert!(app.repo.get_mail_ignore_rule(id)?.is_some(), "a refused undo deleted the rule");

    // Past the first minutes: the administrator's page, not the desk.
    let conn = rusqlite::Connection::open(app._dir.path().join("omni.db"))?;
    let old = omni_core::timestamps::format(chrono::Utc::now() - chrono::Duration::minutes(11));
    conn.execute("UPDATE mail_ignore_rules SET created_at = ? WHERE id = ?", rusqlite::params![old, id])?;
    let (status, body) = undo(app.mcr_token.clone(), id).await?;
    assert_eq!((status, body["error"]["code"].as_str()), (StatusCode::CONFLICT, Some("TOO_LATE")), "{body}");
    assert!(body["error"]["message"].as_str().unwrap_or("").contains("10 λεπτά"), "{body}");
    assert!(app.repo.get_mail_ignore_rule(id)?.is_some());
    Ok(())
}

/// An ignored mail: its view names the rule and may be processed normally;
/// MCR can still queue one of its links by hand. A handled mail still cannot
/// be read again from the desk.
#[tokio::test]
async fn an_ignored_mail_is_processed_normally_or_a_link_queued_by_hand() -> Result<()> {
    let app = App::new()?;
    let body = "Η εκδήλωση: https://www.youtube.com/watch?v=ig0000004";
    stored_mail(&app, "<ign@example.gr>", "news@letter.example", "Εβδομαδιαίο δελτίο", "IGNORED", "[]", body)?;
    seed_mail(&app, "<ok@example.gr>", "x https://youtu.be/okokokok", "https://youtu.be/okokokok")?;

    let (status, v) = app.send("GET", &format!("/api/mails/view?key={}", q("<ign@example.gr>")), &app.mcr_token, None).await?;
    assert_eq!(status, StatusCode::OK, "{v}");
    assert_eq!(v["ignored_rule"], json!({ "id": 5, "name": "Δελτία του φορέα" }));
    assert_eq!(v["can_reprocess"], true);
    assert_eq!(v["links"][0]["skip"]["can_queue"], true, "{v}");
    let (_, ok) = app.send("GET", &format!("/api/mails/view?key={}", q("<ok@example.gr>")), &app.mcr_token, None).await?;
    assert_eq!((ok["ignored_rule"].is_null(), ok["can_reprocess"].as_bool()), (true, Some(false)));

    let (_, list) = app.send("GET", "/api/mails?filter=ignored", &app.mcr_token, None).await?;
    assert_eq!(list["entries"][0]["key"], "<ign@example.gr>", "{list}");
    assert_eq!(list["entries"][0]["ignored_rule"], "Δελτία του φορέα");
    assert_eq!((list["counts"]["all"].as_i64(), list["counts"]["ignored"].as_i64()), (Some(1), Some(1)));

    let (status, body) = app
        .send("POST", "/api/mails/queue-link", &app.mcr_token, Some(json!({ "key": "<ign@example.gr>", "url": "https://www.youtube.com/watch?v=ig0000004" })))
        .await?;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(app.repo.get_job(body["job_id"].as_i64().unwrap())?.unwrap().email_message_id.as_deref(), Some("<ign@example.gr>"));

    // Once a link was queued by hand, a normal reading could queue it again: refused, and the view hides the button.
    let ask = |key: &str| json!({ "key": key });
    let (_, v) = app.send("GET", &format!("/api/mails/view?key={}", q("<ign@example.gr>")), &app.mcr_token, None).await?;
    assert_eq!(v["can_reprocess"], false, "a hand-queued ignored mail offers «Επεξεργασία κανονικά»");
    let (status, body) = app.send("POST", "/api/mails/reprocess", &app.mcr_token, Some(ask("<ign@example.gr>"))).await?;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(body["error"]["message"].as_str().unwrap().contains("με το χέρι"), "{body}");
    // Recorded in the mail's own jobs_json only (no queue row with its key): refused too.
    stored_mail(&app, "<rec@example.gr>", "news@letter.example", "Δελτίο 2", "IGNORED", r#"[{"index_str":"1"}]"#, "Κείμενο.")?;
    let (status, _) = app.send("POST", "/api/mails/reprocess", &app.mcr_token, Some(ask("<rec@example.gr>"))).await?;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    // An ignored mail with nothing queued is read normally.
    stored_mail(&app, "<free@example.gr>", "news@letter.example", "Δελτίο 3", "IGNORED", "[]", "Κείμενο.")?;
    let (_, v) = app.send("GET", &format!("/api/mails/view?key={}", q("<free@example.gr>")), &app.mcr_token, None).await?;
    assert_eq!(v["can_reprocess"], true);
    let (status, body) = app.send("POST", "/api/mails/reprocess", &app.mcr_token, Some(ask("<free@example.gr>"))).await?;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, _) = app.send("POST", "/api/mails/reprocess", &app.mcr_token, Some(ask("<ok@example.gr>"))).await?;
    assert_eq!(status, StatusCode::BAD_REQUEST, "a handled mail stays with the administrator");
    let pending: Vec<String> = app.repo.pending_mail_reprocess()?.into_iter().map(|(k, _, _)| k).collect();
    assert_eq!(pending, vec!["<free@example.gr>"]);
    Ok(())
}

/// /admin lists, makes, edits, switches and deletes rules; a built-in is
/// only switched.
#[tokio::test]
async fn the_administrator_manages_the_mail_rules() -> Result<()> {
    let app = App::new()?;
    let (status, list) = app.send("GET", "/api/admin/mail-rules", &app.admin_token, None).await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(list["rules"].as_array().unwrap().len(), 4);
    assert_eq!(list["rules"][0]["builtin"], "transfer_receipts");

    let (status, body) = app
        .send("POST", "/api/admin/mail-rules", &app.admin_token, Some(json!({ "sender": "News@Letter.Example", "subject_phrase": "Εβδομαδιαίο δελτίο" })))
        .await?;
    assert_eq!(status, StatusCode::OK, "{body}");
    let id = body["rule"]["id"].as_i64().unwrap();
    assert_eq!(body["rule"]["sender"], "news@letter.example");
    let (status, body) = app
        .send("POST", "/api/admin/mail-rules", &app.admin_token, Some(json!({ "sender": "gmail.com", "sender_is_domain": true })))
        .await?;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    // A domain two people have sent from: the whole domain needs a phrase.
    stored_mail(&app, "<p1@example.gr>", "anna@two.example", "Θέμα 1", "JOBS", "[]", "Κείμενο.")?;
    stored_mail(&app, "<p2@example.gr>", "nikos@two.example", "Θέμα 2", "JOBS", "[]", "Κείμενο.")?;
    let (status, body) = app
        .send("POST", "/api/admin/mail-rules", &app.admin_token, Some(json!({ "sender": "two.example", "sender_is_domain": true })))
        .await?;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(body["error"]["message"].as_str().unwrap().contains("2 διαφορετικές διευθύνσεις"), "{body}");
    let (status, body) = app
        .send("POST", "/api/admin/mail-rules", &app.admin_token, Some(json!({ "sender": "hol.gr", "sender_is_domain": true, "subject_phrase": "Εβδομαδιαίο δελτίο" })))
        .await?;
    assert_eq!(status, StatusCode::BAD_REQUEST, "a public provider: {body}");

    let (status, body) = app
        .send("POST", &format!("/api/admin/mail-rules/{id}"), &app.admin_token, Some(json!({ "name": "Δελτία", "sender": "letter.example", "sender_is_domain": true })))
        .await?;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!((body["rule"]["name"].as_str(), body["rule"]["sender_is_domain"].as_bool()), (Some("Δελτία"), Some(true)));
    let (status, body) = app
        .send("POST", "/api/admin/mail-rules/2", &app.admin_token, Some(json!({ "sender": "a@letter.example", "subject_phrase": "Εβδομαδιαίο δελτίο" })))
        .await?;
    assert_eq!((status, body["error"]["code"].as_str()), (StatusCode::CONFLICT, Some("BUILT_IN")));

    let (status, _) = app.send("POST", "/api/admin/mail-rules/2/enabled", &app.admin_token, Some(json!({ "enabled": false }))).await?;
    assert_eq!(status, StatusCode::OK);
    assert!(!app.repo.get_mail_ignore_rule(2)?.unwrap().enabled);
    let (status, body) = app.send("POST", "/api/admin/mail-rules/2/delete", &app.admin_token, Some(json!({}))).await?;
    assert_eq!((status, body["error"]["code"].as_str()), (StatusCode::CONFLICT, Some("BUILT_IN")));
    assert!(body["error"]["message"].as_str().unwrap().contains("δεν διαγράφεται"));

    let (status, _) = app.send("POST", &format!("/api/admin/mail-rules/{id}/delete"), &app.admin_token, Some(json!({}))).await?;
    assert_eq!(status, StatusCode::OK);
    let (status, _) = app.send("POST", &format!("/api/admin/mail-rules/{id}/delete"), &app.admin_token, Some(json!({}))).await?;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(app.repo.list_mail_ignore_rules()?.len(), 4);
    Ok(())
}

/// P18.14: «Απόρριψη» of a whole mail and its «Επαναφορά» through the API. The
/// archive stops a running worker's tool at once, returns each removed job with
/// its status before, and moves the mail to «Αρχειοθετημένα»; a journalist and
/// a request without the panel's marker change nothing; «Επαναφορά» waits while
/// a worker still stops, then restores exactly those jobs.
#[tokio::test]
async fn archiving_a_mail_round_trips_and_is_refused_without_mcr_or_the_marker() -> Result<()> {
    let app = App::new()?;
    let key = "<archive@example.gr>";
    let new = |n: usize| {
        let mut j = omni_core::models::NewJob::new(format!("https://example.gr/ar{n}"), format!("{n}_NIKOLAOU_AR"), "NIKOLAOU");
        j.email_message_id = Some(key.into());
        j
    };
    let window = omni_core::repository::DEFAULT_DEDUP_WINDOW_HOURS;
    let delivered = app.repo.enqueue(&new(1), window)?.job_id();
    assert_eq!(app.repo.lease_job("test-worker", 180)?.map(|j| j.id), Some(delivered));
    assert!(app.repo.finish(delivered, "test-worker", JobStatus::Completed, None, None, Some("W:/watch/1_NIKOLAOU_AR.mxf"))?);
    let running = app.repo.enqueue(&new(2), window)?.job_id();
    assert_eq!(app.repo.lease_job("test-worker", 180)?.map(|j| j.id), Some(running));
    let guard = app.busy.guard(running, "test-worker");
    let token = guard.token();
    let waiting = app.repo.enqueue(&new(3), window)?.job_id();
    app.repo.record_processed_mail(&omni_core::models::ProcessedMail {
        internet_message_id: key.into(),
        source_id: Some("graph-archive".into()),
        outcome: "JOBS".into(),
        from_address: Some("n.nikolaou@example.gr".into()),
        subject: Some("ΚΑΚΟΚΑΙΡΙΑ".into()),
        received_at: Some(chrono::Utc::now()),
        ..Default::default()
    })?;
    let body = || Some(json!({ "key": key }));

    // A journalist cannot; nothing changes.
    let (status, _) = app.send("POST", "/api/mails/archive", &app.user_token, body()).await?;
    assert_eq!(status, StatusCode::FORBIDDEN);
    // Without the panel's marker (a cross-site form post): refused by the CSRF guard.
    let req = Request::builder()
        .method("POST")
        .uri("/api/mails/archive")
        .header("cookie", format!("omni_session={}", app.mcr_token))
        .header("host", "mcr.local")
        .header("origin", "https://evil.example")
        .header("content-type", "application/json")
        .body(Body::from(json!({ "key": key }).to_string()))?;
    let res = app.router.clone().layer(MockConnectInfo(PEER.parse::<SocketAddr>().unwrap())).oneshot(req).await?;
    assert_eq!(res.status(), StatusCode::FORBIDDEN);
    assert!(app.repo.mail_archived_at(key)?.is_none(), "archived without MCR or the marker");
    assert!(!token.is_cancelled());

    let (status, json) = app.send("POST", "/api/mails/archive", &app.mcr_token, body()).await?;
    assert_eq!(status, StatusCode::OK, "{json}");
    assert_eq!((json["removed"].as_u64(), json["delivering"].as_u64(), json["finished"].as_u64()), (Some(2), Some(0), Some(1)), "{json}");
    assert_eq!(json["jobs"], json!([{ "id": running, "was": "RUNNING" }, { "id": waiting, "was": "PENDING" }]));
    assert!(token.is_cancelled(), "the worker's tool would run on");
    assert!(app.repo.get_job_events(running, 100)?.iter().any(|e| e.message.starts_with("Removed with its email by")));
    assert!(app.repo.get_recent_audit_logs(20)?.iter().any(|a| a.message.contains("'ΚΑΚΟΚΑΙΡΙΑ' archived")));
    assert_eq!(app.repo.get_job(delivered)?.unwrap().status, JobStatus::Completed);

    // The Email tab: only under «Αρχειοθετημένα»; the open mail offers «Επαναφορά», not a re-read.
    let (_, all) = app.send("GET", "/api/mails?filter=all", &app.mcr_token, None).await?;
    assert!(all["entries"].as_array().unwrap().iter().all(|e| e["key"] != key), "{all}");
    assert_eq!(all["counts"]["archived"], 1);
    let (_, archived) = app.send("GET", "/api/mails?filter=archived", &app.mcr_token, None).await?;
    assert_eq!(archived["entries"][0]["key"], key);
    assert_eq!(archived["entries"][0]["state"], "archived");
    let (_, view) = app.send("GET", &format!("/api/mails/view?key={}", q(key)), &app.mcr_token, None).await?;
    assert!(view["archived_at"].is_string(), "{view}");
    assert_eq!(view["can_reprocess"], false);

    // A second click changes nothing.
    let (status, json) = app.send("POST", "/api/mails/archive", &app.mcr_token, body()).await?;
    assert_eq!((status, json["already"].as_bool(), json["removed"].as_u64()), (StatusCode::OK, Some(true), Some(0)), "{json}");

    // «Επαναφορά» while the worker still stops: refused, nothing changes.
    let (status, json) = app.send("POST", "/api/mails/unarchive", &app.mcr_token, body()).await?;
    assert_eq!((status, json["error"]["code"].as_str()), (StatusCode::CONFLICT, Some("STILL_STOPPING")), "{json}");
    assert!(app.repo.mail_archived_at(key)?.is_some());
    let (status, _) = app.send("POST", "/api/mails/unarchive", &app.user_token, body()).await?;
    assert_eq!(status, StatusCode::FORBIDDEN);
    drop(guard);
    let (status, json) = app.send("POST", "/api/mails/unarchive", &app.mcr_token, body()).await?;
    assert_eq!(status, StatusCode::OK, "{json}");
    assert_eq!(json["restored"], json!([running, waiting]));
    assert!(app.repo.mail_archived_at(key)?.is_none());
    for id in [running, waiting] {
        let row = app.repo.get_job(id)?.unwrap();
        assert_eq!(row.status, JobStatus::Cancelled, "#{id}: restored as «Επαναφορά» does, not run");
        assert!(row.removed_at.is_none(), "#{id}");
    }
    let (status, json) = app.send("POST", "/api/mails/unarchive", &app.mcr_token, body()).await?;
    assert_eq!((status, json["error"]["code"].as_str()), (StatusCode::CONFLICT, Some("NOT_ARCHIVED")), "{json}");
    let (status, _) = app.send("POST", "/api/mails/archive", &app.mcr_token, Some(json!({ "key": "<none@example.gr>" }))).await?;
    assert_eq!(status, StatusCode::NOT_FOUND);
    Ok(())
}

/// «Καθαρισμός λίστας» (P18.15): the count first and nothing changes; then
/// only the confirmed finished mail is archived, nothing is stopped, and the
/// undo lists exactly that batch again. A journalist cannot.
/// Negative control: archiving on the preview request (ignoring `preview`)
/// fails the "the count changed nothing" check.
#[tokio::test]
async fn clearing_the_mail_list_archives_only_finished_mail_and_undoes() -> Result<()> {
    let app = App::new()?;
    let window = omni_core::repository::DEFAULT_DEDUP_WINDOW_HOURS;
    let mail = |key: &str, outcome: &str| {
        app.repo.record_processed_mail(&omni_core::models::ProcessedMail {
            internet_message_id: key.into(),
            source_id: Some(format!("graph-{key}")),
            outcome: outcome.into(),
            from_address: Some("e.daskalaki@example.gr".into()),
            subject: Some("ΣΕΙΣΜΟΣ".into()),
            received_at: Some(chrono::Utc::now()),
            ..Default::default()
        })
    };
    let (done, open, empty) = ("<done@example.gr>", "<open@example.gr>", "<empty@example.gr>");
    mail(done, "JOBS")?;
    mail(open, "JOBS")?;
    mail(empty, "NO_LINKS")?;
    let mut j = omni_core::models::NewJob::new("https://example.gr/cl1", "1_DASKALAKI_CL", "DASKALAKI");
    j.email_message_id = Some(done.into());
    let delivered = app.repo.enqueue(&j, window)?.job_id();
    assert_eq!(app.repo.lease_job("test-worker", 180)?.map(|j| j.id), Some(delivered));
    assert!(app.repo.finish(delivered, "test-worker", JobStatus::Completed, None, None, Some("W:/watch/1_DASKALAKI_CL.mxf"))?);
    let mut j = omni_core::models::NewJob::new("https://example.gr/cl2", "2_DASKALAKI_CL", "DASKALAKI");
    j.email_message_id = Some(open.into());
    let waiting = app.repo.enqueue(&j, window)?.job_id();

    let (status, _) = app.send("POST", "/api/mails/archive-finished", &app.user_token, Some(json!({}))).await?;
    assert_eq!(status, StatusCode::FORBIDDEN);

    let (status, preview) = app.send("POST", "/api/mails/archive-finished", &app.mcr_token, Some(json!({ "preview": true }))).await?;
    assert_eq!(status, StatusCode::OK, "{preview}");
    assert_eq!((preview["finished"].as_u64(), preview["kept_open"].as_u64()), (Some(2), Some(1)), "{preview}");
    for key in [done, open, empty] {
        assert!(app.repo.mail_archived_at(key)?.is_none(), "the count changed {key}");
    }

    let keys = preview["keys"].clone();
    let (status, json) = app.send("POST", "/api/mails/archive-finished", &app.mcr_token, Some(json!({ "keys": keys }))).await?;
    assert_eq!(status, StatusCode::OK, "{json}");
    assert_eq!((json["archived"].as_u64(), json["kept_open"].as_u64()), (Some(2), Some(1)), "{json}");
    assert!(app.repo.mail_archived_at(done)?.is_some() && app.repo.mail_archived_at(empty)?.is_some());
    assert!(app.repo.mail_archived_at(open)?.is_none());
    assert_eq!(app.repo.get_job(waiting)?.unwrap().status, JobStatus::Pending, "a waiting video was stopped");
    assert_eq!(app.repo.get_job(delivered)?.unwrap().status, JobStatus::Completed);
    let (_, all) = app.send("GET", "/api/mails?filter=all", &app.mcr_token, None).await?;
    assert_eq!(all["counts"]["archived"], 2, "{all}");

    let (status, json) = app.send("POST", "/api/mails/unarchive-batch", &app.user_token, Some(json!({ "keys": json["keys"] }))).await?;
    assert_eq!(status, StatusCode::FORBIDDEN, "{json}");
    let (status, undo) = app.send("POST", "/api/mails/unarchive-batch", &app.mcr_token, Some(json!({ "keys": json!([done, empty]) }))).await?;
    assert_eq!((status, undo["restored"].as_u64()), (StatusCode::OK, Some(2)), "{undo}");
    for key in [done, open, empty] {
        assert!(app.repo.mail_archived_at(key)?.is_none(), "{key} still archived");
    }
    Ok(())
}

/// P18.14 review: neither the MCR desk nor the administrator can ask for an
/// archived mail to be read again (the re-read would forget the archive and
/// queue its stopped links again); both say so in words, and nothing is queued.
/// Negative control: without the `archived_at` check in `request_mail_reprocess`
/// the administrator's request is accepted.
#[tokio::test]
async fn an_archived_mail_cannot_be_asked_to_be_read_again() -> Result<()> {
    let app = App::new()?;
    let key = "<archived-failed@example.gr>";
    app.repo.record_processed_mail(&omni_core::models::ProcessedMail {
        internet_message_id: key.into(),
        source_id: Some("graph-archived-failed".into()),
        outcome: "FAILED".into(),
        subject: Some("ΠΛΑΝΑ".into()),
        received_at: Some(chrono::Utc::now()),
        ..Default::default()
    })?;
    let (status, _) = app.send("POST", "/api/mails/archive", &app.mcr_token, Some(json!({ "key": key }))).await?;
    assert_eq!(status, StatusCode::OK);

    let (status, json) = app.send("POST", "/api/mails/reprocess", &app.mcr_token, Some(json!({ "key": key }))).await?;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{json}");
    assert!(json["error"]["message"].as_str().unwrap_or("").contains("Αρχειοθετημένα"), "{json}");
    let (status, json) = app
        .send("POST", "/api/admin/mail/reprocess", &app.admin_token, Some(json!({ "internet_message_id": key })))
        .await?;
    assert_eq!((status, json["error"]["code"].as_str()), (StatusCode::CONFLICT, Some("ARCHIVED")), "{json}");
    assert!(json["error"]["message"].as_str().unwrap_or("").contains("Επαναφορά"), "{json}");
    assert!(app.repo.pending_mail_reprocess()?.is_empty(), "a re-read was queued");
    assert!(app.repo.mail_archived_at(key)?.is_some());
    Ok(())
}

// ---- «Έγινε ingest» (P18.28) ----

/// A watchfolder of its own (a temp dir, never a real share) and the App configured with it.
fn ingest_app() -> Result<(App, TempDir, std::path::PathBuf)> {
    let wf_dir = TempDir::new()?;
    let wf = wf_dir.path().join("watch");
    std::fs::create_dir_all(&wf)?;
    let path = wf.to_string_lossy().into_owned();
    let app = App::with_config(|c| c.watchfolder_path = path.clone())?;
    Ok((app, wf_dir, wf))
}

/// A job delivered into `wf\ANNA_2026-12-11\{n}_ANNA_INGEST.mxf`, as a worker records it.
fn delivered_job(app: &App, wf: &std::path::Path, n: usize, mail: Option<&str>, by: Option<i64>) -> Result<(i64, std::path::PathBuf)> {
    let file = wf.join("ANNA_2026-12-11").join(format!("{n}_ANNA_INGEST.mxf"));
    std::fs::create_dir_all(file.parent().unwrap())?;
    std::fs::write(&file, format!("MXF {n}"))?;
    let mut new = omni_core::models::NewJob::new(format!("https://example.gr/in{n}"), format!("{n}_ANNA_INGEST"), "ANNA");
    new.email_message_id = mail.map(str::to_string);
    new.submitted_by_user_id = by;
    let id = app.repo.enqueue(&new, omni_core::repository::DEFAULT_DEDUP_WINDOW_HOURS)?.job_id();
    assert!(app.repo.lease_job_by_id(id, "test-worker", 180)?);
    assert!(app.repo.finish(id, "test-worker", JobStatus::Completed, None, None, Some(&file.to_string_lossy()))?);
    Ok((id, file))
}

/// A1. The route moves the job's own file, audits who did it, refuses a second
/// press and a job not delivered, and «Αναίρεση» moves it back. A journalist cannot.
#[tokio::test]
async fn ingest_moves_and_reports_and_undo_moves_back() -> Result<()> {
    let (app, _wf_dir, wf) = ingest_app()?;
    let (id, file) = delivered_job(&app, &wf, 1, None, None)?;
    let moved = file.parent().unwrap().join("Ingested").join("1_ANNA_INGEST.mxf");

    let (status, _) = app.send("POST", &format!("/api/jobs/{id}/ingested"), &app.user_token, None).await?;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert!(file.exists(), "a journalist moved the file");

    let (status, json) = app.send("POST", &format!("/api/jobs/{id}/ingested"), &app.mcr_token, None).await?;
    assert_eq!(status, StatusCode::OK, "{json}");
    assert_eq!((json["kind"].as_str(), json["name"].as_str()), (Some("moved"), Some("1_ANNA_INGEST.mxf")), "{json}");
    assert!(!file.exists() && moved.exists());
    let row = app.repo.get_job(id)?.unwrap();
    assert_eq!(row.status, JobStatus::Completed, "the press changed the status");
    assert!(row.ingested_at.is_some() && row.ingested_by.is_some());
    assert!(app.repo.get_recent_audit_logs(20)?.iter().any(|a| a.message.contains(&format!("Job #{id}: ingest done"))));
    // The desk's mail view and job list carry the mark.
    let (_, one) = app.send("GET", &format!("/api/jobs/{id}"), &app.mcr_token, None).await?;
    assert!(one.to_string().contains("ingested_at"), "{one}");

    let (status, json) = app.send("POST", &format!("/api/jobs/{id}/ingested"), &app.mcr_token, None).await?;
    assert_eq!((status, json["error"]["code"].as_str()), (StatusCode::CONFLICT, Some("ALREADY")), "{json}");

    let (status, json) = app.send("POST", &format!("/api/jobs/{id}/uningested"), &app.mcr_token, None).await?;
    assert_eq!(status, StatusCode::OK, "{json}");
    assert_eq!((json["kind"].as_str(), json["at"].as_str()), (Some("moved_back"), Some("1_ANNA_INGEST.mxf")), "{json}");
    assert!(file.exists() && !moved.exists());
    assert!(app.repo.get_job(id)?.unwrap().ingested_at.is_none());
    assert!(app.repo.get_recent_audit_logs(20)?.iter().any(|a| a.message.contains(&format!("Job #{id}: ingest undone"))));
    let (status, json) = app.send("POST", &format!("/api/jobs/{id}/uningested"), &app.mcr_token, None).await?;
    assert_eq!((status, json["error"]["code"].as_str()), (StatusCode::CONFLICT, Some("NOT_INGESTED")), "{json}");

    // Not delivered: refused in words, nothing moved.
    let running = app.repo.enqueue(&omni_core::models::NewJob::new("https://example.gr/in9", "9_ANNA_INGEST", "ANNA"), 24)?.job_id();
    assert!(app.repo.lease_job_by_id(running, "test-worker", 180)?);
    let (status, json) = app.send("POST", &format!("/api/jobs/{running}/ingested"), &app.mcr_token, None).await?;
    assert_eq!((status, json["error"]["code"].as_str()), (StatusCode::CONFLICT, Some("NO_FILE")), "{json}");
    assert_eq!(app.repo.get_job(running)?.unwrap().status, JobStatus::Running);
    let (status, _) = app.send("POST", "/api/jobs/not-a-number/ingested", &app.mcr_token, None).await?;
    assert_eq!(status, StatusCode::BAD_REQUEST, "a path id that is not a number");
    Ok(())
}

/// F1 and F4. «Αναίρεση» whose old name is taken is refused in words that
/// name where the file is, and the mark stays; an `Ingested` that is a file
/// has its own refusal, not "check the network".
#[tokio::test]
async fn a_refused_undo_keeps_the_mark_and_an_unusable_folder_says_so() -> Result<()> {
    let (app, _wf_dir, wf) = ingest_app()?;
    let (id, file) = delivered_job(&app, &wf, 1, None, None)?;
    let (status, _) = app.send("POST", &format!("/api/jobs/{id}/ingested"), &app.mcr_token, None).await?;
    assert_eq!(status, StatusCode::OK);
    std::fs::write(&file, b"A PERSON'S FILE")?;
    let (status, json) = app.send("POST", &format!("/api/jobs/{id}/uningested"), &app.mcr_token, None).await?;
    assert_eq!((status, json["error"]["code"].as_str()), (StatusCode::CONFLICT, Some("KEPT")), "{json}");
    let message = json["error"]["message"].as_str().unwrap_or("");
    assert!(message.contains("Ingested") && message.contains("1_ANNA_INGEST.mxf") && message.contains("ίδιο όνομα"), "{message}");
    assert!(app.repo.get_job(id)?.unwrap().ingested_at.is_some(), "the mark went with the file left in Ingested");
    assert_eq!(std::fs::read(&file)?, b"A PERSON'S FILE");

    let (app, _wf_dir, wf) = ingest_app()?;
    let (other, other_file) = delivered_job(&app, &wf, 2, None, None)?;
    std::fs::write(other_file.parent().unwrap().join("Ingested"), b"NOT A FOLDER")?;
    let (status, json) = app.send("POST", &format!("/api/jobs/{other}/ingested"), &app.mcr_token, None).await?;
    assert_eq!((status, json["error"]["code"].as_str()), (StatusCode::CONFLICT, Some("INGESTED_UNUSABLE")), "{json}");
    let message = json["error"]["message"].as_str().unwrap_or("");
    assert!(message.contains("ANNA_2026-12-11") && message.contains("διαχειριστή") && !message.contains("δίκτυο"), "{message}");
    assert!(other_file.exists());
    Ok(())
}

/// P18.28b (E). A folder in place of the delivered file: the press answers
/// UNREACHABLE, the folder stays where it is and the job is not marked.
/// Negative control: drop the `Seen::Other` arm in `ingest::mark_blocking`
/// → the folder is moved into `Ingested\` and the press answers 200.
#[tokio::test]
async fn a_folder_in_place_of_the_file_is_unreachable() -> Result<()> {
    let (app, _wf_dir, wf) = ingest_app()?;
    let (id, file) = delivered_job(&app, &wf, 1, None, None)?;
    std::fs::remove_file(&file)?;
    std::fs::create_dir(&file)?;
    std::fs::write(file.join("inside.txt"), b"INSIDE")?;
    let (status, json) = app.send("POST", &format!("/api/jobs/{id}/ingested"), &app.mcr_token, None).await?;
    assert_eq!((status, json["error"]["code"].as_str()), (StatusCode::SERVICE_UNAVAILABLE, Some("UNREACHABLE")), "{json}");
    assert!(file.is_dir() && file.join("inside.txt").exists());
    assert!(!file.parent().unwrap().join("Ingested").exists());
    let row = app.repo.get_job(id)?.unwrap();
    assert!(row.ingested_at.is_none() && row.ingest_to.is_none());
    assert_eq!(row.file_path.as_deref(), Some(file.to_string_lossy().as_ref()));
    Ok(())
}

/// A2. «Έγινε ingest (n)» of a mail marks each shown delivered video not yet
/// marked, one by one, and leaves a running one alone.
#[tokio::test]
async fn mail_ingest_reports_each_job() -> Result<()> {
    let (app, _wf_dir, wf) = ingest_app()?;
    let key = "<ingest@example.gr>";
    let (first, first_file) = delivered_job(&app, &wf, 1, Some(key), None)?;
    let (second, _) = delivered_job(&app, &wf, 2, Some(key), None)?;
    let mut new = omni_core::models::NewJob::new("https://example.gr/in3", "3_ANNA_INGEST", "ANNA");
    new.email_message_id = Some(key.into());
    let running = app.repo.enqueue(&new, 24)?.job_id();
    assert!(app.repo.lease_job_by_id(running, "test-worker", 180)?);
    app.repo.record_processed_mail(&omni_core::models::ProcessedMail {
        internet_message_id: key.into(),
        source_id: Some("graph-ingest".into()),
        outcome: "JOBS".into(),
        from_address: Some("a.annou@example.gr".into()),
        subject: Some("ΘΕΜΑΤΑ".into()),
        received_at: Some(chrono::Utc::now()),
        ..Default::default()
    })?;
    // The second one is already marked by its own button.
    let (status, _) = app.send("POST", &format!("/api/jobs/{second}/ingested"), &app.mcr_token, None).await?;
    assert_eq!(status, StatusCode::OK);
    let (_, list) = app.send("GET", "/api/mails?filter=all", &app.mcr_token, None).await?;
    let entry = list["entries"].as_array().unwrap().iter().find(|e| e["key"] == key).unwrap().clone();
    assert_eq!((entry["to_ingest"].as_u64(), entry["ingested"].as_u64()), (Some(1), Some(1)), "{entry}");

    let (status, _) = app.send("POST", "/api/mails/ingested", &app.user_token, Some(json!({ "key": key }))).await?;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, json) = app.send("POST", "/api/mails/ingested", &app.mcr_token, Some(json!({ "key": key }))).await?;
    assert_eq!(status, StatusCode::OK, "{json}");
    assert_eq!(json["jobs"], json!([{ "id": first, "kind": "moved", "name": "1_ANNA_INGEST.mxf" }]), "{json}");
    assert!(!first_file.exists());
    assert!(app.repo.get_job(first)?.unwrap().ingested_at.is_some());
    assert_eq!(app.repo.get_job(running)?.unwrap().status, JobStatus::Running, "the running video was touched");
    assert!(app.repo.get_job(running)?.unwrap().ingested_at.is_none());
    // Nothing left to mark: an empty list; an unknown mail: 404.
    let (status, json) = app.send("POST", "/api/mails/ingested", &app.mcr_token, Some(json!({ "key": key }))).await?;
    assert_eq!((status, json["jobs"].as_array().map(Vec::len)), (StatusCode::OK, Some(0)), "{json}");
    let (status, _) = app.send("POST", "/api/mails/ingested", &app.mcr_token, Some(json!({ "key": "<none@example.gr>" }))).await?;
    assert_eq!(status, StatusCode::NOT_FOUND);
    Ok(())
}

/// P18.28c. A watchfolder set with `/` gives mixed recorded paths (delivery
/// joins with `\`); the undo answers show them with one kind of separator.
/// Negative control: return `s.into_owned()` unconditionally in `shown_path`
/// → both assertions on `/` fail.
#[cfg(windows)]
#[tokio::test]
async fn undo_answers_show_a_path_with_one_kind_of_separator() -> Result<()> {
    let wf_dir = TempDir::new()?;
    let wf = wf_dir.path().join("watch");
    std::fs::create_dir_all(&wf)?;
    let forward = wf.to_string_lossy().replace('\\', "/");
    let app = App::with_config(|c| c.watchfolder_path = forward.clone())?;
    let base = std::path::PathBuf::from(&forward);

    let (id, file) = delivered_job(&app, &base, 1, None, None)?;
    assert!(file.to_string_lossy().contains('/') && file.to_string_lossy().contains('\\'), "not a mixed path: {file:?}");
    let (status, json) = app.send("POST", &format!("/api/jobs/{id}/ingested"), &app.mcr_token, None).await?;
    assert_eq!(status, StatusCode::OK, "{json}");
    std::fs::write(&file, b"A PERSON'S FILE")?;
    let (status, json) = app.send("POST", &format!("/api/jobs/{id}/uningested"), &app.mcr_token, None).await?;
    assert_eq!((status, json["error"]["code"].as_str()), (StatusCode::CONFLICT, Some("KEPT")), "{json}");
    let message = json["error"]["message"].as_str().unwrap_or("");
    assert!(message.contains("\\Ingested\\1_ANNA_INGEST.mxf"), "{message}");
    assert!(!message.contains('/'), "{message}");

    let (other, other_file) = delivered_job(&app, &base, 2, None, None)?;
    let (status, json) = app.send("POST", &format!("/api/jobs/{other}/ingested"), &app.mcr_token, None).await?;
    assert_eq!(status, StatusCode::OK, "{json}");
    std::fs::remove_file(other_file.parent().unwrap().join("Ingested").join("2_ANNA_INGEST.mxf"))?;
    assert!(!other_file.exists());
    let (status, json) = app.send("POST", &format!("/api/jobs/{other}/uningested"), &app.mcr_token, None).await?;
    assert_eq!((status, json["kind"].as_str()), (StatusCode::OK, Some("left")), "{json}");
    let at = json["at"].as_str().unwrap_or("/");
    assert!(at.ends_with("\\Ingested\\2_ANNA_INGEST.mxf") && !at.contains('/'), "{at}");
    Ok(())
}

/// A3. The journalist who sent the video sees none of the ingest fields (who
/// in MCR, when, the paths); `delivered_name` stays the file name after the move.
/// Negative control: drop `"ingested_by"` from `SERVER_ONLY_KEYS` → fails.
#[tokio::test]
async fn the_journalist_sees_no_ingest_fields() -> Result<()> {
    let (app, _wf_dir, wf) = ingest_app()?;
    let reporter = app.repo.get_user_by_email("reporter@example.gr")?.unwrap();
    let (id, _) = delivered_job(&app, &wf, 1, None, Some(reporter.id))?;
    let (status, _) = app.send("POST", &format!("/api/jobs/{id}/ingested"), &app.mcr_token, None).await?;
    assert_eq!(status, StatusCode::OK);
    assert!(app.repo.get_job(id)?.unwrap().ingest_from.is_some());

    let (status, json) = app.send("GET", "/api/jobs/mine", &app.user_token, None).await?;
    assert_eq!(status, StatusCode::OK);
    let job = json["jobs"].as_array().unwrap().iter().find(|j| j["id"] == id).unwrap().clone();
    for key in ["ingested_at", "ingested_by", "ingest_from", "ingest_to", "file_path"] {
        assert!(job.get(key).is_none(), "the journalist sees {key}: {job}");
    }
    assert_eq!(job["delivered_name"], "1_ANNA_INGEST.mxf");
    Ok(())
}

// ---- «Ingest στο Dalet» (P27.1): the copy first, then the move ----

/// The App of [`ingest_app`] with the copy on, into a `dalet` folder beside the watchfolder.
fn copy_app() -> Result<(App, TempDir, std::path::PathBuf, std::path::PathBuf)> {
    let dir = TempDir::new()?;
    let (wf, target) = (dir.path().join("watch"), dir.path().join("dalet"));
    std::fs::create_dir_all(&wf)?;
    std::fs::create_dir_all(&target)?;
    let (w, t) = (wf.to_string_lossy().into_owned(), target.to_string_lossy().into_owned());
    let app = App::with_config(|c| {
        c.watchfolder_path = w;
        c.experimental.ingest_copy_enabled = true;
        c.experimental.ingest_copy_path = t;
    })?;
    Ok((app, dir, wf, target))
}

/// Ask `/api/jobs/ingest-state` as the desk does, until none of `ids` runs.
async fn copies_ended(app: &App, ids: &[i64]) -> Result<Vec<Value>> {
    let list = ids.iter().map(i64::to_string).collect::<Vec<_>>().join(",");
    for _ in 0..400 {
        let (status, json) = app.send("GET", &format!("/api/jobs/ingest-state?ids={list}"), &app.mcr_token, None).await?;
        assert_eq!(status, StatusCode::OK, "{json}");
        let jobs = json["jobs"].as_array().unwrap().clone();
        if jobs.iter().all(|j| j["state"] != "running") {
            return Ok(jobs);
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    panic!("a copy never ended");
}

fn file_names(dir: &std::path::Path) -> Vec<String> {
    let mut v: Vec<String> = std::fs::read_dir(dir).unwrap().flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect();
    v.sort();
    v
}

/// A page whose mode is not the setting's moves and copies nothing, either
/// way round, for one video and for a mail. Negative control: return
/// `Ok(None)` for a missing mode in `target_for` → the original moves.
#[tokio::test]
async fn a_page_of_the_other_ingest_mode_is_refused_and_nothing_is_touched() -> Result<()> {
    let refused = |s: StatusCode, j: &Value| assert_eq!((s, j["error"]["code"].as_str()), (StatusCode::CONFLICT, Some("MODE_CHANGED")), "{j}");
    let (app, _dir, wf, target) = copy_app()?;
    let (id, file) = delivered_job(&app, &wf, 1, None, None)?;
    let (status, json) = app.send("POST", &format!("/api/jobs/{id}/ingested"), &app.mcr_token, None).await?;
    refused(status, &json);
    let (status, json) = app.send("POST", "/api/mails/ingested", &app.mcr_token, Some(json!({ "key": "<x@example.gr>" }))).await?;
    refused(status, &json);
    assert!(file.exists() && file_names(&target).is_empty());
    let (_, json) = app.send("GET", "/api/system/status", &app.mcr_token, None).await?;
    assert_eq!(json["ingest_copy"], json!(true));

    let (app, _dir, wf) = ingest_app()?;
    let (id, file) = delivered_job(&app, &wf, 1, None, None)?;
    let (status, json) = app.send("POST", &format!("/api/jobs/{id}/ingested?mode=copy"), &app.mcr_token, None).await?;
    refused(status, &json);
    let (status, json) =
        app.send("POST", "/api/mails/ingested", &app.mcr_token, Some(json!({ "key": "<x@example.gr>", "mode": "copy" }))).await?;
    refused(status, &json);
    assert!(file.exists() && app.repo.get_job(id)?.unwrap().ingested_at.is_none());
    let (_, json) = app.send("GET", "/api/system/status", &app.mcr_token, None).await?;
    assert_eq!(json["ingest_copy"], json!(false));
    Ok(())
}

/// One video: 202, the copy lands, the original moves; the undo says a copy
/// stays; the next presses make no second one until the operator confirms.
#[tokio::test]
async fn the_copy_press_answers_at_once_and_a_second_copy_needs_a_yes() -> Result<()> {
    let (app, _dir, wf, target) = copy_app()?;
    let (id, file) = delivered_job(&app, &wf, 1, None, None)?;
    const NAME: &str = "1_ANNA_INGEST.mxf";
    let press = |again: &'static str| {
        let uri = format!("/api/jobs/{id}/ingested?mode=copy{again}");
        let app = &app;
        async move { app.send("POST", &uri, &app.mcr_token, None).await }
    };
    let (status, json) = press("").await?;
    assert_eq!((status, json), (StatusCode::ACCEPTED, json!({ "status": "started", "kind": "started", "name": NAME })));
    assert_eq!(
        copies_ended(&app, &[id]).await?,
        [json!({ "id": id, "state": "done", "code": null, "ingested": true, "name": NAME, "copied_as": NAME })]
    );
    assert_eq!((file_names(&target), std::fs::read(target.join(NAME))?), (vec![NAME.to_string()], b"MXF 1".to_vec()));
    assert!(!file.exists() && file.parent().unwrap().join("Ingested").join(NAME).exists());
    let (_, one) = app.send("GET", &format!("/api/jobs/{id}"), &app.mcr_token, None).await?;
    assert!(one.to_string().contains("\"ingest_copy_state\":\"done\"") && !one.to_string().contains("ingest_copy_to"), "{one}");
    let (status, json) = press("").await?;
    assert_eq!((status, json["error"]["code"].as_str()), (StatusCode::CONFLICT, Some("ALREADY")), "{json}");

    let (status, json) = app.send("POST", &format!("/api/jobs/{id}/uningested"), &app.mcr_token, None).await?;
    assert_eq!((status, json), (StatusCode::OK, json!({ "status": "ok", "kind": "moved_back", "at": NAME, "copied": true })));
    std::fs::remove_file(target.join(NAME))?;
    let (status, json) = press("").await?;
    assert_eq!((status, json["error"]["code"].as_str()), (StatusCode::CONFLICT, Some("ALREADY_COPIED")), "{json}");
    assert_eq!(json["name"], NAME, "not at the top level: {json}");
    assert!(json["at"].as_str().is_some_and(|t| chrono::DateTime::parse_from_rfc3339(t).is_ok()), "{json}");
    assert!(file_names(&target).is_empty());
    let (status, _) = press("&again=1").await?;
    assert_eq!(status, StatusCode::ACCEPTED);
    copies_ended(&app, &[id]).await?;
    assert_eq!(file_names(&target), [NAME]);

    let (status, _) = app.send("GET", "/api/jobs/ingest-state?ids=1,x", &app.mcr_token, None).await?;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let many = vec!["1"; 201].join(",");
    let (status, _) = app.send("GET", &format!("/api/jobs/ingest-state?ids={many}"), &app.mcr_token, None).await?;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    Ok(())
}

/// A mail of three videos with one gone from its folder: two are copied, the
/// third is told, with its file's name, and stays unmarked. Negative controls:
/// answer `Missing` with a mark in `ingest_copy::check` → the third is marked;
/// drop the look-up of the name in `press_mail` → it has none.
#[tokio::test]
async fn a_mail_copies_what_is_there_and_says_what_is_missing() -> Result<()> {
    let (app, _dir, wf, target) = copy_app()?;
    let key = "<copy@example.gr>";
    let mut jobs = Vec::new();
    for n in 1..=3 {
        jobs.push(delivered_job(&app, &wf, n, Some(key), None)?);
    }
    std::fs::remove_file(&jobs[1].1)?;
    app.repo.record_processed_mail(&omni_core::models::ProcessedMail {
        internet_message_id: key.into(),
        outcome: "JOBS".into(),
        from_address: Some("a.annou@example.gr".into()),
        subject: Some("ΘΕΜΑΤΑ".into()),
        received_at: Some(chrono::Utc::now()),
        ..Default::default()
    })?;
    let ids: Vec<i64> = jobs.iter().map(|j| j.0).collect();
    let (status, json) =
        app.send("POST", "/api/mails/ingested", &app.mcr_token, Some(json!({ "key": key, "mode": "copy" }))).await?;
    assert_eq!(status, StatusCode::OK, "{json}");
    let kinds: Vec<_> = json["jobs"].as_array().unwrap().iter().map(|j| (j["id"].as_i64(), j["kind"].as_str(), j["code"].as_str())).collect();
    assert_eq!(kinds, [(Some(ids[0]), Some("started"), None), (Some(ids[1]), None, Some("MISSING")), (Some(ids[2]), Some("started"), None)]);
    assert_eq!(json["jobs"][1]["name"], "2_ANNA_INGEST.mxf", "a refused video without its name: {json}");
    copies_ended(&app, &ids).await?;
    assert_eq!(file_names(&target), ["1_ANNA_INGEST.mxf", "3_ANNA_INGEST.mxf"]);
    let marked: Vec<bool> = ids.iter().map(|id| app.repo.get_job(*id).unwrap().unwrap().ingested_at.is_some()).collect();
    assert_eq!(marked, [true, false, true]);
    let (_, list) = app.send("GET", "/api/mails?filter=all", &app.mcr_token, None).await?;
    let entry = list["entries"].as_array().unwrap().iter().find(|e| e["key"] == key).unwrap().clone();
    assert_eq!(entry["jobs"][0]["ingest_copy_state"], "done", "{entry}");
    Ok(())
}

/// The name was taken in Dalet: the desk is told the one the copy got, as a
/// name and never as a path, and only while the copy counts as done.
#[tokio::test]
async fn the_desk_is_told_the_name_the_copy_got() -> Result<()> {
    let (app, _dir, wf, target) = copy_app()?;
    let (id, _) = delivered_job(&app, &wf, 1, None, None)?;
    std::fs::write(target.join("1_ANNA_INGEST.mxf"), b"another clip")?;
    let (status, _) = app.send("POST", &format!("/api/jobs/{id}/ingested?mode=copy"), &app.mcr_token, None).await?;
    assert_eq!(status, StatusCode::ACCEPTED);
    let ended = copies_ended(&app, &[id]).await?;
    assert_eq!(
        ended,
        [json!({ "id": id, "state": "done", "code": null, "ingested": true, "name": "1_ANNA_INGEST.mxf", "copied_as": "1_ANNA_INGEST_2.mxf" })]
    );
    let (status, _) = app.send("POST", &format!("/api/jobs/{id}/uningested"), &app.mcr_token, None).await?;
    assert_eq!(status, StatusCode::OK);
    let ended = copies_ended(&app, &[id]).await?;
    assert_eq!((ended[0]["state"].as_str(), &ended[0]["copied_as"]), (Some("undone"), &Value::Null));
    Ok(())
}

/// A failed copy is told to the desk with its code; a folder that is wrong
/// in the settings refuses the press; the journalist sees none of it.
#[tokio::test]
async fn a_failed_copy_and_a_wrong_folder_are_told_and_the_journalist_sees_nothing() -> Result<()> {
    let (app, _dir, wf, target) = copy_app()?;
    let reporter = app.repo.get_user_by_email("reporter@example.gr")?.unwrap();
    let (id, file) = delivered_job(&app, &wf, 1, None, Some(reporter.id))?;
    std::fs::remove_dir(&target)?;
    let (status, _) = app.send("POST", &format!("/api/jobs/{id}/ingested?mode=copy"), &app.mcr_token, None).await?;
    assert_eq!(status, StatusCode::ACCEPTED);
    let ended = copies_ended(&app, &[id]).await?;
    assert_eq!((ended[0]["state"].as_str(), ended[0]["code"].as_str(), ended[0]["ingested"].as_bool()), (Some("failed"), Some("NO_FOLDER"), Some(false)));
    assert!(ended[0]["copied_as"].is_null(), "{ended:?}");
    assert!(file.exists() && !target.exists());
    let (_, json) = app.send("GET", "/api/jobs/mine", &app.user_token, None).await?;
    let job = json["jobs"].as_array().unwrap().iter().find(|j| j["id"] == id).unwrap().clone();
    assert!(!job.to_string().contains("ingest_copy"), "the journalist sees the copy: {job}");

    let inside = wf.join("dalet").to_string_lossy().into_owned();
    let watch = wf.to_string_lossy().into_owned();
    let app = App::with_config(|c| {
        c.watchfolder_path = watch;
        c.experimental.ingest_copy_enabled = true;
        c.experimental.ingest_copy_path = inside;
    })?;
    let (id, file) = delivered_job(&app, &wf, 2, None, None)?;
    let (status, json) = app.send("POST", &format!("/api/jobs/{id}/ingested?mode=copy"), &app.mcr_token, None).await?;
    assert_eq!((status, json["error"]["code"].as_str()), (StatusCode::CONFLICT, Some("COPY_FOLDER")), "{json}");
    assert!(file.exists());
    Ok(())
}

// ---- P22.1: recommended dismissals and suggested ignore rules ----

/// A mail the watcher read, from outside, with nothing to download.
fn advised_mail(app: &App, key: &str, from: &str, bulk: bool) -> Result<()> {
    app.repo.record_processed_mail(&omni_core::models::ProcessedMail {
        internet_message_id: key.into(),
        outcome: "NO_LINKS".into(),
        from_address: Some(from.into()),
        from_name: Some("Casino News".into()),
        subject: Some("Προσφορές".into()),
        jobs_json: "[]".into(),
        received_at: Some(chrono::Utc::now()),
        body_text: Some("Νέα της εβδομάδας".into()),
        parse_json: Some(
            json!({ "journalist": "MCR", "how": "unresolved", "outcome": "NO_LINKS", "unread_offers": 0, "bulk": bulk, "asks": false })
                .to_string(),
        ),
        ..Default::default()
    })
}

/// The page shows two mails as sure; one gets a job before the button is
/// pressed: only the other goes. An unsure one is never in a batch.
#[tokio::test]
async fn dismissing_the_recommended_leaves_a_mail_whose_advice_changed() -> Result<()> {
    let app = App::new()?;
    app.repo.save_journalist("GEORGIOU", "Eleni Georgiou", &["e.georgiou@station.example".into()], 0)?;
    let (sure, changed, unsure) = ("<sure@example.gr>", "<changed@example.gr>", "<unsure@example.gr>");
    advised_mail(&app, sure, "a@casino.example", true)?;
    advised_mail(&app, changed, "b@casino.example", true)?;
    advised_mail(&app, unsure, "c@press.example", false)?;
    let (_, list) = app.send("GET", "/api/mails", &app.mcr_token, None).await?;
    let advice = |list: &Value, key: &str| list["entries"].as_array().unwrap().iter().find(|e| e["key"] == key).unwrap()["advice"].clone();
    for key in [sure, changed] {
        assert_eq!(advice(&list, key), json!({ "code": "bulk", "sure": true }), "{list}");
    }
    assert_eq!(advice(&list, unsure), json!({ "code": "outside_no_link", "sure": false }));
    assert_eq!(list["sections"], json!({ "needs": 0, "ask": 0, "active": 0, "ready": 0, "finished": 0, "novideo": 3 }));
    assert_eq!((list["pages"].as_u64(), list["entries"][0]["today"].as_bool()), (Some(1), Some(true)));

    let mut j = omni_core::models::NewJob::new("https://example.gr/late", "1_MCR_LATE", "MCR");
    j.email_message_id = Some(changed.into());
    let id = app.repo.enqueue(&j, omni_core::repository::DEFAULT_DEDUP_WINDOW_HOURS)?.job_id();

    let body = json!({ "keys": [sure, changed, unsure] });
    let (status, json) = app.send("POST", "/api/mails/dismiss-advised", &app.mcr_token, Some(body)).await?;
    assert_eq!(status, StatusCode::OK, "{json}");
    assert_eq!((&json["done"], &json["skipped"], &json["suggestion"]), (&json!([sure]), &json!([changed, unsure]), &Value::Null), "{json}");
    assert!(app.repo.mail_archived_at(changed)?.is_none());
    assert_eq!(app.repo.get_job(id)?.unwrap().status, JobStatus::Pending);

    // Its row says who and how; the batch restore takes it back.
    let (_, archived) = app.send("GET", "/api/mails?filter=archived", &app.mcr_token, None).await?;
    let d = &archived["entries"][0]["dismissed"];
    assert_eq!((d["advised"].as_bool(), d["code"].as_str(), d["at"].is_string()), (Some(true), Some("bulk"), true), "{archived}");
    assert!(d["by"].as_str().unwrap().contains("desk@example.gr"));
    let (status, _) = app.send("POST", "/api/mails/unarchive-batch", &app.mcr_token, Some(json!({ "keys": [sure] }))).await?;
    assert_eq!(status, StatusCode::OK);
    assert!(app.repo.mail_dismissals_since(chrono::Utc::now() - chrono::Duration::days(1))?.is_empty());

    let many: Vec<String> = (0..201).map(|n| format!("<{n}@x>")).collect();
    let (status, _) = app.send("POST", "/api/mails/dismiss-advised", &app.mcr_token, Some(json!({ "keys": many }))).await?;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    Ok(())
}

/// Three dismissals of one sender suggest a rule; «Όχι» hides it; making the
/// rule by the existing route removes it. Nothing makes a rule by itself.
#[tokio::test]
async fn the_third_dismissal_suggests_a_rule_that_is_declined_or_made() -> Result<()> {
    let app = App::new()?;
    app.repo.save_journalist("GEORGIOU", "Eleni Georgiou", &["e.georgiou@station.example".into()], 0)?;
    let rules = app.repo.list_mail_ignore_rules()?.len();
    let mut last = Value::Null;
    for (sender, n) in [("a@casino.example", 3), ("b@casino.example", 3)] {
        for i in 0..n {
            let key = format!("<{i}-{sender}>");
            advised_mail(&app, &key, sender, false)?;
            let (status, json) =
                app.send("POST", "/api/mails/archive", &app.mcr_token, Some(json!({ "key": key, "advised": i == 1 }))).await?;
            assert_eq!(status, StatusCode::OK, "{json}");
            assert_eq!(json["suggestion"].is_null(), i < 2, "dismissal {i} of {sender}: {json}");
            last = json["suggestion"].clone();
        }
    }
    assert_eq!(
        last,
        json!({ "sender": "b@casino.example", "sender_name": "Casino News", "phrase": null, "dismissed": 3, "seen": 3, "last_key": "<2-b@casino.example>" })
    );
    let hows: Vec<String> =
        app.repo.mail_dismissals_since(chrono::Utc::now() - chrono::Duration::days(1))?.into_iter().map(|d| d.how).collect();
    assert_eq!(hows, ["manual", "advised", "manual", "manual", "advised", "manual"]);
    assert_eq!(app.repo.list_mail_ignore_rules()?.len(), rules, "a suggestion made a rule");

    let list = || async {
        let (status, json) = app.send("GET", "/api/mails/suggestions", &app.mcr_token, None).await?;
        assert_eq!(status, StatusCode::OK, "{json}");
        anyhow::Ok(json["suggestions"].as_array().unwrap().iter().map(|s| s["sender"].as_str().unwrap().to_string()).collect::<Vec<_>>())
    };
    assert_eq!(list().await?, ["b@casino.example", "a@casino.example"]);
    let (status, _) =
        app.send("POST", "/api/mails/suggestions/decline", &app.mcr_token, Some(json!({ "sender": "a@casino.example", "phrase": null }))).await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(list().await?, ["b@casino.example"]);
    let (status, json) = app
        .send("POST", "/api/mails/ignore-rule", &app.mcr_token, Some(json!({ "key": last["last_key"], "whole_domain": false, "quick": true })))
        .await?;
    assert_eq!(status, StatusCode::OK, "{json}");
    assert!(list().await?.is_empty());
    let (status, _) = app.send("POST", "/api/mails/suggestions/decline", &app.mcr_token, Some(json!({ "sender": "x" }))).await?;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    Ok(())
}

/// The new posts need the panel's marker as every other.
#[tokio::test]
async fn the_dismissal_routes_are_behind_the_csrf_guard() -> Result<()> {
    let app = App::new()?;
    for (uri, body) in [
        ("/api/mails/dismiss-advised", json!({ "keys": [] })),
        ("/api/mails/suggestions/decline", json!({ "sender": "a@casino.example" })),
    ] {
        let req = Request::builder()
            .method("POST")
            .uri(uri)
            .header("cookie", format!("omni_session={}", app.mcr_token))
            .header("host", "mcr.local")
            .header("origin", "https://evil.example")
            .header("content-type", "application/json")
            .body(Body::from(body.to_string()))?;
        let res = app.router.clone().layer(MockConnectInfo(PEER.parse::<SocketAddr>().unwrap())).oneshot(req).await?;
        assert_eq!(res.status(), StatusCode::FORBIDDEN, "{uri}");
        let (status, json) = app.send("POST", uri, &app.mcr_token, Some(body)).await?;
        assert_eq!(status, StatusCode::OK, "{uri}: {json}");
    }
    Ok(())
}

// ---- a player's video delivered without approval, and why a video waits (P28.2) ----

#[tokio::test]
async fn wrong_video_on_a_players_delivery_rejects_the_player_and_the_list_shows_it() -> Result<()> {
    const PLAYER: &str = "player.example-video.test";
    let app = App::new()?;
    let new = omni_core::models::NewJob::new("https://news.example/story-1", "1_NIKOLAOU_AUTO", "NIKOLAOU");
    let id = app.repo.enqueue(&new, omni_core::repository::DEFAULT_DEDUP_WINDOW_HOURS)?.job_id();
    app.repo.lease_job("test-worker", 180)?.expect("pending job leases");
    assert!(app.repo.set_auto_player(id, "test-worker", PLAYER)?);
    assert!(app.repo.finish(id, "test-worker", JobStatus::Completed, None, None, Some("watch/1.mxf"))?);

    let card = |wrong: bool| json!({"auto_delivered": true, "by": "player", "recipe_approvals": null, "source_host": PLAYER, "wrong_video": wrong});
    let (_, one) = app.send("GET", &format!("/api/jobs/{id}"), &app.mcr_token, None).await?;
    assert_eq!(one["job"]["repair"], card(false), "{one}");
    let (_, list) = app.send("GET", "/api/jobs?view=completed", &app.mcr_token, None).await?;
    assert_eq!(list["jobs"][0]["repair"], card(false), "{list}");

    for already in [false, true] {
        let (status, json) = app.send("POST", &format!("/api/jobs/{id}/wrong-video"), &app.mcr_token, None).await?;
        assert_eq!((status, json["already"].clone()), (StatusCode::OK, json!(already)), "{json}");
        assert_eq!(app.repo.player_host_approved(PLAYER)?, Some(false));
        assert_eq!(app.repo.list_player_hosts()?[0].rejections, 1);
    }
    let (_, one) = app.send("GET", &format!("/api/jobs/{id}"), &app.mcr_token, None).await?;
    assert_eq!(one["job"]["repair"], card(true), "{one}");
    Ok(())
}

#[tokio::test]
async fn a_held_video_says_why_it_waits() -> Result<()> {
    let app = App::new()?;
    let id = held_job(&app, 1)?;
    let (_, json) = app.send("GET", &format!("/api/jobs/{id}"), &app.mcr_token, None).await?;
    assert!(json["job"]["held"].as_object().unwrap().contains_key("why") && json["job"]["held"]["why"].is_null(), "an old hold: {json}");
    rusqlite::Connection::open(app._dir.path().join("omni.db"))?.execute("UPDATE held_outputs SET why = 'no_id' WHERE job_id = ?", [id])?;
    let (_, json) = app.send("GET", &format!("/api/jobs/{id}"), &app.mcr_token, None).await?;
    assert_eq!(json["job"]["held"]["why"], "no_id", "{json}");
    Ok(())
}
