//! Articles with several videos (station policy, product owner 2026-09-25).
//!
//! When the sniffer finds more than one video behind a submitted link:
//!
//! * other **video-platform** posts (X, YouTube, Facebook, …) are queued
//!   automatically as sibling jobs — `1A`, `1B`, `1C` — up to
//!   [`MAX_AUTO_SIBLINGS`] (5) in all, or up to
//!   [`MAX_AUTO_SIBLINGS_IN_ARTICLE`] (10) when the page confirms the posts
//!   sit inside the article's own content (owner 2026-11-25): posts of
//!   unknown placement stop once 5 siblings are queued, confirmed ones go on
//!   to 10, in page order;
//! * a video of the **site's own player** inside the article is queued too
//!   (owner 2026-12-21), in the same cap of 10, when its length proves that it
//!   is another video than every one taken ([`confidence`]);
//! * anything else (a stream the page does not place, one that may be a video
//!   already taken, posts beyond the cap) is **offered** to MCR on the job,
//!   one click to queue, with the reason.
//!
//! Platform posts and players in the text are what a journalist means; a bare
//! stream on a news page is as often an ad or a "related story" reel, which is
//! why a person decides those.
//!
//! Not every platform post on the page is the article's (P3.14, owner
//! 2026-10-17): one found outside the article's own content (a sidebar, a
//! "more videos" widget, the navigation), a glomex contextual playlist, and
//! one known to run longer than [`MAX_SIBLING_SECS`] are **offered**, not
//! queued. Neither limit applies to the job being processed or to a link the
//! journalist sent, only to the article's other videos.

use std::collections::HashMap;

use serde::{Deserialize, Serialize};

use crate::downloader::is_video_platform;
use crate::same_video::{different_length, equal_length, matches_of, one_file, same_address, same_length, two_files_of_one_site, two_playlists_of_one_site};

/// More than this and the article is a listicle: the rest are offered, not
/// all poured into Dalet.
pub const MAX_AUTO_SIBLINGS: usize = 5;

/// The cap for platform posts the page confirms are inside the article
/// (`VideoFacts::in_article == Some(true)`, owner 2026-11-25): an article
/// that embeds nine videos in its body gets all nine.
pub const MAX_AUTO_SIBLINGS_IN_ARTICLE: usize = 10;

/// At most this many offers are kept on a job.
pub const MAX_OFFERED: usize = 10;

/// An article's other video longer than this (seconds) is offered, not queued.
/// Exactly this long still queues.
pub const MAX_SIBLING_SECS: f64 = 600.0;

/// What the sniffer and a probe know about one video of the page (P3.14).
/// All unknown by default, which plans as before.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct VideoFacts {
    /// `Some(false)`: found outside the article's own content.
    pub in_article: Option<bool>,
    /// A glomex playlist the player fills from the page.
    pub contextual: bool,
    /// Found only as a plain link, not an embedded player (see `StreamMeta::link`).
    pub link: bool,
    /// Found as a player element (iframe, `<video>`, a named player tag), not a
    /// link, the page's declared file or a bare network stream (P22.3).
    pub embedded: bool,
    /// Found in a card of another article: never this one's (P21.5).
    pub elsewhere: bool,
    /// The page asked for a video ad (P22.3): a short file on it may be one.
    pub near_ads: bool,
    /// Length in seconds when a probe could tell.
    pub duration_secs: Option<f64>,
    /// A live stream: no length, and never ends.
    pub live: bool,
    /// Its server says that the video is not there (404, removed). Asked only for a journalist's
    /// count, which it does not fill (P26.2).
    pub gone: bool,
}

impl VideoFacts {
    /// Why this video is not the article's own (a contextual playlist, found
    /// outside its content). Holds even when the journalist asked for a count.
    pub fn placement_hold(&self) -> Option<&'static str> {
        if self.contextual {
            Some("a contextual playlist, not a video the article names")
        } else if self.elsewhere || self.in_article == Some(false) {
            Some("found outside the article's own content")
        } else if self.link && self.in_article != Some(true) {
            Some("a link outside the article body, not an embedded video")
        } else {
            None
        }
    }

    /// Whether the page shows it as a player of its own inside the article.
    pub fn own_player(&self) -> bool {
        self.in_article == Some(true) && self.embedded
    }

    /// Why this video is offered to MCR instead of queued, if it is.
    pub fn hold_reason(&self) -> Option<&'static str> {
        if let Some(why) = self.placement_hold() {
            Some(why)
        } else if self.live {
            Some("a live stream")
        } else if self.duration_secs.is_some_and(|d| d > MAX_SIBLING_SECS) {
            Some("longer than 10 minutes")
        } else {
            None
        }
    }
}

/// A score of this and more is queued without asking (P22.3).
pub const AUTO: u8 = 75;

/// An article's own-player video shorter than this (seconds) is a teaser loop
/// or a player's intro, never queued.
pub const MIN_SIBLING_SECS: f64 = 3.0;

/// On a page that asks for video ads, a file up to this long (seconds) may be
/// one: the usual spots are 6 to 30 s.
pub const MAX_AD_SECS: f64 = 31.0;

/// How sure we are that one more video of the page is the article's, and why
/// (a stable code, stored on the offer).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Confidence {
    pub score: u8,
    pub why: &'static str,
}

/// A video already taken: the job's own, or one queued before this one.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Peer<'a> {
    pub url: &'a str,
    pub duration_secs: Option<f64>,
    /// It is a player of its own inside the article (P22.8).
    pub player: bool,
}

impl<'a> Peer<'a> {
    pub fn of(url: &'a str, f: &VideoFacts) -> Self {
        Peer { url, duration_secs: f.duration_secs, player: f.own_player() }
    }
}

/// How sure we are that `url` is one more video of the article (owner
/// 2026-12-21: an article's videos are all wanted, irrelevant ones never).
/// `peers` are the videos already taken, the job's own first.
///
/// A platform post scores as the station policy always had it. The site's own
/// player (a `<video>` file, JW, Brightcove, glomex) is taken only when the
/// page shows it as a player inside the article and its length proves that it
/// is another video than every one taken: one video on air twice is worse than
/// one MCR queues with a click. Two files of one server that are both players in
/// the article and have names of their own are two videos unless their lengths
/// are equal to the frame (P22.8). A post's length that is not known holds
/// nothing back: sites show posts beside their own player all the time.
pub fn confidence(url: &str, f: &VideoFacts, peers: &[Peer<'_>]) -> Confidence {
    let c = |score, why| Confidence { score, why };
    let platform = is_video_platform(url);
    if peers.iter().any(|p| same_address(url, p.url).is_some()) {
        return c(0, "same_video");
    }
    if f.placement_hold().is_some() {
        return c(10, "outside_article");
    }
    if f.live {
        return c(10, "live");
    }
    if f.duration_secs.is_some_and(|d| d > MAX_SIBLING_SECS) {
        return c(40, "too_long");
    }
    // A post is another video than any but its own address, as always; only the
    // site's own streams are held back by their length.
    if platform {
        return if f.in_article == Some(true) { c(95, "in_article_post") } else { c(AUTO, "post_unplaced") };
    }
    // Two players of the article with files of their own: their names tell them apart (P22.8).
    let two_files = |p: &Peer<'_>| f.own_player() && p.player && two_files_of_one_site(url, p.url);
    let same = |p: &Peer<'_>| if two_files(p) { equal_length(f.duration_secs, p.duration_secs) } else { same_length(f.duration_secs, p.duration_secs) };
    if peers.iter().any(same) {
        return c(0, "same_video");
    }
    if !f.own_player() {
        return c(40, "placement_unknown");
    }
    match f.duration_secs {
        None => c(55, "length_unknown"),
        Some(d) if d.is_nan() || d < MIN_SIBLING_SECS => c(10, "too_short"),
        // Not provably another video than one already taken.
        Some(_) if peers.iter().any(|p| p.duration_secs.is_none() && !is_video_platform(p.url) && !two_files(p)) => c(55, "length_unknown"),
        Some(d) if f.near_ads && d <= MAX_AD_SECS => c(60, "maybe_ad"),
        Some(_) => c(90, "in_article_player"),
    }
}

/// Whether `url` may be the video of `p` under another address, so that it does not fill a
/// journalist's count (P26.2). Their lengths tell when both are known; without them one address, one
/// file name or two playlists of one site are doubt enough. A post is another video than any but its
/// own address, as always.
fn may_be_same(url: &str, f: &VideoFacts, p: &Peer<'_>) -> bool {
    if is_video_platform(url) {
        return false;
    }
    if f.duration_secs.is_some() && p.duration_secs.is_some() {
        let same = if two_files_of_one_site(url, p.url) { equal_length } else { same_length };
        return same(f.duration_secs, p.duration_secs);
    }
    same_address(url, p.url).is_some() || one_file(url, p.url) || two_playlists_of_one_site(url, p.url)
}

/// A [`Confidence`] code in words, for the job's timeline.
fn why_text(why: &str) -> &'static str {
    match why {
        "outside_article" => "found outside the article's own content",
        "live" => "a live stream",
        "too_long" => "longer than 10 minutes",
        "too_short" => "shorter than 3 seconds",
        "same_video" => "probably the same video as another one of this article",
        "length_unknown" => "its length, or the length of a video already taken, is not known, so it may be the same video",
        "placement_unknown" => "the page does not show it as a player inside the article",
        "maybe_ad" => "short, on a page that shows video advertising, so it may be an advertisement",
        _ => "more videos than are queued by themselves",
    }
}

/// The page's own-player videos whose length decides whether they are queued
/// (P22.3), in page order: inside the article, a player, not held, each once,
/// at most [`MAX_AUTO_SIBLINGS_IN_ARTICLE`]. When the journalist asked for the
/// first N videos, every stream that may be one of them (P26.2). None for "the
/// first" alone, and none on a platform's own page.
pub fn players_to_ask(page: &str, primary: &str, all: &[String], max_videos: Option<usize>, facts: &Facts) -> Vec<String> {
    let count = max_videos.filter(|n| *n > 0);
    if count == Some(1) || is_video_platform(page) {
        return Vec::new();
    }
    let mut seen = vec![facts_key(primary)];
    let mut out = Vec::new();
    for u in all.iter().filter(|u| !is_video_platform(u)) {
        let key = facts_key(u);
        let f = facts.get(&key).copied().unwrap_or_default();
        let own = if count.is_some() { f.placement_hold().is_none() } else { f.own_player() && f.hold_reason().is_none() };
        if own && !seen.contains(&key) && out.len() < MAX_AUTO_SIBLINGS_IN_ARTICLE {
            seen.push(key);
            out.push(u.clone());
        }
    }
    out
}

/// `streams` without the other files of a video that has one of them already
/// (P22.3): `alternatives` names, for each further `<source>` of an element,
/// the element's first. The job's `primary` stays whichever it is.
pub fn without_alternatives(streams: &[String], primary: &str, alternatives: &HashMap<String, String>) -> Vec<String> {
    let first = |u: &str| alternatives.get(u).cloned().unwrap_or_else(|| u.to_string());
    streams.iter().filter(|u| *u == primary || (!alternatives.contains_key(*u) && first(u) != first(primary))).cloned().collect()
}

/// Ask `probe` about every address, three at a time, and put the answers in
/// `out` as they come: a caller that stops waiting keeps what was answered.
pub async fn ask_lengths<F, Fut>(urls: Vec<String>, out: &std::sync::Mutex<Vec<(String, Probed)>>, probe: F)
where
    F: Fn(String) -> Fut,
    Fut: std::future::Future<Output = Option<Probed>>,
{
    let queue = std::sync::Mutex::new(std::collections::VecDeque::from(urls));
    let lane = || async {
        loop {
            let next = queue.lock().unwrap_or_else(|p| p.into_inner()).pop_front();
            let Some(url) = next else { break };
            if let Some(p) = probe(url.clone()).await {
                out.lock().unwrap_or_else(|p| p.into_inner()).push((url, p));
            }
        }
    };
    tokio::join!(lane(), lane(), lane());
}

/// Facts by [`facts_key`] of the video's address.
pub type Facts = HashMap<String, VideoFacts>;

/// One video under two addresses is one video: the key facts are stored under.
pub fn facts_key(url: &str) -> String {
    omni_core::urlnorm::normalize(url)
}

