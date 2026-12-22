//! P3.7: the page sniffer against invented fixture pages in real Chrome/Edge.
//!
//! Each fixture reproduces the markup *structure* of a newsroom source
//! (JW Player playlist, video.js, article + sidebar YouTube, listicle, AMP,
//! consent wall, ERT WebTV iframe) with invented text. A local axum server
//! serves the page, its playlist and tiny media files; `{{BASE}}` in a
//! fixture becomes the server's `http://127.0.0.1:port`. Embed iframes point
//! at `{BASE}/yt-host/youtube.com/embed/<id>` so the sniffer's own address
//! patterns match while nothing leaves the machine.
//!
//! Skipped with a visible warning when no browser is installed.

use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use axum::http::{header, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use axum::Router;

use omni_browser::adblock::UnifiedAdBlocker;
use omni_browser::sniffer::{DiscoveredMedia, StreamSniffer};

/// The sniffer's own deadline in these tests. It polls until this deadline
/// unless a confident candidate lets it settle early (about 3.5 s in).
const SNIFF_DEADLINE_SECS: u64 = 60;

/// Bound for one page, from the browser's first request for it: half the
/// deadline. A sniffer that does not settle early polls the whole 60 s after
/// the page loads and fails; one that does settles about 3.5 s in. Measured
/// with the browser launch, under load this reached 37 s (P14.7: an 8 s
/// budget against an 8 s deadline failed on every loaded run).
const PAGE_BUDGET: Duration = Duration::from_secs(SNIFF_DEADLINE_SECS / 2);

const HLS_MASTER: &str = "#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-STREAM-INF:BANDWIDTH=800000\nseg0.m3u8\n";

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

/// When the browser first asked for `/page`.
type FirstRequest = Arc<OnceLock<Instant>>;

/// Serve `/page` (the fixture), `/jw/playlist.json` and any `*.m3u8` /
/// `*.mp4` under `/media/`; everything else is 404. Returns the base URL and
/// the moment `/page` was first requested.
async fn serve(page: &'static str) -> (String, FirstRequest) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let first: FirstRequest = Arc::default();
    let (b, f) = (base.clone(), first.clone());
    let app = Router::new().fallback(move |uri: Uri| {
        let (base, first) = (b.clone(), f.clone());
        async move {
            if uri.path() == "/page" {
                first.get_or_init(Instant::now);
            }
            respond(uri.path(), &base, page)
        }
    });
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (base, first)
}

fn respond(path: &str, base: &str, page: &str) -> Response {
    let fill = |s: &str| s.replace("{{BASE}}", base);
    if path == "/page" {
        return ([(header::CONTENT_TYPE, "text/html; charset=utf-8")], fill(page)).into_response();
    }
    if path == "/jw/playlist.json" {
        let json = include_str!("fixtures/jwplayer_playlist.json");
        return ([(header::CONTENT_TYPE, "application/json")], fill(json)).into_response();
    }
    if path.starts_with("/media/") && path.ends_with(".m3u8") {
        return ([(header::CONTENT_TYPE, "application/vnd.apple.mpegurl")], HLS_MASTER).into_response();
    }
    if path.starts_with("/media/") && path.ends_with(".mp4") {
        return ([(header::CONTENT_TYPE, "video/mp4")], vec![0u8; 32]).into_response();
    }
    StatusCode::NOT_FOUND.into_response()
}

/// One browser at a time, so the measured wall time is the sniffer's own and
/// not six Chromes competing for the CPU.
static ONE_BROWSER: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Sniff one fixture; returns the result with the time taken from the
/// browser's first request for the page (the browser's launch, which a loaded
/// machine stretches most, is not counted).
async fn sniff(page: &'static str) -> (String, DiscoveredMedia, Duration) {
    let _turn = ONE_BROWSER.lock().await;
    let adblock = tempfile::tempdir().unwrap();
    UnifiedAdBlocker::init(adblock.path().to_path_buf());
    let (base, first) = serve(page).await;
    let started = Instant::now();
    let media = StreamSniffer::extract_media_bundle(&format!("{base}/page"), SNIFF_DEADLINE_SECS)
        .await
        .unwrap_or_else(|e| panic!("sniffer found nothing: {e:#}"));
    let wall = started.elapsed();
    let took = first.get().expect("the browser never asked for the page").elapsed();
    eprintln!("fixture sniff took {took:?} from the page request ({wall:?} with the launch); streams: {:?}", media.all_streams);
    (base, media, took)
}

fn within_budget(took: Duration) {
    assert!(took < PAGE_BUDGET, "sniff took {took:?}, budget {PAGE_BUDGET:?}");
}

macro_rules! need_browser {
    () => {
        if !browser_installed() {
            eprintln!("WARNING: skipping sniffer fixture test -- no Chrome/Edge installed");
            return;
        }
    };
}

/// protothema.gr shape: playlist JSON, then the HLS master it names.
#[tokio::test]
async fn jwplayer_playlist_json_leads_to_the_hls_master() {
    need_browser!();
    let (base, media, took) = sniff(include_str!("fixtures/jwplayer_playlist.html")).await;
    assert_eq!(media.primary_stream, format!("{base}/media/jw/master.m3u8"));
    within_budget(took);
}

/// in.gr shape: a plain `<video><source>` with an HLS address.
#[tokio::test]
async fn videojs_source_element_is_found() {
    need_browser!();
    let (base, media, took) = sniff(include_str!("fixtures/videojs_source.html")).await;
    assert_eq!(media.primary_stream, format!("{base}/media/vjs/index.m3u8"));
    within_budget(took);
}

/// gazzetta.gr shape: the article's own embed comes before an unrelated
/// sidebar embed, and must be the primary.
#[tokio::test]
async fn article_youtube_embed_comes_before_the_sidebar_one() {
    need_browser!();
    let (_, media, took) = sniff(include_str!("fixtures/youtube_article_and_sidebar.html")).await;
    let yt = |id: &str| format!("https://www.youtube.com/watch?v={id}");
    assert_eq!(media.primary_stream, yt("aRtIcLeVid1"), "all: {:?}", media.all_streams);
    let main = media.all_streams.iter().position(|u| *u == yt("aRtIcLeVid1"));
    let side = media.all_streams.iter().position(|u| *u == yt("sIdEbAr0001"));
    assert!(main.is_some() && main < side, "all: {:?}", media.all_streams);
    within_budget(took);
}

/// news247 shape: three in-article videos, all offered, in document order.
#[tokio::test]
async fn listicle_offers_all_three_videos_in_document_order() {
    need_browser!();
    let (_, media, took) = sniff(include_str!("fixtures/listicle_three_videos.html")).await;
    let found: Vec<&str> = media
        .all_streams
        .iter()
        .map(String::as_str)
        .filter(|u| u.contains("lIsT000000"))
        .collect();
    assert_eq!(
        found,
        vec![
            "https://www.youtube.com/watch?v=lIsT0000001",
            "https://www.youtube.com/watch?v=lIsT0000002",
            "https://www.youtube.com/watch?v=lIsT0000003",
        ],
        "all: {:?}",
        media.all_streams
    );
    within_budget(took);
}

/// ertnews.gr shape: the WebTV iframe's `f=` path becomes the HLS address.
#[tokio::test]
async fn ert_webtv_iframe_becomes_an_hls_address() {
    need_browser!();
    let (_, media, took) = sniff(include_str!("fixtures/ert_webtv_iframe.html")).await;
    assert_eq!(
        media.primary_stream,
        "https://mediastream.ert.gr/vodedge/_definst_/mp4:dvrorigin/fixture/2026/clip01.mp4/playlist.m3u8"
    );
    within_budget(took);
}

/// A consent wall that builds the player only after "accept": the sniffer's
/// existing consent handling must click it.
#[tokio::test]
async fn player_behind_a_consent_wall_is_found_after_accept() {
    need_browser!();
    let (base, media, took) = sniff(include_str!("fixtures/consent_overlay.html")).await;
    assert_eq!(media.primary_stream, format!("{base}/media/consent/master.m3u8"));
    within_budget(took);
}

/// iefimerida AMP shape. The sniffer does not read `amp-video` / `amp-youtube`
/// yet.
#[tokio::test]
async fn amp_video_and_amp_youtube_are_found() {
    need_browser!();
    let (base, media, took) = sniff(include_str!("fixtures/amp_article.html")).await;
    assert!(
        media.all_streams.contains(&"https://www.youtube.com/watch?v=aMpYt000001".to_string()),
        "all: {:?}",
        media.all_streams
    );
    assert!(
        media.all_streams.contains(&format!("{base}/media/amp/clip.mp4")),
        "all: {:?}",
        media.all_streams
    );
    within_budget(took);
}

/// A contextual glomex player is resolved by asking glomex's own API, which
/// cannot be answered offline; this fixture documents the markup and runs
/// only where the network is allowed (`cargo test -- --ignored`).
#[tokio::test]
#[ignore = "needs network: a glomex player is resolved through glomex's API"]
async fn glomex_contextual_player_is_offered() {
    need_browser!();
    let (_, media, _) = sniff(include_str!("fixtures/glomex_contextual.html")).await;
    assert!(
        media.all_streams.iter().any(|u| u.contains("glomex.com")),
        "all: {:?}",
        media.all_streams
    );
}

const GLOMEX_PLAYER: &str = "https://player.glomex.com/integration/1/iframe-player.html?integrationId=i-fixture00000001&playlistId=";

/// P3.14, gazzetta.gr 2026-10-17: a contextual glomex playlist (a live match)
/// was the primary while the article's own Facebook video was only a sibling,
/// and a site widget's YouTube show was queued next to it.
#[tokio::test]
async fn contextual_glomex_and_sidebar_youtube_do_not_beat_the_articles_own_video() {
    need_browser!();
    let (_, media, took) = sniff(include_str!("fixtures/article_contextual_glomex.html")).await;
    let fb = "https://www.facebook.com/examplepage/videos/4242424242/";
    let cl = format!("{GLOMEX_PLAYER}cl-fixture0001");
    let side = "https://www.youtube.com/watch?v=sIdEbAr0002";
    let nav = "https://www.youtube.com/watch?v=sTuDiOsHoW1";
    assert_eq!(media.primary_stream, fb, "all: {:?}", media.all_streams);
    assert_eq!(media.meta[fb].in_article, Some(true));
    assert!(media.meta[&cl].contextual, "meta: {:?}", media.meta);
    assert!(!media.meta[fb].contextual);
    assert_eq!(media.meta[side].in_article, Some(false));
    assert_eq!(media.meta[nav].in_article, Some(false));
    // Everything is still found: the planner decides what is offered.
    let pos = |u: &str| media.all_streams.iter().position(|x| x == u);
    assert!(pos(&cl).is_some() && pos(side).is_some(), "all: {:?}", media.all_streams);
    assert!(pos(fb) < pos(&cl) && pos(fb) < pos(side), "all: {:?}", media.all_streams);
    within_budget(took);
}

/// P3.14, the Montero article: the in-article X post is the primary, the
/// related-videos YouTube is known to be outside the article.
#[tokio::test]
async fn an_in_article_x_post_is_primary_and_the_related_youtube_is_outside() {
    need_browser!();
    let (_, media, took) = sniff(include_str!("fixtures/article_x_and_sidebar_youtube.html")).await;
    let x = "https://x.com/examplepage/status/1900000000000000077".to_string();
    assert_eq!(media.primary_stream, x, "all: {:?}", media.all_streams);
    assert_eq!(media.meta[&x].in_article, Some(true));
    assert_eq!(media.meta["https://www.youtube.com/watch?v=sIdEbAr0003"].in_article, Some(false));
    // A tweet in a sidebar that comes first in the document does not become the primary.
    let side = "https://x.com/examplepage/status/1900000000000000078";
    assert_eq!(media.meta[side].in_article, Some(false), "meta: {:?}", media.meta);
    within_budget(took);
}

/// P3.14: the tweet section is read before YouTube, so a sidebar tweet used
/// to beat the article's own YouTube video.
#[tokio::test]
async fn an_in_article_youtube_beats_a_sidebar_tweet() {
    need_browser!();
    let (_, media, took) = sniff(include_str!("fixtures/article_youtube_and_sidebar_x.html")).await;
    let yt = "https://www.youtube.com/watch?v=aRtIcLeVid2";
    assert_eq!(media.primary_stream, yt, "all: {:?}", media.all_streams);
    assert_eq!(media.meta["https://x.com/examplepage/status/1900000000000000088"].in_article, Some(false));
    within_budget(took);
}

/// Control: a contextual playlist that is the page's only video is still the
/// primary, as before.
#[tokio::test]
async fn a_lone_contextual_glomex_player_is_still_the_primary() {
    need_browser!();
    let (_, media, took) = sniff(include_str!("fixtures/glomex_contextual_only.html")).await;
    let cl = format!("{GLOMEX_PLAYER}cl-fixture0002");
    assert_eq!(media.primary_stream, cl, "all: {:?}", media.all_streams);
    assert!(media.meta[&cl].contextual);
    within_budget(took);
}

/// Control (iefimerida / news247 shape): a glomex clip the article names is
/// an ordinary primary, ahead of a sidebar embed.
#[tokio::test]
async fn a_concrete_glomex_clip_in_the_article_is_unchanged() {
    need_browser!();
    let (_, media, took) = sniff(include_str!("fixtures/glomex_concrete_clip.html")).await;
    let clip = format!("{GLOMEX_PLAYER}v-fixtureclip01");
    assert_eq!(media.primary_stream, clip, "all: {:?}", media.all_streams);
    assert!(!media.meta[&clip].contextual);
    assert_eq!(media.meta[&clip].in_article, Some(true));
    within_budget(took);
}

fn yt(id: &str) -> String {
    format!("https://www.youtube.com/watch?v={id}")
}

/// P3.14 control: no article element at all: nothing is classified, and the
/// lead embed stays ahead of a network pre-roll as before.
#[tokio::test]
async fn a_page_without_an_article_element_is_not_classified() {
    need_browser!();
    let (_, media, took) = sniff(include_str!("fixtures/lead_video_no_article_element.html")).await;
    assert_eq!(media.primary_stream, yt("lEaDvId0001"), "all: {:?}", media.all_streams);
    assert_eq!(media.meta[&yt("lEaDvId0001")].in_article, None);
    within_budget(took);
}

/// Teaser cards are `<article>` elements elsewhere on the page; the lead
/// player outside them is unknown, not outside.
#[tokio::test]
async fn teaser_cards_elsewhere_do_not_make_the_lead_player_outside() {
    need_browser!();
    let (_, media, took) = sniff(include_str!("fixtures/lead_video_beside_teaser_cards.html")).await;
    assert_eq!(media.primary_stream, yt("lEaDvId0002"), "all: {:?}", media.all_streams);
    assert_eq!(media.meta[&yt("lEaDvId0002")].in_article, None);
    within_budget(took);
}

/// A lead video in the story container's own header is in the article.
#[tokio::test]
async fn a_lead_video_in_the_articles_own_header_is_in_the_article() {
    need_browser!();
    let (_, media, took) = sniff(include_str!("fixtures/lead_video_in_article_header.html")).await;
    assert_eq!(media.meta[&yt("hEaDeR00001")].in_article, Some(true), "meta: {:?}", media.meta);
    within_budget(took);
}

/// A layout wrapper called "content-with-sidebar" around the article does not
/// make its embed an outsider.
#[tokio::test]
async fn a_sidebar_named_layout_wrapper_above_the_article_does_not_count() {
    need_browser!();
    let (_, media, took) = sniff(include_str!("fixtures/article_in_sidebar_layout.html")).await;
    assert_eq!(media.meta[&yt("lAyOuT00001")].in_article, Some(true), "meta: {:?}", media.meta);
    within_budget(took);
}

/// P15.13 round 3: a sidebar-named layout wrapper that holds the story's body
/// (`.entry-content`) is a layout, not a widget: the header video stays in and
/// leads.
#[tokio::test]
async fn a_sidebar_named_layout_wrapper_holding_the_body_does_not_count() {
    need_browser!();
    let (_, media, took) = sniff(include_str!("fixtures/article_in_sidebar_layout_with_body.html")).await;
    assert_eq!(media.meta[&yt("lAyOuTbOdY1")].in_article, Some(true), "meta: {:?}", media.meta);
    assert_eq!(media.primary_stream, yt("lAyOuTbOdY1"), "all: {:?}", media.all_streams);
    within_budget(took);
}

/// P15.13 round 3: the same wrapper with a lone promo `<article>` inside the
/// story and no body container. The wrapper is named only for a sidebar and
/// holds one top-level article (the story; the promo is nested in it), so it
/// is a layout, not a widget: the story counts, is in no list, and its video
/// stays in.
#[tokio::test]
async fn a_sidebar_named_layout_wrapper_with_a_promo_inside_the_story_does_not_count() {
    need_browser!();
    let (_, media, took) = sniff(include_str!("fixtures/article_in_sidebar_layout_with_promo.html")).await;
    assert_eq!(media.meta[&yt("lAyOuTpRoM1")].in_article, Some(true), "meta: {:?}", media.meta);
    assert_eq!(media.primary_stream, yt("lAyOuTpRoM1"), "all: {:?}", media.all_streams);
    within_budget(took);
}

/// P15.13 round 4: a promo `<article>` with its own video in the site header,
/// and the story under a sidebar-named wrapper with a body the selectors do
/// not know (`.article__body`): the story's video is in and leads; the
/// promo's is not the primary.
#[tokio::test]
async fn a_site_promo_does_not_take_the_story_from_a_sidebar_named_layout() {
    need_browser!();
    let (_, media, took) = sniff(include_str!("fixtures/article_in_sidebar_layout_with_site_promo.html")).await;
    assert_eq!(media.meta[&yt("sItEsToRy01")].in_article, Some(true), "meta: {:?}", media.meta);
    assert_eq!(media.primary_stream, yt("sItEsToRy01"), "all: {:?}", media.all_streams);
    assert_ne!(media.meta.get(&yt("sItEpRoMo01")).and_then(|m| m.in_article), Some(true), "meta: {:?}", media.meta);
    within_budget(took);
}

/// The same video in a sidebar strip (earlier in the page) and in the article
/// body is the article's.
#[tokio::test]
async fn a_video_repeated_in_a_sidebar_and_in_the_article_is_in_the_article() {
    need_browser!();
    let (_, media, took) = sniff(include_str!("fixtures/article_embed_repeated_in_sidebar.html")).await;
    assert_eq!(media.meta[&yt("rEpEaT00001")].in_article, Some(true), "meta: {:?}", media.meta);
    assert_eq!(media.all_streams.iter().filter(|u| **u == yt("rEpEaT00001")).count(), 1);
    within_budget(took);
}

/// P3.14: only whole marker tokens make an embed an outsider; a state or
/// category label does not, a comment always does, and a header outside any
/// container is unknown.
#[tokio::test]
async fn marker_tokens_comments_and_headers_are_told_apart() {
    need_browser!();
    let (_, media, took) = sniff(include_str!("fixtures/placement_markers.html")).await;
    let at = |id: &str| media.meta.get(&yt(id)).map(|m| m.in_article);
    assert_eq!(at("cAtEgOrY001"), Some(Some(true)), "category-trending is a label: {:?}", media.meta);
    assert_eq!(at("nOsIdEbAr01"), Some(Some(true)), "no-sidebar is a label: {:?}", media.meta);
    assert_eq!(at("rElAtEd0001"), Some(Some(false)), "related-videos is a widget: {:?}", media.meta);
    assert_eq!(at("cOmMeNt0001"), Some(Some(false)), "a commenter's link: {:?}", media.meta);
    assert_eq!(at("hEaDoUt0001"), Some(None), "a header outside any container is unknown: {:?}", media.meta);
    within_budget(took);
}

/// A bare `<article>` that is a card inside an `<aside>` is not the article;
/// a real `<article>` in `<main>` under a `with-sidebar` wrapper is.
#[tokio::test]
async fn a_card_article_inside_an_aside_is_outside_a_real_article_under_a_layout_wrapper_is_not() {
    need_browser!();
    let (_, media, took) = sniff(include_str!("fixtures/article_card_in_aside.html")).await;
    assert_eq!(media.meta[&yt("cArDvId0001")].in_article, Some(false), "meta: {:?}", media.meta);
    assert_eq!(media.meta[&yt("rEaLaRt0001")].in_article, Some(true), "meta: {:?}", media.meta);
    assert_eq!(media.primary_stream, yt("rEaLaRt0001"), "all: {:?}", media.all_streams);
    within_budget(took);
}

/// P15.13 (a): a "related" rail of bare `<article>` cards after the story,
/// in a plain `<div>`: the story's two videos are in the article, the cards'
/// three are not, although the cards hold more text than the story.
#[tokio::test]
async fn cards_of_a_related_rail_after_the_story_are_not_the_article() {
    need_browser!();
    let (_, media, took) = sniff(include_str!("fixtures/article_then_related_cards.html")).await;
    for id in ["mAiNvId0001", "mAiNvId0002"] {
        assert_eq!(media.meta[&yt(id)].in_article, Some(true), "{id}: {:?}", media.meta);
    }
    for id in ["cArDrEl0001", "cArDrEl0002", "cArDrEl0003"] {
        assert_eq!(media.meta[&yt(id)].in_article, Some(false), "{id}: {:?}", media.meta);
    }
    within_budget(took);
}

/// P15.13 (b): one `<article>` on the page: its videos are in it, as before.
#[tokio::test]
async fn a_single_article_keeps_its_videos() {
    need_browser!();
    let (_, media, took) = sniff(include_str!("fixtures/single_article_two_videos.html")).await;
    for id in ["sOlOvId0001", "sOlOvId0002"] {
        assert_eq!(media.meta[&yt(id)].in_article, Some(true), "{id}: {:?}", media.meta);
    }
    within_budget(took);
}

/// P15.13 (c): the story in `itemprop=articleBody`, then a grid of wrapped
/// `<article>` cards: the body's videos are in the article, the cards' not.
#[tokio::test]
async fn an_article_body_beside_a_wrapped_card_grid_keeps_only_its_own_videos() {
    need_browser!();
    let (_, media, took) = sniff(include_str!("fixtures/article_body_and_card_grid.html")).await;
    for id in ["bOdYvId0001", "bOdYvId0002"] {
        assert_eq!(media.meta[&yt(id)].in_article, Some(true), "{id}: {:?}", media.meta);
    }
    for id in ["gRiDvId0001", "gRiDvId0002"] {
        assert_eq!(media.meta[&yt(id)].in_article, Some(false), "{id}: {:?}", media.meta);
    }
    within_budget(took);
}

/// P15.13 (d): a grid of cards and no story: the page does not say (`None`),
/// so none of them earns the in-article cap.
#[tokio::test]
async fn a_card_grid_without_a_story_says_nothing() {
    need_browser!();
    let (_, media, took) = sniff(include_str!("fixtures/card_grid_only.html")).await;
    for id in ["oNlYcRd0001", "oNlYcRd0002", "oNlYcRd0003"] {
        assert_eq!(media.meta[&yt(id)].in_article, None, "{id}: {:?}", media.meta);
    }
    within_budget(took);
}

/// P15.13 round 2: a card in an `<aside>` with a long title and an inline
/// script is not counted against the story: the story stays in, the card out.
#[tokio::test]
async fn a_wordy_card_in_an_aside_does_not_outweigh_the_story() {
    need_browser!();
    let (_, media, took) = sniff(include_str!("fixtures/article_card_in_aside_with_text.html")).await;
    assert_eq!(media.meta[&yt("sToRyTx0001")].in_article, Some(true), "meta: {:?}", media.meta);
    assert_eq!(media.meta[&yt("aSiDeTx0001")].in_article, Some(false), "meta: {:?}", media.meta);
    assert_eq!(media.primary_stream, yt("sToRyTx0001"), "all: {:?}", media.all_streams);
    within_budget(took);
}

/// P15.13 round 2: one long reader comment (an `<article>` under the
/// comments) is not the story: the post's video stays in, the comment's out.
#[tokio::test]
async fn a_long_comment_is_not_the_story() {
    need_browser!();
    let (_, media, took) = sniff(include_str!("fixtures/article_with_one_long_comment.html")).await;
    assert_eq!(media.meta[&yt("pOsTvId0001")].in_article, Some(true), "meta: {:?}", media.meta);
    assert_eq!(media.meta[&yt("cOmMeNtL001")].in_article, Some(false), "meta: {:?}", media.meta);
    within_budget(took);
}

/// P15.13 round 2: a live blog's updates are `<article>`s inside the story:
/// all in; a "related" list inside the story stays out.
#[tokio::test]
async fn a_live_blogs_nested_updates_are_the_story() {
    need_browser!();
    let (_, media, took) = sniff(include_str!("fixtures/live_blog_nested_updates.html")).await;
    for id in ["lIvEuPd0001", "lIvEuPd0002", "lIvEuPd0003"] {
        assert_eq!(media.meta[&yt(id)].in_article, Some(true), "{id}: {:?}", media.meta);
    }
    for id in ["rElInSd0001", "rElInSd0002"] {
        assert_eq!(media.meta[&yt(id)].in_article, Some(false), "{id}: {:?}", media.meta);
    }
    within_budget(took);
}

/// P15.13 round 2: the story is one of a feed of articles and counts only by
/// the body container it holds; its video, in the header, is in.
#[tokio::test]
async fn a_story_in_a_feed_counts_by_its_body_container() {
    need_browser!();
    let (_, media, took) = sniff(include_str!("fixtures/story_in_feed_by_entry_content.html")).await;
    assert_eq!(media.meta[&yt("hEaDsTr0001")].in_article, Some(true), "meta: {:?}", media.meta);
    for id in ["fEeDcRd0001", "fEeDcRd0002"] {
        assert_eq!(media.meta[&yt(id)].in_article, Some(false), "{id}: {:?}", media.meta);
    }
    within_budget(took);
}

/// P15.13 round 2: the story is one of a feed of articles and counts only by
/// having over twice the text of any card.
#[tokio::test]
async fn a_story_in_a_feed_counts_by_its_length() {
    need_browser!();
    let (_, media, took) = sniff(include_str!("fixtures/story_in_feed_by_length.html")).await;
    assert_eq!(media.meta[&yt("lOnGsTr0001")].in_article, Some(true), "meta: {:?}", media.meta);
    for id in ["sHoRtCd0001", "sHoRtCd0002"] {
        assert_eq!(media.meta[&yt(id)].in_article, Some(false), "{id}: {:?}", media.meta);
    }
    within_budget(took);
}

/// gazzetta.gr waiter page (2026-10-17 re-run): the site's own show is a plain
/// link in the page header, outside any container. It tied the article's
/// Facebook video at 95 and, being found first, became the primary.
#[tokio::test]
async fn a_header_link_does_not_beat_the_articles_embedded_video() {
    need_browser!();
    let (_, media, took) = sniff(include_str!("fixtures/article_header_link_show.html")).await;
    let fb = "https://www.facebook.com/examplepage/videos/4242424243/";
    let show = yt("sTuDiOsHoW1");
    assert_eq!(media.primary_stream, fb, "all: {:?}", media.all_streams);
    assert!(media.meta[&show].link && media.meta[&show].in_article != Some(true), "meta: {:?}", media.meta);
    assert!(!media.meta[fb].link);
    let pos = |u: &str| media.all_streams.iter().position(|x| x == u);
    assert!(pos(fb) < pos(&show), "all: {:?}", media.all_streams);
    within_budget(took);
}

/// Control: a link inside the article body, with no embed, is the primary.
#[tokio::test]
async fn a_link_in_the_article_body_is_still_the_primary() {
    need_browser!();
    let (_, media, took) = sniff(include_str!("fixtures/link_in_article_body_only.html")).await;
    assert_eq!(media.primary_stream, yt("bOdYlInK001"), "all: {:?}", media.all_streams);
    assert_eq!(media.meta[&yt("bOdYlInK001")].in_article, Some(true));
    within_budget(took);
}

/// Control: a page whose only candidate is a header link still yields it.
#[tokio::test]
async fn a_lone_header_link_is_still_the_primary() {
    need_browser!();
    let (_, media, took) = sniff(include_str!("fixtures/link_in_header_only.html")).await;
    assert_eq!(media.primary_stream, yt("hEaDeRlNk01"), "all: {:?}", media.all_streams);
    within_budget(took);
}

/// A header link (unknown placement) comes first on the page; the link in the
/// article body is still found and is the primary.
#[tokio::test]
async fn a_body_link_is_found_after_a_header_link_and_wins() {
    need_browser!();
    let (_, media, took) = sniff(include_str!("fixtures/link_in_header_and_in_body.html")).await;
    let (head, body) = (yt("sHoWhEaDer1"), yt("aRtIcLeLnk1"));
    assert_eq!(media.primary_stream, body, "all: {:?}", media.all_streams);
    assert_eq!(media.meta[&body].in_article, Some(true));
    assert!(media.meta[&head].link && media.meta[&head].in_article != Some(true), "meta: {:?}", media.meta);
    within_budget(took);
}

/// Like [`sniff`], with its own deadline and no budget: a page whose only
/// candidates score below 95 polls until the deadline.
async fn sniff_until(page: &'static str, deadline_secs: u64) -> (String, DiscoveredMedia) {
    let _turn = ONE_BROWSER.lock().await;
    let adblock = tempfile::tempdir().unwrap();
    UnifiedAdBlocker::init(adblock.path().to_path_buf());
    let (base, _) = serve(page).await;
    let media = StreamSniffer::extract_media_bundle(&format!("{base}/page"), deadline_secs)
        .await
        .unwrap_or_else(|e| panic!("sniffer found nothing: {e:#}"));
    eprintln!("fixture streams: {:?}", media.all_streams);
    (base, media)
}

/// P21.5, euronews shape: two Telegram widget scripts in the story's body
/// become their t.me posts, in the article, the first one primary.
#[tokio::test]
async fn telegram_widget_scripts_in_the_body_become_t_me_posts() {
    need_browser!();
    let (_, media, took) = sniff(include_str!("fixtures/article_telegram_widgets.html")).await;
    let (first, second) = ("https://t.me/ExampleChan/101", "https://t.me/OtherChan/202");
    for u in [first, second] {
        assert!(media.all_streams.iter().any(|s| s == u), "{u}: {:?}", media.all_streams);
        assert_eq!(media.meta[u].in_article, Some(true), "{u}: {:?}", media.meta);
        assert!(!media.meta[u].elsewhere, "{u}: {:?}", media.meta);
    }
    assert_eq!(media.primary_stream, first, "all: {:?}", media.all_streams);
    within_budget(took);
}

/// P21.5: the widget script and the iframe it renders (channel names are
/// not case-sensitive) are one post.
#[tokio::test]
async fn a_rendered_telegram_iframe_and_its_script_are_one_post() {
    need_browser!();
    let (_, media, took) = sniff(include_str!("fixtures/article_telegram_script_and_iframe.html")).await;
    let posts: Vec<&String> =
        media.all_streams.iter().filter(|u| u.eq_ignore_ascii_case("https://t.me/examplechan/101")).collect();
    assert_eq!(posts.len(), 1, "all: {:?}", media.all_streams);
    within_budget(took);
}

/// P21.5 KEY, protothema shape: the story's lazy Daily Mail player is the
/// primary; the "most read" cards' videos belong to other articles.
#[tokio::test]
async fn a_lazy_daily_mail_player_beats_card_videos_of_other_stories() {
    need_browser!();
    let (base, media, took) = sniff(include_str!("fixtures/article_dailymail_and_card_videos.html")).await;
    let dm = "https://www.dailymail.co.uk/embed/video/1234567.html";
    assert_eq!(media.primary_stream, dm, "all: {:?}", media.all_streams);
    assert!(!media.meta[dm].elsewhere && !omni_browser::sniffer::is_demoted(&media.meta, dm), "meta: {:?}", media.meta);
    for c in ["a", "b", "c"] {
        let hor = format!("{base}/media/cards/{c}-hor.mp4");
        assert!(media.all_streams.contains(&hor), "{hor}: {:?}", media.all_streams);
        assert!(media.meta[&hor].elsewhere, "{hor}: {:?}", media.meta);
        assert!(omni_browser::sniffer::is_demoted(&media.meta, &hor), "{hor}");
        let sq = format!("{base}/media/cards/{c}-sq.mp4");
        if media.all_streams.contains(&sq) {
            assert!(media.meta[&sq].elsewhere, "{sq}: {:?}", media.meta);
        }
    }
    within_budget(took);
}

/// P21.5: a page whose only videos are other articles' cards: every one is
/// marked, so none is a story video (the worker ends the job for review).
#[tokio::test]
async fn card_videos_of_other_stories_alone_are_all_elsewhere() {
    need_browser!();
    let (_, media) = sniff_until(include_str!("fixtures/card_videos_of_other_stories_only.html"), 8).await;
    assert!(!media.all_streams.is_empty());
    for u in &media.all_streams {
        assert!(media.meta.get(u).is_some_and(|m| m.elsewhere), "{u}: {:?}", media.meta);
        assert!(omni_browser::sniffer::is_demoted(&media.meta, u), "{u}");
    }
}

/// P21.5 control: a short single story with a "read also" link to another
/// article keeps its own video: the story is a boundary, not a card.
#[tokio::test]
async fn a_short_story_with_a_read_also_link_keeps_its_own_video() {
    need_browser!();
    let (_, media, took) = sniff(include_str!("fixtures/short_story_with_read_also_link.html")).await;
    let own = yt("sHoRtSt0001");
    assert_eq!(media.primary_stream, own, "all: {:?}", media.all_streams);
    assert!(!media.meta[&own].elsewhere, "meta: {:?}", media.meta);
    within_budget(took);
}

/// P21.5 control: a video page whose player wrapper also holds an "up next"
/// strip of other videos' cards keeps its own video: the strip's links are
/// the strip cards', not the player's.
#[tokio::test]
async fn a_video_pages_own_player_beside_an_up_next_strip_is_not_elsewhere() {
    need_browser!();
    let (base, media) = sniff_until(include_str!("fixtures/video_page_with_up_next_strip.html"), 8).await;
    let own = format!("{base}/media/own/clip.mp4");
    assert_eq!(media.primary_stream, own, "all: {:?}", media.all_streams);
    assert!(!media.meta[&own].elsewhere, "meta: {:?}", media.meta);
    assert!(!omni_browser::sniffer::is_demoted(&media.meta, &own));
}

/// P21.7 KEY, euronews video page shape: the player plays a small rendition
/// (SHD); the page declares the full-HD file (JSON-LD and og:video). The
/// declared file stands in for it; the vertical short edit is never taken.
#[tokio::test]
async fn a_declared_full_hd_file_replaces_the_players_small_rendition() {
    need_browser!();
    let (base, media) = sniff_until(include_str!("fixtures/own_player_declared_video.html"), 8).await;
    let fhd = format!("{base}/media/mp4/FHD/12/34/FHD_NEWS_1234567_20261201120000.mp4");
    let shd = format!("{base}/media/mp4/SHD/12/34/SHD_NEWS_1234567_20261201120000.mp4");
    assert_eq!(media.primary_stream, fhd, "all: {:?}", media.all_streams);
    assert!(!media.all_streams.contains(&shd), "all: {:?}", media.all_streams);
    assert!(!media.all_streams.iter().any(|u| u.contains("FHDV")), "all: {:?}", media.all_streams);
    assert!(media.meta[&fhd].declared, "meta: {:?}", media.meta);
}

/// P21.7, euronews news article shape: no JSON-LD and no og:video, only a
/// site meta (`xx:video`); the declared file takes the element's placement.
#[tokio::test]
async fn a_news_article_declaring_its_video_in_a_site_meta_only() {
    need_browser!();
    let (base, media) = sniff_until(include_str!("fixtures/article_site_meta_video_only.html"), 8).await;
    let fhd = format!("{base}/media/mp4/FHD/23/45/FHD_NEWS_2345678_20261201130000.mp4");
    assert_eq!(media.primary_stream, fhd, "all: {:?}", media.all_streams);
    assert_eq!(media.meta[&fhd].in_article, Some(true), "meta: {:?}", media.meta);
    assert!(!media.all_streams.iter().any(|u| u.contains("FHDV")), "all: {:?}", media.all_streams);
}

/// P21.7: a player the sniffer cannot see into (a frame); the page's one
/// declared file is its video.
#[tokio::test]
async fn a_page_whose_player_sits_in_a_frame_still_gets_its_one_declared_video() {
    need_browser!();
    let (base, media) = sniff_until(include_str!("fixtures/declared_video_player_in_frame.html"), 8).await;
    assert_eq!(media.primary_stream, format!("{base}/media/declared/clip-1080p.mp4"), "all: {:?}", media.all_streams);
}

/// P21.7: a page that declares several clips and plays none of them takes
/// none of them; its embed is the only candidate.
#[tokio::test]
async fn a_hub_page_declaring_several_videos_takes_none_of_them_alone() {
    need_browser!();
    let (_, media, took) = sniff(include_str!("fixtures/hub_page_declaring_several_videos.html")).await;
    assert_eq!(media.all_streams, vec![yt("aBcDeFgHiJk")]);
    within_budget(took);
}

/// P21.7: Dailymotion's current player (iframe `player/<pid>.html?video=`
/// and the script embed `data-video`) is its video; a player address with
/// no video and a bad id add nothing.
#[tokio::test]
async fn dailymotions_current_player_is_its_video() {
    need_browser!();
    let (_, media, took) = sniff(include_str!("fixtures/dailymotion_current_player.html")).await;
    for u in ["https://www.dailymotion.com/video/x9zzzz1", "https://www.dailymotion.com/video/x8yyyy2"] {
        assert!(media.all_streams.iter().any(|s| s == u), "{u}: {:?}", media.all_streams);
        assert_eq!(media.meta[u].in_article, Some(true), "{u}: {:?}", media.meta);
    }
    let dm: Vec<&String> = media.all_streams.iter().filter(|u| u.contains("dailymotion")).collect();
    assert_eq!(dm.len(), 2, "all: {:?}", media.all_streams);
    within_budget(took);
}

/// P21.7 (lead's decision, review): beside the Dailymotion player, the page's
/// own file is the same video: kept last only as the fallback (the job takes
/// it if Dailymotion is gone), and its small rendition is gone.
#[tokio::test]
async fn beside_dailymotion_the_declared_file_is_only_its_fallback() {
    need_browser!();
    let (base, media, took) = sniff(include_str!("fixtures/dailymotion_and_declared_video.html")).await;
    let dm = "https://www.dailymotion.com/video/x7wwww3".to_string();
    let fhd = format!("{base}/media/mp4/FHD/34/56/FHD_NEWS_3456789_20261201140000.mp4");
    assert_eq!(media.all_streams, vec![dm.clone(), fhd.clone()]);
    assert!(media.meta[&fhd].fallback && !media.meta[&dm].fallback, "meta: {:?}", media.meta);
    within_budget(took);
}

/// P21.7 review: another story's card video that og:video also names stays
/// that story's: it is not chosen over the article's own video.
#[tokio::test]
async fn a_card_video_named_by_og_video_stays_another_storys() {
    need_browser!();
    let (base, media) = sniff_until(include_str!("fixtures/card_video_named_by_og_video.html"), 8).await;
    let (card, own) = (format!("{base}/media/cards/a-hor.mp4"), format!("{base}/media/own/clip.mp4"));
    assert_eq!(media.primary_stream, own, "all: {:?}", media.all_streams);
    assert!(media.meta[&card].elsewhere && !media.meta[&card].declared, "meta: {:?}", media.meta);
    assert!(omni_browser::sniffer::is_demoted(&media.meta, &card));
}

/// P21.6c, protothema shape: the story's body is named only by a class token
/// (`articleContainer__main`), not by a selector the sniffer knows. Its video
/// is in the article and primary; the aside's and the card grid's are not.
#[tokio::test]
async fn a_story_body_named_by_a_class_token_is_the_article() {
    need_browser!();
    let (base, media) = sniff_until(include_str!("fixtures/story_body_by_class_token.html"), 8).await;
    let (body, aside) = (yt("bOdYvId0001"), yt("aSiDeVi0001"));
    assert_eq!(media.meta[&body].in_article, Some(true), "meta: {:?}", media.meta);
    assert_eq!(media.primary_stream, body, "all: {:?}", media.all_streams);
    assert_eq!(media.meta[&aside].in_article, Some(false), "meta: {:?}", media.meta);
    assert!(omni_browser::sniffer::is_demoted(&media.meta, &aside), "meta: {:?}", media.meta);
    for c in ["c1", "c2", "c3"] {
        let card = format!("{base}/media/cards/{c}.mp4");
        assert_eq!(media.meta[&card].in_article, Some(false), "{card}: {:?}", media.meta);
    }
}

/// P21.6c: short teasers in cards, each in a block named like a body
/// (`article-text`), are not a story: below 400 characters a class token
/// says nothing, so a grid with no story still says nothing (`None`).
#[tokio::test]
async fn teaser_texts_named_like_a_body_do_not_make_cards_stories() {
    need_browser!();
    let (_, media) = sniff_until(include_str!("fixtures/teaser_cards_named_like_a_body.html"), 8).await;
    assert!(!media.all_streams.is_empty());
    for u in &media.all_streams {
        assert_eq!(media.meta.get(u).and_then(|m| m.in_article), None, "{u}: {:?}", media.meta);
    }
}

/// P21.6c review, protothema shape: the body named by a class token also
/// holds a feed of link-less card `<article>`s. The cards are other
/// stories': out of the article; the story's own video stays in and primary.
#[tokio::test]
async fn cards_inside_a_body_named_by_a_class_token_are_not_the_article() {
    need_browser!();
    let (base, media) = sniff_until(include_str!("fixtures/story_body_by_class_token_holding_a_card_feed.html"), 8).await;
    let story = yt("fEeDsToRy01");
    assert_eq!(media.meta[&story].in_article, Some(true), "meta: {:?}", media.meta);
    assert_eq!(media.primary_stream, story, "all: {:?}", media.all_streams);
    for c in ["f1", "f2", "f3"] {
        let card = format!("{base}/media/feed/{c}.mp4");
        assert_eq!(media.meta[&card].in_article, Some(false), "{card}: {:?}", media.meta);
    }
}

/// P21.6c review: a long excerpt card in an `<aside>`, named like a body
/// (`article.news-content`), is still a sidebar card: out of the article.
#[tokio::test]
async fn a_long_card_named_like_a_body_in_an_aside_is_not_the_article() {
    need_browser!();
    let (_, media) = sniff_until(include_str!("fixtures/long_excerpt_card_named_like_a_body_in_aside.html"), 8).await;
    assert_eq!(media.meta[&yt("aSiDeExCrP1")].in_article, Some(false), "meta: {:?}", media.meta);
    assert_eq!(media.meta[&yt("aSiDeStOrY1")].in_article, Some(true), "meta: {:?}", media.meta);
    assert_eq!(media.primary_stream, yt("aSiDeStOrY1"), "all: {:?}", media.all_streams);
}

/// P21.6c review, protothema shape: the comments (`#Comments`, capital C)
/// sit inside the body named by a class token. A reader's video there is
/// not the article's; the story's video stays primary.
#[tokio::test]
async fn a_video_in_capitalised_comments_inside_the_body_is_not_the_article() {
    need_browser!();
    let (_, media) = sniff_until(include_str!("fixtures/comments_by_capitalised_id_in_body.html"), 8).await;
    let (story, comment) = (yt("cOmMsToRy01"), yt("cOmMvIdEo01"));
    assert_ne!(media.meta[&comment].in_article, Some(true), "meta: {:?}", media.meta);
    assert_eq!(media.meta[&story].in_article, Some(true), "meta: {:?}", media.meta);
    assert_eq!(media.primary_stream, story, "all: {:?}", media.all_streams);
}

/// P21.6a: like [`sniff_until`], with a second site for the page's frames on
/// the IPv6 loopback (another site than the page's 127.0.0.1); `{{FRAME}}` in
/// the fixture becomes its address. `None`, with a visible warning, when
/// `[::1]` cannot be bound.
async fn sniff_pair(page: &'static str, deadline_secs: u64) -> Option<(String, String, DiscoveredMedia)> {
    let Ok(listener) = tokio::net::TcpListener::bind("[::1]:0").await else {
        eprintln!("WARNING: skipping unnamed player fixture test -- no IPv6 loopback");
        return None;
    };
    let frame = format!("http://{}", listener.local_addr().unwrap());
    let app = Router::new().fallback(|| async {
        ([(header::CONTENT_TYPE, "text/html; charset=utf-8")], "<!doctype html><html><body><p>Εφευρεμένος παίκτης</p></body></html>")
    });
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let page: &'static str = Box::leak(page.replace("{{FRAME}}", &frame).into_boxed_str());
    let (base, media) = sniff_until(page, deadline_secs).await;
    Some((base, frame, media))
}

/// P21.6a KEY: the article's only video is in a player of another site no
/// rule knows; its page is the last resort, marked a frame, in the article.
#[tokio::test]
async fn an_unnamed_player_in_the_body_is_the_last_resort() {
    need_browser!();
    let Some((_, frame, media)) = sniff_pair(include_str!("fixtures/article_unknown_player_frame.html"), 8).await else { return };
    let player = format!("{frame}/player/1");
    assert_eq!(media.primary_stream, player, "all: {:?}", media.all_streams);
    assert!(media.meta[&player].frame, "meta: {:?}", media.meta);
    assert_eq!(media.meta[&player].in_article, Some(true), "meta: {:?}", media.meta);
}

/// P21.6a: beside the article's own video, the unnamed player is not taken.
#[tokio::test]
async fn an_unnamed_player_is_not_taken_beside_the_articles_own_video() {
    need_browser!();
    let Some((base, frame, media)) = sniff_pair(include_str!("fixtures/article_unknown_player_frame_and_own_video.html"), 8).await
    else {
        return;
    };
    assert_eq!(media.primary_stream, format!("{base}/media/own/clip.mp4"), "all: {:?}", media.all_streams);
    assert!(!media.all_streams.iter().any(|u| u.starts_with(&frame)), "all: {:?}", media.all_streams);
}

/// P21.6a: a player in a card of another article (in the body, or in the
/// grid below it) is never taken; the story's own unnamed player is.
#[tokio::test]
async fn an_unnamed_player_in_another_articles_card_is_not_taken() {
    need_browser!();
    let Some((_, frame, media)) = sniff_pair(include_str!("fixtures/article_unknown_player_frame_and_card.html"), 8).await else {
        return;
    };
    assert_eq!(media.primary_stream, format!("{frame}/player/1"), "all: {:?}", media.all_streams);
    for card in ["/player/2", "/player/3"] {
        assert!(!media.all_streams.iter().any(|u| u.ends_with(card)), "{card}: {:?}", media.all_streams);
    }
}

/// P23.5 KEY: a page builder's post-content element is the story's body, though no class of a
/// theme names it and the layout wrapper is called `sidebar-none`. A related box in it and the
/// real right column beside it are still outside.
#[tokio::test]
async fn a_page_builders_post_content_is_the_article() {
    need_browser!();
    let (_, media, took) = sniff(include_str!("fixtures/builder_elementor_post.html")).await;
    assert_eq!(media.meta[&yt("bUiLdErVid1")].in_article, Some(true), "meta: {:?}", media.meta);
    assert_eq!(media.primary_stream, yt("bUiLdErVid1"), "all: {:?}", media.all_streams);
    for id in ["bUiLdErReL1", "bUiLdErSiD1"] {
        assert_eq!(media.meta[&yt(id)].in_article, Some(false), "{id}: {:?}", media.meta);
    }
    within_budget(took);
}

/// P23.5: `sidebar-none` on the wrapper of the whole story is the layout's state, not a widget:
/// with no known container the embed's place is unknown, not outside. The real column is outside.
#[tokio::test]
async fn a_layout_wrappers_sidebar_state_is_no_outside_marker() {
    need_browser!();
    let (_, media, took) = sniff(include_str!("fixtures/layout_state_no_container.html")).await;
    assert_eq!(media.meta[&yt("wRaPpErVid1")].in_article, None, "meta: {:?}", media.meta);
    assert_eq!(media.meta[&yt("wRaPpErSiD1")].in_article, Some(false), "meta: {:?}", media.meta);
    within_budget(took);
}

/// P23.5 control: the same wrapper around a body the script already knew.
#[tokio::test]
async fn a_sidebar_state_around_a_known_body_changes_nothing() {
    need_browser!();
    let (_, media, took) = sniff(include_str!("fixtures/layout_state_known_container.html")).await;
    assert_eq!(media.meta[&yt("kNoWnBoDy01")].in_article, Some(true), "meta: {:?}", media.meta);
    assert_eq!(media.meta[&yt("kNoWnSiDe01")].in_article, Some(false), "meta: {:?}", media.meta);
    within_budget(took);
}
