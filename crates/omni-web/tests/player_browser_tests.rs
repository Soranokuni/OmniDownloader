//! P23.4: the video window's own behaviour, in a real browser on the shipped
//! modules (`player_page/checks.js`): the arithmetic of the times, one seek at
//! a time, the keyboard, what is sent, and what closing frees. P27.2: the
//! desk's, the panel's and the journalist's page (`desk_page/checks.js`): what
//! sticks, folds, scrolls and rings. The video and the server are faked in the
//! page, so no ffmpeg, network or service is needed; without Chrome or Edge the
//! tests are skipped with a warning.

use std::collections::HashMap;
use std::time::Duration;

use axum::extract::{Path as AxumPath, Query};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::get;
use omni_browser::browser::HeadlessBrowserManager;

const PAGE: &str = r#"<!doctype html><meta charset="utf-8"><link rel="stylesheet" href="/static/app.css"><link rel="stylesheet" href="/static/status.css">
<body><button id="opener">x</button><pre id="result">DID NOT RUN</pre>
<script type="module">
const out = document.getElementById('result');
try {
  const { run, checks } = await import('/checks.js');
  const failed = await run();
  out.textContent = failed.length ? failed.map((f) => `FAILED ${f}`).join('\n') : `ALL ${checks.length} PASSED`;
} catch (e) { out.textContent = `FAILED to run: ${e.message}`; }
</script>"#;

/// 24 numbered frames of 160×90, as the server's strip.
fn strip() -> String {
    let frames: String = (0..24)
        .map(|i| format!("<rect x='{}' width='160' height='90' fill='hsl({} 35% 38%)'/><text x='{}' y='58' font-size='34' fill='#fff'>{i}</text>", i * 160, i * 15, i * 160 + 62))
        .collect();
    format!("<svg xmlns='http://www.w3.org/2000/svg' width='3840' height='90'>{frames}</svg>")
}

async fn asset(AxumPath(name): AxumPath<String>) -> Response {
    let file = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("assets/static").join(&name);
    let mime = match name.rsplit('.').next() {
        Some("js") => "text/javascript",
        Some("css") => "text/css",
        _ => "image/svg+xml",
    };
    match std::fs::read(file) {
        Ok(bytes) => ([(header::CONTENT_TYPE, mime)], bytes).into_response(),
        Err(_) => StatusCode::NOT_FOUND.into_response(),
    }
}

/// A shipped page for a frame: its requests go to the server faked by the page around it, and
/// `still=1` leaves its module out.
async fn page_in_frame(AxumPath(name): AxumPath<String>, Query(query): Query<HashMap<String, String>>) -> Response {
    let file = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("assets").join(&name);
    let Ok(html) = std::fs::read_to_string(file) else { return StatusCode::NOT_FOUND.into_response() };
    let html = html.replacen("<head>", "<head><script src=\"/fake.js\"></script>", 1);
    let html = if query.contains_key("still") { html.replace("<script type=\"module\"", "<script type=\"text/plain\"") } else { html };
    Html(html).into_response()
}

/// A held video's preview, by ranges as the server's: a minute of silence, which a `<video>` plays; its contact sheet, a picture.
async fn preview(AxumPath((_, kind)): AxumPath<(i64, String)>, headers: HeaderMap) -> Response {
    if kind != "video" {
        return ([(header::CONTENT_TYPE, "image/svg+xml")], "<svg xmlns='http://www.w3.org/2000/svg' width='640' height='270'/>").into_response();
    }
    let (rate, len) = (8000u32, 60 * 8000u32);
    let mut wav = Vec::from(*b"RIFF");
    wav.extend((36 + len).to_le_bytes());
    wav.extend(*b"WAVEfmt ");
    wav.extend(16u32.to_le_bytes());
    // PCM, one channel, 8 bits.
    wav.extend([1, 0, 1, 0]);
    wav.extend(rate.to_le_bytes());
    wav.extend(rate.to_le_bytes());
    wav.extend([1, 0, 8, 0]);
    wav.extend(*b"data");
    wav.extend(len.to_le_bytes());
    wav.resize(wav.len() + len as usize, 128);
    let total = wav.len();
    let from = headers.get(header::RANGE).and_then(|r| r.to_str().ok()?.strip_prefix("bytes=")?.split('-').next()?.parse().ok()).unwrap_or(0usize).min(total - 1);
    let range = format!("bytes {from}-{}/{total}", total - 1);
    (StatusCode::PARTIAL_CONTENT, [(header::CONTENT_TYPE, "audio/wav".to_string()), (header::ACCEPT_RANGES, "bytes".into()), (header::CONTENT_RANGE, range)], wav.split_off(from)).into_response()
}

