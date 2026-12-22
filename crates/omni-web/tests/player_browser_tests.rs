//! P23.4: the video window's own behaviour, in a real browser on the shipped
//! modules (`player_page/checks.js`): the arithmetic of the times, one seek at
//! a time, the keyboard, what is sent, and what closing frees. The video and
//! the server are faked in the page, so no ffmpeg, network or service is
//! needed; without Chrome or Edge the test is skipped with a warning.

use std::time::Duration;

use axum::extract::Path as AxumPath;
use axum::http::{header, StatusCode};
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

fn unescaped(html: &str) -> String {
    html.replace("&lt;", "<").replace("&gt;", ">").replace("&amp;", "&")
}

#[tokio::test(flavor = "multi_thread")]
async fn the_video_window_does_what_the_operator_expects() {
    let Some(browser) = HeadlessBrowserManager::installed_browsers().into_iter().next() else {
        eprintln!("WARNING: skipping the video window test -- no Chrome/Edge installed");
        return;
    };
    let js = |body: &'static str| get(move || async move { ([(header::CONTENT_TYPE, "text/javascript")], body) });
    let app = axum::Router::new()
        .route("/", get(|| async { Html(PAGE) }))
        .route("/checks.js", js(include_str!("player_page/checks.js")))
        .route("/static/:name", get(asset))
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
