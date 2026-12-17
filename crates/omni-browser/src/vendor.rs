//! A second, narrowly unblocked sniff for a story video that plays in a
//! player our ad blocker blocks (P18.20). Pure code: which page ids count,
//! which media addresses the pass may take, which CDP pattern it lifts.
//!
//! The ids are read from the page, but they are only ever COMPARED with the
//! addresses the browser itself requested: they never build an address, a
//! host, a CDP pattern or script text.

/// One vendor whose editorial player the blocker stops. Connatix only for
/// now; the next vendor is one more row plus a fixture.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Vendor {
    pub name: &'static str,
    /// Hosts (and their subdomains) whose media the vendor pass may take.
    pub media_domains: &'static [&'static str],
    /// The one CDP pattern the pass lifts.
    pub cdp_pattern: &'static str,
}

/// Hosts (and their subdomains) whose media a vendor pass may take.
pub const CONNATIX_MEDIA_DOMAINS: [&str; 2] = ["connatix.com", "thecontentserver.com"];
/// The one CDP pattern a vendor pass lifts (must equal the entry in adblock.rs generate_cdp_blocked_patterns).
pub const CONNATIX_CDP_PATTERN: &str = "*connatix.com*";
/// At most this many embed ids are taken from one page.
pub const MAX_VENDOR_IDS: usize = 4;

/// The vendor table: one row.
pub const CONNATIX: Vendor = Vendor { name: "Connatix", media_domains: &CONNATIX_MEDIA_DOMAINS, cdp_pattern: CONNATIX_CDP_PATTERN };

/// A second sniff allowed to take the media of these editorial embeds only.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VendorPass {
    /// Lowercase UUIDs, 1..=MAX_VENDOR_IDS, read from the article's own embeds.
    pub media_ids: Vec<String>,
}

impl VendorPass {
    /// Whether the pass may take `url`: an http(s) address on a vendor media
    /// host (or a subdomain of one), with one of the embed ids as a whole path
    /// segment, and a media file (`.m3u8`, `.mp4`, `.mpd`) as its last segment.
    /// The query is ignored.
    pub fn allows(&self, url: &str) -> bool {
        let Ok(u) = reqwest::Url::parse(url) else { return false };
        if !matches!(u.scheme(), "https" | "http") {
            return false;
        }
        let Some(host) = u.host_str().map(str::to_ascii_lowercase) else { return false };
        if !is_vendor_host(&host) {
            return false;
        }
        let path = u.path().to_ascii_lowercase();
        let segments: Vec<&str> = path.split('/').collect();
        let has_id = segments.iter().any(|s| self.media_ids.iter().any(|id| id == s));
        let last = segments.last().copied().unwrap_or("");
        let media = [".m3u8", ".mp4", ".mpd"].iter().any(|ext| last.ends_with(ext));
        has_id && media
    }
}

/// Whether a lowercase `host` is a vendor media host or a subdomain of one
/// (`vid.connatix.com`, never `evilconnatix.com`). Shared by
/// [`VendorPass::allows`] and the sniffer's vendor signal (P18.20c).
pub fn is_vendor_host(host: &str) -> bool {
    CONNATIX.media_domains.iter().any(|d| host == *d || host.strip_suffix(d).is_some_and(|rest| rest.ends_with('.')))
}

fn is_uuid(s: &str) -> bool {
    s.len() == 36
        && s.char_indices().all(|(i, c)| match i {
            8 | 13 | 18 | 23 => c == '-',
            _ => c.is_ascii_hexdigit(),
        })
}

/// The embed ids from the result of `CONNATIX_EMBEDS_JS`: only strings that are
/// whole UUIDs, lowercased, first-seen order, no duplicates, at most
/// [`MAX_VENDOR_IDS`]. Anything else is skipped; a value that is not an array
/// gives none.
pub fn connatix_ids(v: &serde_json::Value) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for s in v.as_array().into_iter().flatten().filter_map(serde_json::Value::as_str) {
        if out.len() >= MAX_VENDOR_IDS {
            break;
        }
        if !is_uuid(s) {
            continue;
        }
        let id = s.to_ascii_lowercase();
        if !out.contains(&id) {
            out.push(id);
        }
    }
    out
}

/// The CDP patterns for a page load: unchanged without a pass; with one, all
/// but the vendor's own pattern (every other ad pattern stays).
pub fn lift_patterns(patterns: Vec<String>, pass: Option<&VendorPass>) -> Vec<String> {
    match pass {
        None => patterns,
        Some(_) => patterns.into_iter().filter(|p| p != CONNATIX.cdp_pattern).collect(),
    }
}