/// What a framed page gets before its module: the faked server, no event stream, and a
/// ResizeObserver by the clock, as a browser that only dumps the page draws no frames to run its own.
const FAKE_SERVER: &str = "window.fetch = (...args) => parent.fakeFetch(...args);
window.EventSource = class { close() {} };
window.ResizeObserver = class {
  constructor(changed) { this.changed = changed; this.timers = []; }
  observe(node) {
    let was = '';
    this.timers.push(setInterval(() => {
      const now = `${node.offsetWidth}/${node.offsetHeight}`;
      if (now !== was) { was = now; this.changed([]); }
    }, 20));
  }
  disconnect() { this.timers.splice(0).forEach(clearInterval); }
};";

fn unescaped(html: &str) -> String {
    html.replace("&lt;", "<").replace("&gt;", ">").replace("&amp;", "&")
}

/// Run `checks` in the installed browser and fail with what the page says.
async fn passes_in_a_browser(what: &str, checks: &'static str) {
    let Some(browser) = HeadlessBrowserManager::installed_browsers().into_iter().next() else {
        eprintln!("WARNING: skipping {what} -- no Chrome/Edge installed");
        return;
    };
    let js = |body: &'static str| get(move || async move { ([(header::CONTENT_TYPE, "text/javascript")], body) });
    let app = axum::Router::new()
        .route("/", get(|| async { Html(PAGE) }))
        .route("/checks.js", js(checks))
        .route("/fake.js", js(FAKE_SERVER))
        .route("/page/:name", get(page_in_frame))
        .route("/static/:name", get(asset))
        .route("/api/jobs/:id/preview/:kind", get(preview))
        .route("/api/jobs/:id/source/strip", get(|| async { ([(header::CONTENT_TYPE, "image/svg+xml")], strip()) }));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let at = format!("http://{}/", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, app).await });

    let profile = tempfile::tempdir().unwrap();
    let args = [
        "--headless=new", "--disable-gpu", "--no-first-run", "--no-default-browser-check", "--disable-extensions", "--disable-background-networking",
        "--window-size=1366,768", "--virtual-time-budget=120000", "--dump-dom",
    ];
    let args = args.iter().map(|a| a.to_string()).chain([format!("--user-data-dir={}", profile.path().display()), at]);
    let out = omni_core::process::run_capture(&browser, args, Duration::from_secs(90)).await.unwrap();
    server.abort();

    let said = out.stdout.split("<pre id=\"result\">").nth(1).and_then(|s| s.split("</pre>").next()).map(unescaped);
    let said = said.unwrap_or_else(|| panic!("the browser gave no page: {}", out.stderr_tail));
    assert!(said.starts_with("ALL ") && said.ends_with(" PASSED"), "\n{said}");
}

#[tokio::test(flavor = "multi_thread")]
async fn the_video_window_does_what_the_operator_expects() {
    passes_in_a_browser("the video window test", include_str!("player_page/checks.js")).await;
}

/// P27.2: the ten fixes of the browser audit, each on the page or the module it is in.
#[tokio::test(flavor = "multi_thread")]
async fn the_pages_do_what_the_audit_asked() {
    passes_in_a_browser("the desk page test", include_str!("desk_page/checks.js")).await;
}
