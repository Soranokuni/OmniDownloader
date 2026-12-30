//! P22.3: which of a page's videos are the article's own, against invented
//! pages in real Chrome/Edge: the site's own players, links in the text,
//! players that wait for a click, and unnamed players in frames.
//!
//! Skipped with a visible warning when no browser is installed.

use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant};

use axum::http::{header, HeaderMap, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use axum::Router;

use omni_browser::adblock::UnifiedAdBlocker;
use omni_browser::sniffer::{DiscoveredMedia, StreamSniffer};

const TEXT: &str = "Εφευρεμένο κείμενο του άρθρου για μια εφευρεμένη γιορτή σε ένα εφευρεμένο χωριό. Οι εφευρεμένοι κάτοικοι \
μαζεύτηκαν στην πλατεία από νωρίς το απόγευμα και έμειναν μέχρι αργά το βράδυ, χωρίς ονόματα.";

fn browser_installed() -> bool {
    omni_core::egress_proxy::set_allow(omni_core::net::CidrSet::parse(&["127.0.0.0/8".to_string(), "::1/128".to_string()]).unwrap());
    let found = !omni_browser::browser::HeadlessBrowserManager::find_system_browsers().is_empty();
    if !found {
        eprintln!("WARNING: skipping article video test -- no Chrome/Edge installed");
    }
    found
}

/// The path and the referer of every request a site got.
type Seen = Arc<StdMutex<Vec<(String, Option<String>)>>>;

/// A site of `pages` (path, HTML) on `ip`; `/media/*` answers as a manifest or
/// a file, `/hang*` never answers. `{{BASE}}` is its own address. A page that is an HLS
/// playlist is answered as one; `302 /path` sends on.
async fn site(ip: &str, pages: Vec<(&'static str, String)>) -> Option<(String, Seen)> {
    let Ok(listener) = tokio::net::TcpListener::bind(ip).await else {
        eprintln!("WARNING: skipping article video test -- {ip} cannot be bound");
        return None;
    };
    let base = format!("http://{}", listener.local_addr().unwrap());
    let seen: Seen = Arc::default();
    let (b, s) = (base.clone(), seen.clone());
    let app = Router::new().fallback(move |uri: Uri, headers: HeaderMap| {
        let referer = headers.get(header::REFERER).and_then(|v| v.to_str().ok()).map(str::to_string);
        s.lock().unwrap().push((uri.path().to_string(), referer));
        let page = pages.iter().find(|(p, _)| *p == uri.path()).map(|(_, h)| h.replace("{{BASE}}", &b));
        async move {
            let path = uri.path();
            if path.starts_with("/hang") {
                std::future::pending::<()>().await;
            }
            respond(path, page)
        }
    });
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    Some((base, seen))
}

fn respond(path: &str, page: Option<String>) -> Response {
    let cors = (header::ACCESS_CONTROL_ALLOW_ORIGIN, "*");
    match page {
        Some(to) if to.starts_with("302 ") => return (StatusCode::FOUND, [(header::LOCATION, to[4..].to_string()), (cors.0, "*".into())]).into_response(),
        Some(text) if text.starts_with("#EXTM3U") => return ([(header::CONTENT_TYPE, "application/vnd.apple.mpegurl"), cors], text).into_response(),
        Some(html) => return ([(header::CONTENT_TYPE, "text/html; charset=utf-8")], html).into_response(),
        None => {}
    }
    if path.starts_with("/id/") {
        return StatusCode::NOT_FOUND.into_response();
    }
    if path.ends_with(".m3u8") {
        return ([(header::CONTENT_TYPE, "application/vnd.apple.mpegurl"), cors], "#EXTM3U\n#EXT-X-VERSION:3\n").into_response();
    }
    if path.ends_with(".mp4") {
        return ([(header::CONTENT_TYPE, "video/mp4"), cors], vec![0u8; 32]).into_response();
    }
    StatusCode::NOT_FOUND.into_response()
}

static ONE_BROWSER: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

async fn turn() -> (tempfile::TempDir, tokio::sync::MutexGuard<'static, ()>) {
    let guard = ONE_BROWSER.lock().await;
    let dir = tempfile::tempdir().unwrap();
    UnifiedAdBlocker::init(dir.path().to_path_buf());
    (dir, guard)
}

fn article(body: &str) -> String {
    format!("<!doctype html><html lang=\"el\"><head><meta charset=\"utf-8\"><title>Δοκιμή</title></head><body><main><article><h1>Εφευρεμένος τίτλος</h1><p>{TEXT}</p>{body}<p>{TEXT}</p></article></main></body></html>")
}

async fn sniff(url: &str, secs: u64) -> DiscoveredMedia {
    let m = StreamSniffer::extract_media_bundle(url, secs).await.unwrap_or_else(|e| panic!("nothing found: {e:#}"));
    eprintln!("streams {:?}\nmeta {:?}\nplayers {:?} frames {:?}", m.all_streams, m.meta, m.players, m.frame_of);
    m
}

/// The streams the page shows as players inside the article.
fn own(m: &DiscoveredMedia, base: &str) -> Vec<String> {
    let mut v: Vec<String> = m
        .all_streams
        .iter()
        .filter(|u| m.meta.get(*u).is_some_and(|x| x.embedded && x.in_article == Some(true) && !x.elsewhere && !x.frame))
        .map(|u| u.replace(base, ""))
        .collect();
    v.sort();
    v
}

#[tokio::test]
async fn the_articles_three_own_players_are_told_from_the_sidebar_and_the_card() {
    if !browser_installed() {
        return;
    }
    let _t = turn().await;
    let v = |f: &str| format!("<video width=\"640\" height=\"360\" controls src=\"{{{{BASE}}}}/media/{f}.mp4\"></video>");
    let html = article(&format!("{}<p>{TEXT}</p>{}{}", v("one"), v("two"), v("three"))).replace(
        "</main>",
        &format!(
            "<aside class=\"sidebar\">{}</aside><div class=\"related\"><div class=\"card\"><a href=\"{{{{BASE}}}}/topika/alli-mia-efevremeni-istoria/\"><h3>Άλλη ιστορία</h3></a>{}</div></div></main>",
            v("side"),
            v("card")
        ),
    );
    let Some((base, _)) = site("127.0.0.1:0", vec![("/page", html)]).await else { return };
    let m = sniff(&format!("{base}/page"), 5).await;
    assert_eq!(own(&m, &base), ["/media/one.mp4", "/media/three.mp4", "/media/two.mp4"]);
    assert_eq!(m.players.bare, 0, "a visible video outside the article");
}

#[tokio::test]
async fn every_youtube_link_of_the_text_is_found_and_no_menu_link_after_it() {
    if !browser_installed() {
        return;
    }
    let _t = turn().await;
    let a = |id: &str| format!("<p>Δείτε <a href=\"https://www.youtube.com/watch?v={id}\">εδώ</a></p>");
    let html = article(&format!("{}{}{}{}", a("tExTlInK001"), a("tExTlInK002"), a("tExTlInK001"), a("tExTlInK003")))
        .replace("</main>", &format!("</main><footer>{}</footer>", a("fOoTeRsHoW1")));
    let Some((base, _)) = site("127.0.0.1:0", vec![("/page", html)]).await else { return };
    let m = sniff(&format!("{base}/page"), 5).await;
    let ids: Vec<&str> = m.all_streams.iter().filter_map(|u| u.strip_prefix("https://www.youtube.com/watch?v=")).collect();
    assert_eq!(ids, ["tExTlInK001", "tExTlInK002", "tExTlInK003"]);
    assert!(m.meta.values().all(|x| x.link && !x.embedded && x.in_article == Some(true)), "{:?}", m.meta);
}

/// One element that plays a pre-roll and then the story: the page does not say
/// which is the article's, so neither counts as its player.
#[tokio::test]
async fn a_pre_roll_in_the_storys_own_element_is_not_a_player_of_the_article() {
    if !browser_installed() {
        return;
    }
    let _t = turn().await;
    let html = article(
        "<video id=\"v\" width=\"640\" height=\"360\" src=\"{{BASE}}/media/spot.mp4\"></video><video width=\"640\" height=\"360\" src=\"{{BASE}}/media/second.mp4\"></video>
         <script>setTimeout(() => { document.getElementById('v').src = '{{BASE}}/media/story.mp4'; }, 6000);</script>",
    );
    let Some((base, _)) = site("127.0.0.1:0", vec![("/page", html)]).await else { return };
    let m = sniff(&format!("{base}/page"), 9).await;
    for f in ["spot", "story"] {
        let u = format!("{base}/media/{f}.mp4");
        assert!(m.all_streams.contains(&u) && !m.meta[&u].embedded, "{f}: {:?}", m.meta);
    }
    assert_eq!(own(&m, &base), ["/media/second.mp4"]);
}

/// Review of P22.3: the pre-roll is a file and the story comes from a script (`blob:`).
/// Seen before and after the change, and cut while the file still shows because the story's
/// manifest was already asked for: the file is never told as the article's player.
#[tokio::test]
async fn a_file_pre_roll_before_a_script_fed_story_is_not_a_player_of_the_article() {
    if !browser_installed() {
        return;
    }
    let _t = turn().await;
    let el = "<video id=\"v\" width=\"640\" height=\"360\" src=\"{{BASE}}/media/spot.mp4\"></video>";
    let feed = "document.getElementById('v').src = URL.createObjectURL(new MediaSource());";
    let seen = article(&format!("{el}<script>setTimeout(() => {{ {feed} }}, 4000);</script>"));
    let cut = article(&format!(
        "{el}<script>setTimeout(() => fetch('{{{{BASE}}}}/media/' + 'story/master.m3u8'), 300); setTimeout(() => {{ {feed} }}, 20000);</script>"
    ));
    let Some((base, _)) = site("127.0.0.1:0", vec![("/seen", seen), ("/cut", cut)]).await else { return };
    let m = sniff(&format!("{base}/seen"), 9).await;
    assert!(!m.meta[&format!("{base}/media/spot.mp4")].embedded, "{:?}", m.meta);
    let m = sniff(&format!("{base}/cut"), 9).await;
    // One manifest and no element it could belong to: the worker counts no file as a player.
    assert_eq!((m.players.bare, m.players.streams.clone()), (0, vec![format!("{base}/media/story/master.m3u8")]));
}

/// Review of P22.3: a video inside a link to another page, a small one and a silent loop
/// decorate the page; the files of one element are one video.
#[tokio::test]
async fn decorations_are_not_players_and_one_elements_files_are_one_video() {
    if !browser_installed() {
        return;
    }
    let _t = turn().await;
    let html = article(
        "<a href=\"{{BASE}}/other\"><video width=\"640\" height=\"360\" src=\"{{BASE}}/media/linked.mp4\"></video></a>
         <a href=\"#top\"><video width=\"640\" height=\"360\" controls src=\"{{BASE}}/media/anchor.mp4\"></video></a>
         <video width=\"160\" height=\"90\" src=\"{{BASE}}/media/small.mp4\"></video>
         <video width=\"640\" height=\"360\" autoplay loop muted src=\"{{BASE}}/media/loop.mp4\"></video>
         <video width=\"640\" height=\"360\" autoplay loop muted controls src=\"{{BASE}}/media/gif.mp4\"></video>
         <video width=\"640\" height=\"360\" controls><source src=\"{{BASE}}/media/story.mp4\"><source src=\"{{BASE}}/media/story_low.mp4\"></video>",
    );
    let Some((base, _)) = site("127.0.0.1:0", vec![("/page", html)]).await else { return };
    let m = sniff(&format!("{base}/page"), 5).await;
    assert_eq!(own(&m, &base), ["/media/anchor.mp4", "/media/gif.mp4", "/media/story.mp4"]);
    let (first, other) = (format!("{base}/media/story.mp4"), format!("{base}/media/story_low.mp4"));
    assert_eq!(m.players.alternatives, [(other, first)].into());
}

/// Review of P22.3: a video-ad library or tag is noticed on the page and in an unnamed
/// player's frame, also when it is blocked; a display ad's script is not one.
#[tokio::test]
async fn a_video_ad_library_is_noticed_and_a_display_ad_is_not() {
    if !browser_installed() {
        return;
    }
    let _t = turn().await;
    let film = "<video width=\"640\" height=\"360\" src=\"{{BASE}}/media/film.mp4\"></video>";
    let Some((player, _)) = site(
        "[::1]:0",
        vec![("/player/1", "<!doctype html><html><head><script src=\"{{BASE}}/lib/ima3.js\"></script></head><body><video width=\"600\" height=\"340\" src=\"{{BASE}}/media/spot.mp4\"></video></body></html>".into())],
    )
    .await
    else {
        return;
    };
    let pages = vec![
        ("/plain", article(film)),
        ("/display", article(&format!("{film}<script src=\"https://pagead2.googlesyndication.com/pagead/js/adsbygoogle.js\"></script>"))),
        ("/library", article(&format!("{film}<script src=\"https://imasdk.googleapis.com/js/sdkloader/ima3.js\"></script>"))),
        ("/tag", article(&format!("{film}<script>fetch('{{{{BASE}}}}/ads/vast.xml').catch(() => {{}});</script>"))),
        ("/framed", article(&format!("<iframe width=\"640\" height=\"360\" src=\"{player}/player/1\"></iframe>"))),
    ];
    let Some((base, _)) = site("127.0.0.1:0", pages).await else { return };
    for (page, ads) in [("plain", false), ("display", false), ("library", true), ("tag", true), ("framed", true)] {
        assert_eq!(sniff(&format!("{base}/{page}"), 4).await.players.video_ads, ads, "{page}");
    }
    let alone = StreamSniffer::extract_frame(&format!("{player}/player/1"), &format!("{base}/framed"), 4).await.media.unwrap();
    assert!(alone.players.video_ads);
}

/// P22.4: a page whose only video is the article's own file is left once it has settled, not
/// watched for the whole 25 s; with an ad library on it, the file may be the ad: watched on.
#[tokio::test]
async fn a_settled_page_is_not_watched_to_the_end() {
    if !browser_installed() {
        return;
    }
    let _t = turn().await;
    let film = "<video width=\"640\" height=\"360\" src=\"{{BASE}}/media/film.mp4\"></video>";
    let pages = vec![("/plain", article(film)), ("/ads", article(&format!("{film}<script src=\"{{{{BASE}}}}/lib/ima3.js\"></script>")))];
    let Some((base, _)) = site("127.0.0.1:0", pages).await else { return };
    let mut took = Vec::new();
    for page in ["plain", "ads"] {
        let started = Instant::now();
        let m = sniff(&format!("{base}/{page}"), 25).await;
        assert_eq!(own(&m, &base), ["/media/film.mp4"]);
        took.push(started.elapsed());
    }
    eprintln!("settled after {took:?}");
    assert!(took[0] >= Duration::from_secs(12) && took[0] < Duration::from_secs(22), "{took:?}");
    assert!(took[1] >= Duration::from_secs(25), "{took:?}");
}

/// A player a script feeds names no file: its manifest is handed over with the
/// number of such players, and with none when any visible video is elsewhere.
#[tokio::test]
async fn a_script_fed_players_manifest_is_counted_only_when_every_video_is_the_articles() {
    if !browser_installed() {
        return;
    }
    let _t = turn().await;
    let player = "<video id=\"v\" width=\"640\" height=\"360\"></video><script>document.getElementById('v').src = URL.createObjectURL(new MediaSource());
        fetch('{{BASE}}/media/' + 'clip/master.m3u8');</script>";
    let alone = article(player);
    let beside = alone.replace("</main>", "<aside><video width=\"300\" height=\"200\"></video></aside></main>");
    let Some((base, _)) = site("127.0.0.1:0", vec![("/alone", alone), ("/beside", beside)]).await else { return };
    let m = sniff(&format!("{base}/alone"), 6).await;
    assert_eq!((m.players.bare, m.players.streams.clone()), (1, vec![format!("{base}/media/clip/master.m3u8")]));
    let m = sniff(&format!("{base}/beside"), 6).await;
    assert_eq!(m.players.bare, 0);
}

/// A player that loads nothing until it is clicked; the links, the share widget
/// and a button that leaves the page give nothing.
#[tokio::test]
async fn a_click_to_play_player_is_pressed_and_the_page_is_never_left() {
    if !browser_installed() {
        return;
    }
    let _t = turn().await;
    let boxed = |inner: &str| format!("<div style=\"width:640px;height:360px;background:#222\">{inner}</div><p>{TEXT}</p>");
    let html = article(&format!(
        "{}{}{}{}",
        boxed("<a class=\"play\" href=\"{{BASE}}/other\"><span class=\"play-icon\" style=\"display:block;width:80px;height:80px\"></span></a>"),
        boxed("<div class=\"share-box\"><button class=\"play\" onclick=\"fetch('{{BASE}}/media/share.mp4')\">x</button></div>"),
        boxed("<button class=\"btn play\" style=\"width:80px;height:80px\" onclick=\"location.href='{{BASE}}/other'\">▶</button>"),
        boxed("<div class=\"playButton\" style=\"width:80px;height:80px\" onclick=\"fetch('{{BASE}}/media/' + 'story/master.m3u8')\"></div>"),
    ));
    let other = article("<video width=\"640\" height=\"360\" src=\"{{BASE}}/media/other.mp4\"></video>");
    let Some((base, seen)) = site("127.0.0.1:0", vec![("/page", html), ("/other", other)]).await else { return };
    let m = sniff(&format!("{base}/page"), 12).await;
    assert_eq!(m.all_streams, [format!("{base}/media/story/master.m3u8")]);
    let paths: Vec<String> = seen.lock().unwrap().iter().map(|(p, _)| p.clone()).collect();
    assert!(!paths.iter().any(|p| p == "/other" || p.contains("share")), "{paths:?}");
}

const PLAYER: &str = "<!doctype html><html><body><video width=\"600\" height=\"340\"></video><script>fetch('{{BASE}}/media/' + 'framed/master.m3u8');</script></body></html>";
const CLICK_PLAYER: &str = "<!doctype html><html><head><link rel=\"canonical\" href=\"{{BASE}}/watch-page\"></head><body><div class=\"play\" style=\"width:600px;height:340px\" onclick=\"fetch('{{BASE}}/media/' + 'clicked/master.m3u8')\"></div></body></html>";

/// The stream an unnamed player's frame asks for is behind the player's page
/// (yt-dlp reads that first) and marked `frame`, so it waits for MCR; the
/// approval is about the player's page.
#[tokio::test]
async fn an_unnamed_players_stream_is_read_out_of_its_frame() {
    if !browser_installed() {
        return;
    }
    let _t = turn().await;
    let Some((player, _)) = site("[::1]:0", vec![("/player/1", PLAYER.into())]).await else { return };
    let html = article(&format!("<iframe width=\"640\" height=\"360\" src=\"{player}/player/1\"></iframe>"));
    let Some((base, _)) = site("127.0.0.1:0", vec![("/page", html)]).await else { return };
    let m = sniff(&format!("{base}/page"), 6).await;
    let (page, stream) = (format!("{player}/player/1"), format!("{player}/media/framed/master.m3u8"));
    assert_eq!(m.all_streams, [page.clone(), stream.clone()]);
    assert!(m.meta[&stream].frame && m.meta[&page].frame, "{:?}", m.meta);
    assert_eq!(m.frame_of.get(&stream), Some(&page));
    assert!(!m.frame_of.contains_key(&page));
}

/// KEY (P28.2): the article's player never answers, and a sidebar's player on the same host plays
/// another story's video: that video is not the article's.
#[tokio::test]
async fn a_sidebar_players_stream_is_not_credited_to_the_articles_player_on_its_host() {
    if !browser_installed() {
        return;
    }
    let _t = turn().await;
    let Some((player, seen)) = site("[::1]:0", vec![("/player/2", PLAYER.into())]).await else { return };
    let html = article(&format!("<iframe width=\"640\" height=\"360\" src=\"{player}/hang/1\"></iframe>"))
        .replace("</main>", &format!("</main><aside><iframe width=\"300\" height=\"200\" src=\"{player}/player/2\"></iframe></aside>"));
    let Some((base, _)) = site("127.0.0.1:0", vec![("/page", html)]).await else { return };
    let m = sniff(&format!("{base}/page"), 6).await;
    assert!(seen.lock().unwrap().iter().any(|(p, _)| p == "/media/framed/master.m3u8"), "the sidebar played nothing: the test proves nothing");
    assert_eq!(m.all_streams, [format!("{player}/hang/1")]);
    assert!(m.frame_of.is_empty(), "{:?}", m.frame_of);
}

/// The other side of it: a player sent on to another address of its host is still the article's.
#[tokio::test]
async fn a_player_that_was_sent_on_still_gives_its_stream() {
    if !browser_installed() {
        return;
    }
    let _t = turn().await;
    let Some((player, _)) = site("[::1]:0", vec![("/go/1", "302 /player/1".into()), ("/player/1", PLAYER.into())]).await else { return };
    let html = article(&format!("<iframe width=\"640\" height=\"360\" src=\"{player}/go/1\"></iframe>"));
    let Some((base, _)) = site("127.0.0.1:0", vec![("/page", html)]).await else { return };
    let m = sniff(&format!("{base}/page"), 6).await;
    let stream = format!("{player}/media/framed/master.m3u8");
    assert_eq!(m.frame_of.get(&stream), Some(&format!("{player}/go/1")), "{:?}", m.all_streams);
}

/// The player's own page, opened with the article as referer: its click-to-play
/// box is pressed, its canonical (the site's whole video page) not followed.
#[tokio::test]
async fn a_players_own_page_is_read_with_the_article_as_referer() {
    if !browser_installed() {
        return;
    }
    let _t = turn().await;
    let watch = "<video width=\"600\" height=\"340\" src=\"{{BASE}}/media/next.mp4\"></video>".to_string();
    let Some((player, seen)) = site("[::1]:0", vec![("/player/1", CLICK_PLAYER.into()), ("/watch-page", watch)]).await else { return };
    let page = format!("{player}/player/1");
    let m = StreamSniffer::extract_frame(&page, "http://127.0.0.1:4444/a/story", 15).await.media.unwrap();
    let stream = format!("{player}/media/clicked/master.m3u8");
    assert_eq!((m.primary_stream.clone(), m.all_streams.len(), m.cookies.clone()), (stream.clone(), 1, None));
    assert!(m.meta[&stream].frame);
    assert_eq!((m.frame_of.get(&stream), m.referer.as_str()), (Some(&page), page.as_str()));
    let seen = seen.lock().unwrap().clone();
    let referer = seen.iter().find(|(p, _)| p == "/player/1").and_then(|(_, r)| r.clone());
    assert!(referer.is_some_and(|r| r.starts_with("http://127.0.0.1:4444/")), "{seen:?}");
    assert!(!seen.iter().any(|(p, _)| p == "/watch-page"));
    // An address the frame rule refuses is not opened at all.
    assert!(StreamSniffer::extract_frame("http://192.168.77.1/p", "http://127.0.0.1:4444/a/story", 15).await.media.is_err());
}

/// F3: a player that never answers ends within the sniff's limits, in the
/// article and opened by itself.
#[tokio::test]
async fn a_player_that_never_answers_does_not_hold_the_sniff() {
    if !browser_installed() {
        return;
    }
    let _t = turn().await;
    let Some((player, _)) = site("[::1]:0", vec![]).await else { return };
    let html = article(&format!("<iframe width=\"640\" height=\"360\" src=\"{player}/hang/1\"></iframe>"));
    let Some((base, _)) = site("127.0.0.1:0", vec![("/page", html)]).await else { return };
    let started = Instant::now();
    let m = sniff(&format!("{base}/page"), 5).await;
    assert_eq!(m.all_streams, [format!("{player}/hang/1")], "the player's page is all there is");
    assert!(started.elapsed() < Duration::from_secs(5 + 45), "{:?}", started.elapsed());
    let started = Instant::now();
    let alone = StreamSniffer::extract_frame(&format!("{player}/hang/1"), &format!("{base}/page"), 5).await;
    assert!(alone.media.is_err());
    assert!(started.elapsed() < Duration::from_secs(5 + 15 + 15), "{:?}", started.elapsed());
}

/// P22.7: a list's rule for the site's banner folder leaves the article's own
/// video a candidate; a file in that folder is still an advertisement.
#[tokio::test]
async fn a_banner_rule_of_the_site_does_not_drop_the_articles_own_video() {
    if !browser_installed() {
        return;
    }
    let _t = turn().await;
    // Only this folder: the other tests' sites share the host and the blocker.
    UnifiedAdBlocker::global().parse_and_insert_rules("||127.0.0.1/flash/banners/2015/\n");
    let v = |f: &str| format!("<video width=\"640\" height=\"360\" controls src=\"{{{{BASE}}}}/{f}.mp4\"></video>");
    let html = article(&format!("{}<p>{TEXT}</p>{}", v("uploads/own"), v("flash/banners/2015/spot")));
    let Some((base, _)) = site("127.0.0.1:0", vec![("/page", html)]).await else { return };
    let m = sniff(&format!("{base}/page"), 5).await;
    assert_eq!(own(&m, &base), ["/uploads/own.mp4"]);
    assert!(!m.all_streams.iter().any(|u| u.contains("/banners/")), "{:?}", m.all_streams);
}

/// The case of P28.1: the player's master is at an address without `.m3u8` and sent on to the
/// real one; the frame then asks for one rendition's picture and for its sound apart.
const CASE_MASTER: &str = "#EXTM3U
#EXT-X-VERSION:6
#EXT-X-INDEPENDENT-SEGMENTS
#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"audio\",NAME=\"Original\",DEFAULT=YES,AUTOSELECT=YES,URI=\"audio/audio.m3u8\"
#EXT-X-STREAM-INF:BANDWIDTH=1400000,RESOLUTION=854x480,CODECS=\"avc1.4d401f,mp4a.40.2\",AUDIO=\"audio\"
480p/video.m3u8
#EXT-X-STREAM-INF:BANDWIDTH=5200000,RESOLUTION=1920x1080,CODECS=\"avc1.640028,mp4a.40.2\",AUDIO=\"audio\"
1080p/video.m3u8
";

/// A player that asks for these paths one after another, whatever comes of each. No address is
/// written whole in the markup.
fn hls_player(paths: &[&str]) -> String {
    let asks: String = paths.iter().map(|p| format!("await get('{p}');")).collect();
    format!(
        "<video width=\"600\" height=\"340\"></video><script>(async () => {{
         const get = (p) => fetch('{{{{BASE}}}}' + p).catch(() => {{}}); {asks} }})();</script>"
    )
}