/// `streams` without the videos already queued as siblings of this job. A job
/// that falls back to the sniffer after its first attempt must not take one of
/// them as its own video: it would be delivered twice. A stream found again
/// under a new signature is still the one queued ([`matches_of`]).
pub fn without_queued(streams: &[String], queued: &[String]) -> Vec<String> {
    let gone: std::collections::HashSet<usize> = queued.iter().flat_map(|q| matches_of(streams, q)).collect();
    streams.iter().enumerate().filter(|(i, _)| !gone.contains(i)).map(|(_, u)| u.clone()).collect()
}

/// `videos` without those already queued as siblings (dedup keys), and whether that left none
/// of a non-empty list. A retry must neither take a video an earlier attempt queued as a
/// sibling nor queue it again: it would air twice.
pub fn remaining_after_queued(videos: &[String], queued: &[String]) -> (Vec<String>, bool) {
    let left = without_queued(videos, queued);
    let emptied = !videos.is_empty() && left.is_empty();
    (left, emptied)
}

/// The addresses of `parent_id`'s children among `jobs` (the parent itself excluded), whatever
/// state they are in: one that ended (completed, cancelled, in review) still holds its video.
pub fn queued_children(jobs: &[omni_core::models::Job], parent_id: i64) -> Vec<String> {
    jobs.iter().filter(|j| j.parent_job_id == Some(parent_id)).map(|j| j.url.clone()).collect()
}

/// The placement facts the sniffer gave, as `(address, in_article, contextual)`.
pub fn facts_from_placement<'a>(placed: impl IntoIterator<Item = (&'a str, Option<bool>, bool)>) -> Facts {
    let mut facts = Facts::new();
    for (u, in_article, contextual) in placed {
        facts
            .entry(facts_key(u))
            .and_modify(|f| {
                // One video under two addresses, seen in two places: inside the
                // article wins, and it is contextual only if every sighting was.
                f.in_article = match (f.in_article, in_article) {
                    (Some(true), _) | (_, Some(true)) => Some(true),
                    (Some(false), Some(false)) => Some(false),
                    _ => None,
                };
                f.contextual &= contextual;
            })
            .or_insert(VideoFacts { in_article, contextual, ..Default::default() });
    }
    facts
}

/// What a probe said about one video's length.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Probed {
    pub duration_secs: Option<f64>,
    pub live: bool,
}

/// Ask `probe` about each video that would be queued as a sibling, and note
/// the answers in `facts`. A sibling the answer holds back is replaced by the
/// next one in line, which is asked in turn, so the probes are at most
/// [`MAX_AUTO_SIBLINGS_IN_ARTICLE`] (only [`MAX_AUTO_SIBLINGS`] when no post
/// is confirmed inside the article) plus the videos held, and never more than
/// the page's videos. An unknown answer (`None`)
/// leaves the video queued. Not asked at all when the journalist gave a count
/// (they chose those videos).
pub async fn probe_siblings<F, Fut>(
    page: &str,
    primary: &str,
    all: &[String],
    index: &str,
    max_videos: Option<usize>,
    facts: &mut Facts,
    mut probe: F,
) where
    F: FnMut(String) -> Fut,
    Fut: std::future::Future<Output = Option<Probed>>,
{
    if max_videos.is_some_and(|n| n > 0) {
        return;
    }
    let mut asked: Vec<String> = Vec::new();
    // Each round asks one new video, so this ends after the candidates run out.
    for _ in 0..all.len() {
        let plan = plan_article_videos_facts(page, primary, all, index, None, facts);
        let Some((url, _)) = plan.siblings.into_iter().find(|(u, _)| !asked.contains(&facts_key(u))) else {
            break;
        };
        asked.push(facts_key(&url));
        if let Some(p) = probe(url.clone()).await {
            let f = facts.entry(facts_key(&url)).or_default();
            f.duration_secs = p.duration_secs;
            f.live = p.live;
        }
    }
}

/// A video found in the article and left for MCR to queue
/// (`queue.candidates_json`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Offered {
    pub url: String,
    /// Index the job gets if queued, continuing the article's sequence.
    pub index_str: String,
    /// Set once MCR has queued it, so it cannot be queued twice.
    #[serde(default)]
    pub queued_job_id: Option<i64>,
    /// How sure the program was ([`confidence`]), and the code of why (P22.3);
    /// `None` on an offer from before, or on one more video than the
    /// journalist's count.
    #[serde(default)]
    pub confidence: Option<u8>,
    #[serde(default)]
    pub why: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ArticlePlan {
    /// Index for the job being processed (`1` becomes `1A` once it has
    /// siblings; unchanged otherwise).
    pub primary_index: String,
    /// `(url, index_str)` to queue now.
    pub siblings: Vec<(String, String)>,
    pub offered: Vec<Offered>,
    /// Other addresses of a video already taken or offered: left out.
    pub same: Vec<String>,
}

/// Index suffixes: `A, B, C, …` after a plain number; `2, 3, …` after an index
/// that already has a letter (`3B` → `3B2`), so nothing collides.
fn suffixer(index: &str) -> (bool, impl Fn(usize) -> String + '_) {
    let numeric = !index.is_empty() && index.chars().all(|c| c.is_ascii_digit());
    let f = move |n: usize| {
        if numeric {
            let mut s = String::new();
            let mut k = n;
            loop {
                s.insert(0, (b'A' + (k % 26) as u8) as char);
                if k < 26 {
                    break;
                }
                k = k / 26 - 1;
            }
            format!("{index}{s}")
        } else {
            format!("{index}{}", n + 1)
        }
    };
    (numeric, f)
}

/// `page` is the link the sniffer opened. Only an article has "other videos":
/// on a platform's own post page the other posts the sniffer sees are replies,
/// the thread above it and "more from this account" — none of them what the
/// journalist sent. Queueing them delivered one X video four times, under four
/// names, for an article that held three different ones.
pub fn plan_article_videos(page: &str, primary: &str, all: &[String], index: &str) -> ArticlePlan {
    plan_article_videos_limited(page, primary, all, index, None)
}

/// [`plan_article_videos_facts`] without any facts.
pub fn plan_article_videos_limited(
    page: &str,
    primary: &str,
    all: &[String],
    index: &str,
    max_videos: Option<usize>,
) -> ArticlePlan {
    plan_article_videos_facts(page, primary, all, index, max_videos, &Facts::new())
}

/// [`plan_article_videos`] for a journalist who asked for only the first
/// `max_videos` ("ΓΙΑ ΠΛΑΝΑ: 2 ΠΡΩΤΑ ΒΙΝΤΕΟ", plan P4.33): this job is the
/// first, the next `max_videos - 1` in page order are queued whatever
/// kind they are (the journalist chose them), and the rest are offered to
/// MCR rather than dropped, in case the count was off. Another address of a
/// video already taken is no further video: it is offered too (P26.2).
///
/// `facts` says which of `all` are outside the article, contextual, live or
/// long (see [`VideoFacts::hold_reason`]); those are offered rather than
/// queued. A count never overrides where a video sits (owner 2026-10-17): it
/// is filled only from videos that are not outside the article or a
/// contextual playlist, and those are offered. Length and live do not apply
/// to a count: the journalist chose those videos.
pub fn plan_article_videos_facts(
    page: &str,
    primary: &str,
    all: &[String],
    index: &str,
    max_videos: Option<usize>,
    facts: &Facts,
) -> ArticlePlan {
    let facts_of = |u: &str| facts.get(&facts_key(u)).copied().unwrap_or_default();
    if is_video_platform(page) {
        return ArticlePlan { primary_index: index.to_string(), siblings: Vec::new(), offered: Vec::new(), same: Vec::new() };
    }
    // One video under two addresses is one video: the page embeds
    // "x.com/visegrad24/status/N" and links "x.com/i/status/N" (2026-10-07,
    // the primary was queued again as a sibling). Compared as dedup keys.
    let key = |u: &str| omni_core::urlnorm::normalize(u);
    let mut seen = vec![key(primary)];
    let mut others: Vec<String> = Vec::new();
    for u in all {
        if !seen.contains(&key(u)) {
            seen.push(key(u));
            others.push(u.clone());
        }
    }
    let (numeric, name) = suffixer(index);

    if let Some(max) = max_videos {
        // Stable: page order within each group; the page's own fill the count.
        let (own, foreign): (Vec<String>, Vec<String>) =
            others.into_iter().partition(|u| facts_of(u).placement_hold().is_none() && !facts_of(u).gone);
        // The videos taken, this job's own first; the rest, and whether each may be one of those.
        let mut taken = vec![(primary.to_string(), facts_of(primary))];
        let mut rest: Vec<(String, bool)> = Vec::new();
        for url in own {
            let f = facts_of(&url);
            let again = taken.iter().any(|(u, t)| may_be_same(&url, &f, &Peer::of(u, t)));
            if again || taken.len() >= max.max(1) {
                rest.push((url, again));
            } else {
                taken.push((url, f));
            }
        }
        rest.extend(foreign.into_iter().map(|u| (u, false)));
        let siblings: Vec<(String, String)> = taken.into_iter().enumerate().skip(1).map(|(i, (u, _))| (u, name(i))).collect();
        let first_offer = siblings.len() + 1;
        let offered = rest
            .into_iter()
            .take(MAX_OFFERED)
            .enumerate()
            .map(|(i, (url, again))| Offered {
                url,
                index_str: name(first_offer + i),
                queued_job_id: None,
                confidence: again.then_some(0),
                why: again.then(|| "same_video".to_string()),
            })
            .collect();
        let primary_index = if !siblings.is_empty() && numeric { name(0) } else { index.to_string() };
        return ArticlePlan { primary_index, siblings, offered, same: Vec::new() };
    }

    let job_video = Peer::of(primary, &facts_of(primary));
    // Every post of the article is a video already taken for its own players:
    // a site often shows one video in its player and as a post.
    let posts: Vec<Peer<'_>> = others
        .iter()
        .filter(|u| is_video_platform(u))
        .filter(|u| facts_of(u).placement_hold().is_none() && !facts_of(u).live)
        .map(|u| Peer::of(u, &facts_of(u)))
        .collect();
    let mut players: Vec<Peer<'_>> = Vec::new();
    let mut rated: Vec<(&String, Confidence)> = Vec::new();
    // Another article's video is neither queued nor offered.
    for u in others.iter().filter(|u| !facts_of(u).elsewhere) {
        let f = facts_of(u);
        let mut peers = vec![job_video];
        if !is_video_platform(u) {
            peers.extend(posts.iter().chain(&players));
        }
        let c = confidence(u, &f, &peers);
        if c.score >= AUTO && !is_video_platform(u) {
            players.push(Peer::of(u, &f));
        }
        rated.push((u, c));
    }

    // Position 0 is the primary when it is renamed; siblings follow.
    let mut next = 1usize;
    let mut siblings: Vec<(String, String)> = Vec::new();
    let (mut overflow, mut held, mut raw) = (Vec::new(), Vec::new(), Vec::new());
    for (u, c) in &rated {
        // Unknown placement fills the default cap; a video the page confirms
        // is inside the article may go on to the larger one.
        let cap = if facts_of(u).in_article == Some(true) { MAX_AUTO_SIBLINGS_IN_ARTICLE } else { MAX_AUTO_SIBLINGS };
        if c.score >= AUTO && siblings.len() < cap {
            siblings.push((u.to_string(), name(next)));
            next += 1;
        } else if !is_video_platform(u) {
            raw.push((*u, *c));
        } else if c.score >= AUTO {
            overflow.push((*u, *c));
        } else {
            held.push((*u, *c));
        }
    }
    // An address of a video already taken, or offered before it, is no other
    // video: left out. Not when both lengths are known and differ: an id both
    // addresses hold may be the site's own, and no video is lost in silence.
    let mut shown: Vec<Peer<'_>> = vec![job_video];
    shown.extend(posts.iter().chain(&players));
    let mut same = Vec::new();
    let mut offered = Vec::new();
    for (u, c) in overflow.into_iter().chain(held).chain(raw) {
        let length = facts_of(u).duration_secs;
        let again = shown.iter().any(|p| p.url != u.as_str() && same_address(u, p.url).is_some() && !different_length(length, p.duration_secs));
        if again {
            same.push(u.clone());
            continue;
        }
        shown.push(Peer::of(u, &facts_of(u)));
        if offered.len() < MAX_OFFERED {
            offered.push(Offered {
                url: u.clone(),
                index_str: name(next),
                queued_job_id: None,
                confidence: Some(c.score),
                why: Some(c.why.to_string()),
            });
            next += 1;
        }
    }

    let primary_index = if !siblings.is_empty() && numeric { name(0) } else { index.to_string() };
    ArticlePlan { primary_index, siblings, offered, same }
}

