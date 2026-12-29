//! What a link says about its own video (plan P4.34, P23.2).
//!
//! "τρέιλερ 9-10" and four YouTube links: the mail cannot name the films,
//! the videos' titles can ("Dune: Part Three | Official Trailer"). These
//! are cheap to ask for: the platforms' oEmbed endpoints answer with the
//! title without a key or a browser, and any other page has a `<title>` and
//! a description. Instagram and Facebook tell a caption only to yt-dlp,
//! which the daemon lends through [`SocialLookup`]. A slow or failed lookup
//! is no information, never an error, and [`LOOKUP_BUDGET`] ends the wait.
//! All of it is written by strangers: data for a name, never instructions.

use std::collections::HashMap;
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use async_trait::async_trait;
use regex::Regex;
use reqwest::Url;
use serde_json::Value;

pub use crate::link_text::{decode_entities, meta_contents};
use crate::link_text::{cut_bytes, own_words, script_string, MAX_VALUE_BYTES, RE_LINK, RE_TITLE_LINK};

/// What a link's own page says about its video, each part one tidy line.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LinkInfo {
    /// At most 200 characters; never a login, consent or error page's.
    pub title: Option<String>,
    /// At most 300 characters.
    pub description: Option<String>,
    /// The account or channel, at most 60 characters.
    pub author: Option<String>,
}

impl LinkInfo {
    pub fn is_empty(&self) -> bool {
        self.title.is_none() && self.description.is_none() && self.author.is_none()
    }

    /// Whether it says what the video shows; an account alone does not.
    pub fn says_something(&self) -> bool {
        self.title.is_some() || self.description.is_some()
    }
}

/// A title and nothing else (a fixed table in tests).
impl From<&str> for LinkInfo {
    fn from(title: &str) -> Self {
        Self { title: Some(title.to_string()), ..Self::default() }
    }
}

/// What a post says about itself as its site gives it, untidied.
#[derive(Debug, Clone, Default)]
pub struct RawPost {
    pub title: Option<String>,
    pub description: Option<String>,
    pub author: Option<String>,
}

/// Reads a post of a site that tells nothing to a plain request (P23.2):
/// the daemon's yt-dlp with the site's cookies. Asked only through
/// [`TitleSource`], for a link of [`is_social`], at most
/// [`SOCIAL_AT_ONCE`] at a time in the whole process.
#[async_trait]
pub trait SocialLookup: std::fmt::Debug + Send + Sync {
    async fn post(&self, url: &str) -> Option<RawPost>;
}

/// Where the information comes from: the web, the web and the daemon's
/// social lookup, or (tests) a fixed table.
#[derive(Debug, Clone, Default)]
pub enum TitleSource {
    #[default]
    Web,
    WebAndSocial(Arc<dyn SocialLookup>),
    Fixed(HashMap<String, LinkInfo>),
}

/// Per page or oEmbed answer; the lookups run side by side.
const LOOKUP_TIMEOUT: Duration = Duration::from_secs(6);
/// Per post asked through [`SocialLookup`], once it is its turn.
pub const SOCIAL_TIMEOUT: Duration = Duration::from_secs(12);
/// Social lookups at once, in the whole process.
pub const SOCIAL_AT_ONCE: usize = 2;
/// The longest one mail waits for all its lookups together.
pub const LOOKUP_BUDGET: Duration = Duration::from_secs(15);
/// Links looked up per call.
pub const MAX_LOOKUPS: usize = 20;
/// The name lookup of the address rule.
const ADDRESS_CHECK_TIMEOUT: Duration = Duration::from_secs(3);
/// A page's title is in its head; nothing past this is read.
const MAX_PAGE_BYTES: usize = 512 * 1024;
/// YouTube writes its description some 850 KB into the page.
const MAX_PLATFORM_PAGE_BYTES: usize = 2 * 1024 * 1024;
const MAX_TITLE_CHARS: usize = 200;
const MAX_DESCRIPTION_CHARS: usize = 300;
const MAX_AUTHOR_CHARS: usize = 60;
/// A title made from a caption.
const MAX_CAPTION_TITLE_CHARS: usize = 120;

static SOCIAL_SLOTS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(SOCIAL_AT_ONCE);

impl TitleSource {
    /// What the links of `urls` say, by URL, within [`LOOKUP_BUDGET`].
    /// Missing: nothing found in time.
    pub async fn lookup(&self, urls: &[String]) -> HashMap<String, LinkInfo> {
        let social = match self {
            Self::Fixed(t) => return urls.iter().filter_map(|u| t.get(u).map(|v| (u.clone(), v.clone()))).collect(),
            Self::Web => None,
            Self::WebAndSocial(s) => Some(s.clone()),
        };
        let deadline = tokio::time::Instant::now() + LOOKUP_BUDGET;
        let mut set = tokio::task::JoinSet::new();
        for u in urls.iter().take(MAX_LOOKUPS).cloned() {
            let social = social.clone();
            set.spawn(async move {
                let info = link_info(&u, social.as_deref()).await;
                (u, info)
            });
        }
        let mut out = HashMap::new();
        // At the deadline the rest are dropped with the set, a running tool included.
        while let Ok(Some(done)) = tokio::time::timeout_at(deadline, set.join_next()).await {
            if let Ok((u, Some(info))) = done {
                out.insert(u, info);
            }
        }
        out
    }
}

/// One link: its platform's oEmbed answer, its page, or its post.
async fn link_info(url: &str, social: Option<&dyn SocialLookup>) -> Option<LinkInfo> {
    let web = async {
        if is_social(url) && oembed_url(url).is_none() {
            return None; // their pages show a login, never the post
        }
        tokio::time::timeout(LOOKUP_TIMEOUT, web_info(url)).await.ok().flatten()
    };
    if let Some(info) = web.await {
        return Some(info);
    }
    let social = social.filter(|_| is_social(url))?;
    let _slot = SOCIAL_SLOTS.acquire().await.ok()?;
    let post = tokio::time::timeout(SOCIAL_TIMEOUT, social.post(url)).await.ok().flatten()?;
    info_from_post(&post, url)
}

/// The strict address rule (P2.12): the lookup and every redirect hop are checked; a refusal is no title.
async fn get_public(url: &str) -> Option<reqwest::Response> {
    let how = omni_core::net::PublicGet { timeout: LOOKUP_TIMEOUT, lookup: ADDRESS_CHECK_TIMEOUT, user_agent: omni_core::net::browser_user_agent(), headers: &[] };
    omni_core::net::get_public(url, how).await
}

