//! The desk's side of a long video (P23.3): the choice and its refusals, and
//! the source to watch. The files come from invented jobs; the preview tests
//! use the real ffmpeg and are skipped with a warning where `bin\` has none.

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::time::Duration;

use axum::body::Body;
use axum::extract::connect_info::MockConnectInfo;
use axum::http::{HeaderMap, Request, StatusCode};
use http_body_util::BodyExt;
use serde_json::{json, Value};
use tower::ServiceExt;

use omni_broadcast::source_preview::SourcePreviews;
use omni_core::config::AppConfig;
use omni_core::models::{JobStatus, NewJob, ProcessedMail, UserRole};
use omni_core::repository::Repository;
use omni_web::server::WebServer;
use omni_web::state::AppState;

const OWNER: &str = "w1";
const MAIL: &str = "<clip@mail.example>";

struct App {
    router: axum::Router,
    repo: Repository,
    token: String,
    busy: omni_core::busy::BusyJobs,
    dir: tempfile::TempDir,
}

fn bin(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../bin").join(name)
}

fn app() -> App {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let repo = Repository::new(root.join("omni.db")).unwrap();
    let id = repo.create_user("desk@seed.example", "correct-horse-battery", UserRole::OpenMcr, "Desk", None).unwrap();
    let token = omni_core::auth::generate_session_token();
    repo.create_session(id, &token, 1).unwrap();
    std::fs::create_dir_all(root.join("archive")).unwrap();
    let archive = omni_core::archive::ArchiveSettings::new(root.join("archive"), 14);
    let delivery = omni_web::admin_delivery::LiveDelivery::new(
        omni_broadcast::pipeline::DeliveryPaths::new(root.join("watch"), Some(archive)),
        omni_core::paths::AppPaths::with_root(root, "config.json"),
    );
    let state = AppState::new(repo.clone(), AppConfig::default(), root.join("config.json"))
        .with_temp_dir(root.join("temp"))
        .with_delivery(delivery)
        .with_previews(SourcePreviews::new(&bin("ffmpeg.exe"), &bin("ffprobe.exe")));
    let busy = state.busy_jobs.clone();
    App { router: WebServer::build_router(state), repo, token, busy, dir }
}

impl App {
    async fn raw(&self, method: &str, uri: &str, body: Option<Value>, range: Option<&str>) -> (StatusCode, HeaderMap, Vec<u8>) {
        let mut req = Request::builder()
            .method(method)
            .uri(uri)
            .header("cookie", format!("omni_session={}", self.token))
            .header("host", "mcr.local")
            .header("x-omni-request", "1")
            .header("origin", "http://mcr.local")
            .header("content-type", "application/json");
        if let Some(r) = range {
            req = req.header("range", r);
        }
        let body = body.map_or_else(Body::empty, |b| Body::from(b.to_string()));
        let res = self
            .router
            .clone()
            .layer(MockConnectInfo("127.0.0.1:50000".parse::<SocketAddr>().unwrap()))
            .oneshot(req.body(body).unwrap())
            .await
            .unwrap();
        let (status, headers) = (res.status(), res.headers().clone());
        (status, headers, res.into_body().collect().await.unwrap().to_bytes().to_vec())
    }

