//! WordPress's public interface as a second source of an article's videos
//! (P23.5).
//!
//! A WordPress site serves each post's text as JSON to anyone
//! (`/wp-json/wp/v2/posts?slug=…`), the embeds in it included. When the usual
//! way (the site's API, yt-dlp's page scan, the browser) ends without a video
//! of the story, the post is asked for there, once. One plain request that
//! says what it is: a site that refuses it (401, 403, 404, a page instead of
//! JSON) has answered, and nothing else is tried.
//!
//! Only the post whose own `link` is the job's page counts: never another
//! story's video. The embeds are read by the rules of the sniffer's DOM
//! script; a plain link in a sentence is not a video.

use std::collections::HashSet;
use std::future::Future;
use std::sync::LazyLock;
use std::time::Duration;

use anyhow::{bail, Context, Result};
use ego_tree::iter::Edge;
use regex::Regex;
use reqwest::Url;
use scraper::{ElementRef, Node};
use serde_json::Value;

use crate::{glomex, html_limits};

mod cards;

/// The whole of one request, redirects included.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(6);
const LOOKUP_TIMEOUT: Duration = Duration::from_secs(3);
/// The largest answer that is read.
const MAX_ANSWER_BYTES: usize = 2 << 20;
/// How long the reading of a text may take.
const READ_LIMIT: Duration = Duration::from_secs(3);
/// The most videos taken from one article.
const MAX_VIDEOS: usize = 20;
/// Not a browser's name: this request does not pretend to be one.
const USER_AGENT: &str = "Mozilla/5.0 (compatible; MediaIngest/1.0)";

/// A video the article's own text embeds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArticleVideo {
    pub url: String,
}

/// An article by its own text: its headline as the site gives it (HTML, may be empty), and its videos.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Article {
    pub title: String,
    pub videos: Vec<ArticleVideo>,
}

/// The longest headline that is kept, in characters.
const MAX_TITLE: usize = 1000;

/// The headline and the videos embedded in the text of the post at `page_url`, in page order.
/// `Ok(None)`: the site has no such post, or its text embeds no video. An
/// error says why the interface gave no answer (no address in it).
pub async fn article_videos(page_url: &str) -> Result<Option<Article>> {
    article_videos_with(page_url, |url| async move {
        let how = omni_core::net::PublicGet { timeout: REQUEST_TIMEOUT, lookup: LOOKUP_TIMEOUT, user_agent: USER_AGENT, headers: &[] };
        omni_core::net::get_public(&url, how).await
    })
    .await
}

/// [`article_videos`] with the request given (tests have no public address).
async fn article_videos_with<F, Fut>(page_url: &str, get: F) -> Result<Option<Article>>
where
    F: Fn(String) -> Fut,
    Fut: Future<Output = Option<reqwest::Response>>,
{
    for kind in ["posts", "pages"] {
        let Some(url) = endpoint(page_url, kind) else { return Ok(None) };
        let answer = tokio::time::timeout(REQUEST_TIMEOUT, ask(&url, &get)).await.context("no answer in time")??;
        let items = answer.as_array().context("the answer is not a list of posts")?;
        if items.is_empty() {
            continue;
        }
        let Some((title, html)) = own_text(items, page_url) else { return Ok(None) };
        let mut videos = Vec::new();
        let title = title.chars().take(MAX_TITLE).collect();
        let (html, page) = (html.to_string(), page_url.to_string());
        // Hostile markup costs a thread of its own, for a time.
        let read = tokio::task::spawn_blocking(move || embeds(&html, &page, READ_LIMIT));
        let read = tokio::time::timeout(READ_LIMIT, read).await.context("the text took too long to read")?;
        let read = read.context("the text could not be read")?.context("the text is too large or too tangled to read")?;
        for found in read {
            match found {
                Found::Video(url) => videos.push(ArticleVideo { url }),
                // Which clip an `auto` player plays is asked of glomex, as the sniffer does.
                Found::Glomex(embed) => {
                    if let Ok(glomex::Resolved::Embed(url)) = glomex::resolve(&embed, page_url).await {
                        videos.push(ArticleVideo { url });
                    }
                }
            }
        }
        return Ok((!videos.is_empty()).then_some(Article { title, videos }));
    }
    Ok(None)
}

/// `value` with its percent-encoding undone.
fn decoded(value: &str) -> String {
    let one = format!("v={}", value.replace('+', "%2B").replace('&', "%26"));
    let out = url::form_urlencoded::parse(one.as_bytes()).next().map(|(_, v)| v.into_owned());
    out.unwrap_or_default()
}

