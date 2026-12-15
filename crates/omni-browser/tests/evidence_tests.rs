//! Page evidence capture (plan P10.1) against local pages in real Chrome/Edge.
//!
//! Skipped with a visible warning when no browser is installed.

use axum::http::header::CONTENT_TYPE;
use axum::response::Html;
use axum::routing::get;
use axum::Router;

use omni_browser::adblock::UnifiedAdBlocker;
use omni_browser::evidence::{classify, EvidenceClass};
use omni_browser::sniffer::StreamSniffer;
use omni_browser::BrowserError;

const NO_VIDEO_PAGE: &str = r#"<!doctype html><html><head><meta charset="utf-8">
<title>Fixture story</title>
<meta property="og:title" content="Fixture headline">
<meta itemprop="duration" content="PT1M30S">
<script type="application/ld+json">{"@type":"NewsArticle","headline":"Fixture headline"}</script>
</head><body>
<article><h1>Fixture story</h1><p>No video here.</p>
<div class="article-player"><span>player placeholder</span></div></article>
<script>setTimeout(() => fetch('/api/data.json').then(r => r.json()).catch(() => {}), 2000);</script>
</body></html>"#;

const HLS_PAGE: &str = r#"<!doctype html><html><head><meta charset="utf-8"><title>Fixture video</title></head><body>
<h1>Fixture video</h1>
<script>setTimeout(() => fetch('/v/master.m3u8').catch(() => {}), 2000);</script>
</body></html>"#;

const PROBE_PAGE: &str = r#"<!doctype html><html><head><meta charset="utf-8"><title>Fixture probe</title></head><body>
<h1>Fixture probe</h1>
<script>
navigator.requestMediaKeySystemAccess('com.widevine.alpha', [{initDataTypes:['cenc'], videoCapabilities:[{contentType:'video/mp4; codecs="avc1.42E01E"'}]}]).catch(() => {});
</script>
</body></html>"#;

const DRM_PAGE: &str = r#"<!doctype html><html><head><meta charset="utf-8"><title>Fixture protected</title></head><body>
<h1>Fixture protected</h1>
<script>
navigator.requestMediaKeySystemAccess('org.w3.clearkey', [{initDataTypes:['cenc','webm'], videoCapabilities:[{contentType:'video/mp4; codecs="avc1.42E01E"'}]}])
  .then(access => access.createMediaKeys())
  .then(keys => { const v = document.createElement('video'); document.body.appendChild(v); return v.setMediaKeys(keys); })
  .catch(() => {});
</script>
</body></html>"#;

const VIDEO_TAG_PAGE: &str = r#"<!doctype html><html><head><meta charset="utf-8"><title>Fixture clip</title></head><body>
<h1>Fixture clip</h1>
<video muted autoplay src="/v/clip.mp4"></video>
</body></html>"#;

const TEXT_PAGE: &str = r#"<!doctype html><html><head><meta charset="utf-8"><title>Fixture text</title></head><body>
<article><h1>Fixture text</h1><p>Only words here.</p></article>
</body></html>"#;

/// A page whose main thread hangs 0.8 s after it loads (P17.16): no script run in it ever answers.
const BUSY_PAGE: &str = "<!doctype html><title>busy</title><script>setTimeout(() => { for(;;){} }, 800);</script>";

const BLOCKED_PAGE: &str = r#"<!doctype html><html><head><meta charset="utf-8"><title>Just a moment</title></head><body>
<p>Checking your browser.</p></body></html>"#;

/// A valid 1×1 baseline JPEG (the same picture as omni-email's fixture 06).
const TINY_JPEG_B64: &str = "/9j/4AAQSkZJRgABAQAAAQABAAD/2wBDAP//////////////////////////////////////////////////////////////////////////////////////2wBDAf//////////////////////////////////////////////////////////////////////////////////////wAARCAABAAEDASIAAhEBAxEB/8QAFAABAAAAAAAAAAAAAAAAAAAACP/EABQQAQAAAAAAAAAAAAAAAAAAAAD/xAAUAQEAAAAAAAAAAAAAAAAAAAAA/8QAFBEBAAAAAAAAAAAAAAAAAAAAAP/aAAwDAQACEQMRAD8AKp//2Q==";