/// The start of a page, at most `cap` bytes, and the address it came from.
async fn page_start(url: &str, cap: usize) -> Option<(String, Url)> {
    let mut resp = get_public(url).await?.error_for_status().ok()?;
    let from = resp.url().clone();
    // A link straight to a video file has no title to read.
    let kind = resp.headers().get(reqwest::header::CONTENT_TYPE).and_then(|v| v.to_str().ok()).unwrap_or("text/html");
    if !kind.to_ascii_lowercase().contains("html") {
        return None;
    }
    let mut body = Vec::new();
    while let Ok(Some(chunk)) = resp.chunk().await {
        body.extend_from_slice(&chunk);
        if body.len() >= cap {
            body.truncate(cap);
            break;
        }
    }
    Some((String::from_utf8_lossy(&body).into_owned(), from))
}

async fn web_info(url: &str) -> Option<LinkInfo> {
    if let Some(endpoint) = oembed_url(url) {
        let answer = async { get_public(&endpoint).await?.error_for_status().ok()?.json::<Value>().await.ok() };
        // The page is only waited for a little less than the whole time, so
        // a slow one never takes the title with it.
        let page = async { tokio::time::timeout(LOOKUP_TIMEOUT - Duration::from_millis(500), platform_description(url)).await.ok().flatten() };
        let (answer, description) = tokio::join!(answer, page);
        return info_from_oembed(&answer?, url, description);
    }
    let (html, _) = page_start(url, MAX_PAGE_BYTES).await?;
    info_from_html(&html, url)
}

/// The description on the video's own page, for the platforms whose oEmbed
/// answer has none. A page of another site, or a consent page, is not it.
async fn platform_description(url: &str) -> Option<String> {
    let page = platform_page(url)?;
    let (html, from) = page_start(&page, MAX_PLATFORM_PAGE_BYTES).await?;
    same_page_site(&page, &from).then(|| platform_page_description(&html))?
}

/// The page [`platform_description`] reads.
fn platform_page(url: &str) -> Option<String> {
    let u = Url::parse(url).ok()?;
    let host = u.host_str()?.to_ascii_lowercase();
    let first = || u.path_segments()?.next().filter(|s| !s.is_empty()).map(str::to_string);
    if host_is(&host, "youtu.be") {
        return Some(format!("https://www.youtube.com/watch?v={}", first()?));
    }
    if host_is(&host, "dai.ly") {
        return Some(format!("https://www.dailymotion.com/video/{}", first()?));
    }
    ["youtube.com", "vimeo.com", "dailymotion.com"].iter().any(|d| host_is(&host, d)).then(|| url.to_string())
}

/// Whether the page came from the site that was asked, and is not its consent page.
fn same_page_site(asked: &str, from: &Url) -> bool {
    let site = omni_core::urlnorm::registrable_domain(asked);
    site.is_some()
        && site == omni_core::urlnorm::registrable_domain(from.as_str())
        && !from.host_str().unwrap_or_default().starts_with("consent.")
}

fn host_is(host: &str, domain: &str) -> bool {
    host == domain || host.ends_with(&format!(".{domain}"))
}

/// Whether [`SocialLookup`] may be asked about `url`: an ordinary web address
/// of Instagram, Facebook or TikTok, and nothing else.
pub fn is_social(url: &str) -> bool {
    let Ok(u) = Url::parse(url) else { return false };
    let host = u.host_str().unwrap_or_default().to_ascii_lowercase();
    matches!(u.scheme(), "http" | "https")
        && u.port().is_none()
        && u.username().is_empty()
        && u.password().is_none()
        && ["instagram.com", "facebook.com", "fb.watch", "fb.com", "tiktok.com"].iter().any(|d| host_is(&host, d))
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
    if let Some(t) = v.get("title").and_then(Value::as_str).and_then(|t| post_title(t, None, url)) {
        return Some(t);
    }
    let html = v.get("html").and_then(Value::as_str)?;
    let p = RE_P.captures(html)?.get(1)?.as_str();
    clean_title(&RE_TAG.replace_all(p, " "), url)
}

/// Everything an oEmbed answer says, with the page's own `description`.
/// `None` when it names nothing.
fn info_from_oembed(v: &Value, url: &str, description: Option<String>) -> Option<LinkInfo> {
    let author = v.get("author_name").and_then(Value::as_str).and_then(|a| line(a, MAX_AUTHOR_CHARS));
    let title = title_from_oembed(v, url).filter(|t| !is_account_name(t, author.as_deref(), url));
    Some(LinkInfo { title, description, author }).filter(LinkInfo::says_something)
}

static RE_TITLE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?is)<title[^>]*>(.*?)</title>").unwrap());

/// A longer one is no site's name.
const MAX_SITE_NAME_CHARS: usize = 100;

/// A page's title: `og:title` (the article's headline), else `<title>`.
/// `url`: the page's own link, whose site name is cut from the title. A title
/// that is the site's name and nothing else is none.
pub fn title_from_html(html: &str, url: &str) -> Option<String> {
    let sites = meta_contents(html, &["og:site_name", "application-name"]);
    let sites: Vec<String> = sites.iter().map(|s| decode_entities(s)).filter(|s| s.chars().count() <= MAX_SITE_NAME_CHARS).collect();
    meta_contents(html, &["og:title", "twitter:title"])
        .into_iter()
        .chain(RE_TITLE.captures(html).and_then(|c| c.get(1)).map(|m| cut_bytes(m.as_str(), MAX_VALUE_BYTES).to_string()))
        .map(|t| tidy_with(&t, url, &sites))
        .find(|t| !says_nothing(t) && !is_site_itself(t, url, &sites))
}

/// Whether a whole title is only the site's name: what the page calls its
/// site, or the letters of the address («Example Share» on example-share.com).
fn is_site_itself(title: &str, url: &str, sites: &[String]) -> bool {
    let (label, domain) = site_letters(url);
    let letters = letters_of(title);
    sites.iter().any(|s| same_words(title, s)) || (!label.is_empty() && (letters == label || letters == domain))
}

/// A page's own description, one line; never a platform's words about itself.
pub fn description_from_html(html: &str) -> Option<String> {
    meta_contents(html, &["og:description", "description", "twitter:description"])
        .into_iter()
        .find_map(|d| own_words(&d).and_then(|d| line(&d, MAX_DESCRIPTION_CHARS)))
        .filter(|d| !PLATFORM_BLURBS.iter().any(|b| d.starts_with(b)))
}

