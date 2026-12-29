//! The videos of a Facebook post that holds an album (P25.3).
//!
//! yt-dlp does not read an album in a group: a public post with photos and
//! videos ends in «No video formats found», although the page names every
//! video and `/watch?v={id}` downloads each of them. So the page is asked for
//! once, as a browser asks for it, without a login, and its album is read
//! from the JSON in it.
//!
//! Only the post itself counts: never a video of a comment, nor of another
//! post on the same page. When it is not certain which post was read, the
//! answer is [`PostRead::Unknown`] and the job goes the usual way.

use std::collections::HashSet;
use std::future::Future;
use std::time::Duration;

use reqwest::Url;
use serde_json::Value;

/// One page: its redirects, and its body.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(25);
const LOOKUP_TIMEOUT: Duration = Duration::from_secs(3);
/// The largest page that is read (a post is about 3 MB).
const MAX_PAGE_BYTES: usize = 12 << 20;

/// What a browser says when a person opens an address. Without the
/// `Sec-Fetch` ones Facebook answers 400.
const HEADERS: &[(&str, &str)] = &[
    ("Accept", "text/html,application/xhtml+xml"),
    ("Accept-Language", "en-US,en;q=0.9"),
    ("Sec-Fetch-Mode", "navigate"),
    ("Sec-Fetch-Site", "none"),
    ("Sec-Fetch-Dest", "document"),
];

/// A link to one post, which may hold several videos.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Post {
    /// The post's number, when the link says it (a `pfbid…` or a share code does not).
    pub id: Option<String>,
    /// The address that is asked for, on `www.facebook.com`, without tracking.
    pub url: String,
}

/// What the page of a post says of its media.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PostRead {
    /// The post holds an album.
    Album {
        /// The watch address of each video, in album order; empty when it has photos only.
        videos: Vec<String>,
        /// How many photos and videos the album has.
        items: u32,
        /// How many of them could not be looked at.
        unseen: u32,
    },
    /// The post was read and holds no album: one video, a link, a text.
    Other,
    /// The post was not read, or it is not certain that it was this one.
    Unknown,
}

fn is_id(s: &str) -> bool {
    (1..=32).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_digit())
}

fn is_pfbid(s: &str) -> bool {
    s.strip_prefix("pfbid").is_some_and(|rest| !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_alphanumeric()))
}

/// First path words that are not a page's name.
const NOT_A_PAGE: &[&str] = &["groups", "watch", "reel", "share", "photo", "photos", "events", "marketplace", "stories", "hashtag"];

/// `url` as a link to a post; `None` for anything else, the links to one
/// video included (yt-dlp reads those).
pub fn post(url: &str) -> Option<Post> {
    let u = Url::parse(url.trim()).ok()?;
    let plain = matches!(u.scheme(), "http" | "https") && u.port().is_none() && u.username().is_empty() && u.password().is_none();
    let host = u.host_str()?.to_ascii_lowercase();
    if !plain || !matches!(host.as_str(), "facebook.com" | "www.facebook.com" | "m.facebook.com" | "web.facebook.com") {
        return None;
    }
    let known = |id: &str| is_id(id).then(|| id.to_string());
    let param = |name: &str| u.query_pairs().find(|(k, _)| k == name).map(|(_, v)| v.into_owned());
    let segments: Vec<&str> = u.path_segments()?.filter(|s| !s.is_empty()).collect();
    let id = match segments.as_slice() {
        [script @ ("permalink.php" | "story.php")] => {
            let (story, page) = (param("story_fbid")?, param("id")?);
            if !(is_id(&story) || is_pfbid(&story)) || !is_id(&page) {
                return None;
            }
            let url = format!("https://www.facebook.com/{script}?story_fbid={story}&id={page}");
            return Some(Post { id: known(&story), url });
        }
        // A notification's link to one post of a group; with several numbers it is not one post.
        ["groups", group] => {
            let id = param("multi_permalinks").filter(|n| is_id(n))?;
            return Some(Post { url: format!("https://www.facebook.com/groups/{group}/permalink/{id}/"), id: Some(id) });
        }
        ["groups", _, "permalink" | "posts", n] if is_id(n) || is_pfbid(n) => known(n),
        ["share", "p", _] => None,
        [page, "posts", n] if !NOT_A_PAGE.contains(page) && (is_id(n) || is_pfbid(n)) => known(n),
        [page, "posts", _, n] if !NOT_A_PAGE.contains(page) && (is_id(n) || is_pfbid(n)) => known(n),
        _ => return None,
    };
    Some(Post { id, url: format!("https://www.facebook.com/{}/", segments.join("/")) })
}

