//! The assist journal written by the watcher (P18.30): one row per mail where
//! the rules were not enough, with stable codes only, and never at the cost
//! of the mail. Each test also checks that the mail's jobs and record are
//! what a run without the model gives (or, when the model's name was
//! accepted, the same links under that name).
//!
//! The model is a mock on 127.0.0.1; names and addresses are invented.

use std::net::SocketAddr;
use std::sync::{Arc, Mutex};

use axum::extract::State;
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use axum::{Json, Router};
use chrono::Utc;
use serde_json::{json, Value};

use omni_core::config::{AppConfig, LlmConfig, LlmMode};
use omni_core::models::AssistJournalRow;
use omni_core::repository::Repository;
use omni_email::assist::{Assist, LiveAssist};
use omni_email::eml::EmlSource;
use omni_email::link_titles::TitleSource;
use omni_email::mail::InboundMail;
use omni_email::watcher::{EmailWatcher, Ingested};

#[derive(Default)]
struct Mock {
    content: String,
    requests: usize,
}

type Shared = Arc<Mutex<Mock>>;

async fn completions(State(mock): State<Shared>, Json(_body): Json<Value>) -> Response {
    let mut m = mock.lock().unwrap();
    m.requests += 1;
    Json(json!({ "choices": [ { "message": { "role": "assistant", "content": m.content } } ] })).into_response()
}

async fn start(content: &str) -> (Shared, String) {
    let mock: Shared = Arc::new(Mutex::new(Mock { content: content.into(), ..Default::default() }));
    let app = Router::new().route("/v1/chat/completions", post(completions)).with_state(mock.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr: SocketAddr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app.into_make_service()).await.unwrap() });
    (mock, format!("http://{addr}/v1"))
}

/// A server that accepts and never answers.
async fn hung() -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let mut held = Vec::new();
        while let Ok((socket, _)) = listener.accept().await {
            held.push(socket);
        }
    });
    format!("http://{addr}/v1")
}

fn answer(journalist: &str) -> String {
    format!(
        r#"{{"journalist_surname_latin": {journalist}, "journalist_named_in_mail": null, "keywords": {{}}, "video_keywords": {{}}, "group_code": null}}"#
    )
}

fn assist_with(endpoint: &str, mode: LlmMode, keyword_polish: bool) -> Assist {
    Assist::new(endpoint, "test-model", LlmConfig { mode, timeout_secs: 5, keyword_polish, ..Default::default() })
        .with_titles(TitleSource::Fixed(Default::default()))
}

fn assist(endpoint: &str) -> Assist {
    assist_with(endpoint, LlmMode::Assist, false)
}

fn repo() -> (tempfile::TempDir, Repository) {
    let dir = tempfile::tempdir().unwrap();
    let repo = Repository::new(dir.path().join("omni.db")).unwrap();
    for (surname, full, email) in [
        ("PAPADAKI", "Anna Papadaki", "a.papadaki@example.gr"),
        ("NIKOLAOU", "Giorgos Nikolaou", "g.nikolaou@example.gr"),
        ("GEORGIOU", "Eleni Georgiou", "e.georgiou@example.gr"),
        ("DIMITRIOU", "Kostas Dimitriou", "k.dimitriou@example.gr"),
        ("STAVRAKAKI", "Maria Stavrakaki", "m.stavrakaki@example.gr"),
        ("KALYVAKI", "Eleni Kalyvaki", "e.kalyvaki@example.gr"),
        ("KALIVAKI", "Sofia Kalivaki", "s.kalivaki@example.gr"),
    ] {
        repo.save_journalist(surname, full, &[email.into()], 0).unwrap();
    }
    (dir, repo)
}

fn watcher(dir: &tempfile::TempDir, repo: &Repository, a: Assist) -> EmailWatcher {
    let mut config = AppConfig::default();
    config.llm.mode = LlmMode::Off;
    EmailWatcher::with_source(config, repo.clone(), Arc::new(EmlSource::new(Vec::<(String, Vec<u8>)>::new())))
        .with_attachments_dir(dir.path().join("attachments"))
        .with_live_assist(LiveAssist::new(a))
}

fn mail(key: &str, from: &str, subject: &str, body: &str) -> InboundMail {
    InboundMail {
        id: key.into(),
        internet_message_id: format!("<{key}@example.test>"),
        from_address: from.into(),
        from_name: "Sender".into(),
        subject: subject.into(),
        body_text: body.into(),
        received_at: Some(Utc::now()),
        ..Default::default()
    }
}

