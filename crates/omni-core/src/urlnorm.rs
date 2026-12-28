//! URL normalization for idempotent enqueue (plan P1.2).
//!
//! Two journalists forwarding the same story send the same video under
//! different URLs: `youtu.be/ID`, `m.youtube.com/watch?v=ID&feature=share`,
//! and `youtube.com/watch?v=ID&utm_source=newsletter` are one asset. Without a
//! normalized form the queue transcodes it three times and drops three files
//! into the watchfolder — three copies of the same clip for the operator to
//! reconcile under deadline.
//!
//! The normalized string is a **dedup key only**. The original URL is what gets
//! downloaded, because some sites are fussy about the exact form and a
//! normalized URL that 404s would be a much worse failure than a duplicate.

use std::collections::BTreeMap;

/// The version of [`normalize`]'s rules (P14.8b). Bump it with every change to
/// what `normalize` returns: at the next start the stored keys of the rows a
/// duplicate check can still meet are computed again
/// (`Repository::renormalize_if_needed`), so a link sent before the change and
/// again after it is still one job.
///
/// 1: the rules before P14.8. 2: P14.8 (YouTube playlist embeds, Facebook,
/// Instagram and TikTok keys). 3: P11.15a2 (file-locker shares: Dropbox, Google Drive,
/// OneDrive, SharePoint). 4: P11.15a3 (OneDrive personal shares by item id, Dropbox
/// without the file name). 5: P11.15a4 (Drive by its file id alone: the resource key is
/// needed to download, not to tell two files apart).
pub const NORMALIZE_VERSION: i64 = 5;

/// Instagram path words that are pages, not shortcodes (P14.8b).
const INSTAGRAM_PATH_WORDS: &[&str] = &["audio", "tagged", "saved", "explore", "stories", "accounts", "direct", "about", "legal"];

/// Query parameters that never identify the asset: analytics, share tracking,
/// and playback state. Removing them is what makes two forwarded links equal.
///
/// `t` (start time) is dropped deliberately: `?t=50s` marks where a journalist
/// wants the cut to start, but it is the same source video, and the pipeline
/// always ingests the whole clip.
const STRIP_PARAMS: &[&str] = &[
    "fbclid",
    "gclid",
    "igshid",
    "feature",
    "si",
    "t",
    "ref_src",
    "ref_url",
    "ref",
    "source",
    "spm",
    "mc_cid",
    "mc_eid",
    "_ga",
    "yclid",
    "msclkid",
];

/// Normalize a URL into a stable dedup key.
///
/// Never fails: an unparseable string is lowercased and trimmed so that at
/// least exact repeats still deduplicate.
pub fn normalize(raw: &str) -> String {
    let trimmed = raw.trim().trim_end_matches(['.', ',', ';', ')', '>', '»', '"', '\'']);
    if trimmed.is_empty() {
        return String::new();
    }

    let (scheme, rest) = match trimmed.split_once("://") {
        Some((s, r)) => (s.to_ascii_lowercase(), r),
        // A bare `www.example.gr/x` from an email body; assume https.
        None => ("https".to_string(), trimmed),
    };
    if scheme != "http" && scheme != "https" {
        // attachment://, file://, mailto: — leave the shape alone, just case-fold.
        return trimmed.to_ascii_lowercase();
    }

    // Split host[:port] / path ? query # fragment. The fragment is dropped (it
    // never reaches the server), except our own video number on an X post (P18.29)
    // or an Instagram album (P25.2).
    let (rest, fragment) = rest.split_once('#').unwrap_or((rest, ""));
    let (authority, path_and_query) = match rest.find('/') {
        Some(i) => (&rest[..i], &rest[i..]),
        None => (rest, ""),
    };
    let (path, query) = match path_and_query.split_once('?') {
        Some((p, q)) => (p, q),
        None => (path_and_query, ""),
    };

    // Strip userinfo and default ports.
    let authority = authority.rsplit('@').next().unwrap_or(authority);
    let mut host = authority.to_ascii_lowercase();
    for default_port in [":80", ":443"] {
        if let Some(stripped) = host.strip_suffix(default_port) {
            host = stripped.to_string();
        }
    }

    let mut path = path.to_string();
    let sent_path = path.clone();
    let mut params = parse_query(query);

    apply_host_rules(&mut host, &mut path, &mut params);

    // AMP variants are the same article; the sniffer retries the canonical URL
    // anyway (plan P3.4), so they must not enqueue twice.
    if let Some(stripped) = path.strip_suffix("/amp") {
        path = stripped.to_string();
    }
    if let Some(stripped) = path.strip_suffix("/amp/") {
        path = format!("{stripped}/");
    }
    params.remove("amp");
    params.remove("outputType");
    params.remove("output");

    for key in STRIP_PARAMS {
        params.remove(*key);
    }
    params.retain(|k, _| !k.to_ascii_lowercase().starts_with("utm_"));

    // Trailing slash carries no meaning for these sites, but keep a bare root.
    if path.len() > 1 {
        while path.ends_with('/') {
            path.pop();
        }
    }
    if path.is_empty() {
        path.push('/');
    }

    let mut out = format!("{scheme}://{host}{path}");
    if !params.is_empty() {
        // BTreeMap iterates in key order, so parameter order stops mattering.
        let q: Vec<String> = params.iter().map(|(k, v)| format!("{k}={v}")).collect();
        out.push('?');
        out.push_str(&q.join("&"));
    }
    // Video K of a post with several is its own asset (P18.29); the number is
    // kept on a bare post only, so every other key is what it was.
    if let Some(k) = item_of_fragment(fragment) {
        let post = (is_post_path(&host, &path) && k <= MAX_POST_ITEMS) || (is_album_path(&host, &path) && sent_as_post(&sent_path));
        if params.is_empty() && post {
            out.push('#');
            out.push_str(POST_ITEM_FRAGMENT);
            out.push_str(&k.to_string());
        }
    }
    out
}

/// The fragment that names video K of an X post with several (P18.29):
/// `https://x.com/i/status/{id}#omni-item=K`, K in 2..=[`MAX_POST_ITEMS`], and
/// item K of an Instagram album (P25.2), whose photos count too:
/// `https://www.instagram.com/p/{shortcode}#omni-item=K`, K in
/// 2..=[`MAX_ALBUM_ITEMS`]. It is ours: it never reaches yt-dlp, a browser or a
/// log line.
pub const POST_ITEM_FRAGMENT: &str = "omni-item=";

/// At most this many videos of one post are downloaded (the job and its items).
pub const MAX_POST_ITEMS: u32 = 10;

/// The photos and videos one Instagram album may hold (P25.2).
pub const MAX_ALBUM_ITEMS: u32 = 20;

/// `omni-item=K` with K in 2..=[`MAX_ALBUM_ITEMS`], digits only, no leading zero.
/// An X post's K ends at [`MAX_POST_ITEMS`]: the caller's check.
fn item_of_fragment(f: &str) -> Option<u32> {
    let digits = f.strip_prefix(POST_ITEM_FRAGMENT)?;
    if digits.is_empty() || digits.starts_with('0') || !digits.bytes().all(|b| b.is_ascii_digit()) || digits.len() > 2 {
        return None;
    }
    let k: u32 = digits.parse().ok()?;
    (2..=MAX_ALBUM_ITEMS).contains(&k).then_some(k)
}

