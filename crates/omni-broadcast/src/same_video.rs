//! Whether two addresses are one video (P22.3). One video on air twice is the
//! worst thing an article's automatic siblings could do, so every doubt here
//! is "the same". Pure: addresses and lengths only, nothing is fetched.

use crate::downloader::{is_manifest, is_plain_file, is_video_platform};

/// Two lengths this close (seconds, inclusive) are one video's.
pub const SAME_LENGTH_SECS: f64 = 1.0;

/// The shortest text of an address that can name a video.
const MIN_ID_LEN: usize = 8;

/// Query parameters (lower-cased) that sign, expire or cache-bust an address:
/// two videos of one page share them, and one video gets new ones every time.
const SIGNING_PARAMS: &[&str] = &[
    "token", "exp", "expires", "expiry", "signature", "sig", "sign", "key-pair-id", "policy", "hdnts", "hdnea",
    "hdntl", "md5", "auth", "_", "ts", "nonce", "session", "sessionid", "jwt",
];

/// Parameters that sign on one site and name the video on another: a signature
/// only when the value looks like one ([`looks_signed`]).
const MAYBE_SIGNING_PARAMS: &[&str] = &["hash", "e", "t", "sid", "st"];

/// Those of them that hold a text, not a time: even a long one may be the video's id.
const MAYBE_ID_PARAMS: &[&str] = &["hash", "sid"];

/// File and folder words that name no video.
const GENERIC_WORDS: &[&str] = &[
    "master", "playlist", "index", "manifest", "chunklist", "prog", "hls", "dash", "video", "videos", "media", "file", "stream",
    "main", "output", "source", "default", "mp4", "ld", "sd", "hd", "shd", "fhd", "uhd", "hq", "mq", "lq", "h264", "h265", "avc", "hevc",
];

/// Why two addresses are one video.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SameBy {
    /// One dedup key.
    Key,
    /// One address but for its signature, or a media id both name.
    MediaId,
}

/// Whether the two addresses name one video. Two platform posts are compared by
/// dedup key alone: their addresses share account names.
pub fn same_address(a: &str, b: &str) -> Option<SameBy> {
    if omni_core::urlnorm::normalize(a) == omni_core::urlnorm::normalize(b) {
        return Some(SameBy::Key);
    }
    if is_video_platform(a) && is_video_platform(b) {
        return None;
    }
    let same = unsigned(a).is_some_and(|x| unsigned(b).as_ref() == Some(&x)) || {
        let ids = media_ids(b);
        media_ids(a).iter().any(|i| ids.contains(i))
    };
    same.then_some(SameBy::MediaId)
}

/// Whether both lengths are known and close enough to be one video's.
pub fn same_length(a: Option<f64>, b: Option<f64>) -> bool {
    matches!((a, b), (Some(a), Some(b)) if (a - b).abs() <= SAME_LENGTH_SECS)
}

/// Whether both lengths are known and cannot be one video's.
pub fn different_length(a: Option<f64>, b: Option<f64>) -> bool {
    matches!((a, b), (Some(a), Some(b)) if (a - b).abs() > SAME_LENGTH_SECS)
}

/// Two files of one server whose names differ are one video only when their
/// lengths are equal to the frame (seconds, inclusive; P22.8).
pub const SAME_FILE_LENGTH_SECS: f64 = 0.05;

/// Whether both lengths are known and equal to the frame: one clip uploaded
/// twice. For the pairs of [`two_files_of_one_site`].
pub fn equal_length(a: Option<f64>, b: Option<f64>) -> bool {
    // The added part is for the rounding of the subtraction only.
    matches!((a, b), (Some(a), Some(b)) if (a - b).abs() <= SAME_FILE_LENGTH_SECS + 1e-6)
}

/// Whether both addresses are whole video files on one server whose own names
/// differ when the rendition words are left out (`fire1.mp4` and `fire2.mp4`,
/// `clip-1.mp4` and `clip-2.mp4`; not `clip_720p.mp4` and `clip_1080p.mp4`, nor
/// `a/video.mp4` and `b/video.mp4`).
pub fn two_files_of_one_site(a: &str, b: &str) -> bool {
    let file = |raw: &str| {
        let u = url::Url::parse(raw).ok()?;
        let host = (u.host_str()?.to_ascii_lowercase(), u.port_or_known_default());
        let name = own_file_name(u.path_segments()?.next_back()?)?;
        (is_plain_file(raw) && !is_video_platform(raw)).then_some((host, name))
    };
    matches!((file(a), file(b)), (Some((ha, na)), Some((hb, nb))) if ha == hb && na != nb)
}

