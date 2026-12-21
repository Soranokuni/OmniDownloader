//! The provider-neutral shape of one inbound email (plan P4.1).
//!
//! Every mail source reduces a message to [`InboundMail`]; the parser only
//! ever sees this type, which is what lets it be tested offline from `.eml`
//! fixtures.

use anyhow::{Context, Result};
use chrono::{DateTime, TimeZone, Utc};
use mailparse::{parse_mail, DispositionType, MailHeaderMap, ParsedMail};
use regex::Regex;
use serde::{Deserialize, Serialize};
use std::sync::LazyLock;

/// One attachment, described but not downloaded.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AttachmentMeta {
    /// Provider id: the Graph attachment id, or the MIME part path (`"2"`,
    /// `"1.3"`) for a raw RFC 822 message.
    pub id: String,
    pub name: String,
    pub content_type: String,
    pub size: u64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct InboundMail {
    /// Provider id used to mark / move / reply (the Graph message id).
    pub id: String,
    /// RFC 5322 `Message-ID`, the idempotency key (E-07). Kept with its angle
    /// brackets exactly as the header carried them.
    pub internet_message_id: String,
    pub from_address: String,
    pub from_name: String,
    pub to: Vec<String>,
    pub cc: Vec<String>,
    pub subject: String,
    pub received_at: Option<DateTime<Utc>>,
    /// Plain-text body. Empty when the message only had HTML.
    pub body_text: String,
    pub body_html: Option<String>,
    pub attachments: Vec<AttachmentMeta>,
    /// The mail carries a non-empty `List-Unsubscribe` header: bulk mail
    /// (P18.13). False when the source does not say.
    #[serde(default)]
    pub list_unsubscribe: bool,
    /// A machine sent it (P22.1, [`auto_generated`]): a list, an automatic
    /// answer, a campaign. False when the source does not say.
    #[serde(default)]
    pub auto_generated: bool,
    /// The HTML part converted to text, made on the first read (P17.39).
    /// Only a `body_html` written after a read could make it stale; no code
    /// does that (the sources fill the body before anyone reads it).
    #[doc(hidden)]
    #[serde(skip)]
    pub readable_cache: ReadableCache,
}

/// The most of a mail's text anyone reads (P17.39), in bytes.
pub const MAX_READABLE_BODY: usize = 1024 * 1024;

/// The HTML body as text, cut to [`MAX_READABLE_BODY`], and whether it was
/// cut. A clone starts empty, so a copy whose body is changed converts anew.
#[derive(Default)]
pub struct ReadableCache(std::sync::OnceLock<(String, bool)>);

impl Clone for ReadableCache {
    fn clone(&self) -> Self {
        Self::default()
    }
}

impl std::fmt::Debug for ReadableCache {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ReadableCache(..)")
    }
}

/// How far back from the limit [`cut_body`] looks for a line end or a space.
const CUT_WINDOW: usize = 64 * 1024;

/// `s` cut to at most [`MAX_READABLE_BODY`] bytes; `true` when it was cut.
///
/// The cut is the last line end within [`CUT_WINDOW`] before the limit, else
/// the last whitespace in that window, else the limit on a character
/// boundary: a far-away line end never throws most of the megabyte away.
/// The kept text never ends inside a link: when its last token is a link
/// and the text after the cut goes on with it (the cut splits the token, or
/// the next line is one token of URL characters, as a hard wrap leaves it),
/// the cut moves back to the line end before that token (within
/// [`CUT_WINDOW`]), else to just before the token. This repeats, so a link
/// wrapped over several lines is dropped whole, never queued in part.
fn cut_body(s: &str) -> (&str, bool) {
    if s.len() <= MAX_READABLE_BODY {
        return (s, false);
    }
    let mut end = MAX_READABLE_BODY;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    let mut floor = end.saturating_sub(CUT_WINDOW);
    while !s.is_char_boundary(floor) {
        floor += 1;
    }
    let window = &s[floor..end];
    let mut cut = window
        .rfind('\n')
        .or_else(|| window.char_indices().rev().find(|(_, c)| c.is_whitespace()).map(|(i, _)| i))
        .map(|i| floor + i)
        .unwrap_or(end);
    while let Some(token_start) = link_cut_at(s, cut) {
        let line_end = s[..token_start].rfind('\n').filter(|&i| token_start - i <= CUT_WINDOW);
        cut = line_end.unwrap_or(token_start);
    }
    (&s[..cut], true)
}