const LINK: &str = "https://www.youtube.com/watch?v=aj3001";

/// E1's mail: a roster sender, «ΓΙΑ X» the rules cannot place, a good keyword.
fn for_mail(key: &str) -> InboundMail {
    mail(key, "a.papadaki@example.gr", "ΣΕΙΣΜΟΣ ΣΗΤΕΙΑ ΓΙΑ DEMETRIOU", LINK)
}

/// E3's mail: two roster people fit «ΓΙΑ KALIBAKH».
fn two_names_mail(key: &str) -> InboundMail {
    mail(key, "a.papadaki@example.gr", "ΣΕΙΣΜΟΣ ΣΗΤΕΙΑ ΓΙΑ KALIBAKH", "https://www.youtube.com/watch?v=aj3002")
}

fn rows(repo: &Repository) -> Vec<AssistJournalRow> {
    repo.assist_journal(Utc::now() - chrono::Duration::days(1), 1000).unwrap()
}

fn one_row(repo: &Repository) -> AssistJournalRow {
    let r = rows(repo);
    assert_eq!(r.len(), 1, "{r:?}");
    r.into_iter().next().unwrap()
}

/// What the mail left: its jobs (link, journalist, keyword, status) and its record's outcome.
fn left(repo: &Repository, m: &InboundMail) -> (Vec<(String, String, String, String)>, String) {
    let key = omni_email::watcher::mail_key(m);
    let mut jobs: Vec<_> = repo
        .jobs_of_mail(&key)
        .unwrap()
        .into_iter()
        .map(|j| (j.url, j.journalist, j.keyword, j.status.as_str().to_string()))
        .collect();
    jobs.sort();
    let outcome = repo.get_processed_mail(&key).unwrap().expect("the mail is recorded").outcome;
    (jobs, outcome)
}

/// The same mail through a watcher with no model.
async fn without_model(m: &InboundMail) -> (Vec<(String, String, String, String)>, String) {
    let (dir, repo) = repo();
    let w = watcher(&dir, &repo, assist_with("http://127.0.0.1:9/v1", LlmMode::Off, false));
    assert_eq!(w.ingest(m).await.unwrap(), Ingested::Processed);
    left(&repo, m)
}

fn with_journalist(
    jobs: &[(String, String, String, String)],
    surname: &str,
) -> Vec<(String, String, String, String)> {
    jobs.iter().map(|(u, _, k, s)| (u.clone(), surname.to_string(), k.clone(), s.clone())).collect()
}

