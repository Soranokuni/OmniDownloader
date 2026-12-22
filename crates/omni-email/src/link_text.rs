//! The two bits of HTML a link lookup reads (P23.2): `<meta>` contents and
//! character entities. No HTML crate: only the head of a page is looked at,
//! and what it says is tidied and capped by [`crate::link_titles`].

use std::sync::LazyLock;

use regex::Regex;

/// Limits of what one page can make us read: a page is anybody's, and this
/// runs on the daemon's own threads. No real head comes near them.
const MAX_META_TAGS: usize = 500;
const MAX_META_BYTES: usize = 16 * 1024;
const MAX_META_FOUND: usize = 8;
/// The longest value or title looked at, in bytes.
pub(crate) const MAX_VALUE_BYTES: usize = 4096;

/// `s` within `max` bytes, cut between characters.
pub(crate) fn cut_bytes(s: &str, max: usize) -> &str {
    let mut end = s.len().min(max);
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

/// The first `<meta>` tags of a page; a `>` or the other quote inside a quoted
/// value is part of the tag. Not a regex: `find_iter` takes quadratic time on
/// tags made never to end.
fn meta_tags(html: &str) -> Vec<&str> {
    let bytes = html.as_bytes();
    let (mut tags, mut at, mut tried) = (Vec::new(), 0, 0);
    while let Some(i) = html[at..].find('<').map(|i| at + i) {
        at = i + 1;
        let is_meta = bytes.get(i + 1..i + 5).is_some_and(|n| n.eq_ignore_ascii_case(b"meta"))
            && bytes.get(i + 5).is_some_and(|b| !b.is_ascii_alphanumeric() && *b != b'_');
        if !is_meta {
            continue;
        }
        if tried == MAX_META_TAGS {
            break;
        }
        tried += 1;
        let mut quote = None;
        let end = bytes[i..].iter().take(MAX_META_BYTES).position(|b| match quote {
            Some(q) => {
                if *b == q {
                    quote = None;
                }
                false
            }
            None if matches!(b, b'"' | b'\'') => {
                quote = Some(*b);
                false
            }
            None => *b == b'>',
        });
        if let Some(e) = end {
            tags.push(&html[i..=i + e]);
            at = i + e + 1;
        }
    }
    tags
}

static RE_ATTR: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"(?is)([a-z][a-z:_-]*)\s*=\s*(?:"([^"]*)"|'([^']*)'|([^\s"'>]+))"#).unwrap());

/// The non-empty contents of a page's `<meta>` tags called `names`, whatever
/// the order of their attributes: those of the first name first, a few at most.
pub fn meta_contents(html: &str, names: &[&str]) -> Vec<String> {
    let mut found: Vec<(usize, String)> = Vec::new();
    for tag in meta_tags(html) {
        let (mut rank, mut content) = (None, None);
        for a in RE_ATTR.captures_iter(tag) {
            let value = a.get(2).or(a.get(3)).or(a.get(4)).map(|m| m.as_str()).unwrap_or_default();
            match a[1].to_ascii_lowercase().as_str() {
                "property" | "name" => rank = rank.or(names.iter().position(|n| value.trim().eq_ignore_ascii_case(n))),
                "content" => content = content.or(Some(value)),
                _ => {}
            }
        }
        if let (Some(r), Some(c)) = (rank, content.filter(|c| !c.trim().is_empty())) {
            found.push((r, cut_bytes(c, MAX_VALUE_BYTES).to_string()));
        }
    }
    found.sort_by_key(|(r, _)| *r);
    found.into_iter().map(|(_, c)| c).take(MAX_META_FOUND).collect()
}

/// `s` with its character entities as characters. Twice: some sites encode an
/// already encoded text (`&amp;#39;`).
pub fn decode_entities(s: &str) -> String {
    let once = decode_once(s);
    if once.contains('&') {
        decode_once(&once)
    } else {
        once
    }
}

fn decode_once(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(i) = rest.find('&') {
        out.push_str(&rest[..i]);
        rest = &rest[i..];
        // The longest name known here is 8 letters, the longest number 7 digits.
        let end = rest.bytes().take(12).position(|b| b == b';');
        match end.and_then(|e| entity(&rest[1..e]).map(|c| (e, c))) {
            Some((e, c)) => {
                out.push(c);
                rest = &rest[e + 1..];
            }
            None => {
                out.push('&');
                rest = &rest[1..];
            }
        }
    }
    out.push_str(rest);
    out
}

