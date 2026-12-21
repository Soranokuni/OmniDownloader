//! P22.6: what the speed test's result sets by itself, when the nightly run
//! tries, and the card's routes. The bench encodes nothing.

use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::Result;
use async_trait::async_trait;
use axum::body::Body;
use axum::extract::connect_info::MockConnectInfo;
use axum::http::{Request, StatusCode};
use chrono::{DateTime, Local, TimeZone};
use http_body_util::BodyExt;
use omni_broadcast::pipeline::EncoderSlots;
use omni_broadcast::speed_test::{Bench, Clip, Encoded, SpeedTest};
use omni_core::config::{AppConfig, GpuDecode, LivePerformance, PerformanceConfig};
use omni_core::models::UserRole;
use omni_core::repository::Repository;
use omni_core::scheduler::TaskOutcome;
use omni_web::admin_performance::{nightly, watch_gpu};
use omni_web::server::WebServer;
use omni_web::state::AppState;
use serde_json::{json, Value};
use tokio_util::sync::CancellationToken;
use tower::ServiceExt;

/// A PC whose GPU is quick and which gains nothing from two at once.
struct Fake {
    pc: Mutex<String>,
    encodes: AtomicUsize,
    hang: AtomicBool,
    /// Two at once are worth it.
    two_pay: AtomicBool,
}

#[async_trait]
impl Bench for Fake {
    async fn pc(&self) -> String {
        self.pc.lock().unwrap().clone()
    }
    async fn make_clip(&self, dir: &Path, _stop: &CancellationToken) -> Result<Clip> {
        Ok(Clip { path: dir.join("clip.mp4"), secs: 12.0, gpu_testable: true })
    }
    async fn encode(&self, _dir: &Path, _clip: &Clip, settings: PerformanceConfig, count: usize, stop: &CancellationToken) -> Result<Encoded> {
        self.encodes.fetch_add(1, Ordering::SeqCst);
        if self.hang.load(Ordering::SeqCst) {
            stop.cancelled().await;
            anyhow::bail!("killed");
        }
        let secs = match (settings.gpu_decode, count) {
            (GpuDecode::Auto, 1) => 2.0,
            (GpuDecode::Off, 1) => 3.0,
            _ if self.two_pay.load(Ordering::SeqCst) => 3.0,
            _ => 6.0,
        };
        Ok(Encoded { wall: Duration::from_secs_f64(secs), gpu_failed: false, frames: Some("same".into()) })
    }
}

struct App {
    router: axum::Router,
    state: AppState,
    fake: Arc<Fake>,
    slots: EncoderSlots,
    token: String,
    dir: tempfile::TempDir,
}

fn app() -> App {
    app_with(AppConfig::default().max_concurrent_transcodes)
}

/// A 1.3.0 config.json with this many encodes at once, and no record.
fn app_with(encodes: usize) -> App {
    let dir = tempfile::tempdir().unwrap();
    let repo = Repository::new(dir.path().join("omni.db")).unwrap();
    let id = repo.create_user("it@newsroom.local", "correct-horse-battery", UserRole::Admin, "Administrator", None).unwrap();
    let token = omni_core::auth::generate_session_token();
    repo.create_session(id, &token, 1).unwrap();
    let mut config = AppConfig::default();
    config.max_concurrent_transcodes = encodes;
    config.save_to_file(dir.path().join("config.json")).unwrap();
    let slots = EncoderSlots::new(config.max_concurrent_transcodes);
    let fake = Arc::new(Fake { pc: Mutex::new("PC-A".into()), encodes: AtomicUsize::new(0), hang: AtomicBool::new(false), two_pay: AtomicBool::new(false) });
    let test = SpeedTest::new(fake.clone(), dir.path(), dir.path().join("performance.json"), slots.clone());
    let live = LivePerformance::new(config.performance);
    let state = AppState::new(repo, config, dir.path().join("config.json")).with_performance(live, Arc::new(test));
    App { router: WebServer::build_router(state.clone()), state, fake, slots, token, dir }
}