/// A link token, or a bare host with a path (`we.tl/t-…`).
static RE_LINK_TOKEN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)(?:https?://|www\.|^[^a-z0-9]*(?:[a-z0-9](?:[a-z0-9-]*[a-z0-9])?\.)+[a-z]{2,24}/)").unwrap()
});

/// When `s[..cut]` ends inside a link that `s[cut..]` goes on with, the
/// start of that link's token; see [`cut_body`].
fn link_cut_at(s: &str, cut: usize) -> Option<usize> {
    let kept = s[..cut].trim_end();
    let token_start = kept.char_indices().rev().find(|(_, c)| c.is_whitespace()).map_or(0, |(i, c)| i + c.len_utf8());
    let token = &kept[token_start..];
    if token.is_empty() || !RE_LINK_TOKEN.is_match(token) {
        return None;
    }
    let rest = &s[kept.len()..];
    if !rest.starts_with(char::is_whitespace) {
        return Some(token_start); // the cut splits the token
    }
    // Spaces then more text on the same line end the link; a line end goes
    // on to the next line, which continues the link only when it is one
    // token of URL characters that does not start a link of its own.
    let after = rest.trim_start_matches([' ', '\t', '\r']);
    let next = after.strip_prefix('\n')?;
    let next = next.trim_start_matches([' ', '\t', '\r']);
    let is_url_char = |c: char| c.is_ascii_alphanumeric() || "-._~:/?#[]@!$&'()*+,;=%".contains(c);
    let len = next.find(char::is_whitespace).unwrap_or(next.len());
    let (word, tail) = next.split_at(len);
    let line_ends = tail.trim_start_matches([' ', '\t', '\r']);
    let continues = !word.is_empty()
        && word.chars().all(is_url_char)
        && !RE_LINK_TOKEN.is_match(word)
        && (line_ends.is_empty() || line_ends.starts_with('\n'));
    continues.then_some(token_start)
}

/// Whether a mail's headers say a machine sent it (P22.1): `Auto-Submitted`
/// other than `no`, `Precedence` bulk, list or junk, a `List-Id`, or a
/// `Feedback-ID`. Names in any letter case; a blank value says nothing. One
/// rule for every mail source.
pub fn auto_generated<'a>(headers: impl IntoIterator<Item = (&'a str, &'a str)>) -> bool {
    headers.into_iter().any(|(name, value)| {
        // The value without its parameters and comments (`no (a person)`, `auto-replied; x=1`).
        let word = value.split([';', '(']).next().unwrap_or("").trim().to_ascii_lowercase();
        match name.trim().to_ascii_lowercase().as_str() {
            "auto-submitted" => !word.is_empty() && word != "no",
            "precedence" => matches!(word.as_str(), "bulk" | "list" | "junk"),
            "list-id" | "feedback-id" => !value.trim().is_empty(),
            _ => false,
        }
    })
}

impl InboundMail {
    /// Bulk mail by its headers (P22.1): no person wrote it to us.
    pub fn is_bulk(&self) -> bool {
        self.list_unsubscribe || self.auto_generated
    }

    /// The body the parser should read: the text part, or the HTML part
    /// reduced to text when there is no usable text part (defect E-06).
    /// At most [`MAX_READABLE_BODY`] bytes (P17.39).
    pub fn readable_body(&self) -> String {
        self.readable().0.to_string()
    }

    /// Whether [`Self::readable_body`] is only the start of the mail's text.
    pub fn body_was_cut(&self) -> bool {
        self.readable().1
    }

    /// The text body is cut each time (no copy); the HTML body is converted
    /// once per mail (P17.39).
    fn readable(&self) -> (&str, bool) {
        if !self.body_text.trim().is_empty() {
            return cut_body(&self.body_text);
        }
        let (text, cut) = self.readable_cache.0.get_or_init(|| {
            let t = self.body_html.as_deref().map(html_to_text).unwrap_or_default();
            let (s, c) = cut_body(&t);
            (s.to_string(), c)
        });
        (text.as_str(), *cut)
    }