/// The request for the post (`posts`) or page (`pages`) named by the last
/// part of `page_url`'s path; `None` for a front page or a non-web address.
fn endpoint(page_url: &str, kind: &str) -> Option<String> {
    let page = Url::parse(page_url).ok().filter(|u| matches!(u.scheme(), "http" | "https"))?;
    let slug = decoded(page.path_segments()?.rfind(|s| !s.is_empty())?);
    let mut url = page.join(&format!("/wp-json/wp/v2/{kind}")).ok()?;
    url.query_pairs_mut().append_pair("slug", &slug).append_pair("_fields", "link,title,content");
    Some(url.to_string())
}

async fn ask<F, Fut>(url: &str, get: &F) -> Result<Value>
where
    F: Fn(String) -> Fut,
    Fut: Future<Output = Option<reqwest::Response>>,
{
    let mut resp = get(url.to_string()).await.context("no answer")?;
    if !resp.status().is_success() {
        bail!("refused (HTTP {})", resp.status().as_u16());
    }
    let site = omni_core::urlnorm::registrable_domain;
    if site(resp.url().as_str()).is_none() || site(resp.url().as_str()) != site(url) {
        bail!("the request ended on another site");
    }
    let mut body = Vec::new();
    while let Some(chunk) = resp.chunk().await.map_err(reqwest::Error::without_url).context("the answer was cut")? {
        if body.len() + chunk.len() > MAX_ANSWER_BYTES {
            bail!("the answer is too large");
        }
        body.extend_from_slice(&chunk);
    }
    serde_json::from_slice(&body).ok().context("the answer is not JSON")
}

/// What two addresses of one page have in common: host without `www.` and the
/// decoded path. The scheme, query, fragment and trailing slashes are left out.
fn page_key(url: &str) -> Option<String> {
    let mut u = Url::parse(url).ok()?;
    u.set_query(None);
    u.set_fragment(None);
    let key = omni_core::urlnorm::normalize(u.as_str());
    let rest = key.split_once("://")?.1;
    Some(decoded(rest.strip_prefix("www.").unwrap_or(rest)))
}

/// The headline and the text of the one post whose `link` is `page_url`; none, or more than
/// one: `None`.
fn own_text<'a>(items: &'a [Value], page_url: &str) -> Option<(&'a str, &'a str)> {
    let page = page_key(page_url)?;
    let mut own = items.iter().filter(|i| i.get("link").and_then(Value::as_str).and_then(page_key).as_ref() == Some(&page));
    let (first, second) = (own.next()?, own.next());
    if second.is_some() {
        return None;
    }
    let rendered = |part: &str| first.get(part)?.get("rendered")?.as_str();
    Some((rendered("title").unwrap_or_default(), rendered("content")?))
}

/// One embed of the text.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Found {
    Video(String),
    Glomex(glomex::GlomexEmbed),
}

/// The largest text that is parsed, and the most tags and open elements in it.
/// A page builder makes 6 to 8 tags of each block, 10 to 20 deep; a live blog
/// about 12 per entry: 30,000 tags are a post of 4,000 blocks or 2,500 entries.
const MAX_TEXT_BYTES: usize = 1 << 20;
const MAX_TAGS: usize = 30_000;
const MAX_DEPTH: usize = 100;
/// The most nodes read inside one embed.
const MAX_INSIDE: usize = 500;
/// The most embeds whose place is looked at.
const MAX_LOOKED_AT: usize = 200;

/// What is known of an element when the walk is inside it.
#[derive(Clone, Copy, Default)]
struct Above {
    /// In a box of other stories.
    outside: bool,
    in_link: bool,
    /// A script's or a style's text is not the article's.
    code: bool,
}

