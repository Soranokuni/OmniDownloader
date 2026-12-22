//! A card of another article inside a post's text (P21.5, P23.5): the rule of
//! the sniffer's DOM script (`elsewhereCard`), for a text that no browser laid
//! out. A small box with a picture, a heading or a list item's or an article's
//! element, that links to another article of this site: its video is that
//! article's.
//!
//! Where the script asks the page, a post's text has less to say, and the
//! doubt goes to "another story's": an `<article>` inside the text is never
//! the story itself, and a link with a one-hyphen slug (`/alli-istoria/`)
//! names an article too. A picture's own file and the site's archives do not.

use std::collections::HashMap;

use ego_tree::iter::Edge;
use ego_tree::{NodeId, NodeRef};
use reqwest::Url;
use scraper::{ElementRef, Html, Node};

/// The limits of the DOM script: boxes above the video, links read of each, and
/// the text a card may hold.
const MAX_BOXES: usize = 6;
const MAX_LINKS: usize = 20;
const MAX_CARD_TEXT: usize = 400;

/// What a box holds, itself not included.
#[derive(Default, Clone)]
struct Inside {
    text: usize,
    h1: bool,
    picture: bool,
    heading: bool,
    /// The first links in it, and whether each leads to another article.
    links: Vec<(NodeId, bool)>,
}

pub(super) struct Boxes(HashMap<NodeId, Inside>);

impl Boxes {
    /// One walk over the text.
    pub(super) fn of(doc: &Html, page: &Url) -> Self {
        let mut all = HashMap::new();
        let mut open = vec![Inside::default()];
        let mut code = 0usize;
        for edge in doc.tree.root().traverse() {
            match edge {
                Edge::Open(node) => match node.value() {
                    Node::Element(e) => {
                        code += usize::from(is_code(e.name()));
                        // Kept first among its parent's links: page order.
                        if e.name() == "a" {
                            if let (Some(href), Some(up)) = (e.attr("href"), open.last_mut()) {
                                if up.links.len() < MAX_LINKS {
                                    up.links.push((node.id(), another_article(href, page)));
                                }
                            }
                        }
                        open.push(Inside::default());
                    }
                    Node::Text(t) if code == 0 => {
                        if let Some(up) = open.last_mut() {
                            up.text += t.split_whitespace().map(|w| w.chars().count() + 1).sum::<usize>().saturating_sub(1);
                        }
                    }
                    _ => {}
                },
                Edge::Close(node) => {
                    let Node::Element(e) = node.value() else { continue };
                    let Some(inside) = open.pop() else { continue };
                    let name = e.name();
                    code -= usize::from(is_code(name));
                    if let Some(up) = open.last_mut() {
                        up.text += inside.text;
                        up.h1 |= inside.h1 || name == "h1";
                        up.picture |= inside.picture || matches!(name, "img" | "picture");
                        up.heading |= inside.heading || matches!(name, "h2" | "h3" | "h4" | "h5" | "h6");
                        let room = MAX_LINKS.saturating_sub(up.links.len());
                        up.links.extend(inside.links.iter().take(room));
                    }
                    all.insert(node.id(), inside);
                }
            }
        }
        Self(all)
    }

    /// Whether the embed sits in a card of another article.
    pub(super) fn of_another_story(&self, el: NodeRef<'_, Node>) -> bool {
        let boxes = el.ancestors().filter_map(ElementRef::wrap).take(MAX_BOXES);
        // The root of a parsed text is an `<html>` of the parser's own.
        for b in boxes.take_while(|b| b.value().name() != "html") {
            let Some(inside) = self.0.get(&b.id()) else { return false };
            if is_story(b) || inside.h1 || inside.text > MAX_CARD_TEXT {
                return false;
            }
            let card = matches!(b.value().name(), "article" | "li") || inside.picture || inside.heading;
            if card && inside.links.iter().any(|(a, other)| *other && !self.in_a_box_of_its_own(*a, b, el)) {
                return true;
            }
        }
        false
    }

    /// Whether the link `a` of box `b` is of a smaller card in `b` that does not
    /// hold the embed: it says what that card is, not what the embed is.
    fn in_a_box_of_its_own(&self, a: NodeId, b: ElementRef<'_>, el: NodeRef<'_, Node>) -> bool {
        let Some(link) = b.tree().get(a) else { return false };
        for n in link.ancestors().filter_map(ElementRef::wrap).take_while(|n| n.id() != b.id()) {
            if el.ancestors().take(MAX_BOXES).any(|x| x.id() == n.id()) {
                return false;
            }
            if matches!(n.value().name(), "article" | "li") || self.0.get(&n.id()).is_some_and(|i| i.picture) {
                return true;
            }
        }
        false
    }
}

fn is_code(name: &str) -> bool {
    matches!(name, "script" | "style" | "template" | "noscript")
}

/// A container that is the story's own body: the walk ends there.
fn is_story(b: ElementRef<'_>) -> bool {
    const BODY: [&str; 15] = [
        "article-body", "entry-content", "article__main", "article-main", "article-content", "post-content", "story-body",
        "elementor-widget-theme-post-content", "wp-block-post-content", "et_pb_post_content", "td-post-content", "tdb_single_content",
        "brxe-post-content", "fl-post-content", "c-article-content",
    ];
    b.value().name() == "main"
        || b.attr("role") == Some("main")
        || b.attr("itemprop") == Some("articleBody")
        || b.value().classes().any(|c| BODY.contains(&c))
}

/// Whether the link leads to another article of the page's site.
fn another_article(href: &str, page: &Url) -> bool {
    let Ok(u) = page.join(href.trim()) else { return false };
    if !matches!(u.scheme(), "http" | "https") || host(&u) != host(page) {
        return false;
    }
    let path = super::decoded(u.path().trim_end_matches('/'));
    path != super::decoded(page.path().trim_end_matches('/')) && names_an_article(&path)
}

fn host(u: &Url) -> String {
    let h = u.host_str().unwrap_or_default().to_ascii_lowercase();
    h.strip_prefix("www.").unwrap_or(&h).to_string()
}

fn names_an_article(path: &str) -> bool {
    let parts: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
    let (Some(first), Some(last)) = (parts.first(), parts.last()) else { return false };
    let file = last.rsplit_once('.').is_some_and(|(_, ext)| !matches!(ext, "html" | "htm" | "php" | "aspx") && ext.len() <= 4);
    if file || first.starts_with("wp-") || matches!(*first, "category" | "tag" | "author") {
        return false;
    }
    let number = |s: &&str| s.len() >= 4 && s.bytes().all(|b| b.is_ascii_digit());
    last.contains('-') || parts.iter().any(|s| number(s) || s.matches('-').count() >= 3)
}