    async fn send(&self, method: &str, uri: &str, body: Option<Value>) -> (StatusCode, Value) {
        let (status, _, bytes) = self.raw(method, uri, body, None).await;
        (status, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
    }

    fn job(&self, n: u32) -> i64 {
        let mut j = NewJob::new(format!("https://video.example/watch?v={n}&t=1m30s"), format!("{n}_SEED_LONG"), "SEED");
        j.email_message_id = Some(MAIL.into());
        let id = self.repo.enqueue(&j, 0).unwrap().job_id();
        assert!(self.repo.lease_job_by_id(id, OWNER, 600).unwrap());
        id
    }

    /// A job that waits for the choice, `secs` long, with `file` kept.
    fn waiting(&self, n: u32, secs: f64, file: Option<&Path>) -> i64 {
        let id = self.job(n);
        let kept = file.map(|f| omni_core::clip::keep_source(&self.dir.path().join("temp"), id, f).unwrap());
        assert!(self.repo.wait_for_clip(id, OWNER, kept.as_deref(), secs, "long").unwrap());
        id
    }

    async fn film(&self, name: &str) -> Option<PathBuf> {
        if !bin("ffmpeg.exe").is_file() || !bin("ffprobe.exe").is_file() {
            eprintln!("WARNING: skipping the source preview API test -- ffmpeg/ffprobe not in bin/");
            return None;
        }
        let out = self.dir.path().join(name);
        let args = ["-v", "error", "-f", "lavfi", "-i", "testsrc=s=320x240:r=25:d=4", "-c:v", "libx264", "-preset", "ultrafast", "-pix_fmt", "yuv420p"];
        let args = args.iter().map(|s| s.to_string()).chain([out.to_string_lossy().into_owned()]);
        let made = omni_core::process::run_capture(&bin("ffmpeg.exe"), args, Duration::from_secs(60)).await.unwrap();
        assert!(made.success, "{}", made.stderr_tail);
        Some(out)
    }

    async fn prepared(&self, id: i64) -> Value {
        let uri = format!("/api/jobs/{id}/source");
        let (status, first) = self.send("POST", &format!("{uri}/prepare"), Some(json!({}))).await;
        assert_eq!(status, StatusCode::OK, "{first}");
        for _ in 0..600 {
            let (_, s) = self.send("GET", &uri, None).await;
            if s["busy"] == false {
                return s;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!("the preparation does not end");
    }
}

#[tokio::test]
async fn the_desk_chooses_a_piece_once() {
    let app = app();
    let id = app.waiting(1, 2820.0, None);
    let uri = format!("/api/jobs/{id}/clip");
    let ask = json!({ "in_ms": 750_010, "out_ms": 945_000 });
    // Two people at once: one choice stands, the other is told.
    let (a, b) = tokio::join!(app.send("POST", &uri, Some(ask.clone())), app.send("POST", &uri, Some(json!({ "whole": true }))));
    let mut codes = [a.0, b.0];
    codes.sort();
    assert_eq!(codes, [StatusCode::OK, StatusCode::CONFLICT], "{a:?} {b:?}");
    let (won, lost) = if a.0 == StatusCode::OK { (a.1, b.1) } else { (b.1, a.1) };
    assert_eq!((won["status"].as_str(), won["job"]["status"].as_str()), (Some("ok"), Some("PENDING")), "{won}");
    assert!(lost.to_string().contains("NOT_WAITING_FOR_CLIP"), "{lost}");

    let id = app.waiting(2, 2820.0, None);
    let (status, won) = app.send("POST", &format!("/api/jobs/{id}/clip"), Some(ask)).await;
    assert_eq!(status, StatusCode::OK);
    let job = app.repo.get_job(id).unwrap().unwrap();
    assert_eq!((job.status, job.clip_state.as_deref(), job.clip_in_ms, job.clip_out_ms), (JobStatus::Pending, Some("cut"), Some(750_000), Some(945_000)));
    assert_eq!((won["job"]["clip_in_ms"].as_i64(), won["job"]["source_secs"].as_f64()), (Some(750_000), Some(2820.0)));
    let audit = app.repo.get_recent_audit_logs(10).unwrap();
    assert!(audit.iter().any(|a| a.message.contains(&format!("Job #{id}")) && a.message.contains("750.00 s to 945.00 s")), "{audit:?}");
}

#[tokio::test]
async fn a_choice_that_cannot_be_made_is_refused_and_changes_nothing() {
    let app = app();
    let id = app.waiting(1, 60.0, None);
    let long = app.waiting(2, 11_000.0, None);
    let clip = |id: i64| format!("/api/jobs/{id}/clip");
    for (job, body) in [
        (id, json!({ "in_ms": 5000, "out_ms": 5000 })),
        (id, json!({ "in_ms": 5000, "out_ms": 4000 })),
        (id, json!({ "in_ms": 5000, "out_ms": 5900 })),
        (id, json!({ "in_ms": -10, "out_ms": 5900 })),
        (id, json!({ "in_ms": 50_000, "out_ms": 61_100 })),
        (id, json!({ "in_ms": 0, "out_ms": 5000, "whole": true })),
        (id, json!({ "in_ms": 0 })),
        (id, json!({})),
        (id, json!({ "whole": false })),
        (long, json!({ "whole": true })),
        (long, json!({ "in_ms": 0, "out_ms": 10_801_000 })),
    ] {
        let (status, json) = app.send("POST", &clip(job), Some(body.clone())).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}: {json}");
        assert_eq!(app.repo.get_job(job).unwrap().unwrap().clip_state.as_deref(), Some("wait"), "{body}");
    }
    // Up to a second past the end is the end.
    assert_eq!(app.send("POST", &clip(id), Some(json!({ "in_ms": 50_000, "out_ms": 60_900 }))).await.0, StatusCode::OK);
    assert_eq!(app.repo.get_job(id).unwrap().unwrap().clip_out_ms, Some(60_000));
    // A job that never asked, and none at all.
    let other = app.job(3);
    assert_eq!(app.send("POST", &clip(other), Some(json!({ "whole": true }))).await.0, StatusCode::CONFLICT);
    assert_eq!(app.send("POST", &clip(999), Some(json!({ "whole": true }))).await.0, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn the_source_of_a_waiting_job_is_watched_and_seeked() {
    let app = app();
    let Some(film) = app.film("film.mp4").await else { return };
    let bytes = std::fs::read(&film).unwrap();
    let text = "https://video.example/watch?v=1&t=1m30s\nαπό 0:01 έως 0:03\nδελτίο 20:00-21:00\n1:10-1:20";
    app.repo
        .record_processed_mail(&ProcessedMail { internet_message_id: MAIL.into(), outcome: "JOBS".into(), jobs_json: "[]".into(), body_text: Some(text.into()), ..Default::default() })
        .unwrap();
    let id = app.waiting(1, 4.0, Some(&film));
    let uri = format!("/api/jobs/{id}/source");

    let (status, s) = app.send("GET", &uri, None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        s,
        json!({
            "state": "idle", "duration_secs": 4.0, "play": null, "percent": 0, "strip": false, "busy": false, "error": null,
            "clip": { "state": "wait", "in_ms": null, "out_ms": null, "whole_allowed": true, "can_choose_piece": true, "max_len_ms": 10_800_000 },
            // The link's 1m30s and the text's 1:10 lie past the end.
            "hints": [{ "in_ms": 1000, "out_ms": 3000, "text": "από 0:01 έως 0:03" }],
        })
    );
    assert_eq!(app.raw("GET", &format!("{uri}/video"), None, None).await.0, StatusCode::NOT_FOUND, "served before it is ready");

    let s = app.prepared(id).await;
    assert_eq!((&s["state"], &s["play"], &s["strip"]), (&json!("ready"), &json!("direct"), &json!(true)), "{s}");
    let (status, headers, body) = app.raw("GET", &format!("{uri}/video"), None, Some("bytes=100-199")).await;
    assert_eq!((status, body.as_slice()), (StatusCode::PARTIAL_CONTENT, &bytes[100..200]));
    assert_eq!(headers["content-range"], format!("bytes 100-199/{}", bytes.len()));
    assert_eq!((&headers["content-type"], &headers["cache-control"]), (&"video/mp4".parse().unwrap(), &"no-store".parse().unwrap()));
    let (status, headers, body) = app.raw("GET", &format!("{uri}/strip"), None, None).await;
    assert!(status == StatusCode::OK && headers["content-type"] == "image/jpeg" && body.starts_with(&[0xFF, 0xD8]));
    // The file's name on the server is not the desk's.
    let (_, list) = app.send("GET", "/api/jobs?view=review", None).await;
    assert!(list.to_string().contains("clip_state") && !list.to_string().contains("clip_source"), "{list}");

    // The choice does not wait for a preview, nor the preview's end for it.
    app.send("POST", &format!("{uri}/prepare"), Some(json!({ "proxy": true }))).await;
    assert_eq!(app.send("POST", &format!("/api/jobs/{id}/clip"), Some(json!({ "whole": true }))).await.0, StatusCode::OK);
}

/// Only the archive's own file, the attachment's own and the kept one are
/// served, whatever a row says.
#[tokio::test]
async fn no_file_outside_its_folder_is_served() {
    let app = app();
    let Some(film) = app.film("film.mp4").await else { return };
    let root = app.dir.path();
    let day = root.join("archive/2026/12/22");
    std::fs::create_dir_all(&day).unwrap();
    std::fs::copy(&film, day.join("1.mp4")).unwrap();
    let state_of = |s: &Value| s["state"].as_str().unwrap().to_string();

    let archived = |n: u32, path: PathBuf| {
        let id = app.job(n);
        assert!(app.repo.set_archived_source(id, OWNER, &path.to_string_lossy()).unwrap());
        id
    };
    let good = archived(1, day.join("1.mp4"));
    assert_eq!(state_of(&app.prepared(good).await), "ready");
    assert_eq!(app.raw("GET", &format!("/api/jobs/{good}/source/video"), None, Some("bytes=0-9")).await.0, StatusCode::PARTIAL_CONTENT);
    assert!(root.join("temp/preview_src").join(good.to_string()).join("strip.jpg").is_file());

    let bad = [film.clone(), day.join("../../../../film.mp4"), day.join("gone.mp4"), root.join("archive")];
    for (n, path) in bad.into_iter().enumerate() {
        let id = archived(n as u32 + 2, path.clone());
        assert_eq!(state_of(&app.prepared(id).await), "absent", "{path:?}");
        assert_eq!(app.raw("GET", &format!("/api/jobs/{id}/source/video"), None, None).await.0, StatusCode::NOT_FOUND, "{path:?}");
    }
    // An attachment's own file, and one recorded elsewhere.
    let own = root.join("temp/attachments/9/clip.mp4");
    std::fs::create_dir_all(own.parent().unwrap()).unwrap();
    std::fs::copy(&film, &own).unwrap();
    for (n, path, want) in [(20, own, "idle"), (21, film.clone(), "absent")] {
        let mut j = NewJob::new(format!("attachment://m{n}@seed.example/1"), format!("{n}_SEED_LONG"), "SEED");
        j.status = JobStatus::ManualDownload;
        let id = app.repo.enqueue(&j, 0).unwrap().job_id();
        assert!(app.repo.attach_source(id, &path.to_string_lossy()).unwrap());
        assert_eq!(state_of(&app.send("GET", &format!("/api/jobs/{id}/source"), None).await.1), want);
    }
    // A waiting job without its file does not show an earlier run's.
    let id = archived(30, day.join("1.mp4"));
    assert!(app.repo.wait_for_clip(id, OWNER, None, 4.0, "long").unwrap());
    assert_eq!(state_of(&app.send("GET", &format!("/api/jobs/{id}/source"), None).await.1), "absent");
}

/// The page reads one flag, on the job and beside its source, for the first
/// choice and for another after a cancel; a worker still stopping closes it.
#[tokio::test]
async fn the_desk_can_choose_again_after_a_cancel() {
    let app = app();
    let id = app.waiting(1, 2820.0, None);
    let clip = format!("/api/jobs/{id}/clip");
    let flags = || async {
        let (_, job) = app.send("GET", &format!("/api/jobs/{id}"), None).await;
        let (_, source) = app.send("GET", &format!("/api/jobs/{id}/source"), None).await;
        (job["job"]["can_choose_piece"].clone(), source["clip"]["can_choose_piece"].clone())
    };
    assert_eq!(flags().await, (json!(true), json!(true)));
    assert_eq!(app.send("POST", &clip, Some(json!({ "in_ms": 0, "out_ms": 5000 }))).await.0, StatusCode::OK);
    assert_eq!(flags().await, (json!(false), json!(false)));
    app.repo.cancel_job(id).unwrap();
    let busy = app.busy.guard(id, OWNER);
    assert_eq!(flags().await, (json!(false), json!(false)));
    let (status, why) = app.send("POST", &clip, Some(json!({ "whole": true }))).await;
    assert!(status == StatusCode::CONFLICT && why.to_string().contains("STILL_STOPPING"), "{why}");
    drop(busy);
    assert_eq!(flags().await, (json!(true), json!(true)));
    assert_eq!(app.send("POST", &clip, Some(json!({ "in_ms": 7000, "out_ms": 9000 }))).await.0, StatusCode::OK);
    assert_eq!(app.repo.get_job(id).unwrap().unwrap().clip_in_ms, Some(7000));
}

/// What the page is told of a failure is a code, never the server's paths.
#[tokio::test]
async fn a_failed_preview_says_a_code_and_no_path() {
    let app = app();
    let Some(_) = app.film("film.mp4").await else { return };
    let bad = app.dir.path().join("bad.mp4");
    std::fs::write(&bad, b"not a video").unwrap();
    let id = app.waiting(1, 60.0, Some(&bad));
    let s = app.prepared(id).await;
    assert_eq!((&s["state"], &s["error"]), (&json!("failed"), &json!("UNREADABLE")));
    assert!(!s.to_string().contains("source.mp4") && !s.to_string().contains("temp"), "{s}");
}

impl App {
    fn sql(&self, sql: &str) {
        rusqlite::Connection::open(self.dir.path().join("omni.db")).unwrap().execute_batch(sql).unwrap();
    }

    /// (`has_source`, `link_title`) in the list, on the job alone and in the
    /// opened mail: the three say the same.
    async fn card(&self, id: i64) -> (bool, Value) {
        let mail = MAIL.replace('<', "%3C").replace('>', "%3E").replace('@', "%40");
        let mut list = json!({ "jobs": [] });
        for view in ["live", "review", "completed"] {
            let (_, page) = self.send("GET", &format!("/api/jobs?view={view}"), None).await;
            list["jobs"].as_array_mut().unwrap().extend(page["jobs"].as_array().unwrap_or_else(|| panic!("{page}")).iter().cloned());
        }
        let (_, one) = self.send("GET", &format!("/api/jobs/{id}"), None).await;
        let (_, view) = self.send("GET", &format!("/api/mails/view?key={mail}"), None).await;
        let of = |rows: &Value| rows.as_array().and_then(|a| a.iter().find(|j| j["id"] == id).cloned());
        let listed = of(&list["jobs"]).unwrap_or_else(|| panic!("{list}"));
        let opened = of(&view["jobs"]).unwrap_or_else(|| panic!("{view}"));
        let said = |j: &Value| (j["has_source"].as_bool().expect("has_source"), j["link_title"].clone());
        assert_eq!((said(&listed), said(&opened)), (said(&one["job"]), said(&one["job"])));
        let all = format!("{list}{one}{view}");
        assert!(!all.contains("archived_source") && !all.contains("S:/"), "the archive's paths stay on the server");
        said(&listed)
    }
}

fn mail_with(app: &App) {
    app.repo
        .record_processed_mail(&ProcessedMail {
            internet_message_id: MAIL.into(),
            subject: Some("Long".into()),
            outcome: "JOBS".into(),
            jobs_json: "[]".into(),
            body_text: Some("text".into()),
            ..Default::default()
        })
        .unwrap();
}

/// «Προεπισκόπηση» is offered while the rules keep a file, and not after.
#[tokio::test]
async fn a_card_says_whether_its_source_is_still_kept() {
    let app = app();
    mail_with(&app);
    let kept = app.waiting(1, 60.0, None);
    app.sql(&format!("UPDATE queue SET clip_source = 'source.mp4' WHERE id = {kept}"));
    assert!(app.card(kept).await.0, "kept while it waits");
    app.sql(&format!("UPDATE queue SET updated_at = '2026-01-02T10:00:00+00:00' WHERE id = {kept}"));
    assert!(!app.card(kept).await.0, "the sweep took it after three days");

    let day = |back: i64| (chrono::Local::now() - chrono::Duration::days(back)).format("%Y/%m/%d").to_string();
    let plain = app.job(2);
    assert!(!app.card(plain).await.0, "nothing was kept");
    for (back, there) in [(2, true), (30, false)] {
        app.sql(&format!("UPDATE queue SET status = 'COMPLETED', archived_source = 'S:/archive/{}/{plain}_X.mp4' WHERE id = {plain}", day(back)));
        assert_eq!(app.card(plain).await.0, there, "archived {back} days ago, kept for 14");
    }
}

/// The link's own title is a second line only when it says more than the name.
#[tokio::test]
async fn a_card_repeats_no_title_its_name_already_says() {
    let app = app();
    mail_with(&app);
    let id = app.job(1);
    for (title, shown) in [("Λιμάνι: νέα δρομολόγια", true), ("Seed long", false), ("  ", false)] {
        app.sql(&format!("UPDATE queue SET source_title = '{title}' WHERE id = {id}"));
        let expected = if shown { json!(title) } else { Value::Null };
        assert_eq!(app.card(id).await.1, expected, "{title:?}");
    }
}