/// The address of video `id`, as [`omni_core::urlnorm::normalize`] writes it.
fn watch(id: &str) -> String {
    format!("https://www.facebook.com/watch?v={id}")
}

/// The page that lists the whole album of post `id`.
fn media_set(id: &str) -> String {
    format!("https://www.facebook.com/media/set/?set=pcb.{id}&type=3")
}

/// What the post at `url` holds, from its public page. Never an error: what
/// could not be read is [`PostRead::Unknown`].
pub async fn read_post(url: &str) -> PostRead {
    read_post_with(url, |url| async move { omni_core::net::get_public(&url, how()).await }).await
}

fn how() -> omni_core::net::PublicGet<'static> {
    let user_agent = crate::browser::current_user_agent();
    omni_core::net::PublicGet { timeout: REQUEST_TIMEOUT, lookup: LOOKUP_TIMEOUT, user_agent, headers: HEADERS }
}

/// [`read_post`] with the request given (tests have no network).
async fn read_post_with<F, Fut>(url: &str, get: F) -> PostRead
where
    F: Fn(String) -> Fut,
    Fut: Future<Output = Option<reqwest::Response>>,
{
    let Some(post) = post(url) else { return PostRead::Unknown };
    let id = post.id.clone();
    let story = page(&post.url, &get, move |html, landed| {
        // A share code can lead to a group or a profile whose feed shows one post: without a
        // number, the page must be a post's, and the number in its address is the post's.
        let id = match id {
            Some(id) => Some(id),
            None => self::post(landed.as_str())?.id,
        };
        story_of(&json_blocks(html), id.as_deref())
    });
    let mut album = match story.await.flatten() {
        Some(Story::Album(album)) => album,
        Some(Story::Other) => return PostRead::Other,
        None => {
            tracing::debug!("the Facebook post could not be read: {}", for_log(&post.url));
            return PostRead::Unknown;
        }
    };
    // The page sends the first items only. With none seen, nothing would tell that the list is this post's.
    if let Some(id) = album.post_id.as_ref().filter(|_| album.missing() > 0 && !album.items.is_empty()) {
        let (seen, said) = (album.items.clone(), album.said);
        let whole = page(&media_set(id), &get, move |html, _| whole_album(&json_blocks(html), &seen, said)).await.flatten();
        if let Some(items) = whole {
            album.sure |= count(&items) == said;
            album.items = items;
        }
    }
    let unseen = album.missing().saturating_add(album.beside_unseen);
    if unseen > 0 {
        tracing::debug!("{unseen} items of a Facebook post could not be looked at: {}", for_log(&post.url));
    }
    let items = distinct(album.items.into_iter().chain(album.beside));
    let videos = items.iter().filter(|i| i.video).map(|i| watch(&i.id)).collect();
    PostRead::Album { videos, items: count(&items).saturating_add(unseen), unseen }
}

/// Host and path of an address.
fn for_log(url: &str) -> &str {
    url.split('?').next().unwrap_or_default()
}

