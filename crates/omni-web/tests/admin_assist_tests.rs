//! The admin's assist journal routes (P18.30): the JSON view with its
//! filters and counts, and the CSV export. No mail key ever leaves; a cell
//! never becomes a spreadsheet formula. Who may call is in
//! `auth_matrix_tests.rs`.

use anyhow::Result;
use axum::body::Body;
use axum::extract::connect_info::MockConnectInfo;
use axum::http::{HeaderMap, Request, StatusCode};
use chrono::{Duration, Utc};
use http_body_util::BodyExt;
use serde_json::{json, Value};
use std::net::SocketAddr;
use tempfile::TempDir;
use tower::ServiceExt;

use omni_core::config::AppConfig;
use omni_core::models::{AssistJournalEntry, UserRole};
use omni_core::repository::Repository;
use omni_web::server::WebServer;
use omni_web::state::AppState;

const PEER: &str = "127.0.0.1:50000";

struct App {
    router: axum::Router,
    repo: Repository,
    admin: String,
    _dir: TempDir,
}

impl App {
    fn new() -> Result<Self> {
        let dir = TempDir::new()?;
        let repo = Repository::new(dir.path().join("omni.db"))?;
        let id = repo.create_user("it@example.gr", "correct-horse-battery", UserRole::Admin, "Administrator", None)?;
        let admin = omni_core::auth::generate_session_token();
        repo.create_session(id, &admin, 1)?;
        let state = AppState::new(repo.clone(), AppConfig::default(), dir.path().join("config.json"));
        Ok(Self { router: WebServer::build_router(state), repo, admin, _dir: dir })
    }

    async fn get(&self, uri: &str) -> Result<(StatusCode, HeaderMap, String)> {
        let req = Request::builder()
            .method("GET")
            .uri(uri)
            .header("cookie", format!("omni_session={}", self.admin))
            .header("host", "mcr.local")
            .header("origin", "http://mcr.local")
            .header("x-omni-request", "1")
            .body(Body::empty())?;
        let res = self.router.clone().layer(MockConnectInfo(PEER.parse::<SocketAddr>().unwrap())).oneshot(req).await?;
        let status = res.status();
        let headers = res.headers().clone();
        let bytes = res.into_body().collect().await?.to_bytes();
        Ok((status, headers, String::from_utf8(bytes.to_vec())?))
    }

    async fn json(&self, uri: &str) -> Result<(StatusCode, Value)> {
        let (status, _, body) = self.get(uri).await?;
        Ok((status, serde_json::from_str(&body).unwrap_or(Value::Null)))
    }
}

fn entry(triggers: &[&str], call: &str, journalist: Option<&str>, word: Option<&str>) -> AssistJournalEntry {
    AssistJournalEntry {
        triggers: triggers.iter().map(|t| t.to_string()).collect(),
        rules_how: Some("sender".into()),
        rules_journalist: Some("PAPADAKI".into()),
        call_outcome: call.into(),
        journalist_outcome: journalist.map(str::to_string),
        llm_journalist: None,
        keywords_set: 0,
        rejected: 0,
        latency_ms: None,
        for_word: word.map(str::to_string),
        usage: None,
    }
}

#[tokio::test]
async fn the_csv_has_a_bom_a_header_no_mail_key_and_no_formula() -> Result<()> {
    let app = App::new()?;
    let mut e = entry(&["open_for", "group"], "ok", Some("accepted"), Some("ΚΑΛΟΓΕΡΑΚΗ"));
    // A surname may hold a dash, so the guard is reachable through a stored value.
    e.rules_journalist = Some("-SUM1".into());
    e.latency_ms = Some(812);
    app.repo.record_assist_journal("<csvkey1@example.test>", &e, Utc::now())?;

    let (status, headers, body) = app.get("/api/admin/assist-journal.csv").await?;
    assert_eq!(status, StatusCode::OK);
    assert!(headers["content-type"].to_str()?.starts_with("text/csv"), "{headers:?}");
    assert!(headers["content-disposition"].to_str()?.starts_with("attachment; filename=\"assist-journal-"), "{headers:?}");
    assert_eq!(headers["cache-control"], "no-store");
    assert!(body.starts_with('\u{feff}'), "no BOM");
    let mut lines = body.trim_start_matches('\u{feff}').lines();
    assert_eq!(
        lines.next(),
        Some("id,recorded_at,triggers,rules_how,rules_journalist,call_outcome,journalist_outcome,llm_journalist,keywords_set,rejected,latency_ms,for_word,mcr_renames,mcr_keyword_from,mcr_keyword_to,mcr_at")
    );
    let row = lines.next().expect("one row");
    assert!(row.contains(",'-SUM1,"), "{row}");
    assert!(row.contains(",group;open_for,"), "{row}");
    assert!(row.contains("ΚΑΛΟΓΕΡΑΚΗ") && row.contains(",812,"), "{row}");
    assert!(!body.contains("csvkey1"), "the mail key left: {body}");
    assert!(
        app.repo.get_recent_audit_logs(20)?.iter().any(|a| a.message == "Assist journal exported by it@example.gr (1 rows)"),
        "no audit row"
    );
    Ok(())
}