/// A video platform's page: YouTube's whole description, which its script
/// has, else the short one of the page's head.
fn platform_page_description(html: &str) -> Option<String> {
    let whole = script_string(html, "shortDescription").and_then(|d| own_words(&d)).and_then(|d| line(&d, MAX_DESCRIPTION_CHARS));
    whole.or_else(|| description_from_html(html))
}

/// What YouTube says about itself where a video's description should be.
const PLATFORM_BLURBS: &[&str] = &["Enjoy the videos and music you love", "Απολαύστε τα βίντεο και τη μουσική που αγαπάτε"];

/// Everything a page says about its video. A page whose title is a login or
/// error page's says nothing, whatever its description.
pub fn info_from_html(html: &str, url: &str) -> Option<LinkInfo> {
    let title = title_from_html(html, url)?;
    Some(LinkInfo { title: Some(title), description: description_from_html(html), author: None })
}

/// Everything a post says (P23.2): when its title is absent or only names the
/// account ("Video by someone"), the caption's first words are its title.
pub fn info_from_post(post: &RawPost, url: &str) -> Option<LinkInfo> {
    let author = post.author.as_deref().and_then(|a| line(a, MAX_AUTHOR_CHARS));
    let caption = post.description.as_deref();
    let title = post
        .title
        .as_deref()
        .and_then(|t| post_title(t, author.as_deref(), url))
        .or_else(|| caption.and_then(|c| title_from_caption(c, url)));
    let description = caption.and_then(|c| line(c, MAX_DESCRIPTION_CHARS)).filter(|d| has_words(d));
    Some(LinkInfo { title, description, author }).filter(LinkInfo::says_something)
}

/// «1,2K views · 35 reactions»: Facebook's counts, before a post's own words.
static RE_COUNTS: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)^(?:[\d.,]+\s*[KM]?\s+(?:views?|reactions?|comments?|shares?|likes?)\s*(?:·\s*)?)+$").unwrap()
});

/// A post's title, without the counts and the account around it; `None` when
/// nothing but those, a hashtag's words when it is only hashtags.
fn post_title(raw: &str, author: Option<&str>, url: &str) -> Option<String> {
    let decoded = decode_entities(raw);
    let parts: Vec<&str> = decoded.split(" | ").map(str::trim).filter(|p| !p.is_empty()).collect();
    let own: Vec<&str> = parts.iter().copied().filter(|p| !RE_COUNTS.is_match(p)).collect();
    let mut kept = if own.len() == parts.len() { parts } else { own };
    if let Some(a) = author {
        while kept.len() > 1 && kept.last().is_some_and(|p| same_words(p, a)) {
            kept.pop();
        }
    }
    let whole = kept.join(" | ");
    if whole.is_empty() || is_account_name(&whole, author, url) {
        return None;
    }
    if has_words(&whole) {
        clean_title(&whole, url)
    } else {
        hashtag_words(&whole)
    }
}

/// "Video by someone", "someone on Instagram", or the account's or the site's
/// own name: says whose the post is, not what it shows. The patterns count
/// only on the sites that write such titles.
fn is_account_name(title: &str, author: Option<&str>, url: &str) -> bool {
    static RE_BY: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?i)^(?:(?:video|post|reel|photo|photos|clip|story) by \S.*|.+ on (?:instagram|facebook|tiktok)|(?:instagram|facebook|tiktok) (?:video|post|reel|photo)(?: #?\w+)?)$").unwrap()
    });
    let t = title.split_whitespace().collect::<Vec<_>>().join(" ");
    let same = |other: &str| same_words(&t, other);
    (is_social(url) && RE_BY.is_match(&t))
        || author.is_some_and(same)
        || omni_core::urlnorm::registrable_domain(url).is_some_and(|d| same(d.split('.').next().unwrap_or_default()))
}

/// Whether `s` has a word of its own besides hashtags, handles and links.
fn has_words(s: &str) -> bool {
    RE_TAG_OR_HANDLE.replace_all(&RE_LINK.replace_all(s, " "), " ").chars().any(char::is_alphanumeric)
}

/// The words of the first hashtags, `#` cut: a caption of nothing else.
fn hashtag_words(s: &str) -> Option<String> {
    static RE_HASHTAG: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"#([\p{L}\p{N}_]+)").unwrap());
    let words: Vec<String> = RE_HASHTAG.captures_iter(s).take(6).map(|c| c[1].replace('_', " ")).collect();
    cut_at_word(&words.join(" "), MAX_CAPTION_TITLE_CHARS)
}

/// A title from a post's caption: its first line that says something, up to
/// the end of its first sentence, without hashtags, handles, links and emoji.
/// Of a caption of hashtags only, their words. `None`: emoji or handles only.
pub fn title_from_caption(caption: &str, url: &str) -> Option<String> {
    let decoded = decode_entities(caption);
    let said = decoded
        .lines()
        .map(|l| RE_LINK.replace_all(l, " ").into_owned())
        .filter(|l| has_words(l))
        .map(|l| tidy_for(&l, url))
        .find(|l| !is_watch_call(l) && !is_junk_title(l));
    match said {
        Some(l) => cut_at_word(first_sentence(&l), MAX_CAPTION_TITLE_CHARS),
        None => hashtag_words(&decoded),
    }
}

/// `s` up to the end of its first sentence. A full stop after a short word
/// («κ. Παπάς», «Αγ. Νικόλαος») or before a small letter does not end one.
fn first_sentence(s: &str) -> &str {
    let mut chars = s.char_indices().peekable();
    let mut word = 0;
    while let Some((i, c)) = chars.next() {
        let next_is_space = chars.peek().is_some_and(|(_, n)| n.is_whitespace());
        let ends = next_is_space && matches!(c, '!' | '?' | ';' | '.') && (c != '.' || word > 3);
        if ends {
            let rest = s[i + c.len_utf8()..].trim_start();
            if !rest.starts_with(char::is_lowercase) {
                return &s[..i + if c == '.' { 0 } else { c.len_utf8() }];
            }
        }
        word = if c.is_alphanumeric() { word + 1 } else { 0 };
    }
    s
}

/// `s` within `max` characters, cut between words; `None` when empty.
fn cut_at_word(s: &str, max: usize) -> Option<String> {
    let s = s.trim();
    if s.chars().count() <= max {
        return Some(s.to_string()).filter(|s| !s.is_empty());
    }
    let cut: String = s.chars().take(max).collect();
    let whole = cut.rfind(char::is_whitespace).map(|i| cut[..i].trim_end().to_string()).filter(|c| !c.is_empty());
    Some(whole.unwrap_or(cut))
}

