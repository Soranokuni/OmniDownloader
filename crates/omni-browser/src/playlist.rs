//! HLS playlists a sniff found (P28.1): which are masters, which one rendition of a video, and
//! where the master of a lone rendition is. A player may load its master from an address with no
//! `.m3u8` in it, so the browser shows only the children it then asks for: one picture-only
//! rendition and its sound apart. Small GETs under the egress rule, with the player's page as
//! referer and no cookies. An address is taken as a master only when its answer is one that
//! names the rendition, never on its name.

use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

use futures::future::join_all;
use omni_core::net::CidrSet;
use reqwest::Url;
use tracing::debug;

use crate::http_fetcher::HttpFetcher;
use crate::sniffer::{log_addr, StreamSniffer, VOLATILE_QUERY_KEYS};

/// The whole search: all its fetches together, and each answer.
pub(crate) const SEARCH_LIMIT: Duration = Duration::from_secs(4);
const MAX_FETCHES: usize = 12;
const MAX_PLAYLIST_BYTES: usize = 256 * 1024;
/// Of [`MAX_FETCHES`], at most this many look at the candidates themselves and at most this
/// many at what the player asked for, so that a busy page leaves some for the later steps.
const MAX_CANDIDATE_FETCHES: usize = 8;
const MAX_HINT_FETCHES: usize = 6;
/// When the first two steps must have ended, of [`SEARCH_LIMIT`]: one address that never
/// answers does not cost the next step its time.
const CANDIDATES_SHARE: f32 = 0.4;
const HINTS_SHARE: f32 = 0.75;

/// What a text is as an HLS playlist ([`classify`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Playlist {
    /// Names other playlists: `children` are its variants and every `EXT-X-MEDIA` address,
    /// `audio` those of its separate sound, all absolute.
    Master { children: Vec<String>, audio: Vec<String> },
    /// One rendition: its segments.
    Media,
    NotPlaylist,
}

/// What `text`, answered at `base_url` (the address after redirects), is.
pub fn classify(text: &str, base_url: &str) -> Playlist {
    let text = text.trim_start_matches(|c: char| c == '\u{feff}' || c.is_whitespace());
    let Ok(base) = Url::parse(base_url) else { return Playlist::NotPlaylist };
    if !text.starts_with("#EXTM3U") {
        return Playlist::NotPlaylist;
    }
    let absolute = |uri: &str| {
        let mut u = base.join(uri).ok().filter(|u| matches!(u.scheme(), "http" | "https"))?;
        u.set_fragment(None);
        Some(u.to_string())
    };
    let (mut master, mut variant_next) = (false, false);
    let (mut children, mut audio) = (Vec::new(), Vec::new());
    for line in text.lines().map(str::trim).filter(|l| !l.is_empty()) {
        if line.starts_with("#EXT-X-STREAM-INF") {
            (master, variant_next) = (true, true);
        } else if let Some(attributes) = line.strip_prefix("#EXT-X-MEDIA:") {
            if let Some(u) = attribute(attributes, "URI").and_then(absolute) {
                if attribute(attributes, "TYPE") == Some("AUDIO") {
                    audio.push(u.clone());
                }
                children.push(u);
            }
        } else if !line.starts_with('#') && std::mem::take(&mut variant_next) {
            children.extend(absolute(line));
        }
    }
    if master {
        Playlist::Master { children, audio }
    } else {
        Playlist::Media
    }
}

/// The value of `name` in an attribute list (`TYPE=AUDIO,NAME="a, b",URI="x.m3u8"`).
fn attribute<'a>(list: &'a str, name: &str) -> Option<&'a str> {
    let mut rest = list;
    while let Some((key, after)) = rest.split_once('=') {
        let (value, next) = match after.strip_prefix('"') {
            Some(quoted) => {
                let (value, next) = quoted.split_once('"')?;
                (value, next.trim_start_matches(','))
            }
            None => after.split_once(',').unwrap_or((after, "")),
        };
        if key.trim() == name {
            return Some(value.trim());
        }
        rest = next;
    }
    None
}

/// What two sightings of one playlist share: the address without its fragment, its scheme and
/// the parameters that only sign or expire it. Another `?id=` is another playlist.
fn address_key(url: &str) -> String {
    let Ok(u) = Url::parse(url) else { return url.to_string() };
    let mut query: Vec<(String, String)> = u
        .query_pairs()
        .filter(|(k, _)| {
            let k = k.to_ascii_lowercase();
            !VOLATILE_QUERY_KEYS.contains(&k.as_str()) && !k.starts_with("x-amz-")
        })
        .map(|(k, v)| (k.into_owned(), v.into_owned()))
        .collect();
    query.sort();
    format!("{}:{:?}{} {query:?}", u.host_str().unwrap_or(""), u.port(), u.path())
}

