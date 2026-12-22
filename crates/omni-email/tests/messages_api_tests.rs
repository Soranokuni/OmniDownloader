//! Anthropic's Messages API as the assist speaks it (P23.1), against a
//! scripted server on 127.0.0.1: the exact request, what counts as an answer,
//! the fields an older model refuses, the daily limit and the day's usage.
//! Names and addresses are invented.

use std::sync::{Arc, Mutex};

use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use chrono::{DateTime, Local, TimeZone, Utc};
use serde_json::{json, Value};

use omni_core::config::{AppConfig, LlmAuth, LlmConfig, LlmMode, ParserConfig};
use omni_core::models::{AssistJournalEntry, AssistUsage, Journalist};
use omni_core::repository::Repository;
use omni_email::assist::{interpret_counted, interpret_with_record, Assist, LiveAssist};
use omni_email::eml::EmlSource;
use omni_email::link_titles::TitleSource;
use omni_email::llm::{failure_kind, LlmClient, Usage};
use omni_email::mail::InboundMail;
use omni_email::watcher::EmailWatcher;

const KEY: &str = "test-key-7f3a";

#[derive(Default)]
struct Mock {
    /// Answers in turn (status, body); the last one repeats.
    answers: Vec<(u16, Value)>,
    requests: Vec<(HeaderMap, Value)>,
}

type Shared = Arc<Mutex<Mock>>;

async fn messages(State(mock): State<Shared>, headers: HeaderMap, Json(body): Json<Value>) -> Response {
    let mut m = mock.lock().unwrap();
    m.requests.push((headers, body));
    let at = (m.requests.len() - 1).min(m.answers.len() - 1);
    let (status, answer) = m.answers[at].clone();
    (StatusCode::from_u16(status).unwrap(), Json(answer)).into_response()
}

async fn models(headers: HeaderMap) -> Response {
    let sent = |n: &str| headers.get(n).and_then(|v| v.to_str().ok()).map(str::to_string);
    if sent("x-api-key").as_deref() != Some(KEY) || sent("anthropic-version").as_deref() != Some("2023-06-01") {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    Json(json!({ "data": [{ "type": "model", "id": "claude-haiku-5-5" }], "has_more": false })).into_response()
}

async fn start(answers: Vec<(u16, Value)>) -> (Shared, String) {
    let mock: Shared = Arc::new(Mutex::new(Mock { answers, ..Default::default() }));
    let app = Router::new().route("/v1/messages", post(messages)).route("/v1/models", get(models)).with_state(mock.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app.into_make_service()).await.unwrap() });
    (mock, format!("http://{addr}/v1"))
}

/// A Messages answer: `text` after a thinking block, with the four token counts.
fn said(text: &str) -> Value {
    json!({
        "type": "message", "role": "assistant", "stop_reason": "end_turn",
        "content": [
            { "type": "thinking", "thinking": "{\"word\": \"WRONG\"}", "signature": "s" },
            { "type": "text", "text": text }
        ],
        "usage": { "input_tokens": 120, "cache_read_input_tokens": 3000, "cache_creation_input_tokens": 40, "output_tokens": 25 }
    })
}

fn refused(message: &str) -> (u16, Value) {
    (400, json!({ "type": "error", "error": { "type": "invalid_request_error", "message": message } }))
}

fn client(base: &str) -> LlmClient {
    // `bearer` is what the Anthropic preset saved for the compatible address.
    let cfg = LlmConfig { timeout_secs: 10, auth: LlmAuth::Bearer, api_key: KEY.into(), ..LlmConfig::default() };
    LlmClient::from_settings(base, "claude-haiku-5-5", &cfg).with_messages_wire()
}

fn schema() -> Value {
    json!({"type":"object","properties":{"word":{"type":"string"}},"required":["word"],"additionalProperties":false})
}

