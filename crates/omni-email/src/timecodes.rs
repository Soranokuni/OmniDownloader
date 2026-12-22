//! Which part of a video a mail asks for (P23.3): times like «12:30-15:45» in
//! the mail's text and a start time in the link itself, offered to the desk as
//! suggestions. Pure. A clock time or a date is never one («ΔΕΛΤΙΟ 20:00»,
//! 12/12); a time that could be either gives nothing.

use std::sync::OnceLock;

use regex::Regex;

/// At most this many are offered for one video.
pub const MAX_HINTS: usize = 6;

/// A part of the video somebody named. `out_ms` is `None` when only the start is known.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct Hint {
    pub in_ms: i64,
    pub out_ms: Option<i64>,
    /// The words it was read from.
    pub text: String,
}

/// Words that make the times on their line clock times.
const CLOCK_WORDS: &[&str] = &[
    "ωρα", "ωρασ", "ωρεσ", "δελτιο", "δελτιου", "δελτια", "σημερα", "αυριο", "χθεσ", "χτεσ", "εκπομπη", "εκπομπησ", "στισ", "τισ", "πμ", "μμ", "am",
    "pm", "today", "tomorrow", "yesterday", "bulletin", "hours", "δευτερα", "τριτη", "τεταρτη", "πεμπτη", "παρασκευη", "σαββατο", "κυριακη",
];
/// Words that make round times («10:00-12:00») places in a video.
const MINUTE_WORDS: &[&str] = &["λεπτο", "λεπτου", "λεπτα", "λεπτων", "min", "mins", "minute", "minutes", "timecode", "tc"];

struct Patterns {
    range: Regex,
    with: Regex,
    minute: Regex,
    open: Regex,
    link: Regex,
}

fn patterns() -> &'static Patterns {
    static P: OnceLock<Patterns> = OnceLock::new();
    P.get_or_init(|| {
        let t = r"\d{1,3}:\d{2}(?::\d{2})?";
        let re = |s: String| Regex::new(&s).expect("a fixed pattern");
        Patterns {
            range: re(format!(r"(?:\b(?:απο|from)\s+(?:το\s+)?)?({t})\s*(?:[-–—]|\b(?:εωσ|μεχρι|ωσ|to|until)\b)\s*(?:το\s+)?({t})")),
            with: re(r"(\d{1,3}[.:]\d{2})\s*(?:[-–—]|\b(?:με|εωσ|μεχρι|ωσ)\b)\s*(\d{1,3}[.:]\d{2})".into()),
            minute: re(r"\b(?:στο|απο\s+το)\s+(\d{1,3})\s*ο?\s+λεπτο\b".into()),
            open: re(format!(r"\bαπο\s+το\s+({t})")),
            link: re(r"(?:https?://|www\.)\S+".into()),
        }
    })
}

/// Lower case without accents, every character in its place.
fn fold(c: char) -> char {
    match c.to_lowercase().next().unwrap_or(c) {
        'ά' => 'α',
        'έ' => 'ε',
        'ή' => 'η',
        'ί' | 'ϊ' | 'ΐ' => 'ι',
        'ό' => 'ο',
        'ύ' | 'ϋ' | 'ΰ' => 'υ',
        'ώ' => 'ω',
        'ς' => 'σ',
        'º' | '°' => 'ο',
        '\u{a0}' => ' ',
        l => l,
    }
}

/// `mm:ss` or `h:mm:ss` (a dot counts as a colon) in milliseconds.
fn millis(t: &str) -> Option<i64> {
    let parts: Vec<i64> = t.split([':', '.']).map(|p| p.parse().ok()).collect::<Option<_>>()?;
    let secs = match parts[..] {
        [m, s] if s < 60 => m * 60 + s,
        [h, m, s] if m < 60 && s < 60 => h * 3600 + m * 60 + s,
        _ => return None,
    };
    Some(secs * 1000)
}

