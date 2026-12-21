//! P17.32: the Email tab's entries are built once and shared by every desk and
//! by the settlement poll, at most [`omni_web::inbox_cache::FRESH`] old, and a
//! desk's own mail action shows on its next read.
//!
//! All names and addresses are invented (the repository is public).

use anyhow::Result;
use axum::body::Body;
use axum::extract::connect_info::MockConnectInfo;
use axum::http::{Request, StatusCode};
use chrono::{Duration as Days, Utc};
use http_body_util::BodyExt;
use serde_json::{json, Value};
use std::net::SocketAddr;
use std::time::Duration;
use tempfile::TempDir;
use tower::ServiceExt;

use omni_core::config::AppConfig;
use omni_core::models::{JobStatus, NewJob, ProcessedMail, UserRole};
use omni_core::repository::{Repository, DEFAULT_DEDUP_WINDOW_HOURS};
use omni_email::inbox::{self, InboxFilter};
use omni_web::inbox_cache::InboxCache;
use omni_web::server::WebServer;
use omni_web::state::AppState;

struct App {
    router: axum::Router,
    repo: Repository,
    cache: InboxCache,
    token: String,
    _dir: TempDir,
}

impl App {
    fn new(fresh: Duration) -> Result<Self> {
        let dir = TempDir::new()?;
        let repo = Repository::new(dir.path().join("omni.db"))?;
        let id = repo.create_user("desk@example.gr", "correct-horse-battery", UserRole::OpenMcr, "MCR Desk", None)?;
        let token = omni_core::auth::generate_session_token();
        repo.create_session(id, &token, 1)?;
        let mut state = AppState::new(repo.clone(), AppConfig::default(), dir.path().join("config.json"))
            .with_temp_dir(dir.path().join("temp"));
        state.inbox = InboxCache::new().with_fresh(fresh);
        let cache = state.inbox.clone();
        Ok(Self { router: WebServer::build_router(state), repo, cache, token, _dir: dir })
    }

    async fn send(&self, method: &str, uri: &str, body: Option<Value>) -> Result<(StatusCode, Value)> {
        let mut builder = Request::builder()
            .method(method)
            .uri(uri)
            .header("cookie", format!("omni_session={}", self.token))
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
            .layer(MockConnectInfo("127.0.0.1:50000".parse::<SocketAddr>().unwrap()))
            .oneshot(builder.body(body)?)
            .await?;
        let status = res.status();
        let bytes = res.into_body().collect().await?.to_bytes();
        Ok((status, serde_json::from_slice(&bytes).unwrap_or(Value::Null)))
    }

    async fn get(&self, uri: &str) -> Result<Value> {
        let (status, body) = self.send("GET", uri, None).await?;
        assert_eq!(status, StatusCode::OK, "{uri}: {body}");
        Ok(body)
    }
}

/// A handled mail `minutes_ago` with one job per `(url, status)`, and `body` as its text.
fn mail(repo: &Repository, key: &str, subject: &str, minutes_ago: i64, body: &str, jobs: &[(&str, JobStatus)]) -> Vec<i64> {
    let mut ids = Vec::new();
    let mut records = Vec::new();
    for (i, (url, status)) in jobs.iter().enumerate() {
        let index = (i + 1).to_string();
        let slug = format!("{index}_GEORGIOU_SEISMOS");
        let mut new = NewJob::new(*url, slug.clone(), "GEORGIOU");
        new.keyword = "SEISMOS".into();
        new.index_str = index.clone();
        new.email_message_id = Some(key.into());
        let result = repo.enqueue(&new, DEFAULT_DEDUP_WINDOW_HOURS).unwrap();
        if *status != JobStatus::Pending {
            repo.update_job_status(result.job_id(), *status, None, None, None).unwrap();
        }
        records.push(json!({ "index_str": index, "slug": slug, "url": url, "status": "PENDING", "result": result }));
        ids.push(result.job_id());
    }
    repo.record_processed_mail(&ProcessedMail {
        internet_message_id: key.into(),
        source_id: Some("AAMk-cache".into()),
        outcome: if jobs.is_empty() { "NO_LINKS".into() } else { "JOBS".into() },
        from_address: Some("e.georgiou@example.gr".into()),
        from_name: Some("Ελένη Γεωργίου".into()),
        subject: Some(subject.into()),
        jobs_json: Value::Array(records).to_string(),
        received_at: Some(Utc::now() - Days::minutes(minutes_ago)),
        body_text: Some(body.into()),
        parse_json: Some(
            json!({ "journalist": "GEORGIOU", "how": "sender", "outcome": "JOBS",
                    "sections": [{ "index_str": "1", "keyword": "SEISMOS" }] })
            .to_string(),
        ),
        ..Default::default()
    })
    .unwrap();
    ids
}