/// The character of `name` (`amp`, `#8217`, `#x3B1`); `None` when unknown.
fn entity(name: &str) -> Option<char> {
    if let Some(n) = name.strip_prefix('#') {
        let code = match n.strip_prefix(['x', 'X']) {
            Some(hex) => u32::from_str_radix(hex, 16).ok()?,
            None => n.parse().ok()?,
        };
        return numbered(code);
    }
    if let Some((_, c)) = NAMED.iter().find(|(n, _)| *n == name) {
        return Some(*c);
    }
    // Greek letters: `&alpha;` small, `&Alpha;` capital, `&sigmaf;`.
    let small = GREEK.iter().find(|(n, _)| n.eq_ignore_ascii_case(name)).map(|(_, c)| *c)?;
    if name.starts_with(|c: char| c.is_ascii_uppercase()) {
        small.to_uppercase().next()
    } else {
        Some(small)
    }
}

/// A numeric reference. 128–159 are what old editors meant by them
/// (Windows-1252), as every browser reads them; a control character is a space.
fn numbered(code: u32) -> Option<char> {
    let c = match code {
        128 => '€',
        133 => '…',
        145 => '‘',
        146 => '’',
        147 => '“',
        148 => '”',
        149 => '•',
        150 => '–',
        151 => '—',
        _ => char::from_u32(code)?,
    };
    Some(if c.is_control() { ' ' } else { c })
}

const NAMED: &[(&str, char)] = &[
    ("amp", '&'), ("quot", '"'), ("apos", '\''), ("lt", '<'), ("gt", '>'), ("nbsp", ' '), ("ensp", ' '), ("emsp", ' '),
    ("thinsp", ' '), ("laquo", '«'), ("raquo", '»'), ("ldquo", '“'), ("rdquo", '”'), ("bdquo", '„'), ("lsquo", '‘'),
    ("rsquo", '’'), ("sbquo", '‚'), ("ndash", '–'), ("mdash", '—'), ("hellip", '…'), ("bull", '•'), ("middot", '·'),
    ("euro", '€'), ("pound", '£'), ("deg", '°'), ("copy", '©'), ("reg", '®'), ("trade", '™'), ("sect", '§'),
    ("times", '×'), ("frac12", '½'), ("aacute", 'á'), ("agrave", 'à'), ("acirc", 'â'), ("auml", 'ä'), ("aring", 'å'),
    ("ccedil", 'ç'), ("eacute", 'é'), ("egrave", 'è'), ("ecirc", 'ê'), ("euml", 'ë'), ("iacute", 'í'), ("icirc", 'î'),
    ("iuml", 'ï'), ("ntilde", 'ñ'), ("oacute", 'ó'), ("ocirc", 'ô'), ("ouml", 'ö'), ("oslash", 'ø'), ("uacute", 'ú'),
    ("ugrave", 'ù'), ("ucirc", 'û'), ("uuml", 'ü'), ("szlig", 'ß'),
];

const GREEK: &[(&str, char)] = &[
    ("alpha", 'α'), ("beta", 'β'), ("gamma", 'γ'), ("delta", 'δ'), ("epsilon", 'ε'), ("zeta", 'ζ'), ("eta", 'η'),
    ("theta", 'θ'), ("iota", 'ι'), ("kappa", 'κ'), ("lambda", 'λ'), ("mu", 'μ'), ("nu", 'ν'), ("xi", 'ξ'),
    ("omicron", 'ο'), ("pi", 'π'), ("rho", 'ρ'), ("sigma", 'σ'), ("sigmaf", 'ς'), ("tau", 'τ'), ("upsilon", 'υ'),
    ("phi", 'φ'), ("chi", 'χ'), ("psi", 'ψ'), ("omega", 'ω'),
];