/// `host` and `path` (as [`normalize`] leaves them) are one bare X post.
fn is_post_path(host: &str, path: &str) -> bool {
    host == "x.com" && path.strip_prefix("/i/status/").is_some_and(|id| !id.is_empty() && id.bytes().all(|b| b.is_ascii_digit()))
}

/// `host` and `path` (as [`normalize`] leaves them) are one Instagram post.
fn is_album_path(host: &str, path: &str) -> bool {
    host == "www.instagram.com" && path.strip_prefix("/p/").is_some_and(is_shortcode)
}

/// A code that looks like an Instagram shortcode: `/reels/audio/{id}` is an
/// audio page, not a reel called «audio» (P14.8b).
fn is_shortcode(c: &str) -> bool {
    c.len() >= 5
        && c.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        && !INSTAGRAM_PATH_WORDS.contains(&c.to_ascii_lowercase().as_str())
}

/// An Instagram path as it was sent names a post (`/p/`, with or without the
/// account in front), not a reel or an IGTV video.
fn sent_as_post(path: &str) -> bool {
    path.split('/').filter(|s| !s.is_empty()).take(2).find(|s| matches!(*s, "p" | "reel" | "reels" | "tv")) == Some("p")
}

/// A direct link to one Instagram post sent as `/p/{shortcode}` (P25.2), which
/// may be an album of photos and videos: its key,
/// `https://www.instagram.com/p/{shortcode}`. `None` for a link sent as a reel
/// or an IGTV video (one video), an item URL, a profile, or another site.
pub fn instagram_post(url: &str) -> Option<String> {
    let key = normalize(url);
    let rest = key.strip_prefix("https://").or_else(|| key.strip_prefix("http://"))?;
    let (host, path) = rest.split_once('/')?;
    let sent = url.split_once("://").map_or(url, |(_, r)| r);
    let sent = sent.split(['?', '#']).next()?.split_once('/')?.1;
    (is_album_path(host, &format!("/{path}")) && sent_as_post(sent)).then_some(key)
}

/// A direct link to one whole X post (P18.29): its key,
/// `https://x.com/i/status/{id}` (http when sent as http), whatever handle or
/// tracking it was sent with. `None` for one video of a post (`/video/2`), a
/// photo, an item URL, a profile, a list, or another site.
pub fn x_post(url: &str) -> Option<String> {
    let key = normalize(url);
    let rest = key.strip_prefix("https://").or_else(|| key.strip_prefix("http://"))?;
    let (host, path) = rest.split_once('/')?;
    is_post_path(host, &format!("/{path}")).then_some(key)
}

/// Video K of a post, from an item URL made by [`with_post_item`]: the post's
/// address without the fragment, and K. `None` for any other URL.
pub fn post_item(url: &str) -> Option<(&str, u32)> {
    let (base, fragment) = url.split_once('#')?;
    let k = item_of_fragment(fragment)?;
    ((k <= MAX_POST_ITEMS && x_post(base).is_some()) || instagram_post(base).is_some()).then_some((base, k))
}

/// The URL of video `k` of `post` (an [`x_post`] or [`instagram_post`] key).
pub fn with_post_item(post: &str, k: u32) -> String {
    format!("{post}#{POST_ITEM_FRAGMENT}{k}")
}