/// The words of a file's name that are no rendition's, in lower case; `None`
/// when it has no other. A height written onto a word (`clip720p`) goes too.
fn own_file_name(segment: &str) -> Option<String> {
    let lower = stem(segment).to_ascii_lowercase();
    let words: Vec<&str> = lower
        .split(['-', '_', '.'])
        .filter(|t| !is_generic(t))
        .map(|t| t.strip_suffix('p').map(|h| h.trim_end_matches(|c: char| c.is_ascii_digit())).filter(|w| is_rendition(&t[w.len()..])).unwrap_or(t))
        .collect();
    (!words.is_empty()).then(|| words.join("-"))
}

fn is_signing(key: &str, value: &str) -> bool {
    let k = key.to_ascii_lowercase();
    SIGNING_PARAMS.contains(&k.as_str())
        || k.starts_with("x-amz-")
        || k.starts_with("utm_")
        || (MAYBE_SIGNING_PARAMS.contains(&k.as_str()) && looks_signed(value))
}

/// A signature (16 characters or more) or a time (10 to 13 digits).
fn looks_signed(value: &str) -> bool {
    value.len() >= 16 || ((10..=13).contains(&value.len()) && value.bytes().all(|b| b.is_ascii_digit()))
}

/// The query without the parameters `signs` says only sign it, sorted.
fn query_without(u: &url::Url, signs: impl Fn(&str, &str) -> bool) -> Vec<(String, String)> {
    let mut query: Vec<(String, String)> =
        u.query_pairs().filter(|(k, v)| !signs(k, v)).map(|(k, v)| (k.into_owned(), v.into_owned())).collect();
    query.sort();
    query
}

/// What the query names, its signature left out.
fn naming_query(url: &str) -> Option<Vec<(String, String)>> {
    Some(query_without(&url::Url::parse(url).ok()?, is_signing))
}

/// The address without the parameters that only sign it: a stream found again
/// later has a new signature and the same rest.
pub fn unsigned(url: &str) -> Option<String> {
    address_without(url, is_signing)
}

/// [`unsigned`], a `hash` or `sid` kept whatever it looks like.
fn unsigned_certain(url: &str) -> Option<String> {
    address_without(url, |k, v| is_signing(k, v) && !MAYBE_ID_PARAMS.contains(&k.to_ascii_lowercase().as_str()))
}

fn address_without(url: &str, signs: impl Fn(&str, &str) -> bool) -> Option<String> {
    let u = url::Url::parse(url).ok()?;
    let host = u.host_str()?.to_ascii_lowercase();
    let mut out = format!("{host}:{}{}", u.port_or_known_default().unwrap_or(0), u.path());
    for (k, v) in query_without(&u, signs) {
        out.push_str(&format!("&{k}={v}"));
    }
    Some(out)
}

/// The video's id in the address of a player whose address form is known. Its
/// other long texts (JW's player id, Brightcove's account, glomex's
/// integration) are the site's, on every one of its videos.
fn player_video_id(u: &url::Url) -> Option<String> {
    let host = u.host_str()?.to_ascii_lowercase();
    let under = |d: &str| host == d || host.ends_with(&format!(".{d}"));
    let query = |name: &str| u.query_pairs().find(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v.into_owned());
    if under("jwplayer.com") || under("jwplatform.com") {
        return u.path_segments()?.find_map(|s| {
            let head = s.get(..8)?;
            let rest = &s[8..];
            let id = head.bytes().all(|b| b.is_ascii_alphanumeric()) && (rest.is_empty() || rest.starts_with(['-', '.']));
            (id && !matches!(head, "previews" | "playlist" | "manifest")).then(|| head.to_string())
        });
    }
    if under("brightcove.net") || under("brightcove.com") {
        return query("videoId");
    }
    if under("glomex.com") {
        return query("playlistId");
    }
    None
}

