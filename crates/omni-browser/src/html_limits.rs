//! HTML from outside, parsed within bounds (P23.5). The parser copies every
//! open formatting element into each new paragraph and walks all open
//! elements for some tags: a small hostile text can cost gigabytes. Here the
//! nodes really made and the time really spent are looked at between small
//! pieces, so nothing depends on guessing what the parser will do.

use std::time::{Duration, Instant};

use html5ever::tendril::TendrilSink;
use html5ever::{driver, local_name, namespace_url, ns, QualName};
use scraper::Html;

/// The most nodes and attributes a page or text may make, copies included. A long real page has
/// some tens of thousands.
const MAX_MADE: usize = 200_000;
/// Bytes given to the parser at a time: at most 8 new paragraphs, each copying at most every
/// formatting tag before it with its attributes.
const PIECE_BYTES: usize = 32;
/// The most attributes of one tag, and their length (a picture may be in one as text).
const MAX_ATTRIBUTES: usize = 200;
const MAX_ATTRIBUTE_BYTES: usize = 256 << 10;

/// `html` as a post's text; `None` when it makes too many nodes or takes too long.
pub(crate) fn fragment(html: &str, limit: Duration) -> Option<Html> {
    let body = QualName::new(None, ns!(html), local_name!("body"));
    bounded(driver::parse_fragment(Html::new_fragment(), Default::default(), body, Vec::new()), html, limit)
}

/// `html` as a whole page, with the same bounds.
pub(crate) fn document(html: &str, limit: Duration) -> Option<Html> {
    bounded(driver::parse_document(Html::new_document(), Default::default()), html, limit)
}

fn bounded(mut parser: driver::Parser<Html>, html: &str, limit: Duration) -> Option<Html> {
    let began = Instant::now();
    let (mut rest, mut seen, mut made) = (html, 0, 0);
    while !rest.is_empty() {
        let mut cut = rest.len().min(PIECE_BYTES);
        while !rest.is_char_boundary(cut) {
            cut += 1;
        }
        let (piece, after) = rest.split_at(cut);
        parser.process(piece.into());
        rest = after;
        let nodes = parser.tokenizer.sink.sink.tree.values();
        let new = nodes.len() - seen;
        seen += new;
        // Every copy of a tag carries its attributes again.
        made += new + nodes.rev().take(new).filter_map(|n| n.as_element()).map(|e| e.attrs.len()).sum::<usize>();
        if made > MAX_MADE || began.elapsed() > limit {
            return None;
        }
    }
    Some(parser.finish())
}

/// Whether a post's text has at most `max_tags` start tags and `max_depth`
/// elements open at once, and no tag with too many or too long attributes. One pass. Elements that may be left unclosed (`<p>`,
/// `<li>`) are not counted as open, nor those that never close.
pub(crate) fn is_plain_enough(html: &str, max_tags: usize, max_depth: usize) -> bool {
    const NEVER_OPEN: [&str; 30] = [
        "area", "base", "br", "col", "embed", "hr", "img", "input", "link", "meta", "param", "source", "track", "wbr", "p", "li", "dd",
        "dt", "option", "optgroup", "tr", "td", "th", "tbody", "thead", "tfoot", "colgroup", "rp", "rt", "path",
    ];
    let (mut tags, mut depth, mut rest) = (0usize, 0usize, html);
    while let Some(at) = rest.find('<') {
        rest = &rest[at + 1..];
        // A comment holds no tags; one that never closes takes the rest.
        if let Some(comment) = rest.strip_prefix("!--") {
            rest = comment.find("-->").map_or("", |at| &comment[at..]);
            continue;
        }
        let closing = rest.starts_with('/');
        let named = rest.strip_prefix('/').unwrap_or(rest);
        if !named.starts_with(|c: char| c.is_ascii_alphabetic()) {
            continue;
        }
        let len = named.bytes().take(12).take_while(|b| b.is_ascii_alphanumeric()).count();
        let counted = !NEVER_OPEN.contains(&named[..len].to_ascii_lowercase().as_str());
        let Some((end, closed_itself)) = tag_end(named) else { return false };
        rest = &named[end..];
        if closing {
            depth = depth.saturating_sub(usize::from(counted));
            continue;
        }
        tags += 1;
        depth += usize::from(counted && !closed_itself);
        if tags > max_tags || depth > max_depth {
            return false;
        }
    }
    true
}