/// Per-platform rewrites that collapse several URL shapes onto one canonical
/// form. Everything here is a shape the newsroom actually receives.
fn apply_host_rules(host: &mut String, path: &mut String, params: &mut BTreeMap<String, String>) {
    match host.as_str() {
        // youtu.be/ID -> youtube.com/watch?v=ID
        "youtu.be" => {
            let id = path.trim_start_matches('/').to_string();
            if !id.is_empty() {
                *host = "www.youtube.com".into();
                *path = "/watch".into();
                params.insert("v".into(), id);
            }
        }
        "youtube.com" | "www.youtube.com" | "m.youtube.com" | "music.youtube.com" => {
            *host = "www.youtube.com".into();
            // /shorts/ID and /live/ID and /embed/ID are all /watch?v=ID. Two embed
            // names are not videos (P14.8): `videoseries` is the playlist in `list`
            // (every playlist embed was one key, `watch?v=videoseries`), and
            // `live_stream` is a channel's live stream; neither is a `v`.
            for prefix in ["/shorts/", "/live/", "/embed/", "/v/"] {
                if let Some(id) = path.strip_prefix(prefix) {
                    let id = id.split('/').next().unwrap_or("").to_string();
                    if prefix == "/embed/" && id == "videoseries" {
                        if params.contains_key("list") {
                            *path = "/playlist".into();
                        }
                    } else if prefix == "/embed/" && id == "live_stream" {
                        // Left as it is: the channel parameter names the stream.
                    } else if !id.is_empty() {
                        *path = "/watch".into();
                        params.insert("v".into(), id);
                    }
                    break;
                }
            }
            // A playlist link for a single video is still that video.
            if path == "/watch" {
                params.retain(|k, _| k == "v");
            }
            // A playlist is its list.
            if path == "/playlist" {
                params.retain(|k, _| k == "list");
            }
        }
        "instagram.com" | "m.instagram.com" => *host = "www.instagram.com".into(),
        "tiktok.com" => *host = "www.tiktok.com".into(),
        // X and Twitter are one service; journalists send both.
        "twitter.com" | "www.twitter.com" | "mobile.twitter.com" | "www.x.com" | "mobile.x.com" => {
            *host = "x.com".into();
        }
        "m.facebook.com" | "web.facebook.com" | "facebook.com" => {
            *host = "www.facebook.com".into();
        }
        "vm.tiktok.com" | "m.tiktok.com" => {
            *host = "www.tiktok.com".into();
        }
        "m.vimeo.com" => *host = "vimeo.com".into(),
        "dropbox.com" => *host = "www.dropbox.com".into(),
        _ => {
            // Generic mobile subdomain folding for news portals.
            if let Some(rest) = host.strip_prefix("m.") {
                if rest.matches('.').count() >= 1 {
                    *host = format!("www.{rest}");
                }
            }
        }
    }

    // An X post is its status id; the handle in front of it is decoration X
    // ignores (`/i/status/N`, `/IOL/status/N` and `/iol/status/N` are one
    // post), and the share link's `?s=20&t=…` is tracking. The same post
    // under two handles was delivered twice (trial run 2026-09-25). What
    // follows the id stays: `/video/2` picks one video of a post with several.
    if host == "x.com" {
        let segs: Vec<&str> = path.trim_start_matches('/').split('/').collect();
        if let Some(i) = segs.iter().position(|s| *s == "status") {
            let id = segs.get(i + 1).copied().unwrap_or("");
            if (1..=2).contains(&i) && !id.is_empty() && id.bytes().all(|b| b.is_ascii_digit()) {
                let rest = segs[i + 2..].join("/");
                *path = if rest.is_empty() { format!("/i/status/{id}") } else { format!("/i/status/{id}/{rest}") };
                params.clear();
            }
        }
    }

    // P14.8: one key per video on Facebook, Instagram and TikTok. Only shapes
    // that certainly name the same video are merged; the rest lose the share
    // link's tracking query and keep their path.
    let segs: Vec<String> = path.trim_matches('/').split('/').filter(|s| !s.is_empty()).map(str::to_string).collect();
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    match host.as_str() {
        "www.facebook.com" => {
            // /watch?v=N, /watch/?v=N and /video.php?v=N are one video.
            if matches!(segs.as_slice(), [w] if w == "watch" || w == "video.php") && params.get("v").is_some_and(|v| digits(v)) {
                *path = "/watch".into();
                params.retain(|k, _| k == "v");
            // /{page}/videos/N and /{page}/videos/{title}/N are the same video N.
            } else if let Some(id) = segs.iter().position(|s| s == "videos").filter(|&i| i == 1).and_then(|_| segs.last().filter(|s| digits(s))) {
                *path = "/watch".into();
                params.clear();
                params.insert("v".into(), id.clone());
            } else if matches!(segs.first().map(String::as_str), Some("reel" | "share")) {
                params.clear();
            }
        }
        "www.instagram.com" => {
            // A post, a reel or an IGTV video by its shortcode, with or without
            // the account's name in front, is /p/{shortcode}. Only a code that
            // looks like a shortcode counts ([`is_shortcode`]).
            let kind = |k: &str| matches!(k, "p" | "reel" | "reels" | "tv");
            let at = match segs.as_slice() {
                [k, code, ..] if kind(k) && is_shortcode(code) => Some(code.clone()),
                [_, k, code, ..] if kind(k) && is_shortcode(code) => Some(code.clone()),
                _ => None,
            };
            if let Some(code) = at {
                *path = format!("/p/{code}");
                params.clear();
            }
        }
        "www.tiktok.com" => {
            // /@{account}/video/N: the account is decoration, as on X; the old
            // mobile /v/N.html is the same video.
            let id = match segs.as_slice() {
                [_, kind, id, ..] if kind == "video" && digits(id) => Some(id.clone()),
                [v, file] if v == "v" => file.strip_suffix(".html").filter(|s| digits(s)).map(str::to_string),
                _ => None,
            };
            if let Some(id) = id {
                *path = format!("/video/{id}");
                params.clear();
            }
        }
        // File-locker shares (P11.15a2): since P11.15a they download by
        // themselves, so every form of one share must be one key, or the same
        // file goes on air twice.
        "www.dropbox.com" => {
            // A shared file is its key (`/s/{key}`) or id (`/scl/fi/{id}`) and its
            // `rlkey`; the file name after it (raw or percent-encoded) and `dl`/`raw`
            // only say how to show or serve it (P11.15a3).
            match segs.as_slice() {
                [s, key, ..] if s == "s" => *path = format!("/s/{key}"),
                [scl, fi, id, ..] if scl == "scl" && fi == "fi" => *path = format!("/scl/fi/{id}"),
                _ => {}
            }
            params.retain(|k, _| k == "rlkey");
        }
        "drive.google.com" => {
            // A file is its id: /file/d/{id}/view?usp=…, open?id=, uc?id=&export=…,
            // its `resourcekey` is needed to download, not to tell two files apart (P11.15a4).
            let id = match segs.as_slice() {
                [f, d, id, ..] if f == "file" && d == "d" => Some(id.clone()),
                [one] if one == "open" || one == "uc" => params.get("id").cloned(),
                _ => None,
            };
            if let Some(id) = id.filter(|id| !id.is_empty()) {
                *path = format!("/file/d/{id}");
                params.clear();
            }
        }
        // A OneDrive short link, or a SharePoint share: the path is the share;
        // `e`, `usp`, `download` and the like only say how to show it.
        "1drv.ms" => params.clear(),
        h if h.ends_with(".sharepoint.com") && segs.first().is_some_and(|s| s.len() == 3 && s.starts_with(':') && s.ends_with(':')) => {
            params.clear();
        }
        "onedrive.live.com" => {
            // A personal share is its item id, whatever page opens it (`/redir`,
            // `/embed`, `/`) and whichever parameter carries it (`resid` or `id`),
            // `!` written as is or as `%21` (P11.15a3). `cid`, `authkey`,
            // `ithint` and the like only say how to show it.
            let item = params.get("resid").or_else(|| params.get("id")).cloned();
            if let Some(item) = item.filter(|v| !v.is_empty()) {
                let item = item.replace("%21", "!");
                *path = "/".into();
                params.clear();
                params.insert("resid".into(), item);
            } else {
                params.retain(|k, _| k == "redeem");
            }
        }
        _ => {}
    }
}

fn parse_query(query: &str) -> BTreeMap<String, String> {
    let mut map = BTreeMap::new();
    for pair in query.split('&').filter(|p| !p.is_empty()) {
        match pair.split_once('=') {
            Some((k, v)) => {
                map.insert(k.to_string(), v.to_string());
            }
            None => {
                map.insert(pair.to_string(), String::new());
            }
        }
    }
    map
}

/// What a log or audit line may say about a link (P14.6): its site (the
/// registrable domain), never the address, whose path and query can carry a
/// token. A link that is not http(s) (an attachment) is «a non-web link».
pub fn site_for_log(raw: &str) -> String {
    let norm = normalize(raw);
    if !(norm.starts_with("http://") || norm.starts_with("https://")) {
        return "a non-web link".to_string();
    }
    registrable_domain(&norm).unwrap_or_else(|| "a link with no host".to_string())
}

/// Registrable domain for per-domain routing, stats and cookie jars: the
/// host's public suffix by the embedded Public Suffix List (ICANN section,
/// P14.6, [`crate::psl`]) and one label more. An IP address is its own.
pub fn registrable_domain(raw: &str) -> Option<String> {
    let norm = normalize(raw);
    let rest = norm.split("://").nth(1)?;
    let host = rest.split('/').next()?.split(':').next()?;
    if host.is_empty() {
        return None;
    }
    Some(crate::psl::registrable(host))
}

/// The key a learned player is stored under (P21.6e): the exact host,
/// lower-case, no trailing dot, no port. Not the registrable domain: the
/// embedded list is ICANN-only, so `abc.cloudfront.net` would become
/// `cloudfront.net` and trust every tenant of it. An IPv6 literal keeps its
/// brackets. `None` for anything that is not http(s) with a host.
pub fn player_host(url: &str) -> Option<String> {
    let url = reqwest::Url::parse(url.trim()).ok()?;
    if !matches!(url.scheme(), "http" | "https") {
        return None;
    }
    let host = url.host_str()?.trim_end_matches('.').to_ascii_lowercase();
    if host.is_empty() {
        return None;
    }
    Some(host)
}

/// Whether a host (as [`player_host`] gives it) is an IP literal.
pub fn is_ip_host(host: &str) -> bool {
    host.trim_start_matches('[').trim_end_matches(']').parse::<std::net::IpAddr>().is_ok()
}

/// What MCR's «Λάθος βίντεο» remembers about a video's address (P10.13): the
/// lowercased host (with a non-default port) and the path, no scheme, query
/// or fragment, so a changed token does not bring the same wrong video back.
/// `None` for anything that is not http(s) with a host.
pub fn skip_pattern(raw: &str) -> Option<String> {
    let url = reqwest::Url::parse(raw.trim()).ok()?;
    if !matches!(url.scheme(), "http" | "https") {
        return None;
    }
    let host = url.host_str()?.to_ascii_lowercase();
    if host.is_empty() {
        return None;
    }
    Some(match url.port() {
        Some(port) => format!("{host}:{port}{}", url.path()),
        None => format!("{host}{}", url.path()),
    })
}