/// The embeds of a post's text, in page order, each video once. `None`: the
/// text is too large or too tangled to be read, within `limit`.
fn embeds(html: &str, page_url: &str, limit: Duration) -> Option<Vec<Found>> {
    let page = Url::parse(page_url).ok()?;
    if html.len() > MAX_TEXT_BYTES || !html_limits::is_plain_enough(html, MAX_TAGS, MAX_DEPTH) {
        return None;
    }
    let doc = html_limits::fragment(html, limit)?;
    let boxes = cards::Boxes::of(&doc, &page);
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    let mut looked_at = 0;
    let mut path = vec![Above::default()];
    for edge in doc.tree.root().traverse() {
        let node = match edge {
            Edge::Open(node) => node,
            Edge::Close(node) => {
                if node.value().is_element() {
                    path.pop();
                }
                continue;
            }
        };
        let above = *path.last()?;
        let found = match node.value() {
            Node::Element(_) => {
                let el = ElementRef::wrap(node)?;
                let name = el.value().name();
                let here = Above {
                    outside: above.outside || is_outside_box(el),
                    in_link: above.in_link || (name == "a" && el.attr("href").is_some()),
                    code: above.code || matches!(name, "script" | "style"),
                };
                path.push(here);
                // A `<video>` in a link leads to another page.
                let skip = here.outside || (above.in_link && name == "video");
                if skip { Vec::new() } else { of_element(el, &page).into_iter().collect() }
            }
            // `[embed]https://…[/embed]` a theme or a plugin left as text.
            Node::Text(t) if !above.outside && !above.code => shortcodes(t, &page),
            _ => continue,
        };
        if found.is_empty() {
            continue;
        }
        looked_at += 1;
        if looked_at > MAX_LOOKED_AT || out.len() >= MAX_VIDEOS {
            break;
        }
        if boxes.of_another_story(node) {
            continue;
        }
        for (key, found) in found {
            if out.len() < MAX_VIDEOS && seen.insert(key) {
                out.push(found);
            }
        }
    }
    Some(out)
}

/// Whether the element is a box of other stories inside the text (the DOM
/// script's outside tags and marker words).
fn is_outside_box(e: ElementRef<'_>) -> bool {
    static MARKER: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(^|[-_])(related|recommend\w*|sidebar|trending|taboola|outbrain|more[-_]videos?|most[-_]read)($|[-_])").unwrap()
    });
    static NOT_A_MARKER: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^(category|tag|no|has|with)[-_]").unwrap());
    matches!(e.value().name(), "aside" | "nav" | "footer")
        || matches!(e.attr("role"), Some("navigation" | "complementary"))
        || [e.attr("class"), e.attr("id")]
            .into_iter()
            .flatten()
            .flat_map(str::split_whitespace)
            .map(str::to_lowercase)
            .any(|t| !NOT_A_MARKER.is_match(&t) && MARKER.is_match(&t))
}

/// The address of an element, also a lazy one: the first that is a web address.
fn source(el: ElementRef<'_>, page: &Url) -> Option<Url> {
    ["src", "data-src", "data-lazy-src"]
        .into_iter()
        .filter_map(|a| el.attr(a).map(str::trim).filter(|v| !v.is_empty()))
        .find_map(|v| web(v, page))
}

fn web(value: &str, page: &Url) -> Option<Url> {
    page.join(value).ok().filter(|u| matches!(u.scheme(), "http" | "https"))
}

fn has_class(el: ElementRef<'_>, class: &str) -> bool {
    el.value().classes().any(|c| c == class)
}

fn links<'a>(el: ElementRef<'a>, page: &'a Url) -> impl Iterator<Item = Url> + 'a {
    el.descendants().take(MAX_INSIDE).filter_map(ElementRef::wrap).filter(|e| e.value().name() == "a").filter_map(|a| a.attr("href")).filter_map(|h| web(h, page))
}

type Keyed = (String, Found);

fn of_element(el: ElementRef<'_>, page: &Url) -> Option<Keyed> {
    match el.value().name() {
        "iframe" | "amp-iframe" => platform_video(&source(el, page)?, true),
        "blockquote" if has_class(el, "twitter-tweet") => links(el, page).filter_map(|u| platform_video(&u, false)).last(),
        "blockquote" if has_class(el, "tiktok-embed") => platform_video(&web(el.attr("cite")?, page)?, false),
        "blockquote" if has_class(el, "instagram-media") => match el.attr("data-instgrm-permalink") {
            Some(u) => platform_video(&web(u, page)?, false),
            None => links(el, page).find_map(|u| platform_video(&u, false)),
        },
        "video" => own_file(el, page),
        // The block editor's embed whose provider gave no player: its address alone.
        "figure" if has_class(el, "wp-block-embed") => bare_address(el, page),
        "p" => bare_address(el, page),
        _ => {
            if let Some(post) = el.attr("data-telegram-post") {
                return platform_video(&web(&format!("https://t.me/{}", post.trim()), page)?, false);
            }
            if has_class(el, "fb-video") {
                return platform_video(&web(el.attr("data-href")?, page)?, false);
            }
            if has_class(el, "rll-youtube-player") {
                let id = el.attr("data-id").filter(|i| is_youtube_id(i));
                return match id {
                    Some(id) => Some(youtube(id)),
                    None => platform_video(&source(el, page)?, true),
                };
            }
            if let Some(id) = el.attr("data-media-id").or(el.attr("data-jwplayer-id")) {
                let ok = id.len() == 8 && id.bytes().all(|b| b.is_ascii_alphanumeric());
                return ok.then(|| video(format!("jw:{id}"), format!("https://cdn.jwplayer.com/players/{id}.html")));
            }
            let playlist_id = el.attr("playlist-id").or(el.attr("data-playlist-id"))?;
            let integration_id = el.attr("integration-id").or(el.attr("data-integration-id")).map(str::to_string);
            glomex_player(&glomex::GlomexEmbed { integration_id, playlist_id: playlist_id.to_string() }.embed_url())
        }
    }
}