/// What `read` makes of the page at `url` and the address it ended at; `None` when Facebook
/// did not show it.
async fn page<F, Fut, T>(url: &str, get: &F, read: impl FnOnce(&str, &Url) -> T + Send + 'static) -> Option<T>
where
    F: Fn(String) -> Fut,
    Fut: Future<Output = Option<reqwest::Response>>,
    T: Send + 'static,
{
    let body = async {
        let resp = get(url.to_string()).await?;
        if !resp.status().is_success() || !is_shown(resp.url()) {
            return None;
        }
        let landed = resp.url().clone();
        Some((omni_core::net::read_body(resp, MAX_PAGE_BYTES).await?, landed))
    };
    let (body, landed) = tokio::time::timeout(REQUEST_TIMEOUT, body).await.ok()??;
    // Megabytes of JSON are not parsed on a thread that serves requests.
    tokio::task::spawn_blocking(move || read(&String::from_utf8_lossy(&body), &landed)).await.ok()
}

/// Whether a request that ended at `landed` was shown a page of Facebook, and
/// not its login.
fn is_shown(landed: &Url) -> bool {
    let host = landed.host_str().unwrap_or_default();
    (host == "facebook.com" || host.ends_with(".facebook.com"))
        && !["/login", "/checkpoint"].iter().any(|p| landed.path().starts_with(p))
}

/// The JSON blocks of a page. One that does not parse is left out; the parser
/// refuses what is nested deeper than 128, so no block can exhaust the stack.
fn json_blocks(html: &str) -> Vec<Value> {
    let mut out = Vec::new();
    let mut rest = html;
    while let Some(at) = rest.find("<script") {
        rest = &rest[at..];
        let Some((tag, after)) = rest.split_once('>') else { break };
        let Some((text, after)) = after.split_once("</script") else { break };
        if tag.contains(r#"type="application/json""#) {
            out.extend(serde_json::from_str::<Value>(text));
        }
        rest = after;
    }
    out
}

/// Every object in `blocks`, outside comments.
fn objects(blocks: &[Value]) -> impl Iterator<Item = &Value> {
    let mut left: Vec<&Value> = blocks.iter().rev().collect();
    std::iter::from_fn(move || loop {
        match left.pop()? {
            Value::Array(a) => left.extend(a.iter().rev()),
            v @ Value::Object(o) => {
                if v["__typename"] == "Comment" {
                    continue;
                }
                left.extend(o.values());
                return Some(v);
            }
            _ => {}
        }
    })
}

/// One photo or video of an album.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct Item {
    video: bool,
    id: String,
}

/// The item in a `media` object; `None` when it does not say what it is.
fn item(media: &Value) -> Option<Item> {
    let video = match media["__typename"].as_str()? {
        "Video" => true,
        "Photo" => false,
        _ => return None,
    };
    media["id"].as_str().filter(|id| is_id(id)).map(|id| Item { video, id: id.to_string() })
}

/// Each item once, in order.
fn distinct(items: impl IntoIterator<Item = Item>) -> Vec<Item> {
    let mut once = HashSet::new();
    items.into_iter().filter(|i| once.insert(i.clone())).collect()
}

fn count<T>(items: &[T]) -> u32 {
    u32::try_from(items.len()).unwrap_or(u32::MAX)
}

/// An album as far as it is known.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Album {
    post_id: Option<String>,
    /// Each once.
    items: Vec<Item>,
    /// How many items it has: what the page says, and never fewer than it names.
    said: u32,
    /// The page says how many, and names no more than that.
    sure: bool,
    /// The media of the post's other attachments, and how many of those do not say what they are.
    beside: Vec<Item>,
    beside_unseen: u32,
}