/// The entries a build from `days` ago gives, read straight from the repository.
fn direct(repo: &Repository, days: i64) -> Vec<inbox::Entry> {
    let since = Utc::now() - Days::days(days);
    let mails = repo.inbox_mail_rows(since).unwrap();
    let extra = inbox::referenced_job_ids(&mails);
    let jobs = repo.inbox_job_rows(since - Days::days(1), &extra).unwrap();
    // The app's parser settings (AppConfig::default()), as the route reads them.
    inbox::entries(mails, jobs, since, &AppConfig::default().parser)
}

fn q(key: &str) -> String {
    key.replace('<', "%3C").replace('>', "%3E").replace('@', "%40")
}

#[tokio::test]
async fn two_quick_calls_build_once() -> Result<()> {
    let app = App::new(Duration::from_secs(60))?;
    mail(&app.repo, "<c1@example.gr>", "ΣΕΙΣΜΟΣ", 5, "https://youtu.be/cache0001", &[("https://youtu.be/cache0001", JobStatus::Pending)]);
    let first = app.get("/api/mails").await?;
    let second = app.get("/api/mails").await?;
    assert_eq!(first, second);
    assert_eq!(first["entries"][0]["key"], "<c1@example.gr>");
    assert_eq!(app.cache.builds(), 1, "the second call built the list again");
    Ok(())
}

#[tokio::test]
async fn concurrent_calls_build_once() -> Result<()> {
    let app = App::new(Duration::from_secs(60))?;
    mail(&app.repo, "<c2@example.gr>", "ΣΕΙΣΜΟΣ", 5, "https://youtu.be/cache0002", &[("https://youtu.be/cache0002", JobStatus::Pending)]);
    let (a, b) = tokio::join!(app.get("/api/mails"), app.get("/api/mails/settled"));
    assert_eq!(a?["entries"][0]["key"], "<c2@example.gr>");
    assert_eq!(b?["entries"][0]["id"], "mail:<c2@example.gr>");
    assert_eq!(app.cache.builds(), 1, "two callers at once built twice");
    Ok(())
}

#[tokio::test]
async fn a_job_change_shows_after_the_limit() -> Result<()> {
    let fresh = Duration::from_millis(500);
    let app = App::new(fresh)?;
    let ids = mail(&app.repo, "<c3@example.gr>", "ΣΕΙΣΜΟΣ", 5, "https://youtu.be/cache0003", &[("https://youtu.be/cache0003", JobStatus::Pending)]);
    let before = app.get("/api/mails").await?;
    assert_eq!(before["entries"][0]["jobs"][0]["status"], "PENDING");

    app.repo.update_job_status(ids[0], JobStatus::Completed, None, None, None)?;
    // Within the limit the shared build is served: the cache is in use.
    let cached = app.get("/api/mails").await?;
    assert_eq!(cached["entries"][0]["jobs"][0]["status"], "PENDING", "{cached}");

    tokio::time::sleep(fresh + Duration::from_millis(100)).await;
    let after = app.get("/api/mails").await?;
    assert_eq!(after["entries"][0]["jobs"][0]["status"], "COMPLETED", "a build older than the limit was served: {after}");
    assert_eq!(app.cache.builds(), 2);
    Ok(())
}

