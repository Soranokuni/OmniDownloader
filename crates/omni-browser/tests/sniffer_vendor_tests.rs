//! The Connatix editorial embed (P18.20), through the job's own extraction
//! (`extract_with_evidence`): the first sniff finds no story video, reads the
//! article's embed id, and one vendor pass takes that embed's media only. A
//! local page with invented content and invented UUIDs, in real Chrome/Edge;
//! every Connatix load in it stays blocked by CDP in both sniffs (see the
//! fixture), so nothing is fetched from the network.
//!
//! Skipped with a visible warning when no browser is installed.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use axum::response::Html;
use axum::routing::get;
use axum::Router;

use omni_browser::adblock::UnifiedAdBlocker;
use omni_browser::sniffer::StreamSniffer;

const FIXTURE: &str = include_str!("fixtures/article_connatix_elements.html");
/// The editorial embed's media as the fixture requests it (invented path).
const EMBED_MEDIA: &str = "https://vid.connatix.com/aaaaaaaa-1111-4222-8333-444444444444/ads/v3/playlist.m3u8";
/// The recommendation player's media: another video, never taken.
const OTHER_MEDIA: &str = "https://vid.connatix.com/ffffffff-0000-4000-8000-000000000006/ads/v3/playlist.m3u8";
/// The site's own show in the header menu.
const HEADER_LINK: &str = "https://www.youtube.com/watch?v=hEaDeRsHoW1";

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

#[tokio::test]
async fn the_vendor_pass_takes_only_the_articles_embed_media() {
    if !browser_installed() {
        eprintln!("WARNING: skipping Connatix vendor pass test -- no Chrome/Edge installed");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    UnifiedAdBlocker::init(dir.path().to_path_buf());

    // The control: the same page without the player id is no editorial embed.
    let no_player_id = FIXTURE.replace(r#"data-player-id="bbbbbbbb-0000-4000-8000-000000000002""#, "");
    assert!(!no_player_id.contains("bbbbbbbb-0000-4000-8000-000000000002"), "the fixture must carry the player id");
    let (article_hits, control_hits) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
    let (a, c) = (article_hits.clone(), control_hits.clone());
    let app = Router::new()
        .route("/article", get(move || async move { a.fetch_add(1, Ordering::SeqCst); Html(FIXTURE) }))
        .route("/no-player-id", get(move || async move { c.fetch_add(1, Ordering::SeqCst); Html(no_player_id.clone()) }));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let sniffed = StreamSniffer::extract_with_evidence(&format!("http://127.0.0.1:{port}/article"), 10).await;
    let media = sniffed.media.expect("the article's video");
    eprintln!("vendor pass streams: {:?}", media.all_streams);
    // Two page loads: the first sniff and exactly one vendor pass.
    assert_eq!(article_hits.load(Ordering::SeqCst), 2);
    // The embed's media is the primary; the recommendation's never appears;
    // the first sniff's header link stays behind it.
    assert_eq!(media.primary_stream, EMBED_MEDIA);
    assert!(!media.all_streams.iter().any(|u| u == OTHER_MEDIA));
    assert!(!media.meta.contains_key(OTHER_MEDIA));
    assert_eq!(media.all_streams, vec![EMBED_MEDIA.to_string(), HEADER_LINK.to_string()]);

    // No editorial embed: one sniff, its result as before (the header link).
    let sniffed = StreamSniffer::extract_with_evidence(&format!("http://127.0.0.1:{port}/no-player-id"), 10).await;
    let media = sniffed.media.expect("the header link, as before");
    assert_eq!(control_hits.load(Ordering::SeqCst), 1, "no vendor pass without an editorial embed");
    assert_eq!(media.all_streams, vec![HEADER_LINK.to_string()]);

    server.abort();
}
