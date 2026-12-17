//! The Connatix editorial embed (P18.20), through the job's own extraction
//! (`extract_with_evidence`): the first sniff finds no story video (nothing,
//! or only plain link anchors such as a promotional banner), reads the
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
use omni_browser::sniffer::{StreamSniffer, VendorOutcome};
use omni_browser::DiscoveredMedia;

const FIXTURE: &str = include_str!("fixtures/article_connatix_elements.html");
/// The editorial embed's media as the fixture requests it (invented path).
const EMBED_MEDIA: &str = "https://vid.connatix.com/aaaaaaaa-1111-4222-8333-444444444444/ads/v3/playlist.m3u8";
/// The recommendation player's media: another video, never taken.
const OTHER_MEDIA: &str = "https://vid.connatix.com/ffffffff-0000-4000-8000-000000000006/ads/v3/playlist.m3u8";
/// The promotional banner's link in the article column (and its "read also" copy).
const BANNER_LINK: &str = "https://www.youtube.com/watch?v=bAnNeRlInK1";
/// The site's own show in the header menu.
const MENU_LINK: &str = "https://www.youtube.com/watch?v=hEaDeRsHoW1";
/// A real YouTube player in the article (variant b).
const IFRAME_VIDEO: &str = "https://www.youtube.com/watch?v=iFrAmEeMbd1";

const BANNER_LINE: &str = r#"<a class="promo-banner" href="https://www.youtube.com/watch?v=bAnNeRlInK1" target="_blank" rel="noopener noreferrer"><picture><img alt="Our new show"></picture></a>"#;
const PLAYER_ID_ATTR: &str = r#"data-player-id="bbbbbbbb-0000-4000-8000-000000000002""#;
const EMBED_FETCH: &str = "fetch('https://vid.connatix.com/' + 'aaaaaaaa-1111-4222-8333-444444444444/ads/v3/playlist' + '.m3u8').catch(() => {});";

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

/// `page` with `from` replaced, which must be in it.
fn variant(page: &str, from: &str, to: &str) -> String {
    assert!(page.contains(from), "the fixture lacks {from}");
    page.replace(from, to)
}

/// Serve each page on its own route, counting the loads of each.
async fn serve(pages: Vec<(&'static str, String)>) -> (u16, Vec<Arc<AtomicUsize>>, tokio::task::JoinHandle<()>) {
    let mut app = Router::new();
    let mut hits = Vec::new();
    for (route, html) in pages {
        let n = Arc::new(AtomicUsize::new(0));
        hits.push(n.clone());
        app = app.route(route, get(move || async move { n.fetch_add(1, Ordering::SeqCst); Html(html.clone()) }));
    }
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (port, hits, server)
}

async fn extract(port: u16, route: &str) -> (DiscoveredMedia, VendorOutcome) {
    let sniffed = StreamSniffer::extract_with_evidence(&format!("http://127.0.0.1:{port}{route}"), 10).await;
    let media = sniffed.media.unwrap_or_else(|e| panic!("{route}: {e:#}"));
    eprintln!("{route}: {:?} {:?}", media.all_streams, sniffed.vendor);
    (media, sniffed.vendor)
}

#[tokio::test]
async fn the_vendor_pass_takes_only_the_articles_embed_media() {
    if !browser_installed() {
        eprintln!("WARNING: skipping Connatix vendor pass test -- no Chrome/Edge installed");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    UnifiedAdBlocker::init(dir.path().to_path_buf());

    // Lazy (data-src only): the player is read from the markup, nothing is loaded.
    let iframe = r#"<iframe data-src="https://www.youtube.com/embed/iFrAmEeMbd1" width="560" height="315"></iframe>"#;
    let (port, hits, server) = serve(vec![
        ("/article", FIXTURE.to_string()),
        ("/with-iframe", variant(FIXTURE, BANNER_LINE, iframe)),
        ("/no-player-id", variant(FIXTURE, PLAYER_ID_ATTR, "")),
        ("/no-embed-media", variant(FIXTURE, EMBED_FETCH, "")),
    ])
    .await;

    // (a) Editorial embed, a banner anchor in the article and a menu anchor:
    // the first sniff and exactly one vendor pass; the embed's media leads,
    // the anchors follow as the first sniff had them; the recommendation's never appears.
    let (media, vendor) = extract(port, "/article").await;
    assert_eq!(vendor, VendorOutcome::Supplied);
    assert_eq!(hits[0].load(Ordering::SeqCst), 2, "one first sniff and one vendor pass");
    assert_eq!(media.primary_stream, EMBED_MEDIA);
    assert_eq!(media.all_streams, vec![EMBED_MEDIA.to_string(), BANNER_LINK.to_string(), MENU_LINK.to_string()]);
    // Beside the article's own player the banner link loses its placement: held, offered, never queued.
    assert!(media.meta.get(BANNER_LINK).is_some_and(|m| m.link && m.in_article.is_none()), "{:?}", media.meta.get(BANNER_LINK));
    assert!(omni_browser::sniffer::is_demoted(&media.meta, BANNER_LINK));
    assert!(media.meta.get(MENU_LINK).is_some_and(|m| m.link && m.in_article == Some(false)));
    assert!(!media.all_streams.iter().any(|u| u == OTHER_MEDIA) && !media.meta.contains_key(OTHER_MEDIA));

    // (b) A real player in the article: one sniff, no Connatix media.
    let (media, vendor) = extract(port, "/with-iframe").await;
    assert_eq!(vendor, VendorOutcome::NotNeeded);
    assert_eq!(hits[1].load(Ordering::SeqCst), 1, "no vendor pass beside a real embed");
    assert_eq!(media.primary_stream, IFRAME_VIDEO);
    assert!(!media.all_streams.iter().any(|u| u.contains("connatix")));

    // (c) Anchors only, no editorial embed: one sniff, the anchors as before.
    let (media, vendor) = extract(port, "/no-player-id").await;
    assert_eq!(vendor, VendorOutcome::NotNeeded);
    assert_eq!(hits[2].load(Ordering::SeqCst), 1, "no vendor pass without an editorial embed");
    assert_eq!(media.all_streams, vec![BANNER_LINK.to_string(), MENU_LINK.to_string()]);

    // (d) Editorial embed, but the vendor pass finds none of its media: the first sniff's result.
    let (media, vendor) = extract(port, "/no-embed-media").await;
    assert_eq!(vendor, VendorOutcome::NoEmbedMedia);
    assert_eq!(hits[3].load(Ordering::SeqCst), 2, "the vendor pass ran");
    assert_eq!(media.primary_stream, BANNER_LINK);
    assert_eq!(media.all_streams, vec![BANNER_LINK.to_string(), MENU_LINK.to_string()]);
    assert_eq!(media.meta.get(BANNER_LINK).and_then(|m| m.in_article), Some(true), "the first sniff's meta, unchanged");

    server.abort();
}