/// The slug for a job at `index`, when the original is the house name of its
/// stored fields ([`omni_core::slug::compose`], P12.11); `None` for a
/// hand-set slug, which is left alone. Never read back out of the slug. A
/// slug from before P21.2 (`1_…`) is still the house name; the new one is
/// padded (`01A_…`).
pub fn house_slug(current_slug: &str, current_index: &str, journalist: &str, keyword: &str, index: &str) -> Option<String> {
    use omni_core::slug::{compose, is_house_slug};
    is_house_slug(current_slug, current_index, journalist, keyword).then(|| compose(index, journalist, keyword))
}

/// The timeline line for one sibling. A retry of the article job plans the
/// same siblings again; dedup stops the second job, and the line must not
/// claim one was queued.
fn sibling_event(url: &str, index: &str, r: &omni_core::models::Enqueued) -> String {
    use omni_core::models::Enqueued;
    match r {
        Enqueued::Created { id } => format!("Another video in this article queued as {index} (job #{id}): {url}"),
        Enqueued::DuplicateActive { existing_id } | Enqueued::DuplicateRecent { existing_id } => {
            format!("Another video in this article is already job #{existing_id}: {url}")
        }
    }
}

/// The article behind a job held more than one video (policy C above): queue the other platform posts as sibling jobs
/// (those `facts` do not hold back),
/// offer the rest to MCR, and rename this job `1` → `1A` when it has siblings.
/// Returns the videos queued now, which this job must not take as its own.
///
/// Best effort: a failure here is logged and never stops this job's own video.
pub fn queue_article_siblings(
    repo: &omni_core::repository::Repository,
    owner: &str,
    job: &mut omni_core::models::Job,
    primary: &str,
    all_streams: &[String],
    facts: &Facts,
) -> Vec<String> {
    // A job MCR cancelled (or another worker took) while its page was being
    // resolved must not put the article's other videos on air (plan P7.20).
    match repo.owns_lease(job.id, owner) {
        Ok(true) => {}
        Ok(false) => {
            tracing::warn!("Job #{}: no longer ours; not queuing the article's other videos", job.id);
            return Vec::new();
        }
        Err(e) => {
            tracing::warn!("Job #{}: lease check failed, not queuing the article's other videos: {e:#}", job.id);
            return Vec::new();
        }
    }
    let asked = job.max_videos.filter(|n| *n > 0).map(|n| n as usize);
    let children = repo.jobs_with_children(job.id).map(|jobs| queued_children(&jobs, job.id)).ok();
    // A retry whose article already gave a stream: the page may name it by an
    // address that cannot be matched to the queued one, so no other stream is
    // queued by itself now, only offered (P22.3). Nor in a job that is itself
    // one video of an article. If that cannot be read, the same.
    let gave_a_stream = children.as_ref().is_none_or(|c| c.iter().any(|u| !is_video_platform(u)));
    let before = children.map_or(0, |c| c.len());
    // The count is of the article, not of each run: what an earlier run queued is part of it (P26.2).
    let max = asked.map(|n| if gave_a_stream { 1 } else { n.saturating_sub(before).max(1) });
    let mut facts = facts.clone();
    if gave_a_stream || job.parent_job_id.is_some() {
        for f in facts.values_mut() {
            f.embedded = false;
        }
    }
    let facts = &facts;
    let plan = plan_article_videos_facts(&job.url, primary, all_streams, &job.index_str, max, facts);
    // An offer from an earlier look that is now this job's video or a sibling is not an offer any more.
    let taken: Vec<String> = std::iter::once(primary.to_string()).chain(plan.siblings.iter().map(|(u, _)| u.clone())).collect();
    drop_offers(repo, job.id, &taken);
    let used_now: Vec<String> = std::iter::once(plan.primary_index.clone()).chain(plan.siblings.iter().map(|(_, i)| i.clone())).collect();
    renumber_offers(repo, job.id, &job.index_str, &used_now);
    if let Some(n) = asked {
        let found = 1 + before + plan.siblings.len() + plan.offered.len();
        if found > n {
            let line = format!(
                "The journalist asked for the first {n} video(s); {found} found. The other {} are offered to MCR.",
                found - n
            );
            tracing::info!("Job #{}: {line}", job.id);
            let _ = repo.record_event(job.id, "INFO", Some(omni_core::models::JobStage::Extract), &line);
        }
    }
    for u in &plan.same {
        let line = |u: &str| format!("The same video of this article under another address, left out: {u}");
        tracing::info!("Job #{}: {}", job.id, line(&omni_core::cookies::host_and_path(u)));
        let _ = repo.record_event(job.id, "INFO", Some(omni_core::models::JobStage::Extract), &line(u));
    }
    if plan.siblings.is_empty() && plan.offered.is_empty() {
        return Vec::new();
    }
    let job_id = job.id;

    if plan.primary_index != job.index_str {
        if let Some(slug) = house_slug(&job.slug, &job.index_str, &job.journalist, &job.keyword, &plan.primary_index) {
            match repo.rename_leased_job(job_id, owner, &plan.primary_index, &slug) {
                Ok(true) => {
                    job.index_str = plan.primary_index.clone();
                    job.slug = slug;
                }
                Ok(false) => tracing::warn!("Job #{job_id}: lease lost before the rename to {}", plan.primary_index),
                Err(e) => tracing::warn!("Job #{job_id}: rename failed: {e:#}"),
            }
        }
    }

    for (url, index) in &plan.siblings {
        let mut sibling = omni_core::models::NewJob::new(
            url.clone(),
            omni_core::slug::compose(index, &job.journalist, &job.keyword),
            job.journalist.clone(),
        );
        sibling.keyword = job.keyword.clone();
        // Never renamed from its own page (P21.4b): it keeps the name the article has now.
        sibling.keyword_source = None;
        sibling.index_str = index.clone();
        sibling.priority = job.priority;
        sibling.email_source = job.email_source.clone();
        sibling.email_message_id = job.email_message_id.clone();
        sibling.submitted_by_user_id = job.submitted_by_user_id;
        sibling.extraction_method = Some("sniffer".into());
        sibling.group_code = job.group_code.clone();
        sibling.parent_job_id = Some(job_id);
        sibling.notes = Some(format!("Also in the article of job #{job_id}: {}", job.url));
        match repo.enqueue(&sibling, omni_core::repository::DEFAULT_DEDUP_WINDOW_HOURS) {
            Ok(r) => {
                // What a later look at the article is compared with, should the address expire.
                if let (omni_core::models::Enqueued::Created { id }, Some(secs)) = (&r, facts.get(&facts_key(url)).and_then(|f| f.duration_secs)) {
                    if let Err(e) = repo.set_expected_duration(*id, secs) {
                        tracing::warn!("Job #{id}: its expected length could not be recorded: {e:#}");
                    }
                }
                let line = sibling_event(url, index, &r);
                // The log gets host and path only; the job's timeline keeps the address.
                tracing::info!("Job #{job_id}: {}", sibling_event(&omni_core::cookies::host_and_path(url), index, &r));
                let _ = repo.record_event(job_id, "INFO", Some(omni_core::models::JobStage::Extract), &line);
            }
            Err(e) => tracing::warn!("Job #{job_id}: could not queue article video {}: {e:#}", omni_core::cookies::host_and_path(url)),
        }
    }

    for o in &plan.offered {
        let held = facts.get(&facts_key(&o.url)).and_then(VideoFacts::hold_reason);
        if let Some(why) = held.or_else(|| o.why.as_deref().map(why_text)) {
            let line = format!("Another video in this article is offered, not queued ({why}): {}", o.url);
            tracing::info!(
                "Job #{job_id}: Another video in this article is offered, not queued ({why}): {}",
                omni_core::cookies::host_and_path(&o.url)
            );
            let _ = repo.record_event(job_id, "INFO", Some(omni_core::models::JobStage::Extract), &line);
        }
    }

    if !plan.offered.is_empty() {
        // Merged into what is stored (a retry plans the same ones again, and the site's furniture may
        // already be offered): none twice, none dropped.
        let added = merge_offers(repo, job_id, &plan.offered);
        if !added.is_empty() {
            let _ = repo.record_event(
                job_id,
                "INFO",
                Some(omni_core::models::JobStage::Extract),
                &format!("{} more video(s) in this article offered to MCR", added.len()),
            );
        }
    }
    plan.siblings.into_iter().map(|(u, _)| u).collect()
}

/// The other videos of a post that holds several (P18.29).
#[derive(Debug, Clone, PartialEq)]
pub struct PostItemsPlan {
    /// Index for the job itself (`1` becomes `1A` when the post has more videos to queue).
    pub primary_index: String,
    /// `(K, url, index_str)` to queue: the video at place K of the post.
    pub items: Vec<(u32, String, String)>,
    /// Videos of the post beyond the cap, not queued.
    pub over_cap: u32,
}

/// Videos 2..=`count` of the X post `post` as item URLs (P18.29): the list
/// [`queue_post_items`] takes. yt-dlp counts a post's videos only.
pub fn x_post_others(post: &str, count: u32) -> Vec<(u32, String)> {
    (2..=count).map(|k| (k, omni_core::urlnorm::with_post_item(post, k))).collect()
}

/// Plan the items of a post whose job (its first video) has `index`. `others`
/// are its other videos in the post's order, each with its place K in the post
/// (P25.2: an album's photos have a place too). They become `1B`, `1C`, … up to
/// [`omni_core::urlnorm::MAX_POST_ITEMS`] videos in all, fewer when the
/// journalist asked for the first `max_videos`. Items among `queued` (the job's
/// children from an earlier attempt) are not planned again. A retry of a job
/// already renamed `1A` keeps the names it had. Pure.
pub fn plan_post_items(index: &str, others: &[(u32, String)], max_videos: Option<usize>, queued: &[String]) -> PostItemsPlan {
    let most = omni_core::urlnorm::MAX_POST_ITEMS as usize;
    let cap = max_videos.filter(|n| *n > 0).map_or(most, |n| most.min(n));
    let taken = &others[..others.len().min(cap - 1)];
    let over_cap = (others.len() - taken.len()) as u32;
    if taken.is_empty() {
        return PostItemsPlan { primary_index: index.to_string(), items: Vec::new(), over_cap };
    }
    let (numeric, name) = suffixer(post_base_index(index));
    let primary_index = if numeric { name(0) } else { index.to_string() };
    let keys: Vec<String> = queued.iter().map(|u| facts_key(u)).collect();
    let items = taken
        .iter()
        .enumerate()
        .map(|(i, (k, url))| (*k, url.clone(), name(i + 1)))
        .filter(|(_, url, _)| !keys.contains(&facts_key(url)))
        .collect();
    PostItemsPlan { primary_index, items, over_cap }
}

/// The index a post's items are named after: `1A` is the post's job renamed by an
/// earlier attempt, and its items stay `1B`, `1C`.
fn post_base_index(index: &str) -> &str {
    match index.strip_suffix('A') {
        Some(n) if !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()) => n,
        _ => index,
    }
}

/// No planned item gets the name of a child the job has already (P25.3): a later
/// attempt may see a video the first one did not, and the names follow the videos.
/// `children` are the job's, address and index: an item that is one of them is called
/// what it is, one whose name is taken gets the next free one, and the others keep
/// theirs. Pure.
fn keep_names_apart(items: &mut [(u32, String, String)], index: &str, children: &[(String, String)]) {
    let (_, name) = suffixer(post_base_index(index));
    let mut used: Vec<String> = children.iter().map(|(_, i)| i.clone()).collect();
    let mut nameless = Vec::new();
    for (n, (_, url, label)) in items.iter_mut().enumerate() {
        let key = facts_key(url);
        if let Some((_, own)) = children.iter().find(|(u, _)| facts_key(u) == key) {
            label.clone_from(own);
        } else if used.contains(label) {
            nameless.push(n);
        } else {
            used.push(label.clone());
        }
    }
    for n in nameless {
        if let Some(free) = (1..1000).map(&name).find(|i| !used.contains(i)) {
            used.push(free.clone());
            items[n].2 = free;
        }
    }
}