/// The second sniff runs only when the first found no story video (no
/// candidate that is not demoted, or only plain link anchors) and the page
/// has an editorial embed.
pub fn needs_vendor_pass(found_story: bool, ids: &[String]) -> bool {
    !found_story && !ids.is_empty()
}

/// Whether the file is named by a number (`0.m3u8`, `2.mp4`, `1080_h264.mp4`):
/// one rendition of the video. A named manifest (`playlist.m3u8`) is the
/// master that lists them.
pub fn is_rendition_name(url: &str) -> bool {
    let path = url.split(['?', '#']).next().unwrap_or("");
    path.rsplit('/').next().unwrap_or("").bytes().next().is_some_and(|b| b.is_ascii_digit())
}

/// The one address a vendor pass gives for its video, of all the embed's
/// media it saw (several renditions of one video): the highest `score`; at an
/// equal score a master manifest before a numbered rendition; then the
/// smallest address, so the choice never depends on the order of requests.
pub fn best_media<'a>(urls: &[&'a String], score: impl Fn(&str) -> u32) -> Option<&'a String> {
    urls.iter()
        .copied()
        .min_by(|a, b| {
            score(b)
                .cmp(&score(a))
                .then(is_rendition_name(a).cmp(&is_rendition_name(b)))
                .then(a.cmp(b))
        })
}