/// Whether nothing at the match's ends makes it part of a longer number.
fn stands_alone(line: &str, start: usize, end: usize) -> bool {
    let before = line[..start].chars().next_back();
    let mut after = line[end..].chars();
    let (a, b) = (after.next(), after.next());
    let digit = |c: Option<char>| c.is_some_and(|c| c.is_ascii_digit());
    let joined = matches!(a, Some(':' | '.' | '/' | ',')) && digit(b);
    !(digit(before) || matches!(before, Some(':' | '.' | '/' | ',')) || digit(a) || joined)
}

/// Whether both times could as well be on a clock: `hh:00` or `hh:30`.
fn could_be_clock(a: &str, b: &str) -> bool {
    let round = |t: &str| {
        let mut p = t.split(':');
        let (h, m, rest) = (p.next(), p.next(), p.next());
        rest.is_none() && matches!(m, Some("00" | "30")) && h.and_then(|h| h.parse::<u32>().ok()).is_some_and(|h| h <= 24)
    };
    round(a) && round(b)
}

fn read_line(original: &str, out: &mut Vec<Hint>) {
    let p = patterns();
    let folded: String = original.chars().map(fold).collect();
    // A link's own digits are no times.
    let line = p.link.replace_all(&folded, |c: &regex::Captures| " ".repeat(c[0].chars().count())).into_owned();
    let words: Vec<&str> = line.split(|c: char| !c.is_alphanumeric()).collect();
    let has = |list: &[&str]| words.iter().any(|w| list.contains(w));
    if has(CLOCK_WORDS) || line.contains("π.μ") || line.contains("μ.μ") {
        return;
    }
    let minutes = has(MINUTE_WORDS);
    let mut taken: Vec<std::ops::Range<usize>> = Vec::new();
    let mut found: Vec<(usize, Hint)> = Vec::new();
    let mut add = |m: regex::Match, from: usize, to: usize, times: Option<(i64, Option<i64>)>| {
        if taken.iter().any(|t| t.start < m.end() && m.start() < t.end) {
            return;
        }
        // A range that is no hint is not read again as an open start.
        taken.push(m.range());
        let Some((in_ms, out_ms)) = times else { return };
        if !stands_alone(&line, from, to) || out_ms.is_some_and(|o| o <= in_ms) {
            return;
        }
        let (skip, take) = (line[..m.start()].chars().count(), m.as_str().chars().count());
        let text = original.chars().skip(skip).take(take).collect::<String>().trim().to_string();
        found.push((m.start(), Hint { in_ms, out_ms, text }));
    };
    let pair = |a: &str, b: &str| Some((millis(a)?, Some(millis(b)?)));
    for c in p.range.captures_iter(&line) {
        let (m, a, b) = (c.get(0).unwrap(), c.get(1).unwrap(), c.get(2).unwrap());
        let sure = minutes || !could_be_clock(a.as_str(), b.as_str());
        add(m, a.start(), b.end(), pair(a.as_str(), b.as_str()).filter(|_| sure));
    }
    // «12.30 με 15.45» is also a price or a score: only right beside «λεπτό».
    for c in p.with.captures_iter(&line) {
        let (m, a, b) = (c.get(0).unwrap(), c.get(1).unwrap(), c.get(2).unwrap());
        let word = |w: Option<&str>| w.is_some_and(|w| MINUTE_WORDS.contains(&w));
        let split = |s: &'static str| move |c: char| s.contains(c) || c.is_whitespace();
        let before = line[..m.start()].split(split("():,")).rfind(|w| !w.is_empty());
        let after = line[m.end()..].split(split("():,.")).find(|w| !w.is_empty());
        if word(before) || word(after) {
            add(m, a.start(), b.end(), pair(a.as_str(), b.as_str()));
        }
    }
    for c in p.minute.captures_iter(&line) {
        let (m, n) = (c.get(0).unwrap(), c.get(1).unwrap());
        add(m, n.start(), n.end(), n.as_str().parse::<i64>().ok().map(|n| (n * 60_000, None)));
    }
    for c in p.open.captures_iter(&line) {
        let (m, a) = (c.get(0).unwrap(), c.get(1).unwrap());
        add(m, a.start(), a.end(), millis(a.as_str()).map(|t| (t, None)));
    }
    found.sort_by_key(|(at, _)| *at);
    out.extend(found.into_iter().map(|(_, h)| h));
}