/// A `<video>`'s file: the first it lists (the others are the same video in
/// another form). Not a silent loop that starts by itself: it decorates the page.
fn own_file(el: ElementRef<'_>, page: &Url) -> Option<Keyed> {
    let has = |a: &str| el.attr(a).is_some();
    if has("autoplay") && has("loop") && !has("controls") {
        return None;
    }
    let sources = el.descendants().take(MAX_INSIDE).filter_map(ElementRef::wrap).filter(|e| e.value().name() == "source");
    let url = std::iter::once(el).chain(sources).find_map(|e| source(e, page))?;
    Some(video(url.to_string(), url.to_string()))
}

/// The element's whole text is one address of a platform's video.
fn bare_address(el: ElementRef<'_>, page: &Url) -> Option<Keyed> {
    let mut text = String::new();
    for node in el.descendants().take(MAX_INSIDE) {
        if let Node::Text(t) = node.value() {
            text.push_str(if text.is_empty() { t.trim_start() } else { t });
        }
        // Longer than any address: a paragraph.
        if text.len() > 2048 {
            return None;
        }
    }
    let text = text.trim();
    if !(text.starts_with("http://") || text.starts_with("https://")) || text.contains(char::is_whitespace) {
        return None;
    }
    platform_video(&web(text, page)?, false)
}

/// Every `[embed]…[/embed]`-like leftover of a text, in order.
fn shortcodes(text: &str, page: &Url) -> Vec<Keyed> {
    // Split at each `[`: a code's opening tag and address, then its `/embed]`.
    let parts: Vec<&str> = text.split('[').collect();
    let code = |pair: &[&str]| {
        let (tag, address) = pair[0].split_once(']').filter(|_| pair[1].starts_with('/'))?;
        let name = tag.split(|c: char| !c.is_alphanumeric() && c != '_').next()?.to_ascii_lowercase();
        let address = address.trim();
        let ok = matches!(name.as_str(), "embed" | "embedyt" | "youtube" | "vimeo" | "video")
            && (address.starts_with("http://") || address.starts_with("https://"))
            && !address.contains(char::is_whitespace);
        ok.then(|| platform_video(&web(address, page)?, false)).flatten()
    };
    parts.windows(2).filter_map(code).collect()
}

fn video(key: String, url: String) -> Keyed {
    (key, Found::Video(url))
}