/// The eight bytes every PNG starts with: enough for an error image's body.
const PNG_SIGNATURE: [u8; 8] = [0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];

/// [`TINY_JPEG_B64`] decoded (standard alphabet; no crate needed for one picture).
fn tiny_jpeg() -> Vec<u8> {
    let value = |c: u8| match c {
        b'A'..=b'Z' => c - b'A',
        b'a'..=b'z' => c - b'a' + 26,
        b'0'..=b'9' => c - b'0' + 52,
        b'+' => 62,
        b'/' => 63,
        _ => panic!("not base64: {c}"),
    };
    let digits: Vec<u8> = TINY_JPEG_B64.bytes().filter(|&c| c != b'=').map(value).collect();
    let mut out = Vec::new();
    for chunk in digits.chunks(4) {
        let n = chunk.iter().enumerate().fold(0u32, |n, (i, &d)| n | (u32::from(d) << (18 - 6 * i)));
        out.extend_from_slice(&n.to_be_bytes()[1..chunk.len()]);
    }
    out
}

fn browser_installed() -> bool {
    // The pages here are served on this machine: the sniffer's egress proxy (P18.9) admits loopback for them.
    omni_core::egress_proxy::set_allow(omni_core::net::CidrSet::parse(&["127.0.0.0/8".to_string(), "::1/128".to_string()]).unwrap());
    [
        r"C:\Program Files\Google\Chrome\Application\chrome.exe",
        r"C:\Program Files (x86)\Google\Chrome\Application\chrome.exe",
        r"C:\Program Files (x86)\Microsoft\Edge\Application\msedge.exe",
        r"C:\Program Files\Microsoft\Edge\Application\msedge.exe",
    ]
    .iter()
    .any(|p| std::path::Path::new(p).exists())
}