/// An HLS manifest by its address.
pub(crate) fn is_m3u8(url: &str) -> bool {
    url.split(['?', '#']).next().unwrap_or("").to_ascii_lowercase().contains(".m3u8")
}

/// Whether a playlist's address says it is only sound: `audio/audio.m3u8`, `audio_128k.m3u8`.
/// Every word of the file or its folder must fit, so a story about an audio
/// recording is never one.
fn audio_name(url: &str) -> bool {
    let path = url.split(['?', '#']).next().unwrap_or("").to_ascii_lowercase();
    let mut parts = path.rsplit('/');
    let file = parts.next().unwrap_or("").trim_end_matches(".m3u8").to_string();
    let folder = parts.next().unwrap_or("").to_string();
    let says_audio = |name: &str| {
        let words: Vec<&str> = name.split(|c: char| !c.is_alphanumeric()).filter(|w| !w.is_empty()).collect();
        let audio = |w: &str| w.strip_prefix("audio").is_some_and(|r| r.chars().all(|c| c.is_ascii_digit() || c == 'k'));
        let plain = |w: &str| w.len() <= 3 || matches!(w, "only" | "track" | "stream" | "playlist" | "index" | "chunklist") || w.trim_end_matches('k').bytes().all(|b| b.is_ascii_digit());
        words.iter().any(|w| audio(w)) && words.iter().all(|w| audio(w) || plain(w))
    };
    says_audio(&file) || (says_audio(&folder) && !file.contains("video"))
}

/// Whether a media playlist is only sound: by its segments' files, else by its address.
fn audio_only(url: &str, text: &str) -> bool {
    let mut segments = text.lines().map(str::trim).filter(|l| !l.is_empty() && !l.starts_with('#')).peekable();
    let sound = |s: &str| {
        let path = s.split(['?', '#']).next().unwrap_or("").to_ascii_lowercase();
        [".aac", ".m4a", ".mp3", ".ac3", ".ec3"].iter().any(|e| path.ends_with(e))
    };
    (segments.peek().is_some() && segments.all(sound)) || audio_name(url)
}

/// The files of a media playlist that hold only a stream's header (`EXT-X-MAP` of a whole file:
/// `480p/init.mp4`): asked for like any file, and never a video by themselves.
fn header_files(text: &str, base_url: &str) -> Vec<String> {
    let Ok(base) = Url::parse(base_url) else { return Vec::new() };
    let maps = text.lines().filter_map(|l| l.trim().strip_prefix("#EXT-X-MAP:"));
    let segments: HashSet<&str> = text.lines().map(str::trim).filter(|l| !l.is_empty() && !l.starts_with('#')).collect();
    // With a range, or when its segments are in it too, the file is the whole video, its header first.
    maps.filter(|m| attribute(m, "BYTERANGE").is_none())
        .filter_map(|m| attribute(m, "URI"))
        .filter(|uri| !segments.contains(uri))
        .filter_map(|uri| Some(base.join(uri).ok()?.to_string()))
        .take(8)
        .collect()
}

/// Whether `video` and the sound at `audio` may be one page's one video: the same host, and
/// the video under the folder that holds the sound's (`/id/480p/…` and `/id/audio/…`).
fn beside(video: &str, audio: &str) -> bool {
    let (Ok(v), Ok(a)) = (Url::parse(video), Url::parse(audio)) else { return false };
    let folder = a.path().rsplit_once('/').map_or("", |(d, _)| d);
    let root = if audio_name(&format!("{folder}.m3u8")) { folder.rsplit_once('/').map_or("", |(d, _)| d) } else { folder };
    v.host_str() == a.host_str() && v.path().starts_with(&format!("{root}/"))
}

/// The HLS candidates of one player: an unnamed player's frame, or the page itself.
#[derive(Debug, Clone, Default)]
pub(crate) struct Group {
    /// Sent with every fetch: the player's own page.
    pub referer: String,
    /// The page's own document, which may hold several players; else one player's frame.
    pub page: bool,
    /// The `.m3u8` candidates, in their order.
    pub streams: Vec<String>,
    /// Addresses without a media extension that may be the master, the likeliest first.
    pub hints: Vec<String>,
    /// Every playlist the player asked for, also those that are no candidates.
    pub asked: Vec<String>,
}

