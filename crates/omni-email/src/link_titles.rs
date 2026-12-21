//! A link's own title, as context for its keyword (plan P4.34).
//!
//! "τρέιλερ 9-10" and four YouTube links: the mail cannot name the films,
//! the videos' titles can ("Dune: Part Three | Official Trailer"). These
//! are cheap to ask for: the platforms' oEmbed endpoints answer with the
//! title without a key or a browser, and any other page has a `<title>`.
//! Only asked for jobs whose keyword the meter scores low: with the LLM
//! assist on, as its context; with it off, for the videos only their link
//! named (P21.4). A slow or failed lookup is no title, never an error.

use std::collections::HashMap;
use std::sync::LazyLock;
use std::time::Duration;

use regex::Regex;
use reqwest::Url;
use serde_json::Value;

/// Where titles come from: the web, or (tests) a fixed table.
#[derive(Debug, Clone, Default)]
pub enum TitleSource {
    #[default]
    Web,
    Fixed(HashMap<String, String>),
}

/// Per lookup; the lookups run side by side.
const LOOKUP_TIMEOUT: Duration = Duration::from_secs(6);
/// A page's title is in its head; nothing past this is read.
/// The name lookup of the address rule.
const ADDRESS_CHECK_TIMEOUT: Duration = Duration::from_secs(3);
const MAX_PAGE_BYTES: usize = 512 * 1024;
const MAX_TITLE_CHARS: usize = 200;

impl TitleSource {
    /// The titles found for `urls`, by URL. Missing: none found in time.
    pub async fn titles(&self, urls: &[String]) -> HashMap<String, String> {
        match self {
            Self::Fixed(t) => urls.iter().filter_map(|u| t.get(u).map(|v| (u.clone(), v.clone()))).collect(),
            Self::Web => {
                let mut set = tokio::task::JoinSet::new();
                for u in urls.iter().take(20).cloned() {
                    set.spawn(async move {
                        let t = tokio::time::timeout(LOOKUP_TIMEOUT, title_of(&u)).await.ok().flatten();
                        (u, t)
                    });
                }
                let mut out = HashMap::new();
                while let Some(Ok((u, t))) = set.join_next().await {
                    if let Some(t) = t {
                        out.insert(u, t);
                    }
                }
                out
            }
        }
    }
}

/// The strict address rule (P2.12): the lookup and every redirect hop are checked; a refusal is no title.
async fn get_public(url: &str) -> Option<reqwest::Response> {
    let how = omni_core::net::PublicGet { timeout: LOOKUP_TIMEOUT, lookup: ADDRESS_CHECK_TIMEOUT, user_agent: omni_core::net::browser_user_agent() };
    omni_core::net::get_public(url, how).await
}

async fn title_of(url: &str) -> Option<String> {
    if let Some(endpoint) = oembed_url(url) {
        let v: Value = get_public(&endpoint).await?.error_for_status().ok()?.json().await.ok()?;
        return title_from_oembed(&v, url);
    }
    let resp = get_public(url).await?.error_for_status().ok()?;
    let mut body = Vec::new();
    let mut resp = resp;
    while let Ok(Some(chunk)) = resp.chunk().await {
        body.extend_from_slice(&chunk);
        if body.len() >= MAX_PAGE_BYTES {
            break;
        }
    }
    title_from_html(&String::from_utf8_lossy(&body), url)
}

fn host_is(host: &str, domain: &str) -> bool {
    host == domain || host.ends_with(&format!(".{domain}"))
}

/// The oEmbed request for a link on a platform that has one.
pub fn oembed_url(url: &str) -> Option<String> {
    let u = Url::parse(url).ok()?;
    let host = u.host_str()?.to_ascii_lowercase();
    let base = if host_is(&host, "youtube.com") || host_is(&host, "youtu.be") {
        "https://www.youtube.com/oembed?format=json"
    } else if host_is(&host, "vimeo.com") {
        "https://vimeo.com/api/oembed.json?"
    } else if host_is(&host, "x.com") || host_is(&host, "twitter.com") {
        "https://publish.twitter.com/oembed?omit_script=1"
    } else if host_is(&host, "tiktok.com") {
        "https://www.tiktok.com/oembed?"
    } else if host_is(&host, "dailymotion.com") || host_is(&host, "dai.ly") {
        "https://www.dailymotion.com/services/oembed?"
    } else {
        return None;
    };
    let mut e = Url::parse(base).ok()?;
    e.query_pairs_mut().append_pair("url", url);
    Some(e.to_string())
}