/// `90`, `90s`, `1m30s` or `1h2m3s` in milliseconds.
fn link_millis(v: &str) -> Option<i64> {
    let v = v.to_ascii_lowercase();
    let mut secs = 0i64;
    let mut num = String::new();
    // Each unit at most once, the larger first.
    let mut below = i64::MAX;
    for c in v.chars() {
        if c.is_ascii_digit() && num.len() < 7 {
            num.push(c);
            continue;
        }
        let unit = match c {
            'h' => 3600,
            'm' => 60,
            's' => 1,
            _ => return None,
        };
        if unit >= below {
            return None;
        }
        secs += std::mem::take(&mut num).parse::<i64>().ok()? * unit;
        below = unit;
    }
    if !num.is_empty() {
        if below != i64::MAX {
            return None;
        }
        secs = num.parse().ok()?;
    }
    Some(secs * 1000)
}

/// The start a link names: `t=`, `start=` or `#t=`.
fn from_link(url: &str) -> Option<Hint> {
    url.split(['?', '&', '#']).skip(1).find_map(|p| {
        let (k, v) = p.split_once('=')?;
        let in_ms = matches!(k.to_ascii_lowercase().as_str(), "t" | "start").then(|| link_millis(v))??;
        (in_ms > 0).then(|| Hint { in_ms, out_ms: None, text: p.to_string() })
    })
}

/// The lines of `text` that speak of `url`: all of them, unless the mail has
/// several links. Then each line belongs to the closest one, the one above it
/// when two are as close; none when `url` is not among them.
fn lines_about<'a>(text: &'a str, url: &str) -> Vec<&'a str> {
    let lines: Vec<&str> = text.lines().collect();
    let links: Vec<usize> = (0..lines.len()).filter(|i| patterns().link.is_match(lines[*i])).collect();
    if links.len() < 2 {
        return lines;
    }
    let ours = |i: usize| {
        !url.is_empty() && patterns().link.find_iter(lines[i]).any(|m| m.as_str().trim_end_matches(['>', ')', ']', '.', ',', ';', '"']) == url)
    };
    (0..lines.len())
        .filter(|i| links.iter().min_by_key(|l| (l.abs_diff(*i), **l)).is_some_and(|l| ours(*l)))
        .map(|i| lines[i])
        .collect()
}

/// Every part of the video at `url` its link and the mail's `text` name.
pub fn find(text: &str, url: &str) -> Vec<Hint> {
    let mut out: Vec<Hint> = from_link(url).into_iter().collect();
    for line in lines_about(text, url) {
        read_line(line, &mut out);
    }
    let mut seen = std::collections::HashSet::new();
    out.retain(|h| seen.insert((h.in_ms, h.out_ms)));
    out
}