#[tokio::test]
async fn a_desk_action_is_seen_at_once() -> Result<()> {
    let app = App::new(Duration::from_secs(60))?;
    let body = "1. ΣΕΙΣΜΟΣ\nhttps://youtu.be/cache0004\nΔείτε και https://www.portal-news.example/c4";
    mail(&app.repo, "<c4@example.gr>", "ΣΕΙΣΜΟΣ", 5, body, &[("https://youtu.be/cache0004", JobStatus::Pending)]);
    let before = app.get("/api/mails").await?;
    assert_eq!(before["entries"][0]["jobs"].as_array().map(Vec::len), Some(1));

    let (status, queued) = app
        .send("POST", "/api/mails/queue-link", Some(json!({ "key": "<c4@example.gr>", "url": "https://www.portal-news.example/c4" })))
        .await?;
    assert_eq!(status, StatusCode::OK, "{queued}");
    let after = app.get("/api/mails").await?;
    assert_eq!(after["entries"][0]["jobs"].as_array().map(Vec::len), Some(2), "the desk's own action is not shown: {after}");
    assert_eq!(after["entries"][0]["jobs"][1]["id"], queued["job_id"]);
    assert_eq!(app.cache.builds(), 2);
    Ok(())
}

#[tokio::test]
async fn the_list_is_the_same_as_before() -> Result<()> {
    let app = App::new(Duration::from_secs(60))?;
    let r = &app.repo;
    mail(r, "<a1@example.gr>", "ΣΕΙΣΜΟΣ ΗΡΑΚΛΕΙΟ", 10, "https://youtu.be/same00001", &[("https://youtu.be/same00001", JobStatus::Pending)]);
    mail(r, "<a2@example.gr>", "Λιμάνι Χανίων", 60, "https://youtu.be/same00002", &[("https://youtu.be/same00002", JobStatus::Completed)]);
    mail(
        r,
        "<a3@example.gr>",
        "Πλημμύρα",
        120,
        "https://youtu.be/same00003",
        &[("https://youtu.be/same00003", JobStatus::Failed), ("https://youtu.be/same00004", JobStatus::Completed)],
    );
    mail(r, "<a4@example.gr>", "Χωρίς σύνδεσμο", 180, "Καλησπέρα", &[]);
    mail(r, "<a5@example.gr>", "Συνέντευξη", 60 * 24 * 3, "https://youtu.be/same00005", &[("https://youtu.be/same00005", JobStatus::RequiresReview)]);
    for n in 0..4 {
        mail(r, &format!("<b{n}@example.gr>"), "Αγώνας", 60 * 24 * 10 + n, "x", &[(&format!("https://youtu.be/same0010{n}"), JobStatus::Pending)]);
    }
    // Older than the 30-day window: not listed.
    mail(r, "<old@example.gr>", "Παλιό", 60 * 24 * 40, "x", &[]);
    // A link added by hand.
    r.enqueue(&NewJob::new("https://www.portal-news.example/manual", "1_MCR_KAIROS", "MCR"), DEFAULT_DEDUP_WINDOW_HOURS)?;

    let entries = direct(r, 30);
    assert_eq!(entries.len(), 10);
    type Case<'a> = (String, InboxFilter, &'a str, usize, usize, Option<String>);
    let cases: Vec<Case> = vec![
        ("/api/mails".into(), InboxFilter::All, "", 1, 20, None),
        ("/api/mails?filter=active".into(), InboxFilter::Active, "", 1, 20, None),
        ("/api/mails?filter=attention".into(), InboxFilter::Attention, "", 1, 20, None),
        ("/api/mails?filter=done".into(), InboxFilter::Done, "", 1, 20, None),
        ("/api/mails?filter=empty".into(), InboxFilter::Empty, "", 1, 20, None),
        ("/api/mails?q=seismos".into(), InboxFilter::All, "seismos", 1, 20, None),
        ("/api/mails?per_page=3&page=2".into(), InboxFilter::All, "", 2, 3, None),
        (format!("/api/mails?per_page=3&focus=mail%3A{}", q("<b2@example.gr>")), InboxFilter::All, "", 1, 3, Some("mail:<b2@example.gr>".into())),
    ];
    for (uri, filter, search, page, per_page, focus) in cases {
        let got = app.get(&uri).await?;
        let today = omni_core::timestamps::desk_today_since(Utc::now());
        let want = inbox::page_with_focus(entries.clone(), filter, search, page, per_page, focus.as_deref(), today);
        let want = json!({
            "entries": serde_json::to_value(&want.entries)?,
            "total": want.total,
            "page": want.page,
            "per_page": want.per_page,
            "pages": want.pages,
            "sections": serde_json::to_value(&want.sections)?,
            "counts": serde_json::to_value(&want.counts)?,
            "job_counts": got["job_counts"],
            "window_days": 30,
        });
        assert_eq!(serde_json::to_string(&got)?, serde_json::to_string(&want)?, "{uri}");
    }
    // P19.2: each entry carries how many of its links its view offers; this summary is stored
    // without the offer count: unknown, never folded, nothing claimed (the quiet count).
    let empty = app.get("/api/mails?filter=empty").await?;
    assert_eq!(empty["entries"][0]["key"], "<a4@example.gr>");
    assert_eq!((&empty["entries"][0]["open_links"], &empty["entries"][0]["other_links"]), (&json!(0), &json!(1)), "{empty}");
    assert_eq!(app.cache.builds(), 1);
    Ok(())
}