/// A [`skip_pattern`] stored earlier, in the form [`skip_pattern`] gives
/// today (P14.3c). The pattern is the `url` crate's reading of the address,
/// and that reading changed with `url` 2.5.9, which percent-encodes `^` in a
/// path (`/a^b` became `/a%5Eb`): a «Λάθος βίντεο» skip saved before the
/// upgrade would no longer match the same video. Read back through the same
/// parser, a stored pattern compares with today's. A pattern that does not
/// parse is kept as stored.
pub fn canonical_skip_pattern(stored: &str) -> String {
    // Parse it with a scheme whose default port is not the one it names, so a
    // port it kept stays (`:443` came from http, `:80` from https).
    let authority = stored.split('/').next().unwrap_or(stored);
    let scheme = if authority.ends_with(":80") { "https" } else { "http" };
    skip_pattern(&format!("{scheme}://{stored}")).unwrap_or_else(|| stored.to_string())
}

/// Addresses `url` may have been before someone typed a word onto its end
/// (plan P3.10): "…/arthro/-ΑΠΟΚΛΕΙΣΤΙΚΟ", "…-sismos-ΤΩΡΑ", "…-NEW".
///
/// The parser already removes the words it knows (P3.9). These are
/// guesses for the ones it does not, so they are never used on their
/// own: the caller tries one only when the site says the address as
/// given does not exist (404/410) and the guess does. The last token
/// (after the last `-`, `_` or `/`) is a candidate for removal when it
/// has a non-Latin letter, or is Latin capitals only: the sites this
/// newsroom reads write their slugs in lowercase. Most likely first.
pub fn undecorated_candidates(url: &str) -> Vec<String> {
    let Some(scheme_end) = url.find("://").map(|i| i + 3) else {
        return Vec::new();
    };
    let Some(path_start) = url[scheme_end..].find('/').map(|i| scheme_end + i) else {
        return Vec::new();
    };
    let tail_start = url[path_start..].rfind(['-', '_', '/']).map(|i| path_start + i);
    let Some(sep) = tail_start else {
        return Vec::new();
    };
    let token = percent_decode(&url[sep + 1..]);
    let letters: Vec<char> = token.chars().filter(|c| c.is_alphabetic()).collect();
    let decorated = !letters.is_empty()
        && (letters.iter().any(|c| !c.is_ascii()) || letters.iter().all(|c| c.is_ascii_uppercase()) && letters.len() >= 3);
    if !decorated {
        return Vec::new();
    }
    let mut out: Vec<String> = Vec::new();
    let mut push = |c: String| {
        let has_path = c.len() > path_start + 1 || c.contains('?');
        if c != url && has_path && !out.contains(&c) {
            out.push(c);
        }
    };
    // "…/arthro/-WORD" and "…/arthro/WORD": back to "…/arthro/", then without the slash.
    let before = &url[..sep];
    if url[sep..].starts_with('/') || before.ends_with('/') {
        let base = before.trim_end_matches('/');
        push(format!("{base}/"));
        push(base.to_string());
    } else {
        push(before.to_string());
        push(format!("{before}/"));
    }
    out
}