fn is_rendition(token: &str) -> bool {
    let t = token.to_ascii_lowercase();
    let digits = |s: &str| (2..=4).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_digit());
    let known = ["144", "240", "270", "360", "404", "432", "480", "540", "576", "720", "1080", "1440", "2160"].contains(&t.as_str());
    let rate = |s: &str| !s.is_empty() && s.len() <= 5 && s.bytes().all(|b| b.is_ascii_digit());
    known
        || t.strip_suffix('p').is_some_and(digits)
        || t.split_once('x').is_some_and(|(w, h)| digits(w) && digits(h))
        || t.strip_suffix("kbps").is_some_and(rate)
        || t.strip_suffix('k').is_some_and(rate)
}

fn is_generic(token: &str) -> bool {
    token.is_empty() || is_rendition(token) || GENERIC_WORDS.contains(&token.to_ascii_lowercase().as_str())
}

/// `2026-12-21`, `20261221`: a folder's date, shared by all the day's videos.
fn is_date(text: &str) -> bool {
    let d: String = text.chars().filter(|c| !matches!(c, '-' | '_')).collect();
    if d.len() != 8 || !d.bytes().all(|b| b.is_ascii_digit()) {
        return false;
    }
    let n = |r: std::ops::Range<usize>| d[r].parse::<u32>().unwrap_or(0);
    let (ymd, dmy) = ((n(0..4), n(4..6), n(6..8)), (n(4..8), n(2..4), n(0..2)));
    [ymd, dmy].iter().any(|(y, m, day)| (1990..2100).contains(y) && (1..=12).contains(m) && (1..=31).contains(day))
}

fn is_id(text: &str) -> bool {
    text.len() >= MIN_ID_LEN && text.bytes().any(|b| b.is_ascii_digit()) && !is_date(text)
}

fn is_uuid(text: &str) -> bool {
    text.len() == 36
        && text.bytes().enumerate().all(|(i, b)| if matches!(i, 8 | 13 | 18 | 23) { b == b'-' } else { b.is_ascii_hexdigit() })
}

/// The ids one piece of text (a path segment without its extension, a query
/// value) may name a video by.
fn ids_in(text: &str, out: &mut Vec<String>) {
    let mut add = |s: String| {
        if is_id(&s) && !out.contains(&s) {
            out.push(s);
        }
    };
    for piece in text.split(|c: char| !(c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))) {
        // A UUID is one id, never its parts.
        let mut rest = piece.to_string();
        while let Some(at) = (0..rest.len().saturating_sub(35)).find(|i| is_uuid(&rest[*i..*i + 36])) {
            add(rest[at..at + 36].to_ascii_lowercase());
            rest.replace_range(at..at + 36, "-");
        }
        let parts: Vec<&str> = rest.split(['-', '_']).filter(|t| !is_generic(t)).collect();
        add(parts.join("-"));
        for p in parts {
            add(p.to_string());
        }
    }
}

/// A path segment without a short file extension.
fn stem(segment: &str) -> &str {
    match segment.rsplit_once('.') {
        Some((s, ext)) if !s.is_empty() && (2..=5).contains(&ext.len()) && ext.bytes().all(|b| b.is_ascii_alphanumeric()) => s,
        _ => segment,
    }
}

/// The texts of `url` that may name its video: path segments, file stems and
/// query values of 8 or more letters, digits, `-` and `_` with a digit, the
/// rendition words (`1080p`, `hd`, `master`) taken out. Not a folder's date,
/// not a signature, and for a known player only its own video id.
pub fn media_ids(url: &str) -> Vec<String> {
    let mut out = Vec::new();
    let Ok(u) = url::Url::parse(url) else { return out };
    if let Some(id) = player_video_id(&u) {
        return vec![id];
    }
    for s in u.path_segments().into_iter().flatten() {
        ids_in(stem(s), &mut out);
    }
    for (_, v) in u.query_pairs().filter(|(k, v)| !is_signing(k, v)) {
        ids_in(&v, &mut out);
    }
    out
}