#[tokio::test]
async fn settlements_read_the_shared_build() -> Result<()> {
    let app = App::new(Duration::from_secs(60))?;
    let r = &app.repo;
    mail(r, "<s1@example.gr>", "ΣΕΙΣΜΟΣ", 10, "https://youtu.be/sett0001", &[("https://youtu.be/sett0001", JobStatus::Completed)]);
    mail(r, "<s2@example.gr>", "Λιμάνι", 30, "https://youtu.be/sett0002", &[("https://youtu.be/sett0002", JobStatus::Pending)]);
    // Listed, but older than the two days the chime looks at.
    mail(r, "<s3@example.gr>", "Παλιό", 60 * 24 * 5, "https://youtu.be/sett0003", &[("https://youtu.be/sett0003", JobStatus::Completed)]);
    // P19.7a: yesterday's mail is still in play (its «ready» chime), but not today's.
    mail(r, "<s4@example.gr>", "Χθεσινό", 60 * 30, "https://youtu.be/sett0004", &[("https://youtu.be/sett0004", JobStatus::Completed)]);
    // Yesterday's mail whose failed video MCR retried now and that failed again: today's.
    let retried = mail(r, "<s5@example.gr>", "Ξανά", 60 * 30, "https://youtu.be/sett0005", &[("https://youtu.be/sett0005", JobStatus::Failed)]);
    assert!(r.retry_job(retried[0], None)?);
    r.update_job_status(retried[0], JobStatus::Failed, None, None, None)?;

    app.get("/api/mails").await?;
    let got = app.get("/api/mails/settled").await?;
    assert_eq!(app.cache.builds(), 1, "the settlements built a list of their own");
    let want = inbox::settlements(&direct(r, 30), Utc::now() - Days::days(2));
    assert_eq!(want.len(), 4);
    assert_eq!(got, json!({ "entries": serde_json::to_value(&want)? }));
    let today = |id: &str| {
        got["entries"].as_array().unwrap().iter().find(|e| e["id"] == id).unwrap_or_else(|| panic!("{id} not settled: {got}"))["today"].clone()
    };
    assert_eq!(today("mail:<s1@example.gr>"), json!(true), "a mail received now");
    assert_eq!(today("mail:<s4@example.gr>"), json!(false), "yesterday's mail is not today's");
    assert_eq!(today("mail:<s5@example.gr>"), json!(true), "retried by MCR today: today's");
    Ok(())
}
