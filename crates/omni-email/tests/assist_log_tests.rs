//! The log file never holds the model's answer, the prompt or the mail's
//! text (P18.30, HANDOFF §4.11). A binary of its own: `tracing` takes one
//! global subscriber per process, so there is one test, on the real log
//! layers (`omni_core::logging::init`).
//!
//! Negative control: with the 200 characters of the answer back in the
//! error of `llm::extract_json_object`, ANSWERMARK95 reaches the file.

use std::sync::Arc;
use std::time::Duration;

use axum::response::IntoResponse;
use axum::routing::post;
use axum::{Json, Router};
use chrono::Utc;
use serde_json::{json, Value};

use omni_core::config::{AppConfig, LlmConfig, LlmMode};
use omni_core::logging::{self, LogConfig, Redactions};
use omni_core::repository::Repository;
use omni_email::assist::{Assist, LiveAssist};
use omni_email::eml::EmlSource;
use omni_email::link_titles::TitleSource;
use omni_email::mail::InboundMail;
use omni_email::watcher::{EmailWatcher, Ingested};

async fn model_saying(content: &'static str) -> String {
    let app = Router::new().route(
        "/v1/chat/completions",
        post(move |Json(_b): Json<Value>| async move {
            Json(json!({ "choices": [ { "message": { "role": "assistant", "content": content } } ] })).into_response()
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app.into_make_service()).await.unwrap() });
    format!("http://{addr}/v1")
}

fn assist(endpoint: &str) -> Assist {
    Assist::new(endpoint, "test-model", LlmConfig { mode: LlmMode::Assist, timeout_secs: 5, ..Default::default() })
        .with_titles(TitleSource::Fixed(Default::default()))
}

fn mail(key: &str, subject: &str) -> InboundMail {
    InboundMail {
        id: key.into(),
        internet_message_id: format!("<{key}@example.test>"),
        from_address: "a.papadaki@example.gr".into(),
        from_name: "Anna Papadaki".into(),
        subject: subject.into(),
        body_text: "BODYMARK97 πλάνα από το λιμάνι\nhttps://www.youtube.com/watch?v=al3001".into(),
        received_at: Some(Utc::now()),
        ..Default::default()
    }
}

#[tokio::test]
async fn the_log_never_holds_the_answer_the_prompt_or_the_mail_text() {
    let dir = tempfile::tempdir().unwrap();
    let log_dir = dir.path().join("logs");
    let config = LogConfig { filter: "debug".to_string(), json: false, retention_days: 30, ..Default::default() };
    let guard = logging::init(&log_dir, &config, false, Redactions::new(vec![])).expect("logging");

    let repo = Repository::new(dir.path().join("omni.db")).unwrap();
    repo.save_journalist("PAPADAKI", "Anna Papadaki", &["a.papadaki@example.gr".into()], 0).unwrap();
    repo.save_journalist("DIMITRIOU", "Kostas Dimitriou", &["k.dimitriou@example.gr".into()], 0).unwrap();
    let mut app = AppConfig::default();
    app.llm.mode = LlmMode::Off;

    let named = model_saying(
        r#"{"journalist_surname_latin": "ANSWERMARK96", "journalist_named_in_mail": null, "keywords": {}, "video_keywords": {}, "group_code": null}"#,
    )
    .await;
    let prose = model_saying("not json ANSWERMARK95").await;

    let live = LiveAssist::new(assist(&named));
    let w = EmailWatcher::with_source(app, repo.clone(), Arc::new(EmlSource::new(Vec::<(String, Vec<u8>)>::new())))
        .with_attachments_dir(dir.path().join("attachments"))
        .with_live_assist(live.clone());
    assert_eq!(w.ingest(&mail("log1", "ΣΕΙΣΜΟΣ ΣΗΤΕΙΑ ΓΙΑ DEMETRIOU")).await.unwrap(), Ingested::Processed);
    live.replace(assist(&prose));
    assert_eq!(w.ingest(&mail("log2", "ΦΩΤΙΑ ΛΙΜΑΝΙ ΓΙΑ DEMETRIOU")).await.unwrap(), Ingested::Processed);
    let calls: Vec<String> = repo
        .assist_journal(Utc::now() - chrono::Duration::days(1), 10)
        .unwrap()
        .into_iter()
        .map(|r| r.entry.call_outcome)
        .collect();
    assert_eq!(calls.len(), 2, "both mails asked the model: {calls:?}");
    assert!(calls.contains(&"malformed".to_string()), "{calls:?}");

    drop(guard);
    std::thread::sleep(Duration::from_millis(200));

    let mut text = String::new();
    for f in std::fs::read_dir(&log_dir).unwrap() {
        text.push_str(&String::from_utf8_lossy(&std::fs::read(f.unwrap().path()).unwrap()));
    }
    assert!(text.contains("LLM assist unavailable"), "the failed call is logged: {text}");
    for leaked in ["ANSWERMARK95", "ANSWERMARK96", "BODYMARK97", "<<<EMAIL", "Roster (surname"] {
        assert!(!text.contains(leaked), "{leaked} in the log:\n{text}");
    }
}