static RE_TAG: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?s)<[^>]*>").unwrap());
static RE_P: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?is)<p[^>]*>(.*?)</p>").unwrap());

/// The title in an oEmbed answer. X answers with the post as HTML and no
/// title: its text is the post's own words. `url`: the video's own link.
pub fn title_from_oembed(v: &Value, url: &str) -> Option<String> {
    if let Some(t) = v.get("title").and_then(Value::as_str).map(|t| tidy_for(t, url)).filter(|t| !t.is_empty()) {
        return Some(t);
    }
    let html = v.get("html").and_then(Value::as_str)?;
    let p = RE_P.captures(html)?.get(1)?.as_str();
    Some(tidy_for(&RE_TAG.replace_all(p, " "), url)).filter(|t| !t.is_empty())
}

static RE_OG_TITLE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?is)<meta[^>]+(?:property|name)\s*=\s*["'](?:og:title|twitter:title)["'][^>]*content\s*=\s*["']([^"']+)["']"#).unwrap()
});
static RE_OG_TITLE_REV: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?is)<meta[^>]+content\s*=\s*["']([^"']+)["'][^>]*(?:property|name)\s*=\s*["'](?:og:title|twitter:title)["']"#).unwrap()
});
static RE_TITLE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?is)<title[^>]*>(.*?)</title>").unwrap());

/// A page's title: `og:title` (the article's headline), else `<title>`.
/// `url`: the page's own link, whose site name is cut from the title.
pub fn title_from_html(html: &str, url: &str) -> Option<String> {
    [&RE_OG_TITLE, &RE_OG_TITLE_REV, &RE_TITLE]
        .iter()
        .find_map(|re| re.captures(html).and_then(|c| c.get(1)).map(|m| tidy_for(m.as_str(), url)))
        .filter(|t| !t.is_empty())
}