async fn serve() -> std::net::SocketAddr {
    let app = Router::new()
        .route("/story", get(|| async { Html(NO_VIDEO_PAGE) }))
        .route("/video", get(|| async { Html(HLS_PAGE) }))
        .route("/drm", get(|| async { Html(DRM_PAGE) }))
        .route("/probe", get(|| async { Html(PROBE_PAGE) }))
        .route("/clip", get(|| async { Html(VIDEO_TAG_PAGE) }))
        .route("/text", get(|| async { Html(TEXT_PAGE) }))
        // P17.17: an article whose own path matches the "*/vast*" ad pattern.
        .route("/news/vast-majority-of-voters", get(|| async { Html(TEXT_PAGE) }))
        .route("/slash/", get(|| async { Html(TEXT_PAGE) }))
        .route(
            "/slash",
            get(|| async { (axum::http::StatusCode::MOVED_PERMANENTLY, [(axum::http::header::LOCATION, "/slash/")]) }),
        )
        .route(
            "/moved",
            get(|| async { (axum::http::StatusCode::FOUND, [(axum::http::header::LOCATION, "/login")]) }),
        )
        .route("/login", get(|| async { Html(TEXT_PAGE) }))
        .route("/busy", get(|| async { Html(BUSY_PAGE) }))
        // P15.5: a photo server's extension-less address, and a blocked video
        // answering with an error image.
        .route("/static-rsc-4/AbCdEf123", get(|| async { ([(CONTENT_TYPE, "image/jpeg")], tiny_jpeg()) }))
        .route(
            "/v/expired",
            get(|| async { (axum::http::StatusCode::FORBIDDEN, [(CONTENT_TYPE, "image/png")], PNG_SIGNATURE.to_vec()) }),
        )
        .route(
            "/blocked",
            get(|| async { (axum::http::StatusCode::FORBIDDEN, Html(BLOCKED_PAGE)) }),
        )
        .route("/v/clip.mp4", get(|| async { ([(CONTENT_TYPE, "video/mp4")], vec![0u8; 4096]) }))
        .route(
            "/api/data.json",
            get(|| async { ([(CONTENT_TYPE, "application/json")], r#"{"ok":true}"#) }),
        )
        .route(
            "/v/master.m3u8",
            get(|| async { ([(CONTENT_TYPE, "application/vnd.apple.mpegurl")], "#EXTM3U\n") }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    addr
}

/// One router on its own port (P17.17: the article and the consent dialog
/// must be on different sites).
async fn serve_app(app: Router) -> u16 {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    port
}

/// A CMP dialog in its own frame, as Sourcepoint serves it (P17.17).
const CONSENT_DIALOG: &str = r#"<!doctype html><html><body><p>We value your privacy</p>
<button title="Manage options">Manage</button>
<button title="Accept all" onclick="parent.postMessage('consent-accepted','*')">Accept all</button>
</body></html>"#;

/// An article whose player appears only after the dialog posts its consent.
fn gated_article(dialog: &str) -> String {
    format!(
        r#"<!doctype html><html><head><meta charset="utf-8"><title>Fixture gated</title></head><body>
<article><h1>Fixture gated</h1><div id="slot"></div></article>
{dialog}
<script>
window.addEventListener('message', (e) => {{
  if (e.data !== 'consent-accepted' || document.getElementById('gated-player')) return;
  const v = document.createElement('video'); v.id = 'gated-player'; v.muted = true;
  document.getElementById('slot').appendChild(v);
}});
</script></body></html>"#
    )
}

/// Serves the dialog on `localhost` and the article on `127.0.0.1`; returns the article's address.
async fn serve_gated(dialog_markup: impl Fn(u16) -> String) -> String {
    let dialog = Router::new().route("/dialog", get(|| async { Html(CONSENT_DIALOG) }));
    let cmp = serve_app(dialog.clone()).await;
    // `localhost` tries ::1 first, and on Windows a refused ::1 costs about 2 s
    // before the fallback to 127.0.0.1; the dialog answers on both.
    if let Ok(v6) = tokio::net::TcpListener::bind(("::1", cmp)).await {
        tokio::spawn(async move { axum::serve(v6, dialog).await.unwrap() });
    }
    let page = gated_article(&dialog_markup(cmp));
    let port = serve_app(Router::new().route("/article", get(move || async move { Html(page.clone()) }))).await;
    format!("http://127.0.0.1:{port}/article")
}

/// P17.17: the diagnostic run installs the same patterns as the sniff, so an
/// article whose path has "vast" in it is loaded, not blocked.
#[tokio::test]
async fn a_diagnostic_run_loads_an_article_whose_path_matches_an_ad_pattern() {
    if !browser_installed() {
        eprintln!("WARNING: skipping evidence test -- no Chrome/Edge installed");
        return;
    }
    let adblock = tempfile::tempdir().unwrap();
    UnifiedAdBlocker::init(adblock.path().to_path_buf());
    let addr = serve().await;

    let started = std::time::Instant::now();
    let url = format!("http://{addr}/news/vast-majority-of-voters");
    let run = StreamSniffer::diagnose(&url, 40);
    let (snap, diag) = tokio::time::timeout(std::time::Duration::from_secs(120), run).await.expect("the diagnostic run stalled");
    eprintln!("vast-path diagnostic run took {:?}", started.elapsed());

    let doc: Vec<_> = snap.network.iter().filter(|n| n.url.ends_with("/news/vast-majority-of-voters")).collect();
    eprintln!("document entries: {doc:?}");
    assert!(diag.complete, "the document was blocked: {doc:?}");
    assert!(
        snap.final_url.as_deref().is_some_and(|u| u.ends_with("/news/vast-majority-of-voters")),
        "{:?}",
        snap.final_url
    );
    assert!(doc.iter().any(|n| n.status == Some(200)), "network: {:?}", snap.network);
    assert_eq!(snap.title.as_deref(), Some("Fixture text"));
}

/// P17.17: a consent dialog in another site's frame is accepted by the
/// diagnostic run, so the player behind it is seen.
#[tokio::test]
async fn a_consent_dialog_in_another_sites_frame_is_accepted_by_the_diagnostic_run() {
    if !browser_installed() {
        eprintln!("WARNING: skipping evidence test -- no Chrome/Edge installed");
        return;
    }
    let adblock = tempfile::tempdir().unwrap();
    UnifiedAdBlocker::init(adblock.path().to_path_buf());
    let url = serve_gated(|cmp| {
        format!(r#"<iframe id="sp_message_iframe_900001" src="http://localhost:{cmp}/dialog" width="400" height="200"></iframe>"#)
    })
    .await;

    let started = std::time::Instant::now();
    let run = StreamSniffer::diagnose(&url, 40);
    let (snap, diag) = tokio::time::timeout(std::time::Duration::from_secs(120), run).await.expect("the diagnostic run stalled");
    eprintln!("consent-frame diagnostic run took {:?}", started.elapsed());

    assert!(
        snap.players.iter().any(|p| p.tag == "video" && p.html.contains("gated-player")),
        "players: {:?}",
        snap.players
    );
    assert!(diag.complete);
}

/// P17.17: a dialog whose frame appears only after the first consent round is
/// accepted by the second round (load + 6 s). The first round's click on a
/// first-layer banner is what opens the dialog, so it is late on any machine;
/// a timer after the load raced the second round on a slow runner.
#[tokio::test]
async fn a_consent_dialog_that_appears_late_is_accepted_by_the_second_round() {
    if !browser_installed() {
        eprintln!("WARNING: skipping evidence test -- no Chrome/Edge installed");
        return;
    }
    let adblock = tempfile::tempdir().unwrap();
    UnifiedAdBlocker::init(adblock.path().to_path_buf());
    let url = serve_gated(|cmp| {
        format!(
            r#"<button id="first-layer" title="Accept all">Accept all</button>
<script>document.getElementById('first-layer').addEventListener('click', (e) => {{
  e.target.remove();
  const f = document.createElement('iframe'); f.id = 'sp_message_iframe_900002';
  f.src = 'http://localhost:{cmp}/dialog'; f.width = '400'; f.height = '200';
  document.body.appendChild(f);
}});</script>"#
        )
    })
    .await;

    let started = std::time::Instant::now();
    let run = StreamSniffer::diagnose(&url, 40);
    let (snap, diag) = tokio::time::timeout(std::time::Duration::from_secs(120), run).await.expect("the diagnostic run stalled");
    eprintln!("late-consent diagnostic run took {:?}", started.elapsed());

    assert!(
        snap.players.iter().any(|p| p.tag == "video" && p.html.contains("gated-player")),
        "players: {:?}",
        snap.players
    );
    assert!(diag.complete);
}

#[tokio::test]
async fn a_page_without_video_keeps_what_the_browser_saw() {
    if !browser_installed() {
        eprintln!("WARNING: skipping evidence test -- no Chrome/Edge installed");
        return;
    }
    let adblock = tempfile::tempdir().unwrap();
    UnifiedAdBlocker::init(adblock.path().to_path_buf());
    let addr = serve().await;

    let sniffed = StreamSniffer::extract_with_evidence(&format!("http://{addr}/story"), 8).await;

    let err = sniffed.media.expect_err("the page has no video");
    assert!(
        matches!(err.downcast_ref::<BrowserError>(), Some(BrowserError::NoStreamFound(_))),
        "{err:#}"
    );
    let snap = sniffed.snapshot;
    let api = snap
        .network
        .iter()
        .find(|n| n.url.ends_with("/api/data.json"))
        .unwrap_or_else(|| panic!("network: {:?}", snap.network));
    assert_eq!(api.status, Some(200));
    assert_eq!(api.mime.as_deref(), Some("application/json"));
    assert_eq!(snap.title.as_deref(), Some("Fixture story"));
    assert!(snap.meta.iter().any(|(k, v)| k == "og:title" && v == "Fixture headline"), "{:?}", snap.meta);
    assert!(snap.meta.iter().any(|(k, v)| k == "duration" && v == "PT1M30S"), "itemprop meta: {:?}", snap.meta);
    assert!(snap.ld_json.iter().any(|j| j.contains("NewsArticle")), "{:?}", snap.ld_json);
    assert!(
        snap.players.iter().any(|p| p.html.contains("article-player") && p.in_article),
        "{:?}",
        snap.players
    );
    assert!(snap.html.as_deref().is_some_and(|h| h.contains("No video here")));
}

#[tokio::test]
async fn a_page_with_a_stream_returns_the_same_streams_and_carries_the_network_log_but_no_page_facts() {
    if !browser_installed() {
        eprintln!("WARNING: skipping evidence test -- no Chrome/Edge installed");
        return;
    }
    let adblock = tempfile::tempdir().unwrap();
    UnifiedAdBlocker::init(adblock.path().to_path_buf());
    let addr = serve().await;
    let url = format!("http://{addr}/video");

    let sniffed = StreamSniffer::extract_with_evidence(&url, 12).await;
    let media = sniffed.media.expect("the page loads a manifest");
    assert_eq!(media.all_streams, vec![format!("http://{addr}/v/master.m3u8")]);
    let m3u8 = sniffed
        .snapshot
        .network
        .iter()
        .find(|n| n.url.ends_with("/v/master.m3u8"))
        .unwrap_or_else(|| panic!("network: {:?}", sniffed.snapshot.network));
    assert_eq!(m3u8.status, Some(200));
    assert_eq!(m3u8.mime.as_deref(), Some("application/vnd.apple.mpegurl"));
    assert!(sniffed.snapshot.html.is_none());
    assert!(sniffed.snapshot.title.is_none());

}

#[tokio::test]
async fn a_page_that_sets_media_keys_is_protected() {
    if !browser_installed() {
        eprintln!("WARNING: skipping evidence test -- no Chrome/Edge installed");
        return;
    }
    let adblock = tempfile::tempdir().unwrap();
    UnifiedAdBlocker::init(adblock.path().to_path_buf());
    let addr = serve().await;

    let (snap, diag) = StreamSniffer::diagnose(&format!("http://{addr}/drm"), 40).await;

    assert!(!diag.set_keys.is_empty(), "{diag:?}");
    let e = classify(&snap, &[], Some(&diag), StreamSniffer::is_ad_or_tracking);
    assert_eq!(e.class, EvidenceClass::Protected, "{:?}", e.signals);
    assert!(e.diagnosed);
    assert_eq!(snap.title.as_deref(), Some("Fixture protected"));
}

#[tokio::test]
async fn a_page_with_a_playing_video_tag_is_strong() {
    if !browser_installed() {
        eprintln!("WARNING: skipping evidence test -- no Chrome/Edge installed");
        return;
    }
    let adblock = tempfile::tempdir().unwrap();
    UnifiedAdBlocker::init(adblock.path().to_path_buf());
    let addr = serve().await;

    let (snap, diag) = StreamSniffer::diagnose(&format!("http://{addr}/clip"), 40).await;

    let seen_in_play = diag.played_srcs.iter().any(|s| s.ends_with("/v/clip.mp4"));
    let seen_on_wire = snap.network.iter().any(|n| n.url.ends_with("/v/clip.mp4") && n.status == Some(200));
    assert!(seen_in_play || seen_on_wire, "{diag:?} {:?}", snap.network);
    let e = classify(&snap, &[], Some(&diag), StreamSniffer::is_ad_or_tracking);
    assert_eq!(e.class, EvidenceClass::Strong, "{:?}", e.signals);
}

#[tokio::test]
async fn a_text_only_page_is_none_after_the_diagnostic_run() {
    if !browser_installed() {
        eprintln!("WARNING: skipping evidence test -- no Chrome/Edge installed");
        return;
    }
    let adblock = tempfile::tempdir().unwrap();
    UnifiedAdBlocker::init(adblock.path().to_path_buf());
    let addr = serve().await;

    let (snap, diag) = StreamSniffer::diagnose(&format!("http://{addr}/text"), 40).await;

    assert_eq!(snap.title.as_deref(), Some("Fixture text"), "the page facts are read");
    let e = classify(&snap, &[], Some(&diag), StreamSniffer::is_ad_or_tracking);
    assert_eq!(e.class, EvidenceClass::None, "{:?}", e.signals);
    assert!(e.diagnosed);
}

#[tokio::test]
async fn a_page_that_only_probes_widevine_is_not_protected() {
    if !browser_installed() {
        eprintln!("WARNING: skipping evidence test -- no Chrome/Edge installed");
        return;
    }
    let adblock = tempfile::tempdir().unwrap();
    UnifiedAdBlocker::init(adblock.path().to_path_buf());
    let addr = serve().await;

    let (snap, diag) = StreamSniffer::diagnose(&format!("http://{addr}/probe"), 40).await;

    assert!(diag.key_systems.iter().any(|k| k == "com.widevine.alpha"), "the probe is seen: {diag:?}");
    assert!(diag.set_keys.is_empty() && diag.gen_requests.is_empty() && diag.encrypted.is_empty(), "{diag:?}");
    let e = classify(&snap, &[], Some(&diag), StreamSniffer::is_ad_or_tracking);
    assert_ne!(e.class, EvidenceClass::Protected, "{:?}", e.signals);
    assert_eq!(e.class, EvidenceClass::None, "{:?}", e.signals);
}

#[tokio::test]
async fn a_blocked_page_is_not_a_second_look_at_a_page_without_video() {
    if !browser_installed() {
        eprintln!("WARNING: skipping evidence test -- no Chrome/Edge installed");
        return;
    }
    let adblock = tempfile::tempdir().unwrap();
    UnifiedAdBlocker::init(adblock.path().to_path_buf());
    let addr = serve().await;

    let (snap, diag) = StreamSniffer::diagnose(&format!("http://{addr}/blocked"), 40).await;

    assert!(!diag.complete, "a 403 document is not a page that was looked at");
    let e = classify(&snap, &[], Some(&diag), StreamSniffer::is_ad_or_tracking);
    assert!(!e.diagnosed, "{:?}", e.signals);
}

#[tokio::test]
async fn a_run_cut_short_before_the_facts_are_read_is_incomplete() {
    if !browser_installed() {
        eprintln!("WARNING: skipping evidence test -- no Chrome/Edge installed");
        return;
    }
    let adblock = tempfile::tempdir().unwrap();
    UnifiedAdBlocker::init(adblock.path().to_path_buf());
    let addr = serve().await;

    // the run waits 15 s before reading the page; a 3 s budget cuts it off
    let (snap, diag) = StreamSniffer::diagnose(&format!("http://{addr}/text"), 3).await;

    assert!(!diag.complete);
    let e = classify(&snap, &[], Some(&diag), StreamSniffer::is_ad_or_tracking);
    assert!(!e.diagnosed);
    assert_eq!(e.class, EvidenceClass::None);
}

#[tokio::test]
async fn a_page_that_ends_up_on_a_login_is_incomplete_but_a_trailing_slash_is_not() {
    if !browser_installed() {
        eprintln!("WARNING: skipping evidence test -- no Chrome/Edge installed");
        return;
    }
    let adblock = tempfile::tempdir().unwrap();
    UnifiedAdBlocker::init(adblock.path().to_path_buf());
    let addr = serve().await;

    let (snap, diag) = StreamSniffer::diagnose(&format!("http://{addr}/moved"), 40).await;
    assert!(snap.final_url.as_deref().is_some_and(|u| u.ends_with("/login")), "{:?}", snap.final_url);
    assert!(!diag.complete, "the page asked for is not the page that was read");
    assert!(!classify(&snap, &[], Some(&diag), StreamSniffer::is_ad_or_tracking).diagnosed);

    let (snap, diag) = StreamSniffer::diagnose(&format!("http://{addr}/slash"), 40).await;
    assert!(snap.final_url.as_deref().is_some_and(|u| u.ends_with("/slash/")), "{:?}", snap.final_url);
    assert!(diag.complete, "a redirect to the same page with a slash is the same page");
}

/// P15.5: a link that opens as a picture (a photo server's address with no
/// extension, answered 200 with image/jpeg) ends as a photo in a real browser,
/// not as a page without a video.
#[tokio::test]
async fn an_extensionless_image_link_ends_as_a_photo() {
    if !browser_installed() {
        eprintln!("WARNING: skipping evidence test -- no Chrome/Edge installed");
        return;
    }
    let jpeg = tiny_jpeg();
    assert!(jpeg.starts_with(&[0xFF, 0xD8]) && jpeg.ends_with(&[0xFF, 0xD9]), "the fixture is a JPEG");
    let adblock = tempfile::tempdir().unwrap();
    UnifiedAdBlocker::init(adblock.path().to_path_buf());
    let addr = serve().await;

    let url = format!("http://{addr}/static-rsc-4/AbCdEf123");
    let run = StreamSniffer::extract_with_evidence(&url, 8);
    let sniffed = tokio::time::timeout(std::time::Duration::from_secs(90), run).await.expect("the sniff stalled");
    let err = sniffed.media.expect_err("a picture has no video");
    assert!(matches!(err.downcast_ref::<BrowserError>(), Some(BrowserError::IsPhoto(_))), "{err:#}");
}

/// P15.5: an expired or hotlink-blocked video answering 403 with an error
/// image is not a photo: the run ends NoStreamFound, as before.
#[tokio::test]
async fn a_blocked_address_answering_with_an_error_image_is_not_a_photo() {
    if !browser_installed() {
        eprintln!("WARNING: skipping evidence test -- no Chrome/Edge installed");
        return;
    }
    let adblock = tempfile::tempdir().unwrap();
    UnifiedAdBlocker::init(adblock.path().to_path_buf());
    let addr = serve().await;

    let url = format!("http://{addr}/v/expired");
    let run = StreamSniffer::extract_with_evidence(&url, 8);
    let sniffed = tokio::time::timeout(std::time::Duration::from_secs(90), run).await.expect("the sniff stalled");
    let err = sniffed.media.expect_err("an error image has no video");
    assert!(matches!(err.downcast_ref::<BrowserError>(), Some(BrowserError::NoStreamFound(_))), "{err:#}");
    let doc = sniffed.snapshot.network.iter().find(|n| n.url.ends_with("/v/expired")).expect("the document was seen");
    assert_eq!((doc.status, doc.mime.as_deref()), (Some(403), Some("image/png")), "the browser saw the error image");
}

/// P17.16: a page whose main thread never answers again still ends within the
/// sniff's time plus its allowance, and hands back what the browser saw.
#[tokio::test]
async fn a_page_whose_thread_hangs_ends_within_the_sniff_allowance() {
    if !browser_installed() {
        eprintln!("WARNING: skipping evidence test -- no Chrome/Edge installed");
        return;
    }
    let adblock = tempfile::tempdir().unwrap();
    UnifiedAdBlocker::init(adblock.path().to_path_buf());
    let addr = serve().await;

    let url = format!("http://{addr}/busy");
    let started = std::time::Instant::now();
    let run = StreamSniffer::extract_with_evidence(&url, 8);
    let sniffed = tokio::time::timeout(std::time::Duration::from_secs(120), run).await.expect("the sniff stalled");
    let elapsed = started.elapsed();
    eprintln!("busy page sniff ended after {elapsed:?}");
    // Launch and shutdown get 30 s on top of the sniff's own allowance.
    let allowance = std::time::Duration::from_secs(8) + omni_browser::sniffer::SNIFF_OVERRUN + std::time::Duration::from_secs(30);
    assert!(elapsed < allowance, "{elapsed:?} >= {allowance:?}");
    let err = sniffed.media.expect_err("a hung page has no video");
    // The inner bounds or the outer limit may end it.
    assert!(
        matches!(err.downcast_ref::<BrowserError>(), Some(BrowserError::Timeout(_) | BrowserError::NoStreamFound(_))),
        "{err:#}"
    );
    assert!(
        sniffed.snapshot.network.iter().any(|n| n.url.ends_with("/busy")),
        "network: {:?}",
        sniffed.snapshot.network
    );
}