/// The first [`MAX_HINTS`] that lie inside a video of `duration_secs`.
pub fn inside(hints: Vec<Hint>, duration_secs: f64) -> Vec<Hint> {
    let end = (duration_secs * 1000.0) as i64;
    hints.into_iter().filter(|h| h.in_ms < end && h.out_ms.is_none_or(|o| o <= end)).take(MAX_HINTS).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const URL: &str = "https://video.example/watch";

    fn times(text: &str) -> Vec<(i64, Option<i64>)> {
        find(text, URL).into_iter().map(|h| (h.in_ms / 1000, h.out_ms.map(|o| o / 1000))).collect()
    }

    #[test]
    fn the_forms_people_write_are_read() {
        for (text, want) in [
            ("12:30-15:45", (750, Some(945))),
            ("το κομμάτι 12:30 - 15:45, ευχαριστώ", (750, Some(945))),
            ("1:02:03 – 1:05:00", (3723, Some(3900))),
            ("από 12:30 έως 15:45", (750, Some(945))),
            ("ΑΠΟ ΤΟ 12:30 ΜΕΧΡΙ ΤΟ 15:45", (750, Some(945))),
            ("Από 12:30 ως 15:45.", (750, Some(945))),
            ("from 12:30 to 15:45", (750, Some(945))),
            ("λεπτά 12.30 με 15.45", (750, Some(945))),
            ("12.30 με 15.45 λεπτό", (750, Some(945))),
            ("στο 12ο λεπτό μιλάει", (720, None)),
            ("από το 12:30 και μετά", (750, None)),
            ("λεπτά 10:00-12:00", (600, Some(720))),
        ] {
            assert_eq!(times(text), [want], "{text}");
        }
        assert_eq!(times("0:10-0:20 και 1:15-1:40"), [(10, Some(20)), (75, Some(100))]);
        assert_eq!(find("Κόψτε Από 12:30 Έως 15:45 παρακαλώ", URL)[0].text, "Από 12:30 Έως 15:45", "its own words");
    }

    #[test]
    fn a_clock_time_a_date_and_an_unsure_one_give_nothing() {
        for text in [
            "ΔΕΛΤΙΟ 20:00",
            "δελτίο 20:00-21:00",
            "Ώρα 20:15-21:45",
            "σήμερα 18:15-19:45",
            "εκπομπή 12:15-13:20",
            "στις 12:15 έως τις 13:20",
            "από τις 12:30",
            "20:00-21:00",
            "από 10:30 έως 12:00",
            "12/12",
            "12/12/2026 12:30",
            "12.30 με 15.45",
            "κοστίζει 12.30 με 15.45 ευρώ, σε 5 λεπτά",
            "15:45-12:30",
            "12:75-13:80",
            "λεπτά 112:30:15:20-15:45",
            "7:15 π.μ. - 8:20",
            "12:30",
            "τηλ. 2810-123456",
            "https://a.example/v/12:30-15:45",
            "",
        ] {
            assert_eq!(times(text), [], "{text}");
        }
    }

    #[test]
    fn a_start_in_the_link_is_read() {
        let at = |url: &str| find("", url).first().map(|h| h.in_ms / 1000);
        for (tail, want) in [
            ("?t=90", Some(90)),
            ("?v=abc&t=1m30s", Some(90)),
            ("?t=1h2m3s", Some(3723)),
            ("?start=45", Some(45)),
            ("#t=90s", Some(90)),
            ("?t=0", None),
            ("?t=abc", None),
            ("?t=3m1h", None),
            ("?t=1m30", None),
            ("?t=", None),
            ("?list=90", None),
            ("/t=90", None),
        ] {
            assert_eq!(at(&format!("{URL}{tail}")), want, "{tail}");
        }
    }

    /// Several videos in one mail: each gets the times beside its own link.
    #[test]
    fn the_times_of_another_link_are_not_offered() {
        let (a, b) = ("https://a.example/1", "https://b.example/2");
        let text = format!("{a}\n0:10-0:20\n\n{b}\nαπό 1:10 έως 1:20\n");
        let first = |url: &str| find(&text, url).iter().map(|h| h.in_ms).collect::<Vec<_>>();
        assert_eq!((first(a), first(b)), (vec![10_000], vec![70_000]));
        assert!(first("https://c.example/3").is_empty(), "not in the text: unsure");
    }

    #[test]
    fn only_what_lies_inside_the_video_and_at_most_six() {
        let text = (0..9).map(|n| format!("{n}:10-{n}:20")).collect::<Vec<_>>().join("\n");
        assert_eq!(inside(find(&text, URL), 3600.0).len(), MAX_HINTS);
        assert_eq!(inside(find("0:10-0:20\n0:50-1:10\nαπό το 1:05", URL), 60.0).len(), 1);
    }
}