/// Short links and picture links as sites write them, without a scheme.
const SHORT_LINK: &str = r"pic\.(?:twitter|x)\.com/\S+|\b(?:t\.co|bit\.ly|youtu\.be|goo\.gl)/\S+";
/// A link in a text.
pub(crate) static RE_LINK: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(&format!(r"(?i)(?:https?://|www\.)\S+|{SHORT_LINK}")).unwrap());
/// A link in a title, where a `www.` address is the site's own name.
pub(crate) static RE_TITLE_LINK: LazyLock<Regex> = LazyLock::new(|| Regex::new(&format!(r"(?i)https?://\S+|{SHORT_LINK}")).unwrap());

/// The string value of `key` in a page's script, unescaped; `None` when it is
/// not there or the page was cut inside it.
pub(crate) fn script_string(html: &str, key: &str) -> Option<String> {
    let start = html.find(&format!("\"{key}\":\""))? + key.len() + 3;
    let mut escaped = false;
    let end = html[start + 1..].bytes().position(|b| {
        let ends = b == b'"' && !escaped;
        escaped = b == b'\\' && !escaped;
        ends
    })?;
    serde_json::from_str(&html[start..=start + 1 + end]).ok()
}

/// Names before the links of a channel's own list («Instagram: https://…»).
const LIST_LABELS: &[&str] = &[
    "website", "web", "site", "instagram", "facebook", "tiktok", "twitter", "youtube", "telegram", "viber", "whatsapp", "threads",
    "linkedin", "x", "χ", "ιστοσελίδα", "ιστότοπος", "streaming",
];
/// Words such a list has around its names.
const LIST_FILLERS: &[&str] = &[
    "our", "the", "on", "official", "page", "channel", "us", "at", "and", "follow", "live", "σελίδα", "κανάλι", "μας", "στο", "και", "επίσημη",
    "επίσημο", "επίσημος",
];
/// The first word of a call to follow the channel.
const FOLLOW_CALLS: &[&str] = &[
    "subscribe", "follow", "join", "like", "εγγραφείτε", "εγγραφή", "ακολουθήστε", "ακολουθείστε", "ακολούθησε", "βρείτε", "κάντε", "κάνε",
];
/// What such a call speaks of besides «us».
const FOLLOW_TARGETS: &[&str] = &["channel", "page", "subscribe", "follow", "like", "κανάλι", "εγγραφή"];
/// A sentence longer than this says more than «follow us».
const MAX_CALL_WORDS: usize = 12;

/// The words of a description that are about its video, on one line: no
/// links, no «Subscribe …» and no list of the channel's other addresses.
/// `None` when nothing else is there.
pub(crate) fn own_words(raw: &str) -> Option<String> {
    // «…/aWebsite: https://…»: a list whose line breaks a page has dropped.
    static RE_GLUED: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?i)(?:website|instagram|facebook|tiktok|twitter|youtube|telegram)\s*:(?:\s|$)").unwrap());
    let decoded = decode_entities(raw);
    let apart = RE_GLUED.replace_all(&decoded, " $0");
    let mut kept: Vec<&str> = Vec::new();
    for l in apart.lines() {
        let mut at = 0;
        for link in RE_LINK.find_iter(l) {
            keep_sentences(without_tail_label(&l[at..link.start()]), true, &mut kept);
            at = link.end();
        }
        keep_sentences(without_tail_label(&l[at..]), false, &mut kept);
    }
    let words = kept.join(" ").split_whitespace().collect::<Vec<_>>().join(" ");
    Some(words).filter(|w| !w.is_empty())
}

/// `s` without the label at its end that lost its link («… X:»).
fn without_tail_label(s: &str) -> &str {
    static RE_TAIL: LazyLock<Regex> = LazyLock::new(|| {
        let names = LIST_LABELS.join("|");
        Regex::new(&format!(r"(?i)(?:^|\s)(?:(?:x|χ)\s*/\s*twitter|(?:επίσημη|επίσημος|official|live)\s+(?:{names})|{names})\s*:\s*$")).unwrap()
    });
    RE_TAIL.find(s).map_or(s, |m| &s[..m.start()])
}