fn hls_children(pages: &mut Vec<(&'static str, String)>, id: &str) {
    for f in ["480p/video", "audio/audio"] {
        let text = "#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-MAP:URI=\"init.mp4\"\n#EXTINF:4,\n0.m4s\n#EXT-X-ENDLIST\n";
        pages.push((Box::leak(format!("/{id}/{f}.m3u8").into_boxed_str()), text.into()));
    }
}

/// The article page with one frame of a player whose site serves `pages`; the player's base.
async fn framed(first: &str, mut pages: Vec<(&'static str, String)>) -> Option<(String, Seen, DiscoveredMedia)> {
    pages.push(("/player/1", format!("<!doctype html><html><body>{}</body></html>", hls_player(&[first, "/id/480p/video.m3u8", "/id/audio/audio.m3u8", "/id/480p/init.mp4", "/id/audio/init.mp4"]))));
    hls_children(&mut pages, "id");
    let (player, seen) = site("[::1]:0", pages).await?;
    let html = article(&format!("<iframe width=\"640\" height=\"360\" src=\"{player}/player/1\"></iframe>"));
    let (base, _) = site("127.0.0.1:0", vec![("/page", html)]).await?;
    let m = sniff(&format!("{base}/page"), 6).await;
    Some((player, seen, m))
}

#[tokio::test]
async fn a_players_master_takes_the_place_of_one_rendition_without_sound() {
    if !browser_installed() {
        return;
    }
    let _t = turn().await;
    let pages = vec![("/api/video", "302 /id/playlist.m3u8".to_string()), ("/id/playlist.m3u8", CASE_MASTER.into())];
    let Some((player, seen, m)) = framed("/api/video?slug=x", pages).await else { return };
    let (page, master) = (format!("{player}/player/1"), format!("{player}/id/playlist.m3u8"));
    assert_eq!(m.all_streams, [page.clone(), master.clone()], "the player's page is still asked first");
    assert_eq!(m.frame_of, [(master.clone(), page.clone())].into());
    assert!(m.meta[&master].frame && m.meta[&master].in_article == Some(true), "{:?}", m.meta);
    assert_eq!((m.players.frame_pages.clone(), m.players.picture_only.len()), (vec![page.clone()], 0));
    // Ours is the request with the player's whole page as referer.
    assert!(seen.lock().unwrap().contains(&("/api/video".to_string(), Some(page.clone()))));

    // The player's page opened by itself says the same.
    let alone = StreamSniffer::extract_frame(&page, "http://127.0.0.1:4444/a/story", 6).await.media.unwrap();
    assert_eq!((alone.all_streams.clone(), alone.players.picture_only.len()), (vec![master], 0));
}

/// The master cannot be read, and what is at a usual name beside it is another video's.
#[tokio::test]
async fn a_rendition_without_its_master_stays_and_is_said_to_have_no_sound() {
    if !browser_installed() {
        return;
    }
    let _t = turn().await;
    let other = CASE_MASTER.replace("480p/", "other/480p/").replace("audio/audio", "other/audio/audio");
    let Some((player, seen, m)) = framed("/api/video?slug=x", vec![("/id/playlist.m3u8", other)]).await else { return };
    let (page, rendition) = (format!("{player}/player/1"), format!("{player}/id/480p/video.m3u8"));
    assert!(seen.lock().unwrap().iter().any(|(p, _)| p == "/id/playlist.m3u8"), "the usual name was tried");
    assert_eq!(m.all_streams, [page.clone(), rendition.clone()], "no sound alone, no master of another video");
    assert_eq!(m.players.picture_only, std::slice::from_ref(&rendition));
    let alone = StreamSniffer::extract_frame(&page, "http://127.0.0.1:4444/a/story", 6).await.media.unwrap();
    assert_eq!((alone.all_streams, alone.players.picture_only), (vec![rendition.clone()], vec![rendition]));
}

/// Nothing the player asked for is the master, but the usual name beside the rendition is.
#[tokio::test]
async fn a_master_at_a_usual_name_is_taken_when_it_names_the_rendition() {
    if !browser_installed() {
        return;
    }
    let _t = turn().await;
    let Some((player, _, m)) = framed("/api/other", vec![("/id/playlist.m3u8", CASE_MASTER.into())]).await else { return };
    assert_eq!(m.all_streams, [format!("{player}/player/1"), format!("{player}/id/playlist.m3u8")]);
}

/// The page's own player: a master with no `.m3u8` in its address, one ordinary master, and two
/// videos, each with its own.
#[tokio::test]
async fn the_pages_own_masters_stand_for_their_renditions() {
    if !browser_installed() {
        return;
    }
    let _t = turn().await;
    let absolute = CASE_MASTER.replace("480p/", "/id/480p/").replace("1080p/", "/id/1080p/").replace("audio/audio", "/id/audio/audio");
    let mut pages = vec![
        ("/own", article(&hls_player(&["/api/video?slug=x", "/id/480p/video.m3u8", "/id/audio/audio.m3u8"]))),
        ("/api/video", absolute),
        ("/one", article(&hls_player(&["/one/master.m3u8"]))),
        ("/one/master.m3u8", CASE_MASTER.into()),
        ("/two", article(&hls_player(&["/b/master.m3u8", "/b/480p/video.m3u8", "/b/audio/audio.m3u8", "/a/master.m3u8", "/a/480p/video.m3u8", "/a/audio/audio.m3u8"]))),
        ("/a/master.m3u8", CASE_MASTER.into()),
        ("/b/master.m3u8", CASE_MASTER.into()),
    ];
    for id in ["id", "a", "b"] {
        hls_children(&mut pages, id);
    }
    let Some((base, seen)) = site("127.0.0.1:0", pages).await else { return };
    let found = |m: &DiscoveredMedia| -> Vec<String> { m.all_streams.iter().map(|u| u.replace(&base, "")).collect() };
    let m = sniff(&format!("{base}/own"), 6).await;
    assert_eq!(found(&m), ["/api/video?slug=x"]);
    assert!(m.players.picture_only.is_empty() && m.players.frame_pages.is_empty(), "{:?}", m.players);
    assert_eq!(m.players.streams, m.all_streams, "still the page's own manifest");
    let before = seen.lock().unwrap().len();
    let m = sniff(&format!("{base}/one"), 6).await;
    assert_eq!(found(&m), ["/one/master.m3u8"]);
    let asked: Vec<String> = seen.lock().unwrap()[before..].iter().map(|(p, _)| p.clone()).filter(|p| p.contains("m3u8")).collect();
    assert_eq!(asked, ["/one/master.m3u8"; 2], "the page's request and one look at it, no guesses");
    let m = sniff(&format!("{base}/two"), 6).await;
    assert_eq!(found(&m), ["/b/master.m3u8", "/a/master.m3u8"]);
}

/// Two player pages beside the page's own video: neither is a candidate, both are told of, in
/// the order of the document.
#[tokio::test]
async fn the_player_pages_of_the_article_are_told_of_even_when_dropped() {
    if !browser_installed() {
        return;
    }
    let _t = turn().await;
    let blank = || "<!doctype html><html><body><p>x</p></body></html>".to_string();
    let Some((player, _)) = site("[::1]:0", vec![("/player/2", blank()), ("/player/1", blank())]).await else { return };
    let frame = |n: u8| format!("<iframe width=\"640\" height=\"360\" src=\"{player}/player/{n}\"></iframe><p>{TEXT}</p>");
    let html = article(&format!("{}{}{}<video width=\"640\" height=\"360\" src=\"{{{{BASE}}}}/media/own.mp4\"></video>", frame(2), frame(1), frame(2)));
    let Some((base, _)) = site("127.0.0.1:0", vec![("/page", html)]).await else { return };
    let m = sniff(&format!("{base}/page"), 5).await;
    assert_eq!(m.all_streams, [format!("{base}/media/own.mp4")]);
    assert_eq!(m.players.frame_pages, [format!("{player}/player/2"), format!("{player}/player/1")]);
}