impl App {
    async fn send(&self, method: &str, uri: &str, body: Option<Value>) -> (StatusCode, Value) {
        let req = Request::builder()
            .method(method)
            .uri(uri)
            .header("cookie", format!("omni_session={}", self.token))
            .header("content-type", "application/json")
            .header("x-omni-request", "1")
            .header("host", "mcr.local")
            .header("origin", "http://mcr.local")
            .body(body.map_or_else(Body::empty, |b| Body::from(b.to_string())))
            .unwrap();
        let addr: std::net::SocketAddr = "127.0.0.1:51000".parse().unwrap();
        let res = self.router.clone().layer(MockConnectInfo(addr)).oneshot(req).await.unwrap();
        let status = res.status();
        let bytes = res.into_body().collect().await.unwrap().to_bytes();
        (status, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
    }
    /// The two tuned settings as config.json has them.
    fn saved(&self) -> (GpuDecode, usize, bool) {
        let c = AppConfig::load_from_file(self.dir.path().join("config.json")).unwrap();
        (c.performance.gpu_decode, c.max_concurrent_transcodes, c.performance.auto_tune)
    }
    fn tuned_rows(&self) -> usize {
        let log = self.state.repo.get_recent_audit_logs(200).unwrap();
        log.iter().filter(|r| format!("{r:?}").contains("Performance tuned")).count()
    }
    fn queue_job(&self) {
        let job = omni_core::models::NewJob::new("https://video.example/a", "1_TEST_CLIP", "TEST");
        self.state.repo.enqueue(&job, 24).unwrap();
    }
    async fn until(&self, what: &str, done: impl Fn(&App) -> bool) {
        for _ in 0..500 {
            if done(self) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("never: {what}");
    }
}

fn at(hour: u32) -> DateTime<Local> {
    Local.with_ymd_and_hms(2026, 12, 21, hour, 45, 0).unwrap()
}

const AS_1_3_0: (GpuDecode, usize, bool) = (GpuDecode::Off, 2, true);

/// One quiet night: measured, applied live and in config.json, one audit row,
/// and not again on this PC; another ffmpeg or CPU share is another PC.
#[tokio::test]
async fn a_quiet_night_tunes_the_pc_once_per_hardware() {
    let a = app();
    assert_eq!(nightly(&a.state, at(14)).await, TaskOutcome::Skipped, "a missed run at a daytime start");
    assert_eq!((a.saved(), a.fake.encodes.load(Ordering::SeqCst)), (AS_1_3_0, 0));

    assert_eq!(nightly(&a.state, at(4)).await, TaskOutcome::Ok);
    assert_eq!(a.saved(), (GpuDecode::Off, 1, true));
    assert_eq!(a.state.performance.get().gpu_decode, GpuDecode::Off, "the GPU was 50 % faster and is still the owner's choice");
    assert_eq!(a.state.config.read().await.max_concurrent_transcodes, 1);
    assert_eq!(a.slots.total(), 1);
    assert_eq!(a.tuned_rows(), 1);

    assert_eq!(nightly(&a.state, at(4)).await, TaskOutcome::Ok);
    assert_eq!(a.fake.encodes.load(Ordering::SeqCst), 4, "the same PC is not tested again");
    *a.fake.pc.lock().unwrap() = "PC-A with a new ffmpeg".into();
    assert_eq!(nightly(&a.state, at(4)).await, TaskOutcome::Ok);
    assert_eq!(a.fake.encodes.load(Ordering::SeqCst), 8);
    assert_eq!(a.tuned_rows(), 1, "nothing changed the second time");
    let (s, _) = a.send("POST", "/api/admin/settings/operation", Some(json!({ "performance_cpu_percent": 50 }))).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(nightly(&a.state, at(4)).await, TaskOutcome::Ok);
    assert_eq!(a.fake.encodes.load(Ordering::SeqCst), 12, "another CPU share is another test");
}

/// A job that waits keeps the test away without using up a night; one that
/// arrives ends it, and nothing is set. After three nights begun it waits for
/// the button.
#[tokio::test]
async fn a_job_ends_the_nightly_test_and_nothing_is_set() {
    let a = app();
    a.fake.hang.store(true, Ordering::SeqCst);
    let state = a.state.clone();
    let night = tokio::spawn(async move { nightly(&state, at(4)).await });
    a.until("the first encode", |a| a.fake.encodes.load(Ordering::SeqCst) == 1).await;
    assert!(a.slots.try_take_all().is_none(), "a job could encode beside the test");
    a.queue_job();
    assert_eq!(night.await.unwrap(), TaskOutcome::Skipped);
    assert!(a.slots.try_take_all().is_some(), "the job finds its encoder");
    assert_eq!((a.saved(), a.tuned_rows()), (AS_1_3_0, 0));
    let record = a.state.speed.as_ref().unwrap().test.record();
    assert!(record.last.is_none() && record.tuned_for.is_none() && record.applied.is_none(), "{record:?}");
    assert_eq!(record.tries, 1);

    assert_eq!(nightly(&a.state, at(4)).await, TaskOutcome::Skipped);
    assert_eq!(a.state.speed.as_ref().unwrap().test.record().tries, 1, "a busy night is not a try");
    let (s, body) = a.send("POST", "/api/admin/performance/test", None).await;
    assert_eq!((s, body["error"]["code"].as_str()), (StatusCode::CONFLICT, Some("JOBS_RUNNING")), "{body}");

    let b = app();
    b.state.speed.as_ref().unwrap().test.update_record(|r| (r.tries_for, r.tries) = (Some("PC-A; share 100 %".into()), 3)).unwrap();
    assert_eq!(nightly(&b.state, at(4)).await, TaskOutcome::Skipped);
    assert_eq!(b.fake.encodes.load(Ordering::SeqCst), 0, "three nights are enough");
    *b.fake.pc.lock().unwrap() = "PC-B".into();
    assert_eq!(nightly(&b.state, at(4)).await, TaskOutcome::Ok, "a new PC starts counting again");
}

/// A value set by hand switches the tuning off and says so; the button then
/// only shows its recommendation, and the night does nothing.
#[tokio::test]
async fn a_hand_set_value_switches_auto_off_and_the_button_only_recommends() {
    let a = app();
    let (_, r) = a.send("POST", "/api/admin/settings/operation", Some(json!({ "performance_low_priority": false }))).await;
    assert_eq!((r["auto_tune_off"].as_bool(), r["restart_required"].as_bool()), (Some(false), Some(false)), "{r}");
    assert!(!a.state.performance.get().low_priority, "in use without a restart");
    let (_, r) = a.send("POST", "/api/admin/settings/operation", Some(json!({ "max_concurrent_transcodes": 1 }))).await;
    assert_eq!((r["auto_tune_off"].as_bool(), r["restart_required"].as_bool()), (Some(true), Some(false)), "{r}");
    assert_eq!((a.saved(), a.slots.total()), ((GpuDecode::Off, 1, false), 1));
    let (_, r) = a.send("POST", "/api/admin/settings/operation", Some(json!({ "max_concurrent_transcodes": 6 }))).await;
    assert_eq!(r["restart_required"], true, "more than the worker pool started with: {r}");
    assert_eq!(nightly(&a.state, at(4)).await, TaskOutcome::Skipped);

    let (s, _) = a.send("POST", "/api/admin/performance/test", None).await;
    assert_eq!(s, StatusCode::OK);
    a.until("a result", |a| a.state.speed.as_ref().unwrap().test.record().last.is_some()).await;
    a.until("the end", |a| !a.state.speed.as_ref().unwrap().test.progress().running).await;
    assert_eq!(a.saved(), (GpuDecode::Off, 6, false), "nothing applied");
    let (_, doc) = a.send("GET", "/api/admin/performance/test", None).await;
    assert_eq!(doc["last"]["recommended"], json!({ "max_concurrent_transcodes": 1 }), "{doc}");
    assert_eq!((doc["auto_tune"].as_bool(), doc["applied"].is_null()), (Some(false), true));
}

/// The button applies its result when tuning is on; settings changed while
/// the test ran are not overwritten; cancel answers and changes nothing.
#[tokio::test]
async fn the_button_applies_its_result_and_a_cancel_or_a_change_meanwhile_does_not() {
    let a = app();
    a.fake.hang.store(true, Ordering::SeqCst);
    assert_eq!(a.send("POST", "/api/admin/performance/test", None).await.0, StatusCode::OK);
    a.until("the first encode", |a| a.fake.encodes.load(Ordering::SeqCst) == 1).await;
    let (s, body) = a.send("POST", "/api/admin/performance/test", None).await;
    assert_eq!((s, body["error"]["code"].as_str()), (StatusCode::CONFLICT, Some("ALREADY_RUNNING")));
    let (_, r) = a.send("POST", "/api/admin/performance/test/cancel", None).await;
    assert_eq!(r["status"], "cancelling");
    a.until("the cancel", |a| !a.state.speed.as_ref().unwrap().test.progress().running).await;
    let (_, doc) = a.send("GET", "/api/admin/performance/test", None).await;
    assert_eq!((doc["progress"]["ended"].as_str(), doc["last"].is_null()), (Some("cancelled"), true), "{doc}");
    assert_eq!(a.saved(), AS_1_3_0);

    a.fake.hang.store(false, Ordering::SeqCst);
    assert_eq!(a.send("POST", "/api/admin/performance/test", None).await.0, StatusCode::OK);
    a.until("the result", |a| a.tuned_rows() == 1).await;
    assert_eq!(a.saved(), (GpuDecode::Off, 1, true));

    // The settings the test started with are no longer in use.
    let b = app();
    b.state.performance.set(PerformanceConfig { cpu_percent: 50, ..PerformanceConfig::default() });
    assert_eq!(nightly(&b.state, at(4)).await, TaskOutcome::Ok);
    assert_eq!(b.saved(), AS_1_3_0);
}

/// A hand-set GPU that fails three times in a row: off for the running daemon,
/// said once in the audit and in the card; config.json, the number and another
/// card's save leave it so, and the next save of this card starts it again.
#[tokio::test]
async fn a_gpu_that_gives_up_is_off_until_the_next_save_of_the_card() {
    let a = app();
    let on = json!({ "performance_gpu_decode": "auto" });
    let (_, r) = a.send("POST", "/api/admin/settings/operation", Some(on.clone())).await;
    assert_eq!(r["auto_tune_off"], false, "the GPU is no part of the tuning: {r}");
    let file = || std::fs::read_to_string(a.dir.path().join("config.json")).unwrap();
    let before = file();
    let watch = tokio::spawn(watch_gpu(a.state.clone()));
    for _ in 0..3 {
        a.state.performance.note_gpu(false);
    }
    let rows = |a: &App| a.state.repo.get_recent_audit_logs(200).unwrap().iter().filter(|r| format!("{r:?}").contains("GPU decoding is off")).count();
    a.until("the audit row", |a| rows(a) == 1).await;
    let off = |a: &App| a.state.performance.get().gpu_decode == GpuDecode::Off;
    assert!(off(&a));
    assert_eq!(file(), before, "config.json was written");
    assert_eq!(a.send("GET", "/api/admin/performance/test", None).await.1["gpu_off_by_itself"], true);

    // Another card's save, and the night's tuning, do not start it again.
    a.send("POST", "/api/admin/settings/operation", Some(json!({ "retry_late_after_mins": 12 }))).await;
    assert_eq!(nightly(&a.state, at(4)).await, TaskOutcome::Ok);
    assert_eq!((a.saved(), off(&a)), ((GpuDecode::Auto, 1, true), true));
    a.send("POST", "/api/admin/settings/operation", Some(on)).await;
    assert!(!off(&a), "the save starts it again");
    assert_eq!(a.send("GET", "/api/admin/performance/test", None).await.1["gpu_off_by_itself"], false);
    assert_eq!(rows(&a), 1);
    watch.abort();
}

/// A number 1.3.0 has from the station's own config.json stays through every
/// test; the card says so and offers the rest.
#[tokio::test]
async fn a_number_set_by_hand_in_1_3_0_is_never_tuned() {
    for own in [4, 1] {
        let a = app_with(own);
        a.fake.two_pay.store(true, Ordering::SeqCst);
        assert_eq!(nightly(&a.state, at(4)).await, TaskOutcome::Ok);
        assert_eq!((a.saved(), a.slots.total()), ((GpuDecode::Off, own, true), own));
        let (_, doc) = a.send("GET", "/api/admin/performance/test", None).await;
        assert_eq!((doc["encodes_by_hand"].as_bool(), &doc["last"]["recommended"]["max_concurrent_transcodes"]), (Some(true), &json!(2)), "{doc}");
        // The button, and a record that was lost, follow the same rule.
        std::fs::write(a.dir.path().join("performance.json"), "{ half").unwrap();
        assert_eq!(a.send("POST", "/api/admin/performance/test", None).await.0, StatusCode::OK);
        a.until("the button's result", |a| a.state.speed.as_ref().unwrap().test.record().tuned_for.is_some()).await;
        assert_eq!(a.saved(), (GpuDecode::Off, own, true));
    }
}

/// The default and a number a test set may be tuned again; the same number
/// chosen by hand afterwards may not.
#[tokio::test]
async fn a_number_a_test_set_can_be_tuned_again() {
    let a = app();
    assert_eq!(nightly(&a.state, at(4)).await, TaskOutcome::Ok);
    assert_eq!(a.saved().1, 1);
    a.fake.two_pay.store(true, Ordering::SeqCst);
    *a.fake.pc.lock().unwrap() = "PC-B".into();
    assert_eq!(nightly(&a.state, at(4)).await, TaskOutcome::Ok);
    assert_eq!((a.saved().1, a.slots.total()), (2, 2), "back to two");

    a.fake.two_pay.store(false, Ordering::SeqCst);
    *a.fake.pc.lock().unwrap() = "PC-C".into();
    assert_eq!(nightly(&a.state, at(4)).await, TaskOutcome::Ok);
    assert_eq!(a.saved().1, 1);
    for body in [json!({ "max_concurrent_transcodes": 3 }), json!({ "max_concurrent_transcodes": 1 }), json!({ "performance_auto_tune": true })] {
        assert_eq!(a.send("POST", "/api/admin/settings/operation", Some(body)).await.0, StatusCode::OK);
    }
    a.fake.two_pay.store(true, Ordering::SeqCst);
    *a.fake.pc.lock().unwrap() = "PC-D".into();
    assert_eq!(nightly(&a.state, at(4)).await, TaskOutcome::Ok);
    assert_eq!(a.saved(), (GpuDecode::Off, 1, true), "chosen by hand since");
}

/// config.json edited while the daemon runs, soundly or with a typo, is not
/// written over by an unattended save, and nothing is tuned.
#[tokio::test]
async fn an_unattended_save_never_replaces_an_edited_config_file() {
    type Edit = fn(&str) -> String;
    let edits: [(&str, Edit); 3] = [
        ("a value", |t| t.replace("\"web_port\": 8080", "\"web_port\": 8099")),
        ("a typo", |t| t.replacen('{', "{,", 1)),
        ("an unknown key", |t| t.replacen('{', "{ \"web_prt\": 1,", 1)),
    ];
    for (what, edit) in edits {
        let a = app();
        let path = a.dir.path().join("config.json");
        let edited = edit(&std::fs::read_to_string(&path).unwrap());
        std::fs::write(&path, &edited).unwrap();
        assert_eq!(nightly(&a.state, at(4)).await, TaskOutcome::Ok);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), edited, "{what}: written over");
        assert_eq!((a.slots.total(), a.tuned_rows()), (2, 0), "{what}");
        assert!(a.state.speed.as_ref().unwrap().test.record().tuned_for.is_none(), "{what}: taken for done");
    }
}