/// What names the file: the last path segment that is not only rendition and
/// generic words (`…/clip2/720p/index.m3u8` is `clip2`), and the path up to it.
fn file_name(url: &str) -> Option<(String, String)> {
    let u = url::Url::parse(url).ok()?;
    let segments: Vec<&str> = u.path_segments()?.collect();
    segments.iter().enumerate().rev().find_map(|(i, s)| {
        let name: Vec<&str> = stem(s).split(['-', '_', '.']).filter(|t| !is_generic(t)).collect();
        (!name.is_empty()).then(|| (name.join("-"), segments[..i].join("/")))
    })
}

/// Whether both files have one name on one site and one query but for its
/// signature (`play.mp4?id=7` is not `play.mp4?id=8`), wherever their folders are.
fn same_name(a: &str, b: &str) -> bool {
    use omni_core::urlnorm::registrable_domain;
    registrable_domain(a).is_some()
        && registrable_domain(a) == registrable_domain(b)
        && naming_query(a) == naming_query(b)
        && matches!((file_name(a), file_name(b)), (Some((x, _)), Some((y, _))) if x == y)
}

/// How many folders right above the file the two addresses share.
fn shared_folders(a: &str, b: &str) -> usize {
    let (Some((_, a)), Some((_, b))) = (file_name(a), file_name(b)) else { return 0 };
    a.rsplit('/').zip(b.rsplit('/')).take_while(|(x, y)| x == y).count()
}

fn same_folder(a: &str, b: &str) -> bool {
    matches!((file_name(a), file_name(b)), (Some((_, x)), Some((_, y))) if x == y)
}

/// Whether the two addresses are one file or one rendition set: as
/// [`same_address`], or one file name on one site. Never two addresses whose
/// queries name different things.
pub fn one_file(a: &str, b: &str) -> bool {
    naming_query(a) == naming_query(b) && (same_address(a, b).is_some() || (!is_video_platform(a) && same_name(a, b)))
}

/// Whether both addresses are playlists (HLS, DASH) of one site (P26.2). A player asks for the list
/// of a video's levels and then for a level, and servers name the two in ways no rule on names can
/// tell from two videos (`one.mp4/playlist.m3u8`, `one.mp4/chunklist_w17.m3u8`): only lengths can.
pub fn two_playlists_of_one_site(a: &str, b: &str) -> bool {
    use omni_core::urlnorm::registrable_domain;
    is_manifest(a) && is_manifest(b) && registrable_domain(a).is_some() && registrable_domain(a) == registrable_domain(b)
}

/// Which of `streams` are the video at `queued`, an address an earlier look
/// gave: the very address when it is there; else, for a stream (a platform
/// post's address never changes), the same but for its signature; else the
/// same file name and query on the site (a token in the path), of several the
/// one whose nearest folders agree, and all of them when that does not tell;
/// else a shared media id. Too many is a job in review, too few is one video on
/// air twice.
pub fn matches_of(streams: &[String], queued: &str) -> Vec<usize> {
    let pick = |test: &dyn Fn(&str) -> bool| -> Vec<usize> { (0..streams.len()).filter(|i| test(&streams[*i])).collect() };
    let by_key = pick(&|u| same_address(u, queued) == Some(SameBy::Key));
    if !by_key.is_empty() || is_video_platform(queued) || !queued.starts_with("http") {
        return by_key;
    }
    let target = unsigned(queued);
    let tests: [&dyn Fn(&str) -> bool; 3] = [
        &|u| target.is_some() && unsigned(u) == target,
        &|u| !is_video_platform(u) && same_name(u, queued),
        &|u| !is_video_platform(u) && same_address(u, queued).is_some(),
    ];
    let hits = tests.iter().map(|t| pick(t)).find(|hits| !hits.is_empty()).unwrap_or_default();
    let nearest = hits.iter().map(|i| shared_folders(&streams[*i], queued)).max().unwrap_or(0);
    let near: Vec<usize> = hits.iter().copied().filter(|i| shared_folders(&streams[*i], queued) == nearest).collect();
    if near.len() == 1 { near } else { hits }
}

/// What a page shows of a video whose address expired ([`found_again`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FoundAgain {
    /// The same address but for its signature, or another rendition beside it.
    Certain(String),
    /// Probably it; only its length can prove it is not another video.
    IfLengthAgrees(String),
    /// Not there, or which one it is cannot be told: a person decides.
    No,
}