/// Entities decoded, one line, at most `max` characters; `None` when empty.
fn line(raw: &str, max: usize) -> Option<String> {
    let l = decode_entities(raw).split_whitespace().collect::<Vec<_>>().join(" ");
    Some(l.chars().take(max).collect::<String>()).filter(|l| !l.is_empty())
}

/// Whether a tidied title is empty, only a link, or a login or error page's.
fn says_nothing(t: &str) -> bool {
    t.is_empty() || RE_TITLE_LINK.replace_all(t, "").trim().is_empty() || is_junk_title(t)
}

/// [`tidy_for`], when something is left that is not a login or error page's title.
fn clean_title(raw: &str, url: &str) -> Option<String> {
    Some(tidy_for(raw, url)).filter(|t| !says_nothing(t))
}

/// Titles of pages that are not the story (P23.2): a challenge, a consent
/// page, a login, an error, a bare site name. Compared whole, never as a
/// part of a headline («Σύνδεση Κρήτης - Αθήνας» is one).
const JUNK_TITLES: &[&str] = &[
    "Just a moment", "One moment please", "Please wait", "Checking your browser", "Attention Required",
    "Attention Required Cloudflare", "Access denied", "Access to this page has been denied", "Forbidden", "403 Forbidden",
    "Error 403", "403", "Are you a robot", "Are you human", "Robot Check", "Security check", "Verify you are human", "Captcha",
    "Before you continue", "Before you continue to YouTube", "Before you continue to Google",
    "Πριν συνεχίσετε στο YouTube", "Πριν συνεχίσετε", "Log in", "Login", "Log in or sign up", "Log in to Facebook",
    "Log into Facebook", "Login Instagram", "Sign in", "Sign up", "Log in to continue", "Σύνδεση", "Σύνδεση Instagram",
    "Είσοδος", "Συνδεθείτε", "Σύνδεση στο Facebook", "Σύνδεση ή εγγραφή", "Συνδεθείτε ή εγγραφείτε", "Instagram",
    "Facebook", "TikTok", "YouTube", "X", "Twitter", "404", "Error 404", "404 Error", "Not found", "404 Not found",
    "404 Page not found", "Page not found", "Page not found 404", "Σφάλμα 404", "Η σελίδα δεν βρέθηκε",
    "404 Η σελίδα δεν βρέθηκε", "Η σελίδα δε βρέθηκε", "Η σελίδα που ζητήσατε δεν βρέθηκε", "Σελίδα δεν βρέθηκε",
    "Δεν βρέθηκε", "Δεν βρέθηκε η σελίδα", "Internal Server Error", "500 Internal Server Error", "Bad Gateway",
    "502 Bad Gateway", "Service Unavailable", "503 Service Unavailable", "This page isn't available",
    "Content not found", "Video unavailable", "Untitled", "Error", "Σφάλμα",
    // Logins and file shares, and services whose home page names only them.
    "Sign in to your account", "Sign in to continue", "Sign in to your Microsoft account", "Sign in - Google Accounts",
    "Log in to your account", "Login required", "Session expired", "Your session has expired", "Transfer expired",
    "This transfer has expired", "Link expired", "This link has expired", "File not found", "File expired", "Folder not found",
    "Page expired", "Access required", "Request access", "You need access", "You need permission", "Microsoft OneDrive", "OneDrive",
    "SharePoint", "Google Drive", "Google Drive Quota exceeded", "Dropbox", "WeTransfer", "TransferNow", "MEGA", "iCloud", "iCloud Drive",
    "Συνδεθείτε στον λογαριασμό σας", "Σύνδεση στον λογαριασμό σας", "Σύνδεση στο λογαριασμό σας", "Είσοδος συνδρομητών",
    "Απαιτείται σύνδεση", "Η συνεδρία έληξε", "Η μεταφορά έληξε", "Ο σύνδεσμος έληξε", "Ο σύνδεσμος έχει λήξει",
    "Το αρχείο δεν βρέθηκε", "Ζητήστε πρόσβαση", "Απαιτείται άδεια πρόσβασης", "ΑΠΕ-ΜΠΕ", "Audiovisual Service",
];

static JUNK_KEYS: LazyLock<std::collections::HashSet<String>> = LazyLock::new(|| JUNK_TITLES.iter().filter_map(|t| latin_key(t)).collect());