/// The timeline line for one item of a post.
fn post_item_event(k: u32, url: &str, index: &str, r: &omni_core::models::Enqueued) -> String {
    use omni_core::models::Enqueued;
    match r {
        Enqueued::Created { id } => format!("Video {k} of this post queued as {index} (job #{id}): {url}"),
        Enqueued::DuplicateActive { existing_id } | Enqueued::DuplicateRecent { existing_id } => {
            format!("Video {k} of this post is already job #{existing_id}: {url}")
        }
    }
}

/// The post behind `job` holds more videos than the job's own (P18.29): queue
/// `others`, each with its place in the post ([`plan_post_items`]), as their own
/// jobs (children of this one, through
/// [`omni_core::repository::Repository::enqueue`] and its dedup), and rename this
/// job `1` → `1A`. Items among `queued` (this job's children) are never queued
/// again. Returns the item URLs of the post, queued now or before, so this
/// job's own extraction never takes one of them.
///
/// Best effort: a failure here is logged and never stops this job's own video.
pub fn queue_post_items(
    repo: &omni_core::repository::Repository,
    owner: &str,
    job: &mut omni_core::models::Job,
    others: &[(u32, String)],
    queued: &[String],
) -> Vec<String> {
    let job_id = job.id;
    match repo.owns_lease(job_id, owner) {
        Ok(true) => {}
        Ok(false) => {
            tracing::warn!("Job #{job_id}: no longer ours; not queuing the post's other videos");
            return Vec::new();
        }
        Err(e) => {
            tracing::warn!("Job #{job_id}: lease check failed, not queuing the post's other videos: {e:#}");
            return Vec::new();
        }
    }
    let max = job.max_videos.filter(|n| *n > 0).map(|n| n as usize);
    let count = others.len() as u32 + 1;
    let mut plan = plan_post_items(&job.index_str, others, max, &[]);
    let planned: Vec<String> = plan.items.iter().map(|(_, u, _)| u.clone()).collect();
    if planned.is_empty() {
        return Vec::new();
    }
    match repo.jobs_with_children(job_id) {
        Ok(jobs) => {
            let children: Vec<(String, String)> =
                jobs.into_iter().filter(|j| j.parent_job_id == Some(job_id)).map(|j| (j.url, j.index_str)).collect();
            keep_names_apart(&mut plan.items, &job.index_str, &children);
        }
        Err(e) => tracing::warn!("Job #{job_id}: could not read the names of the videos already queued: {e:#}"),
    }
    let keys: Vec<String> = queued.iter().map(|u| facts_key(u)).collect();

    if plan.primary_index != job.index_str {
        if let Some(slug) = house_slug(&job.slug, &job.index_str, &job.journalist, &job.keyword, &plan.primary_index) {
            match repo.rename_leased_job(job_id, owner, &plan.primary_index, &slug) {
                Ok(true) => {
                    job.index_str = plan.primary_index.clone();
                    job.slug = slug;
                }
                Ok(false) => tracing::warn!("Job #{job_id}: lease lost before the rename to {}", plan.primary_index),
                Err(e) => tracing::warn!("Job #{job_id}: rename failed: {e:#}"),
            }
        }
    }

    let names: Vec<&str> = plan.items.iter().map(|(_, _, i)| i.as_str()).collect();
    // The first may be another job's (P25.3).
    let mine = if others.first().is_some_and(|(k, _)| *k == 1) { "one of them" } else { "the first" };
    let line = format!("The post holds {count} videos; this job downloads {mine}, the others are queued as {}", names.join(", "));
    tracing::info!("Job #{job_id}: {line}");
    let _ = repo.record_event(job_id, "INFO", Some(omni_core::models::JobStage::Extract), &line);
    if plan.over_cap > 0 {
        let line = format!("The post holds {count} videos; only the first {} are queued", count - plan.over_cap);
        tracing::info!("Job #{job_id}: {line}");
        let _ = repo.record_event(job_id, "INFO", Some(omni_core::models::JobStage::Extract), &line);
    }

    for (k, url, index) in &plan.items {
        // An earlier attempt's item, whatever state it ended in, is not queued again.
        if keys.contains(&facts_key(url)) {
            continue;
        }
        let mut item = omni_core::models::NewJob::new(url.clone(), omni_core::slug::compose(index, &job.journalist, &job.keyword), job.journalist.clone());
        item.keyword = job.keyword.clone();
        item.keyword_source = None;
        item.index_str = index.clone();
        item.priority = job.priority;
        item.email_source = job.email_source.clone();
        item.email_message_id = job.email_message_id.clone();
        item.submitted_by_user_id = job.submitted_by_user_id;
        item.extraction_method = None;
        item.group_code = job.group_code.clone();
        item.max_videos = None;
        item.parent_job_id = Some(job_id);
        item.notes = Some(format!("Video {k} of the post of job #{job_id}"));
        match repo.enqueue(&item, omni_core::repository::DEFAULT_DEDUP_WINDOW_HOURS) {
            Ok(r) => {
                // The log gets host and path only (no fragment); the job's timeline keeps the address.
                tracing::info!("Job #{job_id}: {}", post_item_event(*k, &omni_core::cookies::host_and_path(url), index, &r));
                let _ = repo.record_event(job_id, "INFO", Some(omni_core::models::JobStage::Extract), &post_item_event(*k, url, index, &r));
            }
            Err(e) => tracing::warn!("Job #{job_id}: could not queue video {k} of the post {}: {e:#}", omni_core::cookies::host_and_path(url)),
        }
    }
    planned
}

/// The offered list stored on a job (`queue.candidates_json`).
fn stored_offers(repo: &omni_core::repository::Repository, job_id: i64) -> Vec<Offered> {
    match repo.get_job(job_id) {
        Ok(Some(j)) => j.candidates_json.as_deref().and_then(|t| serde_json::from_str(t).ok()).unwrap_or_default(),
        _ => Vec::new(),
    }
}

/// The index a job had before it was split into `1A`, `1B`, ...: its leading number, else itself.
fn base_index(index: &str) -> String {
    let digits: String = index.chars().take_while(|c| c.is_ascii_digit()).collect();
    if digits.is_empty() { index.to_string() } else { digits }
}

/// Give a stored offer a new index when it equals one the job's plan now uses (the primary's, or a
/// sibling's about to be queued): an earlier look numbered its offers from the same start.
fn renumber_offers(repo: &omni_core::repository::Repository, job_id: i64, index: &str, taken: &[String]) {
    let mut list = stored_offers(repo, job_id);
    // An offer MCR already queued keeps its label: its child job carries that index.
    let movable = |o: &Offered| o.queued_job_id.is_none() && taken.contains(&o.index_str);
    if !list.iter().any(movable) {
        return;
    }
    let base = base_index(index);
    let (_, name) = suffixer(&base);
    let mut used: Vec<String> = taken.to_vec();
    used.extend(list.iter().map(|o| o.index_str.clone()));
    if let Ok(jobs) = repo.jobs_with_children(job_id) {
        used.extend(jobs.iter().map(|j| j.index_str.clone()));
    }
    for o in list.iter_mut().filter(|o| movable(o)) {
        if let Some(free) = (1..1000).map(&name).find(|n| !used.contains(n)) {
            used.push(free.clone());
            o.index_str = free;
        }
    }
    if let Ok(json) = serde_json::to_string(&list) {
        let _ = repo.set_candidates(job_id, Some(&json));
    }
}

/// Take from the job's offered list what is now the job's own video or a queued sibling (a retry
/// where an old offer became the primary must not leave it clickable).
fn drop_offers(repo: &omni_core::repository::Repository, job_id: i64, urls: &[String]) {
    let list = stored_offers(repo, job_id);
    let keys: Vec<String> = urls.iter().map(|u| omni_core::urlnorm::normalize(u)).collect();
    let kept: Vec<&Offered> = list.iter().filter(|o| !keys.contains(&omni_core::urlnorm::normalize(&o.url))).collect();
    if kept.len() == list.len() {
        return;
    }
    let json = if kept.is_empty() { None } else { serde_json::to_string(&kept).ok() };
    let _ = repo.set_candidates(job_id, json.as_deref());
}

/// Add `new` to the job's offered list: the list kept, an address already in it (compared as
/// dedup keys) not added again, at most [`MAX_OFFERED`] in all. Returns the entries actually added.
fn merge_offers(repo: &omni_core::repository::Repository, job_id: i64, new: &[Offered]) -> Vec<Offered> {
    let mut list = stored_offers(repo, job_id);
    // Indexes already taken: by stored offers, by the job and by its queued siblings. Two paths number
    // their offers from the same start, so an incoming one whose index is taken gets the next free one.
    let mut used: Vec<String> = list.iter().map(|o| o.index_str.clone()).collect();
    let mut base = String::new();
    if let Ok(jobs) = repo.jobs_with_children(job_id) {
        used.extend(jobs.iter().map(|j| j.index_str.clone()));
        base = jobs.iter().find(|j| j.id == job_id).map(|j| base_index(&j.index_str)).unwrap_or_default();
    }
    let mut added = Vec::new();
    for o in new {
        let key = omni_core::urlnorm::normalize(&o.url);
        if list.len() >= MAX_OFFERED || list.iter().any(|e| omni_core::urlnorm::normalize(&e.url) == key) {
            continue;
        }
        let mut o = o.clone();
        if used.contains(&o.index_str) && !base.is_empty() {
            let (_, name) = suffixer(&base);
            if let Some(free) = (1..1000).map(&name).find(|n| !used.contains(n)) {
                o.index_str = free;
            }
        }
        used.push(o.index_str.clone());
        list.push(o.clone());
        added.push(o);
    }
    if !added.is_empty() {
        match serde_json::to_string(&list) {
            Ok(json) => {
                let _ = repo.set_candidates(job_id, Some(&json));
            }
            Err(e) => tracing::warn!("Job #{job_id}: could not store offered videos: {e}"),
        }
    }
    added
}

/// The timeline line for a video the site shows on its other articles too (P3.16).
pub fn site_wide_line(url: &str, other_articles: usize) -> String {
    format!("Video not taken, shown on {other_articles} other articles of this site this week: {url}")
}