/// How well `url` is the video at `known`: 3 the same address but for its
/// signature, 2 the same but for a text that may be an id, or the same file
/// name in the same folder, 1 the same name in another folder, 0 not.
fn likeness(url: &str, known: &str) -> u8 {
    if is_video_platform(url) || is_video_platform(known) {
        return 0;
    }
    if unsigned_certain(url).is_some_and(|u| unsigned_certain(known) == Some(u)) {
        3
    } else if unsigned(url).is_some_and(|u| unsigned(known) == Some(u)) || (same_name(url, known) && same_folder(url, known)) {
        2
    } else {
        u8::from(same_name(url, known))
    }
}

/// The one of `streams` that is the video at `lost`, whose address expired
/// (P22.3 D). `others`: the addresses of the article's other videos (its job's
/// own, the other siblings'). More than one address as good, or one that is as
/// good for another video, is `No`: the wrong pick would put one video on air
/// twice under this one's name.
pub fn found_again(streams: &[String], lost: &str, others: &[String]) -> FoundAgain {
    let best = streams.iter().map(|u| likeness(u, lost)).max().unwrap_or(0);
    if best == 0 {
        return FoundAgain::No;
    }
    let hits: Vec<&String> = streams.iter().filter(|u| likeness(u, lost) == best).collect();
    let first = hits[0];
    // Alike but for a signature is not one: a site may name its videos only by a `token`.
    let one = hits.iter().all(|u| *u == first);
    if !one || others.iter().any(|o| likeness(first, o) >= best) {
        return FoundAgain::No;
    }
    let beside = same_name(first, lost) && same_folder(first, lost) && unsigned(first) != unsigned(lost);
    if best == 3 || beside {
        FoundAgain::Certain(first.clone())
    } else {
        FoundAgain::IfLengthAgrees(first.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(v: &[&str]) -> Vec<String> {
        v.iter().map(|x| x.to_string()).collect()
    }

    #[test]
    fn a_player_and_its_own_manifest_are_one_video() {
        let iframe = "https://cdn.jwplayer.com/players/AbCd1234-PlAyEr01.html";
        assert_eq!(same_address(iframe, "https://cdn.jwplayer.com/manifests/AbCd1234.m3u8"), Some(SameBy::MediaId));
        assert_eq!(same_address(iframe, "https://cdn.jwplayer.com/videos/AbCd1234-Xy12Zw34.mp4"), Some(SameBy::MediaId));
        // The site's player id is on every one of its videos: it names none.
        assert_eq!(same_address(iframe, "https://cdn.jwplayer.com/players/EfGh5678-PlAyEr01.html"), None);
        let bc = |id: &str| format!("https://players.brightcove.net/1160438696001/default_default/index.html?videoId={id}");
        assert_eq!(same_address(&bc("6300000000001"), &bc("6300000000002")), None);
        let gl = |id: &str| format!("https://player.glomex.com/integration/1/iframe-player.html?integrationId=40599fixture0001&playlistId={id}");
        assert_eq!(same_address(&gl("v-fixtureclip01"), &gl("v-fixtureclip02")), None);
    }

    #[test]
    fn renditions_and_new_signatures_are_one_video() {
        let a = "https://cdn.portal.example/v/abcd1234/master.m3u8?token=one1234567";
        for b in [
            "https://cdn.portal.example/v/abcd1234/720p/index.m3u8?token=two1234567",
            "https://files.portal.example/mp4/abcd1234_1080p.mp4",
            "https://play.portal.example/?id=abcd1234",
        ] {
            assert_eq!(same_address(a, b), Some(SameBy::MediaId), "{b}");
        }
        assert_eq!(
            same_address("https://cdn.portal.example/clip.mp4?token=aaaa1111", "https://cdn.portal.example/clip.mp4?token=bbbb2222"),
            Some(SameBy::MediaId)
        );
        assert_eq!(same_address("http://127.0.0.1:81/a/clip.mp4", "http://127.0.0.1:82/a/clip.mp4"), None, "another server");
    }

    #[test]
    fn a_date_folder_and_a_shared_signature_name_no_video() {
        let u = |f: &str| format!("https://cdn.portal.example/20261221/2026-12-21/{f}.mp4?expires=1797800000&Key-Pair-Id=K1234567890");
        assert_eq!(same_address(&u("one"), &u("two")), None);
        assert_eq!(media_ids("https://cdn.portal.example/uploads/fire-1080p.mp4"), Vec::<String>::new());
        // A UUID is one id, not its parts.
        let id = "11111111-2222-4333-8444-555555555555";
        assert_eq!(media_ids(&format!("https://cdn.portal.example/mmid-{id}/hd.mp4")), s(&[id]));
    }

    #[test]
    fn two_platform_posts_are_compared_by_their_key_only() {
        let p = |n: u32| format!("https://www.facebook.com/examplepage2026/videos/{n}/");
        assert_eq!(same_address(&p(111111111), &p(222222222)), None);
    }

    #[test]
    fn a_queued_stream_is_known_again_under_a_new_address() {
        let q = "https://cdn.portal.example/tokenAAAA1111/site12345/clip2.mp4?e=1797800000";
        let all = s(&[
            "https://cdn.portal.example/tokenBBBB2222/site12345/clip1.mp4?e=1797900000",
            "https://cdn.portal.example/tokenBBBB2222/site12345/clip2.mp4?e=1797900000",
        ]);
        assert_eq!(matches_of(&all, q), vec![1], "by its file name, not by the site's own id");
        // Its very address there: nothing else is it.
        let both = s(&["https://cdn.portal.example/a/video.mp4", "https://cdn.portal.example/b/video.mp4"]);
        assert_eq!(matches_of(&both, &both[1]), vec![1]);
        // Of two files of one name, the one in the queued one's folder; when no
        // folder tells, both.
        let q = "https://cdn.portal.example/tokA/222/clip.mp4";
        let two = s(&["https://cdn.portal.example/tokB/111/clip.mp4", "https://cdn.portal.example/tokB/222/clip.mp4"]);
        assert_eq!(matches_of(&two, q), vec![1]);
        assert_eq!(matches_of(&s(&[&two[0], "https://cdn.portal.example/tokB/333/clip.mp4"]), q), vec![0, 1]);
        // The query names the video: another id is another video.
        let u = |id: u32| format!("https://cdn.portal.example/play.mp4?id={id}");
        assert_eq!(matches_of(&[u(7)], &u(8)), Vec::<usize>::new());
    }

    /// Negative control: comparing the hits without their signatures takes the first one.
    #[test]
    fn two_addresses_that_differ_only_in_a_signature_are_not_certain() {
        let lost = "https://cdn.portal.example/get.m3u8?token=old1234567890abcdef";
        let one = "https://cdn.portal.example/get.m3u8?token=new1234567890abcdef";
        let two = "https://cdn.portal.example/get.m3u8?token=two1234567890abcdef";
        assert!(matches!(found_again(&s(&[one, two]), lost, &[]), FoundAgain::No));
        assert!(!matches!(found_again(&s(&[one]), lost, &[]), FoundAgain::No));
    }

    #[test]
    fn a_lost_stream_is_found_again_only_when_it_is_certain() {
        use FoundAgain::{Certain, IfLengthAgrees, No};
        let find = |streams: &[&str], lost: &str, others: &[&str]| found_again(&s(streams), lost, &s(others));
        let lost = "https://cdn.portal.example/v/clip2.mp4?token=old11111";
        let fresh = "https://cdn.portal.example/v/clip2.mp4?token=new22222";
        assert_eq!(find(&["https://cdn.portal.example/v/clip1.mp4", fresh], lost, &[]), Certain(fresh.into()));
        // Only the site's id is shared: the article's first video, not this one.
        let lost = "https://cdn.portal.example/site12345/clip2.mp4";
        assert_eq!(find(&["https://cdn.portal.example/site12345/clip1.mp4"], lost, &[]), No);
        // Two files of the name: which one is not certain.
        let two = ["https://cdn.portal.example/t1/a/clip2.mp4", "https://cdn.portal.example/t1/b/clip2.mp4"];
        assert_eq!(find(&two, lost, &[]), No);
        // One file of the name in another folder: a new token in the path, or
        // another video. Its length decides.
        assert_eq!(find(&two[..1], lost, &[]), IfLengthAgrees(two[0].into()));
        // Another rendition beside it is it.
        let hd = "https://cdn.portal.example/v/clip2_1080p.mp4";
        assert_eq!(find(&[hd], "https://cdn.portal.example/v/clip2_720p.mp4", &[]), Certain(hd.into()));
    }

    /// Review of P22.3: the article's first video, whose file has the same name
    /// or the same path, was taken for the lost one, and aired twice.
    #[test]
    fn another_video_of_the_article_is_never_the_lost_one() {
        use FoundAgain::{Certain, IfLengthAgrees, No};
        let find = |streams: &[&str], lost: &str, others: &[&str]| found_again(&s(streams), lost, &s(others));
        let (own, lost) = ("https://cdn.portal.example/media/111/clip.mp4", "https://cdn.portal.example/media/222/clip.mp4");
        assert!(!matches!(find(&[own], lost, &[]), Certain(_)));
        assert_eq!(find(&[own], lost, &[own]), No);
        // The query names the video.
        for (a, b) in [("id=7", "id=8"), ("hash=abc", "hash=abd"), ("e=7", "e=8"), ("t=1", "t=2"), ("sid=70", "sid=80"), ("st=a", "st=b")] {
            let u = |q: &str| format!("https://cdn.portal.example/play.mp4?{q}");
            assert_eq!(find(&[&u(a)], &u(b), &[]), No, "{a} for {b}");
        }
        // A long `hash` is a signature on most sites and the id on some.
        let u = |h: &str| format!("https://cdn.portal.example/play.mp4?hash={h}");
        let (a, b) = (u("0123456789abcdef0123"), u("fedcba98765432100123"));
        assert_eq!(find(&[&a], &b, &[]), IfLengthAgrees(a.clone()));
        assert_eq!(find(&[&a, &u("aaaabbbbccccdddd0000")], &b, &[]), No);
        // A time is not an id.
        let t = |e: u64| format!("https://cdn.portal.example/play.mp4?st={e}&e={}", e + 3600);
        assert_eq!(find(&[&t(1797900000)], &t(1797800000), &[]), Certain(t(1797900000)));
    }

    #[test]
    fn two_players_whose_queries_differ_are_not_one_file() {
        let u = |q: &str| format!("https://cdn.portal.example/abcd1234/master.m3u8{q}");
        assert!(!one_file(&u("?id=1"), &u("?id=2")));
        assert!(one_file(&u(""), "https://cdn.portal.example/abcd1234/720p/index.m3u8"));
    }

    #[test]
    fn lengths_within_a_second_are_one_video() {
        assert!(same_length(Some(30.0), Some(31.0)) && !same_length(Some(30.0), Some(31.1)));
        assert!(!same_length(None, Some(30.0)) && !different_length(None, Some(30.0)));
        assert!(different_length(Some(30.0), Some(31.1)));
    }

    /// P22.8: which two files' names tell two videos apart.
    #[test]
    fn two_files_of_one_site_need_names_of_their_own() {
        let u = |f: &str| format!("https://www.portal.example/uploads/{f}");
        let table = [
            ("fire1.mp4", "fire2.mp4", true),
            ("fire-1.mp4", "fire-2.mp4", true),
            ("fire.mp4", "fire_1.mp4", true),
            ("fire.mp4?v=1", "crowd-fire.MOV", true),
            ("fire_720p.mp4", "fire_1080p.mp4", false),
            ("fire720p.mp4", "fire1080p.mp4", false),
            ("fire-hd.mp4", "Fire.m4v", false),
            ("a/video.mp4", "b/video.mp4", false),
            ("a/hd.mp4", "b/sd.mp4", false),
            ("fire1.mp4", "fire2.m3u8", false),
            ("fire1.mp4", "fire2", false),
        ];
        for (a, b, two) in table {
            assert_eq!(two_files_of_one_site(&u(a), &u(b)), two, "{a} {b}");
            assert_eq!(two_files_of_one_site(&u(b), &u(a)), two, "{b} {a}");
        }
        assert!(!two_files_of_one_site(&u("fire1.mp4"), "https://cdn.portal.example/uploads/fire2.mp4"));
        assert!(equal_length(Some(10.17), Some(10.19)) && equal_length(Some(10.17), Some(10.22)) && !equal_length(Some(10.17), Some(10.23)));
        assert!(!equal_length(None, Some(10.0)));
    }
}