#[tokio::test]
async fn e1_an_accepted_name_is_recorded_with_its_codes() {
    let (mock, endpoint) = start(&answer(r#""DIMITRIOU""#)).await;
    let (dir, repo) = repo();
    let m = for_mail("e1");
    assert_eq!(watcher(&dir, &repo, assist(&endpoint)).ingest(&m).await.unwrap(), Ingested::Processed);
    assert_eq!(mock.lock().unwrap().requests, 1);
    let r = one_row(&repo).entry;
    assert_eq!(r.triggers, vec!["open_for".to_string()]);
    assert_eq!((r.rules_how.as_deref(), r.rules_journalist.as_deref()), (Some("sender"), Some("PAPADAKI")));
    assert_eq!(r.call_outcome, "ok");
    assert_eq!(r.journalist_outcome.as_deref(), Some("accepted"));
    assert_eq!(r.llm_journalist.as_deref(), Some("DIMITRIOU"));
    assert_eq!(r.for_word.as_deref(), Some("DEMETRIOU"));
    assert!(r.latency_ms.is_some());

    let (jobs, outcome) = left(&repo, &m);
    let (alone, alone_outcome) = without_model(&m).await;
    assert_eq!(outcome, alone_outcome);
    assert_eq!(jobs.len(), alone.len());
    assert!(jobs.iter().all(|j| j.1 == "DIMITRIOU"), "{jobs:?}");
}

/// One model answer for the E1 mail, and the row's journalist outcome;
/// the jobs and record are the model-less run's.
async fn outcome_of(content: &str, m: InboundMail) -> AssistJournalRow {
    let (mock, endpoint) = start(content).await;
    let (dir, repo) = repo();
    assert_eq!(watcher(&dir, &repo, assist(&endpoint)).ingest(&m).await.unwrap(), Ingested::Processed);
    assert_eq!(mock.lock().unwrap().requests, 1, "{content}");
    assert_eq!(left(&repo, &m), without_model(&m).await, "{content}");
    one_row(&repo)
}

#[tokio::test]
async fn e2_a_name_not_on_the_roster() {
    let r = outcome_of(&answer(r#""KONSTANTINOU""#), for_mail("e2")).await.entry;
    assert_eq!((r.call_outcome.as_str(), r.journalist_outcome.as_deref()), ("ok", Some("not_on_roster")));
    assert_eq!((r.llm_journalist, r.rejected), (None, 1));
}

#[tokio::test]
async fn e3_a_name_the_phrase_cannot_mean() {
    let r = outcome_of(&answer(r#""NIKOLAOU""#), two_names_mail("e3")).await.entry;
    assert_eq!(r.journalist_outcome.as_deref(), Some("not_a_candidate"));
    assert_eq!(r.llm_journalist, None);
    assert_eq!(r.for_word.as_deref(), Some("KALIBAKH"));
}

#[tokio::test]
async fn e4_an_empty_or_malformed_field() {
    let r = outcome_of(&answer("null"), for_mail("e4a")).await.entry;
    assert_eq!((r.call_outcome.as_str(), r.journalist_outcome.as_deref()), ("ok", Some("empty")));
    let r = outcome_of(&answer("42"), for_mail("e4b")).await.entry;
    assert_eq!((r.call_outcome.as_str(), r.journalist_outcome.as_deref()), ("ok", Some("malformed")));
}

/// The model read a recipient who is not on the roster: counted, never named.
#[tokio::test]
async fn e4_a_recipient_not_on_the_roster_is_counted_not_named() {
    let content = r#"{"journalist_surname_latin": null, "journalist_named_in_mail": "Ευη", "keywords": {}, "video_keywords": {}, "group_code": null}"#;
    let m = mail("e4c", "someone@example.org", "Βίντεο σύσκεψης", &format!("Πλάνα για τον Γιώργο από τη σύσκεψη:\n{LINK}"));
    let r = outcome_of(content, m).await.entry;
    assert_eq!(r.journalist_outcome.as_deref(), Some("named_unrostered"), "{r:?}");
    assert_eq!(r.llm_journalist, None);
}

#[tokio::test]
async fn e5_a_model_that_never_answers_is_a_timeout() {
    let endpoint = hung().await;
    let (dir, repo) = repo();
    let m = for_mail("e5");
    assert_eq!(watcher(&dir, &repo, assist(&endpoint)).ingest(&m).await.unwrap(), Ingested::Processed);
    let r = one_row(&repo).entry;
    assert_eq!((r.call_outcome.as_str(), r.journalist_outcome.as_deref()), ("timeout", None));
    assert!(r.latency_ms.is_some_and(|ms| ms >= 4000), "{r:?}");
    assert_eq!(left(&repo, &m), without_model(&m).await);
}

#[tokio::test]
async fn e6_an_unreachable_model_then_the_pause() {
    let (dir, repo) = repo();
    let w = watcher(&dir, &repo, assist("http://127.0.0.1:9/v1"));
    let (first, second) = (for_mail("e6a"), two_names_mail("e6b"));
    assert_eq!(w.ingest(&first).await.unwrap(), Ingested::Processed);
    assert_eq!(w.ingest(&second).await.unwrap(), Ingested::Processed);
    let all = rows(&repo);
    assert_eq!(all.len(), 2, "{all:?}");
    let by_word = |w: &str| all.iter().find(|r| r.entry.for_word.as_deref() == Some(w)).unwrap().entry.clone();
    let a = by_word("DEMETRIOU");
    assert_eq!((a.call_outcome.as_str(), a.latency_ms.is_some()), ("unreachable", true));
    let b = by_word("KALIBAKH");
    assert_eq!((b.call_outcome.as_str(), b.latency_ms), ("paused", None));
    assert_eq!(left(&repo, &first), without_model(&first).await);
    assert_eq!(left(&repo, &second), without_model(&second).await);
}

#[tokio::test]
async fn e7_an_answer_that_is_not_json_is_malformed() {
    let r = outcome_of("not json at all", for_mail("e7")).await.entry;
    assert_eq!((r.call_outcome.as_str(), r.journalist_outcome.as_deref()), ("malformed", None));
}

#[tokio::test]
async fn e8_with_the_model_off_the_gap_is_still_recorded() {
    let (mock, endpoint) = start(&answer(r#""DIMITRIOU""#)).await;
    let (dir, repo) = repo();
    let m = for_mail("e8");
    let w = watcher(&dir, &repo, assist_with(&endpoint, LlmMode::Off, false));
    assert_eq!(w.ingest(&m).await.unwrap(), Ingested::Processed);
    let r = one_row(&repo).entry;
    assert_eq!(r.call_outcome, "disabled");
    assert_eq!(r.triggers, vec!["open_for".to_string()]);
    assert_eq!(r.for_word.as_deref(), Some("DEMETRIOU"));
    assert_eq!((r.journalist_outcome, r.latency_ms), (None, None));
    assert_eq!(left(&repo, &m), without_model(&m).await);

    // keyword_polish alone is a choice, not a gap: no row.
    let resolved = |key: &str| mail(key, "a.papadaki@example.gr", "ΣΕΙΣΜΟΣ ΣΗΤΕΙΑ", "https://www.youtube.com/watch?v=aj3008");
    let (dir2, repo2) = self::repo();
    let w = watcher(&dir2, &repo2, assist_with(&endpoint, LlmMode::Off, true));
    assert_eq!(w.ingest(&resolved("e8b")).await.unwrap(), Ingested::Processed);
    assert!(rows(&repo2).is_empty());

    // Nothing open: no row and no call, in every mode.
    for (i, mode) in [LlmMode::Off, LlmMode::Assist].into_iter().enumerate() {
        let (dir3, repo3) = self::repo();
        let w = watcher(&dir3, &repo3, assist_with(&endpoint, mode, false));
        assert_eq!(w.ingest(&resolved(&format!("e8c{i}"))).await.unwrap(), Ingested::Processed);
        assert!(rows(&repo3).is_empty(), "{mode:?}");
    }
    assert_eq!(mock.lock().unwrap().requests, 0);
}

#[tokio::test]
async fn e9_the_row_holds_nothing_of_the_mail_or_the_answer() {
    let content = r#"{"journalist_surname_latin": "ANSWERMARK94", "journalist_named_in_mail": "ANSWERMARKNAME", "keywords": {}, "video_keywords": {}, "group_code": null}"#;
    let (mock, endpoint) = start(content).await;
    let (dir, repo) = repo();
    let mut m = mail("e9-journal", "addrmark@example.test", "SUBJMARK91 ΓΙΑ DEMETRIOU", &format!("BODYMARK92\n{LINK}"));
    m.from_name = "NAMEMARK93".into();
    assert_eq!(watcher(&dir, &repo, assist(&endpoint)).ingest(&m).await.unwrap(), Ingested::Processed);
    assert_eq!(mock.lock().unwrap().requests, 1);
    let r = one_row(&repo).entry;
    // The parser itself already suggests the «ΓΙΑ» name here, so the model's is not added.
    assert_eq!(r.journalist_outcome.as_deref(), Some("not_on_roster"), "{r:?}");
    assert_eq!(r.triggers, vec!["routed_unresolved".to_string()]);

    let conn = rusqlite::Connection::open(dir.path().join("omni.db")).unwrap();
    let mut stmt = conn.prepare("SELECT * FROM assist_journal").unwrap();
    let names: Vec<String> = stmt.column_names().into_iter().map(str::to_string).collect();
    let cells: Vec<(String, String)> = stmt
        .query_map([], |row| {
            let mut out = Vec::new();
            for (i, n) in names.iter().enumerate() {
                let text = match row.get_ref(i)? {
                    rusqlite::types::ValueRef::Null => String::new(),
                    rusqlite::types::ValueRef::Integer(v) => v.to_string(),
                    rusqlite::types::ValueRef::Real(v) => v.to_string(),
                    rusqlite::types::ValueRef::Text(t) | rusqlite::types::ValueRef::Blob(t) => {
                        String::from_utf8_lossy(t).into_owned()
                    }
                };
                out.push((n.clone(), text));
            }
            Ok(out)
        })
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap()
        .concat();
    assert!(!cells.is_empty());
    for (col, text) in &cells {
        for leaked in ["SUBJMARK91", "addrmark", "BODYMARK92", "NAMEMARK93", "ANSWERMARK94", "ANSWERMARKNAME", "<<<EMAIL", "Roster ("] {
            assert!(!text.contains(leaked), "{leaked} in {col}: {text}");
        }
        // The mail's key is a Message-ID, which has an @ by nature; every other column has none.
        if col != "mail_key" {
            assert!(!text.contains('@'), "@ in {col}: {text}");
        }
    }
}

#[tokio::test]
async fn e10_two_mails_at_once_each_get_their_own_row() {
    let (_mock, endpoint) = start(&answer(r#""DIMITRIOU""#)).await;
    let (dir, repo) = repo();
    let w = watcher(&dir, &repo, assist(&endpoint));
    let (a, b) = (for_mail("e10a"), two_names_mail("e10b"));
    let (ra, rb) = tokio::join!(w.ingest(&a), w.ingest(&b));
    assert_eq!((ra.unwrap(), rb.unwrap()), (Ingested::Processed, Ingested::Processed));
    let all = rows(&repo);
    assert_eq!(all.len(), 2, "{all:?}");
    let by_word = |w: &str| all.iter().find(|r| r.entry.for_word.as_deref() == Some(w)).unwrap().entry.clone();
    assert_eq!(by_word("DEMETRIOU").journalist_outcome.as_deref(), Some("accepted"));
    assert_eq!(by_word("KALIBAKH").journalist_outcome.as_deref(), Some("not_a_candidate"));
    let (jobs_a, _) = left(&repo, &a);
    let (alone_a, _) = without_model(&a).await;
    assert_eq!(jobs_a, with_journalist(&alone_a, "DIMITRIOU"));
    assert_eq!(left(&repo, &b), without_model(&b).await);
}

fn drop_journal(dir: &tempfile::TempDir) {
    let conn = rusqlite::Connection::open(dir.path().join("omni.db")).unwrap();
    conn.execute_batch("DROP TABLE assist_journal").unwrap();
}

/// The journal's own table, from the migration that makes it.
fn recreate_journal(dir: &tempfile::TempDir) {
    let sql = omni_core::migrations::MIGRATIONS
        .iter()
        .find(|(_, sql)| sql.contains("CREATE TABLE IF NOT EXISTS assist_journal"))
        .map(|(_, sql)| *sql)
        .expect("the journal's migration");
    let conn = rusqlite::Connection::open(dir.path().join("omni.db")).unwrap();
    conn.execute_batch(sql).unwrap();
}

/// Negative control: `?` instead of the `warn!` in the watcher fails it.
#[tokio::test]
async fn e11_a_failing_journal_never_fails_the_mail() {
    let (_mock, endpoint) = start(&answer(r#""DIMITRIOU""#)).await;
    let (dir, repo) = repo();
    drop_journal(&dir);
    let m = for_mail("e11");
    let w = watcher(&dir, &repo, assist(&endpoint));
    assert_eq!(w.ingest(&m).await.unwrap(), Ingested::Processed);
    let (jobs, outcome) = left(&repo, &m);
    assert!(!jobs.is_empty() && jobs.iter().all(|j| j.1 == "DIMITRIOU"), "{jobs:?}");
    assert_eq!(outcome, without_model(&m).await.1);
}

/// A restart between the model's answer and the row: the mail is read
/// again and gets exactly one row, however often that happens.
#[tokio::test]
async fn e12_a_mail_read_again_has_exactly_one_row() {
    let (_mock, endpoint) = start(&answer(r#""DIMITRIOU""#)).await;
    let (dir, repo) = repo();
    drop_journal(&dir);
    let m = for_mail("e12");
    let w = watcher(&dir, &repo, assist(&endpoint));
    assert_eq!(w.ingest(&m).await.unwrap(), Ingested::Processed);
    recreate_journal(&dir);
    assert!(rows(&repo).is_empty());
    let key = omni_email::watcher::mail_key(&m);
    for _ in 0..2 {
        assert!(repo.forget_processed_mail(&key).unwrap());
        assert_eq!(w.ingest(&m).await.unwrap(), Ingested::Processed);
        let r = one_row(&repo);
        assert_eq!(r.entry.call_outcome, "ok");
    }
    // The jobs were not queued twice.
    assert_eq!(left(&repo, &m).0.len(), without_model(&m).await.0.len());
}

/// P21.3: the model's journalist is chosen before the jobs are queued, so the
/// mail's folder is numbered in that journalist's day (after her own mail
/// of the day: `02_`), and the sender's numbers are untouched (her next
/// mail is still `01_`). Negative control: with the adoption skipped, the
/// phrase mail's jobs are PAPADAKI's in `01_`.
#[tokio::test]
async fn a_journalist_the_model_chose_numbers_the_mail_folder_in_her_day() {
    let (mock, endpoint) = start(&answer(r#""KALOGERAKI""#)).await;
    let (dir, repo) = repo();
    repo.save_journalist("KALOGERAKI", "Charikleia Kalogeraki", &["c.kalogeraki@example.gr".into()], 0).unwrap();
    repo.set_journalist_aliases("KALOGERAKI", &["ΚΑΛΟΓΕΡΑΚΗ".into(), "ΡΟΥΛΑ".into()]).unwrap();
    let w = watcher(&dir, &repo, assist(&endpoint));

    let own = mail("p1", "c.kalogeraki@example.gr", "ΛΙΜΑΝΙ ΧΑΝΙΩΝ", "https://www.youtube.com/watch?v=aj3101");
    let phrase = mail(
        "p2",
        "a.papadaki@example.gr",
        "ΣΕΙΣΜΟΣ ΣΗΤΕΙΑ",
        "Καλημέρα, στο όνομα της Rulas\nhttps://www.youtube.com/watch?v=aj3102",
    );
    let later = mail("p3", "a.papadaki@example.gr", "ΦΩΤΙΑ ΣΤΑ ΧΑΝΙΑ", "https://www.youtube.com/watch?v=aj3103");
    for m in [&own, &phrase, &later] {
        assert_eq!(w.ingest(m).await.unwrap(), Ingested::Processed);
    }
    assert_eq!(mock.lock().unwrap().requests, 1, "only the phrase mail asks the model");

    let jobs = |m: &InboundMail| repo.jobs_of_mail(&omni_email::watcher::mail_key(m)).unwrap();
    let folder = |m: &InboundMail| {
        let js = jobs(m);
        assert_eq!(js.len(), 1);
        (js[0].journalist.clone(), js[0].mail_folder.clone().unwrap_or_default())
    };
    let (who, f) = folder(&own);
    assert_eq!(who, "KALOGERAKI");
    assert!(f.starts_with("01_"), "{f}");
    let (who, f) = folder(&phrase);
    assert_eq!(who, "KALOGERAKI", "the model's journalist is on the job");
    assert!(f.starts_with("02_SEISMOS"), "numbered in KALOGERAKI's day: {f}");
    let (who, f) = folder(&later);
    assert_eq!(who, "PAPADAKI");
    assert!(f.starts_with("01_"), "the sender's day has no number taken: {f}");
    let r = rows(&repo);
    assert_eq!(r.len(), 1, "{r:?}");
    assert_eq!(r[0].entry.triggers, vec!["named_phrase".to_string()]);
    assert_eq!(r[0].entry.journalist_outcome.as_deref(), Some("accepted"));
}

/// P23.2: what the link calls the video goes to the job, and the note to the
/// mail's record; neither to the journal. A record from before still reads.
#[tokio::test]
async fn the_links_title_and_the_desk_note_are_stored_with_the_mail() {
    let reply = json!({ "journalist_surname_latin": null, "journalist_named_in_mail": null, "keywords": {},
        "video_keywords": { "1": "ΣΕΙΣΜΟΣ ΖΑΚΡΟΣ" }, "group_code": null, "desk_note": " Μόνο το πρώτο\n λεπτό " });
    let (_mock, endpoint) = start(&reply.to_string()).await;
    let (dir, repo) = repo();
    let m = mail("n1", "a.papadaki@example.gr", "Σεισμός στη Σητεία", LINK);
    let a = assist(&endpoint).with_titles(TitleSource::Fixed([(LINK.to_string(), "Σεισμός στη Ζάκρο".into())].into()));
    watcher(&dir, &repo, a).ingest(&m).await.unwrap();
    let key = omni_email::watcher::mail_key(&m);
    let jobs = repo.jobs_of_mail(&key).unwrap();
    assert_eq!((jobs[0].keyword.as_str(), jobs[0].source_title.as_deref()), ("SEISMOSZAKROS", Some("Σεισμός στη Ζάκρο")));
    let stored = repo.get_processed_mail(&key).unwrap().unwrap();
    let summary = omni_email::mail_view::MailParseSummary::stored(&stored).unwrap();
    assert_eq!(summary.desk_note.as_deref(), Some("Μόνο το πρώτο λεπτό"));
    let journal = serde_json::to_string(&one_row(&repo).entry).unwrap();
    assert!(!journal.contains("λεπτό") && !journal.contains("Ζάκρο"), "{journal}");

    let mut old: Value = serde_json::from_str(stored.parse_json.as_deref().unwrap()).unwrap();
    old.as_object_mut().unwrap().remove("desk_note");
    let old: omni_email::mail_view::MailParseSummary = serde_json::from_value(old).unwrap();
    assert_eq!(old.desk_note, None);
}