#[tokio::test]
async fn the_request_is_the_messages_api_s_own() {
    let (m, base) = start(vec![(200, said(r#"{"word":"LIMANI"}"#))]).await;
    let c = client(&base);
    let (v, usage) = c.chat_json_usage("Answer JSON.", "ΛΙΜΑΝΙ", &schema(), 400).await.unwrap();
    assert_eq!(v["word"], "LIMANI", "the thinking block is not the answer");
    assert_eq!(usage, Usage { prompt_tokens: 120, completion_tokens: 25, cached_tokens: 3000, cache_write_tokens: 40 });

    let (headers, body) = m.lock().unwrap().requests[0].clone();
    assert_eq!(headers["x-api-key"], KEY);
    assert_eq!(headers["anthropic-version"], "2023-06-01");
    assert_eq!(headers["content-type"], "application/json");
    assert!(headers.get("authorization").is_none() && headers.get("api-key").is_none(), "the key goes one way only");
    // The whole body: no temperature, thinking, tools, stream or prefill.
    assert_eq!(
        body,
        json!({
            "model": "claude-haiku-5-5",
            "max_tokens": 2048,
            "system": [{ "type": "text", "text": "Answer JSON.", "cache_control": { "type": "ephemeral", "ttl": "1h" } }],
            "messages": [{ "role": "user", "content": "ΛΙΜΑΝΙ" }],
            "output_config": { "effort": "low", "format": { "type": "json_schema", "schema": schema() } }
        })
    );

    // A bigger budget is kept; a known effort is sent, an unknown one is `low`.
    client(&base).with_reasoning_effort(Some("medium".into())).chat_json("s", "u", &schema(), 6000).await.unwrap();
    client(&base).with_reasoning_effort(Some("none".into())).chat_json("s", "u", &schema(), 6000).await.unwrap();
    let reqs = m.lock().unwrap().requests.clone();
    assert_eq!((&reqs[1].1["max_tokens"], &reqs[1].1["output_config"]["effort"]), (&json!(6000), &json!("medium")));
    assert_eq!(reqs[2].1["output_config"]["effort"], "low");

    assert_eq!(c.list_models().await.unwrap(), ["claude-haiku-5-5"]);
}

#[tokio::test]
async fn a_refusal_and_a_spent_budget_are_malformed_answers_whose_tokens_count() {
    let mut declined = said(r#"{"word":"LIMANI"}"#);
    declined["stop_reason"] = json!("refusal");
    let mut cut = said(r#"{"word":"LIM"#);
    cut["stop_reason"] = json!("max_tokens");
    let mut whole = said(r#"{"word":"LIMANI"}"#);
    whole["stop_reason"] = json!("max_tokens");
    let (_m, base) = start(vec![(200, declined), (200, cut), (200, whole)]).await;
    let c = client(&base);

    let (r, usage) = c.chat_json_counted("s", "u", &schema(), 400).await;
    let e = r.unwrap_err();
    assert!(format!("{e:#}").contains("the model declined the mail"), "{e:#}");
    assert_eq!(failure_kind(&e), "malformed");
    assert_eq!(usage.completion_tokens, 25, "the refused answer was paid for");

    let (r, usage) = c.chat_json_counted("s", "u", &schema(), 400).await;
    let e = r.unwrap_err();
    assert!(format!("{e:#}").contains("budget of 2048 tokens"), "{e:#}");
    assert!(!format!("{e:#}").contains("LIM\""), "no part of the answer: {e:#}");
    assert_eq!(failure_kind(&e), "malformed");
    assert_eq!(usage.cached_tokens, 3000);

    assert_eq!(c.chat_json("s", "u", &schema(), 400).await.unwrap()["word"], "LIMANI", "a usable answer is used");
}

#[tokio::test]
async fn a_field_an_older_model_refuses_is_dropped_once_and_for_all() {
    let ok = (200, said(r#"{"word":"LIMANI"}"#));
    let (m, base) = start(vec![refused("This model does not support the effort parameter."), ok.clone()]).await;
    let c = client(&base);
    c.chat_json("s", "u", &schema(), 400).await.unwrap();
    c.chat_json("s", "u", &schema(), 400).await.unwrap();
    let reqs = m.lock().unwrap().requests.clone();
    assert_eq!(reqs.len(), 3, "the refusal was not remembered");
    assert_eq!(reqs[0].1["output_config"]["effort"], "low");
    for r in &reqs[1..] {
        assert!(r.1["output_config"].get("effort").is_none(), "{}", r.1);
        assert_eq!(r.1["output_config"]["format"]["type"], "json_schema", "only the refused field goes");
        assert_eq!(r.1["system"][0]["cache_control"]["ttl"], "1h");
    }

    // The ttl's own error names cache_control as well: only the ttl goes.
    let (m, base) = start(vec![refused("system.0.cache_control.ephemeral.ttl: Extra inputs are not permitted"), ok.clone()]).await;
    client(&base).chat_json("s", "u", &schema(), 400).await.unwrap();
    assert_eq!(m.lock().unwrap().requests[1].1["system"][0]["cache_control"], json!({ "type": "ephemeral" }));

    // At most three tries, and an error that names no field is not tried again.
    let all = vec![refused("effort"), refused("ttl"), refused("output_config.format: no"), ok];
    let (m, base) = start(all).await;
    assert!(client(&base).chat_json("s", "u", &schema(), 400).await.is_err());
    assert_eq!(m.lock().unwrap().requests.len(), 3);
    let (m, base) = start(vec![refused("Your requests were throttled; the information is wrong")]).await;
    assert!(client(&base).chat_json("s", "u", &schema(), 400).await.is_err());
    assert_eq!(m.lock().unwrap().requests.len(), 1, "«throttled» is not the ttl");
}

#[tokio::test]
async fn an_overloaded_provider_is_an_ordinary_failure_and_the_key_is_in_no_error() {
    for status in [429, 529] {
        let (m, base) = start(vec![(status, json!({ "error": { "message": "later" } }))]).await;
        let e = client(&base).chat_json("s", "u", &schema(), 400).await.unwrap_err();
        assert_eq!(failure_kind(&e), "http_error");
        assert_eq!(m.lock().unwrap().requests.len(), 1, "{status} is not asked again");
    }
    let (_m, base) = start(vec![(401, json!({ "error": { "message": format!("invalid x-api-key: {KEY}") } }))]).await;
    let c = client(&base);
    let e = c.chat_json("s", "u", &schema(), 400).await.unwrap_err();
    assert!(format!("{e:#}").contains("401") && format!("{e:#}").contains("[key]"), "{e:#}");
    assert!(!format!("{e:#} {e:?} {c:?}").contains(KEY), "the key leaked: {e:#}");
}

/// Only the host itself, by its parsed name: anybody else gets the
/// OpenAI form, and the key never goes to a look-alike in the Messages form.
#[test]
fn only_anthropic_s_own_host_gets_the_messages_api() {
    let endpoint = |base: &str| LlmClient::from_settings(base, "m", &LlmConfig::default()).endpoint().to_string();
    for own in [
        "https://api.anthropic.com/v1",
        "https://api.anthropic.com/v1/",
        "https://api.anthropic.com/v1/chat/completions",
        "https://API.Anthropic.com",
    ] {
        assert_eq!(endpoint(own), "https://api.anthropic.com/v1/messages", "{own}");
    }
    for other in [
        "https://api.anthropic.com.evil.example/v1",
        "https://notapi.anthropic.com/v1",
        "https://anthropic.com/v1",
        "https://evil.example/api.anthropic.com/v1",
        "https://api.anthropic.com@evil.example/v1",
        "https://api.openai.com/v1",
    ] {
        assert!(endpoint(other).ends_with("/chat/completions"), "{other} -> {}", endpoint(other));
    }
}

// ---------------------------------------------------------------- the assist over this wire

fn roster() -> Vec<Journalist> {
    vec![Journalist {
        id: 0,
        surname: "PAPADAKI".into(),
        full_name: "Anna Papadaki".into(),
        emails: vec!["a.papadaki@example.gr".into()],
        default_priority: 0,
        aliases: vec![],
        groups: vec![],
        created_at: None,
    }]
}

fn assist(base: &str, max_calls_per_day: u32) -> Assist {
    let cfg = LlmConfig { mode: LlmMode::Assist, timeout_secs: 5, api_key: KEY.into(), max_calls_per_day, ..Default::default() };
    Assist::new(base, "claude-haiku-5-5", cfg)
        .with_titles(TitleSource::Fixed(Default::default()))
        .map_client(|c| c.with_messages_wire().treated_as_online())
}

fn mail(key: &str, subject: &str, body: &str) -> InboundMail {
    InboundMail {
        id: key.into(),
        internet_message_id: format!("<{key}@example.test>"),
        from_address: "a.papadaki@example.gr".into(),
        from_name: "Anna Papadaki".into(),
        subject: subject.into(),
        body_text: body.into(),
        received_at: Some(Utc::now()),
        ..Default::default()
    }
}

/// A section only the model can name, and an uncertain video in it.
const BODY: &str = "1. Δείτε εδώ 6941234567 desk@example.org\nhttps://youtu.be/ms0000001aa";

fn answered(keywords: Value, videos: Value) -> Value {
    said(
        &json!({ "journalist_surname_latin": null, "journalist_named_in_mail": null, "keywords": keywords,
                 "video_keywords": videos, "group_code": null })
        .to_string(),
    )
}

#[tokio::test]
async fn keywords_come_back_as_lists_or_maps_and_the_cached_prefix_never_changes() {
    let lists = answered(json!([]), json!([{ "id": "1", "keyword": "ΣΕΙΣΜΟΣ ΣΗΤΕΙΑ" }, { "id": "1", "keyword": "ΑΛΛΟ" }]));
    let maps = answered(json!({}), json!({ "1": "ΛΙΜΑΝΙ ΧΑΝΙΩΝ" }));
    let (m, base) = start(vec![(200, lists), (200, maps)]).await;
    let a = assist(&base, 0);
    let mut names = Vec::new();
    for key in ["w1", "w2"] {
        let (p, record) =
            interpret_with_record(&mail(key, &format!("ΘΕΜΑΤΑ {key}"), BODY), &roster(), &[], &ParserConfig::default(), Some(&a)).await;
        names.push(p.jobs().next().unwrap().keyword.clone());
        let used = record.unwrap().usage.expect("a call was made");
        assert_eq!(used, AssistUsage { calls: 1, tokens_in: 120, tokens_cached: 3000, tokens_cache_write: 40, tokens_out: 25 });
    }
    assert_eq!(names, ["SEISMOSSITEIA", "LIMANICHANION"]);

    let reqs = m.lock().unwrap().requests.clone();
    let system = |i: usize| reqs[i].1["system"][0]["text"].as_str().unwrap().to_string();
    assert_eq!(system(0), system(1), "the cached prefix differs between two mails");
    assert!(system(0).contains(r#""video_keywords": [{"id": "<video id>", "keyword": "<KEYWORD>"}]"#));
    assert!(!system(0).contains("{\"<video id>\""), "the prompt names the other shape");
    // No open map anywhere: structured outputs refuse it.
    let s = &reqs[0].1["output_config"]["format"]["schema"];
    for list in ["keywords", "video_keywords"] {
        assert_eq!(s["properties"][list]["type"], "array");
        assert_eq!(s["properties"][list]["items"]["additionalProperties"], false);
    }
    assert_eq!(s["additionalProperties"], false);
    let user = reqs[0].1["messages"][0]["content"].as_str().unwrap();
    assert!(!user.contains("answer {} for"), "{user}");
}

/// Section titles, and the «ΓΙΑ» and routing phrases, carried contact details
/// to an online provider. Negative control: without `clean` on the section
/// titles the first assertion fails.
#[tokio::test]
async fn section_titles_go_out_without_contact_details() {
    let (m, base) = start(vec![(200, answered(json!([]), json!([])))]).await;
    interpret_with_record(&mail("r1", "ΘΕΜΑΤΑ", BODY), &roster(), &[], &ParserConfig::default(), Some(&assist(&base, 0))).await;
    let user = m.lock().unwrap().requests[0].1["messages"][0]["content"].as_str().unwrap().to_string();
    let sections = user.split("Sections that need a keyword").nth(1).expect("a section is asked about");
    assert!(sections.contains("[phone]") && sections.contains("[email]"), "{user}");
    assert!(!user.contains("6941234567") && !user.contains("desk@example.org"), "{user}");
}

// ---------------------------------------------------------------- the watcher's count

fn watcher(dir: &tempfile::TempDir, repo: &Repository, a: Assist, now: DateTime<Utc>) -> EmailWatcher {
    let mut config = AppConfig::default();
    config.llm.mode = LlmMode::Off;
    EmailWatcher::with_source(config, repo.clone(), Arc::new(EmlSource::new(Vec::<(String, Vec<u8>)>::new())))
        .with_attachments_dir(dir.path().join("attachments"))
        .with_live_assist(LiveAssist::new(a))
        .with_poll_clock(Arc::new(move || now))
}

/// Two calls a day: the third mail is not asked about and not a failure (no
/// pause), and the next local day asks again. Negative control: without the
/// `capped` check the server gets the third request.
#[tokio::test]
async fn the_daily_limit_stops_the_calls_until_the_next_day_and_every_call_is_counted() {
    let (m, base) = start(vec![(200, answered(json!([]), json!([]))), (500, json!({})), (200, answered(json!([]), json!([])))]).await;
    let dir = tempfile::tempdir().unwrap();
    let repo = Repository::new(dir.path().join("omni.db")).unwrap();
    repo.save_journalist("PAPADAKI", "Anna Papadaki", &["a.papadaki@example.gr".into()], 0).unwrap();
    let noon = |d| Local.with_ymd_and_hms(2026, 12, d, 12, 0, 0).unwrap().with_timezone(&Utc);
    let run = |key: &'static str, day: u32| {
        // A new watcher each time: the count is in the database, so a restart keeps it.
        let a = assist(&base, 2).with_pause_after_failure(std::time::Duration::ZERO);
        let w = watcher(&dir, &repo, a, noon(day));
        async move { w.ingest(&mail(key, "ΘΕΜΑΤΑ", &BODY.replace("ms0000001aa", &format!("{key}000000000")))).await.unwrap() }
    };
    run("c1", 22).await;
    run("c2", 22).await;
    let one = AssistUsage { calls: 1, tokens_in: 120, tokens_cached: 3000, tokens_cache_write: 40, tokens_out: 25 };
    assert_eq!(repo.assist_usage_between("2026-12-22", "2026-12-22").unwrap(), AssistUsage { calls: 2, ..one }, "a failed call counts");

    run("c3", 22).await;
    assert_eq!(m.lock().unwrap().requests.len(), 2, "asked past the limit");
    let rows = repo.assist_journal(Utc::now() - chrono::Duration::days(1), 10).unwrap();
    let calls: Vec<&str> = rows.iter().rev().map(|r| r.entry.call_outcome.as_str()).collect();
    assert_eq!(calls, ["ok", "http_error", "capped"]);
    assert_eq!(repo.assist_usage_between("2026-12-22", "2026-12-22").unwrap().calls, 2, "an unasked mail is no call");
    assert_eq!(repo.get_all_jobs().unwrap().len(), 3, "the mail goes on without the model");

    run("c4", 23).await;
    assert_eq!(m.lock().unwrap().requests.len(), 3, "a new day asks again");
    let both = repo.assist_usage_between("2026-12-22", "2026-12-23").unwrap();
    assert_eq!(both, AssistUsage { calls: 3, tokens_in: 240, tokens_cached: 6000, tokens_cache_write: 80, tokens_out: 50 });
}

async fn ask_with(a: &Assist, calls_today: u32, key: &str) -> AssistJournalEntry {
    let m = mail(key, "ΘΕΜΑΤΑ", BODY);
    let (_, record) = interpret_counted(&m, &roster(), &[], &ParserConfig::default(), Some(a), calls_today).await;
    record.expect("a journal entry")
}

/// The limit starts no pause, and a local model has no limit.
#[tokio::test]
async fn a_capped_assist_is_not_paused_and_a_local_one_is_never_capped() {
    let (m, base) = start(vec![(200, answered(json!([]), json!([])))]).await;
    let a = assist(&base, 1);
    assert_eq!(ask_with(&a, 1, "p1").await.call_outcome, "capped");
    assert_eq!(ask_with(&a, 0, "p2").await.call_outcome, "ok", "the limit left a pause behind");
    let cfg = LlmConfig { mode: LlmMode::Assist, timeout_secs: 5, max_calls_per_day: 1, ..Default::default() };
    let local = Assist::new(&base, "m", cfg).with_titles(TitleSource::Fixed(Default::default())).map_client(|c| c.with_messages_wire());
    assert_eq!(ask_with(&local, 50, "p3").await.call_outcome, "ok");
    assert_eq!(m.lock().unwrap().requests.len(), 2);
}

/// Fix round 1: an answer that is no use is one mail's bad luck; only a
/// provider that is down, slow, full or refusing the key pauses the assist.
/// Negative control: `note_failure` after every error → "paused" after the refusal.
#[tokio::test]
async fn a_refusal_pauses_nothing_and_a_provider_that_is_down_does() {
    let ok = (200, answered(json!([]), json!([])));
    let mut declined = said("{}");
    declined["stop_reason"] = json!("refusal");
    let mut cut = said(r#"{"keywords":"#);
    cut["stop_reason"] = json!("max_tokens");
    for (bad, outcome) in [((200, declined), "malformed"), ((200, cut), "malformed"), ((200, said("no json")), "malformed"), ((400, json!({})), "http_error")] {
        let (m, base) = start(vec![bad, ok.clone()]).await;
        let a = assist(&base, 0);
        assert_eq!(ask_with(&a, 0, "q1").await.call_outcome, outcome);
        assert_eq!(ask_with(&a, 0, "q2").await.call_outcome, "ok", "the next mail was not asked about");
        assert_eq!(m.lock().unwrap().requests.len(), 2);
    }
    for status in [401, 403, 429, 503, 529] {
        let (m, base) = start(vec![(status, json!({})), ok.clone()]).await;
        let a = assist(&base, 0);
        assert_eq!(ask_with(&a, 0, "q3").await.call_outcome, "http_error", "{status}");
        assert_eq!(ask_with(&a, 0, "q4").await.call_outcome, "paused", "{status}");
        assert_eq!(m.lock().unwrap().requests.len(), 1, "{status}");
    }
}