fn is_junk_title(title: &str) -> bool {
    latin_key(title).is_some_and(|k| JUNK_KEYS.contains(&k))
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
    &["DEITE VINTEO", "DEITE TO VINTEO", "VINTEO", "VIDEO", "VID", "FOTO", "FOTOGRAFIES", "PHOTOS", "LIVE", "ZONTANA"];

/// `s` in ELOT 743 capitals, letters and digits only, words apart by one space.
fn latin_words(s: &str) -> String {
    omni_core::translit::translit(s)
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|w| !w.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

/// [`latin_words`] to compare by: `None` when a letter of `s` has no ELOT 743
/// form (Cyrillic, Arabic, Hebrew, Chinese …), since what is left of such a
/// text («», «24») is not it, nor when there is no letter at all.
fn latin_key(s: &str) -> Option<String> {
    let whole = s.chars().filter(|c| c.is_alphanumeric()).all(|c| c.is_ascii() || !latin_words(&c.to_string()).is_empty());
    Some(latin_words(s)).filter(|k| whole && !k.is_empty())
}

/// Whether two names are the same words, whatever their case and accents.
fn same_words(a: &str, b: &str) -> bool {
    let raw = |s: &str| s.split_whitespace().collect::<Vec<_>>().join(" ").to_lowercase();
    match (latin_key(a), latin_key(b)) {
        (Some(a), Some(b)) => a == b,
        (None, None) => !raw(a).is_empty() && raw(a) == raw(b),
        _ => false,
    }
}

/// The letters of a name run together, small («Daily Mail» → `dailymail`).
fn letters_of(s: &str) -> String {
    latin_key(s).unwrap_or_default().replace(' ', "").to_lowercase()
}

/// The letters of the registrable label of `url` and of its whole domain
/// (`in.gr` → `in`, `ingr`).
fn site_letters(url: &str) -> (String, String) {
    let domain = omni_core::urlnorm::registrable_domain(url).unwrap_or_default().to_lowercase();
    let letters = |s: &str| s.chars().filter(char::is_ascii_alphanumeric).collect::<String>();
    (letters(domain.split('.').next().unwrap_or_default()), letters(&domain))
}

fn is_watch_call(s: &str) -> bool {
    latin_key(s).is_some_and(|k| WATCH_CALLS.contains(&k.as_str()))
}

/// Whether a title part is the site's own name: its letters are the
/// registrable label (`euronews`, «Euronews», «LiFO») or the whole
/// registrable domain (`in.gr` → `ingr`), or its first word, as written in
/// Latin letters, is the label («Euronews Ελλάδα», «LiFO.gr»). Never a part
/// that only contains the label: «Ο Στάρμερ» on star.gr, «Ρεάλ Μαδρίτης» on
/// real.gr are headlines.
fn is_site_name(s: &str, label: &str, domain: &str) -> bool {
    let letters = letters_of(s);
    let first_word = s.split(|c: char| !c.is_alphanumeric()).find(|w| !w.is_empty()).unwrap_or_default().to_lowercase();
    !label.is_empty() && (letters == label || letters == domain || first_word == label)
}

/// [`tidy`], then the page's own clutter cut (P21.4): emoji, hashtags and
/// handles, a bracketed «(ΒΙΝΤΕΟ)», and, at either end, the site's name
/// and a «Δείτε βίντεο». Never empty when `raw` had words. Also for a title
/// yt-dlp gives (the worker's naming, P21.4b).
pub fn tidy_for(raw: &str, url: &str) -> String {
    tidy_with(raw, url, &[])
}

/// A site's longer name at the end of a title («Daily Mail Online» on
/// dailymail.co.uk). Only for a label long enough not to begin other names
/// («Ρεάλ Μαδρίτης» on real.gr), and only when nothing but such an ending
/// follows its words: «Έθνος και θρησκεία» on ethnos.gr is a headline's part.
fn is_longer_site_name(s: &str, label: &str) -> bool {
    const ENDINGS: &[&str] = &["online", "news", "gr", "com", "tv", "live", "radio", "portal", "magazine", "ellada", "greece", "cyprus"];
    if label.len() < 6 {
        return false;
    }
    let mut words = s.split(|c: char| !c.is_alphanumeric()).filter(|w| !w.is_empty()).take(6).map(letters_of);
    let mut name = String::new();
    while name.len() < label.len() {
        // A word without Latin letters is no part of the label.
        let Some(w) = words.next().filter(|w| !w.is_empty()) else { return false };
        name.push_str(&w);
    }
    name == label && words.all(|w| ENDINGS.contains(&w.as_str()))
}

/// «Video:», «Βίντεο.», «WATCH:» before the headline.
static RE_VIDEO_LABEL: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)^(?:video|watch|β[ιί]ντεο)\s*(?::\s*|\.\s+)").unwrap());

/// [`tidy_for`], with the names the page gives its site (`sites`).
fn tidy_with(raw: &str, url: &str, sites: &[String]) -> String {
    let basic = tidy(raw);
    let unlinked = RE_TITLE_LINK.replace_all(&basic, " ");
    let untagged = RE_TAG_OR_HANDLE.replace_all(&unlinked, " ");
    let plain: String =
        untagged.chars().filter(|c| c.is_alphanumeric() || c.is_whitespace() || KEPT_PUNCTUATION.contains(*c)).collect();
    let unbracketed = RE_BRACKETED.replace_all(&plain, |c: &regex::Captures| {
        if is_watch_call(&c[1]) {
            " ".to_string()
        } else {
            c[0].to_string()
        }
    });
    let mut whole = unbracketed.split_whitespace().collect::<Vec<_>>().join(" ");
    if unlinked != basic {
        // What stood before or after the link.
        whole = whole.trim_matches(|c: char| c.is_whitespace() || "|-–—:".contains(c)).to_string();
    }
    let mut t = whole.clone();
    for sep in &SEGMENT_SEPARATORS[1..] {
        t = t.replace(sep, SEGMENT_SEPARATORS[0]);
    }
    let (label, domain) = site_letters(url);
    let clutter = |s: &str| is_site_name(s, &label, &domain) || is_watch_call(s) || sites.iter().any(|n| same_words(s, n));
    let mut parts: Vec<&str> = t.split(SEGMENT_SEPARATORS[0]).map(str::trim).filter(|p| !p.is_empty()).collect();
    let all = parts.len();
    while parts.len() > 1 && parts.last().is_some_and(|p| clutter(p) || is_longer_site_name(p, &label)) {
        parts.pop();
    }
    while parts.len() > 1 && parts.first().is_some_and(|p| clutter(p)) {
        parts.remove(0);
    }
    // Nothing cut: the title keeps its own separators.
    let cleaned = if parts.len() == all { whole } else { parts.join(" - ") };
    let label_cut = RE_VIDEO_LABEL.replace(&cleaned, "").trim().to_string();
    let cleaned = if label_cut.is_empty() { cleaned } else { label_cut };
    if cleaned.is_empty() {
        basic
    } else {
        cleaned.chars().take(MAX_TITLE_CHARS).collect()
    }
}

/// Entities decoded, whitespace collapsed, a site's " - YouTube" tail cut,
/// length capped.
fn tidy(raw: &str) -> String {
    let mut t = decode_entities(raw).split_whitespace().collect::<Vec<_>>().join(" ");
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
        let titles = TitleSource::Web.lookup(&[url.clone(), format!("http://localhost:{port}/page")]).await;
        assert!(titles.is_empty(), "{titles:?}");
        assert_eq!(web_info(&url).await, None);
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
        assert_eq!(title_from_oembed(&x, "https://x.com/someone/status/1").as_deref(), Some("Διαγωνισμός παρκαρίσματος & άλλα"));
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

    /// P23.2: a page's description, from the best of its three names, and the
    /// entities of its title for real.
    #[test]
    fn a_page_gives_its_title_and_its_description() {
        let url = "https://www.example-portal.gr/a";
        let page = r#"<title>Portal</title>
            <meta name="twitter:description" content="γ"><meta name="description" content="β">
            <meta content="Ο δήμαρχος: «Don't panic»
              &#8211; τι είπε" property="og:description">
            <meta property="og:title" content="Σεισμός &laquo;4,8&raquo; στη Σητεία">"#;
        assert_eq!(
            info_from_html(page, url),
            Some(LinkInfo {
                title: Some("Σεισμός «4,8» στη Σητεία".into()),
                description: Some("Ο δήμαρχος: «Don't panic» – τι είπε".into()),
                author: None
            })
        );
        let long = format!(r#"<title>Τίτλος</title><meta name="description" content="{}">"#, "ά".repeat(900));
        assert_eq!(info_from_html(&long, url).unwrap().description.unwrap().chars().count(), 300);
        assert_eq!(description_from_html(r#"<meta name="description" content="Enjoy the videos and music you love, upload">"#), None);
        // A page that is not the story says nothing, whatever its description.
        let wall = r#"<title>Just a moment...</title><meta name="description" content="Portal, all the news">"#;
        assert_eq!(info_from_html(wall, url), None);
    }

    /// Junk titles are compared whole. Negative control: `contains` instead
    /// of the whole comparison → the headlines below are lost.
    #[test]
    fn a_login_or_error_page_has_no_title_and_a_headline_keeps_its_words() {
        for (title, url) in [
            ("Just a moment...", "https://www.example-portal.gr/a"),
            ("Attention Required! | Cloudflare", "https://www.example-portal.gr/a"),
            ("Access denied", "https://www.example-portal.gr/a"),
            ("Are you a robot?", "https://www.example-portal.gr/a"),
            ("Before you continue to YouTube", "https://www.youtube.com/watch?v=x"),
            ("Log in | Facebook", "https://www.facebook.com/x"),
            ("Facebook – log in or sign up", "https://www.facebook.com/x"),
            ("Login • Instagram", "https://www.instagram.com/reel/x/"),
            ("Σύνδεση", "https://www.example-portal.gr/a"),
            ("Instagram", "https://www.instagram.com/reel/x/"),
            ("404 - Page not found", "https://www.example-portal.gr/a"),
            ("Η σελίδα δεν βρέθηκε", "https://www.example-portal.gr/a"),
            ("Η σελίδα δεν βρέθηκε - Example-portal", "https://www.example-portal.gr/a"),
        ] {
            assert_eq!(title_from_html(&format!("<title>{title}</title>"), url), None, "{title}");
        }
        for title in ["Σύνδεση Κρήτης με Πειραιά: νέα δρομολόγια", "Το Instagram αλλάζει τους κανόνες", "404 μέρες στη φυλακή", "Access denied to journalists in port"] {
            assert_eq!(title_from_html(&format!("<title>{title}</title>"), "https://www.example-portal.gr/a").as_deref(), Some(title));
        }
    }

    /// P23.2: a caption's first words, when the title only names the account.
    /// Negative control: `is_account_name` returning false → "Video by …" stays.
    #[test]
    fn a_post_is_called_by_its_caption() {
        let ig = "https://www.instagram.com/reel/abc/";
        let fb = "https://www.facebook.com/watch/?v=1";
        let post = |title: &str, caption: &str, url: &str| {
            let p = RawPost {
                title: Some(title.to_string()).filter(|t| !t.is_empty()),
                description: Some(caption.to_string()).filter(|t| !t.is_empty()),
                author: Some("Example Kriti".into()),
            };
            info_from_post(&p, url).and_then(|i| i.title)
        };
        for (title, caption, want) in [
            ("Video by examplekriti", "Φωτιά στα Χανιά 🔥 #breaking\nΔεύτερη γραμμή", Some("Φωτιά στα Χανιά")),
            ("Reel by examplekriti", "🔥🔥\n@someone\nΟ κ. Παπάς μίλησε στη Σητεία. Και μετά έφυγε.", Some("Ο κ. Παπάς μίλησε στη Σητεία")),
            ("examplekriti on Instagram", "Τι έγινε στο λιμάνι; Δείτε", Some("Τι έγινε στο λιμάνι;")),
            ("Example Kriti", "#σεισμός #Σητεία_Κρήτη", Some("σεισμός Σητεία Κρήτη")),
            ("", "ΔΕΙΤΕ ΒΙΝΤΕΟ\nhttps://example.org/x Πλημμύρα στο Ηράκλειο", Some("Πλημμύρα στο Ηράκλειο")),
            ("Post by examplekriti", "🔥🔥🔥", None),
            ("Post by examplekriti", "@someone @other", None),
            ("Video by examplekriti", "", None),
            ("Συναυλία στα Ανώγεια", "άλλο", Some("Συναυλία στα Ανώγεια")),
        ] {
            assert_eq!(post(title, caption, ig).as_deref(), want, "{title} / {caption}");
        }
        assert_eq!(post("1.2K views · 35 reactions | Φωτιά στα Χανιά | Example Kriti", "x", fb).as_deref(), Some("Φωτιά στα Χανιά"));
        assert_eq!(post("12 views | Example Kriti", "Καύσωνας στη Μεσαρά", fb).as_deref(), Some("Καύσωνας στη Μεσαρά"));
        // Such words are a real title elsewhere.
        assert!(!is_account_name("Video by the sea", None, "https://youtu.be/abcdefghijk"));
        let long = post("", &"λέξη ".repeat(80), ig).unwrap();
        assert!(long.chars().count() <= 120 && long.ends_with("λέξη"), "{long}");
    }

    #[test]
    fn an_oembed_answer_gives_the_account_too() {
        let yt = "https://youtu.be/abcdefghijk";
        let i = info_from_oembed(&json!({"title": "Σεισμός στη Σητεία", "author_name": "Example Channel"}), yt, Some("π".into())).unwrap();
        assert_eq!((i.title.as_deref(), i.description.as_deref(), i.author.as_deref()), (Some("Σεισμός στη Σητεία"), Some("π"), Some("Example Channel")));
        // The page failed: the title stands. Nothing but an account: nothing.
        assert_eq!(info_from_oembed(&json!({"title": "Τίτλος"}), yt, None), Some("Τίτλος".into()));
        assert_eq!(info_from_oembed(&json!({"author_name": "Example Channel"}), yt, None), None);
        let tt = info_from_oembed(&json!({"title": "#φωτιά #χανιά", "author_name": "x"}), "https://www.tiktok.com/@x/video/1", None).unwrap();
        assert_eq!(tt.title.as_deref(), Some("φωτιά χανιά"));
    }

    #[test]
    fn a_platform_page_counts_only_from_its_own_site() {
        assert_eq!(platform_page("https://youtu.be/abc?si=1").as_deref(), Some("https://www.youtube.com/watch?v=abc"));
        assert_eq!(platform_page("https://dai.ly/x1").as_deref(), Some("https://www.dailymotion.com/video/x1"));
        assert_eq!(platform_page("https://vimeo.com/1").as_deref(), Some("https://vimeo.com/1"));
        assert_eq!((platform_page("https://x.com/a/status/1"), platform_page("https://www.tiktok.com/@a/video/1")), (None, None));
        let from = |u: &str| Url::parse(u).unwrap();
        let yt = "https://www.youtube.com/watch?v=abc";
        assert!(same_page_site(yt, &from("https://m.youtube.com/watch?v=abc")));
        assert!(!same_page_site(yt, &from("https://consent.youtube.com/m?continue=x")));
        assert!(!same_page_site(yt, &from("https://accounts.google.com/")));
    }

    #[derive(Debug, Default)]
    struct Posts {
        asked: std::sync::Mutex<Vec<String>>,
        now: std::sync::atomic::AtomicUsize,
        most: std::sync::atomic::AtomicUsize,
        /// Never answers when `None`.
        takes: Option<Duration>,
    }

    #[async_trait]
    impl SocialLookup for Posts {
        async fn post(&self, url: &str) -> Option<RawPost> {
            use std::sync::atomic::Ordering::SeqCst;
            self.asked.lock().unwrap().push(url.to_string());
            let n = self.now.fetch_add(1, SeqCst) + 1;
            self.most.fetch_max(n, SeqCst);
            match self.takes {
                Some(d) => tokio::time::sleep(d).await,
                None => std::future::pending().await,
            }
            self.now.fetch_sub(1, SeqCst);
            Some(RawPost { title: Some("Video by x".into()), description: Some("Φωτιά στα Χανιά".into()), author: Some("x".into()) })
        }
    }

    /// The social slots are the process's: these two tests take turns.
    static SLOTS_TEST: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    /// P23.2: only a social site's own web address reaches yt-dlp, and two at
    /// a time. Negative controls: `is_social` true for all → the first half
    /// fails; no `_slot` → `most` is 5.
    #[tokio::test(start_paused = true)]
    async fn the_social_lookup_is_asked_only_about_social_sites_two_at_a_time() {
        let _turn = SLOTS_TEST.lock().await;
        for bad in [
            "http://127.0.0.1:9/reel/1", "http://10.0.0.5/instagram.com", "https://instagram.com.evil.example/reel/1",
            "https://notinstagram.com/reel/1", "ftp://instagram.com/x", "https://instagram.com:8443/x",
            "https://user:pw@instagram.com/x", "file:///c:/instagram.com", "not a link",
        ] {
            assert!(!is_social(bad), "{bad}");
        }
        for good in ["https://www.instagram.com/reel/1/", "https://fb.watch/x/", "https://m.facebook.com/x", "https://vm.tiktok.com/x/"] {
            assert!(is_social(good), "{good}");
        }
        let posts = Arc::new(Posts { takes: Some(Duration::from_secs(4)), ..Default::default() });
        let from = TitleSource::WebAndSocial(posts.clone());
        let mut urls: Vec<String> = (0..5).map(|i| format!("https://www.instagram.com/reel/{i}/")).collect();
        urls.push("http://127.0.0.1:9/reel/1".into());
        let found = from.lookup(&urls).await;
        assert_eq!(found.len(), 5);
        assert_eq!(found[&urls[0]].title.as_deref(), Some("Φωτιά στα Χανιά"));
        assert_eq!(posts.asked.lock().unwrap().len(), 5, "the private address was not asked");
        assert_eq!(posts.most.load(std::sync::atomic::Ordering::SeqCst), SOCIAL_AT_ONCE);
        // Without the daemon's lookup, nothing.
        assert!(TitleSource::Web.lookup(&urls[..5]).await.is_empty());
    }

    /// A lookup that never answers holds the mail 15 s in all, not 12 s per
    /// pair, and gives its slot back. Negative control: `join_next` without
    /// the deadline → 36 s.
    #[tokio::test(start_paused = true)]
    async fn hanging_lookups_end_at_the_budget() {
        let _turn = SLOTS_TEST.lock().await;
        let from = TitleSource::WebAndSocial(Arc::new(Posts::default()));
        let urls: Vec<String> = (0..6).map(|i| format!("https://www.instagram.com/reel/{i}/")).collect();
        let t0 = tokio::time::Instant::now();
        assert!(from.lookup(&urls).await.is_empty());
        assert_eq!(tokio::time::Instant::now() - t0, LOOKUP_BUDGET);
        tokio::task::yield_now().await;
        assert_eq!(SOCIAL_SLOTS.available_permits(), SOCIAL_AT_ONCE);
    }

    /// Fix round 1: names in a script ELOT 743 has no letters for were all
    /// "" and so all equal. Negative control: `latin_key` without its check
    /// of every letter → the titles are dropped.
    #[test]
    fn a_title_in_another_script_is_not_taken_for_the_account() {
        let fb = "https://www.facebook.com/watch/?v=1";
        let title = |title: &str, author: &str| {
            let p = RawPost { title: Some(title.into()), description: None, author: Some(author.into()) };
            info_from_post(&p, fb).and_then(|i| i.title)
        };
        assert_eq!(title("Пожар в порту", "Пример Канал").as_deref(), Some("Пожар в порту"));
        assert_eq!(title("пример  канал", "Пример Канал"), None, "the account's own name");
        assert_eq!(title("Пожар в порту | Пример Канал", "Пример Канал").as_deref(), Some("Пожар в порту"));
        assert_eq!(title("حريق في الميناء | صور جديدة", "قناة المثال").as_deref(), Some("حريق في الميناء | صور جديدة"));
        // Only the digits and the Latin words of these have ELOT 743 letters.
        assert_eq!(title("Пожар 24", "Канал 24").as_deref(), Some("Пожар 24"));
        assert_eq!(title_from_html("<title>Маршрут 404</title>", "https://www.example-portal.gr/a").as_deref(), Some("Маршрут 404"));
        assert_eq!(tidy_for("Пожар в порту - Новое video", "https://www.example-portal.gr/a"), "Пожар в порту - Новое video");
        assert_eq!(tidy_for("Пожар в порту - Против euronews", "https://gr.euronews.com/a"), "Пожар в порту - Против euronews");
    }

    /// Fix round 1: pages that are not the story, seen on real links.
    /// Negative control: `is_site_itself` returning false and the new junk
    /// titles gone → these come back as titles.
    #[test]
    fn a_share_page_and_a_bare_site_name_are_no_title() {
        let url = "https://files.example-share.com/x";
        for t in [
            "Sign in to your account", "Transfer expired", "Microsoft OneDrive", "ΑΠΕ-ΜΠΕ", "Audiovisual Service",
            "Συνδεθείτε στον λογαριασμό σας", "Η μεταφορά έληξε", "This link has expired", "Example Share", "example-share.com",
        ] {
            assert_eq!(title_from_html(&format!("<title>{t}</title>"), url), None, "{t}");
        }
        for tag in [r#"<meta property="og:site_name" content="Νέα του Κάμπου">"#, r#"<meta name="application-name" content="ΝΕΑ ΤΟΥ ΚΑΜΠΟΥ">"#] {
            let page = |title: &str| title_from_html(&format!("{tag}<title>{title}</title>"), url);
            assert_eq!(page("Νέα του κάμπου"), None, "{tag}");
            assert_eq!(page("Νέα του κάμπου: καλή σοδειά").as_deref(), Some("Νέα του κάμπου: καλή σοδειά"));
        }
        // The page's own <title> still counts when its og:title is only the site.
        let both = r#"<meta property="og:site_name" content="Κάμπος"><meta property="og:title" content="Κάμπος"><title>Χαλάζι στη Μεσαρά | Κάμπος</title>"#;
        assert_eq!(title_from_html(both, url).as_deref(), Some("Χαλάζι στη Μεσαρά"));
        for t in ["Transfer expired players: the list", "Sign in to your account, says a fake email", "Το ΑΠΕ-ΜΠΕ γιορτάζει"] {
            assert_eq!(title_from_html(&format!("<title>{t}</title>"), url).as_deref(), Some(t));
        }
    }

    /// Fix round 1: the site's longer name at the end, and a «Video:» in front.
    #[test]
    fn a_longer_site_name_and_a_video_label_are_cut() {
        let paper = "https://www.dailyexample.co.uk/news/article-1/x.html";
        assert_eq!(tidy_for("Video: Moment goats cross a bridge … | Daily Example Online", paper), "Moment goats cross a bridge");
        assert_eq!(tidy_for("Goats cross a bridge – Daily Example Online", paper), "Goats cross a bridge");
        let tagged = r#"<meta property="og:site_name" content="Ο Κάμπος Σήμερα"><title>Χαλάζι στη Μεσαρά - Ο Κάμπος Σήμερα</title>"#;
        assert_eq!(title_from_html(tagged, "https://www.oks.example/a").as_deref(), Some("Χαλάζι στη Μεσαρά"));
        let url = "https://www.example-portal.gr/a";
        for raw in [
            "Βίντεο. Χαλάζι στη Μεσαρά", "ΒΙΝΤΕΟ: Χαλάζι στη Μεσαρά", "WATCH: Χαλάζι στη Μεσαρά", "Χαλάζι στη Μεσαρά (vid)",
            "Χαλάζι στη Μεσαρά (video)", "Χαλάζι στη Μεσαρά (βίντεο)", "Χαλάζι στη Μεσαρά [video]",
        ] {
            assert_eq!(tidy_for(raw, url), "Χαλάζι στη Μεσαρά", "{raw}");
        }
        // The site's name as the first word of the headline's last part.
        assert_eq!(tidy_for("Εκλογές 2026 - Έθνος και θρησκεία", "https://www.ethnos.gr/a"), "Εκλογές 2026 - Έθνος και θρησκεία");
        assert_eq!(tidy_for("Εκλογές 2026 - Έθνος Online", "https://www.ethnos.gr/a"), "Εκλογές 2026");
        // Words of the headline, not labels; a short site label is in many names.
        assert_eq!(tidy_for("Video games στα σχολεία", url), "Video games στα σχολεία");
        assert_eq!(tidy_for("Νίκη με ανατροπή - Ρεάλ Μαδρίτης", "https://www.real.gr/x"), "Νίκη με ανατροπή - Ρεάλ Μαδρίτης");
        assert_eq!(tidy_for("Video:", url), "Video:", "never empty");
    }

    /// Fix round 1: the useful words after a channel's calls, from YouTube's
    /// whole description when the page has it.
    #[test]
    fn a_description_is_read_past_the_channel_s_calls() {
        let meta = |d: &str| format!(r#"<meta name="description" content="{d}">"#);
        for (d, want) in [
            ("➡️ Subscribe EXAMPLE TV: https://example.org/s Χαλάζι στη Μεσαρά", Some("Χαλάζι στη Μεσαρά")),
            ("Subscribe Here: http://example.org/aWebsite: http://example.org/bInstagram: http://example.org/c", None),
            ("Χαλάζι στη Μεσαρά. Δείτε https://example.org/x", Some("Χαλάζι στη Μεσαρά. Δείτε")),
        ] {
            assert_eq!(description_from_html(&meta(d)).as_deref(), want, "{d}");
        }
        let page = format!(
            r#"{}<script>var ytInitialPlayerResponse = {{"videoDetails":{{"shortDescription":"➡️ Subscribe EXAMPLE TV: https://example.org/s\nFollow us:\nInstagram: @exampletv\n\nΧαλάζι \"καρύδι\" στη Μεσαρά","x":1}}}};</script>"#,
            meta("➡️ Subscribe EXAMPLE TV: https://example.org/s Follow us...")
        );
        assert_eq!(platform_page_description(&page).as_deref(), Some("Χαλάζι \"καρύδι\" στη Μεσαρά"));
        // Cut off at the page cap: the short one is used.
        let cut = format!(r#"{}<script>{{"shortDescription":"Χαλά"#, meta("Σεισμός στη Σητεία"));
        assert_eq!(platform_page_description(&cut).as_deref(), Some("Σεισμός στη Σητεία"));
    }

    /// Fix round 2: short links without a scheme are no words of a title.
    #[test]
    fn a_short_link_is_cut_from_a_title() {
        let x = "https://x.com/someone/status/1";
        for (raw, want) in [
            ("Χαλάζι στη Μεσαρά pic.twitter.com/AbCd", Some("Χαλάζι στη Μεσαρά")),
            ("Χαλάζι στη Μεσαράpic.x.com/AbCd", Some("Χαλάζι στη Μεσαρά")),
            ("Χαλάζι στη Μεσαρά: t.co/AbCd | bit.ly/x1", Some("Χαλάζι στη Μεσαρά")),
            ("pic.twitter.com/AbCd", None),
            ("Τι είναι το bit.ly και το t.co", Some("Τι είναι το bit.ly και το t.co")),
            ("Μήνυμα στο report.co/nea για το χαλάζι", Some("Μήνυμα στο report.co/nea για το χαλάζι")),
            ("Live Streaming: Η συνέντευξη του δημάρχου", Some("Live Streaming: Η συνέντευξη του δημάρχου")),
        ] {
            assert_eq!(clean_title(raw, x).as_deref(), want, "{raw}");
            assert_eq!(title_from_html(&format!("<title>{raw}</title>"), "https://www.example-portal.gr/a").as_deref(), want, "{raw}");
        }
    }
}