    /// Read a raw RFC 822 message (an `.eml` file or a fixture).
    pub fn from_rfc822(id: &str, raw: &[u8]) -> Result<Self> {
        let parsed = parse_mail(raw).context("Failed parsing RFC822 MIME message")?;
        let headers = parsed.get_headers();
        let all_headers: Vec<(String, String)> = parsed.headers.iter().map(|h| (h.get_key(), h.get_value())).collect();

        let (from_address, from_name) = headers
            .get_first_value("From")
            .and_then(|v| first_address(&v))
            .unwrap_or_default();
        let to = headers
            .get_first_value("To")
            .map(|v| all_addresses(&v))
            .unwrap_or_default();
        let cc = headers
            .get_first_value("Cc")
            .map(|v| all_addresses(&v))
            .unwrap_or_default();
        let received_at = headers
            .get_first_value("Date")
            .and_then(|d| mailparse::dateparse(&d).ok())
            .and_then(|ts| Utc.timestamp_opt(ts, 0).single());

        let mut mail = InboundMail {
            id: id.to_string(),
            internet_message_id: headers
                .get_first_value("Message-ID")
                .unwrap_or_default()
                .trim()
                .to_string(),
            from_address,
            from_name,
            to,
            cc,
            subject: headers.get_first_value("Subject").unwrap_or_default().trim().to_string(),
            received_at,
            list_unsubscribe: headers.get_first_value("List-Unsubscribe").is_some_and(|v| !v.trim().is_empty()),
            auto_generated: auto_generated(all_headers.iter().map(|(n, v)| (n.as_str(), v.as_str()))),
            ..Default::default()
        };
        walk(&parsed, "", &mut mail);
        Ok(mail)
    }
}

fn first_address(value: &str) -> Option<(String, String)> {
    let list = mailparse::addrparse(value).ok()?;
    for addr in list.iter() {
        match addr {
            mailparse::MailAddr::Single(s) => {
                return Some((s.addr.trim().to_lowercase(), s.display_name.clone().unwrap_or_default()))
            }
            mailparse::MailAddr::Group(g) => {
                if let Some(s) = g.addrs.first() {
                    return Some((s.addr.trim().to_lowercase(), s.display_name.clone().unwrap_or_default()));
                }
            }
        }
    }
    None
}

fn all_addresses(value: &str) -> Vec<String> {
    let Ok(list) = mailparse::addrparse(value) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for addr in list.iter() {
        match addr {
            mailparse::MailAddr::Single(s) => out.push(s.addr.trim().to_lowercase()),
            mailparse::MailAddr::Group(g) => out.extend(g.addrs.iter().map(|s| s.addr.trim().to_lowercase())),
        }
    }
    out
}

/// Depth-first over the MIME tree: the first text/plain and text/html parts
/// that are not attachments become the body, everything with a filename or an
/// `attachment` disposition becomes an [`AttachmentMeta`].
///
/// The old reader looked only one level down, so the usual Outlook shape
/// (`multipart/mixed` → `multipart/alternative` → `text/plain`) produced an
/// empty body whenever the mail carried an attachment.
fn walk(part: &ParsedMail, path: &str, mail: &mut InboundMail) {
    if !part.subparts.is_empty() {
        for (i, sub) in part.subparts.iter().enumerate() {
            let child = if path.is_empty() {
                format!("{}", i + 1)
            } else {
                format!("{path}.{}", i + 1)
            };
            walk(sub, &child, mail);
        }
        return;
    }

    let mimetype = part.ctype.mimetype.to_ascii_lowercase();
    let disposition = part.get_content_disposition();
    let filename = disposition
        .params
        .get("filename")
        .or_else(|| part.ctype.params.get("name"))
        .cloned();
    let is_attachment = disposition.disposition == DispositionType::Attachment || filename.is_some();

    if is_attachment {
        let size = part.get_body_raw().map(|b| b.len() as u64).unwrap_or(0);
        mail.attachments.push(AttachmentMeta {
            id: if path.is_empty() { "1".into() } else { path.to_string() },
            name: filename.unwrap_or_else(|| "attachment".into()),
            content_type: mimetype,
            size,
        });
        return;
    }

    if mimetype == "text/plain" && mail.body_text.is_empty() {
        mail.body_text = decode_part(part);
    } else if mimetype == "text/html" && mail.body_html.is_none() {
        mail.body_html = Some(decode_part(part));
    }
}