/// A bonus for a rendition named by its height (`1080_h264.mp4` -> 9,
/// `720_…` -> 6, `360_…` -> 3), so the pass prefers the largest file.
pub fn rendition_bonus(url: &str) -> u32 {
    let path = url.split(['?', '#']).next().unwrap_or("");
    let last = path.rsplit('/').next().unwrap_or("");
    let digits = last.bytes().take_while(u8::is_ascii_digit).count();
    if !(3..=4).contains(&digits) || last.as_bytes().get(digits) != Some(&b'_') {
        return 0;
    }
    last[..digits].parse::<u32>().map_or(0, |n| (n / 120).min(9))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    // Invented ids; the path shapes below are invented too (the real media
    // path of the vendor was not observed).
    const ID: &str = "11111111-2222-4333-8444-555555555555";
    const OTHER: &str = "99999999-8888-4777-8666-555555555555";

    fn pass() -> VendorPass {
        VendorPass { media_ids: vec![ID.to_string()] }
    }

    #[test]
    fn connatix_ids_take_only_uuids() {
        let upper = "AAAAAAAA-BBBB-4CCC-8DDD-EEEEEEEEEEEE";
        let v = json!([ID, upper, ID, "../x", "1111", 42, {"id": ID}, format!("{ID}x"), format!(" {ID}")]);
        assert_eq!(connatix_ids(&v), vec![ID.to_string(), upper.to_ascii_lowercase()]);
        let five: Vec<String> = (1..=5).map(|i| format!("{i}{i}{i}{i}{i}{i}{i}{i}-2222-4333-8444-555555555555")).collect();
        let got = connatix_ids(&json!(five));
        assert_eq!(got, five[..MAX_VENDOR_IDS].to_vec());
        assert!(connatix_ids(&json!(ID)).is_empty(), "not an array");
        assert!(connatix_ids(&json!({"a": [ID]})).is_empty());
        assert!(connatix_ids(&serde_json::Value::Null).is_empty());
        assert!(connatix_ids(&json!([])).is_empty());
    }

    #[test]
    fn a_vendor_pass_allows_only_its_own_media() {
        let p = pass();
        for ok in [
            format!("https://vid.connatix.com/{ID}/v3/playlist.m3u8"),
            format!("https://vid.connatix.com/{ID}/v3/1080_h264.mp4?token=abc"),
            format!("https://vid.thecontentserver.com/{ID}/v3/playlist.m3u8"),
            format!("https://vid.thecontentserver.com/{ID}/v3/720_h264.mp4"),
            format!("https://connatix.com/{ID}/manifest.mpd"),
            format!("http://vid.connatix.com/{}/a.MP4", ID.to_ascii_uppercase()),
        ] {
            assert!(p.allows(&ok), "{ok}");
        }
        for bad in [
            format!("https://vid.connatix.com/{OTHER}/v3/playlist.m3u8"),
            format!("https://vid.connatix.com/v3/playlist.m3u8?id={ID}"),
            format!("https://vid.connatix.com/x{ID}/v3/playlist.m3u8"),
            format!("https://vid.connatix.com/{ID}-2/v3/playlist.m3u8"),
            format!("https://evilconnatix.com/{ID}/a.m3u8"),
            format!("https://connatix.com.example.gr/{ID}/a.m3u8"),
            format!("https://doubleclick.net/{ID}/a.m3u8"),
            format!("https://vid.connatix.com/{ID}/2_media.bin"),
            format!("https://vid.connatix.com/{ID}/x.js"),
            format!("https://vid.connatix.com/{ID}/playlist.m3u8/"),
            format!("ftp://vid.connatix.com/{ID}/a.mp4"),
            "not an address at all".to_string(),
            String::new(),
        ] {
            assert!(!p.allows(&bad), "{bad}");
        }
        // A pass without ids allows nothing.
        assert!(!VendorPass { media_ids: vec![] }.allows(&format!("https://vid.connatix.com/{ID}/a.m3u8")));
    }

    #[test]
    fn a_vendor_host_is_the_domain_or_a_subdomain_of_it() {
        for ok in ["connatix.com", "vid.connatix.com", "assets.connatix.com", "a.b.thecontentserver.com", "thecontentserver.com"] {
            assert!(is_vendor_host(ok), "{ok}");
        }
        for bad in ["evilconnatix.com", "connatix.com.example.gr", "connatix.co", "xthecontentserver.com", "", "com"] {
            assert!(!is_vendor_host(bad), "{bad}");
        }
    }

    #[test]
    fn lifting_drops_only_the_vendor_pattern() {
        let input: Vec<String> = ["*doubleclick.net*", CONNATIX_CDP_PATTERN, "*/vpaid*"].iter().map(|s| s.to_string()).collect();
        assert_eq!(lift_patterns(input.clone(), None), input);
        assert_eq!(lift_patterns(input, Some(&pass())), vec!["*doubleclick.net*".to_string(), "*/vpaid*".to_string()]);
    }

    #[test]
    fn the_vendor_pass_runs_only_without_a_story_video() {
        let ids = vec![ID.to_string()];
        assert!(needs_vendor_pass(false, &ids));
        assert!(!needs_vendor_pass(true, &ids), "a story video was found: no second sniff");
        assert!(!needs_vendor_pass(false, &[]), "no editorial embed: no second sniff");
        assert!(!needs_vendor_pass(true, &[]));
    }

    #[test]
    fn the_master_playlist_is_the_one_address_whatever_the_order() {
        let s = |v: &[&str]| v.iter().map(|x| x.to_string()).collect::<Vec<String>>();
        let score = |u: &str| if u.contains(".m3u8") { 100 } else { 40 + rendition_bonus(u) };
        let all = s(&["https://v.example/a/0.m3u8", "https://v.example/a/2.m3u8", "https://v.example/a/playlist.m3u8", "https://v.example/a/1080_h264.mp4"]);
        for rot in 0..all.len() {
            let mut v: Vec<&String> = all.iter().collect();
            v.rotate_left(rot);
            assert_eq!(best_media(&v, score).unwrap(), "https://v.example/a/playlist.m3u8");
        }
        // Renditions only: the same one whatever the order.
        let r = s(&["https://v.example/a/2.m3u8", "https://v.example/a/0.m3u8"]);
        assert_eq!(best_media(&[&r[0], &r[1]], score), best_media(&[&r[1], &r[0]], score));
        assert!(best_media(&[], score).is_none());
        assert!(is_rendition_name("https://v.example/a/0.m3u8?t=1") && is_rendition_name("https://v.example/a/1080_h264.mp4"));
        assert!(!is_rendition_name("https://v.example/a/playlist.m3u8") && !is_rendition_name("https://v.example/0/master.m3u8"));
    }

    #[test]
    fn a_larger_rendition_gets_a_larger_bonus() {
        assert_eq!(rendition_bonus("https://v.example/a/1080_h264.mp4"), 9);
        assert_eq!(rendition_bonus("https://v.example/a/720_h264.mp4?x=1"), 6);
        assert_eq!(rendition_bonus("https://v.example/a/360_h264.mp4"), 3);
        assert_eq!(rendition_bonus("https://v.example/a/2160_h264.mp4"), 9);
        assert_eq!(rendition_bonus("https://v.example/a/12345_h264.mp4"), 0);
        assert_eq!(rendition_bonus("https://v.example/a/48_h264.mp4"), 0);
        assert_eq!(rendition_bonus("https://v.example/a/playlist.m3u8"), 0);
        assert_eq!(rendition_bonus("https://v.example/1080_x/video.mp4"), 0);
    }
}