/// Adds the sentences of `s` that are no call; `linked`: a link followed `s`.
fn keep_sentences<'a>(s: &'a str, linked: bool, kept: &mut Vec<&'a str>) {
    static RE_END: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[.!?;|]\s+").unwrap());
    let mut from = 0;
    for end in RE_END.find_iter(s).map(|m| m.end()).chain([s.len()]) {
        let one = &s[from..end];
        if one.chars().any(char::is_alphanumeric) && !is_channel_call(one, linked && end == s.len()) {
            kept.push(one);
        }
        from = end;
    }
}

/// Whether `s` only asks to follow the channel or names one of its addresses.
fn is_channel_call(s: &str, linked: bool) -> bool {
    static RE_HANDLE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^\W*([\p{L}]+)\s*:\s*@?[A-Za-z0-9_./-]+\W*$").unwrap());
    let is_label = |w: &str| LIST_LABELS.contains(&w);
    if RE_HANDLE.captures(s).is_some_and(|c| is_label(&c[1].to_lowercase())) {
        return true;
    }
    let lower = s.to_lowercase();
    let words: Vec<&str> = lower.split(|c: char| !c.is_alphanumeric()).filter(|w| !w.is_empty()).collect();
    if words.iter().any(|w| is_label(w)) && words.iter().all(|w| is_label(w) || LIST_FILLERS.contains(w)) {
        return true;
    }
    // «Μάθε πρώτος όλα τα νέα στο …»: it ends where the link was, or with a site's name.
    if matches!(words[..], ["μάθε" | "μάθετε" | "δες" | "δείτε", "πρώτος" | "πρώτη" | "πρώτοι", ..]) {
        return words.len() <= MAX_CALL_WORDS && words.last().is_some_and(|w| matches!(*w, "στο" | "στη" | "στην" | "στον" | "στα") || is_label(w));
    }
    let Some(first) = words.first().filter(|w| FOLLOW_CALLS.contains(w)) else { return false };
    let of_the_channel = || words[1..].iter().take(1).any(|w| matches!(*w, "us" | "me" | "μας" | "με")) || words[1..].iter().any(|w| FOLLOW_TARGETS.contains(w) || is_label(w));
    words.len() <= MAX_CALL_WORDS && (*first == "subscribe" || of_the_channel() || (linked && words.len() <= 5))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn entities_are_decoded_for_real() {
        for (raw, want) in [
            ("Τραμπ: &laquo;Τέλος&raquo; &ndash; &#8217;26", "Τραμπ: «Τέλος» – ’26"),
            ("&#x3B1;&#X3b2;&alpha;&Omega;&sigmaf;", "αβαΩς"),
            ("AT&amp;T &amp;#39;x&amp;#39;", "AT&T 'x'"),
            ("a&nbsp;b &euro;5 &#146;", "a b €5 ’"),
            ("&#0;&#7;|", "  |"),
            // Not entities: left as written.
            ("Μαρία & Νίκος; R&D; &unknown; &#xZZ; &#99999999; &", "Μαρία & Νίκος; R&D; &unknown; &#xZZ; &#99999999; &"),
            ("&αλφάβητο;", "&αλφάβητο;"),
        ] {
            assert_eq!(decode_entities(raw), want, "{raw}");
        }
    }

    /// Either attribute order, both kinds of quote, and the other quote (or a
    /// `>`) inside a value is part of it.
    #[test]
    fn a_meta_tag_is_read_whatever_its_order_and_quotes() {
        for tag in [
            r#"<meta property="og:description" content="Ο κ. O'Neil > όλοι">"#,
            r#"<META content="Ο κ. O'Neil > όλοι" data-x='1' property='og:description' />"#,
            "<meta\n name=og:description\n content=\"Ο κ. O'Neil > όλοι\">",
        ] {
            assert_eq!(meta_contents(tag, &["og:description"]), ["Ο κ. O'Neil > όλοι"], "{tag}");
        }
        assert_eq!(meta_contents(r#"<meta name='description' content='Είπε "ναι"'>"#, &["description"]), [r#"Είπε "ναι""#]);
        // The names' order counts, not the page's; an empty one is not there.
        let page = r#"<meta name="description" content="β"><meta property="og:description" content=" "><meta property="og:description" content="α">"#;
        assert_eq!(meta_contents(page, &["og:description", "description"]), ["α", "β"]);
        assert!(meta_contents(r#"<meta property="og:descriptions" content="x">"#, &["og:description"]).is_empty());
    }

    /// Review 2: a page made to keep the reader busy (tags in tags that never
    /// close, a flood of tags, endless values) is read in bounded time, and
    /// the tags before the flood still count.
    #[test]
    fn a_hostile_page_is_read_in_bounded_time() {
        let started = std::time::Instant::now();
        let head = r#"<meta property="og:title" content="Χαλάζι">"#;
        let name = format!(r#"<meta property="og:site_name" content="{}">"#, "α | ".repeat(40_000));
        for flood in [r#"<meta "<meta>""#.repeat(37_000), "<meta ".repeat(85_000), format!("{name}{}", r#"<meta property="og:title" content="404 | Error">"#.repeat(7000))] {
            let page = format!("{head}{flood}");
            assert_eq!(meta_contents(&page, &["og:title"]).first().map(String::as_str), Some("Χαλάζι"));
            let _ = crate::link_titles::info_from_html(&page, "https://site.example/a");
            let _ = crate::link_titles::info_from_html(&flood, "https://site.example/a");
        }
        let title = format!("<title>{}Τέλος</title>", "Example | ".repeat(50_000));
        let _ = crate::link_titles::info_from_html(&title, "https://www.example.gr/a");
        assert!(started.elapsed() < std::time::Duration::from_secs(10), "{:?}", started.elapsed());
    }

    /// Fix round 1: a channel's calls and address lists go, the video's own words stay.
    #[test]
    fn only_the_words_about_the_video_are_kept() {
        for (raw, want) in [
            ("Subscribe to our channel for more videos!\nΧαλάζι 4.8 εκ. στη Μεσαρά", Some("Χαλάζι 4.8 εκ. στη Μεσαρά")),
            ("Χαλάζι στη Μεσαρά. Ακολουθήστε μας στο Facebook: https://example.org/f", Some("Χαλάζι στη Μεσαρά.")),
            ("👉 Κάντε εγγραφή στο κανάλι: https://example.org/s\nWebsite: www.example.org\nTikTok: @example.tv", None),
            ("https://example.org/x", None),
            ("Κάντε τη βόλτα στο φαράγγι", Some("Κάντε τη βόλτα στο φαράγγι")),
            ("Follow the rescue of two hikers in the gorge https://example.org/x", Some("Follow the rescue of two hikers in the gorge")),
            ("Instagram: τι αλλάζει για τους ανηλίκους", Some("Instagram: τι αλλάζει για τους ανηλίκους")),
        ] {
            assert_eq!(own_words(raw).as_deref(), want, "{raw}");
        }
        assert_eq!(script_string(r#"{"d":"α \"β\" \\","e":1}"#, "d").as_deref(), Some("α \"β\" \\"));
        assert_eq!((script_string(r#"{"d":"α \"#, "d"), script_string("{}", "d")), (None, None));
    }

    /// Fix round 2: a label whose link was cut goes, one with words after it stays.
    #[test]
    fn a_label_with_nothing_after_it_is_dropped() {
        for (raw, want) in [
            ("Χαλάζι στη Μεσαρά\nX: https://example.org/x\nΧ / Twitter: https://example.org/t\nΕπίσημη Ιστοσελίδα: https://example.org\nLive Streaming: https://example.org/l\nWebsite:", Some("Χαλάζι στη Μεσαρά")),
            ("Χαλάζι στη Μεσαρά youtu.be/AbCd goo.gl/x Live Streaming:", Some("Χαλάζι στη Μεσαρά")),
            ("Μάθε πρώτος όλα τα νέα στο https://example.org/n\nΧαλάζι στη Μεσαρά", Some("Χαλάζι στη Μεσαρά")),
            ("Μάθε πρώτος τι έγινε στο λιμάνι", Some("Μάθε πρώτος τι έγινε στο λιμάνι")),
            ("Live Streaming: Η συνέντευξη του δημάρχου", Some("Live Streaming: Η συνέντευξη του δημάρχου")),
            ("Φωτιά στο λιμάνι: https://example.org/f", Some("Φωτιά στο λιμάνι:")),
        ] {
            assert_eq!(own_words(raw).as_deref(), want, "{raw}");
        }
    }
}