fn decode_part(part: &ParsedMail) -> String {
    let bytes = part.get_body_raw().unwrap_or_default();
    decode_text_with_charset(&bytes, &part.ctype.charset)
}

/// Decode a body in its declared charset. Greek mail arrives as UTF-8,
/// ISO-8859-7 and Windows-1253; an undeclared or `us-ascii` label that turns
/// out to contain 8-bit bytes is almost always UTF-8 in practice.
pub fn decode_text_with_charset(bytes: &[u8], charset: &str) -> String {
    let label = charset.trim().to_ascii_lowercase();
    if label.is_empty() || label == "us-ascii" || label == "ascii" {
        return String::from_utf8_lossy(bytes).into_owned();
    }
    match encoding_rs::Encoding::for_label(label.as_bytes()) {
        Some(enc) => enc.decode(bytes).0.into_owned(),
        None => String::from_utf8_lossy(bytes).into_owned(),
    }
}

static RE_DROP_BLOCKS: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?is)<(script|style|head)\b.*?</(script|style|head)\s*>").unwrap());
static RE_COMMENTS: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?s)<!--.*?-->").unwrap());
static RE_ANCHOR: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?is)<a\b[^>]*?\bhref\s*=\s*(?:"([^"]*)"|'([^']*)')[^>]*>(.*?)</a\s*>"#).unwrap()
});
static RE_BREAKS: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)<br\s*/?>|<hr\b[^>]*>|</(p|div|li|tr|h[1-6]|table|blockquote|pre)\s*>|<(p|div|li|tr|h[1-6]|blockquote)\b[^>]*>").unwrap()
});
/// Table cells sit side by side: a space, or two cells' words run together.
static RE_CELLS: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)</t[dh]\s*>").unwrap());
/// Anchor text that is itself an address, often shortened by the client
/// (`youtube.com/watch?v=ab…`): the href replaces it, or the parser would see
/// a second, broken link.
static RE_DISPLAY_URL: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)^(https?://|www\.)?[a-z0-9-]+(\.[a-z0-9-]+)+(/\S*)?[…]?$").unwrap());
static RE_LIST_TAGS: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)<(/?)(ol|ul|li)\b([^>]*)>").unwrap());
static RE_OL_START: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"(?i)\bstart\s*=\s*["']?(\d{1,4})"#).unwrap());

/// Write the numbers of `<ol>` items into the text, as a mail client shows
/// them, honouring `start="5"`. Outlook sends a numbered story list as
/// `<ol>`; without the numbers every item fell into one section and lost
/// the index the journalist gave it (and the numbering restarts the plain
/// text part shows after an interruption, "1. 2. 3. 4. … 1. 2. 3.", are not
/// there in the HTML).
fn number_ordered_lists(html: &str) -> String {
    // (ordered, next number) per open list.
    let mut stack: Vec<(bool, u32)> = Vec::new();
    let mut out = String::with_capacity(html.len());
    let mut last = 0;
    for c in RE_LIST_TAGS.captures_iter(html) {
        let m = c.get(0).unwrap();
        out.push_str(&html[last..m.end()]);
        last = m.end();
        let closing = !c[1].is_empty();
        match (c[2].to_ascii_lowercase().as_str(), closing) {
            ("ol", false) => {
                let start = RE_OL_START.captures(&c[3]).and_then(|s| s[1].parse().ok()).unwrap_or(1);
                stack.push((true, start));
            }
            ("ul", false) => stack.push((false, 0)),
            ("ol" | "ul", true) => {
                stack.pop();
            }
            ("li", false) => {
                if let Some((true, n)) = stack.last_mut() {
                    out.push_str(&format!("{n}. "));
                    *n += 1;
                }
            }
            _ => {}
        }
    }
    out.push_str(&html[last..]);
    out
}

#[cfg(test)]
thread_local! {
    /// How many times [`html_to_text`] ran on this thread (P17.39 tests).
    pub(crate) static HTML_TO_TEXT_CALLS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

static RE_TAGS: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?s)<[^>]*>").unwrap());
static RE_ENTITY: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"&(#[0-9]{1,7}|#[xX][0-9a-fA-F]{1,6}|[a-zA-Z]{2,8});").unwrap());