/// A hashtag or a handle: a tag, never the headline's words.
static RE_TAG_OR_HANDLE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[#@][\p{L}\p{N}_]+").unwrap());
/// A short bracketed note: «(ΒΙΝΤΕΟ)», «[VIDEO]».
static RE_BRACKETED: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[(\[]([^()\[\]]{1,30})[)\]]").unwrap());
/// What a title's parts are split on: «Headline - Site», «Headline | Site».
const SEGMENT_SEPARATORS: &[&str] = &[" | ", " - ", " – ", " — ", " :: ", " · "];
/// Punctuation a headline keeps; any other symbol (emoji, pictographs) goes.
const KEPT_PUNCTUATION: &str = ".,:;!?'\"«»()[]-–—|/&%€$";
/// A call to watch or look, not what the story is about (ELOT 743 letters,
/// words apart by one space): «ΔΕΙΤΕ ΒΙΝΤΕΟ», «ΖΩΝΤΑΝΑ», «PHOTOS».
const WATCH_CALLS: &[&str] =
    &["DEITE VINTEO", "DEITE TO VINTEO", "VINTEO", "VIDEO", "FOTO", "FOTOGRAFIES", "PHOTOS", "LIVE", "ZONTANA"];

/// `s` in ELOT 743 capitals, letters and digits only, words apart by one space.
fn latin_words(s: &str) -> String {
    omni_core::translit::translit(s)
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|w| !w.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

fn is_watch_call(s: &str) -> bool {
    WATCH_CALLS.contains(&latin_words(s).as_str())
}

/// Whether a title part is the site's own name: its letters are the
/// registrable label (`euronews`, «Euronews», «LiFO») or the whole
/// registrable domain (`in.gr` → `ingr`), or its first word, as written in
/// Latin letters, is the label («Euronews Ελλάδα», «LiFO.gr»). Never a part
/// that only contains the label: «Ο Στάρμερ» on star.gr, «Ρεάλ Μαδρίτης» on
/// real.gr are headlines.
fn is_site_name(s: &str, label: &str, domain: &str) -> bool {
    let letters: String = latin_words(s).to_lowercase().chars().filter(|c| c.is_ascii_alphanumeric()).collect();
    let first_word = s.split(|c: char| !c.is_alphanumeric()).find(|w| !w.is_empty()).unwrap_or_default().to_lowercase();
    !label.is_empty() && (letters == label || letters == domain || first_word == label)
}

/// [`tidy`], then the page's own clutter cut (P21.4): emoji, hashtags and
/// handles, a bracketed «(ΒΙΝΤΕΟ)», and, at either end, the site's name
/// and a «Δείτε βίντεο». Never empty when `raw` had words. Also for a title
/// yt-dlp gives (the worker's naming, P21.4b).
pub fn tidy_for(raw: &str, url: &str) -> String {
    let basic = tidy(raw);
    let untagged = RE_TAG_OR_HANDLE.replace_all(&basic, " ");
    let plain: String =
        untagged.chars().filter(|c| c.is_alphanumeric() || c.is_whitespace() || KEPT_PUNCTUATION.contains(*c)).collect();
    let unbracketed = RE_BRACKETED.replace_all(&plain, |c: &regex::Captures| {
        if is_watch_call(&c[1]) {
            " ".to_string()
        } else {
            c[0].to_string()
        }
    });
    let whole = unbracketed.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut t = whole.clone();
    for sep in &SEGMENT_SEPARATORS[1..] {
        t = t.replace(sep, SEGMENT_SEPARATORS[0]);
    }
    let domain: String = omni_core::urlnorm::registrable_domain(url)
        .unwrap_or_default()
        .to_lowercase()
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '.')
        .collect();
    let label = domain.split('.').next().unwrap_or_default().to_string();
    let domain: String = domain.chars().filter(|c| *c != '.').collect();
    let clutter = |s: &str| is_site_name(s, &label, &domain) || is_watch_call(s);
    let mut parts: Vec<&str> = t.split(SEGMENT_SEPARATORS[0]).map(str::trim).filter(|p| !p.is_empty()).collect();
    let all = parts.len();
    while parts.len() > 1 && parts.last().is_some_and(|p| clutter(p)) {
        parts.pop();
    }
    while parts.len() > 1 && parts.first().is_some_and(|p| clutter(p)) {
        parts.remove(0);
    }
    // Nothing cut: the title keeps its own separators.
    let cleaned = if parts.len() == all { whole } else { parts.join(" - ") };
    if cleaned.is_empty() {
        basic
    } else {
        cleaned.chars().take(MAX_TITLE_CHARS).collect()
    }
}

/// Entities decoded, whitespace collapsed, a site's " - YouTube" tail cut,
/// length capped.
fn tidy(raw: &str) -> String {
    let decoded = raw
        .replace("&amp;", "&")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&#039;", "'")
        .replace("&apos;", "'")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&nbsp;", " ")
        .replace("&mdash;", "—");
    let mut t = decoded.split_whitespace().collect::<Vec<_>>().join(" ");
    for tail in [" - YouTube", " | YouTube", " on Vimeo"] {
        if let Some(stripped) = t.strip_suffix(tail) {
            t = stripped.to_string();
        }
    }
    t.chars().take(MAX_TITLE_CHARS).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn platforms_are_asked_through_their_oembed_endpoint() {
        let yt = oembed_url("https://youtu.be/abcdefghijk").unwrap();
        assert!(yt.starts_with("https://www.youtube.com/oembed?format=json&url=https%3A%2F%2Fyoutu.be%2Fabcdefghijk"), "{yt}");
        assert!(oembed_url("https://x.com/someone/status/1").unwrap().starts_with("https://publish.twitter.com/oembed"));
        assert!(oembed_url("https://vimeo.com/123").unwrap().starts_with("https://vimeo.com/api/oembed.json"));
        assert_eq!(oembed_url("https://www.news247.gr/kosmos/arthro/"), None, "a portal page is read for its <title>");
        assert_eq!(oembed_url("https://notyoutube.com/watch?v=x"), None);
    }

    /// A link to an internal address is never requested for its title (P2.12).
    #[tokio::test]
    async fn a_title_lookup_never_connects_to_an_internal_address() {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        l.set_nonblocking(true).unwrap();
        let port = l.local_addr().unwrap().port();
        let url = format!("http://127.0.0.1:{port}/page");
        let titles = TitleSource::Web.titles(&[url.clone(), format!("http://localhost:{port}/page")]).await;
        assert!(titles.is_empty(), "{titles:?}");
        assert_eq!(title_of(&url).await, None);
        assert_eq!(l.accept().unwrap_err().kind(), std::io::ErrorKind::WouldBlock, "nothing connected");
    }

    #[test]
    fn a_title_is_read_from_oembed_answers_and_pages() {
        assert_eq!(
            title_from_oembed(&json!({"title": "Dune: Part Three | Official Trailer", "author_name": "Studio"}), "https://youtu.be/abcdefghijk").as_deref(),
            Some("Dune: Part Three | Official Trailer")
        );
        // X: no title, the post's words in its HTML.
        let x = json!({"html": "<blockquote class=\"twitter-tweet\"><p lang=\"el\" dir=\"ltr\">Διαγωνισμός παρκαρίσματος &amp; άλλα <a href=\"https://t.co/x\">pic.twitter.com/x</a></p>&mdash; Someone (@someone)</blockquote>"});
        assert_eq!(title_from_oembed(&x, "https://x.com/someone/status/1").as_deref(), Some("Διαγωνισμός παρκαρίσματος & άλλα pic.twitter.com/x"));
        assert_eq!(title_from_oembed(&json!({}), "https://youtu.be/abcdefghijk"), None);

        let page = r#"<html><head><title>Σεισμός στη Σητεία - Portal</title><meta property="og:title" content="Σεισμός 4,8 Ρίχτερ στη Σητεία"></head>"#;
        assert_eq!(title_from_html(page, "https://www.example-portal.gr/a").as_deref(), Some("Σεισμός 4,8 Ρίχτερ στη Σητεία"), "og:title first");
        assert_eq!(title_from_html("<title>  Clip   name - YouTube </title>", "https://www.youtube.com/watch?v=x").as_deref(), Some("Clip name"));
        assert_eq!(title_from_html("<p>no title</p>", "https://www.example-portal.gr/a"), None);
    }

    /// P21.4: the headline, not the page's clutter, reaches the keyword.
    #[test]
    fn a_site_name_and_a_watch_call_are_cut_from_a_title() {
        let proto = "https://www.protothema.gr/world/article/1/fortigo-30-tonon-epese-pano-se-estiatorio-sto-pouket/";
        assert_eq!(
            tidy_for("Φορτηγό 30 τόνων έπεσε πάνω σε εστιατόριο στο Πουκέτ - Οκτώ τραυματίες - Δείτε βίντεο | protothema.gr", proto),
            "Φορτηγό 30 τόνων έπεσε πάνω σε εστιατόριο στο Πουκέτ - Οκτώ τραυματίες"
        );
        let euronews = "https://gr.euronews.com/2026/12/18/example-article";
        assert_eq!(tidy_for("Τίτλος | Euronews", euronews), "Τίτλος");
        assert_eq!(tidy_for("Euronews Ελλάδα :: Τίτλος", euronews), "Τίτλος", "a leading site name too");
        assert_eq!(tidy_for("🔥 Φωτιά στα Χανιά #breaking (ΒΙΝΤΕΟ)", "https://www.example-portal.gr/a"), "Φωτιά στα Χανιά");
        assert_eq!(tidy_for("Σεισμός [VIDEO] στη Σητεία @someone", "https://www.example-portal.gr/a"), "Σεισμός στη Σητεία");
        // A bracket that says something stays.
        assert_eq!(tidy_for("Εκλογές (δεύτερος γύρος) - ΖΩΝΤΑΝΑ", "https://www.example-portal.gr/a"), "Εκλογές (δεύτερος γύρος)");
        // A short label counts only whole: «in» is in many words.
        assert_eq!(tidy_for("Τίτλος - Live in Chania - in.gr", "https://www.in.gr/x"), "Τίτλος - Live in Chania");
        // A headline part that only contains the site's label stays.
        assert_eq!(
            tidy_for("Ο Στάρμερ στην Αθήνα - Συνάντηση με Μητσοτάκη | Star", "https://www.star.gr/eidiseis/x"),
            "Ο Στάρμερ στην Αθήνα - Συνάντηση με Μητσοτάκη"
        );
        assert_eq!(tidy_for("Ρεάλ Μαδρίτης - Μπαρτσελόνα 2-1", "https://www.real.gr/x"), "Ρεάλ Μαδρίτης - Μπαρτσελόνα 2-1");
        assert_eq!(
            tidy_for("Φωτιά στην Καλιφόρνια - Χιλιάδες σπίτια εκκενώνονται | LiFO", "https://www.lifo.gr/x"),
            "Φωτιά στην Καλιφόρνια - Χιλιάδες σπίτια εκκενώνονται"
        );
        assert_eq!(tidy_for("Τίτλος - LiFO.gr", "https://www.lifo.gr/x"), "Τίτλος");
        // Never empty: a title that is only the site's name stays.
        assert_eq!(tidy_for("Euronews", euronews), "Euronews");
        assert_eq!(tidy_for("protothema.gr | Δείτε βίντεο", proto), "protothema.gr");
        // The YouTube tail and the parts of a film's title as before.
        assert_eq!(tidy_for("Dune: Part Three | Official Trailer - YouTube", "https://youtu.be/abcdefghijk"), "Dune: Part Three | Official Trailer");
    }
}