/// What [`find_masters`] learned. Empty when it learned nothing.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Masters {
    /// A master and the candidates it takes the place of (it may be a candidate itself).
    pub masters: Vec<(String, Vec<String>)>,
    /// Sound alone, beside another candidate of its player: never the job's video.
    pub audio: Vec<String>,
    /// One rendition without its sound, its master not found.
    pub picture_only: Vec<String>,
    /// Header files of the playlists read: pieces of a video, never one.
    pub headers: Vec<String>,
}

struct Fetched {
    final_url: String,
    kind: Playlist,
    audio: bool,
    headers: Vec<String>,
}

async fn fetch_all(fetcher: &HttpFetcher, allow: &CidrSet, wanted: Vec<(usize, String)>, groups: &[Group], until: Instant) -> Vec<(usize, String, Fetched)> {
    let one = |(g, url): (usize, String)| {
        let referer = groups[g].referer.as_str();
        async move {
            match fetcher.get_with_referer(&url, referer, allow, until, MAX_PLAYLIST_BYTES).await {
                Ok((final_url, body)) => {
                    let text = String::from_utf8_lossy(&body);
                    let kind = classify(&text, &final_url);
                    let audio = kind == Playlist::Media && audio_only(&url, &text);
                    let headers = if kind == Playlist::Media { header_files(&text, &final_url) } else { Vec::new() };
                    Some((g, url, Fetched { final_url, kind, audio, headers }))
                }
                Err(e) => {
                    debug!("playlist {} not read: {e:#}", log_addr(&url));
                    None
                }
            }
        }
    };
    join_all(wanted.into_iter().map(one)).await.into_iter().flatten().collect()
}

/// The streams of `group` that the master naming `children` stands for: those it names, and
/// those a named one was redirected to. Never another master.
fn named_by(children: &[String], group: &Group, known: &HashMap<String, Fetched>) -> Vec<String> {
    let mut names: HashSet<String> = children.iter().map(|c| address_key(c)).collect();
    for u in group.streams.iter().filter(|u| names.contains(&address_key(u))).collect::<Vec<_>>() {
        if let Some(f) = known.get(u) {
            names.insert(address_key(&f.final_url));
        }
    }
    let master = |u: &String| known.get(u).is_some_and(|f| matches!(f.kind, Playlist::Master { .. }));
    let theirs: Vec<&String> = group.streams.iter().filter(|u| !master(u) && names.contains(&address_key(u))).collect();
    // Two candidates that differ only in what may be a signature may be two videos (`?hash=`): then
    // only the address as the master writes it.
    let alone = |u: &str| theirs.iter().filter(|o| address_key(o) == address_key(u)).count() == 1;
    theirs.iter().filter(|u| alone(u) || children.contains(u)).map(|u| u.to_string()).collect()
}

/// The renditions of a group no known master names.
fn orphans(g: usize, group: &Group, known: &HashMap<String, Fetched>, masters: &[(usize, String, Vec<String>)]) -> Vec<String> {
    let media = |u: &String| known.get(u).is_some_and(|f| f.kind == Playlist::Media);
    let named = |u: &String| masters.iter().any(|(m, _, children)| *m == g && children.contains(u));
    // A glomex stream is told by its clip id, which another address would not carry.
    let glomex = |u: &String| crate::glomex::clip_id_of_stream(u).is_some();
    group.streams.iter().filter(|u| media(u) && !named(u) && !glomex(u)).cloned().collect()
}

/// Where a master usually is: beside its rendition or one folder up, the likelier first.
fn guesses(child: &str) -> Vec<String> {
    let Ok(child) = Url::parse(child) else { return Vec::new() };
    let mut out = Vec::new();
    for name in ["playlist.m3u8", "master.m3u8", "index.m3u8"] {
        for folder in ["../", "./"] {
            if let Ok(mut u) = child.join(&format!("{folder}{name}")) {
                // The signature of a rendition is as a rule its folder's.
                u.set_query(child.query());
                out.push(u.to_string());
            }
        }
    }
    out
}

/// Take from `wanted` lists in turn, so that no player uses up the fetches of the next.
fn in_turn(wanted: Vec<(usize, Vec<String>)>, max: usize) -> Vec<(usize, String)> {
    let longest = wanted.iter().map(|(_, l)| l.len()).max().unwrap_or(0);
    let mut out: Vec<(usize, String)> = Vec::new();
    for i in 0..longest {
        for (g, l) in &wanted {
            if let Some(u) = l.get(i).filter(|u| !out.iter().any(|(_, o)| o == *u)) {
                out.push((*g, u.clone()));
            }
        }
    }
    out.truncate(max);
    out
}