/// Reduce an HTML body to text lines, keeping every link target.
///
/// Journalists paste links in Outlook, which turns them into anchors; when the
/// anchor text is not the URL itself (a headline, "εδώ"), the href is appended
/// so the parser still sees it.
pub fn html_to_text(html: &str) -> String {
    #[cfg(test)]
    HTML_TO_TEXT_CALLS.with(|c| c.set(c.get() + 1));
    let s = RE_COMMENTS.replace_all(html, "");
    let s = RE_DROP_BLOCKS.replace_all(&s, "");
    let s = RE_ANCHOR.replace_all(&s, |c: &regex::Captures| {
        let href = c.get(1).or_else(|| c.get(2)).map(|m| m.as_str()).unwrap_or("");
        let href = decode_entities(href);
        let inner = c.get(3).map(|m| m.as_str()).unwrap_or("");
        let inner_text = decode_entities(&RE_TAGS.replace_all(inner, ""));
        let is_web = href.starts_with("http://") || href.starts_with("https://");
        let inner_trimmed = inner_text.trim();
        if !is_web || inner_text.contains(href.as_str()) {
            inner_text
        } else if RE_DISPLAY_URL.is_match(inner_trimmed) {
            href
        } else {
            format!("{inner_trimmed} {href}")
        }
    });
    let s = number_ordered_lists(&s);
    let s = RE_CELLS.replace_all(&s, " ");
    let s = RE_BREAKS.replace_all(&s, "\n");
    let s = RE_TAGS.replace_all(&s, "");
    let s = decode_entities(&s);

    s.lines()
        .map(|l| l.split_whitespace().collect::<Vec<_>>().join(" "))
        .filter(|l| !l.is_empty())
        .collect::<Vec<_>>()
        .join("\n")
}