/// Where the tag that begins with its name in `tag` ends, as the parser reads it (a `>` in quotes
/// does not end it), and whether it closes itself. `None`: too many or too long attributes.
fn tag_end(tag: &str) -> Option<(usize, bool)> {
    let b = tag.as_bytes();
    let until = |from: usize, stop: &dyn Fn(u8) -> bool| b[from..].iter().position(|c| stop(*c)).map_or(b.len(), |n| from + n);
    let space = |c: u8| c.is_ascii_whitespace();
    let mut i = until(0, &|c| space(c) || c == b'/' || c == b'>');
    let begin = i;
    let mut attributes = 0;
    loop {
        let from = i;
        i = until(i, &|c| !space(c) && c != b'/');
        if i >= b.len() || b[i] == b'>' {
            return Some(((i + 1).min(b.len()), i > from && b[i - 1] == b'/'));
        }
        attributes += 1;
        // The first character is the name's, even a `=`.
        i = until(i + 1, &|c| space(c) || matches!(c, b'/' | b'>' | b'='));
        let equals = until(i, &|c| !space(c));
        if b.get(equals) == Some(&b'=') {
            i = until(equals + 1, &|c| !space(c));
            i = match b.get(i) {
                Some(quote @ (b'"' | b'\'')) => (until(i + 1, &|c| c == *quote) + 1).min(b.len()),
                _ => until(i, &|c| space(c) || c == b'>'),
            };
        }
        if attributes > MAX_ATTRIBUTES || i - begin > MAX_ATTRIBUTE_BYTES {
            return None;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LONG: Duration = Duration::from_secs(60);

    /// KEY: 1,600 tags that look closed make 600,000 nodes: the parser is stopped on the way.
    #[test]
    fn a_text_is_stopped_by_the_nodes_it_makes_not_by_its_size() {
        let open: String = (0..900).map(|n| format!("<b a={n}></i>")).collect();
        let html = format!("<p>{open}{}", "<p>x".repeat(700));
        assert!(html.len() < 20_000 && is_plain_enough(&html, 30_000, 100));
        assert!(fragment(&html, LONG).is_none() && document(&html, LONG).is_none());
        assert!(fragment("<p>Κείμενο</p>", LONG).is_some_and(|d| d.root_element().text().collect::<String>() == "Κείμενο"));
        assert!(fragment("<p>x</p>", Duration::ZERO).is_none());
    }

    #[test]
    fn tags_and_open_elements_are_counted() {
        assert!(is_plain_enough(&"<div>".repeat(100), 1000, 100) && !is_plain_enough(&"<div>".repeat(101), 1000, 100));
        assert!(is_plain_enough(&"<div></div>".repeat(1000), 1000, 1) && !is_plain_enough(&"<div></div>".repeat(1001), 1000, 1));
        assert!(is_plain_enough(&"<p>a<br><img src=x><li>b".repeat(200), 1000, 0), "never counted as open");
        assert!(is_plain_enough("a < b, 3<4 </ <!-- x --> <g/>", 1, 0));
    }

    /// KEY: one tag's attributes are copied with it into every new paragraph.
    #[test]
    fn a_tag_with_too_many_attributes_is_refused_and_its_copies_are_counted() {
        let many = |n: usize| format!("<p><b{}>x{}", (0..n).map(|i| format!(" a{i}=\"<>\"")).collect::<String>(), "<p>x".repeat(20_000));
        assert!(!is_plain_enough(&many(30_000), 30_000, 100) && is_plain_enough(&many(200), 30_000, 100) && !is_plain_enough(&many(201), 30_000, 100));
        assert!(!is_plain_enough(&format!("<img src=\"{}\">", "x".repeat(300 << 10)), 10, 10));
        // Without that first look the parser is stopped on the way: 200 copies of 2,000 attributes are twice too many.
        assert!(fragment(&format!("<p><b{}>x{}", (0..2_000).map(|i| format!(" a{i}")).collect::<String>(), "<p>x".repeat(200)), LONG).is_none());
    }

    #[test]
    fn a_tag_ends_where_the_parser_ends_it() {
        for (tag, end, closed) in [
            ("a href=\"x>y\" b>z", 15, false),
            ("path d='M0'/>z", 13, true),
            ("a href=x/>z", 10, false),
            ("a =x = \"q>\" />z", 14, true),
            ("br>", 3, false),
            ("a b='never", 10, false),
        ] {
            assert_eq!(tag_end(tag), Some((end, closed)), "{tag}");
        }
        assert!(is_plain_enough("<!-- <b><b><b \" --><p>x</p>", 1, 0) && is_plain_enough("<!-- <b><b>", 0, 0));
    }
}