/// The masters of the groups' renditions, within `limit` ([`SEARCH_LIMIT`] at most): first every
/// candidate is read; when a rendition has no master among them, what its player asked for; then
/// the usual names beside it. What fails or takes too long changes nothing. `allow`: the internal
/// networks the sniffing browser may reach.
pub(crate) async fn find_masters(fetcher: &HttpFetcher, allow: &CidrSet, groups: &[Group], limit: Duration) -> Masters {
    let limit = limit.min(SEARCH_LIMIT);
    let mut out = Masters::default();
    if limit.is_zero() || groups.iter().all(|g| g.streams.is_empty()) {
        return out;
    }
    let started = Instant::now();
    let mut left = MAX_FETCHES;

    let wanted = in_turn(groups.iter().enumerate().map(|(i, g)| (i, g.streams.clone())).collect(), MAX_CANDIDATE_FETCHES);
    left -= wanted.len();
    let mut tried: HashSet<String> = groups.iter().flat_map(|g| g.streams.iter().cloned()).collect();
    let read = fetch_all(fetcher, allow, wanted, groups, started + limit.mul_f32(CANDIDATES_SHARE)).await;
    let known: HashMap<String, Fetched> = read.into_iter().map(|(_, u, f)| (u, f)).collect();
    out.headers = known.values().flat_map(|f| f.headers.iter().cloned()).collect();

    // (group, master, the candidates it names), and every address a master names.
    let mut masters: Vec<(usize, String, Vec<String>)> = Vec::new();
    let mut names: HashSet<String> = HashSet::new();
    for (i, group) in groups.iter().enumerate() {
        for u in &group.streams {
            if let Some(Fetched { kind: Playlist::Master { children, .. }, .. }) = known.get(u) {
                names.extend(children.iter().map(|c| address_key(c)));
                masters.push((i, u.clone(), named_by(children, group, &known)));
            }
        }
    }

    for hints in [true, false] {
        let mut wanted = Vec::new();
        for (i, group) in groups.iter().enumerate() {
            let lone = orphans(i, group, &known, &masters);
            if lone.is_empty() {
                continue;
            }
            let from = if hints { group.hints.clone() } else { in_turn(lone.iter().map(|u| (i, guesses(u))).collect(), usize::MAX).into_iter().map(|(_, u)| u).collect() };
            wanted.push((i, from.into_iter().filter(|u| !tried.contains(u) && !StreamSniffer::is_ad_or_tracking(u)).collect::<Vec<_>>()));
        }
        let wanted = in_turn(wanted, if hints { left.min(MAX_HINT_FETCHES) } else { left });
        if wanted.is_empty() {
            continue;
        }
        left -= wanted.len();
        tried.extend(wanted.iter().map(|(_, u)| u.clone()));
        let until = started + if hints { limit.mul_f32(HINTS_SHARE) } else { limit };
        for (i, asked, f) in fetch_all(fetcher, allow, wanted, groups, until).await {
            let Playlist::Master { children, .. } = &f.kind else { continue };
            let theirs = named_by(children, &groups[i], &known);
            let lone = orphans(i, &groups[i], &known, &masters);
            let master = if is_m3u8(&f.final_url) { f.final_url.clone() } else { asked };
            // Only a master that names the lone rendition, whatever the address is called.
            if !theirs.iter().any(|u| lone.contains(u)) || StreamSniffer::is_ad_or_tracking(&master) {
                continue;
            }
            names.extend(children.iter().map(|c| address_key(c)));
            masters.push((i, master, theirs));
        }
    }

    for (i, group) in groups.iter().enumerate() {
        let lone = orphans(i, group, &known, &masters);
        let is_sound = |u: &String| known.get(u).is_some_and(|f| f.audio);
        let (sound, picture): (Vec<String>, Vec<String>) = lone.into_iter().partition(is_sound);
        // Asked for, but no candidate (a page's streams are few): its name tells.
        let unlisted = group.asked.iter().filter(|u| !group.streams.contains(u) && audio_name(u) && !names.contains(&address_key(u)));
        let apart: Vec<&String> = sound.iter().chain(unlisted).collect();
        out.picture_only.extend(picture.into_iter().filter(|v| apart.iter().any(|a| !group.page || beside(v, a))));
        // An unnamed player's own page is always a candidate beside its streams.
        if !group.page || group.streams.iter().any(|u| !sound.contains(u)) {
            out.audio.extend(sound);
        }
    }
    out.masters = masters.into_iter().filter(|(_, _, children)| !children.is_empty()).map(|(_, m, c)| (m, c)).collect();
    out
}

#[cfg(test)]
#[path = "playlist_tests.rs"]
mod tests;
