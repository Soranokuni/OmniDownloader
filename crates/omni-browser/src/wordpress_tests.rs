//! P23.5: the reader of WordPress's public interface, on invented posts and a
//! site on the loopback under invented names. No network.

use super::*;
use std::sync::{Arc, Mutex};

use axum::extract::RawQuery;
use axum::http::{header, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use axum::Router;
use serde_json::json;

const PAGE: &str = "https://www.seed.example/afieromata/mia-giorti/";

fn urls(html: &str) -> Vec<String> {
    embeds(html, PAGE, READ_LIMIT)
        .expect("a text that can be read")
        .into_iter()
        .map(|f| match f {
            Found::Video(u) => u,
            Found::Glomex(e) => e.embed_url(),
        })
        .collect()
}

fn yt(id: &str) -> String {
    format!("https://www.youtube.com/watch?v={id}")
}

fn post(link: &str, html: &str) -> Value {
    json!({ "link": link, "title": { "rendered": "Εφευρεμένη γιορτή" }, "content": { "rendered": html, "protected": false } })
}

/// The reported page's shape: a protocol-relative player in a plain box.
#[test]
fn the_reported_shape_gives_its_youtube_video() {
    let html = r#"<p>Κείμενο.</p><div class="item_iframe"><iframe width="640" height="360" src="//www.youtube.com/embed/aRtIcLeVid1?rel=0"></iframe></div>"#;
    assert_eq!(urls(html), [yt("aRtIcLeVid1")]);
}

#[test]
fn every_kind_of_embed_is_read_in_page_order_and_each_video_once() {
    let html = r#"
      <iframe src='https://www.youtube-nocookie.com/embed/aRtIcLeVid1?rel=0&amp;start=3'></iframe>
      <figure class="wp-block-embed is-type-video"><div class="wp-block-embed__wrapper"> https://youtu.be/aRtIcLeVid2 </div></figure>
      <iframe title="x" src="about:blank" data-src="https://www.youtube.com/embed/aRtIcLeVid1"></iframe>
      <iframe data-lazy-src="https://player.vimeo.com/video/123456?h=abc&amp;dnt=1"></iframe>
      <p>https://www.youtube.com/watch?app=desktop&#038;v=aRtIcLeVid3</p>
      <iframe src="https://geo.dailymotion.com/player/x1.html?video=x8abcd1"></iframe>
      <iframe src="https://www.facebook.com/plugins/video.php?height=314&amp;href=https%3A%2F%2Fwww.facebook.com%2Fseedpage%2Fvideos%2F4242424242%2F"></iframe>
      <blockquote class="tiktok-embed" cite="https://www.tiktok.com/@seed.page/video/7100000000000000001"><a href="https://www.tiktok.com/@seed.page">@seed</a></blockquote>
      <blockquote class="twitter-tweet"><p>Λόγια <a href="https://t.co/abc">t.co</a></p><a href="https://twitter.com/seedpage/status/1900000000000000077?ref_src=x">1/1</a></blockquote>
      <blockquote class="instagram-media" data-instgrm-permalink="https://www.instagram.com/reel/SeEdCode01/?utm_source=ig"></blockquote>
      <iframe src="https://streamable.com/e/abc123"></iframe>
      <script async src="https://telegram.org/js/telegram-widget.js" data-telegram-post="seedchannel/42"></script>
      <iframe src="https://cdn.jwplayer.com/players/AbCd1234-xYz.html"></iframe>
      <glomex-integration integration-id="i-fixture1" playlist-id="v-fixtureclip01"></glomex-integration>
      <video controls><source src="/wp-content/uploads/clip.mp4"><source src="/wp-content/uploads/clip.webm"></video>
      [embed]https://www.youtube.com/shorts/aRtIcLeVid4[/embed]"#;
    assert_eq!(
        urls(html),
        [
            &yt("aRtIcLeVid1"),
            &yt("aRtIcLeVid2"),
            "https://player.vimeo.com/video/123456?h=abc&dnt=1",
            &yt("aRtIcLeVid3"),
            "https://www.dailymotion.com/video/x8abcd1",
            "https://www.facebook.com/seedpage/videos/4242424242/",
            "https://www.tiktok.com/@seed.page/video/7100000000000000001",
            "https://x.com/seedpage/status/1900000000000000077",
            "https://www.instagram.com/reel/SeEdCode01/",
            "https://streamable.com/abc123",
            "https://t.me/seedchannel/42",
            "https://cdn.jwplayer.com/players/AbCd1234-xYz.html",
            "https://player.glomex.com/integration/1/iframe-player.html?integrationId=i-fixture1&playlistId=v-fixtureclip01",
            "https://www.seed.example/wp-content/uploads/clip.mp4",
            &yt("aRtIcLeVid4"),
        ]
    );
}

/// The owner's rule: nothing the article only mentions, and nothing of another story.
#[test]
fn what_is_not_the_articles_embed_is_not_taken() {
    for html in [
        r#"<p>Δείτε το <a href="https://www.youtube.com/watch?v=aRtIcLeVid1">βίντεο</a> εδώ.</p>"#,
        "<p>Το βίντεο https://youtu.be/aRtIcLeVid1 είναι παλιό.</p>",
        r#"<p>https://www.youtube.com/@seedchannel</p>"#,
        // Longer than an id, a playlist, a channel's live stream, another host.
        r#"<iframe src="https://www.youtube.com/embed/aRtIcLeVid1x"></iframe>"#,
        r#"<iframe src="https://www.youtube.com/embed/videoseries?list=PL1"></iframe>"#,
        r#"<iframe src="https://www.youtube.com/embed/live_stream?channel=UC1"></iframe>"#,
        r#"<iframe src="https://notyoutube.com/embed/aRtIcLeVid1"></iframe>"#,
        r#"<iframe src="https://maps.example/?u=https://www.youtube.com/embed/aRtIcLeVid1"></iframe>"#,
        r#"<div class="related-posts"><iframe src="https://www.youtube.com/embed/aRtIcLeVid1"></iframe></div>"#,
        r#"<aside><p>https://youtu.be/aRtIcLeVid1</p></aside>"#,
        r#"<video autoplay loop muted src="/wp-content/uploads/loop.mp4"></video>"#,
        r#"<a href="/alli-istoria/"><video src="/wp-content/uploads/teaser.mp4"></video></a>"#,
        r#"<audio><source src="/wp-content/uploads/a.mp3"></audio>"#,
        r#"<glomex-integration integration-id="i-1" playlist-id="cl-context1"></glomex-integration>"#,
        r#"<script>var x = "[embed]https://youtu.be/aRtIcLeVid1[/embed]";</script>"#,
        "",
    ] {
        assert_eq!(urls(html), [] as [String; 0], "{html}");
    }
}

#[test]
fn at_most_twenty_videos_are_taken() {
    let html: String = (0..30).map(|i| format!("<p>https://youtu.be/aRtIcLeV{i:03}</p>")).collect();
    let got = urls(&html);
    assert_eq!((got.len(), got[0].as_str(), got[19].as_str()), (20, yt("aRtIcLeV000").as_str(), yt("aRtIcLeV019").as_str()));
}

/// KEY: only the post whose own link is the job's page, and only one.
#[test]
fn another_posts_text_is_refused_and_so_are_two_matches() {
    let own = post("http://seed.example/afieromata/mia-giorti", "own");
    let other = post("https://www.seed.example/nea/mia-giorti/", "other");
    let asked = "https://www.seed.example/afieromata/mia-giorti/////?utm_source=mail#top";
    assert_eq!(own_text(&[other.clone(), own.clone()], asked), Some(("Εφευρεμένη γιορτή", "own")));
    assert_eq!(own_text(std::slice::from_ref(&other), asked), None, "the same slug in another section is another story");
    assert_eq!(own_text(&[post("https://other.example/afieromata/mia-giorti/", "x")], asked), None);
    assert_eq!(own_text(&[own.clone(), own], asked), None, "two posts: which is the page is not known");
    assert_eq!(own_text(&[json!({ "content": { "rendered": "x" } })], asked), None, "no link");
}

/// The slug is the last part of the path, encoded once whichever way the link had it.
#[test]
fn the_slug_is_encoded_once() {
    let want = "https://www.seed.example/wp-json/wp/v2/posts?slug=%CE%B3%CE%B9%CE%BF%CF%81%CF%84%CE%AE&_fields=link%2Ctitle%2Ccontent";
    for link in [
        "https://www.seed.example/nea/γιορτή/",
        "https://www.seed.example/nea/%CE%B3%CE%B9%CE%BF%CF%81%CF%84%CE%AE/////?a=1",
        "https://www.seed.example/nea/%ce%b3%ce%b9%ce%bf%cf%81%cf%84%ce%ae#x",
    ] {
        assert_eq!(endpoint(link, "posts").as_deref(), Some(want), "{link}");
        assert_eq!(page_key(link).as_deref(), Some("seed.example/nea/γιορτή"), "{link}");
    }
    assert_eq!(endpoint("https://www.seed.example/a/x+y&z=1", "pages").unwrap(), "https://www.seed.example/wp-json/wp/v2/pages?slug=x%2By%26z%3D1&_fields=link%2Ctitle%2Ccontent");
    for none in ["https://www.seed.example/", "https://www.seed.example/?p=12", "attachment://1/a.mp4", "x"] {
        assert_eq!(endpoint(none, "posts"), None, "{none}");
    }
}

/// A site on the loopback; each request's path and query is kept.
struct Site {
    port: u16,
    seen: Arc<Mutex<Vec<String>>>,
}

type Answer = (StatusCode, &'static str, String);
type Answers = Box<dyn Fn(&str, u16) -> Answer + Send + Sync>;

async fn site(answer: impl Fn(&str, u16) -> Answer + Clone + Send + Sync + 'static) -> Site {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let seen: Arc<Mutex<Vec<String>>> = Arc::default();
    let s = seen.clone();
    let app = Router::new().fallback(move |uri: Uri, RawQuery(q): RawQuery| {
        s.lock().unwrap().push(format!("{}?{}", uri.path(), q.unwrap_or_default()));
        let (status, kind, body) = answer(uri.path(), port);
        async move {
            if status.is_redirection() {
                return (status, [(header::LOCATION, body)]).into_response();
            }
            let r: Response = (status, [(header::CONTENT_TYPE, kind)], body).into_response();
            r
        }
    });
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    Site { port, seen }
}

impl Site {
    fn page(&self) -> String {
        format!("http://www.seed.example:{}/nea/mia-giorti/", self.port)
    }

    /// The real requests, with the invented names sent to the loopback.
    async fn ask(&self) -> Result<Option<Article>> {
        let to = std::net::SocketAddr::from(([127, 0, 0, 1], self.port));
        let client = reqwest::Client::builder().no_proxy().resolve("www.seed.example", to).resolve("www.other.example", to).build().unwrap();
        article_videos_with(&self.page(), |u| {
            let r = client.get(u).send();
            async move { r.await.ok() }
        })
        .await
    }

    fn asked(&self) -> usize {
        self.seen.lock().unwrap().len()
    }
}

const JSON: &str = "application/json; charset=UTF-8";
const TWO: &str = "<iframe src=\"//www.youtube.com/embed/aRtIcLeVid1\"></iframe><p>https://youtu.be/aRtIcLeVid2</p>";

fn own_post(port: u16) -> String {
    json!([post(&format!("https://seed.example:{port}/nea/mia-giorti/"), TWO)]).to_string()
}

#[tokio::test]
async fn a_post_is_read_and_a_page_is_asked_only_when_there_is_no_post() {
    let videos = vec![ArticleVideo { url: yt("aRtIcLeVid1") }, ArticleVideo { url: yt("aRtIcLeVid2") }];
    let two = Some(Article { title: "Εφευρεμένη γιορτή".into(), videos });
    let s = site(|_, port| (StatusCode::OK, JSON, own_post(port))).await;
    assert_eq!(s.ask().await.unwrap(), two);
    assert_eq!(*s.seen.lock().unwrap(), ["/wp-json/wp/v2/posts?slug=mia-giorti&_fields=link%2Ctitle%2Ccontent"]);

    let s = site(|p, port| (StatusCode::OK, JSON, if p.ends_with("/pages") { own_post(port) } else { "[]".into() })).await;
    assert_eq!(s.ask().await.unwrap(), two);
    assert_eq!(s.asked(), 2);

    let s = site(|_, _| (StatusCode::OK, JSON, "[]".into())).await;
    assert_eq!(s.ask().await.unwrap(), None);
    assert_eq!(s.asked(), 2);

    let s = site(|_, _| (StatusCode::OK, JSON, json!([post("https://seed.example/nea/alli-giorti/", TWO)]).to_string())).await;
    assert_eq!(s.ask().await.unwrap(), None, "another story's video");
    assert_eq!(s.asked(), 1);
}

/// A refusal is the answer: one request, no video, whatever comes with it.
#[tokio::test]
async fn a_refusal_ends_it() {
    let html = "<!doctype html><title>Browser verification</title>";
    let cases: Vec<(&str, Answers, &str)> = vec![
        ("401", Box::new(|_, port| (StatusCode::UNAUTHORIZED, JSON, own_post(port))), "HTTP 401"),
        ("403", Box::new(|_, port| (StatusCode::FORBIDDEN, JSON, own_post(port))), "HTTP 403"),
        ("404", Box::new(|_, _| (StatusCode::NOT_FOUND, JSON, "{}".into())), "HTTP 404"),
        ("html", Box::new(move |_, _| (StatusCode::OK, "text/html", html.into())), "not JSON"),
        ("object", Box::new(|_, _| (StatusCode::OK, JSON, "{\"code\":\"rest_disabled\"}".into())), "not a list"),
        (
            "oversized",
            Box::new(|_, port| (StatusCode::OK, JSON, format!("{}{}", own_post(port), " ".repeat(MAX_ANSWER_BYTES)))),
            "too large",
        ),
    ];
    for (name, answer, why) in cases {
        let answer = Arc::new(answer);
        let s = site(move |p, port| answer(p, port)).await;
        let e = format!("{:#}", s.ask().await.unwrap_err());
        assert!(e.contains(why), "{name}: {e}");
        assert!(!e.contains("mia-giorti"), "{name}: the address is in the text: {e}");
        assert_eq!(s.asked(), 1, "{name}");
    }
}

#[tokio::test]
async fn an_answer_from_another_site_is_refused_and_one_from_the_same_site_is_not() {
    let to = |host: &'static str| {
        move |p: &str, port: u16| match p.strip_prefix("/moved") {
            None => (StatusCode::FOUND, JSON, format!("http://{host}:{port}/moved{p}")),
            Some(_) => (StatusCode::OK, JSON, own_post(port)),
        }
    };
    let s = site(to("www.other.example")).await;
    let e = format!("{:#}", s.ask().await.unwrap_err());
    assert!(e.contains("another site"), "{e}");
    assert_eq!(s.asked(), 2, "the redirect was followed");
    let s = site(to("www.seed.example")).await;
    assert_eq!(s.ask().await.unwrap().map(|a| a.videos.len()), Some(2));
}

/// The real request goes through the strict address rule: an internal address is never connected to.
#[tokio::test]
async fn an_internal_address_is_never_asked() {
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    l.set_nonblocking(true).unwrap();
    let port = l.local_addr().unwrap().port();
    for host in ["127.0.0.1", "localhost"] {
        assert!(article_videos(&format!("http://{host}:{port}/nea/mia-giorti/")).await.is_err());
    }
    assert_eq!(l.accept().unwrap_err().kind(), std::io::ErrorKind::WouldBlock, "nothing connected");
}

/// KEY (P21.5): a card of another article in the text is that article's video; the story's own
/// embed beside it is taken. No browser saw this page.
#[test]
fn a_card_of_another_article_in_the_text_is_not_the_storys_video() {
    let own = r#"<iframe src="https://www.youtube.com/embed/aRtIcLeVid1"></iframe>"#;
    let x = r#"<iframe src="https://www.youtube.com/embed/oThErStOrY1"></iframe>"#;
    for card in [
        format!(r#"<div class="read-also"><a href="/alli-istoria/"><img></a>{x}</div>"#),
        format!(r#"<div class="read-also"><h4><a href="https://seed.example/nea/mia-alli-megali-istoria/">Άλλη</a></h4><div>{x}</div></div>"#),
        format!(r#"<ul><li><a href="/2026/12/istoria">Άλλη</a>{x}</li></ul>"#),
        format!(r#"<article><a href="/nea/alli-istoria">Άλλη</a>{x}</article>"#),
        r#"<div><a href="/alli-istoria/"><img></a><p>https://youtu.be/oThErStOrY1</p></div>"#.to_string(),
        r#"<div><a href="/alli-istoria/"><img></a>[embed]https://youtu.be/oThErStOrY1[/embed]</div>"#.to_string(),
    ] {
        assert_eq!(urls(&card), [] as [String; 0], "{card}");
        assert_eq!(urls(&format!("<p>Κείμενο.</p>{card}{own}")), [yt("aRtIcLeVid1")], "{card}");
        // A card known only by its heading is not told from a short wrapper around both: neither is taken.
        let both: &[String] = if card.contains("<h4>") { &[] } else { &[yt("aRtIcLeVid1")] };
        assert_eq!(urls(&format!("<div>{own}{card}</div>")), both, "one wrapper around both: {card}");
    }
}

/// What the card rule does not count: the story's own box.
#[test]
fn a_box_that_is_no_card_keeps_its_video() {
    let own = r#"<iframe src="https://www.youtube.com/embed/aRtIcLeVid1"></iframe>"#;
    let long = "Εφευρεμένο κείμενο. ".repeat(30);
    for html in [
        // A link to this very article, to a picture's file, to an archive, to another site.
        format!(r#"<div><a href="{PAGE}?utm_source=x#top"><img></a>{own}</div>"#),
        format!(r#"<div><a href="/wp-content/uploads/2026/12/mia-fotografia-tis-giortis.jpg"><img></a>{own}</div>"#),
        format!(r#"<div><a href="/tag/kali-giorti/"><img></a>{own}</div>"#),
        format!(r#"<figure><img>{own}<figcaption>Πηγή: <a href="https://other.example/mia-alli-megali-istoria/">Άλλος</a></figcaption></figure>"#),
        // A link in the story's own text: no picture, no heading; or a long text.
        format!(r#"<p>Δείτε και <a href="/alli-istoria/">την άλλη ιστορία</a>.</p>{own}"#),
        format!(r#"<div><p>Δείτε <a href="/alli-istoria/">την άλλη</a>.</p>{own}</div>"#),
        format!(r#"<div><h2>Τίτλος</h2><p>{long}<a href="/alli-istoria/">άλλη</a></p>{own}</div>"#),
        // The player beside a strip of cards, each with its own picture.
        format!(r#"<div>{own}<div><a href="/alli-istoria/"><img></a></div><ul><li><a href="/triti-istoria/">Τρίτη</a></li></ul></div>"#),
        // The text's own body container ends the walk.
        format!(r#"<div><a href="/alli-istoria/"><img></a><div class="entry-content"><p>Κείμενο</p>{own}</div></div>"#),
    ] {
        assert_eq!(urls(&html), [yt("aRtIcLeVid1")], "{html}");
    }
}

#[test]
fn every_shortcode_of_a_paragraph_is_read_in_order() {
    let html = "<p>Λόγια [embed]https://youtu.be/aRtIcLeVid2[/embed] και [youtube w=1] https://youtu.be/aRtIcLeVid1 [/youtube] [gallery]https://youtu.be/nOtAcOdE001[/gallery] [embed]https://youtu.be/nOtClOsEd01</p>";
    assert_eq!(urls(html), [yt("aRtIcLeVid2"), yt("aRtIcLeVid1")]);
}

/// KEY: texts made to cost the parser minutes and gigabytes are refused at once.
#[test]
fn hostile_texts_are_refused_quickly() {
    let own = r#"<iframe src="https://www.youtube.com/embed/aRtIcLeVid1"></iframe>"#;
    let open_bs = |after: &str| (0..20_000).map(|n| format!("<b a={n}>{after}")).collect::<String>();
    let paragraphs = "<p>x".repeat(20_000);
    let hostile = [
        ("nested boxes", "<div>".repeat(400_000)),
        ("open formatting", format!("{own}<p>{}{paragraphs}", open_bs(""))),
        // The same, with end tags that close nothing: only the bound on the nodes made sees it.
        ("formatting that looks closed", format!("{own}<p>{}{}", (0..9_000).map(|n| format!("<b a={n}></i>")).collect::<String>(), "<p>x".repeat(20_000))),
        ("too large", " ".repeat(MAX_TEXT_BYTES + 1)),
    ];
    for (name, html) in hostile {
        let began = std::time::Instant::now();
        assert_eq!(embeds(&html, PAGE, Duration::from_secs(60)), None, "{name}");
        assert!(began.elapsed() < Duration::from_secs(20), "{name}: {:?}", began.elapsed());
    }
    let began = std::time::Instant::now();
    for never_closed in ["[embed ".repeat(140_000), "[embed]https://youtu.be/".repeat(40_000), "<a ".repeat(29_000)] {
        assert_eq!(embeds(&never_closed, PAGE, Duration::from_secs(60)).unwrap_or_default(), []);
    }
    assert!(began.elapsed() < Duration::from_secs(20), "{:?}", began.elapsed());
    assert_eq!(embeds(&"<p>x</p>".repeat(20_000), PAGE, Duration::ZERO), None, "the time is looked at");
}

/// Real long posts pass: a page builder's 1,500 blocks, and a live blog of 2,000 entries.
#[test]
fn a_long_real_post_is_read() {
    let own = r#"<iframe src="https://www.youtube.com/embed/aRtIcLeVid1"></iframe>"#;
    let block = |inside: &str| {
        format!(r#"<section class="elementor-section"><div class="elementor-container"><div class="elementor-column"><div class="elementor-widget-wrap"><div class="elementor-element"><div class="elementor-widget-container">{inside}</div></div></div></div></div></section>"#)
    };
    let builder = format!("<div class=\"elementor\">{}{}</div>", block("<p>Κείμενο<br/>κι άλλο").repeat(1500), block(own));
    let entry = r#"<div class="entry"><time>10:00</time><h3>Νέο</h3><p><strong>Λόγια</strong> και <a href="/x">άλλα</a><br>τέλος.<p>Άλλη παράγραφος<ul><li>α<li>β</ul><svg><path d="M0"/></svg></div>"#;
    for html in [builder, format!("{}{own}", entry.repeat(2000))] {
        assert!(html.len() < MAX_TEXT_BYTES, "{}", html.len());
        assert_eq!(urls(&html), [yt("aRtIcLeVid1")]);
    }
}