impl Album {
    /// How many of the album's own items are not known; at least one when its size is not.
    fn missing(&self) -> u32 {
        self.said.saturating_sub(count(&self.items)).max(u32::from(!self.sure))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Story {
    Album(Album),
    Other,
}

fn post_id(story: &Value) -> Option<&str> {
    story["post_id"].as_str().filter(|id| is_id(id))
}

fn attachments(story: &Value) -> Option<&Vec<Value>> {
    story["attachments"].as_array()
}

/// The post on the page: the one with number `id`, or without a number the
/// one the page was made for. `None` when neither is there, or when the page
/// was made for more than one.
fn story_of(blocks: &[Value], id: Option<&str>) -> Option<Story> {
    let copies: Vec<&Value> = match id {
        Some(id) => objects(blocks).filter(|o| post_id(o) == Some(id) && attachments(o).is_some()).collect(),
        None => {
            let shown = objects(blocks).flat_map(|o| ["node_v2", "node"].map(|k| &o["result"]["data"][k]));
            let shown: Vec<&Value> = shown.filter(|s| s["__typename"] != "Comment" && post_id(s).is_some()).collect();
            if !name_one_post(&shown) {
                return None;
            }
            shown.into_iter().filter(|s| attachments(s).is_some()).collect()
        }
    };
    if copies.is_empty() {
        return None;
    }
    // Only a post with nothing of its own shows the album of the post it shares.
    if copies.iter().any(|s| attachments(s).is_some_and(|a| !a.is_empty())) {
        return Some(album_of(&copies).map_or(Story::Other, Story::Album));
    }
    let shared: Vec<&Value> = copies.iter().map(|s| &s["attached_story"]).filter(|s| attachments(s).is_some()).collect();
    if shared.is_empty() {
        return Some(Story::Other);
    }
    name_one_post(&shared).then(|| album_of(&shared).map_or(Story::Other, Story::Album))
}

fn name_one_post(stories: &[&Value]) -> bool {
    stories.iter().map(|s| post_id(s)).collect::<HashSet<_>>().len() == 1
}

/// What one copy of a story shows of its media.
#[derive(Default)]
struct Shown {
    /// What the page says of the size of each album.
    counts: Vec<Option<u32>>,
    items: Vec<Item>,
    /// Items of the albums that do not say what they are.
    odd: u32,
    beside: Vec<Item>,
    beside_odd: u32,
}

fn shown(story: &Value) -> Shown {
    let mut out = Shown::default();
    for attachment in attachments(story).into_iter().flatten() {
        let inner = &attachment["styles"]["attachment"];
        let sub = &inner["all_subattachments"];
        let nodes = sub["nodes"].as_array().map(Vec::as_slice).unwrap_or_default();
        let said = sub["count"].as_u64().map(|n| u32::try_from(n).unwrap_or(u32::MAX));
        if !nodes.is_empty() || said > Some(0) {
            let items: Vec<Item> = nodes.iter().filter_map(|n| item(&n["media"])).collect();
            out.odd += count(nodes) - count(&items);
            out.items.extend(items);
            out.counts.push(said);
            continue;
        }
        let media = [&attachment["media"], &inner["media"]];
        let known: Vec<Item> = media.into_iter().filter_map(item).collect();
        if known.is_empty() && media.iter().any(|m| !m.is_null()) {
            out.beside_odd += 1;
        }
        out.beside.extend(known);
    }
    out.items = distinct(out.items);
    out
}

/// The album of a story, from all its copies on the page: one may name items
/// or a size that another leaves out.
fn album_of(copies: &[&Value]) -> Option<Album> {
    let mut all: Vec<Shown> = copies.iter().map(|s| shown(s)).collect();
    if all.iter().all(|s| s.counts.is_empty()) {
        return None;
    }
    // The order is that of the copy that names the most; the first of equals.
    all.sort_by_key(|s| std::cmp::Reverse(s.items.len()));
    let items = distinct(all.iter().flat_map(|s| s.items.clone()));
    let named = all.iter().map(|s| count(&s.items).saturating_add(s.odd)).fold(count(&items), u32::max);
    // The size of a copy with several albums is known when each says its own.
    let size = |s: &Shown| s.counts.iter().try_fold(0u32, |sum, n| Some(sum.saturating_add((*n)?)));
    let albums = || all.iter().filter(|s| !s.counts.is_empty());
    let said = albums().filter_map(size).max();
    let sure = said >= Some(named) && !albums().any(|s| s.counts.len() > 1 && size(s).is_none());
    Some(Album {
        post_id: copies.iter().find_map(|s| post_id(s)).map(str::to_string),
        items,
        said: said.unwrap_or(0).max(named),
        sure,
        beside: distinct(all.iter().flat_map(|s| s.beside.clone())),
        // A copy without the album may show the album's cover in this place.
        beside_unseen: albums().map(|s| s.beside_odd).max().unwrap_or(0),
    })
}

/// The items of the media set page, when it is the album of `said` items that
/// `seen` is the start of: it must hold every one of them and no more than
/// the album has (the page's general album holds them too). Lists that pass
/// and differ say nothing.
fn whole_album(blocks: &[Value], seen: &[Item], said: u32) -> Option<Vec<Item>> {
    let set = |items: &[Item]| items.iter().cloned().collect::<HashSet<Item>>();
    let mut lists = objects(blocks)
        .filter_map(|o| o["result"]["data"]["album"]["media"]["edges"].as_array())
        .map(|edges| distinct(edges.iter().filter_map(|e| item(&e["node"]))))
        .filter(|items| {
            let there = set(items);
            count(items) <= said && !seen.is_empty() && seen.iter().all(|i| there.contains(i))
        });
    let first = lists.next()?;
    lists.all(|other| set(&other) == set(&first)).then_some(first)
}

#[cfg(test)]
#[path = "facebook_tests.rs"]
mod tests;