/// config.json was saved in an ANSI editor before the start: the daemon runs on its last good
/// copy and has seen these very bytes. An unattended save must not write them back damaged.
/// Negative control: with a lossy decode the file is written over.
#[tokio::test]
async fn an_unattended_save_never_rewrites_a_file_that_is_not_utf8() {
    let a = app();
    let path = a.dir.path().join("config.json");
    let mut bytes = std::fs::read(&path).unwrap();
    let key = b"\"watchfolder_path\": \"";
    let i = bytes.windows(key.len()).position(|w| w == key).unwrap() + key.len();
    bytes.insert(i, 0xC1);
    std::fs::write(&path, &bytes).unwrap();
    *a.state.config_file_seen.lock().unwrap() = bytes.clone();
    assert_eq!(nightly(&a.state, at(4)).await, TaskOutcome::Ok);
    assert!(std::fs::read(&path).unwrap() == bytes, "written over");
    assert_eq!((a.slots.total(), a.tuned_rows()), (2, 0));
}

/// An environment override lives in the daemon only: an unattended save writes
/// the tuned number and nothing else, and a second one still may.
#[tokio::test]
async fn an_unattended_save_writes_only_the_tuned_settings() {
    let a = app();
    a.state.config.write().await.web_port = 9999;
    for (pc, two) in [("PC-A", false), ("PC-B", true)] {
        *a.fake.pc.lock().unwrap() = pc.into();
        a.fake.two_pay.store(two, Ordering::SeqCst);
        assert_eq!(nightly(&a.state, at(4)).await, TaskOutcome::Ok);
        assert_eq!(a.saved(), (GpuDecode::Off, if two { 2 } else { 1 }, true), "{pc}");
        assert_eq!(AppConfig::load_from_file(a.dir.path().join("config.json")).unwrap().web_port, 8080, "the override was written");
    }
}

/// A page opened before the night saves one field in the morning: the tuned
/// values stay, and so does the tuning.
#[tokio::test]
async fn a_partial_save_leaves_the_tuned_values_alone() {
    let a = app();
    assert_eq!(nightly(&a.state, at(4)).await, TaskOutcome::Ok);
    let (s, r) = a.send("POST", "/api/admin/settings/operation", Some(json!({ "performance_low_priority": false }))).await;
    assert_eq!((s, r["auto_tune_off"].as_bool()), (StatusCode::OK, Some(false)));
    assert_eq!(a.saved(), (GpuDecode::Off, 1, true));
    let js = include_str!("../assets/static/admin-settings.js");
    assert!(js.contains("  performance_gpu_decode: wf('perf-gpu').value,\n  ...changedPerformance(),\n}));"), "the card sends every field");
    assert!(js.contains(".filter(([key, value]) => value !== perfShown[key]));"), "unchanged fields are sent too");
}