/// `%CE%92` → `Β`; anything that does not decode stays as it was.
fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Some(b) = s.get(i + 1..i + 3).and_then(|h| u8::from_str_radix(h, 16).ok()) {
                out.push(b);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8(out).unwrap_or_else(|_| s.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_player_host_is_the_exact_host_without_port_or_trailing_dot() {
        assert_eq!(player_host("https://Player.Example-Video.test./e/1?x").as_deref(), Some("player.example-video.test"));
        assert_eq!(player_host("https://player.example-video.test:8443/e/1").as_deref(), Some("player.example-video.test"));
        assert_eq!(
            player_host("https://abc.cloudfront.net/v.mp4").as_deref(),
            Some("abc.cloudfront.net"),
            "not the registrable domain"
        );
        assert_eq!(player_host("http://[::1]:5555/p").as_deref(), Some("[::1]"));
        assert_eq!(player_host("ftp://x/"), None);
        assert_eq!(player_host("not a url"), None);
        assert!(is_ip_host("127.0.0.1"));
        assert!(is_ip_host("[::1]"));
        assert!(!is_ip_host("player.example-video.test"));
        assert!(!is_ip_host("localhost"));
    }

    #[test]
    fn a_skip_pattern_is_host_port_and_path_only() {
        assert_eq!(skip_pattern("https://CDN.News.Example/V/a.mp4?token=1#t=5").as_deref(), Some("cdn.news.example/V/a.mp4"));
        assert_eq!(
            skip_pattern("http://cdn.news.example/V/a.mp4?token=2"),
            skip_pattern("https://cdn.news.example/V/a.mp4"),
            "the scheme and the query are not part of it"
        );
        assert_eq!(skip_pattern("https://cdn.news.example:8443/a.mp4").as_deref(), Some("cdn.news.example:8443/a.mp4"));
        assert_eq!(skip_pattern("https://cdn.news.example:443/a.mp4").as_deref(), Some("cdn.news.example/a.mp4"), "the default port is dropped");
        assert_ne!(skip_pattern("https://cdn.news.example/a.mp4"), skip_pattern("https://cdn.news.example/b.mp4"));
        assert_ne!(skip_pattern("https://cdn.news.example/a.mp4"), skip_pattern("https://other.example/a.mp4"));
        assert_eq!(skip_pattern("ftp://cdn.news.example/a.mp4"), None);
        assert_eq!(skip_pattern("attachment://x/1"), None);
        assert_eq!(skip_pattern("not a url"), None);
    }

    /// P14.3c: a skip saved before `url` 2.5.9 (with `^` as sent) reads back
    /// as today's pattern of the same address; one saved after is unchanged.
    #[test]
    fn a_stored_skip_pattern_reads_back_in_todays_form() {
        let today = skip_pattern("https://cdn.news.example/clips/a^b.mp4?token=1").unwrap();
        assert_eq!(today, "cdn.news.example/clips/a%5Eb.mp4", "url 2.5.9 encodes ^ in a path");
        assert_eq!(canonical_skip_pattern("cdn.news.example/clips/a^b.mp4"), today, "the form saved before the upgrade");
        assert_eq!(canonical_skip_pattern(&today), today, "today's form is kept");
        for kept in ["cdn.news.example/V/a.mp4", "cdn.news.example:8443/a.mp4", "cdn.news.example:443/a.mp4", "cdn.news.example:80/a.mp4", "cdn.news.example/κλιπ/a.mp4"] {
            let stored = skip_pattern(&format!("http://{kept}")).or_else(|| skip_pattern(&format!("https://{kept}"))).unwrap();
            assert_eq!(canonical_skip_pattern(&stored), stored, "{kept}");
        }
        assert_eq!(canonical_skip_pattern("not a pattern at all"), "not a pattern at all", "kept as stored");
    }

    /// P14.3c: `normalize` is string work and never goes through the `url`
    /// crate, so the stored dedup keys did not change with `url` 2.5.9 (a `^`
    /// stays as sent). If it ever does go through it, this fails, and
    /// `NORMALIZE_VERSION` must be bumped so the stored keys are made again.
    #[test]
    fn normalize_does_not_follow_the_url_crates_encoding() {
        assert_eq!(normalize("https://media.news.example/clips/a^b.mp4"), "https://media.news.example/clips/a^b.mp4");
    }

    #[test]
    fn a_word_typed_onto_a_link_gives_the_address_without_it() {
        // P3.10: guesses, each confirmed by the site before use.
        assert_eq!(
            undecorated_candidates("https://www.news247.gr/kosmos/arthro/-ΑΠΟΚΛΕΙΣΤΙΚΟ"),
            vec!["https://www.news247.gr/kosmos/arthro/", "https://www.news247.gr/kosmos/arthro"]
        );
        assert_eq!(
            undecorated_candidates("https://site.gr/a/sismos-krites-ΤΩΡΑ"),
            vec!["https://site.gr/a/sismos-krites", "https://site.gr/a/sismos-krites/"]
        );
        assert_eq!(
            undecorated_candidates("https://site.gr/a/sismos-%CE%A4%CE%A9%CE%A1%CE%91")[0],
            "https://site.gr/a/sismos"
        );
        assert_eq!(undecorated_candidates("https://site.gr/a/sismos-NEW")[0], "https://site.gr/a/sismos");
        // An address that looks like a site's own is not second-guessed.
        assert!(undecorated_candidates("https://site.gr/a/sismos-sta-xania/").is_empty());
        assert!(undecorated_candidates("https://site.gr/a/sismos-sta-xania").is_empty());
        assert!(undecorated_candidates("https://site.gr/a/article-12345").is_empty());
        assert!(undecorated_candidates("https://site.gr/a/clip-HD").is_empty(), "two capitals are a format, not a word");
        assert!(undecorated_candidates("https://site.gr/ΤΩΡΑ").is_empty(), "nothing but the front page would be left");
        assert!(undecorated_candidates("not a url").is_empty());
    }

    /// Table of real shapes the newsroom receives, and what each must collapse to.
    #[test]
    fn normalization_table() {
        let cases: &[(&str, &str)] = &[
            // --- YouTube: every shape is one video ---
            ("https://youtu.be/mOMyiwJCX6I", "https://www.youtube.com/watch?v=mOMyiwJCX6I"),
            ("https://www.youtube.com/watch?v=mOMyiwJCX6I", "https://www.youtube.com/watch?v=mOMyiwJCX6I"),
            ("https://m.youtube.com/watch?v=mOMyiwJCX6I&feature=share", "https://www.youtube.com/watch?v=mOMyiwJCX6I"),
            ("https://www.youtube.com/shorts/aO8YWYaNoew", "https://www.youtube.com/watch?v=aO8YWYaNoew"),
            ("https://www.youtube.com/embed/aO8YWYaNoew", "https://www.youtube.com/watch?v=aO8YWYaNoew"),
            // ?t= is a cut point, not a different asset.
            ("https://www.youtube.com/watch?v=aO8YWYaNoew&t=50s", "https://www.youtube.com/watch?v=aO8YWYaNoew"),
            ("https://youtu.be/aO8YWYaNoew?si=XYZ123", "https://www.youtube.com/watch?v=aO8YWYaNoew"),

            // --- X / Twitter ---
            ("https://twitter.com/user/status/123", "https://x.com/i/status/123"),
            ("https://x.com/user/status/123?ref_src=twsrc%5Etfw", "https://x.com/i/status/123"),
            ("https://mobile.twitter.com/user/status/123", "https://x.com/i/status/123"),
            // One post, whichever handle (or none) is in front of the id.
            ("https://x.com/i/status/123", "https://x.com/i/status/123"),
            ("https://x.com/NewsDeskOne/status/123/", "https://x.com/i/status/123"),
            ("https://x.com/i/web/status/123", "https://x.com/i/status/123"),
            ("https://x.com/NewsDeskOne/status/123?s=20&t=AbCdEf", "https://x.com/i/status/123"),
            // The second video of a post with several is its own asset.
            ("https://x.com/NewsDeskOne/status/123/video/2", "https://x.com/i/status/123/video/2"),
            // Not a post: left alone.
            ("https://x.com/NewsDeskOne", "https://x.com/NewsDeskOne"),

            // --- YouTube embeds that are not one video (P14.8) ---
            ("https://www.youtube.com/embed/videoseries?list=PLabc123&index=2", "https://www.youtube.com/playlist?list=PLabc123"),
            ("https://www.youtube.com/playlist?list=PLabc123&si=x", "https://www.youtube.com/playlist?list=PLabc123"),
            ("https://www.youtube.com/embed/live_stream?channel=UCxyz", "https://www.youtube.com/embed/live_stream?channel=UCxyz"),

            // --- Facebook / TikTok ---
            ("https://m.facebook.com/watch?v=99", "https://www.facebook.com/watch?v=99"),
            ("https://vm.tiktok.com/ZMabc/", "https://www.tiktok.com/ZMabc"),
            // One Facebook video, every shape (P14.8).
            ("https://www.facebook.com/watch/?v=99&mibextid=abc", "https://www.facebook.com/watch?v=99"),
            ("https://web.facebook.com/video.php?v=99", "https://www.facebook.com/watch?v=99"),
            ("https://www.facebook.com/NewsPage/videos/99/?__cft__=x&__tn__=y", "https://www.facebook.com/watch?v=99"),
            ("https://facebook.com/NewsPage/videos/storm-in-the-port/99/", "https://www.facebook.com/watch?v=99"),
            ("https://www.facebook.com/reel/123?mibextid=abc&rdid=x", "https://www.facebook.com/reel/123"),
            ("https://www.facebook.com/share/v/AbC12/?mibextid=xyz", "https://www.facebook.com/share/v/AbC12"),
            // Instagram: post, reel and IGTV by shortcode, with or without the account.
            ("https://www.instagram.com/reel/CxYz123/?igsh=abc", "https://www.instagram.com/p/CxYz123"),
            ("https://instagram.com/p/CxYz123/?img_index=1", "https://www.instagram.com/p/CxYz123"),
            ("https://m.instagram.com/newsdesk/reel/CxYz123/", "https://www.instagram.com/p/CxYz123"),
            ("https://www.instagram.com/tv/CxYz123", "https://www.instagram.com/p/CxYz123"),
            ("https://www.instagram.com/newsdesk/", "https://www.instagram.com/newsdesk"),
            // TikTok: the account in front of the id is decoration.
            ("https://www.tiktok.com/@newsdesk/video/7301234567890?is_from_webapp=1&sender_device=pc", "https://www.tiktok.com/video/7301234567890"),
            ("https://tiktok.com/@other.account/video/7301234567890", "https://www.tiktok.com/video/7301234567890"),
            ("https://m.tiktok.com/v/7301234567890.html", "https://www.tiktok.com/video/7301234567890"),

            // --- News portals: tracking and AMP ---
            ("https://www.lifo.gr/now/sport/story?utm_source=newsletter&utm_medium=email",
             "https://www.lifo.gr/now/sport/story"),
            ("https://www.iefimerida.gr/news/story/amp", "https://www.iefimerida.gr/news/story"),
            ("https://www.iefimerida.gr/news/story?amp", "https://www.iefimerida.gr/news/story"),
            ("https://www.protothema.gr/story/?fbclid=IwAR123", "https://www.protothema.gr/story"),

            // --- Case, ports, fragments, trailing punctuation from email text ---
            ("HTTPS://WWW.Gazzetta.GR/Football/Story#comments", "https://www.gazzetta.gr/Football/Story"),
            ("https://www.in.gr:443/2026/09/19/story/", "https://www.in.gr/2026/09/19/story"),
            ("https://www.newsit.gr/story).", "https://www.newsit.gr/story"),

            // --- Parameter order must not create a duplicate ---
            ("https://example.gr/v?b=2&a=1", "https://example.gr/v?a=1&b=2"),
            ("https://example.gr/v?a=1&b=2", "https://example.gr/v?a=1&b=2"),

            // --- Bare host and scheme-less text ---
            ("www.example.gr/story", "https://www.example.gr/story"),
            ("https://example.gr", "https://example.gr/"),
        ];

        for (input, expected) in cases {
            assert_eq!(
                normalize(input),
                *expected,
                "normalizing {input}"
            );
        }
    }

    #[test]
    fn different_videos_never_collapse_together() {
        // The dangerous failure direction: two distinct assets deduplicating
        // into one means a story silently never reaches air.
        let a = normalize("https://www.youtube.com/watch?v=AAAAAAAAAAA");
        let b = normalize("https://www.youtube.com/watch?v=BBBBBBBBBBB");
        assert_ne!(a, b);

        let c = normalize("https://www.lifo.gr/now/story-one");
        let d = normalize("https://www.lifo.gr/now/story-two");
        assert_ne!(c, d);

        // Two posts by one account, and two videos of one post.
        assert_ne!(normalize("https://x.com/NewsDeskOne/status/1"), normalize("https://x.com/NewsDeskOne/status/2"));
        assert_ne!(
            normalize("https://x.com/NewsDeskOne/status/1/video/1"),
            normalize("https://x.com/NewsDeskOne/status/1/video/2")
        );

        // Same path on different hosts stays distinct.
        assert_ne!(
            normalize("https://www.lifo.gr/now/story"),
            normalize("https://www.newsit.gr/now/story")
        );

        // P14.8: two playlists, two Facebook videos, two reels, two posts, two TikToks.
        assert_ne!(
            normalize("https://www.youtube.com/embed/videoseries?list=PLone"),
            normalize("https://www.youtube.com/embed/videoseries?list=PLtwo")
        );
        assert_ne!(normalize("https://www.facebook.com/watch/?v=1"), normalize("https://www.facebook.com/watch/?v=2"));
        assert_ne!(normalize("https://www.facebook.com/Page/videos/1"), normalize("https://www.facebook.com/Page/videos/2"));
        assert_ne!(normalize("https://www.facebook.com/reel/1"), normalize("https://www.facebook.com/reel/2"));
        assert_ne!(normalize("https://www.instagram.com/reel/AAAAAAA"), normalize("https://www.instagram.com/reel/BBBBBBB"));
        // Two audio pages are not one «reel» called audio (P14.8b).
        assert_ne!(
            normalize("https://www.instagram.com/reels/audio/111111111/"),
            normalize("https://www.instagram.com/reels/audio/222222222/")
        );
        assert_ne!(normalize("https://www.tiktok.com/@a/video/1"), normalize("https://www.tiktok.com/@a/video/2"));
        // A Facebook page's video list is not one of its videos.
        assert_ne!(normalize("https://www.facebook.com/Page/videos"), normalize("https://www.facebook.com/watch?v=1"));
    }

    #[test]
    fn every_form_of_one_locker_share_is_one_key_and_two_files_are_two() {
        // P11.15a2: a share that downloads by itself, sent twice in two forms, is one job.
        let one = |forms: &[&str]| {
            let keys: Vec<String> = forms.iter().map(|u| normalize(u)).collect();
            assert!(keys.windows(2).all(|w| w[0] == w[1]), "{forms:?} -> {keys:?}");
            keys[0].clone()
        };
        let drive = one(&[
            "https://drive.google.com/file/d/1AbC_dEf-GhIjKlMn/view?usp=sharing",
            "https://drive.google.com/file/d/1AbC_dEf-GhIjKlMn/view?usp=drive_link",
            "https://drive.google.com/file/d/1AbC_dEf-GhIjKlMn/",
            "https://drive.google.com/open?id=1AbC_dEf-GhIjKlMn",
            "https://drive.google.com/uc?id=1AbC_dEf-GhIjKlMn&export=download",
        ]);
        assert_eq!(drive, "https://drive.google.com/file/d/1AbC_dEf-GhIjKlMn");
        let dropbox_old = one(&[
            "https://www.dropbox.com/s/abc123/clip.mp4?dl=0",
            "https://www.dropbox.com/s/abc123/clip.mp4?dl=1",
            "https://dropbox.com/s/abc123/clip.mp4?raw=1",
            "https://www.dropbox.com/s/abc123/clip.mp4",
        ]);
        let dropbox_new = one(&[
            "https://www.dropbox.com/scl/fi/x1y2/clip.mov?rlkey=k9k9&dl=0",
            "https://www.dropbox.com/scl/fi/x1y2/clip.mov?dl=1&rlkey=k9k9&st=abc",
        ]);
        assert!(dropbox_new.contains("rlkey=k9k9"), "the rlkey is part of the share: {dropbox_new}");
        let onedrive = one(&["https://1drv.ms/v/s!AkExample123?e=Xy1", "https://1drv.ms/v/s!AkExample123"]);
        let sharepoint = one(&[
            "https://station-my.sharepoint.com/:v:/g/personal/desk_station_example/EaBcD?e=Xy1",
            "https://station-my.sharepoint.com/:v:/g/personal/desk_station_example/EaBcD?e=Zz9&download=1",
        ]);
        // P11.15a3: a OneDrive personal share by its item id, whichever page and parameter carry it.
        let live = one(&[
            "https://onedrive.live.com/?cid=ABC&resid=ABC%21123&authkey=x",
            "https://onedrive.live.com/?resid=ABC%21123&cid=ABC&ithint=video",
            "https://onedrive.live.com/redir?resid=ABC!123&authkey=!AbCdE",
            "https://onedrive.live.com/embed?resid=ABC!123",
            "https://onedrive.live.com/?cid=ABC&id=ABC%21123",
        ]);
        assert_eq!(live, "https://onedrive.live.com/?resid=ABC!123");
        // P11.15a3: a Dropbox file is its key and rlkey, its name raw or percent-encoded.
        let dropbox_named = one(&[
            "https://www.dropbox.com/scl/fi/x1y2/%CE%B2%CE%AF%CE%BD%CF%84%CE%B5%CE%BF.mov?rlkey=k9k9&dl=0",
            "https://www.dropbox.com/scl/fi/x1y2/βίντεο.mov?rlkey=k9k9",
            "https://www.dropbox.com/scl/fi/x1y2?rlkey=k9k9",
        ]);
        assert_eq!(dropbox_named, "https://www.dropbox.com/scl/fi/x1y2?rlkey=k9k9");
        assert_eq!(dropbox_old, "https://www.dropbox.com/s/abc123");
        // P11.15a4: a Drive file is its id, with or without a resource key.
        let drive_keyed = one(&[
            "https://drive.google.com/file/d/1AbC_dEf-GhIjKlMn/view?usp=sharing&resourcekey=0-AbCdE",
            "https://drive.google.com/open?id=1AbC_dEf-GhIjKlMn&resourcekey=0-AbCdE",
            "https://drive.google.com/file/d/1AbC_dEf-GhIjKlMn/view?resourcekey=0-Other",
            "https://drive.google.com/file/d/1AbC_dEf-GhIjKlMn/view",
        ]);
        assert_eq!(drive_keyed, drive);

        // Two different files stay two.
        assert_ne!(drive, normalize("https://drive.google.com/file/d/2ZzZ_other-file00/view"));
        assert_ne!(dropbox_old, normalize("https://www.dropbox.com/s/def456/clip.mp4?dl=0"));
        assert_ne!(dropbox_new, normalize("https://www.dropbox.com/scl/fi/x1y2/clip.mov?rlkey=other1"));
        assert_ne!(onedrive, normalize("https://1drv.ms/v/s!AkOther456"));
        assert_ne!(sharepoint, normalize("https://station-my.sharepoint.com/:v:/g/personal/desk_station_example/EfGhI?e=Xy1"));
        assert_ne!(live, normalize("https://onedrive.live.com/?cid=ABC&resid=ABC%21124"));
        assert_ne!(live, normalize("https://onedrive.live.com/redir?resid=ABC!125"));
        assert_ne!(dropbox_named, normalize("https://www.dropbox.com/scl/fi/x1y3/clip.mov?rlkey=k9k9"));
        assert_ne!(drive_keyed, normalize("https://drive.google.com/file/d/2ZzZ_other-file00/view?resourcekey=0-AbCdE"));
        for u in [&drive, &dropbox_old, &dropbox_new, &dropbox_named, &drive_keyed, &onedrive, &sharepoint, &live] {
            assert_eq!(normalize(u), *u, "idempotent: {u}");
        }
    }

    /// P18.29: video K of a post is its own key; two videos of one post never
    /// collapse into one job, and the post itself keeps its key.
    #[test]
    fn each_video_of_a_post_with_several_is_its_own_key() {
        let two = normalize("https://x.com/i/status/123#omni-item=2");
        let three = normalize("https://x.com/i/status/123#omni-item=3");
        let post = normalize("https://x.com/someone/status/123");
        assert_ne!(two, three);
        assert_ne!(two, post);
        assert_ne!(three, post);
        assert_eq!(normalize("https://twitter.com/a/status/123?s=20#omni-item=2"), "https://x.com/i/status/123#omni-item=2");
        assert_eq!(two, "https://x.com/i/status/123#omni-item=2");
        assert_eq!(normalize(&two), two, "idempotent");
        assert_eq!(post, "https://x.com/i/status/123");
    }

    /// P18.29: the fragment counts nowhere else; every other key is what it was.
    #[test]
    fn the_item_fragment_changes_no_other_key() {
        for (with, without) in [
            ("https://www.example.gr/news/1#omni-item=2", "https://www.example.gr/news/1"),
            ("https://www.youtube.com/watch?v=abc#omni-item=2", "https://www.youtube.com/watch?v=abc"),
            ("https://x.com/someone/status/123/video/2#omni-item=2", "https://x.com/someone/status/123/video/2"),
            ("https://x.com/i/status/123#omni-item=1", "https://x.com/i/status/123"),
            ("https://x.com/i/status/123#omni-item=01", "https://x.com/i/status/123"),
            ("https://x.com/i/status/123#omni-item=11", "https://x.com/i/status/123"),
            ("https://x.com/i/status/123#omni-item=", "https://x.com/i/status/123"),
            ("https://x.com/i/status/123#comments", "https://x.com/i/status/123"),
            ("https://x.com/NewsDeskOne#omni-item=2", "https://x.com/NewsDeskOne"),
        ] {
            assert_eq!(normalize(with), normalize(without), "{with}");
        }
    }

    /// P25.2: item K of an Instagram album is its own key; the fragment counts on
    /// a link sent as a post only, and no key without it changed.
    #[test]
    fn each_item_of_an_album_is_its_own_key_and_no_other_key_changed() {
        let post = "https://www.instagram.com/p/AbCdEfGhIj1";
        for (sent, key) in [
            ("https://instagram.com/p/AbCdEfGhIj1/?igsh=abc#omni-item=3", "https://www.instagram.com/p/AbCdEfGhIj1#omni-item=3"),
            ("https://www.instagram.com/newsdesk/p/AbCdEfGhIj1#omni-item=20", "https://www.instagram.com/p/AbCdEfGhIj1#omni-item=20"),
            // What the keys were before, fragment or not.
            ("https://www.instagram.com/p/AbCdEfGhIj1/?img_index=3", post),
            ("https://www.instagram.com/p/AbCdEfGhIj1#omni-item=1", post),
            ("https://www.instagram.com/p/AbCdEfGhIj1#omni-item=21", post),
            ("https://www.instagram.com/p/AbCdEfGhIj1#omni-item=03", post),
            ("https://www.instagram.com/p/AbCdEfGhIj1#comments", post),
            ("https://www.instagram.com/reel/AbCdEfGhIj1/#omni-item=3", post),
            ("https://www.instagram.com/newsdesk/reel/AbCdEfGhIj1/", post),
            ("https://www.instagram.com/tv/AbCdEfGhIj1/#omni-item=3", post),
            ("https://www.instagram.com/newsdesk/#omni-item=3", "https://www.instagram.com/newsdesk"),
            ("https://www.instagram.com/reels/audio/123456789/#omni-item=3", "https://www.instagram.com/reels/audio/123456789"),
            ("https://www.instagram.com/p/AbC#omni-item=3", "https://www.instagram.com/p/AbC"),
            ("https://www.facebook.com/watch?v=1#omni-item=3", "https://www.facebook.com/watch?v=1"),
            ("https://x.com/i/status/123#omni-item=11", "https://x.com/i/status/123"),
        ] {
            assert_eq!(normalize(sent), key, "{sent}");
            assert_eq!(normalize(key), key, "idempotent: {key}");
        }
    }

    #[test]
    fn instagram_post_is_a_link_sent_as_a_post_only() {
        for url in [
            "https://www.instagram.com/p/AbCdEfGhIj1/",
            "https://instagram.com/p/AbCdEfGhIj1?igsh=abc&img_index=2",
            "https://m.instagram.com/newsdesk/p/AbCdEfGhIj1/",
            "www.instagram.com/p/AbCdEfGhIj1",
        ] {
            assert_eq!(instagram_post(url).as_deref(), Some("https://www.instagram.com/p/AbCdEfGhIj1"), "{url}");
            assert_eq!(x_post(url), None, "{url}");
        }
        for url in [
            "https://www.instagram.com/reel/AbCdEfGhIj1/",
            "https://www.instagram.com/reels/AbCdEfGhIj1/",
            "https://www.instagram.com/newsdesk/reel/AbCdEfGhIj1/",
            "https://www.instagram.com/tv/AbCdEfGhIj1/",
            "https://www.instagram.com/p/AbCdEfGhIj1#omni-item=2",
            "https://www.instagram.com/newsdesk/",
            "https://www.instagram.com/p/",
            "https://www.instagram.com/stories/newsdesk/123456789",
            "https://www.example.org/p/AbCdEfGhIj1",
            "https://x.com/i/status/123",
            "attachment://p/AbCdEfGhIj1",
        ] {
            assert_eq!(instagram_post(url), None, "{url}");
        }
    }

    #[test]
    fn an_album_item_url_round_trips_and_nothing_else_is_one() {
        let post = instagram_post("https://instagram.com/newsdesk/p/AbCdEfGhIj1/?igsh=abc").unwrap();
        for k in 2..=MAX_ALBUM_ITEMS {
            let item = with_post_item(&post, k);
            assert_eq!(post_item(&item), Some((post.as_str(), k)), "{item}");
            assert_eq!(normalize(&item), item, "the item URL is its own key");
        }
        for url in [
            "https://www.instagram.com/p/AbCdEfGhIj1",
            "https://www.instagram.com/p/AbCdEfGhIj1#omni-item=0",
            "https://www.instagram.com/p/AbCdEfGhIj1#omni-item=1",
            "https://www.instagram.com/p/AbCdEfGhIj1#omni-item=21",
            "https://www.instagram.com/p/AbCdEfGhIj1#omni-item=02",
            "https://www.instagram.com/reel/AbCdEfGhIj1#omni-item=2",
            "https://www.instagram.com/newsdesk#omni-item=2",
            "https://x.com/i/status/123#omni-item=11",
        ] {
            assert_eq!(post_item(url), None, "{url}");
        }
    }

    #[test]
    fn x_post_is_a_whole_post_only() {
        for url in [
            "https://x.com/NewsDeskOne/status/123",
            "https://x.com/i/status/123",
            "https://x.com/i/web/status/123",
            "https://twitter.com/NewsDeskOne/status/123?s=20&t=AbC",
            "https://mobile.twitter.com/NewsDeskOne/status/123/",
        ] {
            assert_eq!(x_post(url).as_deref(), Some("https://x.com/i/status/123"), "{url}");
        }
        for url in [
            "https://x.com/NewsDeskOne/status/123/video/2",
            "https://x.com/NewsDeskOne/status/123/photo/1",
            "https://x.com/i/status/123#omni-item=2",
            "https://x.com/NewsDeskOne",
            "https://x.com/i/lists/456",
            "https://www.youtube.com/playlist?list=PLabc123",
            "https://www.youtube.com/@NewsDeskOne/videos",
            "https://www.example.gr/i/status/123",
            "attachment://clip/1",
        ] {
            assert_eq!(x_post(url), None, "{url}");
        }
    }

    #[test]
    fn an_item_url_round_trips_and_nothing_else_is_one() {
        let post = x_post("https://x.com/NewsDeskOne/status/123").unwrap();
        for k in 2..=MAX_POST_ITEMS {
            let item = with_post_item(&post, k);
            assert_eq!(post_item(&item), Some((post.as_str(), k)), "{item}");
            assert_eq!(normalize(&item), item, "the item URL is its own key");
        }
        for url in [
            "https://x.com/i/status/123#omni-item=0",
            "https://x.com/i/status/123#omni-item=1",
            "https://x.com/i/status/123#omni-item=11",
            "https://x.com/i/status/123#omni-item=02",
            "https://x.com/i/status/123#omni-item=2x",
            "https://x.com/i/status/123",
            "https://x.com/i/status/123/video/2#omni-item=2",
            "https://www.example.gr/news/1#omni-item=2",
        ] {
            assert_eq!(post_item(url), None, "{url}");
        }
    }

    #[test]
    fn normalization_is_idempotent() {
        for url in [
            "https://youtu.be/mOMyiwJCX6I?si=abc",
            "https://m.youtube.com/shorts/xyz?feature=share",
            "https://twitter.com/u/status/1?ref_src=x",
            "https://www.iefimerida.gr/news/story/amp",
            // The P14.8 keys.
            "https://www.youtube.com/embed/videoseries?list=PLabc123&index=2",
            "https://www.youtube.com/embed/live_stream?channel=UCxyz",
            "https://www.facebook.com/NewsPage/videos/storm/99/?__cft__=x",
            "https://www.facebook.com/reel/123?mibextid=abc",
            "https://m.instagram.com/newsdesk/reel/CxYz123/?igsh=abc",
            "https://www.instagram.com/reels/audio/123456789/",
            "https://www.tiktok.com/@newsdesk/video/7301234567890?is_from_webapp=1",
            "https://m.tiktok.com/v/7301234567890.html",
        ] {
            let once = normalize(url);
            let twice = normalize(&once);
            assert_eq!(once, twice, "normalize is not idempotent for {url}");
        }
    }

    #[test]
    fn non_http_schemes_pass_through() {
        // Email attachments are enqueued as attachment:// sources (plan P4.6)
        // and must still produce a stable, unique dedup key.
        let a = normalize("attachment://AAMkAGI2/att-1");
        let b = normalize("attachment://AAMkAGI2/att-2");
        assert_ne!(a, b);
        assert!(a.starts_with("attachment://"));
    }

    #[test]
    fn empty_and_garbage_input_is_safe() {
        assert_eq!(normalize(""), "");
        assert_eq!(normalize("   "), "");
        // Not a URL, but must not panic and must still self-dedup.
        let g = normalize("not a url at all");
        assert_eq!(g, normalize("not a url at all"));
    }

    #[test]
    fn registrable_domain_for_routing_and_cookie_jars() {
        assert_eq!(registrable_domain("https://www.youtube.com/watch?v=1").as_deref(), Some("youtube.com"));
        assert_eq!(registrable_domain("https://youtu.be/1").as_deref(), Some("youtube.com"));
        assert_eq!(registrable_domain("https://twitter.com/u/status/1").as_deref(), Some("x.com"));
        assert_eq!(registrable_domain("https://www.in.gr/story").as_deref(), Some("in.gr"));
        assert_eq!(registrable_domain("https://sport.protothema.gr/x").as_deref(), Some("protothema.gr"));
        // Two-label public suffix.
        assert_eq!(registrable_domain("https://www.theguardian.co.uk/x").as_deref(), Some("theguardian.co.uk"));
        assert!(registrable_domain("").is_none());
        // The whole Public Suffix List (P14.6): deeper suffixes, and an address is its own.
        assert_eq!(registrable_domain("https://news.site.com.gr/a").as_deref(), Some("site.com.gr"));
        assert_eq!(registrable_domain("https://www.ypes.gov.gr/a").as_deref(), Some("ypes.gov.gr"));
        assert_eq!(registrable_domain("https://www.pio.gov.cy/a").as_deref(), Some("pio.gov.cy"), "a suffix the old table lacked");
        assert_eq!(registrable_domain("http://192.168.10.4:8080/x").as_deref(), Some("192.168.10.4"));
    }

    /// P14.6: a log line names the site, never the address with its path and query.
    #[test]
    fn a_log_line_names_the_site_never_the_address() {
        assert_eq!(site_for_log("https://www.news.example.gr/story/1?token=abc#t"), "example.gr");
        assert_eq!(site_for_log("https://x.com/someone/status/1?s=20"), "x.com");
        assert_eq!(site_for_log("attachment://clip.mp4"), "a non-web link");
        assert!(!site_for_log("https://cdn.news.example/v.mp4?sig=SECRET").contains("SECRET"));
    }
}