/// Eleven characters, and not one of the two embed names that are no video.
fn is_youtube_id(id: &str) -> bool {
    id.len() == 11 && !matches!(id, "videoseries" | "live_stream") && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

fn youtube(id: &str) -> Keyed {
    video(format!("yt:{id}"), format!("https://www.youtube.com/watch?v={id}"))
}

fn glomex_player(url: &str) -> Option<Keyed> {
    // A contextual list plays whatever glomex matches to the page: not the article's.
    let embed = glomex::parse_embed(url).filter(|e| !e.is_contextual_list())?;
    Some((format!("glomex:{}", embed.playlist_id), Found::Glomex(embed)))
}

/// The video a platform's address names, by the DOM script's rules, and the
/// key two addresses of it share. `player`: the address is an iframe's.
fn platform_video(u: &Url, player: bool) -> Option<Keyed> {
    let host = u.host_str()?.to_ascii_lowercase();
    let on = |d: &str| host == d || host.ends_with(&format!(".{d}"));
    let parts: Vec<&str> = u.path_segments()?.filter(|s| !s.is_empty()).collect();
    let query = |k: &str| u.query_pairs().find(|(n, _)| n == k).map(|(_, v)| v.into_owned());
    let word = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_alphanumeric());
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());

    if on("youtube.com") || on("youtube-nocookie.com") || on("youtu.be") {
        let id = match parts.as_slice() {
            [id, ..] if on("youtu.be") => id.to_string(),
            ["embed" | "shorts" | "live" | "v", id, ..] => id.to_string(),
            ["watch", ..] => query("v")?,
            _ => return None,
        };
        return is_youtube_id(&id).then(|| youtube(&id));
    }
    if on("vimeo.com") {
        // The address stays as it is: an unlisted video needs its hash.
        let id = match parts.as_slice() {
            ["video", id, ..] => id,
            [id, ..] if !player => id,
            _ => return None,
        };
        return digits(id).then(|| video(format!("vimeo:{id}"), u.to_string()));
    }
    if on("dailymotion.com") || on("dai.ly") {
        let id = match parts.as_slice() {
            ["embed", "video", id, ..] | ["video", id, ..] => id.to_string(),
            [p, ..] if *p == "player" || p.starts_with("player.") => query("video")?,
            [id] if on("dai.ly") => id.to_string(),
            _ => return None,
        };
        return word(&id).then(|| video(format!("dm:{id}"), format!("https://www.dailymotion.com/video/{id}")));
    }
    if on("facebook.com") && parts.first() == Some(&"plugins") {
        let inner = Url::parse(&query("href").filter(|_| parts.get(1).is_some_and(|p| p.starts_with("video")))?).ok()?;
        return (inner.path_segments()?.next() != Some("plugins")).then(|| platform_video(&inner, false)).flatten();
    }
    if on("facebook.com") || on("fb.watch") {
        let is_video = on("fb.watch") && !parts.is_empty()
            || parts.contains(&"videos")
            || matches!(parts.first(), Some(&("watch" | "reel" | "video.php")));
        return is_video.then(|| video(omni_core::urlnorm::normalize(u.as_str()), u.to_string()));
    }
    if on("tiktok.com") {
        return match parts.as_slice() {
            [at, "video", id, ..] if at.starts_with('@') && digits(id) => {
                Some(video(format!("tiktok:{id}"), format!("https://www.tiktok.com/{at}/video/{id}")))
            }
            ["embed", "v2", id, ..] | ["embed", id, ..] | ["player", "v1", id, ..] if digits(id) => {
                Some(video(format!("tiktok:{id}"), format!("https://www.tiktok.com/@/video/{id}")))
            }
            _ => None,
        };
    }
    if on("twitter.com") || on("x.com") {
        let (user, id) = match parts.as_slice() {
            [user, "status", id, ..] => (user.to_string(), id.to_string()),
            ["embed", ..] => ("i".to_string(), query("id")?),
            _ => return None,
        };
        return digits(&id).then(|| video(format!("x:{id}"), format!("https://x.com/{user}/status/{id}")));
    }
    if on("instagram.com") {
        let at = parts.iter().position(|p| matches!(*p, "p" | "reel" | "reels" | "tv")).filter(|i| *i <= 1)?;
        let (kind, code) = (if parts[at] == "reels" { "reel" } else { parts[at] }, parts.get(at + 1)?);
        let ok = code.len() >= 5 && code.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_');
        return ok.then(|| video(format!("ig:{code}"), format!("https://www.instagram.com/{kind}/{code}/")));
    }
    if on("streamable.com") {
        let id = match parts.as_slice() {
            ["e" | "o" | "s", id, ..] => id,
            [id] if !player => id,
            _ => return None,
        };
        return word(id).then(|| video(format!("streamable:{id}"), format!("https://streamable.com/{id}")));
    }
    if on("t.me") || on("telegram.me") {
        static CHANNEL: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[A-Za-z][A-Za-z0-9_]{3,31}$").unwrap());
        return match parts.as_slice() {
            [chan, id] if CHANNEL.is_match(chan) && !chan.eq_ignore_ascii_case("share") && digits(id) && id.len() <= 12 => {
                Some(video(format!("tg:{}/{id}", chan.to_lowercase()), format!("https://t.me/{chan}/{id}")))
            }
            _ => None,
        };
    }
    if player && (on("jwplayer.com") || on("jwplatform.com")) {
        return Some(video(format!("jw:{}", u.path()), u.to_string()));
    }
    if player && on("glomex.com") {
        return glomex_player(u.as_str());
    }
    None
}

#[cfg(test)]
#[path = "wordpress_tests.rs"]
mod tests;