fn decode_entities(s: &str) -> String {
    RE_ENTITY
        .replace_all(s, |c: &regex::Captures| {
            let name = &c[1];
            let decoded = if let Some(hex) = name.strip_prefix("#x").or_else(|| name.strip_prefix("#X")) {
                u32::from_str_radix(hex, 16).ok().and_then(char::from_u32)
            } else if let Some(dec) = name.strip_prefix('#') {
                dec.parse::<u32>().ok().and_then(char::from_u32)
            } else {
                match name {
                    "amp" => Some('&'),
                    "lt" => Some('<'),
                    "gt" => Some('>'),
                    "quot" => Some('"'),
                    "apos" => Some('\''),
                    "nbsp" => Some(' '),
                    "laquo" => Some('«'),
                    "raquo" => Some('»'),
                    "ndash" => Some('–'),
                    "mdash" => Some('—'),
                    _ => None,
                }
            };
            match decoded {
                // A non-breaking space must not glue a URL to the next word.
                Some('\u{a0}') => " ".to_string(),
                Some(ch) => ch.to_string(),
                None => c[0].to_string(),
            }
        })
        .into_owned()
        .replace('\u{a0}', " ")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// P18.13: bulk mail is told by its `List-Unsubscribe` header; an empty one says nothing.
    #[test]
    fn list_unsubscribe_is_read() {
        let raw = |extra: &str| {
            format!("From: News <news@letter.example>\r\nTo: desk@news.example\r\nSubject: Weekly\r\n{extra}Content-Type: text/plain\r\n\r\nHello\r\n")
        };
        let with = InboundMail::from_rfc822("1", raw("List-Unsubscribe: <https://letter.example/u?x=1>\r\n").as_bytes()).unwrap();
        assert!(with.list_unsubscribe);
        let without = InboundMail::from_rfc822("2", raw("").as_bytes()).unwrap();
        assert!(!without.list_unsubscribe);
        let empty = InboundMail::from_rfc822("3", raw("List-Unsubscribe:  \r\n").as_bytes()).unwrap();
        assert!(!empty.list_unsubscribe);
    }

    /// P22.1: each header that says a machine sent the mail, and the values that say nothing.
    /// Negative control: dropping `word != "no"` fails the `Auto-Submitted: no` line.
    #[test]
    fn automatic_mail_is_told_by_its_headers() {
        let read = |extra: &str| {
            let raw = format!("From: News <news@letter.example>\r\nSubject: Weekly\r\n{extra}\r\nContent-Type: text/plain\r\n\r\nHello\r\n");
            InboundMail::from_rfc822("1", raw.as_bytes()).unwrap()
        };
        for yes in [
            "Auto-Submitted: auto-generated",
            "auto-submitted: auto-replied; owner=x",
            "Precedence: Bulk",
            "Precedence: list",
            "Precedence: junk",
            "List-Id: <weekly.letter.example>",
            "Feedback-ID: 1:2:campaign",
        ] {
            let m = read(yes);
            assert!(m.auto_generated && m.is_bulk(), "{yes}");
        }
        for no in ["Auto-Submitted: no", "Auto-Submitted: No (a person)", "Auto-Submitted: ", "Precedence: first-class", "List-Id: ", "X-Other: bulk"] {
            let m = read(no);
            assert!(!m.auto_generated && !m.is_bulk(), "{no}");
        }
        // `List-Unsubscribe` alone is bulk too, by its own field.
        let m = read("List-Unsubscribe: <https://letter.example/u>");
        assert!(!m.auto_generated && m.is_bulk());
    }

    /// Outlook on the web, 2026-10-05: a story list in two `<ol>`s around an
    /// unnumbered paragraph, the second continuing at 5.
    #[test]
    fn ordered_list_items_keep_their_numbers() {
        let html = r#"<ol start="1" data-x="{&quot;a&quot;:1}"><li><div><a href="https://a.example/x">https://a.example/x</a> + ΕΙΚΟΝΕΣ</div></li>
            <li><div>Τίτλος</div></li></ol><div><a href="https://b.example/y">https://b.example/y</a></div>
            <ol start="5"><li><div>https://c.example/z + ΠΛΑΝΑ</div></li><li>έκτο<ul><li>κουκκίδα</li></ul></li></ol>"#;
        let text = html_to_text(html);
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(
            lines,
            vec!["1.", "https://a.example/x + ΕΙΚΟΝΕΣ", "2.", "Τίτλος", "https://b.example/y", "5.", "https://c.example/z + ΠΛΑΝΑ", "6. έκτο", "κουκκίδα"],
            "{text}"
        );
    }

    #[test]
    fn a_shortened_display_address_is_replaced_by_its_href() {
        let html = r#"<p><a href="https://www.youtube.com/watch?v=abcdef123&amp;t=4">youtube.com/watch?v=abc…</a></p>
            <p><a href="https://youtu.be/q1">www.youtu.be/q1</a></p>
            <table><tr><td>ΚΕΛΙ</td><td>ΔΕΥΤΕΡΟ</td></tr></table>"#;
        let text = html_to_text(html);
        assert!(!text.contains("abc…"), "{text}");
        assert_eq!(text.lines().next(), Some("https://www.youtube.com/watch?v=abcdef123&t=4"), "{text}");
        assert!(text.contains("https://youtu.be/q1"), "{text}");
        assert!(!text.contains("www.youtu.be"), "{text}");
        assert!(text.contains("ΚΕΛΙ ΔΕΥΤΕΡΟ"), "{text}");
    }

    #[test]
    fn html_keeps_hrefs_behind_headline_anchors() {
        let html = r#"<html><head><style>p{color:red}</style></head><body>
            <p>1. &#928;&#945;&#961;&#941;λαση &amp; άλλα</p>
            <p><a href="https://www.youtube.com/watch?v=abc&amp;t=3">Δείτε το βίντεο</a></p>
            <div><a href="https://youtu.be/xyz">https://youtu.be/xyz</a></div>
            </body></html>"#;
        let text = html_to_text(html);
        assert!(text.contains("https://www.youtube.com/watch?v=abc&t=3"), "{text}");
        assert!(text.contains("Δείτε το βίντεο https://www.youtube.com"), "{text}");
        // An anchor whose text already is the URL is not doubled.
        assert_eq!(text.matches("https://youtu.be/xyz").count(), 1, "{text}");
        assert!(text.contains("1. Παρέλαση & άλλα"), "{text}");
        assert!(!text.contains("color:red"));
        assert!(!text.contains('<'));
    }

    fn html_to_text_calls() -> usize {
        HTML_TO_TEXT_CALLS.with(|c| c.get())
    }

    /// P17.39: the parser, the locker check, the group step, the assist and
    /// the stored record all read one conversion of an HTML-only mail.
    #[test]
    fn one_html_conversion_per_mail_through_parse_assist_and_record() {
        use crate::locker_notice::{notice_kind, NoticeKind};
        use omni_core::models::Journalist;
        use omni_core::taxonomy::Group;

        let mail = InboundMail {
            from_address: "noreply@wetransfer.com".into(),
            subject: "Nikos Example has sent you files".into(),
            internet_message_id: "<p1739@example.gr>".into(),
            body_html: Some(
                "<p>Nikos Example has sent you files</p>\
                 <p><a href=\"https://we.tl/t-abcdef1739\">Get your files</a></p>"
                    .into(),
            ),
            ..Default::default()
        };
        let roster = vec![Journalist {
            id: 0,
            surname: "MCR".into(),
            full_name: "Master Control Room".into(),
            emails: vec!["desk@example.gr".into()],
            default_priority: 0,
            aliases: vec![],
            groups: vec![],
            created_at: None,
        }];
        let groups = vec![Group {
            code: "NEWS".into(),
            name: "Δελτίο".into(),
            kind: "news".into(),
            keywords: vec!["DELTIO".into()],
            description: String::new(),
        }];

        HTML_TO_TEXT_CALLS.with(|c| c.set(0));
        let mut parsed = crate::parser::parse(&mail, &roster, &crate::parser::ParserConfig::default());
        crate::groups::resolve_group(&mail, &mut parsed, &roster, &groups);
        let _assist_input = mail.readable_body();
        crate::groups::resolve_group(&mail, &mut parsed, &roster, &groups);
        let _record = crate::mail_view::stored_text(&mail.readable_body());
        assert_eq!(html_to_text_calls(), 1);
        assert!(matches!(notice_kind(&mail, &[]), NoticeKind::Delivery { .. }));
        assert_eq!(html_to_text_calls(), 1);
    }

    #[test]
    fn a_clone_does_not_carry_a_stale_conversion() {
        let mail = InboundMail { body_html: Some("<p>https://youtu.be/first00001</p>".into()), ..Default::default() };
        assert!(mail.readable_body().contains("first00001"));
        let mut copy = mail.clone();
        copy.body_html = Some("<p>https://youtu.be/second0002</p>".into());
        assert!(copy.readable_body().contains("second0002"), "{}", copy.readable_body());
        assert!(mail.readable_body().contains("first00001"));
    }

    #[test]
    fn the_limit_is_exact_and_never_splits_a_character() {
        let at = |s: String| InboundMail { body_text: s, ..Default::default() };

        let exact = at("a".repeat(MAX_READABLE_BODY));
        assert!(!exact.body_was_cut());
        assert_eq!(exact.readable_body().len(), MAX_READABLE_BODY);

        let over = at("a".repeat(MAX_READABLE_BODY + 1));
        assert!(over.body_was_cut());
        assert_eq!(over.readable_body().len(), MAX_READABLE_BODY);

        // Two-byte Greek letters, no line end or space, with the limit
        // inside a letter: cut on the letter before it.
        let greek = at(format!("x{}", "α".repeat(MAX_READABLE_BODY / 2 + 10)));
        assert!(!greek.body_text.is_char_boundary(MAX_READABLE_BODY));
        assert!(greek.body_was_cut());
        let read = greek.readable_body();
        assert_eq!(read.len(), MAX_READABLE_BODY - 1);
        assert!(read.ends_with('α'));
    }

    fn parse_text(body: String) -> (InboundMail, crate::parser::ParsedEmail) {
        let mail = InboundMail {
            from_address: "desk@example.gr".into(),
            subject: "ΘΕΜΑΤΑ".into(),
            internet_message_id: "<cut1739@example.gr>".into(),
            body_text: body,
            ..Default::default()
        };
        let roster = vec![omni_core::models::Journalist {
            id: 1,
            surname: "Exampleou".into(),
            full_name: "Maria Exampleou".into(),
            emails: vec!["desk@example.gr".into()],
            default_priority: 0,
            aliases: vec![],
            groups: vec![],
            created_at: None,
        }];
        let parsed = crate::parser::parse(&mail, &roster, &crate::parser::ParserConfig::default());
        (mail, parsed)
    }

    /// P17.39 fix: a line end far before the limit does not throw the rest
    /// of the megabyte away.
    #[test]
    fn a_long_line_after_a_short_one_keeps_most_of_the_megabyte() {
        const LINK: &str = "https://www.youtube.com/watch?v=longline001";
        let mut line = String::new();
        while line.len() < 300 * 1024 {
            line.push_str("lorem ipsum ");
        }
        line.push_str(LINK);
        while line.len() < 1536 * 1024 {
            line.push_str(" lorem ipsum");
        }
        let (mail, parsed) = parse_text(format!("Hi\n{line}\n"));
        let urls: Vec<&str> = parsed.jobs().map(|j| j.url.as_str()).collect();
        assert!(urls.contains(&LINK), "{urls:?}");
        assert!(mail.readable_body().len() > MAX_READABLE_BODY - CUT_WINDOW, "{}", mail.readable_body().len());
        assert!(parsed.has_warning(crate::parser::warnings::BODY_TRUNCATED));
    }

    /// P17.39 fix: a link hard-wrapped over the cut is dropped whole; its
    /// first half is never a job.
    #[test]
    fn a_link_wrapped_across_the_cut_is_not_queued_half() {
        const FIRST: &str = "https://www.example-news.gr/video/2026/12/05/";
        const SECOND: &str = "limani-story-1739.html";
        let full = format!("{FIRST}{SECOND}");
        let filler = "Συνεχίζεται το ρεπορτάζ για το λιμάνι με λεπτομέρειες.\n";
        // The first half ends 6 bytes before the limit; the second crosses it.
        let target = MAX_READABLE_BODY - 6 - FIRST.len();
        let mut body = String::new();
        while body.len() + filler.len() < target - 1 {
            body.push_str(filler);
        }
        body.push_str(&"z".repeat(target - 1 - body.len()));
        body.push('\n');
        assert_eq!(body.len(), target);
        body.push_str(&format!("{FIRST}\n{SECOND}\n"));
        assert!(body.len() > MAX_READABLE_BODY && body.len() - SECOND.len() - 1 < MAX_READABLE_BODY);
        while body.len() < MAX_READABLE_BODY + 4096 {
            body.push_str(filler);
        }
        let (mail, parsed) = parse_text(body);
        let urls: Vec<&str> = parsed.jobs().map(|j| j.url.as_str()).collect();
        assert!(!urls.iter().any(|u| full.starts_with(u.trim_end_matches('/'))), "{urls:?}");
        assert!(!mail.readable_body().contains(FIRST));
        assert!(parsed.has_warning(crate::parser::warnings::BODY_TRUNCATED));
    }

    /// The control for the test above: the same wrapped link inside the
    /// limit is joined and queued whole.
    #[test]
    fn the_same_wrapped_link_inside_the_limit_is_queued_whole() {
        let (_, parsed) =
            parse_text("Δείτε:\nhttps://www.example-news.gr/video/2026/12/05/\nlimani-story-1739.html\n".into());
        let urls: Vec<&str> = parsed.jobs().map(|j| j.url.as_str()).collect();
        assert_eq!(urls, ["https://www.example-news.gr/video/2026/12/05/limani-story-1739.html"]);
    }

    #[test]
    fn nested_multipart_body_is_found() {
        let raw = concat!(
            "From: Test <t@example.gr>\r\n",
            "Subject: x\r\n",
            "Message-ID: <a@b>\r\n",
            "MIME-Version: 1.0\r\n",
            "Content-Type: multipart/mixed; boundary=\"OUT\"\r\n\r\n",
            "--OUT\r\n",
            "Content-Type: multipart/alternative; boundary=\"IN\"\r\n\r\n",
            "--IN\r\n",
            "Content-Type: text/plain; charset=utf-8\r\n\r\n",
            "https://youtu.be/abc\r\n",
            "--IN--\r\n",
            "--OUT\r\n",
            "Content-Type: video/mp4; name=\"clip.mp4\"\r\n",
            "Content-Disposition: attachment; filename=\"clip.mp4\"\r\n",
            "Content-Transfer-Encoding: base64\r\n\r\n",
            "AAAA\r\n",
            "--OUT--\r\n",
        );
        let mail = InboundMail::from_rfc822("1", raw.as_bytes()).unwrap();
        assert!(mail.body_text.contains("https://youtu.be/abc"));
        assert_eq!(mail.attachments.len(), 1);
        assert_eq!(mail.attachments[0].name, "clip.mp4");
        assert_eq!(mail.attachments[0].id, "2");
        assert_eq!(mail.from_address, "t@example.gr");
    }
}