/// Offer to MCR the videos this page shares with other articles of its site
/// (site furniture, P3.16): never the job's video and never queued. Each is
/// added to the job's offered list (after what the article's own siblings left
/// there, none twice, at most [`MAX_OFFERED`]) with a WARN event saying on how
/// many other articles it was seen. A video already offered (by an earlier look
/// or retry) is neither added nor said again. Best effort, like [`queue_article_siblings`].
pub fn offer_site_wide(repo: &omni_core::repository::Repository, job: &omni_core::models::Job, furniture: &[omni_core::site_videos::Furniture]) {
    if furniture.is_empty() {
        return;
    }
    let job_id = job.id;
    // What was queued as this job's sibling, or is the job's own video, is not offered.
    let children: Vec<String> = repo.jobs_with_children(job_id).map(|j| j.into_iter().map(|c| c.url).collect()).unwrap_or_default();
    drop_offers(repo, job_id, &children);
    let existing = stored_offers(repo, job_id);
    let queued = repo.jobs_with_children(job_id).map(|j| j.len().saturating_sub(1)).unwrap_or(0);
    let base = base_index(&job.index_str);
    let (_, name) = suffixer(&base);
    let mut new: Vec<Offered> = Vec::new();
    for f in furniture {
        let key = omni_core::urlnorm::normalize(&f.url);
        let queued_already = children.iter().any(|c| omni_core::urlnorm::normalize(c) == key);
        if queued_already || existing.iter().any(|o| omni_core::urlnorm::normalize(&o.url) == key) {
            continue;
        }
        new.push(Offered { url: f.url.clone(), index_str: name(queued + existing.len() + new.len() + 1), queued_job_id: None, confidence: None, why: None });
    }
    for o in merge_offers(repo, job_id, &new) {
        let others = furniture.iter().find(|f| f.url == o.url).map(|f| f.other_articles).unwrap_or(1);
        tracing::info!("Job #{job_id}: {}", site_wide_line(&omni_core::cookies::host_and_path(&o.url), others));
        let _ = repo.record_event(job_id, "WARN", Some(omni_core::models::JobStage::Extract), &site_wide_line(&o.url, others));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// P18.29: the other videos of a post, their names, the cap and the retry.
    #[test]
    fn a_post_with_several_videos_plans_one_item_per_other_video() {
        let post = "https://x.com/i/status/1900000000000000001";
        let item = |k: u32| format!("{post}#omni-item={k}");
        let p = plan_post_items("1", &x_post_others(post, 3), None, &[]);
        assert_eq!(p.primary_index, "1A");
        assert_eq!(p.items, vec![(2, item(2), "1B".to_string()), (3, item(3), "1C".to_string())]);
        assert_eq!(p.over_cap, 0);

        let one = plan_post_items("1", &x_post_others(post, 1), None, &[]);
        assert_eq!((one.primary_index.as_str(), one.items.len(), one.over_cap), ("1", 0, 0), "one video: as before");
        // Two videos and two photos: yt-dlp counts the videos only.
        assert_eq!(plan_post_items("1", &x_post_others(post, 2), None, &[]).items, vec![(2, item(2), "1B".to_string())]);

        let many = plan_post_items("1", &x_post_others(post, 15), None, &[]);
        assert_eq!(many.items.iter().map(|(k, _, _)| *k).collect::<Vec<_>>(), (2..=10).collect::<Vec<_>>());
        assert_eq!(many.items.last().unwrap().2, "1J");
        assert_eq!(many.over_cap, 5);

        let asked = plan_post_items("1", &x_post_others(post, 3), Some(2), &[]);
        assert_eq!(asked.items, vec![(2, item(2), "1B".to_string())], "the journalist's count caps it");
        assert_eq!(asked.over_cap, 1);
        assert!(plan_post_items("1", &x_post_others(post, 3), Some(1), &[]).items.is_empty());

        let retry = plan_post_items("1A", &x_post_others(post, 3), None, &[]);
        assert_eq!(retry.primary_index, "1A", "a retry keeps its name");
        assert_eq!(retry.items, p.items, "and its items theirs");

        let left = plan_post_items("1A", &x_post_others(post, 3), None, &[item(2)]);
        assert_eq!(left.items, vec![(3, item(3), "1C".to_string())], "an item queued before is not planned again");

        let named = plan_post_items("3B", &x_post_others(post, 3), None, &[]);
        assert_eq!(named.primary_index, "3B", "a lettered index keeps its name");
        assert_eq!(named.items.iter().map(|(_, _, i)| i.as_str()).collect::<Vec<_>>(), ["3B2", "3B3"]);
    }

    /// P25.2: an album whose first video is item 3 (photos before it): this job
    /// takes item 3, and the names follow the videos, not their places.
    #[test]
    fn an_albums_other_videos_are_named_in_order_whatever_their_places() {
        let item = |k: u32| format!("https://www.instagram.com/p/AbCdEfGhIj1#omni-item={k}");
        let others = |ks: &[u32]| ks.iter().map(|k| (*k, item(*k))).collect::<Vec<_>>();
        let p = plan_post_items("1", &others(&[7]), None, &[]);
        assert_eq!((p.primary_index.as_str(), p.over_cap), ("1A", 0));
        assert_eq!(p.items, vec![(7, item(7), "1B".to_string())]);

        let retry = plan_post_items("1A", &others(&[7, 9]), None, &[item(7)]);
        assert_eq!(retry.items, vec![(9, item(9), "1C".to_string())], "an item queued before keeps its letter");

        // The cap counts videos, not places.
        let many = plan_post_items("1", &others(&(2..=20).collect::<Vec<_>>()), None, &[]);
        assert_eq!((many.items.len(), many.over_cap), (9, 10));
        let far = plan_post_items("1", &others(&[18, 19, 20]), None, &[]);
        assert_eq!(far.items.iter().map(|(k, _, i)| (*k, i.as_str())).collect::<Vec<_>>(), [(18, "1B"), (19, "1C"), (20, "1D")]);
    }

    /// P25.3: a retry that sees a video the first attempt did not: the children keep their
    /// names, the new video gets a free one, and with nothing in the way nothing changes.
    #[test]
    fn a_posts_item_never_gets_the_name_of_a_child() {
        let url = |k: u32| format!("https://www.facebook.com/watch?v={k}");
        let names = |index: &str, children: &[(u32, &str)]| -> Vec<String> {
            let others: Vec<(u32, String)> = (2..=4).map(|k| (k, url(k))).collect();
            let children: Vec<(String, String)> = children.iter().map(|(k, i)| (url(*k), i.to_string())).collect();
            let mut items = plan_post_items(index, &others, None, &[]).items;
            keep_names_apart(&mut items, index, &children);
            items.into_iter().map(|(_, _, i)| i).collect()
        };
        assert_eq!(names("1", &[]), ["1B", "1C", "1D"]);
        assert_eq!(names("1A", &[(2, "1B"), (4, "1D")]), ["1B", "1C", "1D"]);
        assert_eq!(names("1A", &[(3, "1B")]), ["1C", "1B", "1D"]);
        assert_eq!(names("1A", &[(4, "1B")]), ["1D", "1C", "1B"]);
        assert_eq!(names("3B", &[(3, "3B2")]), ["3B3", "3B2", "3B4"]);
        // A child given another link since keeps its name too.
        assert_eq!(names("1A", &[(9, "1C")]), ["1B", "1E", "1D"]);
    }

    fn s(v: &[&str]) -> Vec<String> {
        v.iter().map(|x| x.to_string()).collect()
    }

    const X1: &str = "https://x.com/i/status/1";
    const X2: &str = "https://x.com/i/status/2";
    const X3: &str = "https://x.com/i/status/3";
    const ARTICLE: &str = "https://www.portal.gr/article/1";

    #[test]
    fn three_platform_videos_become_1a_1b_1c() {
        // The newsbomb.gr case: three X posts in one article.
        let p = plan_article_videos(ARTICLE, X1, &s(&[X1, X2, X3]), "1");
        assert_eq!(p.primary_index, "1A");
        assert_eq!(p.siblings, vec![(X2.to_string(), "1B".to_string()), (X3.to_string(), "1C".to_string())]);
        assert!(p.offered.is_empty());
    }

    #[test]
    fn the_primary_under_another_address_is_not_queued_again() {
        // news247, 2026-10-07: the embed said ".../visegrad24/status/N", a
        // link on the page ".../i/status/N"; the second became a sibling job
        // downloading the primary's own post again.
        let embed = "https://x.com/visegrad24/status/1";
        let p = plan_article_videos(ARTICLE, embed, &s(&[embed, X2, X1]), "1");
        assert_eq!(p.siblings, vec![(X2.to_string(), "1B".to_string())]);
        // ...and two addresses of one sibling are one sibling.
        let p = plan_article_videos(ARTICLE, X1, &s(&[X1, X2, "https://twitter.com/someone/status/2?s=20"]), "1");
        assert_eq!(p.siblings.len(), 1, "{:?}", p.siblings);
    }

    #[test]
    fn raw_streams_are_offered_not_queued() {
        let raw = "https://cdn.portal.gr/video/master.m3u8";
        let p = plan_article_videos(ARTICLE, X1, &s(&[X1, raw, X2]), "2");
        assert_eq!(p.primary_index, "2A");
        assert_eq!(p.siblings, vec![(X2.to_string(), "2B".to_string())]);
        assert_eq!(p.offered, vec![offer(raw, "2C", 40, "placement_unknown")]);
    }

    #[test]
    fn a_single_video_changes_nothing() {
        let p = plan_article_videos(ARTICLE, X1, &s(&[X1]), "1");
        assert_eq!(p.primary_index, "1");
        assert!(p.siblings.is_empty() && p.offered.is_empty());
        // Only raw extras: offered, and the primary keeps its plain index.
        let p = plan_article_videos(ARTICLE, X1, &s(&[X1, "https://cdn.portal.gr/a.mp4"]), "1");
        assert_eq!(p.primary_index, "1");
        assert_eq!(p.offered[0].index_str, "1B");
    }

    #[test]
    fn a_listicle_is_capped_and_the_rest_offered() {
        // No placement facts (unknown placement): the default cap of 5 holds.
        let many: Vec<String> = (1..=9).map(|i| format!("https://x.com/i/status/{i}")).collect();
        let p = plan_article_videos(ARTICLE, &many[0], &many, "1");
        assert_eq!(p.siblings.len(), MAX_AUTO_SIBLINGS);
        assert_eq!(p.offered.len(), 9 - 1 - MAX_AUTO_SIBLINGS);
        assert_eq!(p.siblings.last().unwrap().1, "1F");
        assert_eq!(p.offered[0].index_str, "1G");
    }

    #[test]
    fn an_index_that_already_has_a_letter_gets_numbers() {
        let p = plan_article_videos(ARTICLE, X1, &s(&[X1, X2]), "3B");
        assert_eq!(p.primary_index, "3B");
        assert_eq!(p.siblings[0].1, "3B2");
    }

    #[test]
    fn duplicates_and_the_primary_itself_are_not_repeated() {
        let p = plan_article_videos(ARTICLE, X1, &s(&[X1, X2, X2, X1]), "1");
        assert_eq!(p.siblings.len(), 1);
    }

    #[test]
    fn a_post_page_is_not_an_article() {
        // Sniffing an X post whose yt-dlp fetch failed: the page also shows
        // the post itself under its author's handle and two replies. None of
        // them is another video of the submission (trial run 2026-09-25).
        let page = "https://x.com/i/status/1900000000000000010";
        let seen = s(&[
            "https://x.com/NewsDeskOne/status/1900000000000000010",
            "https://x.com/SomeReader/status/1900000000000000011",
            "https://x.com/OtherReader/status/1900000000000000012",
        ]);
        let p = plan_article_videos(page, "https://video.twimg.com/amplify_video/1/pl/master.m3u8", &seen, "1B");
        assert_eq!(p.primary_index, "1B");
        assert!(p.siblings.is_empty(), "{:?}", p.siblings);
        assert!(p.offered.is_empty(), "{:?}", p.offered);
    }

    #[test]
    fn a_sibling_already_queued_is_not_reported_as_queued_again() {
        use omni_core::models::Enqueued;
        let fresh = sibling_event(X2, "1B", &Enqueued::Created { id: 7 });
        assert_eq!(fresh, format!("Another video in this article queued as 1B (job #7): {X2}"));
        let again = sibling_event(X2, "1A2", &Enqueued::DuplicateActive { existing_id: 7 });
        assert!(!again.contains("queued as") && again.contains("job #7"), "{again}");
    }

    /// iefimerida.gr, 2026-10-05: "ΓΙΑ ΠΛΑΝΑ: 2 ΠΡΩΤΑ ΒΙΝΤΕΟ" on an article with
    /// four Streamable videos. All four were delivered.
    #[test]
    fn the_first_n_asked_for_are_queued_and_the_rest_offered() {
        let v: Vec<String> = (1..=4).map(|i| format!("https://streamable.com/v{i}")).collect();
        let p = plan_article_videos_limited(ARTICLE, &v[0], &v, "8", Some(2));
        assert_eq!(p.primary_index, "8A");
        assert_eq!(p.siblings, vec![(v[1].clone(), "8B".to_string())]);
        let offered: Vec<(&str, &str)> = p.offered.iter().map(|o| (o.url.as_str(), o.index_str.as_str())).collect();
        assert_eq!(offered, vec![(v[2].as_str(), "8C"), (v[3].as_str(), "8D")]);

        // Only the first: the job keeps its plain number, the rest offered.
        let p = plan_article_videos_limited(ARTICLE, &v[0], &v, "8", Some(1));
        assert_eq!(p.primary_index, "8");
        assert!(p.siblings.is_empty());
        assert_eq!(p.offered.len(), 3);

        // A raw stream the journalist counted is queued, not just offered.
        let raw = "https://cdn.portal.gr/video/master.m3u8";
        let p = plan_article_videos_limited(ARTICLE, X1, &s(&[X1, raw, X2]), "2", Some(2));
        assert_eq!(p.siblings, vec![(raw.to_string(), "2B".to_string())]);

        // More asked for than found: everything is queued, nothing offered.
        let p = plan_article_videos_limited(ARTICLE, X1, &s(&[X1, X2]), "1", Some(5));
        assert_eq!(p.siblings.len(), 1);
        assert!(p.offered.is_empty());
    }

    /// One video often has two addresses on its page (the list of its levels and one level, a stream
    /// and a file). The second never fills a journalist's count: the video would air twice (P26.2).
    #[test]
    fn a_count_is_never_filled_with_another_address_of_a_chosen_video() {
        let (one, level) = ("https://cdn.portal.gr/one.mp4/playlist.m3u8", "https://cdn.portal.gr/one.mp4/chunklist_w17.m3u8");
        let (two, file) = ("https://cdn.portal.gr/two.mp4/playlist.m3u8", "https://cdn.portal.gr/files/ab12.mp4");
        let secs = |d: f64| VideoFacts { duration_secs: Some(d), ..Default::default() };
        let known = facts(&[(one, secs(40.0)), (level, secs(40.0)), (two, secs(75.0)), (file, secs(40.4))]);
        let plan = |all: &[&str], count: usize, f: &Facts| plan_article_videos_facts(ARTICLE, all[0], &s(all), "1", Some(count), f);

        // Their lengths tell a second address from a second video.
        for (again, count) in [(level, 2), (level, 3), (level, 9), (file, 2)] {
            let p = plan(&[one, again, two], count, &known);
            assert_eq!(p.siblings, vec![(two.to_string(), "1B".to_string())], "{again} {count}");
            assert_eq!(p.offered, vec![offer(again, "1C", 0, "same_video")], "{again} {count}");
        }
        // No length could be read: one more list of the same site is offered, a post is still another video.
        let p = plan(&[one, level, X2], 2, &Facts::new());
        assert_eq!(p.siblings, vec![(X2.to_string(), "1B".to_string())]);
        assert_eq!(p.offered, vec![offer(level, "1C", 0, "same_video")]);
        // Nor does an address that is gone.
        let p = plan(&[one, file, X2], 2, &facts(&[(file, VideoFacts { gone: true, ..Default::default() })]));
        assert_eq!(p.siblings, vec![(X2.to_string(), "1B".to_string())]);
        assert_eq!(p.offered.iter().map(|o| o.url.as_str()).collect::<Vec<_>>(), [file]);
        // Two files of one site with names of their own are two videos, as before.
        let p = plan(&["https://cdn.portal.gr/v/one.mp4", "https://cdn.portal.gr/v/two.mp4"], 2, &Facts::new());
        assert_eq!((p.siblings.len(), p.offered.len()), (1, 0));
    }

    /// With a count the lengths of the page's own streams are asked, not for "the first" alone and
    /// not of one outside the article (P26.2).
    #[test]
    fn a_count_asks_the_lengths_of_the_pages_streams() {
        let (one, two, rail) = ("https://cdn.portal.gr/one/master.m3u8", "https://cdn.portal.gr/two/master.m3u8", "https://cdn.portal.gr/rail/master.m3u8");
        let f = facts(&[(rail, VideoFacts { in_article: Some(false), ..Default::default() })]);
        let ask = |count| players_to_ask(ARTICLE, one, &s(&[one, X2, two, rail]), count, &f);
        assert_eq!(ask(Some(2)), s(&[two]));
        assert!(ask(Some(1)).is_empty());
        assert!(ask(None).is_empty(), "without a count only a player of the article is asked");
    }

    fn offer(url: &str, index: &str, score: u8, why: &str) -> Offered {
        Offered { url: url.into(), index_str: index.into(), queued_job_id: None, confidence: Some(score), why: Some(why.into()) }
    }

    fn facts(v: &[(&str, VideoFacts)]) -> Facts {
        v.iter().map(|(u, f)| (facts_key(u), *f)).collect()
    }

    fn plan_with(f: &Facts, all: &[&str]) -> ArticlePlan {
        plan_article_videos_facts(ARTICLE, all[0], &s(all), "1", None, f)
    }

    #[test]
    fn a_sibling_longer_than_ten_minutes_is_offered_exactly_ten_is_queued() {
        let long = VideoFacts { duration_secs: Some(601.0), ..Default::default() };
        let edge = VideoFacts { duration_secs: Some(600.0), ..Default::default() };
        let p = plan_with(&facts(&[(X2, long), (X3, edge)]), &[X1, X2, X3]);
        assert_eq!(p.siblings, vec![(X3.to_string(), "1B".to_string())], "{p:?}");
        assert_eq!(p.offered, vec![offer(X2, "1C", 40, "too_long")]);
        assert_eq!(p.primary_index, "1A");
    }

    #[test]
    fn an_unknown_duration_queues_as_before_and_a_live_stream_is_offered() {
        let p = plan_with(&facts(&[(X2, VideoFacts::default())]), &[X1, X2]);
        assert_eq!(p.siblings.len(), 1);
        let live = VideoFacts { live: true, ..Default::default() };
        let p = plan_with(&facts(&[(X2, live)]), &[X1, X2]);
        assert!(p.siblings.is_empty() && p.offered.len() == 1, "{p:?}");
    }

    #[test]
    fn a_sibling_outside_the_article_or_a_contextual_playlist_is_offered() {
        let outside = VideoFacts { in_article: Some(false), ..Default::default() };
        let inside = VideoFacts { in_article: Some(true), ..Default::default() };
        let ctx = VideoFacts { in_article: Some(true), contextual: true, ..Default::default() };
        let glomex = "https://player.glomex.com/integration/1/iframe-player.html?playlistId=cl-abc";
        let p = plan_with(&facts(&[(X2, outside), (X3, inside), (glomex, ctx)]), &[X1, X2, X3, glomex]);
        assert_eq!(p.siblings, vec![(X3.to_string(), "1B".to_string())], "{p:?}");
        let offered: Vec<&str> = p.offered.iter().map(|o| o.url.as_str()).collect();
        assert_eq!(offered, vec![X2, glomex]);
        // Unknown placement is not "outside": queued as before. A glomex
        // player is not a platform post and is only ever offered.
        let p = plan_with(&Facts::new(), &[X1, X2, glomex]);
        assert_eq!(p.siblings, vec![(X2.to_string(), "1B".to_string())]);
        assert_eq!(p.offered.len(), 1);
    }

    #[test]
    fn facts_match_one_video_under_another_address() {
        let long = VideoFacts { duration_secs: Some(4200.0), ..Default::default() };
        let p = plan_with(&facts(&[("https://twitter.com/someone/status/2?s=20", long)]), &[X1, X2]);
        assert!(p.siblings.is_empty() && p.offered.len() == 1, "{p:?}");
    }

    #[test]
    fn a_count_is_filled_only_from_the_articles_own_videos() {
        let outside = VideoFacts { in_article: Some(false), ..Default::default() };
        let long = VideoFacts { duration_secs: Some(4200.0), ..Default::default() };
        // The widget's video is listed second but is not one of "the first 2";
        // a long video the journalist counted is still queued.
        let f = facts(&[(X2, outside), (X3, long)]);
        let p = plan_article_videos_facts(ARTICLE, X1, &s(&[X1, X2, X3]), "1", Some(2), &f);
        assert_eq!(p.siblings, vec![(X3.to_string(), "1B".to_string())], "{p:?}");
        assert_eq!(p.offered.iter().map(|o| o.url.as_str()).collect::<Vec<_>>(), vec![X2]);

        // The waiter page with a count of 2: the contextual playlist and the
        // header-navigation show are offered, never queued, though the page
        // has no other video to fill the count with.
        let glomex = "https://player.glomex.com/integration/1/iframe-player.html?playlistId=cl-abc";
        let ctx = VideoFacts { contextual: true, ..Default::default() };
        let f = facts(&[(glomex, ctx), (X2, outside)]);
        let p = plan_article_videos_facts(ARTICLE, X1, &s(&[X1, glomex, X2]), "1", Some(2), &f);
        assert!(p.siblings.is_empty(), "{p:?}");
        assert_eq!(p.primary_index, "1");
        assert_eq!(p.offered.iter().map(|o| o.url.as_str()).collect::<Vec<_>>(), vec![glomex, X2]);

        // A count larger than the page's own videos is not made up from the others.
        let p = plan_article_videos_facts(ARTICLE, X1, &s(&[X1, X3, X2]), "1", Some(3), &facts(&[(X2, outside)]));
        assert_eq!(p.siblings, vec![(X3.to_string(), "1B".to_string())], "{p:?}");
        assert_eq!(p.offered.len(), 1);
    }

    #[test]
    fn placement_facts_are_found_by_the_address_the_planner_uses() {
        let f = facts_from_placement([("https://twitter.com/someone/status/2?s=20", Some(false), false), (X3, Some(true), false)]);
        let p = plan_with(&f, &[X1, X2, X3]);
        assert_eq!(p.siblings, vec![(X3.to_string(), "1B".to_string())], "{p:?}");
        assert_eq!(p.offered[0].url, X2);
        // The control: facts under a key that is not this video's change nothing.
        let wrong = facts_from_placement([("https://x.com/i/status/999", Some(false), false)]);
        assert_eq!(plan_with(&wrong, &[X1, X2, X3]).siblings.len(), 2);
    }

    #[tokio::test]
    async fn a_held_sibling_is_replaced_by_the_next_and_that_one_is_probed_too() {
        let urls: Vec<String> = (1..=8).map(|i| format!("https://x.com/i/status/{i}")).collect();
        let long = urls[1].clone();
        let asked = std::cell::RefCell::new(Vec::<String>::new());
        let mut f = Facts::new();
        probe_siblings(ARTICLE, &urls[0], &urls, "1", None, &mut f, |u| {
            asked.borrow_mut().push(u.clone());
            let answer = if u == long { Probed { duration_secs: Some(4200.0), live: false } } else { Probed { duration_secs: Some(30.0), live: false } };
            async move { Some(answer) }
        })
        .await;
        // Unknown placement, so the cap of 5: 5 siblings at first (2..=6);
        // #2 is long, so #7 is promoted and asked: 6 probes.
        assert_eq!(asked.borrow().len(), MAX_AUTO_SIBLINGS + 1, "{:?}", asked.borrow());
        assert!(asked.borrow().contains(&urls[6]));
        assert!(!asked.borrow().contains(&urls[7]), "#8 stays an overflow offer, unasked");
        let p = plan_article_videos_facts(ARTICLE, &urls[0], &urls, "1", None, &f);
        assert!(p.siblings.iter().all(|(u, _)| *u != long) && p.siblings.len() == MAX_AUTO_SIBLINGS, "{p:?}");
    }

    fn posts(n: usize) -> Vec<String> {
        (1..=n).map(|i| format!("https://x.com/i/status/{i}")).collect()
    }

    const INSIDE: VideoFacts = VideoFacts { in_article: Some(true), contextual: false, link: false, embedded: true, elsewhere: false, near_ads: false, duration_secs: None, live: false, gone: false };

    fn all_inside(urls: &[String]) -> Facts {
        urls.iter().map(|u| (facts_key(u), INSIDE)).collect()
    }

    /// iefimerida, live replay 2026-11-25: nine videos in the article's body;
    /// the cap of 5 left three Instagram reels only offered.
    #[test]
    fn nine_videos_inside_the_article_are_all_queued() {
        let v = posts(9);
        let p = plan_article_videos_facts(ARTICLE, &v[0], &v, "1", None, &all_inside(&v));
        let queued: Vec<&str> = p.siblings.iter().map(|(u, _)| u.as_str()).collect();
        assert_eq!(queued, v[1..].iter().map(String::as_str).collect::<Vec<_>>(), "{p:?}");
        assert_eq!(p.siblings.last().unwrap().1, "1I");
        assert_eq!(p.primary_index, "1A");
        assert!(p.offered.is_empty(), "{p:?}");
    }

    #[test]
    fn videos_inside_the_article_are_capped_at_ten() {
        let v = posts(15);
        let p = plan_article_videos_facts(ARTICLE, &v[0], &v, "1", None, &all_inside(&v));
        assert_eq!(p.siblings.len(), MAX_AUTO_SIBLINGS_IN_ARTICLE);
        assert_eq!(p.siblings.iter().map(|(u, _)| u.clone()).collect::<Vec<_>>(), v[1..=10].to_vec());
        let offered: Vec<&str> = p.offered.iter().map(|o| o.url.as_str()).collect();
        assert_eq!(offered, v[11..].iter().map(String::as_str).collect::<Vec<_>>());
        assert_eq!(p.offered[0].index_str, "1L");
    }

    #[test]
    fn unknown_placement_keeps_the_cap_of_five() {
        let v = posts(9);
        let unknown: Facts = v.iter().map(|u| (facts_key(u), VideoFacts::default())).collect();
        let p = plan_article_videos_facts(ARTICLE, &v[0], &v, "1", None, &unknown);
        assert_eq!(p.siblings.iter().map(|(u, _)| u.clone()).collect::<Vec<_>>(), v[1..=5].to_vec());
        assert_eq!(p.offered.iter().map(|o| o.url.clone()).collect::<Vec<_>>(), v[6..].to_vec());
    }

    #[test]
    fn unknown_placement_stops_at_five_confirmed_go_on_to_ten() {
        let v = posts(9);
        // After the primary: [in, None, in, None, None, None, in, in].
        let placement = [Some(true), None, Some(true), None, None, None, Some(true), Some(true)];
        let f: Facts = v[1..]
            .iter()
            .zip(placement)
            .map(|(u, in_article)| (facts_key(u), VideoFacts { in_article, ..Default::default() }))
            .collect();
        let p = plan_article_videos_facts(ARTICLE, &v[0], &v, "1", None, &f);
        let queued: Vec<(&str, &str)> = p.siblings.iter().map(|(u, i)| (u.as_str(), i.as_str())).collect();
        assert_eq!(
            queued,
            vec![
                (v[1].as_str(), "1B"),
                (v[2].as_str(), "1C"),
                (v[3].as_str(), "1D"),
                (v[4].as_str(), "1E"),
                (v[5].as_str(), "1F"),
                (v[7].as_str(), "1G"),
                (v[8].as_str(), "1H"),
            ],
            "{p:?}"
        );
        // The sixth unknown one came after 5 siblings: offered.
        assert_eq!(p.offered, vec![offer(&v[6], "1I", 75, "post_unplaced")]);
    }

    #[test]
    fn a_held_video_is_offered_even_with_room_under_the_larger_cap() {
        let v = posts(6);
        let mut f = all_inside(&v);
        f.insert(facts_key(&v[1]), VideoFacts { in_article: Some(false), ..Default::default() });
        f.insert(facts_key(&v[2]), VideoFacts { contextual: true, ..INSIDE });
        f.insert(facts_key(&v[3]), VideoFacts { live: true, ..INSIDE });
        f.insert(facts_key(&v[4]), VideoFacts { duration_secs: Some(601.0), ..INSIDE });
        let p = plan_article_videos_facts(ARTICLE, &v[0], &v, "1", None, &f);
        assert_eq!(p.siblings, vec![(v[5].clone(), "1B".to_string())], "{p:?}");
        assert_eq!(p.offered.iter().map(|o| o.url.clone()).collect::<Vec<_>>(), v[1..=4].to_vec());
    }

    /// The site's own player in the article, `secs` long.
    fn own(secs: f64) -> VideoFacts {
        VideoFacts { duration_secs: Some(secs), ..INSIDE }
    }

    /// Owner 2026-12-21: "if a journalist sends an article that contains 3 videos its 99% they want
    /// all the videos from that article". Until then a raw stream was only offered, even inside
    /// the article; now it is queued, in page order, when its length proves it is another video.
    #[test]
    fn a_raw_stream_inside_the_article_is_queued_when_its_length_proves_it_another_video() {
        let raw = "https://cdn.portal.gr/video/master.m3u8";
        let f = facts(&[(X1, own(20.0)), (raw, own(45.0)), (X2, own(31.0))]);
        let p = plan_with(&f, &[X1, raw, X2]);
        assert_eq!(p.siblings, vec![(raw.to_string(), "1B".to_string()), (X2.to_string(), "1C".to_string())], "{p:?}");
        assert!(p.offered.is_empty(), "{p:?}");
        // No length for it: offered, with the reason.
        let p = plan_with(&facts(&[(X1, own(20.0)), (raw, INSIDE), (X2, own(31.0))]), &[X1, raw, X2]);
        assert_eq!(p.siblings, vec![(X2.to_string(), "1B".to_string())], "{p:?}");
        assert_eq!(p.offered, vec![offer(raw, "1C", 55, "length_unknown")]);
    }

    /// Changed by P22.8 B: until then a post as the job's own video held it too.
    #[test]
    fn an_unknown_length_holds_a_raw_stream_back_unless_it_is_a_posts() {
        let raw = "https://cdn.portal.gr/video/b.mp4";
        // The live in.gr article: its own film beside an X and an Instagram post of unknown length.
        let insta = "https://www.instagram.com/p/AbCdEfGhIjK/";
        let p = plan_with(&facts(&[(X1, INSIDE), (insta, INSIDE), (raw, own(11.1))]), &[X1, insta, raw]);
        assert_eq!(p.siblings, vec![(insta.to_string(), "1B".to_string()), (raw.to_string(), "1C".to_string())], "{p:?}");
        // The film's own length must still be known, and long enough.
        for (f, why) in [(INSIDE, "length_unknown"), (own(2.0), "too_short"), (VideoFacts { near_ads: true, ..own(11.1) }, "maybe_ad")] {
            let p = plan_with(&facts(&[(X1, INSIDE), (raw, f)]), &[X1, raw]);
            assert!(p.siblings.is_empty() && p.offered[0].why.as_deref() == Some(why), "{p:?}");
        }
        // The job's own video, no post: its unknown length still holds the film, wherever it is
        // not the other file of the same server.
        for own_video in ["https://cdn.portal.gr/live/master.m3u8", "https://media.portal.gr/video/a.mp4", "https://cdn.portal.gr/player/embed"] {
            let p = plan_with_primary(&facts(&[(own_video, INSIDE), (raw, own(45.0))]), own_video, &[own_video, raw]);
            assert!(p.siblings.is_empty(), "{own_video}: {p:?}");
            assert_eq!(p.offered, vec![offer(raw, "1B", 55, "length_unknown")], "{own_video}");
        }
    }

    fn plan_with_primary(f: &Facts, primary: &str, all: &[&str]) -> ArticlePlan {
        plan_article_videos_facts(ARTICLE, primary, &s(all), "1", None, f)
    }

    /// P22.8 A, the lengths of two live articles (names invented): every film with a player and a
    /// file of its own is queued, as near as their lengths are.
    #[test]
    fn an_articles_own_files_of_near_lengths_are_all_queued() {
        let u = |n: &str| format!("https://www.portal.gr/uploads/2026/10/{n}.mp4");
        let table: [&[(&str, f64)]; 2] = [
            &[("plateia1", 10.17), ("plateia2", 3.67), ("plateia3", 10.33), ("plateia4", 8.89), ("omada-plateia", 21.11), ("plateia-video", 17.35)],
            &[("limani-1", 8.41), ("limani-2", 7.50), ("limani-3", 20.41), ("limani_4", 8.57)],
        ];
        for films in table {
            let all: Vec<String> = films.iter().map(|(n, _)| u(n)).collect();
            let f: Facts = films.iter().map(|(n, d)| (facts_key(&u(n)), own(*d))).collect();
            let p = plan_article_videos_facts(ARTICLE, &all[0], &all, "1", None, &f);
            assert_eq!(p.siblings.iter().map(|(u, _)| u.clone()).collect::<Vec<_>>(), all[1..].to_vec(), "{p:?}");
            assert!(p.offered.is_empty() && p.same.is_empty(), "{p:?}");
            // The length of the job's own file is not needed: the names tell them apart.
            let mut f = f;
            f.insert(facts_key(&all[0]), INSIDE);
            assert_eq!(plan_article_videos_facts(ARTICLE, &all[0], &all, "1", None, &f).siblings.len(), all.len() - 1);
        }
    }

    /// P22.8 A: whatever is not that evidence is compared within a second, as before.
    #[test]
    fn near_lengths_still_hold_every_other_pair() {
        let a = "https://www.portal.gr/uploads/plateia1.mp4";
        let held = |b: &str, fa: VideoFacts, fb: VideoFacts| {
            let p = plan_with_primary(&facts(&[(a, fa), (b, fb)]), a, &[a, b]);
            assert!(p.siblings.len() + p.offered.len() <= 1, "{p:?}");
            p.siblings.is_empty()
        };
        let other = "https://www.portal.gr/uploads/plateia3.mp4";
        assert!(!held(other, own(10.17), own(10.33)));
        // One clip uploaded twice.
        for d in [10.17, 10.19, 10.15, 10.22] {
            assert!(held(other, own(10.17), own(d)), "{d}");
        }
        assert!(!held(other, own(10.17), own(10.23)));
        for b in [
            // Another server, with another name or the same one.
            "https://cdn.portal.gr/uploads/plateia3.mp4",
            "https://cdn.portal.gr/uploads/plateia1.mp4",
            "https://www.portal.gr:8443/uploads/plateia3.mp4",
            // A manifest or a player's page beside the file.
            "https://www.portal.gr/hls/plateia3/master.m3u8",
            "https://www.portal.gr/player/plateia3",
            // The same film in another size, form or folder.
            "https://www.portal.gr/uploads/plateia1_720p.mp4",
            "https://www.portal.gr/uploads/Plateia1-1080p.mp4",
            "https://www.portal.gr/uploads/plateia1.webm",
            "https://www.portal.gr/hd/plateia1.mp4",
        ] {
            assert!(held(b, own(10.17), own(10.33)), "{b}");
        }
        // One of the two is no player inside the article.
        assert!(held(other, VideoFacts { embedded: false, ..own(10.17) }, own(10.33)));
        assert!(held(other, VideoFacts { in_article: None, ..own(10.17) }, own(10.33)));
        assert!(held(other, own(10.17), VideoFacts { embedded: false, ..own(10.33) }));
    }


    #[test]
    fn a_raw_stream_outside_the_article_is_never_queued() {
        let raw = "https://cdn.portal.gr/video/b.mp4";
        let with = |f: VideoFacts| plan_with(&facts(&[(X1, own(20.0)), (raw, f)]), &[X1, raw]);
        for (f, score, why) in [
            (VideoFacts { in_article: Some(false), ..own(45.0) }, 10, "outside_article"),
            (VideoFacts { contextual: true, ..own(45.0) }, 10, "outside_article"),
            (VideoFacts { in_article: None, ..own(45.0) }, 40, "placement_unknown"),
            // A bare network stream, the declared file: no player element shows it.
            (VideoFacts { embedded: false, ..own(45.0) }, 40, "placement_unknown"),
        ] {
            let p = with(f);
            assert!(p.siblings.is_empty(), "{f:?}: {p:?}");
            assert_eq!(p.offered, vec![offer(raw, "1B", score, why)], "{f:?}");
        }
        // In another article's card: not even offered.
        let p = with(VideoFacts { elsewhere: true, ..own(45.0) });
        assert!(p.siblings.is_empty() && p.offered.is_empty(), "{p:?}");
    }

    #[test]
    fn videos_of_one_length_are_one_video_and_never_both_queued() {
        let (a, b) = ("https://cdn.portal.gr/video/a.mp4", "https://cdn.portal.gr/video/b.mp4");
        // As long as the job's own video.
        let p = plan_with(&facts(&[(X1, own(45.0)), (a, own(46.0))]), &[X1, a]);
        assert!(p.siblings.is_empty(), "{p:?}");
        assert_eq!(p.offered, vec![offer(a, "1B", 0, "same_video")]);
        // As long as one already planned, or as a post further down the page.
        let p = plan_with(&facts(&[(X1, own(20.0)), (a, own(45.0)), (b, own(45.04))]), &[X1, a, b]);
        assert_eq!(p.siblings, vec![(a.to_string(), "1B".to_string())], "{p:?}");
        let p = plan_with(&facts(&[(X1, own(20.0)), (a, own(45.0)), (X2, own(45.4))]), &[X1, a, X2]);
        assert_eq!(p.siblings, vec![(X2.to_string(), "1B".to_string())], "{p:?}");
        // A post is queued whatever its length is (lead, as 1.3.0): only its own address holds it.
        let p = plan_with(&facts(&[(a, own(45.0)), (X2, own(45.0))]), &[a, X2]);
        assert_eq!(p.siblings, vec![(X2.to_string(), "1B".to_string())], "{p:?}");
        // Two posts of one length are two posts.
        let p = plan_with(&facts(&[(X1, own(45.0)), (X2, own(45.0))]), &[X1, X2]);
        assert_eq!(p.siblings.len(), 1, "{p:?}");
    }

    /// Review of P22.3: on a page that asks for video ads a short file may be the ad.
    #[test]
    fn a_short_file_on_a_page_with_video_ads_is_offered_a_post_is_not_affected() {
        let raw = "https://cdn.portal.gr/video/b.mp4";
        let with = |secs: f64, near_ads: bool| {
            let f = |s| VideoFacts { near_ads, ..own(s) };
            plan_with(&facts(&[(X1, f(50.0)), (raw, f(secs)), (X2, f(15.0))]), &[X1, raw, X2])
        };
        for secs in [15.0, 31.0] {
            let p = with(secs, true);
            assert_eq!(p.siblings, vec![(X2.to_string(), "1B".to_string())], "{secs}: {p:?}");
        }
        assert_eq!(with(30.0, true).offered, vec![offer(raw, "1C", 60, "maybe_ad")]);
        assert_eq!(with(31.5, true).siblings.len(), 2);
        assert_eq!(with(30.0, false).siblings.len(), 2);
    }

    #[test]
    fn the_files_of_one_element_are_one_video() {
        let v = s(&["https://cdn.portal.gr/a.mp4", "https://cdn.portal.gr/a.webm", "https://cdn.portal.gr/b.mp4", "https://cdn.portal.gr/b.webm"]);
        let alt: HashMap<String, String> = [(v[1].clone(), v[0].clone()), (v[3].clone(), v[2].clone())].into();
        assert_eq!(without_alternatives(&v, &v[0], &alt), vec![v[0].clone(), v[2].clone()]);
        // The job took the second form (the first is gone): the first is not another video.
        assert_eq!(without_alternatives(&v, &v[1], &alt), vec![v[1].clone(), v[2].clone()]);
    }

    /// The JW iframe and the manifest its player asks for: one video.
    #[test]
    fn another_address_of_a_taken_video_is_neither_queued_nor_offered() {
        let (stream, iframe) = ("https://cdn.jwplayer.com/manifests/AbCd1234.m3u8", "https://cdn.jwplayer.com/players/AbCd1234-PlAyEr01.html");
        let p = plan_with(&facts(&[(iframe, INSIDE)]), &[stream, iframe]);
        assert!(p.siblings.is_empty() && p.offered.is_empty(), "{p:?}");
        assert_eq!(p.same, vec![iframe.to_string()]);
        // A shared id with lengths that differ (the site's own id in every address): never
        // queued, but still offered, so no video is lost in silence.
        let (a, b) = ("https://cdn.portal.gr/site12345/a.mp4", "https://cdn.portal.gr/site12345/b.mp4");
        let p = plan_with(&facts(&[(a, own(20.0)), (b, own(50.0))]), &[a, b]);
        assert!(p.siblings.is_empty() && p.same.is_empty(), "{p:?}");
        assert_eq!(p.offered, vec![offer(b, "1B", 0, "same_video")]);
    }

    #[test]
    fn every_other_row_of_the_confidence_table() {
        let raw = "https://cdn.portal.gr/video/b.mp4";
        let peers = [Peer::of(X1, &own(20.0))];
        let c = |u: &str, f: VideoFacts| {
            let c = confidence(u, &f, &peers);
            (c.score, c.why)
        };
        assert_eq!(c(raw, own(3.0)), (90, "in_article_player"));
        assert_eq!(c(raw, own(600.0)), (90, "in_article_player"));
        assert_eq!(c(raw, own(2.9)), (10, "too_short"));
        assert_eq!(c(raw, own(600.1)), (40, "too_long"));
        assert_eq!(c(raw, VideoFacts { live: true, ..INSIDE }), (10, "live"));
        assert_eq!(c(X2, INSIDE), (95, "in_article_post"));
        assert_eq!(c(X2, VideoFacts::default()), (AUTO, "post_unplaced"));
        assert_eq!(c(X2, VideoFacts { link: true, ..Default::default() }), (10, "outside_article"));
        assert_eq!(c(X1, INSIDE), (0, "same_video"));
    }

    #[test]
    fn raw_streams_count_in_the_cap_of_ten() {
        let v: Vec<String> = std::iter::once(X1.to_string()).chain((1..=14).map(|i| format!("https://cdn.portal.gr/video/c{i}.mp4"))).collect();
        let f: Facts = v.iter().enumerate().map(|(i, u)| (facts_key(u), own(20.0 + 5.0 * i as f64))).collect();
        let p = plan_article_videos_facts(ARTICLE, X1, &v, "1", None, &f);
        assert_eq!(p.siblings.iter().map(|(u, _)| u.clone()).collect::<Vec<_>>(), v[1..=10].to_vec());
        assert_eq!(p.offered.len(), 4);
        assert_eq!(p.offered[0], offer(&v[11], "1L", 90, "in_article_player"));
    }

    #[test]
    fn an_offer_stored_by_1_3_0_still_parses() {
        let old = r#"[{"url":"https://cdn.portal.gr/a.mp4","index_str":"1B"},{"url":"https://cdn.portal.gr/b.mp4","index_str":"1C","queued_job_id":7}]"#;
        let list: Vec<Offered> = serde_json::from_str(old).unwrap();
        assert_eq!((list[0].confidence, list[0].why.as_deref(), list[1].queued_job_id), (None, None, Some(7)));
    }

    #[tokio::test]
    async fn lengths_are_asked_three_at_a_time_and_kept_when_the_time_is_up() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let (now, most) = (AtomicUsize::new(0), AtomicUsize::new(0));
        let out = std::sync::Mutex::new(Vec::new());
        let urls: Vec<String> = (0..7).map(|i| format!("u{i}")).collect();
        let (now, most) = (&now, &most);
        ask_lengths(urls, &out, |_| async move {
            most.fetch_max(now.fetch_add(1, Ordering::SeqCst) + 1, Ordering::SeqCst);
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            now.fetch_sub(1, Ordering::SeqCst);
            Some(Probed { duration_secs: Some(9.0), live: false })
        })
        .await;
        assert_eq!((most.load(Ordering::SeqCst), out.lock().unwrap().len()), (3, 7));

        // One that never answers does not lose the others.
        let out = std::sync::Mutex::new(Vec::new());
        let asked = ask_lengths(s(&["slow", "a", "b"]), &out, |u| async move {
            if u == "slow" {
                std::future::pending::<()>().await;
            }
            Some(Probed { duration_secs: Some(9.0), live: false })
        });
        assert!(tokio::time::timeout(std::time::Duration::from_millis(200), asked).await.is_err());
        assert_eq!(out.lock().unwrap().len(), 2);
    }

    #[tokio::test]
    async fn probes_inside_the_article_are_at_most_ten_plus_the_held() {
        let v = posts(15);
        let mut f = all_inside(&v);
        let n = std::cell::Cell::new(0);
        probe_siblings(ARTICLE, &v[0], &v, "1", None, &mut f, |_| {
            n.set(n.get() + 1);
            async { Some(Probed { duration_secs: Some(30.0), live: false }) }
        })
        .await;
        assert_eq!(n.get(), MAX_AUTO_SIBLINGS_IN_ARTICLE);

        // One long video among them: it is held, the 11th steps in and is asked too.
        let long = v[3].clone();
        let mut f = all_inside(&v);
        let asked = std::cell::RefCell::new(Vec::<String>::new());
        probe_siblings(ARTICLE, &v[0], &v, "1", None, &mut f, |u| {
            asked.borrow_mut().push(u.clone());
            let d = if u == long { 4200.0 } else { 30.0 };
            async move { Some(Probed { duration_secs: Some(d), live: false }) }
        })
        .await;
        assert_eq!(asked.borrow().len(), MAX_AUTO_SIBLINGS_IN_ARTICLE + 1, "{:?}", asked.borrow());
        assert!(asked.borrow().contains(&v[11]) && !asked.borrow().contains(&v[12]), "{:?}", asked.borrow());
        let p = plan_article_videos_facts(ARTICLE, &v[0], &v, "1", None, &f);
        assert_eq!(p.siblings.len(), MAX_AUTO_SIBLINGS_IN_ARTICLE);
        assert!(p.siblings.iter().all(|(u, _)| *u != long), "{p:?}");
    }

    #[tokio::test]
    async fn nothing_is_probed_for_a_count_and_an_unknown_answer_keeps_the_video() {
        let urls = s(&[X1, X2, X3]);
        let mut f = Facts::new();
        let n = std::cell::Cell::new(0);
        probe_siblings(ARTICLE, X1, &urls, "1", Some(2), &mut f, |_| {
            n.set(n.get() + 1);
            async { None }
        })
        .await;
        assert_eq!(n.get(), 0);
        probe_siblings(ARTICLE, X1, &urls, "1", None, &mut f, |_| {
            n.set(n.get() + 1);
            async { None }
        })
        .await;
        assert_eq!(n.get(), 2);
        assert_eq!(plan_article_videos_facts(ARTICLE, X1, &urls, "1", None, &f).siblings.len(), 2);
    }

    #[test]
    fn two_sightings_of_one_video_merge_placement() {
        let f = facts_from_placement([
            ("https://twitter.com/someone/status/2?s=20", Some(false), true),
            (X2, Some(true), false),
        ]);
        let v = f[&facts_key(X2)];
        assert_eq!((v.in_article, v.contextual), (Some(true), false));
        let f = facts_from_placement([(X2, Some(false), true), (X2, Some(false), true)]);
        let v = f[&facts_key(X2)];
        assert_eq!((v.in_article, v.contextual), (Some(false), true));
        let f = facts_from_placement([(X2, Some(false), false), (X2, None, false)]);
        assert_eq!(f[&facts_key(X2)].in_article, None);
    }

    #[test]
    fn a_link_outside_the_article_body_is_offered_one_inside_is_queued() {
        let mut f = Facts::new();
        f.insert(facts_key(X2), VideoFacts { link: true, in_article: None, ..Default::default() });
        f.insert(facts_key(X3), VideoFacts { link: true, in_article: Some(true), ..Default::default() });
        let p = plan_with(&f, &[X1, X2, X3]);
        assert_eq!(p.siblings, vec![(X3.to_string(), "1B".to_string())], "{p:?}");
        assert_eq!(p.offered[0].url, X2);
    }

    /// P18.20 (live gazzetta run): the vendor pass's stream is the primary;
    /// the banner link it found in the article column comes with no placement
    /// and the menu link outside: both offered, nothing queued.
    #[test]
    fn beside_a_vendor_pass_stream_the_banner_and_menu_links_are_offered() {
        let primary = "https://vid.connatix.com/11111111-2222-4333-8444-555555555555/mmid-22222222-3333-4444-8555-666666666666/playlist.m3u8";
        let banner = "https://www.youtube.com/watch?v=bAnNeRlInK1";
        let menu = "https://www.youtube.com/watch?v=mEnUlInKaa1";
        let mut f = Facts::new();
        f.insert(facts_key(primary), VideoFacts { in_article: Some(true), ..Default::default() });
        f.insert(facts_key(banner), VideoFacts { link: true, in_article: None, ..Default::default() });
        f.insert(facts_key(menu), VideoFacts { link: true, in_article: Some(false), ..Default::default() });
        let p = plan_article_videos_facts(ARTICLE, primary, &s(&[primary, banner, menu]), "1", None, &f);
        assert!(p.siblings.is_empty(), "{p:?}");
        let offered: Vec<&str> = p.offered.iter().map(|o| o.url.as_str()).collect();
        assert_eq!(offered, vec![banner, menu]);
    }


    #[test]
    fn a_video_already_queued_as_a_sibling_is_not_taken_again() {
        let left = without_queued(&s(&[X2, X3]), &s(&["https://twitter.com/someone/status/2?s=20"]));
        assert_eq!(left, vec![X3.to_string()]);
        assert_eq!(without_queued(&s(&[X2]), &[]), vec![X2.to_string()]);
        assert!(without_queued(&s(&[X2]), &s(&[X2])).is_empty());
    }


    #[test]
    fn only_house_slugs_are_renamed() {
        assert_eq!(house_slug("01_MCR_ASDC", "1", "MCR", "ASDC", "1A").as_deref(), Some("01A_MCR_ASDC"));
        assert_eq!(house_slug("CUSTOM_NAME", "1", "MCR", "ASDC", "1A"), None);
        // P12.11: the house name of a hyphenated identity is the composed one, never read back.
        assert_eq!(
            house_slug("01_PAPA_DAKI_FIRE_IN_HILLS", "1", "PAPA-DAKI", "FIRE-IN-HILLS", "1A").as_deref(),
            Some("01A_PAPA_DAKI_FIRE_IN_HILLS")
        );
        // A job named before the rule (in flight at the upgrade) counts as hand-named.
        assert_eq!(house_slug("1_PAPA-DAKI_FIRE-IN-HILLS", "1", "PAPA-DAKI", "FIRE-IN-HILLS", "1A"), None);
    }

    /// P21.2: a job queued before the padded names (`1_…`) is still renamed when its
    /// article has more videos, and the new name is padded.
    #[test]
    fn a_pre_upgrade_house_slug_is_still_renamed() {
        assert_eq!(house_slug("1_ANNA_CLIP", "1", "ANNA", "CLIP", "1A").as_deref(), Some("01A_ANNA_CLIP"));
    }
}