#[tokio::test]
async fn the_view_filters_clamps_and_counts_thirty_days() -> Result<()> {
    let app = App::new()?;
    let now = Utc::now();
    let r = &app.repo;
    r.record_assist_journal("<v1@example.test>", &entry(&["open_for"], "ok", Some("accepted"), Some("DEMETRIOU")), now)?;
    r.record_assist_journal("<v2@example.test>", &entry(&["open_for"], "timeout", None, Some("DEMETRIOU")), now)?;
    r.record_assist_journal("<v3@example.test>", &entry(&["group"], "disabled", None, Some("ALPHA")), now)?;
    r.record_assist_journal("<v4@example.test>", &entry(&["keyword_missing"], "ok", None, Some("BETA")), now)?;
    // Outside the 30 days: in the CSV, not in the card.
    r.record_assist_journal("<old@example.test>", &entry(&["group"], "ok", None, Some("OLDWORD")), now - Duration::days(31))?;

    let (status, v) = app.json("/api/admin/assist-journal").await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(v["days"], 30);
    assert_eq!(v["rows"].as_array().unwrap().len(), 4);
    let c = &v["counts"];
    assert_eq!(c["by_trigger"]["open_for"], 2);
    assert_eq!(c["by_trigger"]["group"], 1, "the 31-day-old row is not counted: {c}");
    assert_eq!(c["by_call"]["ok"], 2);
    assert_eq!(c["by_journalist_outcome"]["accepted"], 1);
    let words: Vec<(String, u64)> = c["by_word"]
        .as_array()
        .unwrap()
        .iter()
        .map(|w| (w["word"].as_str().unwrap().to_string(), w["n"].as_u64().unwrap()))
        .collect();
    assert_eq!(words, vec![("DEMETRIOU".into(), 2), ("ALPHA".into(), 1), ("BETA".into(), 1)]);
    assert!(c["latency_ms_median"].is_null());

    let (_, v) = app.json("/api/admin/assist-journal?trigger=open_for").await?;
    assert_eq!(v["rows"].as_array().unwrap().len(), 2);
    assert_eq!(v["counts"]["by_trigger"]["group"], 1, "the counts are not filtered");
    let (_, v) = app.json("/api/admin/assist-journal?outcome=accepted").await?;
    assert_eq!(v["rows"].as_array().unwrap().len(), 1);
    let (_, v) = app.json("/api/admin/assist-journal?outcome=disabled").await?;
    assert_eq!(v["rows"][0]["for_word"], "ALPHA");
    let (_, v) = app.json("/api/admin/assist-journal?trigger=").await?;
    assert_eq!(v["rows"].as_array().unwrap().len(), 4, "an empty filter is all");

    for bad in ["trigger=subject", "outcome=whatever", "trigger=OPEN_FOR"] {
        let (status, _) = app.json(&format!("/api/admin/assist-journal?{bad}")).await?;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{bad}");
    }

    let (_, v) = app.json("/api/admin/assist-journal?limit=0").await?;
    assert_eq!(v["rows"].as_array().unwrap().len(), 1);
    for i in 0..210 {
        r.record_assist_journal(&format!("<many{i}@example.test>"), &entry(&["group"], "ok", None, None), now)?;
    }
    let (_, v) = app.json("/api/admin/assist-journal?limit=999").await?;
    assert_eq!(v["rows"].as_array().unwrap().len(), 200);
    let (_, v) = app.json("/api/admin/assist-journal").await?;
    assert_eq!(v["rows"].as_array().unwrap().len(), 100);

    let (_, _, body) = app.get("/api/admin/assist-journal").await?;
    assert!(!body.contains("mail_key") && !body.contains("example.test"), "a mail key left");
    let (_, _, body) = app.get("/api/admin/assist-journal.csv").await?;
    assert!(body.contains("OLDWORD"), "the CSV has 90 days");
    assert!(!body.contains("example.test"), "a mail key left");
    Ok(())
}

/// P23.1: the card's usage, today and 30 days with today in them, and the
/// estimate only for a model whose prices are known.
#[tokio::test]
async fn the_card_adds_up_the_usage_and_estimates_the_cost_of_a_known_model() -> Result<()> {
    use omni_core::models::AssistUsage;
    let today = chrono::Local::now().date_naive();
    let day = |back: i64| (today - Duration::days(back)).format("%Y-%m-%d").to_string();
    for (model, today_usd, month_usd) in
        [("claude-haiku-5-5", json!(0.81), json!(1.62)), ("claude-haiku-5-5-20261001", json!(0.81), json!(1.62)), ("other", Value::Null, Value::Null)]
    {
        let dir = TempDir::new()?;
        let repo = Repository::new(dir.path().join("omni.db"))?;
        let id = repo.create_user("it@example.gr", "correct-horse-battery", UserRole::Admin, "Administrator", None)?;
        let admin = omni_core::auth::generate_session_token();
        repo.create_session(id, &admin, 1)?;
        let mut cfg = AppConfig::default();
        cfg.llm.model = model.into();
        let router = WebServer::build_router(AppState::new(repo.clone(), cfg, dir.path().join("config.json")));
        let app = App { router, repo, admin, _dir: dir };

        let million = AssistUsage { calls: 2, tokens_in: 1_000_000, tokens_cached: 1_000_000, tokens_cache_write: 1_000_000, tokens_out: 1_000_000 };
        for back in [0, 29, 30] {
            app.repo.add_assist_usage(&day(back), &million)?;
        }
        let (status, v) = app.json("/api/admin/assist-journal").await?;
        assert_eq!(status, StatusCode::OK);
        let u = &v["usage"];
        assert_eq!((&u["today"]["calls"], &u["last_30_days"]["calls"]), (&json!(2), &json!(4)), "{u}");
        assert_eq!(u["last_30_days"]["tokens_cache_write"], 2_000_000);
        assert_eq!((&u["today"]["cost_usd"], &u["last_30_days"]["cost_usd"]), (&today_usd, &month_usd), "{model}");
        assert_eq!(u["max_calls_per_day"], 300);
    }
    Ok(())
}
