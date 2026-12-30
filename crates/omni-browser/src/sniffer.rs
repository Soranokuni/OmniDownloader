use anyhow::{anyhow, Context, Result};
use chromiumoxide::browser::Browser;
use chromiumoxide::cdp::browser_protocol::network::{
    EventRequestWillBeSent, EventResponseReceived, GetResponseBodyParams, RequestId, ResourceType,
};
use chromiumoxide::cdp::browser_protocol::browser::{SetDownloadBehaviorBehavior, SetDownloadBehaviorParams};
use chromiumoxide::cdp::browser_protocol::page::{AddScriptToEvaluateOnNewDocumentParams, NavigateParams};
use chromiumoxide::cdp::js_protocol::runtime::{CallArgument, CallFunctionOnParams, EvaluateParams, EventConsoleApiCalled};
use futures::StreamExt;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Mutex;
use tracing::{debug, info, warn};

use crate::adblock::UnifiedAdBlocker;
use crate::error::BrowserError;
use crate::browser::HeadlessBrowserManager;
use crate::evidence::{vast_candidate, vast_media_files, Diagnostic, NetworkEntry, NetworkLog, PageSnapshot, DIAG_JS, PAGE_FACTS_JS};
use crate::glomex;
use crate::http_fetcher::HttpFetcher;
use crate::playlist::{Group, Masters};
use crate::recipe::LiveAction;
use crate::vendor::{self, VendorPass};

/// Click a cookie-consent button, if the page shows one. Fixed text. It runs in
/// the top document and in every frame (a Sourcepoint or Quantcast dialog lives
/// in its own iframe), so each frame looks only at its own document.
const COOKIE_BYPASS_JS: &str = r#"
            (() => {
                const selectors = [
                    '#didomi-notice-agree-button',
                    '.didomi-components-button--color',
                    '.fc-cta-consent',
                    '#onetrust-accept-btn-handler',
                    '#onetrust-reject-all-handler',
                    '.ot-sdk-button',
                    'button[id*="accept"]',
                    'button[class*="accept"]',
                    'button[id*="agree"]',
                    'button[class*="agree"]',
                    'button[aria-label*="accept"]',
                    'button[aria-label*="agree"]',
                    '#CybotCookiebotDialogBodyLevelButtonLevelOptinAllowAll',
                    '#CybotCookiebotDialogBodyButtonAccept',
                    '#CybotCookiebotDialogBodyLevelButtonAccept',
                    'button[title="Accept all"]',
                    '.sp_choice_type_11',
                    '.qc-cmp2-summary-buttons button[mode="primary"]'
                ];
                // Visible, and not a form's submit button: a generic "accept" in a name is often
                // "accept terms" on a form.
                const isShown = (el) => {
                    const r = el.getBoundingClientRect();
                    if (!(r.width > 0 && r.height > 0)) return false;
                    const cs = getComputedStyle(el);
                    if (cs.visibility === 'hidden' || cs.display === 'none') return false;
                    // A fixed banner has no offsetParent but is shown.
                    return el.offsetParent !== null || cs.position === 'fixed';
                };
                for (const sel of selectors) {
                    // The exact CMP ids and classes are trusted; the substring guesses are not.
                    const generic = /\*=/.test(sel) && sel.startsWith('button[') && !sel.includes('title=');
                    for (const el of Array.from(document.querySelectorAll(sel))) {
                        if (generic && (!isShown(el) || (el.form && el.type === 'submit'))) continue;
                        try { el.click(); return sel; } catch (e) {}
                        break;
                    }
                }
                // Search buttons by Greek or English text, case and accents ignored. Only a short,
                // visible label made entirely of consent words counts: a headline that happens to
                // contain "αποδοχής" is not a consent button. A link must go nowhere.
                const norm = (s) => String(s || '').normalize('NFD').replace(/[̀-ͯ]/g, '')
                    .replace(/[^\p{L}\p{N}\s]/gu, ' ').replace(/\s+/g, ' ').trim().toUpperCase();
                const consentWords = new Set(['ΑΠΟΔΟΧΗ', 'ΑΠΟΔΕΧΟΜΑΙ', 'ΣΥΜΦΩΝΩ', 'ACCEPT', 'AGREE', 'ALLOW', 'OK', 'ΟΚ']);
                const fillerWords = new Set(['ΟΛΩΝ', 'ΟΛΑ', 'ALL', 'COOKIES', 'I', 'AND', 'CONTINUE', 'ΚΑΙ', 'ΣΥΝΕΧΙΖΩ', 'YES', 'CLOSE', 'PROCEED', 'ΤΩΝ', 'ΤΑ', 'ΚΛΕΙΣΙΜΟ', 'ΣΥΝΕΧΕΙΑ']);
                const isConsentLabel = (txt) => {
                    if (!txt || txt.length > 40) return false;
                    const words = txt.split(' ');
                    return words.some(w => consentWords.has(w)) && words.every(w => consentWords.has(w) || fillerWords.has(w));
                };
                const goesNowhere = (el) => {
                    if (el.tagName !== 'A') return true;
                    const h = el.getAttribute('href');
                    return h === null || h.startsWith('#') || /^javascript:/i.test(h.trim());
                };
                for (const b of Array.from(document.querySelectorAll('button, a'))) {
                    if (!isConsentLabel(norm(b.textContent)) || !goesNowhere(b) || !isShown(b)) continue;
                    try { b.click(); return 'button-text'; } catch (e) {}
                }
                return null;
            })()
        "#;

/// Live recipe actions (P10.11c). Fixed text: the recipe's selector reaches the
/// page only as a call argument (`Runtime.callFunctionOn`), never inside this
/// script, so a selector cannot become code.
const CLICK_FN: &str = "function (css) { try { const el = document.querySelector(css); if (!el) return 'missing'; el.scrollIntoView({block: 'center'}); el.click(); return 'clicked'; } catch (e) { return 'error'; } }";
const SCROLL_FN: &str = "function (css) { try { const el = document.querySelector(css); if (!el) return 'missing'; el.scrollIntoView({block: 'center'}); return 'scrolled'; } catch (e) { return 'error'; } }";

/// Wake lazy players: bring each iframe, video and player block into view in
/// turn (a nested scroller or an IntersectionObserver only fires then), walk
/// down the page in fixed steps (a sentinel far below needs the window itself
/// to scroll), then start every video muted. Fixed text; nothing from the page
/// is put into it. The two constants differ only in where the page is left.
macro_rules! lazy_scroll_js {
    ($tail:literal) => {
        concat!(
            r#"
            (async () => {
                try {
                    const els = Array.from(document.querySelectorAll('iframe, video, [class*=player]')).slice(0, 15);
                    for (const el of els) {
                        try { el.scrollIntoView({ block: 'center' }); } catch (e) {}
                        await new Promise(r => setTimeout(r, 300));
                    }
                    const totalHeight = Math.min(document.body.scrollHeight, 4000);
                    for (let y = 0; y < totalHeight; y += 800) {
                        window.scrollTo(0, y);
                        await new Promise(r => setTimeout(r, 200));
                    }
                    for (const v of Array.from(document.querySelectorAll('video'))) {
                        try {
                            v.muted = true;
                            const p = v.play();
                            if (p && p.catch) p.catch(() => {});
                        } catch (e) {}
                    }
                    "#,
            $tail,
            r#"
                    return els.length;
                } catch (e) { return 0; }
            })()
        "#
        )
    };
}
/// The normal sniff: the page is left at the top.
const LAZY_SCROLL_JS: &str = lazy_scroll_js!("window.scrollTo(0, 0);");
/// The diagnostic run: the last player stays in view for what is read next.
const LAZY_SCROLL_KEEP_JS: &str = lazy_scroll_js!("if (els.length) { try { els[els.length - 1].scrollIntoView({ block: 'center' }); } catch (e) {} }");

/// The article's Connatix "Elements" embeds (P18.20): a `script[src]` on a
/// connatix.com host whose `data-video` is a UUID, paired with the element of
/// that id carrying the same `data-video` and a UUID `data-player-id`. A
/// playlist player rendered by an inline `cnx({...})` call has neither, so it
/// never counts. Fixed text; nothing is spliced into it. The script element
/// stays in the DOM although CDP blocked its load. The ids it returns are only
/// compared with addresses the browser requested ([`vendor::VendorPass::allows`]).
const CONNATIX_EMBEDS_JS: &str = r#"
            (() => {
                const out = [];
                try {
                    const UUID = /^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/i;
                    const ok = (h) => h === 'connatix.com' || h.endsWith('.connatix.com');
                    for (const s of Array.from(document.querySelectorAll('script[src][data-video]')).slice(0, 16)) {
                        let host = '';
                        try { host = new URL(s.getAttribute('src'), location.href).hostname.toLowerCase(); } catch (e) { continue; }
                        if (!ok(host)) continue;
                        const id = s.getAttribute('data-video') || '';
                        if (!UUID.test(id)) continue;
                        const box = document.getElementById(id);
                        if (!box || box.getAttribute('data-video') !== id || !UUID.test(box.getAttribute('data-player-id') || '')) continue;
                        out.push(id);
                    }
                } catch (e) {}
                return out;
            })()
        "#;


/// A page that has shown nothing decisive this far into the sniff may be visited once at its canonical address.
const CANONICAL_RETRY_AFTER: Duration = Duration::from_secs(10);
/// What a sniff may take beyond its polling time before it is cut (P17.16):
/// opening the page (navigation up to 15 s), consent, the lazy scroll, the
/// first DOM read, the reads after the loop. One constant; the benchmark is
/// compared before and after a change to it.
pub const SNIFF_OVERRUN: Duration = Duration::from_secs(45);
/// Nothing decisive this far into the poll: the article's click-to-play players are pressed (P22.3), once per sniff.
const PRESS_AFTER: Duration = Duration::from_secs(4);
/// At most this many players are pressed.
const PRESS_MAX: usize = 3;
/// What a press may set off (a request, a navigation) before the page's address is looked at.
const PRESS_SETTLE: Duration = Duration::from_millis(700);
/// What the look at a player's own page may take beyond its polling time.
const FRAME_OVERRUN: Duration = Duration::from_secs(15);
/// How long the look at a player's own page waits for a free browser; the
/// article's own browser is closed by then, so no slot is held meanwhile.
const FRAME_SLOT_WAIT: Duration = Duration::from_secs(30);
/// From here on a page that has settled, or whose only strong candidate is not
/// the article's, is not watched to the end (P22.4).
const SETTLED_AFTER: Duration = Duration::from_secs(12);
/// Settled: nothing new found and no media asked for during this long.
const SETTLED_QUIET: Duration = Duration::from_secs(5);
/// One read of the unnamed players' frames, all of them together.
const FRAME_READ_LIMIT: Duration = Duration::from_secs(3);
/// At most this many streams are taken from the unnamed players of a page.
const FRAME_STREAMS_MAX: usize = 4;
/// Left untouched at the end of a sniff by the search for masters (P28.1), for the reads after it.
const CUT_MARGIN: Duration = Duration::from_secs(3);

/// Press the next click-to-play player that the DOM script listed
/// ([`PRESS_MAX`] at most). Fixed text. A press never takes the page elsewhere:
/// no window is opened and a navigation it starts is cancelled.
macro_rules! press_js {
    ($wanted:literal) => {
        concat!(
            r#"
            (() => {
                try {
                    const list = window[Symbol.for('omni.press')];
                    if (!Array.isArray(list)) return false;
                    window.open = () => null;
                    if (window.navigation && !window[Symbol.for('omni.stay')]) {
                        window[Symbol.for('omni.stay')] = true;
                        window.navigation.addEventListener('navigate', (e) => {
                            if (e.cancelable && !e.hashChange && !e.destination.sameDocument) e.preventDefault();
                        });
                    }
                    while (list.length) {
                        const t = list.shift();
                        if (!t || !t.el || !t.el.isConnected || !("#,
            $wanted,
            r#")) continue;
                        t.el.click();
                        return true;
                    }
                } catch (e) {}
                return false;
            })()
        "#
        )
    };
}
/// In a page: only players the article holds.
const PRESS_JS: &str = press_js!("t.inside === true");
/// In a player's own page, which is no article: any that is not marked outside.
const PRESS_FRAME_JS: &str = press_js!("t.inside !== false");

/// What an unnamed player's frame has asked for (P22.3), run inside the frame:
/// its videos are started muted, as the page's own are, and the media addresses
/// of its requests and video elements come back as JSON text, then those that
/// may be a video ad's library or tag. Last, as `hints`, the addresses that may
/// be the master of its first `.m3u8` (P28.1): an HLS source's, then what its
/// scripts asked for before that one, nearest first. Fixed text.
const FRAME_MEDIA_JS: &str = r#"
            (() => {
                const urls = [];
                const hints = [];
                try {
                    for (const s of Array.from(document.querySelectorAll('source[type*="mpegurl" i]'))) hints.push(s.src || '');
                    for (const v of Array.from(document.querySelectorAll('video'))) hints.push(v.currentSrc || v.src || '');
                    const asked = performance.getEntriesByType('resource');
                    const first = asked.findIndex((e) => /^[^?#]+\.m3u8([?#]|$)/i.test(e.name));
                    for (const e of asked.slice(0, Math.max(first, 0)).reverse()) {
                        if (e.initiatorType === 'xmlhttprequest' || e.initiatorType === 'fetch') hints.push(e.name);
                    }
                } catch (e) {}
                try {
                    for (const v of Array.from(document.querySelectorAll('video'))) {
                        try { v.muted = true; const p = v.play(); if (p && p.catch) p.catch(() => {}); } catch (e) {}
                        urls.push(v.currentSrc || v.src || '');
                        for (const s of Array.from(v.querySelectorAll('source'))) urls.push(s.src || '');
                    }
                    for (const e of performance.getEntriesByType('resource')) urls.push(e.name);
                    for (const s of Array.from(document.scripts)) urls.push(s.src || '');
                } catch (e) {}
                const web = (list) => Array.from(new Set(list)).filter((u) => /^https?:\/\//i.test(u) && u.length <= 2048);
                const all = web(urls);
                const media = all.filter((u) => /^[^?#]+\.(m3u8|mpd|mp4)([?#]|$)/i.test(u)).slice(0, 40);
                const ads = all.filter((u) => /ima3|imasdk|vast|vmap|vpaid|doubleclick|googlesyndication/i.test(u)).slice(0, 40);
                return JSON.stringify(media.concat(ads, [{ hints: web(hints).slice(0, 40) }]));
            })()
        "#;

/// One script run in the page: a page whose main thread is busy never answers.
const PAGE_CALL_LIMIT: Duration = Duration::from_secs(5);
/// The lazy scroll script runs up to 5.5 s by itself.
const LAZY_SCROLL_LIMIT: Duration = Duration::from_secs(8);
/// All glomex look-ups of one DOM pass together.
const GLOMEX_PASS_LIMIT: Duration = Duration::from_secs(10);
/// Frames the consent bypass visits per round.
const CONSENT_MAX_FRAMES: usize = 20;
/// One consent round (top document and every frame) may take this long. The
/// normal sniff's first round and both rounds of the diagnostic run use it.
const CONSENT_ROUND_LIMIT: Duration = Duration::from_secs(8);
/// The diagnostic run's second consent round, counted from the end of the
/// navigation: a dialog that renders late (Sourcepoint, Quantcast). It runs
/// only while the 15 s settle still has at least `CONSENT_ROUND_MIN` left.
const DIAG_SECOND_CONSENT_AFTER: Duration = Duration::from_secs(6);
const CONSENT_ROUND_MIN: Duration = Duration::from_secs(1);

/// The whole live run is cut here whatever the caller's budget.
const LIVE_RUN_CAP_SECS: u64 = 40;

/// What is left of `budget_secs` for the sniff after `waited` for a free
/// browser (P17.18); at least one second, since a slot was got in time.
fn sniff_secs_after_wait(budget_secs: u64, waited: Duration) -> u64 {
    Duration::from_secs(budget_secs).saturating_sub(waited).as_secs().max(1)
}
/// A recipe has at most this many live steps, and a wait at most this long
/// (the recipe validator's limits, held again here).
const LIVE_MAX_ACTIONS: usize = 2;
const LIVE_MAX_WAIT_MS: u32 = 8000;

/// Media session metadata and extracted video streams.
/// Captures browser context (cookies, user-agent, referer) to forward to downstream
/// media tools (yt-dlp/FFmpeg) to prevent HTTP 403 Forbidden errors on origin-bound CDNs.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DiscoveredMedia {
    pub primary_stream: String,
    pub all_streams: Vec<String>,
    /// What the page said about where each stream sits, keyed by the address
    /// in `all_streams`; a stream not listed (a network capture) is unknown.
    #[serde(default)]
    pub meta: HashMap<String, StreamMeta>,
    pub user_agent: String,
    pub referer: String,
    pub cookies: Option<String>,
    /// The streams a frame of an unnamed player asked for (P22.3), each with
    /// that player's page: whose host MCR's approval is about, and the
    /// referer the stream expects.
    #[serde(default)]
    pub frame_of: HashMap<String, String>,
    /// The article's players that name no file (P22.3).
    #[serde(default)]
    pub players: ArticlePlayers,
}

/// Video elements that name no file (a script feeds them) and the manifests the
/// page itself requested, which carry no placement of their own (P22.3).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArticlePlayers {
    /// How many such elements of a visible size, playing from a script (their
    /// source is `blob:`), are in the article; 0 when any visible video
    /// element of the page is not.
    pub bare: usize,
    /// The manifests the page's own document requested.
    pub streams: Vec<String>,
    /// The other `<source>`s of one element, each with the element's first:
    /// one video in several files, never two.
    #[serde(default)]
    pub alternatives: HashMap<String, String>,
    /// The page, or an unnamed player's frame, asked for a video-ad library or
    /// an ad tag, blocked or not: a short file beside it may be the ad.
    #[serde(default)]
    pub video_ads: bool,
    /// The unnamed player pages accepted in the article body (P28.1), in the
    /// order of the document, each once, also those a later step drops.
    #[serde(default)]
    pub frame_pages: Vec<String>,
    /// Streams in `all_streams` that are one rendition WITHOUT its sound
    /// (P28.1): the player also asked for the sound apart, and no master was found.
    #[serde(default)]
    pub picture_only: Vec<String>,
}

/// Where on the page a stream was found (P3.14). Only an embed read from the
/// DOM knows; neither field is ever a reason to drop a stream, only to choose
/// among them and to decide whether an article's other video is queued or
/// offered.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct StreamMeta {
    /// `Some(true)` inside the article's own content, `Some(false)` outside it
    /// (navigation, sidebar, related widget, footer, a header outside the
    /// article), `None` when the page does not say.
    pub in_article: Option<bool>,
    /// A glomex `cl-…` contextual list, which plays whatever glomex matches
    /// to the page, not a video the article names. `auto` is an ordinary clip.
    pub contextual: bool,
    /// Found as a plain link (an `<a href>` to a platform video), not as an
    /// embedded player, a video element or a network stream. A link counts
    /// only inside the article body.
    #[serde(default)]
    pub link: bool,
    /// Found inside a card that links to another article of the same site:
    /// never this job's video (P21.5).
    #[serde(default)]
    pub elsewhere: bool,
    /// Named by the page as its video (JSON-LD `VideoObject.contentUrl`,
    /// `og:video`, a `…:video` meta), not found as an element: stands in for
    /// a smaller rendition of the same file the page plays (P21.7). An
    /// address also found as an element or stream is not declared.
    #[serde(default)]
    pub declared: bool,
    /// The page's declared file beside its Dailymotion player: the same
    /// video, kept last only as the job's fallback when Dailymotion is gone,
    /// never queued or offered as a second video (P21.7).
    #[serde(default)]
    pub fallback: bool,
    /// An unnamed cross-site player page from an iframe in the article body
    /// (P21.6a): handed to yt-dlp only when the page has no video of its own.
    #[serde(default)]
    pub frame: bool,
    /// Found as a player element (an iframe, a `<video>` or its source, a named
    /// player tag), not a link, the declared file, an address in the page's
    /// text or a bare network stream (P22.3).
    #[serde(default)]
    pub embedded: bool,
}

impl StreamMeta {
    /// Rank for choosing the primary, lower first: 0 for anything that is
    /// not demoted (in the article, unknown, a network stream), 1 for a video
    /// found outside the article, but only when `article_has_own` (some
    /// candidate inside it that is neither contextual nor another article's
    /// card), 1 for a video of another
    /// article's card whatever else is on the page, 2 for a contextual glomex
    /// playlist (a live match, an unrelated reel), always last. Within a rank
    /// the score decides.
    pub fn rank(&self, article_has_own: bool) -> u8 {
        if self.contextual {
            2
        } else if self.elsewhere {
            1
        } else if self.link && self.in_article != Some(true) {
            // A link outside the article body (a site's own show in its
            // header) is behind every embed and stream, whatever the score.
            1
        } else if self.in_article == Some(false) && article_has_own {
            1
        } else {
            0
        }
    }

    fn merged(self, other: StreamMeta) -> StreamMeta {
        StreamMeta {
            in_article: match (self.in_article, other.in_article) {
                (Some(true), _) | (_, Some(true)) => Some(true),
                (Some(false), Some(false)) => Some(false),
                _ => None,
            },
            contextual: self.contextual && other.contextual,
            link: self.link && other.link,
            elsewhere: self.elsewhere && other.elsewhere,
            declared: self.declared && other.declared,
            fallback: self.fallback && other.fallback,
            frame: self.frame && other.frame,
            embedded: self.embedded || other.embedded,
        }
    }

    /// Another sighting of an address merged into what is known of it
    /// (P21.7). A declared sighting has no placement of its own, so it never
    /// changes one; an element's sighting of an address known only as
    /// declared gives it the element's placement.
    fn merge_sighting(old: Option<StreamMeta>, seen: StreamMeta) -> StreamMeta {
        match old {
            None => seen,
            Some(old) if seen.declared => old,
            Some(old) if old.declared => seen,
            Some(old) => old.merged(seen),
        }
    }
}

/// Whether `url` is one the sniffer ranks below the page's own videos: a
/// contextual list, a link outside the article body, a video of another
/// article's card, or an embed outside the article while some video is inside
/// it. Exactly the candidates [`final_candidates`] sorts behind the others, so
/// `meta` and this agree.
pub fn is_demoted(meta: &HashMap<String, StreamMeta>, url: &str) -> bool {
    let article_has_own = meta.values().any(|m| m.in_article == Some(true) && !m.contextual && !m.elsewhere);
    meta.get(url).is_some_and(|m| m.rank(article_has_own) > 0)
}

/// Whether a sniff found a real story video (P18.20): a candidate that is not
/// demoted and is not a plain link anchor (an `<a href>` to a platform page,
/// such as a promotional banner in the article column). An embedded player,
/// a `<video>`, or a network stream counts; an unnamed player page from an
/// iframe (P21.6a) does not. Without one, an article's Connatix editorial
/// embed gets the vendor pass.
fn has_story_video<'a>(meta: &HashMap<String, StreamMeta>, mut urls: impl Iterator<Item = &'a String>) -> bool {
    urls.any(|u| !is_demoted(meta, u) && !meta.get(u).is_some_and(|m| m.link || m.frame))
}

/// A sniff's outcome together with what the browser saw (plan P10.1). The
/// snapshot's page facts are only read when no stream was found.
pub struct Sniffed {
    pub media: Result<DiscoveredMedia>,
    pub snapshot: PageSnapshot,
    /// What the vendor pass came to (P18.20c); `NotNeeded` outside the
    /// normal extraction.
    pub vendor: VendorOutcome,
}

impl Sniffed {
    /// A sniff's outcome with no vendor pass behind it.
    pub fn new(media: Result<DiscoveredMedia>, snapshot: PageSnapshot) -> Self {
        Self { media, snapshot, vendor: VendorOutcome::NotNeeded }
    }
}

/// What the vendor pass (P18.20) came to for this extraction.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum VendorOutcome {
    /// No pass was due: a story video was found, the page has no editorial
    /// embed, or the first sniff failed. The 1.1.3 path.
    #[default]
    NotNeeded,
    /// The pass supplied the article's own video.
    Supplied,
    /// The pass ran, the page loaded, and the embed requested no media: the first sniff's result.
    NoEmbedMedia,
    /// The pass was (or may have been) needed and could not be done: the job goes to review (P18.20c).
    Unread(VendorStep),
}

/// Which step of the vendor pass could not be done.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VendorStep {
    /// The page's editorial embed ids could not be read (twice).
    EmbedCheck,
    /// The second look, with the vendor's player allowed, failed.
    SecondLook,
}

/// The first sniff's answer to "does the article have a Connatix editorial
/// embed?" (P18.20c). Only a sniff without a pass and without a story video asks.
enum EmbedCheck {
    NotAsked,
    Answered(Vec<String>),
    Failed,
}

/// Shared between the diagnostic run's listeners and its caller, so a run
/// cut short by its budget still hands back what it saw.
#[derive(Default)]
struct DiagState {
    net_log: std::sync::Mutex<NetworkLog>,
    diag: std::sync::Mutex<Diagnostic>,
    xml: std::sync::Mutex<Vec<RequestId>>,
    facts: std::sync::Mutex<DiagFacts>,
    main_doc: std::sync::Mutex<MainDoc>,
}

/// The page's own document: the first document request, and how it was answered.
#[derive(Default)]
struct MainDoc {
    frame_id: Option<chromiumoxide::cdp::browser_protocol::page::FrameId>,
    status: Option<i64>,
}

#[derive(Default)]
struct DiagFacts {
    facts: Option<Value>,
    final_url: Option<String>,
}

/// How a sniff looks at its page; the default is the normal one.
#[derive(Debug, Clone, Copy, Default)]
struct Look<'a> {
    /// A vendor pass (P18.20).
    pass: Option<&'a VendorPass>,
    /// The page is an unnamed player's own, opened for this article (P22.3).
    article: Option<&'a str>,
}

/// What the poll knows when it asks whether to go on ([`poll_may_stop`]).
#[derive(Debug, Clone, Copy, PartialEq)]
struct PollState {
    elapsed: Duration,
    /// A candidate of score 95 or more that is not demoted.
    strong: bool,
    /// One of 95 or more, but demoted (outside the article, a contextual list).
    strong_demoted: bool,
    /// The canonical address had its visit, or needs none.
    canonical_done: bool,
    /// The best candidate is a player inside the article, scored 40 or more.
    own_player: bool,
    /// Since the last new candidate or media request.
    quiet: Duration,
    /// A visible video element of the article still has no source, or the page
    /// did not say.
    empty_player: bool,
    /// A video ad was asked for: the file in the player may still be the ad.
    video_ads: bool,
}

/// Whether the poll has seen enough (P22.4). A strong candidate ends it after
/// 3 s, as always, unless it is demoted: the article's own video may still
/// come, until [`SETTLED_AFTER`]. A page whose best is the article's own file
/// player ends it once nothing has moved for [`SETTLED_QUIET`].
fn poll_may_stop(s: &PollState) -> bool {
    if s.strong && s.elapsed > Duration::from_secs(3) {
        return true;
    }
    let settled = s.canonical_done && s.own_player && s.quiet >= SETTLED_QUIET && !s.empty_player && !s.video_ads;
    s.elapsed >= SETTLED_AFTER && (s.strong_demoted || settled)
}

/// Whether the best of `list` is a player inside the article (rank 0) of score 40 or more.
fn best_is_own_player(list: &[(u32, String)], meta: &HashMap<String, StreamMeta>) -> bool {
    let (ranked, m) = final_candidates(list.to_vec(), meta);
    ranked.first().is_some_and(|(score, u)| {
        *score >= 40 && !is_demoted(&m, u) && m.get(u).is_some_and(|x| x.in_article == Some(true) && x.embedded && !x.frame)
    })
}

/// Whether a request is a player's at work: a manifest, a file or a segment.
fn is_media_request(url: &str, kind: Option<&ResourceType>) -> bool {
    let path = url.split(['?', '#']).next().unwrap_or("").to_ascii_lowercase();
    matches!(kind, Some(ResourceType::Media))
        || [".m3u8", ".mpd", ".mp4", ".m4s", ".m4v", ".m4a", ".ts", ".webm", ".mov", ".aac"].iter().any(|e| path.ends_with(e))
}

/// What the look at an unnamed player's own page found, as streams of that
/// player (P22.3): each marked `frame`, the player's page as their referer, no
/// cookies. Links and videos of other stories on it are not the player's.
/// `None`: nothing is left.
fn frame_only(m: DiscoveredMedia, frame_url: &str) -> Option<DiscoveredMedia> {
    let foreign = |u: &String| m.meta.get(u).is_some_and(|x| x.link || x.contextual || x.elsewhere || x.in_article == Some(false));
    let all_streams: Vec<String> = m.all_streams.iter().filter(|u| !foreign(u)).take(FRAME_STREAMS_MAX).cloned().collect();
    let primary_stream = all_streams.first()?.clone();
    let meta = all_streams.iter().map(|u| (u.clone(), StreamMeta { in_article: Some(true), frame: true, ..Default::default() })).collect();
    let frame_of = all_streams.iter().map(|u| (u.clone(), frame_url.to_string())).collect();
    let picture_only = m.players.picture_only.iter().filter(|u| all_streams.contains(u)).cloned().collect();
    let players = ArticlePlayers { video_ads: m.players.video_ads, picture_only, ..Default::default() };
    Some(DiscoveredMedia {
        primary_stream,
        all_streams,
        meta,
        user_agent: m.user_agent,
        referer: frame_url.to_string(),
        cookies: None,
        frame_of,
        players,
    })
}

/// What one DOM read said of the page's video elements (P22.3).
#[derive(Debug, Clone, Default, PartialEq)]
struct PageVideos {
    /// Visible, in the article, playing from a script (`blob:`).
    bare: usize,
    /// Visible, not in the article.
    outside: usize,
    /// Visible, in the article, with no source at all yet.
    empty: usize,
    /// See [`ArticlePlayers::alternatives`].
    alternatives: HashMap<String, String>,
    /// A video-ad script is in the markup.
    ads: bool,
    /// The unnamed player pages, in the order of the document, taken or not (P28.1).
    frames: Vec<String>,
}

/// The DOM script's count of the visible video elements. `None`: it gave none.
fn page_videos_in(items: &[Value]) -> Option<PageVideos> {
    let v = items.iter().find(|i| i.get("type").and_then(Value::as_str) == Some("page_videos"))?;
    let n = |k: &str| v.get(k).and_then(Value::as_u64).map(|n| n as usize);
    let texts = |v: &Value| -> Vec<String> { v.as_array().into_iter().flatten().filter_map(Value::as_str).map(str::to_string).collect() };
    let groups: Vec<Vec<String>> = v.get("sources").and_then(Value::as_array).into_iter().flatten().map(texts).collect();
    let firsts: HashSet<&String> = groups.iter().filter_map(|g| g.first()).collect();
    let mut alternatives = HashMap::new();
    for g in &groups {
        for u in g.iter().skip(1).filter(|u| !firsts.contains(u)) {
            alternatives.insert(u.clone(), g[0].clone());
        }
    }
    let ads = v.get("scripts").map(texts).unwrap_or_default().iter().any(|u| is_video_ad_address(u));
    let frames = items
        .iter()
        .filter(|i| i.get("type").and_then(Value::as_str) == Some("iframe_page"))
        .filter_map(|i| i.get("url").and_then(Value::as_str).map(str::to_string))
        .collect();
    Some(PageVideos { bare: n("bare")?, outside: n("outside")?, empty: n("empty")?, alternatives, ads, frames })
}

/// The player pages the article body holds ([`ArticlePlayers::frame_pages`]): those accepted as
/// candidates, in the order of the last read of the document; one that has left it comes after.
fn frame_pages(
    list: &[(u32, String)],
    meta: &HashMap<String, StreamMeta>,
    frame_of: &HashMap<String, String>,
    order: &[String],
) -> Vec<String> {
    let mut pages: Vec<String> =
        list.iter().map(|(_, u)| u).filter(|u| meta.get(*u).is_some_and(|m| m.frame) && !frame_of.contains_key(*u)).cloned().collect();
    pages.sort_by_key(|u| order.iter().position(|o| o == u).unwrap_or(usize::MAX));
    pages
}

/// Whether `url` is a video-ad library or a video ad's tag (P22.3): Google's
/// IMA, a VAST, VMAP or VPAID document, or a video request to Google's ad
/// servers. A display ad's request, on nearly every news page, is not.
fn is_video_ad_address(url: &str) -> bool {
    let Ok(u) = reqwest::Url::parse(url) else { return false };
    let host = u.host_str().unwrap_or("").to_ascii_lowercase();
    let under = |d: &str| host == d || host.ends_with(&format!(".{d}"));
    // `vast`, `vast4`, `xml_vast3`, `vmap1`, `vpaid`: the whole word.
    let tag = |s: &str| {
        let s = s.to_ascii_lowercase();
        let s = s.strip_prefix("xml_").unwrap_or(&s).trim_end_matches(|c: char| c.is_ascii_digit());
        matches!(s, "vast" | "vmap" | "vpaid")
    };
    let segments: Vec<String> = u.path_segments().into_iter().flatten().map(str::to_ascii_lowercase).collect();
    if under("imasdk.googleapis.com") || segments.iter().any(|s| s.starts_with("ima3") && s.ends_with(".js")) {
        return true;
    }
    if segments.iter().any(|s| tag(s.split('.').next().unwrap_or(""))) || u.query_pairs().any(|(_, v)| tag(&v)) {
        return true;
    }
    let file = segments.last().is_some_and(|s| [".mp4", ".webm", ".m3u8"].iter().any(|e| s.ends_with(e)));
    let asks_video = u.query_pairs().any(|(k, v)| (k == "ad_type" && v.to_ascii_lowercase().contains("video")) || (k == "env" && v == "vp"));
    (under("doubleclick.net") || under("googlesyndication.com")) && (file || asks_video)
}

/// The manifests the page's own document requested that nothing on the page
/// places (P22.3): a request of any frame inside it is not the article's player.
/// A master in the place of its renditions (P28.1) is one that they were.
fn unplaced_manifests(list: &[(u32, String)], meta: &HashMap<String, StreamMeta>, network: &[NetworkEntry], masters: &Masters) -> Vec<String> {
    let Some(page_frame) = network.iter().find(|e| e.resource_type.as_deref() == Some("Document")).and_then(|e| e.frame_id.as_ref()) else {
        return Vec::new();
    };
    let stood_for = |u: &str| masters.masters.iter().find(|(m, _)| m == u).map_or(&[][..], |(_, children)| children.as_slice());
    let manifest = |u: &str| {
        let path = u.split(['?', '#']).next().unwrap_or("").to_ascii_lowercase();
        path.ends_with(".m3u8") || path.ends_with(".mpd") || !stood_for(u).is_empty()
    };
    let unplaced = |u: &str| {
        meta.get(u).is_none_or(|m| m.in_article.is_none() && !m.embedded && !m.link && !m.contextual && !m.elsewhere && !m.declared && !m.frame)
    };
    list.iter()
        .map(|(_, u)| u)
        .filter(|u| manifest(u) && unplaced(u))
        .filter(|u| network.iter().any(|e| (e.url == **u || stood_for(u).contains(&e.url)) && e.frame_id.as_ref() == Some(page_frame)))
        .cloned()
        .collect()
}

/// The `src` of every iframe, cut at [`FRAME_SRC_MAX`]; `null` for more than 200. Fixed text.
const FRAME_SRCS_JS: &str = "(() => { const all = Array.from(document.querySelectorAll('iframe')); return all.length > 200 ? null : all.map(f => String(f.src || '').slice(0, 2048)); })()";
const FRAME_SRC_MAX: usize = 2048;

/// Whether two frame addresses are one, whatever their fragment.
fn same_frame(a: &str, b: &str) -> bool {
    let key = |u: &str| {
        let u = u.split('#').next().unwrap_or("");
        u.get(..FRAME_SRC_MAX).unwrap_or(u).to_string()
    };
    key(a) == key(b)
}

/// Which of the article's unnamed `players` the frame at `target_url` is (P28.2), so that what
/// it played is credited to the article: the player at its very address; else the one that was
/// sent on to it on its own host. That is known only when no iframe of the document asks for
/// that address (`iframe_srcs`; `None`: they could not be read), and when on that host one
/// player, one such frame and no other iframe are without their own: a second one may be a
/// sidebar's, whose video is another story's. `targets`: every frame's address.
fn player_of_target<'a>(target_url: &str, targets: &[String], players: &'a [String], iframe_srcs: Option<&[String]>) -> Option<&'a String> {
    if let Some(p) = players.iter().find(|p| same_frame(p, target_url)) {
        return Some(p);
    }
    let (srcs, host) = (iframe_srcs?, omni_core::urlnorm::player_host(target_url)?);
    let here = |u: &str| omni_core::urlnorm::player_host(u).as_ref() == Some(&host);
    let any = |list: &[String], u: &str| list.iter().any(|x| same_frame(x, u));
    let sent_on = |t: &str| !any(players, t) && !any(srcs, t);
    if !sent_on(target_url) || targets.iter().filter(|t| here(t) && sent_on(t)).count() != 1 {
        return None;
    }
    // An iframe that is no player of the article and is not where it was sent.
    if srcs.iter().any(|s| here(s) && !any(players, s) && !any(targets, s)) {
        return None;
    }
    let mut waiting = players.iter().filter(|p| here(p) && !any(targets, p));
    let player = waiting.next()?;
    waiting.next().is_none().then_some(player)
}

/// What the frames of one unnamed player asked for ([`FRAME_MEDIA_JS`]).
#[derive(Debug, Clone, Default, PartialEq)]
struct FrameAsked {
    /// Media addresses, manifests first (a file beside a manifest is as often a pre-roll).
    urls: Vec<String>,
    /// It asked for a video ad.
    ads: bool,
    /// Addresses that may be the master of its first `.m3u8` (P28.1), the likeliest first.
    hints: Vec<String>,
}

impl FrameAsked {
    /// A later answer: what it adds goes behind what is known.
    fn add(&mut self, later: FrameAsked) {
        self.ads |= later.ads;
        for (known, new) in [(&mut self.urls, later.urls), (&mut self.hints, later.hints)] {
            for u in new {
                if known.len() < 80 && !known.contains(&u) {
                    known.push(u);
                }
            }
        }
    }
}

/// A frame's answer to [`FRAME_MEDIA_JS`]: addresses, then an object with the hints.
fn frame_media(answer: &str) -> FrameAsked {
    let items: Vec<Value> = serde_json::from_str(answer).unwrap_or_default();
    let texts = |items: &[Value]| -> Vec<String> { items.iter().filter_map(Value::as_str).map(str::to_string).collect() };
    let mut urls = texts(&items);
    let ads = urls.iter().any(|u| is_video_ad_address(u));
    urls.retain(|u| StreamSniffer::score_stream_url(u) > 0);
    urls.sort_by_key(|u| std::cmp::Reverse(StreamSniffer::score_stream_url(u)));
    let mut hints = items.iter().find_map(|i| i.get("hints")).and_then(Value::as_array).map(|h| texts(h)).unwrap_or_default();
    hints.retain(|u| may_be_a_master(u));
    FrameAsked { urls, ads, hints }
}

/// Whether an address says nothing against being a playlist served without its extension (P28.1).
fn may_be_a_master(url: &str) -> bool {
    let path = url.split(['?', '#']).next().unwrap_or("").to_ascii_lowercase();
    let ext = path.rsplit('/').next().unwrap_or("").rsplit_once('.').map_or("", |(_, e)| e);
    !matches!(
        ext,
        "m3u8" | "mpd" | "mp4" | "m4s" | "m4a" | "m4v" | "ts" | "aac" | "mp3" | "webm" | "mov" | "vtt" | "srt" | "js" | "css" | "json" | "xml" | "html"
            | "png" | "jpg" | "jpeg" | "gif" | "webp" | "avif" | "svg" | "ico" | "woff" | "woff2" | "ttf"
    )
}

/// What the page's own document asked for that may be the master of its first `.m3u8` (P28.1):
/// what was answered as an HLS playlist (`answered`), else what its scripts asked for before it,
/// nearest first.
fn page_hints(answered: &[String], network: &[NetworkEntry]) -> Vec<String> {
    let said: Vec<String> = answered.iter().filter(|u| may_be_a_master(u)).cloned().collect();
    if !said.is_empty() {
        return said;
    }
    let Some(first) = network.iter().position(|e| crate::playlist::is_m3u8(&e.url)) else { return Vec::new() };
    let script = |e: &&NetworkEntry| e.resource_type.as_deref().is_some_and(|t| t.eq_ignore_ascii_case("xhr") || t.eq_ignore_ascii_case("fetch"));
    network[..first].iter().rev().filter(script).map(|e| e.url.clone()).filter(|u| may_be_a_master(u)).collect()
}

/// The HLS candidates by player (P28.1): the page's own first, then each unnamed player's.
fn playlist_groups(
    list: &[(u32, String)],
    frame_of: &HashMap<String, String>,
    frames: &HashMap<String, FrameAsked>,
    page_url: &str,
    hints: Vec<String>,
) -> Vec<Group> {
    let m3u8 = |u: &&String| crate::playlist::is_m3u8(u);
    let mut groups = vec![Group { referer: page_url.to_string(), page: true, hints, ..Default::default() }];
    for u in list.iter().map(|(_, u)| u).filter(m3u8) {
        let Some(player) = frame_of.get(u) else {
            groups[0].streams.push(u.clone());
            continue;
        };
        if let Some(g) = groups.iter_mut().find(|g| !g.page && g.referer == *player) {
            g.streams.push(u.clone());
            continue;
        }
        let asked = frames.get(player).cloned().unwrap_or_default();
        groups.push(Group {
            referer: player.clone(),
            page: false,
            streams: vec![u.clone()],
            hints: asked.hints,
            asked: asked.urls.iter().filter(m3u8).cloned().collect(),
        });
    }
    groups
}

/// Put each master in the place of the candidates it names (P28.1): where the first of them was,
/// with their best score, their placement and their player. Sound alone and header files go.
fn take_masters(
    found: &Masters,
    list: &mut Vec<(u32, String)>,
    meta: &mut HashMap<String, StreamMeta>,
    frame_of: &mut HashMap<String, String>,
) {
    for (master, children) in &found.masters {
        let theirs = |u: &String| u == master || children.contains(u);
        let Some(at) = list.iter().position(|(_, u)| theirs(u)) else { continue };
        let best = list.iter().filter(|(_, u)| theirs(u)).map(|(s, _)| *s).max().unwrap_or(0);
        let mut place = meta.get(master).copied();
        for child in children.iter().filter_map(|u| meta.get(u)) {
            place = Some(StreamMeta::merge_sighting(place, *child));
        }
        // A rendition known only from the network has no place, which ranks beside the article's own
        // videos: its master is ranked no lower than it was, whatever the master's element says.
        if place.is_some() && children.iter().any(|u| u != master && !meta.contains_key(u)) {
            place = Some(StreamMeta::merge_sighting(place, StreamMeta::default()));
        }
        for u in children {
            info!("StreamSniffer: {} is the master of {}", log_addr(master), log_addr(u));
        }
        let player = children.iter().find_map(|u| frame_of.get(u)).cloned();
        list[at] = (best, master.clone());
        let mut i = 0;
        list.retain(|(_, u)| {
            i += 1;
            i - 1 == at || !theirs(u)
        });
        for u in children {
            meta.remove(u);
            frame_of.remove(u);
        }
        if let Some(m) = place {
            meta.insert(master.clone(), m);
        }
        if let Some(p) = player {
            frame_of.insert(master.clone(), p);
        }
    }
    for u in found.audio.iter().chain(&found.headers).filter(|u| list.iter().any(|(_, x)| x == *u)).cloned().collect::<Vec<_>>() {
        info!("StreamSniffer: {} is only a player's sound or a stream's header; not taken", log_addr(&u));
        list.retain(|(_, x)| *x != u);
        meta.remove(&u);
        frame_of.remove(&u);
    }
}

/// StreamSniffer uses headless Chrome via CDP to navigate complex news websites,
/// bypass cookie consent banners, detect embedded platform players (Twitter/X, Glomex,
/// YouTube, Dailymotion, the Daily Mail player, TikTok, Telegram posts), filter out ad
/// networks via UnifiedAdBlocker (HaGeZi + Greek), trigger programmatic lazy hydration,
/// and extract broadcast-grade video streams. The file a page declares as its video
/// (JSON-LD, `og:video`) stands in for the smaller rendition its player plays (P21.7).
/// An unnamed player of another site in the article body (an iframe no rule knows) is
/// handed to yt-dlp as the last resort, only when the page has no video of its own (P21.6a).
pub struct StreamSniffer;

/// The context [`StreamSniffer::self_test`] puts on a browser that would not start (P2.13).
pub const SANDBOXED_LAUNCH_FAILED: &str = "sandboxed launch failed";

/// An address as the log may show it: host and path, never the query or fragment
/// (a media address often carries a token there).
pub fn log_addr(url: &str) -> String {
    let full = if url.starts_with("//") { format!("https:{url}") } else { url.to_string() };
    match reqwest::Url::parse(&full) {
        Ok(u) => format!("{}{}", u.host_str().unwrap_or("?"), u.path()),
        Err(_) => "(not an address)".to_string(),
    }
}

/// `Target.sendMessageToTarget`: no typed wrapper in the CDP bindings, and the
/// only way to reach a frame that lives in another process from here.
#[derive(Serialize)]
struct SendMessageToTarget {
    #[serde(rename = "sessionId")]
    session_id: String,
    message: String,
}

impl chromiumoxide::Method for SendMessageToTarget {
    fn identifier(&self) -> chromiumoxide::types::MethodId {
        "Target.sendMessageToTarget".into()
    }
}

impl chromiumoxide::Command for SendMessageToTarget {
    type Response = Value;
}

/// `Network.setBlockedURLs` with the `*` wildcards of the ad blocker. The CDP
/// bindings only know `urlPatterns` since 0.9 (P24.3), another pattern
/// language, which our patterns (`*/vpaid*`) are not written in.
#[derive(Serialize)]
struct SetBlockedUrls {
    urls: Vec<String>,
}

impl chromiumoxide::Method for SetBlockedUrls {
    fn identifier(&self) -> chromiumoxide::types::MethodId {
        "Network.setBlockedURLs".into()
    }
}

impl chromiumoxide::Command for SetBlockedUrls {
    type Response = Value;
}

impl StreamSniffer {
    /// Determines whether a URL belongs to known ad networks, trackers, or non-media assets.
    pub fn is_ad_or_tracking(url: &str) -> bool {
        UnifiedAdBlocker::global().is_blocked(url)
    }

    /// Evaluates candidate stream URL and assigns a priority score (0-100).
    /// Higher scores represent higher broadcast quality and reliability.
    pub fn score_stream_url(url: &str) -> u32 {
        if Self::is_ad_or_tracking(url) {
            return 0;
        }
        Self::score_media_shape(url)
    }

    /// A candidate's score in a sniff: inside a vendor pass (P18.20) the
    /// pass's own media is scored by its shape alone (the blocker would give
    /// it 0), a larger rendition first; everything else as always.
    fn score_candidate(url: &str, pass: Option<&VendorPass>) -> u32 {
        if pass.is_some_and(|p| p.allows(url)) {
            let shape = Self::score_media_shape(url);
            if shape == 40 {
                shape + vendor::rendition_bonus(url)
            } else {
                shape
            }
        } else {
            Self::score_stream_url(url)
        }
    }

    /// The score by what the address looks like, the blocker not asked.
    fn score_media_shape(url: &str) -> u32 {
        let lower = url.to_lowercase();
        let url_path = lower.split('?').next().unwrap_or("");

        // Highest priority: HLS (.m3u8) adaptive stream in URL path
        if url_path.contains(".m3u8") {
            return 100;
        }

        // MPEG-DASH (.mpd) stream in URL path
        if url_path.contains(".mpd") {
            return 90;
        }

        // Dedicated video CDNs
        if lower.contains("video.twimg.com") {
            return 85;
        }

        if lower.contains("glomex") && (url_path.contains(".mp4") || url_path.contains(".m3u8")) {
            return 80;
        }

        // Generic direct MP4 stream in URL path (lower priority to avoid interstitial ad video clips)
        if url_path.contains(".mp4") {
            return 40;
        }

        // Fallback for manifest in query parameters (only if not an analytics beacon)
        if lower.contains(".m3u8") {
            return 30;
        }

        0
    }

    /// Launch the browser and find the video on a built-in test page (an X
    /// post as portals embed it; nothing is fetched from the network).
    /// Returns the browser's own version string ("Chrome/141.0.7390.55").
    ///
    /// This is the daily "does the browser still work?" check (plan P6.7):
    /// a Chrome/Edge update that the browser library no longer understands
    /// otherwise shows up as news-article jobs failing one by one. A browser that does not
    /// start at all (with its sandbox, P2.13) carries [`SANDBOXED_LAUNCH_FAILED`] in the chain.
    pub async fn self_test() -> Result<String> {
        const PAGE: &str = "data:text/html;charset=utf-8,%3C!doctype%20html%3E%3Cmeta%20charset%3Dutf-8%3E\
            %3Ch1%3EOmniDownloader%20self-test%3C%2Fh1%3E%3Cblockquote%20class%3D%22twitter-tweet%22%3E\
            %3Ca%20href%3D%22https%3A%2F%2Fx.com%2FSelfTest%2Fstatus%2F1900000000000000042%22%3Epost%3C%2Fa%3E\
            %3C%2Fblockquote%3E";
        const EXPECTED: &str = "https://x.com/SelfTest/status/1900000000000000042";

        let mut session = HeadlessBrowserManager::launch().await.context(SANDBOXED_LAUNCH_FAILED)?;
        let version = session
            .browser
            .version()
            .await
            .map(|v| v.product.replace("HeadlessChrome", "Chrome"))
            .unwrap_or_else(|_| "unknown version".into());
        // The `browser` line names the browser in use and says when it is a fallback (P18.7).
        let version = format!("{version} ({})", session.in_use().describe());
        let result = Self::sniff(&session.browser, PAGE, 10).await.media;
        session.shutdown().await;
        let media = result.context("the browser could not read its test page")?;
        if !media.all_streams.iter().any(|u| u == EXPECTED) {
            anyhow::bail!("the browser opened its test page but did not find the video on it");
        }
        Ok(version)
    }

    /// Full media extraction pipeline returning primary stream, all discovered streams,
    /// active cookies, User-Agent, and Referer.
    pub async fn extract_media_bundle(target_url: &str, timeout_secs: u64) -> Result<DiscoveredMedia> {
        Self::extract_with_evidence(target_url, timeout_secs).await.media
    }

    /// The same extraction, also returning what the browser saw.
    pub async fn extract_with_evidence(target_url: &str, timeout_secs: u64) -> Sniffed {
        info!("StreamSniffer: Starting browser extraction for {}", log_addr(target_url));

        let mut session = match HeadlessBrowserManager::launch_guarded_by(tokio::time::Instant::now() + crate::browser::SLOT_WAIT).await {
            Ok(s) => s,
            Err(e) => return Sniffed::new(Err(e), PageSnapshot::new(target_url)),
        };
        let result = Self::sniff_with_vendor_pass(&session.browser, target_url, timeout_secs).await;
        session.shutdown().await;
        result
    }

    /// The same extraction within `budget_secs` that also covers the wait for
    /// a free browser (P17.18): a caller that stops waiting at its budget (the
    /// repair ladder, the Test URL dry run) gets no run that waits minutes for
    /// a slot and then reads the page for nobody. As with `diagnose`, the
    /// launch itself is not counted.
    pub async fn extract_within(target_url: &str, budget_secs: u64) -> Sniffed {
        info!("StreamSniffer: Starting browser extraction for {}", log_addr(target_url));
        let slot_by = tokio::time::Instant::now() + Duration::from_secs(budget_secs);
        let mut session = match HeadlessBrowserManager::launch_guarded_by(slot_by).await {
            Ok(s) => s,
            Err(e) => return Sniffed::new(Err(e), PageSnapshot::new(target_url)),
        };
        let secs = sniff_secs_after_wait(budget_secs, session.slot_wait());
        let result = Self::sniff(&session.browser, target_url, secs).await;
        session.shutdown().await;
        result
    }

    /// A second, instrumented look at a page the normal sniff got nothing
    /// from (plan P10.2): the page is opened with recorders for Media Source
    /// and DRM requests in place before its own scripts run, every player is
    /// scrolled into view and started muted, and what the page then shows is
    /// read. Never used by the normal sniff. It blocks the same ad patterns as
    /// the normal sniff and accepts a cookie-consent dialog in any frame
    /// (twice, inside the settle); beyond that the page is only observed
    /// (P17.17).
    ///
    /// Bounded by `budget_secs`; on a timeout or a launch failure it returns
    /// what it has (possibly nothing) rather than an error.
    pub async fn diagnose(target_url: &str, budget_secs: u64) -> (PageSnapshot, Diagnostic) {
        // A wait for a free browser counts against the budget (P17.18).
        let slot_by = tokio::time::Instant::now() + Duration::from_secs(budget_secs);
        Self::diagnose_with(HeadlessBrowserManager::launch_guarded_by(slot_by).await, target_url, budget_secs, &[]).await
    }

    /// `diagnose` that also performs a recipe's live actions (click, wait,
    /// scroll) after the normal settle, on this one page load (P10.11c).
    /// Downloads are denied for the run. The result is `complete` only when
    /// every click and scroll found its element and the page stayed the page
    /// asked for. Cut at `min(budget_secs, 40)` seconds.
    pub async fn diagnose_live(target_url: &str, budget_secs: u64, actions: &[LiveAction]) -> (PageSnapshot, Diagnostic) {
        let slot_by = tokio::time::Instant::now() + Duration::from_secs(budget_secs.min(LIVE_RUN_CAP_SECS));
        Self::diagnose_with(HeadlessBrowserManager::launch_guarded_by(slot_by).await, target_url, budget_secs, actions).await
    }

    /// `diagnose` on an already attempted launch (a failed one is a run that
    /// saw nothing, never a clean page).
    async fn diagnose_with(
        launched: Result<crate::browser::BrowserSession>,
        target_url: &str,
        budget_secs: u64,
        actions: &[LiveAction],
    ) -> (PageSnapshot, Diagnostic) {
        let host = reqwest::Url::parse(target_url).ok().and_then(|u| u.host_str().map(str::to_string)).unwrap_or_default();
        let mut snapshot = PageSnapshot::new(target_url);
        let mut session = match launched {
            Ok(s) => s,
            Err(e) => {
                warn!("StreamSniffer: diagnostic run for {host} could not start the browser: {e:#}");
                return (snapshot, Diagnostic::default());
            }
        };
        let state = Arc::new(DiagState::default());
        let budget_secs = if actions.is_empty() { budget_secs } else { budget_secs.min(LIVE_RUN_CAP_SECS) };
        let run = Self::diagnose_page(&session.browser, target_url, &state, actions);
        // The wait for a free browser was part of the budget; the launch is not.
        let limit = Duration::from_secs(budget_secs).saturating_sub(session.slot_wait());
        if tokio::time::timeout(limit, run).await.is_err() {
            warn!("StreamSniffer: diagnostic run for {host} hit its {budget_secs} s budget");
        }
        session.shutdown().await;

        if let Ok(log) = state.net_log.lock() {
            snapshot.network = log.entries();
        }
        if let Ok(mut f) = state.facts.lock() {
            snapshot.final_url = f.final_url.take();
            if let Some(v) = f.facts.take() {
                snapshot.apply_page_facts(&v);
            }
        }
        let mut diag = state.diag.lock().map(|d| d.clone()).unwrap_or_default();
        for a in &diag.ad_media {
            snapshot.push_ad_media(a);
        }
        let main_ok = state.main_doc.lock().is_ok_and(|m| m.status.is_some_and(|s| (200..300).contains(&s)));
        // A page that ended up somewhere else (a login, a consent wall) was
        // not the one asked for.
        diag.complete = crate::evidence::run_was_complete(main_ok, &snapshot, target_url);
        if !actions.is_empty() {
            diag.live_page_ok = diag.complete;
            diag.complete = diag.complete && live_outcomes_ok(actions, &diag.live_actions);
        }
        (snapshot, diag)
    }

    async fn diagnose_page(browser: &Browser, target_url: &str, state: &Arc<DiagState>, actions: &[LiveAction]) {
        let page = match browser.new_page("about:blank").await {
            Ok(p) => p,
            Err(e) => return warn!("StreamSniffer: diagnostic run could not open a page: {e}"),
        };
        let _ = page.execute(SetBlockedUrls { urls: blocked_patterns_for(target_url) }).await;

        if let Ok(mut events) = page.event_listener::<EventRequestWillBeSent>().await {
            let st = state.clone();
            tokio::spawn(async move {
                while let Some(event) = events.next().await {
                    if let Ok(mut log) = st.net_log.lock() {
                        log.on_request(
                            event.request_id.inner(),
                            NetworkEntry {
                                url: event.request.url.clone(),
                                method: Some(event.request.method.clone()),
                                status: None,
                                mime: None,
                                resource_type: event.r#type.as_ref().map(|t| format!("{:?}", t)),
                                frame_id: event.frame_id.as_ref().map(|f| f.inner().clone()),
                            },
                        );
                    }
                }
            });
        }
        if let Ok(mut events) = page.event_listener::<EventResponseReceived>().await {
            let st = state.clone();
            tokio::spawn(async move {
                while let Some(event) = events.next().await {
                    let mime = event.response.mime_type.clone();
                    if let Ok(mut log) = st.net_log.lock() {
                        log.on_response(
                            event.request_id.inner(),
                            event.response.status,
                            Some(mime.clone()),
                            Some(format!("{:?}", event.r#type)),
                        );
                    }
                    // The first document answered in the page's main frame.
                    if matches!(event.r#type, ResourceType::Document) {
                        if let Ok(mut m) = st.main_doc.lock() {
                            let ours = m.frame_id.is_none() || m.frame_id.as_ref() == event.frame_id.as_ref();
                            if m.status.is_none() && ours {
                                m.status = Some(event.response.status);
                            }
                        }
                    }
                    if vast_candidate(&mime, &format!("{:?}", event.r#type)) {
                        if let Ok(mut x) = st.xml.lock() {
                            if x.len() < 16 {
                                x.push(event.request_id.clone());
                            }
                        }
                    }
                }
            });
        }
        if let Ok(mut events) = page.event_listener::<EventConsoleApiCalled>().await {
            let st = state.clone();
            tokio::spawn(async move {
                while let Some(event) = events.next().await {
                    let first = event.args.first().and_then(|a| a.value.as_ref()).and_then(Value::as_str);
                    if first != Some("__omni_diag") {
                        continue;
                    }
                    if let Some(rec) = event.args.get(1).and_then(|a| a.value.as_ref()).and_then(Value::as_str) {
                        if let Ok(mut d) = st.diag.lock() {
                            d.record(rec);
                        }
                    }
                }
            });
        }

        if let Err(e) = page.execute(AddScriptToEvaluateOnNewDocumentParams::new(DIAG_JS)).await {
            warn!("StreamSniffer: diagnostic recorders could not be installed: {e}");
        }

        let main_frame = page.mainframe().await.ok().flatten();
        if let Ok(mut m) = state.main_doc.lock() {
            m.frame_id = main_frame;
        }

        if !actions.is_empty() {
            // A click must never save a file onto this machine.
            let denied = match SetDownloadBehaviorParams::builder().behavior(SetDownloadBehaviorBehavior::Deny).build() {
                Ok(p) => browser.execute(p).await.is_ok(),
                Err(_) => false,
            };
            if !denied {
                warn!("StreamSniffer: live actions refused, downloads could not be denied");
                if let Ok(mut d) = state.diag.lock() {
                    d.live_actions.push("refused".to_string());
                }
                return;
            }
        }

        let started = tokio::time::Instant::now();
        let settle = Duration::from_secs(15);
        let settle_end = started + settle;
        // The load may never finish on a page with a live player; the wait
        // below is what bounds it.
        let _ = tokio::time::timeout(settle, page.goto(target_url)).await;
        let loaded_at = tokio::time::Instant::now();
        tokio::time::sleep(Duration::from_millis(1500)).await;
        // Consent as the normal sniff gives it: the top document and every frame,
        // because Sourcepoint and Quantcast dialogs live in an iframe (P17.17).
        let _ = tokio::time::timeout(CONSENT_ROUND_LIMIT, Self::consent_all_frames(browser, &page)).await;

        let _ = page.evaluate(LAZY_SCROLL_KEEP_JS).await;

        // A second round for a dialog that renders late, only inside the settle.
        let second = tokio::time::Instant::now().max(loaded_at + DIAG_SECOND_CONSENT_AFTER);
        if second + CONSENT_ROUND_MIN <= settle_end {
            tokio::time::sleep_until(second).await;
            let _ = tokio::time::timeout_at(settle_end.min(second + CONSENT_ROUND_LIMIT), Self::consent_all_frames(browser, &page)).await;
        }
        tokio::time::sleep_until(settle_end).await;

        if !actions.is_empty() {
            // A fixed read, no selector involved: is the page still loading?
            let ready = tokio::time::timeout(Duration::from_secs(3), page.evaluate("document.readyState")).await;
            let ready = ready.ok().and_then(|r| r.ok()).and_then(|e| e.value().and_then(Value::as_str).map(str::to_string));
            if let Ok(mut d) = state.diag.lock() {
                d.live_ready_before = ready.as_deref().is_some_and(|s| s != "loading");
            }
            Self::run_live_actions(&page, actions, state).await;
            // What the actions started needs a moment to show.
            tokio::time::sleep(Duration::from_secs(3)).await;
        }

        if let Ok(Ok(eval)) = tokio::time::timeout(Duration::from_secs(3), page.evaluate(PAGE_FACTS_JS)).await {
            if let Ok(mut f) = state.facts.lock() {
                f.facts = eval.value().cloned();
            }
        }
        let final_url = page.url().await.ok().flatten();
        if let Ok(mut f) = state.facts.lock() {
            f.final_url = final_url;
        }

        // Ad servers' VAST replies name the ad's own media files, which must
        // not be mistaken for the page's video. Best effort.
        let ids: Vec<_> = state.xml.lock().map(|x| x.clone()).unwrap_or_default();
        for id in ids {
            let body = tokio::time::timeout(Duration::from_secs(2), page.execute(GetResponseBodyParams::new(id))).await;
            if let Ok(Ok(resp)) = body {
                if !resp.result.base64_encoded && resp.result.body.len() <= 65536 {
                    let files = vast_media_files(&resp.result.body);
                    if let Ok(mut d) = state.diag.lock() {
                        for f in files {
                            if d.ad_media.len() < 64 && !d.ad_media.contains(&f) {
                                d.ad_media.push(f);
                            }
                        }
                    }
                }
            }
        }
    }

    /// Run a recipe's live actions in order, recording one outcome each.
    /// Selectors go to the page only as call arguments to the fixed functions.
    async fn run_live_actions(page: &chromiumoxide::Page, actions: &[LiveAction], state: &Arc<DiagState>) {
        let note = |s: &str| {
            if let Ok(mut d) = state.diag.lock() {
                d.live_actions.push(s.to_string());
            }
        };
        for (i, action) in actions.iter().enumerate() {
            if i >= LIVE_MAX_ACTIONS {
                note("skipped");
                continue;
            }
            let outcome = match action {
                LiveAction::Wait(ms) => {
                    tokio::time::sleep(Duration::from_millis((*ms).min(LIVE_MAX_WAIT_MS) as u64)).await;
                    "waited".to_string()
                }
                LiveAction::Click(css) => Self::call_on_document(page, CLICK_FN, css).await,
                LiveAction::ScrollTo(css) => Self::call_on_document(page, SCROLL_FN, css).await,
            };
            debug!(step = i, outcome = %outcome, "live action");
            note(&outcome);
        }
    }

    /// Call one of the fixed functions with `css` as its only argument, on the
    /// page's current `document` object. Returns the function's answer, or
    /// "error" / "timeout" when the call itself failed.
    async fn call_on_document(page: &chromiumoxide::Page, function: &'static str, css: &str) -> String {
        let call = async {
            let doc = EvaluateParams::builder().expression("document").build().ok()?;
            let doc = page.execute(doc).await.ok()?;
            let object_id = doc.result.result.object_id.clone()?;
            let arg = CallArgument::builder().value(Value::String(css.to_string())).build();
            let params = CallFunctionOnParams::builder()
                .function_declaration(function)
                .object_id(object_id)
                .argument(arg)
                .return_by_value(true)
                .user_gesture(true)
                .build()
                .ok()?;
            let out = page.execute(params).await.ok()?;
            out.result.result.value.as_ref().and_then(Value::as_str).map(str::to_string)
        };
        match tokio::time::timeout(Duration::from_secs(3), call).await {
            Ok(Some(s)) if matches!(s.as_str(), "clicked" | "scrolled" | "missing" | "error") => s,
            Ok(_) => "error".to_string(),
            Err(_) => "timeout".to_string(),
        }
    }

    async fn sniff(browser: &Browser, target_url: &str, timeout_secs: u64) -> Sniffed {
        Self::sniff_within(browser, target_url, timeout_secs, SNIFF_OVERRUN, Look::default(), &mut EmbedCheck::NotAsked).await
    }

    /// The page of an unnamed player in `article`, opened by itself with the
    /// article as referer (P22.3): yt-dlp could not read it and its frame in
    /// the article asked for no stream. Cut at `secs` plus [`FRAME_OVERRUN`].
    /// Every stream found is marked `frame`, so it waits for MCR like any
    /// video of an unknown player. The article's cookies are not sent.
    pub async fn extract_frame(frame_url: &str, article: &str, secs: u64) -> Sniffed {
        if !frame_page_ok(frame_url, article) {
            return Sniffed::new(Err(BrowserError::NoStreamFound(log_addr(frame_url)).into()), PageSnapshot::new(frame_url));
        }
        info!("StreamSniffer: opening the article's player page {}", log_addr(frame_url));
        let mut session = match HeadlessBrowserManager::launch_guarded_by(tokio::time::Instant::now() + FRAME_SLOT_WAIT).await {
            Ok(s) => s,
            Err(e) => return Sniffed::new(Err(e), PageSnapshot::new(frame_url)),
        };
        let look = Look { article: Some(article), ..Default::default() };
        let mut out = Self::sniff_within(&session.browser, frame_url, secs, FRAME_OVERRUN, look, &mut EmbedCheck::NotAsked).await;
        session.shutdown().await;
        let found = out.media.and_then(|m| frame_only(m, frame_url).ok_or_else(|| BrowserError::NoStreamFound(log_addr(frame_url)).into()));
        out.media = found;
        out
    }

    /// The normal extraction's sniff (P18.20): the usual sniff first; when it
    /// found no story video (nothing that is not demoted, or only plain link
    /// anchors: [`has_story_video`]) and the article has
    /// a Connatix editorial embed, one more sniff in the same browser with
    /// only the Connatix CDP pattern lifted, which may take only that embed's
    /// own media. The second gives only that media ([`pick_pass`]); without
    /// it the first is returned unchanged. Not used by the repair ladder.
    /// Reached through `extract_with_evidence`: the worker's job sniff, the
    /// `browser-test` command, the benchmark and the self-check. The flow and
    /// its retries are in [`vendor_pass_flow`] (P18.20c).
    async fn sniff_with_vendor_pass(browser: &Browser, target_url: &str, timeout_secs: u64) -> Sniffed {
        let mut check = EmbedCheck::NotAsked;
        let first = Self::sniff_within(browser, target_url, timeout_secs, SNIFF_OVERRUN, Look::default(), &mut check).await;
        vendor_pass_flow(first, check, target_url, |pass| async move {
            let look = Look { pass: Some(&pass), ..Default::default() };
            Self::sniff_within(browser, target_url, timeout_secs, SNIFF_OVERRUN, look, &mut EmbedCheck::NotAsked).await
        })
        .await
    }

    /// The page's Connatix editorial embed ids (P18.20), read-only and fixed
    /// text, asked once more after a short pause when the page does not
    /// answer (P18.20c). `None`: both attempts failed.
    async fn read_connatix_ids(page: &chromiumoxide::Page, target_url: &str) -> Option<Vec<String>> {
        ask_twice(
            |n| async move {
                match tokio::time::timeout(PAGE_CALL_LIMIT, page.evaluate(CONNATIX_EMBEDS_JS)).await {
                    Ok(Ok(eval)) => Some(eval.value().map(vendor::connatix_ids).unwrap_or_default()),
                    _ => {
                        warn!("StreamSniffer: the Connatix embed check did not answer on {} (attempt {n} of 2)", log_addr(target_url));
                        None
                    }
                }
            },
            Duration::from_millis(300),
        )
        .await
    }

    /// `sniff` cut at `timeout_secs + overrun` whatever the page does (P17.16).
    /// A cut run returns `BrowserError::Timeout` and keeps what the browser saw
    /// on the network; what it had found is dropped. `look` may be a vendor pass
    /// (P18.20) or a player's own page; `embed_check` receives the answer to the page's editorial
    /// embed check when the run without a pass found no story video.
    async fn sniff_within(
        browser: &Browser,
        target_url: &str,
        timeout_secs: u64,
        overrun: Duration,
        look: Look<'_>,
        embed_check: &mut EmbedCheck,
    ) -> Sniffed {
        let mut snapshot = PageSnapshot::new(target_url);
        // Passive record of what the page requested and got back (P10.1); it
        // lives out here so a cut run still hands it back.
        let net_log = Arc::new(std::sync::Mutex::new(NetworkLog::default()));
        let limit = Duration::from_secs(timeout_secs) + overrun;
        let run = Self::sniff_page(browser, target_url, timeout_secs, &mut snapshot, net_log.clone(), look, embed_check);
        let cut = tokio::time::timeout(limit, run).await;
        let media = match cut {
            Ok(media) => media,
            Err(_) => {
                // Never a raw address in the log (HANDOFF §4.11).
                warn!("StreamSniffer: the sniff of {} was cut at {} s", log_addr(target_url), limit.as_secs());
                if let Ok(log) = net_log.lock() {
                    snapshot.network = log.entries();
                }
                Err(BrowserError::Timeout(log_addr(target_url)).into())
            }
        };
        Sniffed::new(media, snapshot)
    }

    async fn sniff_page(
        browser: &Browser,
        target_url: &str,
        timeout_secs: u64,
        snapshot: &mut PageSnapshot,
        net_log: Arc<std::sync::Mutex<NetworkLog>>,
        look: Look<'_>,
        embed_check: &mut EmbedCheck,
    ) -> Result<DiscoveredMedia> {
        let opened = std::time::Instant::now();
        let pass = look.pass;
        // Open blank, install the blocker and every listener, and only then navigate: a
        // player that fetches its playlist the instant the page starts loading is otherwise missed.
        let page = browser
            .new_page("about:blank")
            .await
            .map_err(|e| anyhow!("Failed opening page: {}", e))?;

        // 1. Injected CDP Hardware Ad-Blocking: Instruct Chrome to drop ad sockets immediately
        // Never a pattern that matches the page itself: a path with "vast" in it is an article.
        // A vendor pass (P18.20) lifts only that vendor's own pattern; every other one stays.
        let blocked_patterns = vendor::lift_patterns(blocked_patterns_for(target_url), pass);
        let _ = page.execute(SetBlockedUrls { urls: blocked_patterns }).await;

        // Thread-safe list of discovered stream candidates: (score, url)
        let candidates = Arc::new(Mutex::new(Vec::<(u32, String)>::new()));
        let candidates_clone = candidates.clone();
        // Where the page put the streams its DOM named (P3.14), by address.
        let dom_meta = Arc::new(Mutex::new(HashMap::<String, StreamMeta>::new()));
        let stop_flag = Arc::new(AtomicBool::new(false));
        let stop_flag_clone = stop_flag.clone();

        // 2. Register CDP Network request listener
        let mut request_events = page
            .event_listener::<EventRequestWillBeSent>()
            .await
            .map_err(|e| anyhow!("Failed registering network request listener: {}", e))?;

        // Passive record of what the page requested and got back (P10.1): `net_log`, made by the caller.
        let net_log_req = net_log.clone();
        let stop_flag_resp = stop_flag.clone();
        // Where the page was answered with an HLS playlist, whatever the address looks like (P28.1).
        let hls_answers = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        if let Ok(mut response_events) = page.event_listener::<EventResponseReceived>().await {
            let net_log_resp = net_log.clone();
            let hls_answers_resp = hls_answers.clone();
            tokio::spawn(async move {
                while let Some(event) = response_events.next().await {
                    if stop_flag_resp.load(Ordering::Relaxed) {
                        break;
                    }
                    if event.response.mime_type.to_ascii_lowercase().contains("mpegurl") && event.response.url.len() <= 2048 {
                        if let Ok(mut l) = hls_answers_resp.lock() {
                            if l.len() < 40 && !l.contains(&event.response.url) {
                                l.push(event.response.url.clone());
                            }
                        }
                    }
                    if let Ok(mut log) = net_log_resp.lock() {
                        log.on_response(
                            event.request_id.inner(),
                            event.response.status,
                            Some(event.response.mime_type.clone()),
                            Some(format!("{:?}", event.r#type)),
                        );
                    }
                }
            });
        }

        let pass_owned: Option<VendorPass> = pass.cloned();
        // A video-ad library or tag was asked for, blocked or not (P22.3).
        let ads_asked = Arc::new(AtomicBool::new(false));
        let ads_asked_req = ads_asked.clone();
        // The last media request, for the settled poll (P22.4).
        let last_media = Arc::new(std::sync::Mutex::new(std::time::Instant::now()));
        let last_media_req = last_media.clone();
        tokio::spawn(async move {
            while let Some(event) = request_events.next().await {
                if stop_flag_clone.load(Ordering::Relaxed) {
                    break;
                }
                if let Ok(mut log) = net_log_req.lock() {
                    log.on_request(
                        event.request_id.inner(),
                        NetworkEntry {
                            url: event.request.url.clone(),
                            method: Some(event.request.method.clone()),
                            status: None,
                            mime: None,
                            resource_type: event.r#type.as_ref().map(|t| format!("{:?}", t)),
                            frame_id: event.frame_id.as_ref().map(|f| f.inner().clone()),
                        },
                    );
                }
                let req_url = event.request.url.clone();
                // Never the page's own address: an article may be about a "vast" anything.
                if !matches!(event.r#type, Some(ResourceType::Document)) && is_video_ad_address(&req_url) {
                    ads_asked_req.store(true, Ordering::Relaxed);
                }
                if is_media_request(&req_url, event.r#type.as_ref()) {
                    *last_media_req.lock().unwrap_or_else(|p| p.into_inner()) = std::time::Instant::now();
                }
                let score = Self::score_candidate(&req_url, pass_owned.as_ref());

                if score > 0 {
                    info!(
                        "StreamSniffer: Discovered candidate (score: {}): {}",
                        score, log_addr(&req_url)
                    );
                    let mut list = candidates_clone.lock().await;
                    if !list.iter().any(|(_, u)| u == &req_url) {
                        list.push((score, req_url));
                    }
                }
            }
        });

        // Navigate now that everything is listening. The load may never finish on a page with a
        // live player; the polling below is what bounds it.
        let mut navigate = NavigateParams::new(target_url);
        navigate.referrer = look.article.map(str::to_string);
        if let Ok(Err(e)) = tokio::time::timeout(Duration::from_secs(15), page.goto(navigate)).await {
            return Err(anyhow!("Failed opening page: {}", e));
        }

        // 3. Initial wait for page scripts and DOM initialization
        let loaded_at = std::time::Instant::now();
        tokio::time::sleep(Duration::from_millis(500)).await;

        // 4. Bypass Cookie Consent (OneTrust, Didomi, Quantcast, Sourcepoint, Google Funding Choices,
        // Greek portals) in the top document and in every frame; a second round at ~3 s is in the poll loop.
        let _ = tokio::time::timeout(CONSENT_ROUND_LIMIT, Self::consent_all_frames(browser, &page)).await;
        let mut second_consent_done = false;

        // 5. Programmatic Lazy-Scroll (Operational Protocol from PDF Benchmark)
        // Brings each player-like element into view, which fires IntersectionObserver callbacks
        // (Iefimerida, Gazzetta, News247), then starts every video muted.
        // Every script run in the page is bounded: a page whose thread is busy never answers (P17.16).
        let _ = tokio::time::timeout(LAZY_SCROLL_LIMIT, page.evaluate(LAZY_SCROLL_JS)).await;

        // 6. Inspect DOM for Embedded Media Platforms (Twitter/X, Glomex, YouTube, Dailymotion,
        // the Daily Mail player, TikTok, Telegram posts, Inline Script HLS, the page's declared video,
        // an unnamed player iframe in the article body as the last resort)
        let dom_embed_js = r#"
            (() => {
                const found = [];

                // Where an element sits (P3.14). Walking up from the element to
                // the nearest article container: an explicit outside marker
                // (aside, nav, footer, a navigation/complementary role, a
                // comment, a class or id token naming a related/recommended/
                // sidebar/trending/most-read widget) met on the way makes it
                // false; the container reached without one makes it true.
                // Markers above the container (a layout wrapper called
                // "with-sidebar") do not count. With no container at all it is
                // false only if a marker is on the path, else null (the page
                // does not say). A fixed script; only markup structure is
                // read, nothing from it is run or spliced.
                const BUILDER_SEL = '.elementor-widget-theme-post-content, .wp-block-post-content, .et_pb_post_content, .td-post-content, .tdb_single_content, .brxe-post-content, .fl-post-content';
                const ARTICLE_SEL = 'article, [itemprop="articleBody"], .article-body, .entry-content, .article__main, .article-main, .article-content, .post-content, .story-body, ' + BUILDER_SEL;
                const STRONG_SEL = '[itemprop="articleBody"], .article-body, .entry-content, .article__main, .article-main, .article-content, .post-content, .story-body, ' + BUILDER_SEL;
                // Ids in any case: protothema's comments are `#Comments`.
                const COMMENT_SEL = '.comment, .comment-body, .comments, [id="comments" i], [id^="comment-" i]';
                const OUTSIDE_TAGS = new Set(['ASIDE', 'NAV', 'FOOTER']);
                // A whole class token (or the id): a marker word at its start or
                // end between - or _, not a state or category label.
                const MARKER_WORD = /(^|[-_])(related|recommend\w*|sidebar|trending|taboola|outbrain|more[-_]videos?|most[-_]read)($|[-_])/;
                const NOT_A_MARKER = /^(category|tag|no|has|with)[-_]/;
                // A layout wrapper's own state (`sidebar-none`, `sidebar-right` on the
                // element that holds the page's main content, P23.5) is no widget. It
                // holds it when the story's part or the headline is in it with at least
                // half of the page's text: a real column beside the story has neither.
                const LAYOUT_STATE = /^sidebar-(none|left|right|no|off|enabled|disabled|divider[-\w]*)$/;
                const mains = new Map();
                const holdsMain = (a) => {
                    if (!mains.has(a)) {
                        const part = a.querySelector(STORY_PART + ', h1') !== null;
                        mains.set(a, part && 2 * textLen(a) >= textLen(document.body));
                    }
                    return mains.get(a);
                };
                const layoutState = (a, t) => LAYOUT_STATE.test(t) && holdsMain(a);
                const namedOutside = (a) => {
                    const tokens = String(a.getAttribute('class') || '').split(/\s+/);
                    tokens.push(a.getAttribute('id') || '');
                    return tokens.some((t) => { t = t.toLowerCase(); return t && !NOT_A_MARKER.test(t) && MARKER_WORD.test(t) && !layoutState(a, t); });
                };
                // A bare <article> is the page's story, not a card of a
                // "related" rail or grid (P15.13), when it is not one of a
                // list of sibling articles, or when it is the clearly
                // largest article on the page (twice the text of the next),
                // or when it holds the strong container. Cards may be
                // wrapped: up to three levels up, a parent with two or more
                // children that each hold exactly one article is a list.
                // Only articles the walk would not already call outside are
                // counted: not a comment, not under an aside, nav, footer,
                // navigation/complementary role or a named widget.
                const outsideRole = (b) => {
                    const r = (b.getAttribute('role') || '').toLowerCase();
                    return OUTSIDE_TAGS.has(b.tagName) || r === 'navigation' || r === 'complementary';
                };
                const above = (a, test) => {
                    for (let b = a.parentElement; b && b !== document.body && b !== document.documentElement; b = b.parentElement) {
                        if (test(b)) return true;
                    }
                    return false;
                };
                const inComment = (a) => a.matches(COMMENT_SEL) || above(a, (b) => b.matches(COMMENT_SEL));
                // A named widget above the article ("related", "sidebar"), unless it
                // is a layout wrapper holding the story's body or main part, or the
                // article holds the body itself: markers above the container do
                // not count then (P3.14). A wrapper named only for a sidebar
                // (`content-with-sidebar`) is a layout around one story; it is a
                // widget only when it holds two or more articles of its own.
                const STORY_PART = STRONG_SEL + ', main, [role="main"]';
                const markerWords = (b) => {
                    const tokens = String(b.getAttribute('class') || '').split(/\s+/);
                    tokens.push(b.getAttribute('id') || '');
                    return tokens.map((t) => t.toLowerCase()).filter((t) => t && !NOT_A_MARKER.test(t) && !layoutState(b, t)).map((t) => (t.match(MARKER_WORD) || [])[2]).filter(Boolean);
                };
                const topArticles = (b) => Array.from(b.querySelectorAll('article')).filter((x) => {
                    const outer = x.parentElement && x.parentElement.closest('article');
                    return !outer || !b.contains(outer);
                }).length;
                const widget = (b) => {
                    if (!namedOutside(b) || b.querySelector(STORY_PART) || holdsStrong(b)) return false;
                    return markerWords(b).some((w) => w !== 'sidebar') || topArticles(b) >= 2;
                };
                const namedAbove = (a) => !holdsStrong(a) && above(a, widget);
                const eligibility = new Map();
                const eligible = (a) => {
                    if (!eligibility.has(a)) eligibility.set(a, !inComment(a) && !above(a, outsideRole) && !namedAbove(a));
                    return eligibility.get(a);
                };
                const counted = () => Array.from(document.querySelectorAll('article')).filter(eligible);
                const countedIn = (c) => Array.from(c.querySelectorAll('article')).filter(eligible).length;
                const holdsOne = (c) => c.tagName === 'ARTICLE' ? eligible(c) && countedIn(c) === 0 : countedIn(c) === 1;
                // Per evaluation: a grid of N cards is read once, not N times.
                const lists = new Map();
                const listParents = new Map();
                const inList = (a) => {
                    if (lists.has(a)) return lists.get(a);
                    let answer = false;
                    let level = a;
                    for (let i = 0; i < 3; i++) {
                        const p = level.parentElement;
                        if (!p || p === document.documentElement) break;
                        if (!listParents.has(p)) listParents.set(p, Array.from(p.children).filter(holdsOne).length >= 2);
                        if (listParents.get(p)) { answer = true; break; }
                        if (p === document.body) break;
                        level = p;
                    }
                    lists.set(a, answer);
                    return answer;
                };
                // Visible words only: a script, style or template is not the story.
                const textLen = (a) => {
                    let n = 0;
                    const walk = document.createTreeWalker(a, NodeFilter.SHOW_TEXT);
                    for (let t = walk.nextNode(); t; t = walk.nextNode()) {
                        if (t.parentElement && t.parentElement.closest('script, style, template, noscript')) continue;
                        n += t.data.replace(/\s+/g, ' ').trim().length;
                    }
                    return n;
                };
                // A story body the selectors above do not name (P21.6c): a
                // div, section, main or article whose whole class token says
                // "article/story/post/entry/news body" (`articleContainer__main`,
                // `c-article-content`) and holds 400 characters of text counts
                // as the strong container. Read once per evaluation.
                const BODY_TOKEN = /^(article|story|post|entry|news)(container|wrapper)?[-_]{1,2}(body|content|main|text)$/;
                const BODY_EXACT = new Set(['c-article-content']);
                let extra;
                const extraStrong = () => {
                    if (extra) return extra;
                    extra = new Set();
                    for (const b of Array.from(document.querySelectorAll('div[class], section[class], main[class], article[class]'))) {
                        if (b.matches(STRONG_SEL)) continue;
                        const hit = String(b.getAttribute('class') || '').split(/\s+/).some((t) => { t = t.toLowerCase(); return BODY_EXACT.has(t) || BODY_TOKEN.test(t); });
                        if (hit && textLen(b) >= 400) extra.add(b);
                    }
                    return extra;
                };
                const isStrong = (b) => b.matches(STRONG_SEL) || extraStrong().has(b);
                const holdsStrong = (a) => a.querySelector(STRONG_SEL) !== null || Array.from(extraStrong()).some((x) => x !== a && a.contains(x));
                const anyStrong = () => document.querySelector(STRONG_SEL) !== null || extraStrong().size > 0;
                let dominant;
                const dominantArticle = () => {
                    if (dominant !== undefined) return dominant;
                    const sizes = counted().map((a) => [a, textLen(a)]).sort((x, y) => y[1] - x[1]);
                    dominant = sizes.length > 0 && (sizes.length === 1 || sizes[0][1] >= 2 * sizes[1][1]) ? sizes[0][0] : null;
                    return dominant;
                };
                const isStory = (a) => !inList(a) || a === dominantArticle() || holdsStrong(a);
                // Whether the page has a story at all: else a card says nothing (null).
                let storySeen;
                const pageHasStory = () => {
                    if (storySeen === undefined) {
                        storySeen = anyStrong() || counted().some(isStory);
                    }
                    return storySeen;
                };
                // An article nested in the story (a live blog's updates, list
                // items in the body) is the story, unless a named widget or
                // an outside tag stands between them.
                const inStory = (a) => {
                    let outer = null;
                    for (let b = a.parentElement; b; b = b.parentElement) {
                        if (b.matches(ARTICLE_SEL) || extraStrong().has(b)) { outer = b; break; }
                    }
                    if (!outer) return false;
                    for (let b = a.parentElement; b && b !== outer; b = b.parentElement) {
                        if (outsideRole(b) || namedOutside(b)) return false;
                    }
                    // A body known only by its class token and length may also
                    // hold a feed of other stories' cards: the article must
                    // then be a story of its own.
                    if (!outer.matches(ARTICLE_SEL)) return isStory(a);
                    return outer.tagName !== 'ARTICLE' || isStrong(outer) || isStory(outer);
                };
                const inArticle = (el) => {
                    try {
                        let marker = false;
                        for (let a = el.parentElement; a && a !== document.body && a !== document.documentElement; a = a.parentElement) {
                            // A comment is never the article, even as an <article> element.
                            if (a.matches(COMMENT_SEL)) { marker = true; continue; }
                            if (a.matches(ARTICLE_SEL) || extraStrong().has(a)) {
                                if (marker) return false;
                                // A body known only by its class token and length is
                                // checked like a bare <article>: it may be a card in a sidebar.
                                const byText = !a.matches(STRONG_SEL) && extraStrong().has(a);
                                // A bare <article> may be a card in a sidebar: tags and
                                // roles above it can still say so (not class names).
                                if (!byText && (a.tagName !== 'ARTICLE' || a.matches(STRONG_SEL))) return true;
                                for (let b = a.parentElement; b && b !== document.body && b !== document.documentElement; b = b.parentElement) {
                                    const r = (b.getAttribute('role') || '').toLowerCase();
                                    if (OUTSIDE_TAGS.has(b.tagName) || r === 'navigation' || r === 'complementary') return false;
                                }
                                // A comment, even a bare <article> under the comments.
                                if (inComment(a)) return false;
                                if (byText) return true;
                                if (inStory(a)) return true;
                                // A card under a named widget ("related"): outside when the page has its story elsewhere.
                                if (namedAbove(a) && pageHasStory()) return false;
                                // A card of a rail or grid: likewise.
                                if (!isStory(a)) return pageHasStory() ? false : null;
                                return true;
                            }
                            const role = (a.getAttribute('role') || '').toLowerCase();
                            if (OUTSIDE_TAGS.has(a.tagName) || role === 'navigation' || role === 'complementary' || namedOutside(a)) marker = true;
                        }
                        return marker ? false : null;
                    } catch (e) { return null; }
                };
                // A card of another article (P21.5): a small box around the
                // element, with a picture, a heading or a card element, that
                // links to another article of this site. Its video is that
                // article's, never this one's. The walk stops at the story
                // (its body container, main, the story <article>, anything
                // holding the h1 or over 400 characters of text). Only markup
                // is read; nothing from it is run or spliced.
                const pathOf = (p) => p.replace(/\/+$/, '');
                const bareHost = (h) => String(h || '').toLowerCase().replace(/^www\./, '');
                const articleLike = (p) => p.split('/').some((s) => /^\d{4,}$/.test(s) || (s.match(/-/g) || []).length >= 3);
                // A link in a box of its own inside `b` (a card with its own
                // picture, an article or a list item that does not hold the
                // element) is that box's, not the element's: a video page's
                // player wrapper with an "up next" strip is not a card.
                const ownCard = (a, b, el) => {
                    for (let n = a.parentElement; n && n !== b; n = n.parentElement) {
                        if (n.contains(el)) return false;
                        if (n.tagName === 'ARTICLE' || n.tagName === 'LI' || n.querySelector('img, picture') !== null) return true;
                    }
                    return false;
                };
                const linksElsewhere = (b, el) => {
                    const here = pathOf(location.pathname);
                    const host = bareHost(location.hostname);
                    for (const a of Array.from(b.querySelectorAll('a[href]')).slice(0, 20)) {
                        if (ownCard(a, b, el)) continue;
                        let u;
                        try { u = new URL(a.getAttribute('href'), location.href); } catch (e) { continue; }
                        if (u.protocol !== 'http:' && u.protocol !== 'https:') continue;
                        if (bareHost(u.hostname) !== host) continue;
                        const p = pathOf(u.pathname);
                        if (p !== here && articleLike(p)) return true;
                    }
                    return false;
                };
                const elsewhereCard = (el) => {
                    try {
                        let b = el.parentElement;
                        for (let i = 0; i < 6 && b && b !== document.body && b !== document.documentElement; i++, b = b.parentElement) {
                            if (isStrong(b) || b.matches('main, [role="main"]')) return false;
                            if (b.tagName === 'ARTICLE' && isStory(b)) return false;
                            if (b.querySelector('h1') || textLen(b) > 400) return false;
                            const cardish = b.tagName === 'ARTICLE' || b.tagName === 'LI' || b.querySelector('img, picture, h2, h3, h4, h5, h6') !== null;
                            if (cardish && linksElsewhere(b, el)) return true;
                        }
                        return false;
                    } catch (e) { return false; }
                };
                // Elements a rule below has taken: never an unnamed player too (10g).
                const namedEls = new Set();
                const add = (item, el) => {
                    if (el) namedEls.add(el);
                    item.in_article = el ? inArticle(el) : null;
                    item.elsewhere = el ? elsewhereCard(el) : false;
                    found.push(item);
                };

                // An AMP page carries its embeds as amp-iframe, which is read like an iframe:
                // every `iframe[...]` selector below also matches `amp-iframe[...]`.
                const qa = (sel) => Array.from(document.querySelectorAll(
                    sel.split(',').map(p => p.trim()).filter(p => p).flatMap(p => p.startsWith('iframe[') ? [p, 'amp-' + p] : [p]).join(',')
                ));

                // Helper to get effective src from an element (handles data-src, data-lazy-src from WP Rocket, etc.)
                const getSrc = (el) => el.src || el.getAttribute('src') || el.getAttribute('data-src') || el.getAttribute('data-lazy-src') || '';

                // 1. Twitter / X tweet embeds
                const tweetNodes = Array.from(qa(
                    'blockquote.twitter-tweet a, .twitter-tweet a, iframe[src*="twitter.com"], iframe[src*="x.com"], div[data-tweet-id], a[href*="/status/"]'
                ));
                // Every post, not just the first: an article routinely embeds
                // several (a newsbomb.gr story had three X videos and only the
                // first was ever seen). Keyed on the status id so the same
                // post found as a blockquote link and as a rendered iframe
                // counts once.
                const tweetIds = new Map();
                const addTweet = (id, url, el) => {
                    const seen = tweetIds.get(id);
                    if (!seen) { const item = { type: 'twitter', url }; tweetIds.set(id, item); add(item, el); }
                    else if (seen.in_article !== true && inArticle(el) === true) seen.in_article = true;
                };
                for (const el of tweetNodes) {
                    const href = el.href || getSrc(el) || el.getAttribute('href') || '';
                    const m = href.match(/(https?:\/\/(?:twitter|x)\.com\/(?:#!\/)?[a-zA-Z0-9_]+\/status\/(\d+))/i);
                    if (m) { addTweet(m[2], m[1].replace(/\/\/twitter\.com\//i, '//x.com/'), el); continue; }
                    const idMatch = href.match(/id=(\d{15,})/);
                    if (idMatch) { addTweet(idMatch[1], 'https://x.com/i/status/' + idMatch[1], el); continue; }
                    const dataId = el.getAttribute('data-tweet-id');
                    if (dataId) { addTweet(dataId, 'https://x.com/i/status/' + dataId, el); }
                }

                // 2. Glomex player embeds (web components, divs, iframes)
                const glomexNodes = Array.from(qa(
                    'glomex-integration, glomex-player, .glomex-player, [data-integration-id], [integration-id], [data-playlist-id], [playlist-id]'
                ));
                for (const d of glomexNodes) {
                    const pId = d.getAttribute('playlist-id') || d.getAttribute('data-playlist-id');
                    const iId = d.getAttribute('integration-id') || d.getAttribute('data-integration-id');
                    if (pId && iId) {
                        add({ type: 'glomex', url: `https://player.glomex.com/integration/1/iframe-player.html?integrationId=${iId}&playlistId=${pId}` }, d);
                    } else if (pId) {
                        add({ type: 'glomex', url: `https://player.glomex.com/integration/1/iframe-player.html?playlistId=${pId}` }, d);
                    }
                }
                const glomexIframes = Array.from(qa('iframe[src*="glomex.com"], iframe[data-src*="glomex.com"], iframe[data-lazy-src*="glomex.com"]'));
                for (const f of glomexIframes) {
                    const src = getSrc(f);
                    if (src) add({ type: 'glomex', url: src }, f);
                }

                // 3. JWPlayer / JWPlatform embeds (Proto Thema, Antenna, Star, etc.)
                const jwIframes = Array.from(qa(
                    'iframe[src*="jwplayer.com"], iframe[src*="jwplatform.com"], iframe[data-src*="jwplayer.com"], iframe[data-lazy-src*="jwplayer.com"]'
                ));
                for (const j of jwIframes) {
                    const src = getSrc(j);
                    if (src) add({ type: 'jwplayer', url: src }, j);
                }
                const jwDivs = Array.from(qa('[data-media-id], [data-jwplayer-id]'));
                for (const jd of jwDivs) {
                    const mId = jd.getAttribute('data-media-id') || jd.getAttribute('data-jwplayer-id');
                    if (mId) add({ type: 'jwplayer', url: `https://cdn.jwplayer.com/players/${mId}.html` }, jd);
                }

                // 4. ERT WebTV / ERTFLIX player embeds
                const ertIframes = Array.from(qa(
                    'iframe[src*="ert.gr/webtv"], iframe[src*="ertflix.gr"], iframe[data-src*="ert.gr/webtv"], iframe[data-lazy-src*="ert.gr/webtv"]'
                ));
                for (const e of ertIframes) {
                    const src = getSrc(e);
                    const m = src.match(/[?&]f=([^&]+)/);
                    if (m) {
                        const relPath = decodeURIComponent(m[1]).replace(/^\/+/, '');
                        add({
                            type: 'ert_hls',
                            url: `https://mediastream.ert.gr/vodedge/_definst_/mp4:dvrorigin/${relPath}/playlist.m3u8`
                        }, e);
                    }
                }

                // 5. Brightcove / OVP embeds (The Guardian, CNN)
                const bcIframes = Array.from(qa(
                    'iframe[src*="players.brightcove.net"], iframe[src*="brightcove.com"], iframe[data-src*="players.brightcove.net"], iframe[data-lazy-src*="players.brightcove.net"]'
                ));
                for (const b of bcIframes) {
                    const src = getSrc(b);
                    if (src) add({ type: 'brightcove', url: src }, b);
                }

                // 6. YouTube embeds (standard iframes, WP Rocket lazyload, ProtoThema custom plugins, explicit article links)
                // Only a real YouTube address yields an id: the old pattern took
                // any 11 characters after a "/", and read "ServiceLogi" out of a
                // sign-in link (2026-10-06).
                const ytId = (value) => {
                    const m = String(value || '').match(
                        /(?:youtube(?:-nocookie)?\.com\/(?:embed\/|shorts\/|live\/|v\/|watch\?(?:[^#]*&)?v=)|youtu\.be\/)([a-zA-Z0-9_-]{11})(?![a-zA-Z0-9_-])/i
                    );
                    return m ? m[1] : null;
                };
                const ytNodes = Array.from(qa(
                    'iframe[src*="youtube.com"], iframe[src*="youtube-nocookie.com"], iframe[src*="youtu.be"],' +
                    'iframe[data-src*="youtube.com"], iframe[data-lazy-src*="youtube.com"],' +
                    '.rll-youtube-player, [data-plugin-youtube]'
                ));
                for (const y of ytNodes) {
                    let id = ytId(getSrc(y));
                    // WP Rocket's lazy player carries the bare id.
                    const dataId = y.getAttribute('data-id') || '';
                    if (!id && y.classList.contains('rll-youtube-player') && /^[a-zA-Z0-9_-]{11}$/.test(dataId)) id = dataId;
                    if (id) add({ type: 'youtube', url: 'https://www.youtube.com/watch?v=' + id }, y);
                    const pluginAttr = y.getAttribute('data-plugin-youtube') || '';
                    const pm = pluginAttr.match(/"ID":\s*"([a-zA-Z0-9_-]{11})"/);
                    if (pm) {
                        add({ type: 'youtube', url: 'https://www.youtube.com/watch?v=' + pm[1] }, y);
                    }
                }

                const ytLinks = Array.from(qa('a[href*="youtube.com/watch"], a[href*="youtu.be/"]'));
                // Every video the article links to, ten at most (P22.3); not a menu's: a site's own show in
                // its header comes first on every page. The first link that is
                // not inside the article is kept as a fallback (offered, never
                // preferred) unless one inside the article body came before it.
                let fallbackLink = false;
                const linkedIds = new Set();
                for (const a of ytLinks) {
                    const id = ytId(a.href);
                    if (!id) continue;
                    const inside = inArticle(a) === true;
                    if (!inside) {
                        if (fallbackLink || linkedIds.size > 0) continue;
                        fallbackLink = true;
                    } else {
                        if (linkedIds.has(id) || linkedIds.size >= 10) continue;
                        linkedIds.add(id);
                    }
                    add({ type: 'youtube', url: 'https://www.youtube.com/watch?v=' + id, link: true }, a);
                }

                // 7. Facebook video & reel embeds (ERT News, Iefimerida, Protothema)
                const fbIframes = Array.from(qa(
                    'iframe[src*="facebook.com/plugins/video"], iframe[data-src*="facebook.com/plugins/video"], iframe[data-lazy-src*="facebook.com/plugins/video"]'
                ));
                for (const f of fbIframes) {
                    const src = getSrc(f);
                    const m = src.match(/[?&]href=([^&]+)/);
                    if (m) {
                        const directUrl = decodeURIComponent(m[1]);
                        add({ type: 'facebook', url: directUrl }, f);
                    }
                }

                // 8. Dailymotion embeds
                const dmIframes = Array.from(qa(
                    'iframe[src*="dailymotion.com"], iframe[data-src*="dailymotion.com"], iframe[data-lazy-src*="dailymotion.com"]'
                ));
                for (const d of dmIframes) {
                    const src = getSrc(d);
                    // The older embed address, then the current player (P21.7):
                    // geo.dailymotion.com/player/<pid>.html?video=<id>.
                    const m = src.match(/embed\/video\/([a-zA-Z0-9]+)/)
                        || src.match(/dailymotion\.com\/player(?:\/[A-Za-z0-9]+)?\.html\?(?:[^#]*&)?video=([A-Za-z0-9]{5,12})(?![A-Za-z0-9])/i);
                    if (m) add({ type: 'dailymotion', url: 'https://www.dailymotion.com/video/' + m[1] }, d);
                }
                // Dailymotion's script embed: <script src=".../player/<pid>.js" data-video="<id>">.
                for (const s of qa('script[src*="dailymotion.com/player/"][data-video]')) {
                    const id = String(s.getAttribute('data-video') || '').trim();
                    if (/^[A-Za-z0-9]{5,12}$/.test(id)) add({ type: 'dailymotion', url: 'https://www.dailymotion.com/video/' + id }, s);
                }

                // 8b. The Daily Mail player (P21.5), often lazy (data-src).
                // yt-dlp's DailyMail extractor knows only the .co.uk address:
                // host and path are fixed text, only the digits come from the page.
                const mailIframes = Array.from(qa(
                    'iframe[src*="dailymail.co"], iframe[data-src*="dailymail.co"], iframe[data-lazy-src*="dailymail.co"]'
                ));
                for (const f of mailIframes) {
                    const m = getSrc(f).match(/dailymail\.(?:co\.uk|com)\/(?:embed\/video\/|video\/[^\/?#]+\/video-)(\d{1,12})\.html/i);
                    if (m) add({ type: 'dailymail', url: 'https://www.dailymail.co.uk/embed/video/' + m[1] + '.html' }, f);
                }

                // 9. Vimeo embeds
                const vimIframes = Array.from(qa(
                    'iframe[src*="player.vimeo.com"], iframe[data-src*="player.vimeo.com"], iframe[data-lazy-src*="player.vimeo.com"]'
                ));
                for (const v of vimIframes) {
                    const src = getSrc(v);
                    if (src) add({ type: 'vimeo', url: src }, v);
                }

                // 10. TikTok embeds
                const ttEmbeds = Array.from(qa('blockquote.tiktok-embed'));
                for (const t of ttEmbeds) {
                    if (t.getAttribute('cite')) add({ type: 'tiktok', url: t.getAttribute('cite') }, t);
                }

                // 10b. Instagram posts: the official blockquote, or the
                // embed iframe once it has loaded.
                const igCanon = (u) => {
                    const m = (u || '').match(/instagram\.com\/(p|reels?|tv)\/([A-Za-z0-9_-]+)/i);
                    if (!m) return null;
                    const kind = m[1].toLowerCase() === 'p' ? 'p' : (m[1].toLowerCase() === 'tv' ? 'tv' : 'reel');
                    return `https://www.instagram.com/${kind}/${m[2]}/`;
                };
                const igNodes = Array.from(qa(
                    'blockquote.instagram-media, [data-instgrm-permalink], iframe[src*="instagram.com/"], iframe[data-src*="instagram.com/"]'
                ));
                for (const n of igNodes) {
                    const u = igCanon(n.getAttribute('data-instgrm-permalink') || getSrc(n) || (n.querySelector('a') || {}).href);
                    if (u) add({ type: 'instagram', url: u }, n);
                }

                // 10c. Streamable players.
                for (const f of Array.from(qa('iframe[src*="streamable.com"], iframe[data-src*="streamable.com"], iframe[data-lazy-src*="streamable.com"]'))) {
                    const m = getSrc(f).match(/streamable\.com\/(?:e|o|s)\/([A-Za-z0-9]+)/i);
                    if (m) add({ type: 'streamable', url: 'https://streamable.com/' + m[1] }, f);
                }

                // 10d. A portal's own oEmbed proxy (iefimerida.gr:
                // <iframe data-src="/oembed?url=https%3A%2F%2Fwww.instagram.com%2Freel%2F…">),
                // lazy, so the post inside never loads in a headless visit.
                for (const f of Array.from(qa('iframe[src*="oembed"], iframe[data-src*="oembed"], iframe[data-lazy-src*="oembed"]'))) {
                    let inner = null;
                    try { inner = new URL(getSrc(f), location.href).searchParams.get('url'); } catch (e) {}
                    if (!inner || !/^https?:\/\//i.test(inner)) continue;
                    const ig = igCanon(inner);
                    add({ type: 'oembed', url: ig || inner.replace(/[?&]utm_[^&#]*/g, '') }, f);
                }

                // 10e. AMP components. An id is checked before it is put into an address.
                const ampId = (v, max) => {
                    const t = String(v || '');
                    return t.length > 0 && t.length <= max && /^[A-Za-z0-9_-]+$/.test(t) ? t : null;
                };
                for (const n of qa('amp-youtube[data-videoid]')) {
                    const id = ampId(n.getAttribute('data-videoid'), 11);
                    if (id && id.length === 11) add({ type: 'youtube', url: 'https://www.youtube.com/watch?v=' + id }, n);
                }
                for (const n of qa('amp-vimeo[data-videoid]')) {
                    const id = ampId(n.getAttribute('data-videoid'), 12);
                    if (id && /^[0-9]+$/.test(id)) add({ type: 'vimeo', url: 'https://vimeo.com/' + id }, n);
                }
                for (const n of qa('amp-dailymotion[data-videoid]')) {
                    const id = ampId(n.getAttribute('data-videoid'), 20);
                    if (id && /^[A-Za-z0-9]+$/.test(id)) add({ type: 'dailymotion', url: 'https://www.dailymotion.com/video/' + id }, n);
                }
                for (const n of qa('amp-twitter[data-tweetid]')) {
                    const id = ampId(n.getAttribute('data-tweetid'), 25);
                    if (id && /^[0-9]+$/.test(id)) addTweet(id, 'https://x.com/i/status/' + id, n);
                }

                // 10f. Telegram posts (P21.5): the widget script
                // (data-telegram-post="channel/id") and the t.me iframe it
                // renders. Keyed on the lower-cased channel and the id, so
                // the script and its iframe count once and the better
                // placement wins. The host is fixed text; channel and id are
                // checked by the patterns before they go into the address.
                const tgPosts = new Map();
                const addTelegram = (chan, id, el) => {
                    const key = chan.toLowerCase() + '/' + id;
                    const seen = tgPosts.get(key);
                    if (!seen) { const item = { type: 'telegram', url: 'https://t.me/' + chan + '/' + id }; tgPosts.set(key, item); add(item, el); }
                    else if (seen.in_article !== true && inArticle(el) === true) seen.in_article = true;
                };
                const TG_NOT_A_CHANNEL = new Set(['s', 'share']);
                for (const n of qa('script[data-telegram-post], blockquote[data-telegram-post], [data-telegram-post]')) {
                    const m = String(n.getAttribute('data-telegram-post') || '').trim().match(/^([A-Za-z][A-Za-z0-9_]{3,31})\/(\d{1,12})$/);
                    if (m && !TG_NOT_A_CHANNEL.has(m[1].toLowerCase())) addTelegram(m[1], m[2], n);
                }
                for (const f of qa('iframe[src*="t.me/"], iframe[data-src*="t.me/"], iframe[src*="telegram.me/"]')) {
                    const m = getSrc(f).match(/(?:^|[\/.])(?:t|telegram)\.me\/([A-Za-z][A-Za-z0-9_]{3,31})\/(\d{1,12})(?:[?#\/]|$)/i);
                    if (m && !TG_NOT_A_CHANNEL.has(m[1].toLowerCase())) addTelegram(m[1], m[2], f);
                }
                for (const n of qa('amp-facebook[data-href]')) {
                    const h = n.getAttribute('data-href') || '';
                    const isVideoUrl = /^https?:\/\/(?:(?:www\.|m\.|web\.)?facebook\.com\/(?:[^?#]*\/videos\/|watch|reel)|fb\.watch\/)/i.test(h);
                    const declared = (n.getAttribute('data-embed-as') || '').toLowerCase() === 'video' && /^https?:\/\/(?:www\.|m\.|web\.)?facebook\.com\//i.test(h);
                    if ((isVideoUrl || declared) && h.length <= 500) add({ type: 'facebook', url: h }, n);
                }
                for (const n of qa('amp-video source[src], amp-video[src]')) {
                    try {
                        const u = new URL(n.getAttribute('src') || '', location.href);
                        if (u.protocol === 'http:' || u.protocol === 'https:') add({ type: 'source_src', url: u.href }, n);
                    } catch (e) {}
                }

                // 10g. An unnamed player (P21.6a): an iframe no rule above
                // took, of a visible size, in the article body and not in
                // another article's card. Its address goes to yt-dlp only as
                // the last resort; the Rust side checks it (frame_page_ok).
                let frames = 0;
                for (const f of Array.from(document.querySelectorAll('iframe, amp-iframe'))) {
                    if (frames >= 8 || namedEls.has(f)) continue;
                    const raw = getSrc(f);
                    if (!raw || raw.length > 2048) continue;
                    let u;
                    try { u = new URL(raw, location.href); } catch (e) { continue; }
                    if (u.protocol !== 'http:' && u.protocol !== 'https:') continue;
                    const r = f.getBoundingClientRect();
                    const w = Math.max(r.width, +f.getAttribute('width') || 0), h = Math.max(r.height, +f.getAttribute('height') || 0);
                    // Tracking pixels and hidden frames.
                    if (w < 200 || h < 100) continue;
                    if (inArticle(f) !== true || elsewhereCard(f)) continue;
                    frames++;
                    add({ type: 'iframe_page', url: u.href }, f);
                }

                // 11. Direct HTML5 <video> and <source> elements (In.gr, Star.gr, ERT)
                const videoElements = Array.from(qa('video, video source, source'));
                // A video the page only decorates itself with, or that is a
                // way to another page (a banner, a teaser card), is no player
                // of the article (P22.3): inside a link that leaves the page,
                // smaller than 200x100, or a loop that starts by itself with no
                // controls (a browser starts only a muted one, so `muted`, which
                // the sniffer sets on every video, is not asked).
                const passive = (v) => {
                    if (!v) return true;
                    const a = v.closest('a[href]');
                    if (a) {
                        try {
                            const u = new URL(a.getAttribute('href'), location.href);
                            if (/^https?:$/.test(u.protocol) && u.href.split('#')[0] !== location.href.split('#')[0]) return true;
                        } catch (e) {}
                    }
                    const r = v.getBoundingClientRect();
                    return r.width < 200 || r.height < 100 || (v.autoplay && v.loop && !v.controls);
                };
                for (const el of videoElements) {
                    const src = getSrc(el);
                    if (src && src.startsWith('http')) {
                        const v = el.tagName === 'VIDEO' ? el : el.closest('video');
                        // The files one element lists are one video: the first
                        // is its player's, the others are the same in another form.
                        const first = v ? [v, ...v.querySelectorAll('source')].map(getSrc).find((s) => s.startsWith('http')) : src;
                        add({ type: 'source_src', url: src, passive: passive(v) || src !== first }, el);
                    }
                }
                // A player may fetch a video's other sources (a card's
                // responsive one) once it plays: their placement only, never
                // a candidate of its own (P21.5).
                for (const v of Array.from(document.querySelectorAll('video'))) {
                    for (const attr of ['data-src', 'data-responsive-src', 'data-lazy-src']) {
                        const value = v.getAttribute(attr);
                        if (!value) continue;
                        try {
                            const u = new URL(value, location.href);
                            if (u.protocol === 'http:' || u.protocol === 'https:') add({ type: 'placement', url: u.href, passive: passive(v) }, v);
                        } catch (e) {}
                    }
                }

                // 11a. A video element that went from one source to another
                // (a pre-roll file, then the story, as a file or fed by a script
                // from a `blob:`; the story, then the site's next clip): only
                // one of them is the article's, and the page does not say
                // which, so no file of it counts as its player (P22.3). What
                // an element named is kept in the page for the next read.
                const scriptFed = (v) => String(v.currentSrc || v.src || '').startsWith('blob:');
                try {
                    const key = Symbol.for('omni.files');
                    const files = window[key] || (window[key] = new WeakMap());
                    const bare = (s) => s.split(/[?#]/)[0];
                    for (const v of Array.from(document.querySelectorAll('video'))) {
                        const now = [v, ...v.querySelectorAll('source')].map(getSrc).filter((s) => s.startsWith('http'));
                        const seen = files.get(v) || { list: [], fed: false, swapped: false };
                        const kept = now.some((s) => seen.list.some((o) => bare(o) === bare(s)));
                        if (seen.list.length && (!kept || scriptFed(v))) seen.swapped = true;
                        if (seen.fed && now.length && !scriptFed(v)) seen.swapped = true;
                        if (scriptFed(v)) seen.fed = true;
                        for (const s of now) if (!seen.list.includes(s) && seen.list.length < 20) seen.list.push(s);
                        files.set(v, seen);
                        if (seen.swapped) for (const s of seen.list) found.push({ type: 'swapped', url: s });
                    }
                } catch (e) {}

                // 11b. The visible video elements: those in the article that a
                // script feeds, those there with no source yet, and any
                // elsewhere (P22.3). With the files each element lists, and the
                // page's scripts, for the ad test.
                let bareVideos = 0, outsideVideos = 0, emptyVideos = 0;
                const sources = [];
                for (const v of Array.from(document.querySelectorAll('video'))) {
                    const named = [v, ...v.querySelectorAll('source')].map(getSrc).filter((s) => s.startsWith('http'));
                    if (new Set(named).size > 1) sources.push(Array.from(new Set(named)));
                    const r = v.getBoundingClientRect();
                    if (r.width < 200 || r.height < 100) continue;
                    if (inArticle(v) !== true || elsewhereCard(v)) outsideVideos++;
                    else if (scriptFed(v)) bareVideos++;
                    else if (!named.length) emptyVideos++;
                }
                const scripts = Array.from(document.scripts).map((s) => s.src).filter((s) => s && s.length <= 2048).slice(0, 300);
                found.push({ type: 'page_videos', bare: bareVideos, outside: outsideVideos, empty: emptyVideos, sources, scripts });

                // 11b2. Players that wait for a click (P22.3), listed for the
                // press step: a control whose class or label says play, or a
                // video with a poster and no file, in a box of 200x100 or more
                // that is not a block of text. Never a link or a part of one,
                // a form's control, a share, consent or audio widget, or
                // another article's card.
                try {
                    const press = [];
                    const boxes = [];
                    const NOT_VIDEO = /(^|[^a-z])(share|social|consent|cookies?|gdpr|cmp|newsletter|subscribe|comments?|audio|podcast|listen|radio|tts)([^a-z]|$)/;
                    const namesOf = (e) => (String(e.getAttribute('class') || '') + ' ' + (e.getAttribute('id') || '')).replace(/([a-z])([A-Z])/g, '$1 $2').toLowerCase();
                    const saysPlay = (e) => namesOf(e).split(/[^a-z]+/).some((w) => w === 'play' || w === 'playbtn' || w === 'playbutton')
                        || /(^|[^\p{L}])(play|αναπαραγωγή)([^\p{L}]|$)/iu.test(e.getAttribute('aria-label') || '');
                    const boxOf = (e) => {
                        for (let i = 0, b = e; i < 5 && b && b !== document.body; i++, b = b.parentElement) {
                            const r = b.getBoundingClientRect();
                            if (r.width >= 200 && r.height >= 100) return textLen(b) <= 200 ? b : null;
                        }
                        return null;
                    };
                    const list = Array.from(document.querySelectorAll('[class*="play" i], [aria-label*="play" i], [aria-label*="αναπαραγωγή" i]')).filter(saysPlay)
                        .concat(Array.from(document.querySelectorAll('video[poster]')));
                    for (const e of list.slice(0, 200)) {
                        if (press.length >= 3) break;
                        if (['A', 'INPUT', 'SELECT', 'TEXTAREA', 'IFRAME', 'AUDIO'].includes(e.tagName) || e.closest('a, form, audio')) continue;
                        const r = e.getBoundingClientRect();
                        if (r.width < 10 || r.height < 10 || getComputedStyle(e).visibility === 'hidden') continue;
                        const inside = inArticle(e);
                        if (inside === false || elsewhereCard(e)) continue;
                        const box = boxOf(e);
                        if (!box || boxes.some((b) => b.contains(box) || box.contains(b))) continue;
                        let named = false;
                        for (let i = 0, b = e; i < 6 && b && b !== document.body; i++, b = b.parentElement) if (NOT_VIDEO.test(namesOf(b))) named = true;
                        if (named) continue;
                        // A video that names its file has nothing more to show.
                        const videos = box.tagName === 'VIDEO' ? [box] : Array.from(box.querySelectorAll('video'));
                        if (videos.some((v) => [v, ...v.querySelectorAll('source')].map(getSrc).some((s) => s.startsWith('http')))) continue;
                        boxes.push(box);
                        press.push({ el: e, inside });
                    }
                    window[Symbol.for('omni.press')] = press;
                } catch (e) {}

                // 11c. The page's declared video (P21.7): the file its JSON-LD
                // VideoObject or its video metas name, often the full-quality
                // master of the small rendition the player plays. Markup is
                // only read and parsed, never run; no DOM position.
                const declared = [];
                const pushDeclared = (v) => {
                    if (typeof v !== 'string' || v.length === 0 || v.length > 2048) return;
                    try {
                        const u = new URL(v, location.href);
                        if ((u.protocol === 'https:' || u.protocol === 'http:') && /\.(mp4|m4v|mov|webm|m3u8|mpd)$/i.test(u.pathname)
                            && !declared.includes(u.href)) declared.push(u.href);
                    } catch (e) {}
                };
                for (const s of Array.from(document.querySelectorAll('script[type="application/ld+json"]'))) {
                    let root;
                    try { root = JSON.parse(s.textContent || ''); } catch (e) { continue; }
                    let nodes = 0;
                    const walk = (v, depth) => {
                        if (depth > 6 || nodes >= 500 || v === null || typeof v !== 'object') return;
                        nodes++;
                        if (Array.isArray(v)) { for (const x of v) walk(x, depth + 1); return; }
                        const t = v['@type'];
                        const isVideo = t === 'VideoObject' || (Array.isArray(t) && t.includes('VideoObject'));
                        if (isVideo && typeof v.contentUrl === 'string') pushDeclared(v.contentUrl);
                        for (const k of Object.keys(v)) walk(v[k], depth + 1);
                    };
                    walk(root, 0);
                }
                for (const sel of ['meta[property="og:video"]', 'meta[property="og:video:url"]', 'meta[property="og:video:secure_url"]',
                                   'meta[name="twitter:player:stream"]', '[itemprop="contentUrl"]', 'meta[name$=":video"]']) {
                    for (const n of Array.from(document.querySelectorAll(sel))) {
                        pushDeclared(n.getAttribute('content') || n.getAttribute('href') || '');
                    }
                }
                for (const href of declared) found.push({ type: 'declared', url: href, in_article: null });

                // 12. Full-page markup scan for .m3u8 and .mpd manifests (KwikMotion, JWPlayer, Plyr, VideoJS)
                try {
                    const html = document.documentElement.innerHTML || '';
                    const manifestMatches = html.match(/https?:\/\/[^"'<>\s\\]+\.(?:m3u8|mpd)[^"'<>\s\\]*/gi) || [];
                    for (const m of manifestMatches) {
                        const cleanUrl = m.replace(/&amp;/g, '&');
                        found.push({ type: 'script_hls', url: cleanUrl });
                    }
                } catch(e) {}

                return found;
            })()
        "#;

        // Where the page really is (after redirects): what a contextual glomex
        // player is matched against.
        let mut page_url = Self::current_page_url(&page, target_url).await;
        let mut handled: HashMap<String, Option<String>> = HashMap::new();
        // The visible video elements at the last read, whether a video ad was asked for,
        // and what the unnamed players' frames asked for (P22.3).
        let mut page_videos: Option<PageVideos> = None;
        let mut frame_of: HashMap<String, String> = HashMap::new();
        let mut frames_asked: HashMap<String, FrameAsked> = HashMap::new();
        match tokio::time::timeout(PAGE_CALL_LIMIT, page.evaluate(dom_embed_js)).await {
            Ok(Ok(eval)) => {
                if let Some(arr) = eval.value().and_then(Value::as_array) {
                    info!("StreamSniffer: DOM embed inspection found {} raw elements", arr.len());
                    Self::add_dom_items(arr, &candidates, &dom_meta, &mut handled, &page_url).await;
                    page_videos = page_videos_in(arr);
                }
            }
            Ok(Err(e)) => {
                warn!("StreamSniffer: DOM embed script evaluation failed: {}", e);
            }
            Err(_) => {
                warn!("StreamSniffer: DOM embed script did not answer within 5 s");
            }
        }

        // 7. Trigger play on HTML5 video elements to induce stream requests
        let trigger_play_js = r#"
            (() => {
                const videos = document.querySelectorAll('video');
                videos.forEach(v => {
                    v.muted = true;
                    try { v.play(); } catch(e) {}
                });
            })()
        "#;
        let _ = tokio::time::timeout(PAGE_CALL_LIMIT, page.evaluate(trigger_play_js)).await;

        // 8. Poll candidates until timeout or confident high-priority stream is found
        let start = std::time::Instant::now();
        let timeout = Duration::from_secs(timeout_secs);
        let mut last_dom_poll = std::time::Instant::now();
        // A player's own page names its whole video page as canonical: other videos.
        let mut canonical_tried = look.article.is_some();
        let mut press_tried = false;
        let mut known = 0;
        let mut last_new = start;

        while start.elapsed() < timeout {
            {
                let m = dom_meta.lock().await;
                let list = candidates.lock().await;
                if list.len() != known {
                    known = list.len();
                    last_new = std::time::Instant::now();
                }
                // A vendor pass's own media is the article's (step 10).
                let demoted = |u: &str| !pass.is_some_and(|p| p.allows(u)) && is_demoted(&m, u);
                let any_strong = list.iter().any(|(s, _)| *s >= 95);
                let strong = list.iter().any(|(s, u)| *s >= 95 && !demoted(u));
                let asked = *last_media.lock().unwrap_or_else(|p| p.into_inner());
                let state = PollState {
                    elapsed: start.elapsed(),
                    strong,
                    strong_demoted: any_strong && !strong,
                    canonical_done: canonical_tried || any_strong,
                    own_player: best_is_own_player(&list, &m),
                    quiet: asked.max(last_new).elapsed(),
                    empty_player: page_videos.as_ref().is_none_or(|v| v.empty > 0),
                    video_ads: ads_asked.load(Ordering::Relaxed) || page_videos.as_ref().is_some_and(|v| v.ads),
                };
                if poll_may_stop(&state) {
                    stop_flag.store(true, Ordering::Relaxed);
                    if let Some((score, url)) = list.iter().max_by_key(|(s, _)| *s) {
                        info!("StreamSniffer: enough seen after {} ms; best score {score}: {}", state.elapsed.as_millis(), log_addr(url));
                    }
                    break;
                }
            }

            let remaining = timeout.saturating_sub(start.elapsed());

            // Second consent round: a dialog that renders late (Sourcepoint, Quantcast) is not there at 0.5 s.
            if !second_consent_done && loaded_at.elapsed() >= Duration::from_secs(3) {
                second_consent_done = true;
                let _ = tokio::time::timeout(remaining, Self::consent_all_frames(browser, &page)).await;
            }

            // Nothing decisive 4 s in: a player of the article may wait for a click (P22.3).
            if !press_tried && start.elapsed() >= PRESS_AFTER {
                press_tried = true;
                if !candidates.lock().await.iter().any(|(s, _)| *s >= 95) {
                    let script = if look.article.is_some() { PRESS_FRAME_JS } else { PRESS_JS };
                    let press = Self::press_players(&page, &page_url, script, &candidates, &handled);
                    let _ = tokio::time::timeout(remaining, press).await;
                }
            }

            // Nothing decisive 10 s in: one visit to the page's canonical address, if it is the same site.
            if !canonical_tried && start.elapsed() >= CANONICAL_RETRY_AFTER {
                let decisive = candidates.lock().await.iter().any(|(s, _)| *s >= 95);
                if !decisive {
                    canonical_tried = true;
                    let hop = async {
                        let next = Self::canonical_to_follow(&page, &page_url).await?;
                        debug!("StreamSniffer: no stream on {}, trying its canonical {}", log_addr(&page_url), log_addr(&next));
                        let _ = tokio::time::timeout(Duration::from_secs(8), page.goto(next.as_str())).await;
                        page_url = Self::current_page_url(&page, &next).await;
                        tokio::time::sleep(Duration::from_millis(500)).await;
                        Self::consent_all_frames(browser, &page).await;
                        let _ = tokio::time::timeout(LAZY_SCROLL_LIMIT, page.evaluate(LAZY_SCROLL_JS)).await;
                        if let Ok(Ok(eval)) = tokio::time::timeout(PAGE_CALL_LIMIT, page.evaluate(dom_embed_js)).await {
                            if let Some(arr) = eval.value().and_then(Value::as_array) {
                                Self::add_dom_items(arr, &candidates, &dom_meta, &mut handled, &page_url).await;
                                page_videos = page_videos_in(arr);
                            }
                        }
                        Some(())
                    };
                    if tokio::time::timeout(remaining, hop).await.is_ok() {
                        last_dom_poll = std::time::Instant::now();
                    }
                }
            }

            // Periodically re-evaluate DOM embeds if no high-score candidate is found yet.
            // Handles delayed frame hydration, consent dismissals, and execution context recreation.
            if last_dom_poll.elapsed() >= Duration::from_millis(1500) {
                last_dom_poll = std::time::Instant::now();
                page_url = Self::current_page_url(&page, &page_url).await;
                if let Ok(Ok(eval)) = tokio::time::timeout(PAGE_CALL_LIMIT, page.evaluate(dom_embed_js)).await {
                    if let Some(arr) = eval.value().and_then(Value::as_array) {
                        Self::add_dom_items(arr, &candidates, &dom_meta, &mut handled, &page_url).await;
                        page_videos = page_videos_in(arr);
                    }
                }
                let left = timeout.saturating_sub(start.elapsed()).min(FRAME_READ_LIMIT);
                let _ = tokio::time::timeout(left, Self::add_frame_streams(browser, &page, &candidates, &dom_meta, &mut frame_of, &mut frames_asked)).await;
            }

            tokio::time::sleep(Duration::from_millis(500)).await;
        }

        stop_flag.store(true, Ordering::Relaxed);

        // 9. Extract Browser Session Context (User-Agent, Referer, Cookies)
        let user_agent = tokio::time::timeout(PAGE_CALL_LIMIT, page.evaluate("navigator.userAgent")).await.ok().and_then(Result::ok)
            .and_then(|v| v.into_value::<String>().ok())
            .unwrap_or_else(|| {
                "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36".to_string()
            });

        // A page that did not answer for 5 s gives no cookies.
        let cookies = tokio::time::timeout(PAGE_CALL_LIMIT, page.get_cookies()).await.ok().and_then(Result::ok).and_then(|c_list| {
            if c_list.is_empty() {
                None
            } else {
                Some(
                    c_list
                        .into_iter()
                        .map(|c| format!("{}={}", c.name, c.value))
                        .collect::<Vec<_>>()
                        .join("; "),
                )
            }
        });

        // A vendor pass's own media is the article's embed by id (P18.20): it
        // ranks ahead of a header link or an embed outside the article.
        if let Some(p) = pass {
            let found: Vec<String> = candidates.lock().await.iter().filter(|(_, u)| p.allows(u)).map(|(_, u)| u.clone()).collect();
            let mut m = dom_meta.lock().await;
            for u in found {
                m.insert(u, StreamMeta { in_article: Some(true), ..Default::default() });
            }
        }

        // One rendition of a player, perhaps without its sound, gives its place to the
        // player's master (P28.1). Never past what the sniff has left before it is cut.
        let mut found_list = candidates.lock().await.clone();
        let mut found_meta = dom_meta.lock().await.clone();
        let order = page_videos.as_ref().map(|v| v.frames.clone()).unwrap_or_default();
        let frame_pages = frame_pages(&found_list, &found_meta, &frame_of, &order);
        let mut masters = Masters::default();
        // A vendor pass takes only its vendor's own addresses.
        if pass.is_none() && found_list.iter().any(|(_, u)| crate::playlist::is_m3u8(u)) {
            let answered = hls_answers.lock().map(|l| l.clone()).unwrap_or_default();
            let network = net_log.lock().map(|log| log.entries()).unwrap_or_default();
            let groups = playlist_groups(&found_list, &frame_of, &frames_asked, target_url, page_hints(&answered, &network));
            let overrun = if look.article.is_some() { FRAME_OVERRUN } else { SNIFF_OVERRUN };
            let left = (timeout + overrun).saturating_sub(opened.elapsed() + CUT_MARGIN);
            masters = crate::playlist::find_masters(&HttpFetcher::new(), &omni_core::egress_proxy::allow(), &groups, left).await;
            take_masters(&masters, &mut found_list, &mut found_meta, &mut frame_of);
        }

        // 10. Compile all streams and primary stream; the page's declared
        // video first takes the place of its smaller renditions (P21.7).
        let played: HashSet<String> =
            net_log.lock().map(|log| log.entries().into_iter().map(|e| e.url).collect()).unwrap_or_default();
        let (declared_list, declared_meta) =
            supersede_renditions(found_list, &found_meta, &page_url, &played);
        // The card names the article's unnamed players by host (P21.6d),
        // whether or not one is taken: the player's page, not its streams' servers.
        snapshot.frame_hosts = crate::evidence::frame_hosts(
            declared_list
                .iter()
                .filter(|(_, u)| declared_meta.get(u).is_some_and(|m| m.frame) && !frame_of.contains_key(u))
                .map(|(_, u)| u.as_str()),
        );
        // An unnamed player page is only the last resort (P21.6a).
        let (alone_list, alone_meta) = frames_only_alone(declared_list, declared_meta);
        let (sorted_candidates, meta) = final_candidates(alone_list, &alone_meta);

        // No story video (P18.20): does the article have a Connatix editorial
        // embed the blocker stopped? Read-only, fixed text; never fails the
        // sniff. A check that does not answer twice is told to the flow (P18.20c).
        if pass.is_none() && !has_story_video(&meta, sorted_candidates.iter().map(|(_, u)| u)) {
            *embed_check = match Self::read_connatix_ids(&page, target_url).await {
                Some(ids) => EmbedCheck::Answered(ids),
                None => EmbedCheck::Failed,
            };
        }

        // What the browser saw goes in whether or not a stream was found: a
        // found stream can still fail downstream (HTTP 403).
        if let Ok(log) = net_log.lock() {
            snapshot.network = log.entries();
        }
        snapshot.final_url = Some(page_url.clone());

        if let Some((score, best_url)) = sorted_candidates.first() {
            info!(
                "StreamSniffer: Discovered {} media streams total. Selected primary (score: {}): {}",
                sorted_candidates.len(),
                score,
                log_addr(best_url)
            );

            let all_urls: Vec<String> = sorted_candidates.iter().map(|(_, u)| u.clone()).collect();
            let players = ArticlePlayers {
                bare: page_videos.as_ref().filter(|v| v.outside == 0).map_or(0, |v| v.bare),
                streams: unplaced_manifests(&sorted_candidates, &meta, &snapshot.network, &masters),
                video_ads: ads_asked.load(Ordering::Relaxed) || frames_asked.values().any(|f| f.ads) || page_videos.as_ref().is_some_and(|v| v.ads),
                alternatives: page_videos.map(|v| v.alternatives).unwrap_or_default(),
                frame_pages,
                picture_only: masters.picture_only.into_iter().filter(|u| all_urls.contains(u)).collect(),
            };

            Ok(DiscoveredMedia {
                primary_stream: best_url.clone(),
                all_streams: all_urls,
                meta,
                user_agent,
                referer: target_url.to_string(),
                cookies,
                frame_of,
                players,
            })
        } else {
            // Nothing found: one read-only look at the page for the facts (1 s at most).
            // Never changes the outcome.
            match tokio::time::timeout(Duration::from_secs(1), page.evaluate(PAGE_FACTS_JS)).await {
                Ok(Ok(eval)) => {
                    if let Some(v) = eval.value() {
                        snapshot.apply_page_facts(v);
                    }
                }
                Ok(Err(e)) => warn!("StreamSniffer: page facts could not be read: {}", e),
                Err(_) => warn!("StreamSniffer: page facts read timed out"),
            }
            Err(nothing_found(&snapshot.network, log_addr(target_url)).into())
        }
    }

    /// Press the players the DOM script listed (P22.3), one after another. The
    /// press script cancels a navigation; should the page's address change all
    /// the same, the page is opened again, what the other page requested is
    /// forgotten, and nothing more is pressed.
    async fn press_players(
        page: &chromiumoxide::Page,
        page_url: &str,
        script: &'static str,
        candidates: &Mutex<Vec<(u32, String)>>,
        handled: &HashMap<String, Option<String>>,
    ) {
        let before: HashSet<String> = candidates.lock().await.iter().map(|(_, u)| u.clone()).collect();
        let here = |u: &str| u.split('#').next().unwrap_or("").to_string();
        for _ in 0..PRESS_MAX {
            let Ok(params) = EvaluateParams::builder().expression(script).return_by_value(true).user_gesture(true).build() else { return };
            let pressed = tokio::time::timeout(PAGE_CALL_LIMIT, page.execute(params)).await;
            if !matches!(&pressed, Ok(Ok(out)) if out.result.result.value == Some(Value::Bool(true))) {
                return;
            }
            debug!("StreamSniffer: pressed play on a player of {}", log_addr(page_url));
            tokio::time::sleep(PRESS_SETTLE).await;
            if here(&Self::current_page_url(page, page_url).await) != here(page_url) {
                warn!("StreamSniffer: a press left the page {}; going back", log_addr(page_url));
                let _ = tokio::time::timeout(Duration::from_secs(8), page.goto(page_url)).await;
                let named: HashSet<&String> = handled.values().flatten().collect();
                candidates.lock().await.retain(|(_, u)| before.contains(u) || named.contains(u));
                return;
            }
        }
    }

    /// The `src` of every iframe of the page's document. `None`: the page did not say in
    /// time, or has too many to tell.
    async fn iframe_srcs(page: &chromiumoxide::Page) -> Option<Vec<String>> {
        let eval = tokio::time::timeout(Duration::from_secs(1), page.evaluate(FRAME_SRCS_JS)).await.ok()?.ok()?;
        Some(eval.value()?.as_array()?.iter().filter_map(Value::as_str).map(str::to_string).collect())
    }

    /// What the frames of the article's unnamed players asked for (P22.3).
    /// Such a frame lives in its own target, so its requests never reach the
    /// page's listeners; each is asked by a fixed script what it loaded. Its
    /// streams become candidates marked `frame`, behind the player's page:
    /// yt-dlp reads that first, and takes the stream when it cannot.
    async fn add_frame_streams(
        browser: &Browser,
        page: &chromiumoxide::Page,
        candidates: &Mutex<Vec<(u32, String)>>,
        meta: &Mutex<HashMap<String, StreamMeta>>,
        frame_of: &mut HashMap<String, String>,
        frames_asked: &mut HashMap<String, FrameAsked>,
    ) {
        use chromiumoxide::cdp::browser_protocol::target::{
            AttachToTargetParams, DetachFromTargetParams, EventReceivedMessageFromTarget, GetTargetsParams,
        };
        let players: Vec<String> = {
            let m = meta.lock().await;
            let list = candidates.lock().await;
            list.iter().map(|(_, u)| u).filter(|u| m.get(*u).is_some_and(|x| x.frame) && !frame_of.contains_key(*u)).cloned().collect()
        };
        if players.is_empty() || frame_of.len() >= FRAME_STREAMS_MAX {
            return;
        }
        let Ok(targets) = browser.execute(GetTargetsParams::default()).await else { return };
        let message = serde_json::json!({
            "id": 1,
            "method": "Runtime.evaluate",
            "params": { "expression": FRAME_MEDIA_JS, "returnByValue": true, "userGesture": true },
        })
        .to_string();
        let frames: Vec<_> = targets.result.target_infos.iter().filter(|t| t.r#type == "iframe").collect();
        let addresses: Vec<String> = frames.iter().map(|t| t.url.clone()).collect();
        // Asked only for a frame that is not at a player's own address.
        let srcs = if addresses.iter().all(|t| players.iter().any(|p| same_frame(p, t))) { None } else { Self::iframe_srcs(page).await };
        for info in frames {
            let Some(player) = player_of_target(&info.url, &addresses, &players, srcs.as_deref()) else { continue };
            let Ok(mut answers) = browser.event_listener::<EventReceivedMessageFromTarget>().await else { return };
            let mut attach = AttachToTargetParams::new(info.target_id.clone());
            attach.flatten = Some(false);
            let Ok(session) = browser.execute(attach).await else { continue };
            let session_id = session.result.session_id;
            let ask = SendMessageToTarget { session_id: session_id.inner().clone(), message: message.clone() };
            let answer = if browser.execute(ask).await.is_ok() {
                let read = async {
                    while let Some(e) = answers.next().await {
                        if e.session_id != session_id {
                            continue;
                        }
                        let v: Value = serde_json::from_str(&e.message).unwrap_or_default();
                        if v.get("id").and_then(Value::as_u64) == Some(1) {
                            return v.pointer("/result/result/value").and_then(Value::as_str).map(str::to_string);
                        }
                    }
                    None
                };
                tokio::time::timeout(Duration::from_secs(1), read).await.ok().flatten()
            } else {
                None
            };
            let _ = browser.execute(DetachFromTargetParams { session_id: Some(session_id) }).await;
            let asked = frame_media(answer.as_deref().unwrap_or("[]"));
            let urls = asked.urls.clone();
            frames_asked.entry(player.clone()).or_default().add(asked);
            for url in urls {
                let mut m = meta.lock().await;
                let mut list = candidates.lock().await;
                if frame_of.len() >= FRAME_STREAMS_MAX || list.iter().any(|(_, u)| *u == url) {
                    continue;
                }
                info!("StreamSniffer: the player page {} asked for {}", log_addr(player), log_addr(&url));
                // Behind the player's page; a manifest ahead of a file.
                let score = if Self::score_stream_url(&url) >= 90 { FRAME_PAGE_SCORE - 1 } else { FRAME_PAGE_SCORE - 2 };
                m.insert(url.clone(), StreamMeta { in_article: Some(true), frame: true, ..Default::default() });
                frame_of.insert(url.clone(), player.clone());
                list.push((score, url));
            }
        }
    }

    /// Run the consent bypass in the top document and in every other frame of
    /// the page. A frame of the page's own process is reached through its
    /// execution context; a frame of another site (a consent dialog's usual
    /// home) lives in its own target and is reached through that target.
    /// Best effort: a frame that does not answer in 2 s is skipped.
    async fn consent_all_frames(browser: &Browser, page: &chromiumoxide::Page) {
        let _ = page.evaluate(COOKIE_BYPASS_JS).await;
        let main = page.mainframe().await.ok().flatten();
        let frames = page.frames().await.unwrap_or_default();
        let mut clicked = 0usize;
        for frame in frames.into_iter().filter(|f| Some(f) != main.as_ref()).take(CONSENT_MAX_FRAMES) {
            let Ok(Some(ctx)) = page.frame_execution_context(frame.clone()).await else { continue };
            let Ok(params) = EvaluateParams::builder()
                .expression(COOKIE_BYPASS_JS)
                .context_id(ctx)
                .return_by_value(true)
                .user_gesture(true)
                .build()
            else {
                continue;
            };
            if let Ok(Ok(out)) = tokio::time::timeout(Duration::from_secs(2), page.execute(params)).await {
                if out.result.result.value.as_ref().is_some_and(|v| !v.is_null()) {
                    clicked += 1;
                    if let Ok(Some(url)) = page.frame_url(frame).await {
                        debug!("StreamSniffer: consent answered in a frame of {}", log_addr(&url));
                    }
                }
            }
        }
        let remote = tokio::time::timeout(Duration::from_secs(5), Self::consent_in_remote_frames(browser, page)).await.unwrap_or(0);
        if clicked + remote > 0 {
            debug!("StreamSniffer: consent script ran in {} frame(s) of other sites", remote);
        }
    }

    /// The consent script in this page's frames that live in their own target.
    /// The script is sent as a fixed message; the answer is not read (the
    /// click's effect shows in the page). Returns how many frames were sent it.
    async fn consent_in_remote_frames(browser: &Browser, page: &chromiumoxide::Page) -> usize {
        use chromiumoxide::cdp::browser_protocol::target::{AttachToTargetParams, DetachFromTargetParams, GetTargetsParams};
        // The page's own iframes, by host: the target list does not say which page a frame belongs to.
        const IFRAME_SRCS_JS: &str = "Array.from(document.querySelectorAll('iframe')).map(f => f.src || '')";
        let Ok(eval) = page.evaluate(IFRAME_SRCS_JS).await else { return 0 };
        let hosts: HashSet<String> = eval
            .value()
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .filter_map(|u| reqwest::Url::parse(u).ok())
            .filter_map(|u| u.host_str().map(str::to_ascii_lowercase))
            .collect();
        if hosts.is_empty() {
            return 0;
        }
        let Ok(targets) = browser.execute(GetTargetsParams::default()).await else { return 0 };
        let message = serde_json::json!({
            "id": 1,
            "method": "Runtime.evaluate",
            "params": { "expression": COOKIE_BYPASS_JS, "userGesture": true },
        })
        .to_string();
        let mut sent = 0;
        for info in targets.result.target_infos.iter().filter(|t| t.r#type == "iframe" && reqwest::Url::parse(&t.url).ok().and_then(|u| u.host_str().map(str::to_ascii_lowercase)).is_some_and(|h| hosts.contains(&h))) {
            if sent >= CONSENT_MAX_FRAMES {
                break;
            }
            let mut attach = AttachToTargetParams::new(info.target_id.clone());
            attach.flatten = Some(false);
            let Ok(session) = browser.execute(attach).await else { continue };
            let session_id = session.result.session_id;
            let msg = SendMessageToTarget { session_id: session_id.inner().clone(), message: message.clone() };
            if browser.execute(msg).await.is_ok() {
                sent += 1;
                debug!("StreamSniffer: consent script sent to a frame of {}", log_addr(&info.url));
            }
            tokio::time::sleep(Duration::from_millis(150)).await;
            let _ = browser.execute(DetachFromTargetParams { session_id: Some(session_id) }).await;
        }
        sent
    }

    /// Where the page is now, if that is a web address; otherwise `fallback`
    /// (a page in transit reports `about:blank` or an error page).
    async fn current_page_url(page: &chromiumoxide::Page, fallback: &str) -> String {
        http_url_or(page.url().await.ok().flatten(), fallback)
    }

    /// The page's `<link rel="canonical">`, when it is a different address on
    /// the same site. Fixed script; the answer is checked by `canonical_target`.
    async fn canonical_to_follow(page: &chromiumoxide::Page, current: &str) -> Option<String> {
        const CANONICAL_JS: &str = "(() => { const l = document.querySelector('link[rel~=\"canonical\"]'); return l ? l.href : null; })()";
        let eval = tokio::time::timeout(Duration::from_secs(2), page.evaluate(CANONICAL_JS)).await.ok()?.ok()?;
        let href = eval.value().and_then(Value::as_str)?.to_string();
        canonical_target(current, &href)
    }

    /// One DOM inspection's findings into the candidate list. `handled` holds
    /// the URLs already looked at, so a glomex player is resolved once, not on
    /// every re-poll.
    async fn add_dom_items(
        items: &[Value],
        candidates: &Mutex<Vec<(u32, String)>>,
        meta: &Mutex<HashMap<String, StreamMeta>>,
        handled: &mut HashMap<String, Option<String>>,
        page_url: &str,
    ) {
        // All glomex look-ups of this pass share one limit (P17.16).
        let glomex_until = tokio::time::Instant::now() + GLOMEX_PASS_LIMIT;
        Self::add_dom_items_until(items, candidates, meta, handled, page_url, glomex_until).await;
    }

    /// A glomex look-up cut by the pass's shared limit is forgotten, so the
    /// next DOM pass asks again (P17.16): with its own 10 s it may well answer.
    /// A look-up that failed or answered "no video" by itself stays handled.
    fn glomex_out_of_time(handled: &mut HashMap<String, Option<String>>, raw: &str) {
        handled.remove(raw);
        warn!("StreamSniffer: no time left to ask glomex which video {} plays; asked again on the next pass", log_addr(raw));
    }

    /// [`Self::add_dom_items`] with the glomex look-ups' shared deadline given.
    async fn add_dom_items_until(
        items: &[Value],
        candidates: &Mutex<Vec<(u32, String)>>,
        meta: &Mutex<HashMap<String, StreamMeta>>,
        handled: &mut HashMap<String, Option<String>>,
        page_url: &str,
        glomex_until: tokio::time::Instant,
    ) {
        for obj in items.iter().filter_map(Value::as_object) {
            let Some(raw) = obj.get("url").and_then(Value::as_str) else {
                continue;
            };
            let in_article = obj.get("in_article").and_then(Value::as_bool);
            let link = obj.get("link").and_then(Value::as_bool).unwrap_or(false);
            let elsewhere = obj.get("elsewhere").and_then(Value::as_bool).unwrap_or(false);
            let embed_type = obj.get("type").and_then(Value::as_str).unwrap_or("embed");
            let declared = embed_type == "declared";
            if embed_type == "swapped" {
                // One of several files one element played (P22.3): which is the
                // article's is not known, so none counts as its player.
                if let Some(m) = meta.lock().await.get_mut(raw) {
                    m.embedded = false;
                }
                continue;
            }
            // An address in the page's text says nothing of where a video sits.
            let in_text = embed_type == "script_hls";
            // A decoration, a teaser, or another file of the same element.
            let passive = obj.get("passive").and_then(Value::as_bool).unwrap_or(false);
            let embedded = !link && !declared && !in_text && !passive;
            if embed_type == "placement" {
                // A video element's other source (P21.5): where it sits, for a
                // stream the network may capture under that address. Never a
                // candidate itself, and never marked handled with an address,
                // so a real candidate with the same address is still added.
                let seen = StreamMeta { in_article, link, elsewhere, embedded, ..Default::default() };
                let mut m = meta.lock().await;
                let old = m.get(raw).copied();
                let merged = StreamMeta::merge_sighting(old, StreamMeta { contextual: old.is_some_and(|o| o.contextual), ..seen });
                m.insert(raw.to_string(), merged);
                continue;
            }
            if let Some(known) = handled.get(raw) {
                // The same address seen again, perhaps inside the article after
                // a sidebar strip: the better placement wins, whatever came first.
                if let Some(url) = known {
                    let mut m = meta.lock().await;
                    if let Some(old) = m.get(url).copied() {
                        let seen = StreamMeta {
                            in_article,
                            contextual: old.contextual,
                            link,
                            // Another article's card stays one when its address is also in the page's text.
                            elsewhere: elsewhere || (in_text && old.elsewhere),
                            declared,
                            fallback: false,
                            frame: embed_type == "iframe_page",
                            embedded,
                        };
                        // First met in the text only: the element places it.
                        let old = if old == StreamMeta::default() && elsewhere { StreamMeta { elsewhere, ..old } } else { old };
                        m.insert(url.clone(), StreamMeta::merge_sighting(Some(old), seen));
                    }
                }
                continue;
            }
            handled.insert(raw.to_string(), None);

            if embed_type == "iframe_page" {
                // An unnamed player page (P21.6a): the last resort, never a
                // named embed's 95. Only in the article body, not another
                // article's card, and only an address frame_page_ok admits.
                if in_article != Some(true) || elsewhere || !frame_page_ok(raw, page_url) {
                    continue;
                }
                let seen = StreamMeta { in_article, elsewhere, frame: true, ..Default::default() };
                {
                    let mut m = meta.lock().await;
                    let merged = StreamMeta::merge_sighting(m.get(raw).copied(), seen);
                    m.insert(raw.to_string(), merged);
                }
                let mut list = candidates.lock().await;
                if !list.iter().any(|(_, u)| u == raw) {
                    info!(
                        "StreamSniffer: an unnamed player page in the article (score: {FRAME_PAGE_SCORE}), the last resort: {}",
                        log_addr(raw)
                    );
                    list.push((FRAME_PAGE_SCORE, raw.to_string()));
                }
                handled.insert(raw.to_string(), Some(raw.to_string()));
                continue;
            }

            let mut contextual = false;
            let (score, url) = if let Some(embed) = glomex::parse_embed(raw) {
                contextual = embed.is_contextual_list();
                // The pass's glomex time is spent: no request is started at all.
                if embed.is_contextual() && tokio::time::Instant::now() >= glomex_until {
                    Self::glomex_out_of_time(handled, raw);
                    continue;
                }
                match tokio::time::timeout_at(glomex_until, glomex::resolve(&embed, page_url)).await {
                    Ok(Ok(glomex::Resolved::Embed(u))) => (95, u),
                    Ok(Ok(glomex::Resolved::Empty)) => {
                        info!("StreamSniffer: glomex player {} has no video for this page; ignored", log_addr(raw));
                        continue;
                    }
                    Ok(Err(e)) => {
                        warn!("StreamSniffer: could not ask glomex which video {} plays: {e:#}", log_addr(raw));
                        continue;
                    }
                    Err(_) => {
                        Self::glomex_out_of_time(handled, raw);
                        continue;
                    }
                }
            } else if embed_type == "script_hls" || embed_type == "ert_hls" {
                (100, raw.to_string())
            } else if embed_type == "video_src" || embed_type == "source_src" || declared {
                // A declared progressive file is a little ahead of a plain
                // `<video>` file (P21.7); a declared manifest scores as one.
                match Self::score_stream_url(raw) {
                    40 if declared => (45, raw.to_string()),
                    s => (s, raw.to_string()),
                }
            } else {
                // Embedded platform URL (Twitter, JWPlayer, YouTube, Dailymotion, the Daily Mail
                // player, TikTok, Telegram, Brightcove, Vimeo)
                (95, raw.to_string())
            };

            if score > 0 {
                handled.insert(raw.to_string(), Some(url.clone()));
                let seen = StreamMeta { in_article, contextual, link, elsewhere, declared, fallback: false, frame: false, embedded };
                {
                    let mut m = meta.lock().await;
                    let merged = StreamMeta::merge_sighting(m.get(&url).copied(), seen);
                    m.insert(url.clone(), merged);
                }
                let mut list = candidates.lock().await;
                if !list.iter().any(|(_, u)| *u == url) {
                    info!("StreamSniffer: Identified DOM embedded media [{embed_type}] (score: {score}): {}", log_addr(&url));
                    list.push((score, url));
                }
            }
        }
    }
}

/// The canonical address worth a second visit: a different page (after URL
/// normalisation) on the same site as `current`. A canonical on another site is
/// never followed, nor the site root or a listing above the current page (a
/// canonical that is the home page or a section would only lose the video).
/// IP-literal hosts must match exactly (they have no domain).
fn canonical_target(current: &str, canonical: &str) -> Option<String> {
    let (cur, can) = (reqwest::Url::parse(current).ok()?, reqwest::Url::parse(canonical).ok()?);
    if !matches!(can.scheme(), "http" | "https") {
        return None;
    }
    if omni_core::urlnorm::normalize(current) == omni_core::urlnorm::normalize(canonical) {
        return None;
    }
    let can_path = can.path().trim_end_matches('/');
    let cur_path = cur.path().trim_end_matches('/');
    // Same path with fewer query parameters: the dropped ones usually choose the video
    // (/videos?id=123 -> /videos is a listing).
    if can_path == cur_path {
        let pairs = |u: &str| -> HashSet<String> {
            let n = omni_core::urlnorm::normalize(u);
            n.split_once('?').map(|(_, q)| q.split('&').filter(|p| !p.is_empty()).map(str::to_string).collect()).unwrap_or_default()
        };
        let (cp, np) = (pairs(current), pairs(canonical));
        if np.len() < cp.len() && np.is_subset(&cp) {
            return None;
        }
    }
    if can_path.is_empty() {
        return None;
    }
    // A section or listing above the page (/news for /news/a-story) is not the page. (An AMP copy
    // at <article>/amp or ?amp normalises equal to its article and never gets here.)
    if cur_path.len() > can_path.len() && cur_path.starts_with(can_path) && cur_path[can_path.len()..].starts_with('/') {
        return None;
    }
    let (ch, nh) = (cur.host_str()?.to_ascii_lowercase(), can.host_str()?.to_ascii_lowercase());
    let is_ip = |h: &str| h.parse::<std::net::IpAddr>().is_ok() || h.starts_with('[');
    let same_site = if is_ip(&ch) || is_ip(&nh) {
        ch == nh
    } else {
        omni_core::urlnorm::registrable_domain(current)? == omni_core::urlnorm::registrable_domain(canonical)?
    };
    same_site.then(|| can.to_string())
}

/// `url` when it is an http(s) address, else `fallback`.
fn http_url_or(url: Option<String>, fallback: &str) -> String {
    match url {
        Some(u) if u.starts_with("http://") || u.starts_with("https://") => u,
        _ => fallback.to_string(),
    }
}

/// Chrome's `*literal*` URL patterns: does `pattern` match `url`? Only `*` is special.
fn glob_matches(pattern: &str, url: &str) -> bool {
    let (pattern, url) = (pattern.to_ascii_lowercase(), url.to_ascii_lowercase());
    let parts: Vec<&str> = pattern.split('*').collect();
    let last = parts.len() - 1;
    let mut pos = 0usize;
    for (i, part) in parts.iter().enumerate() {
        if part.is_empty() {
            continue;
        }
        if i == 0 {
            if !url.starts_with(part) {
                return false;
            }
            pos = part.len();
        } else if i == last {
            return url.len() >= pos + part.len() && url.ends_with(part);
        } else {
            match url[pos..].find(part) {
                Some(at) => pos += at + part.len(),
                None => return false,
            }
        }
    }
    true
}

/// The blocked-URL patterns, without any that would block `target_url` itself.
fn patterns_not_matching(patterns: Vec<String>, target_url: &str) -> Vec<String> {
    patterns.into_iter().filter(|p| !glob_matches(p, target_url)).collect()
}

/// The ad-block patterns a page load installs: the global list without any
/// pattern that would block `target_url` itself (an article whose path has
/// "vast" or "/ads/" in it). The normal sniff and the diagnostic run both use
/// this, so they block the same requests (P17.17).
fn blocked_patterns_for(target_url: &str) -> Vec<String> {
    patterns_not_matching(UnifiedAdBlocker::global().generate_cdp_blocked_patterns(), target_url)
}

/// What the extraction returns after a vendor pass (P18.20). When the second
/// sniff found the editorial embed's own media, the result is rebuilt: the
/// best of that media ([`vendor::best_media`]: one address, the other
/// renditions of the same video are not offered as more videos) is the
/// primary and leads the streams, followed only by the first sniff's streams.
/// Those keep their meta, except that a plain link anchor (`link`) placed in
/// the article loses that placement (`in_article: None`): beside the
/// article's own player, a banner
/// link in the article column is held and offered to MCR, never queued as a
/// sibling (`placement_hold`). The first sniff's snapshot is the evidence.
/// Nothing else the second sniff found (a pre-roll on a host no list blocks,
/// a `<video>` the player put in the article) is kept, so it cannot reach the
/// worker's pool, the siblings or the card. The browser context (user agent,
/// cookies) is the second sniff's, which loaded the media. Otherwise the
/// first, unchanged.
fn pick_pass(first: Sniffed, second: Sniffed, pass: &VendorPass) -> Sniffed {
    let Ok(m2) = second.media else { return first };
    let allowed: Vec<&String> = m2.all_streams.iter().filter(|u| pass.allows(u)).collect();
    let Some(best) = vendor::best_media(&allowed, |u| StreamSniffer::score_candidate(u, Some(pass))) else {
        return first;
    };
    let best = best.clone();
    info!("StreamSniffer: Connatix video found: {}", log_addr(&best));
    let m1_players = first.media.as_ref().map(|m| m.players.clone()).unwrap_or_default();
    let players = ArticlePlayers {
        alternatives: m1_players.alternatives,
        video_ads: m1_players.video_ads || m2.players.video_ads,
        frame_pages: m1_players.frame_pages,
        picture_only: m1_players.picture_only,
        ..Default::default()
    };
    let mut meta: HashMap<String, StreamMeta> = m2.meta.get(&best).map(|m| (best.clone(), *m)).into_iter().collect();
    let mut all_streams = vec![best];
    if let Ok(m1) = &first.media {
        // The pass supplied the article's own video: an unnamed player page
        // of the first sniff, only ever the last resort (P21.6a), goes.
        let is_frame = |u: &String| m1.meta.get(u).is_some_and(|m| m.frame);
        for u in &m1.all_streams {
            if !all_streams.contains(u) && !is_frame(u) {
                all_streams.push(u.clone());
            }
        }
        for (u, m) in m1.meta.iter().filter(|(_, m)| !m.frame) {
            // A link already outside (`Some(false)`) or unplaced is held as it is.
            let m = if m.link && m.in_article == Some(true) { StreamMeta { in_article: None, ..*m } } else { *m };
            meta.entry(u.clone()).or_insert(m);
        }
    }
    Sniffed::new(
        Ok(DiscoveredMedia {
            primary_stream: all_streams[0].clone(),
            all_streams,
            meta,
            user_agent: m2.user_agent,
            referer: m2.referer,
            cookies: m2.cookies,
            frame_of: HashMap::new(),
            players,
        }),
        first.snapshot,
    )
}

/// A read-only page call, asked once more after `pause` when it errors or
/// does not answer. An answer, even an empty one, is final. The call gets
/// the attempt number (1 or 2) for its log.
async fn ask_twice<T, F, Fut>(mut call: F, pause: Duration) -> Option<T>
where
    F: FnMut(u32) -> Fut,
    Fut: Future<Output = Option<T>>,
{
    if let Some(answer) = call(1).await {
        return Some(answer);
    }
    tokio::time::sleep(pause).await;
    call(2).await
}

/// Whether the second look never got as far as the page (P18.20c): the
/// browser could not open a tab or register a listener. Those are the only
/// errors of `sniff_page` that are not a [`BrowserError`]; a cut run
/// (`Timeout`) or a page that showed nothing is not one.
fn second_failed_to_open(s: &Sniffed) -> bool {
    s.media.as_ref().is_err_and(|e| e.downcast_ref::<BrowserError>().is_none())
}

/// Whether the page requested anything from a vendor host (P18.20c): the
/// browser's own network log, which page scripts cannot hide.
fn vendor_signal(network: &[NetworkEntry]) -> bool {
    network.iter().any(|n| {
        reqwest::Url::parse(&n.url)
            .ok()
            .and_then(|u| u.host_str().map(str::to_ascii_lowercase))
            .is_some_and(|h| vendor::is_vendor_host(&h))
    })
}

/// The vendor pass's decisions (P18.20, P18.20c), without a browser:
/// `first` is the sniff without a pass, `check` its embed check, and
/// `run_second` one more look with the vendor's player allowed. A look that
/// did not open is run once more; when the pass was needed and still could
/// not be done, the first's media comes back marked `Unread`, so the worker
/// sends the job to review rather than deliver a promo's video. `Unread`
/// only when the first sniff found something: with nothing found, nothing
/// wrong can be delivered, and the first's error stands.
async fn vendor_pass_flow<F, Fut>(first: Sniffed, check: EmbedCheck, target_url: &str, mut run_second: F) -> Sniffed
where
    F: FnMut(VendorPass) -> Fut,
    Fut: Future<Output = Sniffed>,
{
    let found_story = first.media.as_ref().is_ok_and(|m| has_story_video(&m.meta, m.all_streams.iter()));
    if found_story {
        return first;
    }
    let first_ok = first.media.is_ok();
    let ids = match check {
        EmbedCheck::NotAsked => return first,
        EmbedCheck::Answered(ids) => ids,
        EmbedCheck::Failed if !first_ok => {
            warn!("StreamSniffer: the Connatix embed check failed twice on {}; the first look found nothing", log_addr(target_url));
            return first;
        }
        EmbedCheck::Failed if vendor_signal(&first.snapshot.network) => {
            warn!("StreamSniffer: the Connatix embed check failed twice on {}; the page loads Connatix: review", log_addr(target_url));
            return Sniffed { vendor: VendorOutcome::Unread(VendorStep::EmbedCheck), ..first };
        }
        EmbedCheck::Failed => {
            warn!("StreamSniffer: the Connatix embed check failed twice on {}; no Connatix request seen: the first look is kept", log_addr(target_url));
            return first;
        }
    };
    // An answer with no ids: the page has no editorial embed (the 1.1.3 path).
    if ids.is_empty() {
        return first;
    }
    info!("StreamSniffer: no story video with the blocker on; one more look with the Connatix player allowed on {}", log_addr(target_url));
    let pass = VendorPass { media_ids: ids };
    let mut second = run_second(pass.clone()).await;
    if second_failed_to_open(&second) {
        warn!("StreamSniffer: the Connatix look did not open on {} (attempt 1 of 2)", log_addr(target_url));
        second = run_second(pass.clone()).await;
    }
    if let Err(e) = &second.media {
        // A fixed word, never the error's own text (it can hold an address).
        let kind = match e.downcast_ref::<BrowserError>() {
            None => "did not open",
            Some(BrowserError::Timeout(_)) => "cut",
            Some(_) => "nothing found",
        };
        if !first_ok {
            warn!("StreamSniffer: the Connatix look failed on {} ({kind}); the first look found nothing", log_addr(target_url));
            return first;
        }
        warn!("StreamSniffer: the Connatix look failed on {} ({kind}): review", log_addr(target_url));
        return Sniffed { vendor: VendorOutcome::Unread(VendorStep::SecondLook), ..first };
    }
    let mut out = pick_pass(first, second, &pass);
    let supplied = out.media.as_ref().is_ok_and(|m| pass.allows(&m.primary_stream));
    out.vendor = if supplied { VendorOutcome::Supplied } else { VendorOutcome::NoEmbedMedia };
    out
}

/// What a live run can say about the recipe that asked for it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LiveRun {
    /// Every action did its job on the page asked for.
    Complete,
    /// The page was fine and every action ran, but a click or scroll found no
    /// such element: the recipe's target is not on the page (a conclusive miss).
    Missing,
    /// A timeout, an error, a refusal, a skipped action, another page, a page
    /// that did not answer: nothing can be said about the recipe.
    Inconclusive,
}

/// Classify a finished live run (see [`LiveRun`]).
pub fn classify_live_run(actions: &[LiveAction], diag: &Diagnostic) -> LiveRun {
    if diag.complete {
        return LiveRun::Complete;
    }
    let o = &diag.live_actions;
    // A page still loading before the first action may simply not have its element yet.
    let ran_all = diag.live_page_ok && diag.live_ready_before && o.len() == actions.len();
    let only_missing = actions.iter().zip(o).all(|(a, o)| match a {
        LiveAction::Click(_) => o == "clicked" || o == "missing",
        LiveAction::ScrollTo(_) => o == "scrolled" || o == "missing",
        LiveAction::Wait(_) => o == "waited",
    });
    if ran_all && only_missing && o.iter().any(|x| x == "missing") {
        LiveRun::Missing
    } else {
        LiveRun::Inconclusive
    }
}

/// Every action ran and every click and scroll found its element.
fn live_outcomes_ok(actions: &[LiveAction], outcomes: &[String]) -> bool {
    actions.len() == outcomes.len()
        && actions.iter().zip(outcomes).all(|(a, o)| match a {
            LiveAction::Click(_) => o == "clicked",
            LiveAction::ScrollTo(_) => o == "scrolled",
            LiveAction::Wait(_) => o == "waited",
        })
}

/// The candidates, best first, without the network copy of a glomex clip
/// that is also found as its player: the player URL gives yt-dlp the clip's
/// best rendition and its title, and the copy would be offered to MCR as a
/// second video.
///
/// Best first is by score, except that a contextual glomex playlist is
/// always last and, when some candidate is inside the article, one found
/// outside it comes after those ([`StreamMeta::rank`], P3.14). An unknown
/// placement (no article on the page, a network stream) is never demoted. A
/// page with nothing else still returns a demoted one as its first. Also returns the
/// [`StreamMeta`] of every candidate that has one. The network sees the
/// stream a contextual player plays under its clip id, not the playlist's, so
/// a glomex CDN stream is contextual too while such a player is on the page.
fn final_candidates(
    mut list: Vec<(u32, String)>,
    dom_meta: &HashMap<String, StreamMeta>,
) -> (Vec<(u32, String)>, HashMap<String, StreamMeta>) {
    let embedded: HashSet<String> = list
        .iter()
        .filter_map(|(_, u)| glomex::parse_embed(u))
        .map(|e| e.playlist_id)
        .collect();
    list.retain(|(_, u)| glomex::clip_id_of_stream(u).is_none_or(|clip| !embedded.contains(&clip)));
    let contextual_player = list.iter().any(|(_, u)| dom_meta.get(u).is_some_and(|m| m.contextual));
    let mut meta = HashMap::new();
    for (_, u) in &list {
        let mut m = dom_meta.get(u).copied();
        if contextual_player && glomex::clip_id_of_stream(u).is_some() {
            m = Some(StreamMeta { contextual: true, ..m.unwrap_or_default() });
        }
        if let Some(m) = m {
            meta.insert(u.clone(), m);
        }
    }
    // Stable: among equal ranks and scores the one found first stays first.
    let article_has_own = meta.values().any(|m| m.in_article == Some(true) && !m.contextual && !m.elsewhere);
    let rank = |u: &str| meta.get(u).map_or(0, |m| m.rank(article_has_own));
    list.sort_by(|a, b| rank(&a.1).cmp(&rank(&b.1)).then(b.0.cmp(&a.0)));
    (list, meta)
}

/// The score of an unnamed player page (P21.6a): below a `<video>` file (40)
/// and a declared orphan (at most [`ORPHAN_DECLARED_MAX_SCORE`]), above 0.
/// Below 95, so the poll never stops early for one.
const FRAME_PAGE_SCORE: u32 = 35;

/// Hosts whose frames are never an unnamed player (P21.6a): the host or any
/// subdomain of it. Whole labels only (`not-youtube.com` is not youtube.com).
const NOT_A_PLAYER_HOSTS: &[&str] = &[
    // Platforms a named rule reads; a frame of theirs no rule took is not a video.
    "youtube.com", "youtu.be", "youtube-nocookie.com", "x.com", "twitter.com", "facebook.com", "fb.watch",
    "instagram.com", "tiktok.com", "vimeo.com", "dailymotion.com", "dai.ly", "streamable.com", "t.me",
    "telegram.me", "telegram.org", "glomex.com", "jwplayer.com", "jwplatform.com", "brightcove.net",
    "brightcove.com", "ert.gr", "ertflix.gr", "dailymail.co.uk", "dailymail.com",
    // Advertising and outstream video.
    "doubleclick.net", "googlesyndication.com", "googleadservices.com", "amazon-adsystem.com", "adnxs.com",
    "criteo.com", "criteo.net", "taboola.com", "outbrain.com", "teads.tv", "smartadserver.com",
    "rubiconproject.com", "pubmatic.com", "openx.net", "adform.net", "connatix.com", "primis.tech",
    "anyclip.com", "ex.co", "playbuzz.com", "vidazoo.com", "aniview.com", "sekindo.com", "springserve.com",
    "spotxchange.com", "spotx.tv",
    // Comments.
    "disqus.com", "disquscdn.com", "spot.im", "openweb.com", "viafoura.co", "viafoura.net", "insticator.com",
    "hyvor.com",
    // Maps.
    "openstreetmap.org", "openstreetmap.fr", "mapbox.com", "arcgis.com", "here.com", "windy.com",
    "maps.google.com",
    // Polls and forms.
    "crowdsignal.com", "polldaddy.com", "poll.fm", "strawpoll.com", "opinary.com", "apester.com", "riddle.com",
    "typeform.com", "surveymonkey.com", "jotform.com", "qualtrics.com", "tally.so", "outgrow.co",
    "docs.google.com",
    // Newsletters.
    "list-manage.com", "mailchi.mp", "eepurl.com", "substack.com", "sibforms.com", "brevo.com", "mailerlite.com",
    "convertkit.com", "ck.page", "hsforms.com", "hsforms.net", "hubspot.com", "getresponse.com", "beehiiv.com",
    // Charts and documents.
    "dwcdn.net", "datawrapper.de", "flo.uri.sh", "flourish.studio", "infogram.com", "tableau.com", "scribd.com",
    "issuu.com", "slideshare.net", "documentcloud.org",
    // Audio only.
    "spotify.com", "soundcloud.com", "mixcloud.com", "podbean.com", "anchor.fm", "acast.com", "spreaker.com",
    // Consent, captcha and paywall.
    "consensu.org", "cookiebot.com", "onetrust.com", "cookielaw.org", "didomi.io", "privacy-mgmt.com",
    "quantcast.com", "trustarc.com", "usercentrics.eu", "recaptcha.net", "hcaptcha.com",
    "challenges.cloudflare.com", "piano.io", "tinypass.com", "paypal.com", "stripe.com",
];

/// Path segments (lower-cased, `.php`/`.html`/`.htm` cut) that say a frame is
/// not a player (P21.6a): sharing, comments, polls, forms, sign-up, consent,
/// maps, ads, weather.
const NOT_A_PLAYER_SEGMENTS: &[&str] = &[
    "share", "sharer", "like", "comments", "comment", "poll", "polls", "survey", "newsletter", "subscribe",
    "signup", "login", "consent", "cmp", "recaptcha", "captcha", "maps", "map", "forms", "form", "ads",
    "adserver", "banner", "weather",
];

/// Host suffixes of internal networks: never a player page (P21.6a).
const INTERNAL_SUFFIXES: &[&str] = &[".local", ".lan", ".internal", ".home.arpa", ".corp"];

/// Whether an iframe's address may be handed to yt-dlp as an unnamed player
/// page of `page_url` (P21.6a). True only when every check holds: at most
/// 2048 characters; a public http(s) address (no userinfo, not localhost, no
/// private or reserved address literal unless the admin's
/// `security.egress_allow` holds it); a host of more than one label and not
/// an internal suffix; another site than the page; not a host of
/// [`NOT_A_PLAYER_HOSTS`]; no path segment of [`NOT_A_PLAYER_SEGMENTS`] (and
/// not Google's or Bing's maps, recaptcha or forms); not an ad or tracker.
pub fn frame_page_ok(url: &str, page_url: &str) -> bool {
    frame_page_ok_with(url, page_url, &omni_core::egress_proxy::allow())
}

/// [`frame_page_ok`] with the admitted internal networks given.
fn frame_page_ok_with(url: &str, page_url: &str, allow: &omni_core::net::CidrSet) -> bool {
    if url.len() > 2048 {
        return false;
    }
    let ip_of = |u: &reqwest::Url| -> Option<std::net::IpAddr> {
        match u.host()? {
            url::Host::Ipv4(a) => Some(std::net::IpAddr::V4(a)),
            url::Host::Ipv6(a) => Some(std::net::IpAddr::V6(a)),
            url::Host::Domain(_) => None,
        }
    };
    let parsed = match omni_core::net::parse_public_url(url) {
        Ok((u, _)) => u,
        Err(_) => {
            // Only a refused address literal the admin admits passes.
            let Ok(u) = reqwest::Url::parse(url) else { return false };
            let admitted = matches!(u.scheme(), "http" | "https")
                && u.username().is_empty()
                && u.password().is_none()
                && ip_of(&u).is_some_and(|ip| allow.contains(omni_core::net::unmap_v4(ip)));
            if !admitted {
                return false;
            }
            u
        }
    };
    let Some(host) = parsed.host_str().map(|h| h.trim_end_matches('.').to_ascii_lowercase()) else {
        return false;
    };
    let is_ip = ip_of(&parsed).is_some();
    if !is_ip && (!host.contains('.') || INTERNAL_SUFFIXES.iter().any(|s| host.ends_with(s))) {
        return false;
    }
    // Another site than the page's.
    let site = |u: &reqwest::Url| -> Option<String> {
        if let Some(ip) = ip_of(u) {
            return Some(ip.to_string());
        }
        let h = u.host_str()?.trim_end_matches('.').to_ascii_lowercase();
        Some(omni_core::psl::registrable(&h))
    };
    let Ok(page) = reqwest::Url::parse(page_url) else { return false };
    if site(&parsed).is_none() || site(&parsed) == site(&page) {
        return false;
    }
    let under = |d: &str| host == d || host.ends_with(&format!(".{d}"));
    if NOT_A_PLAYER_HOSTS.iter().any(|d| under(d)) {
        return false;
    }
    let path = parsed.path().to_ascii_lowercase();
    let not_a_player_segment = path.split('/').any(|s| {
        let s = s.strip_suffix(".php").or_else(|| s.strip_suffix(".html")).or_else(|| s.strip_suffix(".htm")).unwrap_or(s);
        NOT_A_PLAYER_SEGMENTS.contains(&s)
    });
    if not_a_player_segment {
        return false;
    }
    if (under("google.com") || under("bing.com")) && ["/maps", "/recaptcha", "/forms"].iter().any(|p| path.starts_with(p)) {
        return false;
    }
    !StreamSniffer::is_ad_or_tracking(url)
}

/// An unnamed player page (P21.6a) only when the page has no video of its
/// own: if any candidate is the page's own (a network stream, or a DOM find
/// that is not a frame, a link, a contextual list or another article's card,
/// and not outside the article), every frame goes from `list` and `meta`. A
/// video outside the article (`Some(false)`) is not the page's own: the frame
/// then stays, ahead of it.
fn frames_only_alone(
    mut list: Vec<(u32, String)>,
    mut meta: HashMap<String, StreamMeta>,
) -> (Vec<(u32, String)>, HashMap<String, StreamMeta>) {
    let is_frame = |meta: &HashMap<String, StreamMeta>, u: &str| meta.get(u).is_some_and(|m| m.frame);
    let own = |m: Option<&StreamMeta>| {
        m.is_none_or(|m| !m.frame && !m.link && !m.contextual && !m.elsewhere && m.in_article != Some(false))
    };
    if !list.iter().any(|(_, u)| own(meta.get(u))) {
        return (list, meta);
    }
    let frames: Vec<String> = list.iter().filter(|(_, u)| is_frame(&meta, u)).map(|(_, u)| u.clone()).collect();
    for u in &frames {
        info!("StreamSniffer: the page has its own video; the player page {} is not taken", log_addr(u));
        meta.remove(u);
    }
    list.retain(|(_, u)| !frames.contains(u));
    (list, meta)
}

/// What is left of a progressive file's address when every path token that
/// names a rendition (`SHD`, `fhd`, `720p`, `1280x720`) is `*` (P21.7): the
/// lower-cased host, `/`, the path, and the query without the parameters that
/// only sign or expire an address ([`VOLATILE_QUERY_KEYS`]), sorted. Whole
/// tokens only, split on `/`, `_`, `-` and `.`; the fragment is ignored. Two
/// addresses whose other parameters differ (`?id=111`, `?id=222`) are other
/// files. `None` for anything but an http(s) `.mp4`, `.m4v`, `.mov` or `.webm`.
pub fn rendition_key(url: &str) -> Option<String> {
    let u = reqwest::Url::parse(url).ok()?;
    if !matches!(u.scheme(), "http" | "https") {
        return None;
    }
    let host = u.host_str()?.to_ascii_lowercase();
    let path = u.path();
    let lower = path.to_ascii_lowercase();
    if ![".mp4", ".m4v", ".mov", ".webm"].iter().any(|ext| lower.ends_with(ext)) {
        return None;
    }
    let is_rendition = |t: &str| {
        let t = t.to_ascii_lowercase();
        let digits = |s: &str| (3..=4).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_digit());
        matches!(t.as_str(), "ld" | "sd" | "hd" | "shd" | "fhd" | "uhd" | "hq" | "mq" | "lq")
            || t.strip_suffix('p').is_some_and(digits)
            || t.split_once('x').is_some_and(|(w, h)| digits(w) && digits(h))
    };
    let mut key = host;
    key.push('/');
    let mut token = String::new();
    for c in path.trim_start_matches('/').chars().chain(std::iter::once('/')) {
        if matches!(c, '/' | '_' | '-' | '.') {
            key.push_str(if is_rendition(&token) { "*" } else { &token });
            token.clear();
            key.push(c);
        } else {
            token.push(c);
        }
    }
    key.pop();
    let mut query: Vec<(String, String)> = u
        .query_pairs()
        .filter(|(k, _)| {
            let k = k.to_ascii_lowercase();
            !VOLATILE_QUERY_KEYS.contains(&k.as_str()) && !k.starts_with("x-amz-")
        })
        .map(|(k, v)| (k.into_owned(), v.into_owned()))
        .collect();
    query.sort();
    for (i, (k, v)) in query.iter().enumerate() {
        key.push(if i == 0 { '?' } else { '&' });
        key.push_str(k);
        key.push('=');
        key.push_str(v);
    }
    Some(key)
}

/// The highest score of a declared file that replaces nothing (P21.7): below
/// a `<video>` file (40) and every embed.
const ORPHAN_DECLARED_MAX_SCORE: u32 = 39;

/// Query parameters (lower-cased) that only sign, time-limit or cache-bust an
/// address, never name another file: left out of [`rendition_key`]. Every
/// `x-amz-…` parameter is left out too.
pub(crate) const VOLATILE_QUERY_KEYS: &[&str] = &[
    "token", "t", "e", "exp", "expires", "signature", "sig", "key-pair-id", "policy", "hdnts", "hdnea", "st", "md5",
    "hash", "auth", "_",
];

/// The page's declared videos (P21.7) against what it plays. A declared file
/// with the [`rendition_key`] of other candidates (the player's smaller
/// rendition, found as an element and on the network) takes their place:
/// their best score and their placement (so a card's video stays another
/// story's), and they go. Of two declared with one key the first stays
/// (JSON-LD before the metas). A declared file that replaces nothing stays
/// only when it is the page's one declared address and on the page's own
/// site, scored behind every element and embed; a hub's list of clips is
/// never taken. When a Dailymotion video that is not demoted is on the list,
/// every declared file is the same video: it stays last, marked
/// [`StreamMeta::fallback`], so the job takes it only when Dailymotion is
/// gone and never offers it as a second video. An address the browser
/// requested (`played`) is a stream of its own, not declared.
fn supersede_renditions(
    mut list: Vec<(u32, String)>,
    meta: &HashMap<String, StreamMeta>,
    page_url: &str,
    played: &HashSet<String>,
) -> (Vec<(u32, String)>, HashMap<String, StreamMeta>) {
    let mut meta = meta.clone();
    let is_declared = |meta: &HashMap<String, StreamMeta>, u: &str| meta.get(u).is_some_and(|m| m.declared);
    let mut gone: HashSet<String> = HashSet::new();

    // 1. One declared address per rendition family, the first. One the page
    // requested counts as declared but stays as the stream it is, and takes
    // no family: a declared larger rendition of it replaces it in step 2.
    let mut keys: HashSet<String> = HashSet::new();
    let mut kept: Vec<String> = Vec::new();
    let mut distinct = 0usize;
    for (_, u) in list.iter().filter(|(_, u)| is_declared(&meta, u)) {
        if played.contains(u) {
            distinct += 1;
            continue;
        }
        if rendition_key(u).is_some_and(|k| !keys.insert(k)) {
            gone.insert(u.clone());
        } else {
            distinct += 1;
            kept.push(u.clone());
        }
    }
    for (_, u) in &list {
        if played.contains(u) {
            if let Some(m) = meta.get_mut(u) {
                m.declared = false;
            }
        }
    }

    // 2. Each takes the place of its smaller renditions.
    let mut orphans = Vec::new();
    for d in &kept {
        let Some(key) = rendition_key(d) else {
            orphans.push(d.clone());
            continue;
        };
        let replaced: Vec<(u32, String)> = list
            .iter()
            .filter(|(_, u)| u != d && !is_declared(&meta, u) && rendition_key(u).as_deref() == Some(key.as_str()))
            .cloned()
            .collect();
        if replaced.is_empty() {
            orphans.push(d.clone());
            continue;
        }
        let best = replaced.iter().map(|(s, _)| *s).max().unwrap_or(0);
        let placement = replaced
            .iter()
            .map(|(_, u)| meta.get(u).copied().unwrap_or_default())
            .reduce(StreamMeta::merged)
            .unwrap_or_default();
        meta.insert(d.clone(), StreamMeta { declared: true, ..placement });
        for (s, u) in list.iter_mut() {
            if u == d {
                *s = (*s).max(best);
            }
        }
        for (_, u) in replaced {
            info!("StreamSniffer: {} stands in for its smaller rendition {}", log_addr(d), log_addr(&u));
            gone.insert(u);
        }
    }

    // 3. A declared file that replaces nothing: only the page's one, on its own site.
    let site = omni_core::urlnorm::registrable_domain(page_url);
    for d in orphans {
        let own_site = site.is_some() && omni_core::urlnorm::registrable_domain(&d) == site;
        if distinct != 1 || !own_site {
            info!("StreamSniffer: the page declares {} but does not play it; not taken", log_addr(&d));
            gone.insert(d);
        } else {
            // Behind every element (40) and embed: a declared manifest is
            // not the page's player.
            for (s, u) in list.iter_mut() {
                if *u == d {
                    *s = (*s).min(ORPHAN_DECLARED_MAX_SCORE);
                }
            }
        }
    }
    list.retain(|(_, u)| !gone.contains(u));
    meta.retain(|u, _| !gone.contains(u));

    // 4. Beside a Dailymotion video, a declared file is the same video again:
    // last, and only the fallback.
    let dailymotion = list
        .iter()
        .any(|(_, u)| u.starts_with("https://www.dailymotion.com/video/") && !is_demoted(&meta, u));
    if dailymotion {
        for (s, u) in list.iter_mut() {
            if let Some(m) = meta.get_mut(u.as_str()).filter(|m| m.declared) {
                info!("StreamSniffer: {} is the Dailymotion video's own file; only its fallback", log_addr(u));
                m.fallback = true;
                *s = 1;
            }
        }
    }
    (list, meta)
}

/// The page's own document as answered: the first document request that has
/// a response, in the frame of the first document request (a redirect keeps
/// the frame; an iframe's document has another).
fn main_document(network: &[NetworkEntry]) -> Option<&NetworkEntry> {
    let is_doc = |e: &&NetworkEntry| e.resource_type.as_deref() == Some("Document");
    let first = network.iter().find(is_doc)?;
    network
        .iter()
        .filter(is_doc)
        .filter(|e| e.frame_id == first.frame_id)
        .find(|e| e.mime.is_some())
}

/// What a run that found no stream reports (P15.5): a page that is itself an
/// image, answered 2xx, is a photo; everything else is a page without a
/// video. An expired or hotlink-blocked video often answers 403/404 with an
/// image: that is not a photo, and the original error must stand.
fn nothing_found(network: &[NetworkEntry], addr: String) -> BrowserError {
    let photo = main_document(network).is_some_and(|e| {
        e.status.is_some_and(|s| (200..300).contains(&s))
            && e.mime.as_deref().is_some_and(|m| m.trim().get(..6).is_some_and(|p| p.eq_ignore_ascii_case("image/")))
    });
    if photo {
        BrowserError::IsPhoto(addr)
    } else {
        BrowserError::NoStreamFound(addr)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn doc(url: &str, mime: Option<&str>, frame: &str, kind: &str) -> NetworkEntry {
        NetworkEntry {
            url: url.to_string(),
            method: Some("GET".into()),
            status: mime.map(|_| 200),
            mime: mime.map(str::to_string),
            resource_type: Some(kind.to_string()),
            frame_id: Some(frame.to_string()),
        }
    }

    /// P28.2: whose video a frame played is said only when it can be known.
    #[test]
    fn a_frame_is_a_players_only_at_its_address_or_when_sent_on_alone() {
        let at = |paths: &[&str]| paths.iter().map(|p| format!("https://player.example-video.test{p}")).collect::<Vec<String>>();
        let one = |p: &str| at(&[p]).remove(0);
        let whose = |target: &str, targets: &[&str], players: &[&str], srcs: Option<&[&str]>| {
            let (players, srcs) = (at(players), srcs.map(at));
            player_of_target(&one(target), &at(targets), &players, srcs.as_deref()).cloned()
        };
        // Its own address, whatever the document says and whatever the fragment.
        assert_eq!(whose("/p/1#t=5", &["/p/1#t=5", "/p/2"], &["/p/2", "/p/1"], None), Some(one("/p/1")));
        // Sent on, alone.
        assert_eq!(whose("/embed/1", &["/embed/1"], &["/p/1"], Some(&["/p/1"])), Some(one("/p/1")));
        assert_eq!(whose("/embed/1", &["/embed/1", "/p/2"], &["/p/1", "/p/2"], Some(&["/p/1", "/p/2"])), Some(one("/p/1")));
        // A sidebar's iframe with its own src: beside the article's player, sent on or not there yet.
        assert_eq!(whose("/side/9", &["/side/9"], &["/p/1"], Some(&["/p/1", "/side/9"])), None);
        assert_eq!(whose("/side/9", &["/side/9", "/embed/1"], &["/p/1"], Some(&["/p/1", "/side/9"])), None);
        assert_eq!(whose("/embed/1", &["/side/9", "/embed/1"], &["/p/1"], Some(&["/p/1", "/side/9"])), Some(one("/p/1")));
        // Two frames sent on, or two players without their frame: which is whose is not known.
        assert_eq!(whose("/embed/1", &["/embed/1", "/embed/9"], &["/p/1"], Some(&["/p/1", "/side/9"])), None);
        assert_eq!(whose("/embed/1", &["/embed/1"], &["/p/1", "/p/2"], Some(&["/p/1", "/p/2"])), None);
        // The sidebar's was sent on, and the article's is not there yet, or is at its address.
        assert_eq!(whose("/embed/9", &["/embed/9"], &["/p/1"], Some(&["/p/1", "/side/9"])), None);
        assert_eq!(whose("/embed/9", &["/embed/9", "/p/1"], &["/p/1"], Some(&["/p/1", "/side/9"])), None);
        // The document could not be read.
        assert_eq!(whose("/embed/1", &["/embed/1"], &["/p/1"], None), None);
        // Another host's frame, and an address that is none.
        let players = at(&["/p/1"]);
        for other in ["https://ads.example.test/e/1", "about:blank", ""] {
            assert_eq!(player_of_target(other, &[other.to_string()], &players, Some(&players)), None, "{other}");
        }
    }

    fn is_photo(network: &[NetworkEntry]) -> bool {
        matches!(nothing_found(network, "https://x.example/p".into()), BrowserError::IsPhoto(_))
    }

    /// P15.5: a run that found nothing on a link the browser opened as an
    /// image says it is a photo; on anything else it stays NO_STREAM_FOUND.
    #[test]
    fn nothing_found_on_an_image_document_is_a_photo() {
        let main = "F1";
        for mime in ["image/jpeg", "image/webp", "IMAGE/PNG", "image/avif"] {
            let net = [doc("https://images.example/static/a", Some(mime), main, "Document")];
            assert!(is_photo(&net), "{mime}");
        }
        // A redirect: the first hop has no response of its own, the second is the image.
        let net = [
            doc("https://t.example/r", None, main, "Document"),
            doc("https://img.example/a", Some("image/jpeg"), main, "Document"),
        ];
        assert!(is_photo(&net));
        assert!(matches!(nothing_found(&net, "a".into()), BrowserError::IsPhoto(a) if a == "a"));

        // A page, an unknown answer, or nothing seen at all: no video, as before.
        for net in [
            vec![doc("https://news.example/a", Some("text/html"), main, "Document")],
            vec![doc("https://news.example/a", None, main, "Document")],
            vec![doc("https://news.example/a", Some(""), main, "Document")],
            vec![],
        ] {
            assert!(!is_photo(&net), "{net:?}");
            assert!(matches!(nothing_found(&net, "a".into()), BrowserError::NoStreamFound(_)));
        }
        // An expired or hotlink-blocked video answering with an error image is not a photo:
        // the original error stands. Nor is an image with no status seen.
        for (status, mime) in [(Some(403), "image/png"), (Some(404), "image/jpeg"), (Some(500), "image/gif"), (None, "image/jpeg")] {
            let mut e = doc("https://cdn.example/v/abc", Some(mime), main, "Document");
            e.status = status;
            assert!(!is_photo(&[e]), "{status:?} {mime}");
        }
        let mut ok = doc("https://img.example/a", Some("image/jpeg"), main, "Document");
        ok.status = Some(203);
        assert!(is_photo(&[ok]), "any 2xx");
        // An article full of pictures, or with an iframe that is an image, is still an article.
        let net = [
            doc("https://news.example/a", Some("text/html"), main, "Document"),
            doc("https://news.example/pic.jpg", Some("image/jpeg"), main, "Image"),
            doc("https://ads.example/banner", Some("image/gif"), "F2", "Document"),
        ];
        assert!(!is_photo(&net));
    }

    /// P17.18: a budgeted sniff's wait for a browser comes out of its budget.
    #[test]
    fn a_budgeted_sniff_runs_for_what_the_slot_wait_left() {
        assert_eq!(sniff_secs_after_wait(25, Duration::ZERO), 25, "a free slot: the run is as before");
        assert_eq!(sniff_secs_after_wait(25, Duration::from_millis(10_400)), 14);
        assert_eq!(sniff_secs_after_wait(25, Duration::from_secs(30)), 1);
    }

    /// A real launch failure cannot be forced here (the browser paths are fixed), so this keeps the
    /// context the self-test's red `browser` line reads (P2.13) on the launch inside `self_test`.
    #[test]
    fn the_self_test_marks_a_failed_launch_as_sandboxed_launch_failed() {
        let src = include_str!("sniffer.rs");
        let body = &src[src.find("pub async fn self_test()").expect("self_test")..];
        // Up to the next function (the file may be CRLF on disk, so no newline-based end).
        let body = &body[..body.find("pub async fn extract_media_bundle").expect("the next function")];
        assert!(body.contains("HeadlessBrowserManager::launch().await.context(SANDBOXED_LAUNCH_FAILED)?"), "{body}");
    }

    /// Production source only (everything before the test module).
    fn production_source() -> &'static str {
        include_str!("sniffer.rs").split("#[cfg(test)]").next().unwrap()
    }

    #[test]
    fn the_log_shows_host_and_path_never_the_query() {
        assert_eq!(log_addr("https://cdn.example/v/a.m3u8?token=SECRET&x=1#frag"), "cdn.example/v/a.m3u8");
        assert_eq!(log_addr("//cdn.example/p?token=SECRET"), "cdn.example/p");
        assert!(!log_addr("not a url?token=SECRET").contains("SECRET"));
    }

    #[test]
    fn no_log_line_prints_a_raw_address() {
        let production = production_source();
        for mac in ["info!(", "warn!("] {
            let mut rest = production;
            while let Some(i) = rest.find(mac) {
                rest = &rest[i + mac.len()..];
                let end = [");", "),
", ")
"].iter().filter_map(|p| rest.find(p)).min().unwrap_or(rest.len());
                let call = &rest[..end];
                for raw in ["req_url", "best_url", "target_url", "{url}", "{raw}"] {
                    assert!(!call.contains(raw) || call.contains("log_addr("), "{mac} prints `{raw}` raw: {call}");
                }
            }
        }
    }

    #[test]
    fn a_selector_is_never_formatted_into_script_text() {
        let production = production_source();
        assert!(production.contains("CLICK_FN") && production.contains("SCROLL_FN"));
        let mut rest = production;
        while let Some(i) = rest.find("format!(") {
            rest = &rest[i + 8..];
            let call = rest.split(");").next().unwrap_or("");
            assert!(!call.contains("querySelector("), "a format! builds a selector lookup: {call}");
        }
        assert!(!CLICK_FN.contains("{}") && !SCROLL_FN.contains("{}"));
        // The fixed functions are never built from other text.
        for line in production.lines().filter(|l| l.contains("CLICK_FN") || l.contains("SCROLL_FN")) {
            for bad in ["format!", ".replace(", "concat!", " + ", "push_str", "&format"] {
                assert!(!line.contains(bad), "`{bad}` on a line with a fixed live function: {line}");
            }
        }
    }

    #[test]
    fn a_live_selector_reaches_the_browser_only_as_a_call_argument() {
        let production = production_source();
        let start = production.find("async fn run_live_actions").unwrap();
        let end = production.find("async fn sniff(").unwrap();
        let live = &production[start..end];
        // No script is evaluated in the live code: the only Runtime.evaluate is the fixed `document`.
        assert!(!live.contains(".evaluate("), "page.evaluate in the live code");
        assert_eq!(live.matches(".expression(").count(), 1);
        assert!(live.contains(".expression(\"document\")"));
        // The selector is handed over in exactly one place, as a call argument value.
        assert_eq!(live.matches("Value::String(css").count(), 1);
        assert!(live.contains("CallArgument::builder().value(Value::String(css.to_string()))"));
        assert!(live.contains("call_on_document(page, CLICK_FN, css)") && live.contains("call_on_document(page, SCROLL_FN, css)"));
        // `function_declaration` takes only the fixed `&'static str` parameter.
        assert!(live.contains("function: &'static str") && live.contains(".function_declaration(function)"));
    }

    #[test]
    fn a_canonical_is_followed_only_when_it_is_another_page_of_the_same_site() {
        let cur = "https://www.example.gr/news/a-story?utm_source=x";
        assert_eq!(canonical_target(cur, "https://www.example.gr/news/a-story-full").as_deref(), Some("https://www.example.gr/news/a-story-full"));
        // Another subdomain of the same registrable domain is the same site.
        assert!(canonical_target(cur, "https://amp.example.gr/news/a-story-amp").is_some());
        // The same page once normalised (tracking query, fragment, case): nothing to visit.
        assert_eq!(canonical_target(cur, "https://WWW.example.gr/news/a-story#top"), None);
        // Another site is never followed; nor is a non-web address.
        assert_eq!(canonical_target(cur, "https://other.example.com/news/a-story"), None);
        assert_eq!(canonical_target(cur, "javascript:alert(1)"), None);
        assert_eq!(canonical_target(cur, "not an address"), None);
        // IP hosts have no domain: exact host or nothing.
        assert!(canonical_target("http://10.0.0.1:80/a", "http://10.0.0.1:80/b").is_some());
        assert_eq!(canonical_target("http://10.0.0.1/a", "http://11.0.0.1/b"), None);
        assert_eq!(canonical_target("http://127.0.0.1:1/a", "http://localhost:1/b"), None);
    }

    #[test]
    fn a_canonical_that_is_a_root_or_a_listing_above_the_page_is_not_followed() {
        let cur = "https://www.example.gr/news/a-story";
        assert_eq!(canonical_target(cur, "https://www.example.gr/"), None);
        assert_eq!(canonical_target(cur, "https://www.example.gr"), None);
        assert_eq!(canonical_target(cur, "https://www.example.gr/news"), None);
        assert_eq!(canonical_target(cur, "https://www.example.gr/news/"), None);
        // A longer name that merely starts the same is a different page, not an ancestor.
        assert!(canonical_target(cur, "https://www.example.gr/news/a-story-full").is_some());
        assert!(canonical_target("https://www.example.gr/news/a-story-amp", "https://www.example.gr/news/a-story").is_some());
        // The same path without the parameter that picks the video is a listing.
        assert_eq!(canonical_target("https://www.example.gr/videos?id=123", "https://www.example.gr/videos"), None);
        assert_eq!(canonical_target("https://www.example.gr/video.php?v=abc&page=2", "https://www.example.gr/video.php?v=abc"), None);
        assert_eq!(canonical_target("https://www.example.gr/videos?id=123", "https://www.example.gr/videos?id=123&utm_source=x"), None);
        assert!(canonical_target("https://www.example.gr/videos?id=123", "https://www.example.gr/videos/123").is_some());
        assert!(canonical_target("https://www.example.gr/videos?id=123", "https://www.example.gr/videos?id=456").is_some());
        // Sibling and AMP-to-article still work.
        assert!(canonical_target("https://www.example.gr/news/b-story", "https://www.example.gr/news/a-story").is_some());
        // urlnorm already treats <article>/amp and ?amp as the article itself: no second visit.
        assert_eq!(canonical_target("https://www.example.gr/news/a-story/amp", "https://www.example.gr/news/a-story"), None);
        assert!(canonical_target("https://www.example.gr/amp/news/a-story", "https://www.example.gr/news/a-story").is_some());
    }

    #[test]
    fn the_blocked_url_patterns_never_include_one_that_blocks_the_page_itself() {
        let all = UnifiedAdBlocker::new(std::path::PathBuf::new()).generate_cdp_blocked_patterns();
        let page = "https://www.example.gr/news/vast-majority-of-voters";
        assert!(all.iter().any(|p| glob_matches(p, page)), "the fixture must hit a pattern");
        let kept = patterns_not_matching(all.clone(), page);
        assert!(kept.iter().all(|p| !glob_matches(p, page)));
        assert_eq!(kept.len(), all.len() - all.iter().filter(|p| glob_matches(p, page)).count());
        assert!(kept.iter().any(|p| p.contains("doubleclick")));
        assert!(glob_matches("*teads.tv*", "https://s.teads.tv/x"));
        assert!(!glob_matches("*teads.tv*", "https://example.gr/x"));
        assert!(glob_matches("*/ads/*", "https://example.gr/ads/a"));
    }

    /// P17.17: both page loads take their patterns from `blocked_patterns_for`,
    /// which spares the page itself and keeps blocking the ad hosts.
    #[test]
    fn blocked_patterns_for_spares_the_page_and_keeps_the_ad_hosts() {
        init_blocker();
        for page in ["https://www.example.gr/news/vast-majority-of-voters", "https://www.example.gr/ads/story-about-ads"] {
            let kept = blocked_patterns_for(page);
            assert!(kept.iter().all(|p| !glob_matches(p, page)), "a pattern blocks {page}");
            assert!(kept.iter().any(|p| p.contains("doubleclick")), "no doubleclick pattern for {page}");
            assert!(kept.iter().any(|p| p == "*/vpaid*"), "no */vpaid* pattern for {page}");
        }
    }

    /// P17.17: the diagnostic run installs the same patterns as the sniff and
    /// gives consent in every frame, each round bounded.
    #[test]
    fn the_diagnostic_run_blocks_and_consents_like_the_sniff() {
        let production = production_source();
        assert_eq!(production.matches("generate_cdp_blocked_patterns(").count(), 1);
        let start = production.find("async fn diagnose_page(").unwrap();
        let end = production.find("async fn run_live_actions").unwrap();
        let diag = &production[start..end];
        assert!(diag.contains("blocked_patterns_for(target_url)"));
        assert!(!diag.contains("evaluate(COOKIE_BYPASS_JS)"));
        assert_eq!(diag.matches("consent_all_frames(").count(), 2);
        for line in diag.lines().filter(|l| l.contains("consent_all_frames(")) {
            assert!(line.contains("timeout"), "an unbounded consent round: {line}");
        }
        let start = production.find("async fn sniff_page(").unwrap();
        let end = production.find("async fn consent_all_frames").unwrap();
        assert!(production[start..end].contains("blocked_patterns_for(target_url)"));
    }

    #[test]
    fn a_page_address_that_is_not_http_falls_back() {
        assert_eq!(http_url_or(Some("about:blank".into()), "https://a.gr/x"), "https://a.gr/x");
        assert_eq!(http_url_or(Some("chrome-error://chromewebdata/".into()), "https://a.gr/x"), "https://a.gr/x");
        assert_eq!(http_url_or(None, "https://a.gr/x"), "https://a.gr/x");
        assert_eq!(http_url_or(Some("https://a.gr/y".into()), "https://a.gr/x"), "https://a.gr/y");
    }

    #[test]
    fn only_the_normal_sniff_returns_the_page_to_the_top() {
        assert!(LAZY_SCROLL_JS.contains("scrollTo(0, 0)"));
        assert!(!LAZY_SCROLL_KEEP_JS.contains("scrollTo(0, 0)"));
        // Both do the per-element pass and the stepped window scroll.
        for js in [LAZY_SCROLL_JS, LAZY_SCROLL_KEEP_JS] {
            assert!(js.contains("scrollIntoView") && js.contains("y += 800") && js.contains("v.play()"));
        }
    }

    #[test]
    fn the_consent_and_lazy_scripts_are_fixed_text_run_in_every_frame() {
        let production = production_source();
        // One lazy script body for both paths (per-element pass, then the stepped scroll).
        assert_eq!(production.matches("evaluate(LAZY_SCROLL_JS)").count(), 2);
        assert_eq!(production.matches("evaluate(LAZY_SCROLL_KEEP_JS)").count(), 1);
        assert!(!production.contains("let lazy_scroll_js") && !production.contains("let scroll_js") && !production.contains("let play_js"));
        let start = production.find("async fn consent_all_frames").unwrap();
        let end = production.find("async fn canonical_to_follow").unwrap();
        let frames = &production[start..end];
        assert!(frames.contains(".expression(COOKIE_BYPASS_JS)") && !frames.contains("format!"));
        for sel in ["sp_choice_type_11", "button[title=\"Accept all\"]", "qc-cmp2-summary-buttons", "CybotCookiebot", "ΑΠΟΔΕΧΟΜΑΙ", "ΑΠΟΔΟΧΗ", "ΣΥΜΦΩΝΩ"] {
            assert!(COOKIE_BYPASS_JS.contains(sel), "consent script lacks {sel}");
        }
    }

    #[test]
    fn a_live_run_is_complete_only_when_every_action_did_its_job() {
        use LiveAction::*;
        let acts = [Click("a".into()), Wait(1), ScrollTo("b".into())];
        let ok = |o: &[&str]| live_outcomes_ok(&acts, &o.iter().map(|s| s.to_string()).collect::<Vec<_>>());
        assert!(ok(&["clicked", "waited", "scrolled"]));
        assert!(!ok(&["missing", "waited", "scrolled"]));
        assert!(!ok(&["clicked", "waited", "error"]));
        assert!(!ok(&["clicked", "waited"]), "cut short");
        assert!(!ok(&["clicked", "waited", "scrolled", "x"]));
        assert!(!ok(&["scrolled", "waited", "clicked"]));
    }

    #[test]
    fn only_a_missing_target_on_a_clean_page_is_a_conclusive_miss() {
        use LiveAction::*;
        let acts = [Click("a".into()), Wait(1)];
        let run = |o: &[&str], page_ok: bool| {
            let outcomes: Vec<String> = o.iter().map(|s| s.to_string()).collect();
            let complete = page_ok && live_outcomes_ok(&acts, &outcomes);
            classify_live_run(&acts, &Diagnostic { live_actions: outcomes, complete, live_page_ok: page_ok, live_ready_before: true, ..Default::default() })
        };
        assert_eq!(run(&["clicked", "waited"], true), LiveRun::Complete);
        assert_eq!(run(&["missing", "waited"], true), LiveRun::Missing);
        assert_eq!(run(&["missing", "waited"], false), LiveRun::Inconclusive, "page not read properly / left");
        assert_eq!(run(&["timeout", "waited"], true), LiveRun::Inconclusive);
        assert_eq!(run(&["error", "waited"], true), LiveRun::Inconclusive);
        assert_eq!(run(&["refused"], true), LiveRun::Inconclusive);
        assert_eq!(run(&["missing"], true), LiveRun::Inconclusive, "cut short");
        assert_eq!(run(&["missing", "waited", "skipped"], true), LiveRun::Inconclusive);
        assert_eq!(run(&[], true), LiveRun::Inconclusive);
    }

    #[test]
    fn a_page_still_loading_before_the_first_action_is_never_a_conclusive_miss() {
        let acts = [LiveAction::Click("a".into())];
        let d = |ready: bool| Diagnostic {
            live_actions: vec!["missing".into()],
            live_page_ok: true,
            live_ready_before: ready,
            ..Default::default()
        };
        assert_eq!(classify_live_run(&acts, &d(true)), LiveRun::Missing, "interactive or complete");
        assert_eq!(classify_live_run(&acts, &d(false)), LiveRun::Inconclusive, "loading, or unknown");
    }

    #[tokio::test]
    async fn a_diagnostic_run_that_could_not_launch_is_incomplete() {
        let (snap, diag) = StreamSniffer::diagnose_with(Err(anyhow!("no browser here")), "https://news.example/a", 5, &[]).await;
        assert!(!diag.complete, "a run that saw nothing must not read as a clean page");
        assert!(snap.network.is_empty() && snap.html.is_none());
        let e = crate::evidence::classify(&snap, &[], Some(&diag), |_| false);
        assert!(!e.diagnosed);
    }

    fn browser_installed() -> bool {
        [
            r"C:\Program Files\Google\Chrome\Application\chrome.exe",
            r"C:\Program Files (x86)\Google\Chrome\Application\chrome.exe",
            r"C:\Program Files (x86)\Microsoft\Edge\Application\msedge.exe",
            r"C:\Program Files\Microsoft\Edge\Application\msedge.exe",
        ]
        .iter()
        .any(|p| std::path::Path::new(p).exists())
    }

    /// P17.16: a page whose main thread hangs is cut at the sniff's time plus
    /// its overrun, and the run still hands back what the browser saw.
    #[tokio::test]
    async fn a_cut_sniff_returns_timeout_and_keeps_the_network_log() {
        if !browser_installed() {
            eprintln!("WARNING: skipping sniff cut test -- no Chrome/Edge installed");
            return;
        }
        init_blocker();
        const BUSY: &str = "<!doctype html><title>busy</title><script>setTimeout(() => { for(;;){} }, 800);</script>";
        let app = axum::Router::new().route("/busy", axum::routing::get(|| async { axum::response::Html(BUSY) }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let url = format!("http://{addr}/busy");

        let mut s = HeadlessBrowserManager::launch().await.expect("the browser starts");
        let started = std::time::Instant::now();
        let mut check = EmbedCheck::NotAsked;
        let run = StreamSniffer::sniff_within(&s.browser, &url, 8, Duration::from_secs(3), Look::default(), &mut check);
        let sniffed = tokio::time::timeout(Duration::from_secs(120), run).await;
        let elapsed = started.elapsed();
        s.shutdown().await;
        server.abort();
        let sniffed = sniffed.expect("the sniff stalled");
        eprintln!("cut sniff returned after {elapsed:?}");

        assert!(elapsed < Duration::from_secs(8 + 3 + 10), "{elapsed:?}");
        let err = sniffed.media.expect_err("a hung page has no video");
        assert!(matches!(err.downcast_ref::<BrowserError>(), Some(BrowserError::Timeout(_))), "{err:#}");
        assert!(
            sniffed.snapshot.network.iter().any(|n| n.url.ends_with("/busy")),
            "network: {:?}",
            sniffed.snapshot.network
        );
    }

    /// P17.16 (review): a glomex look-up the pass had no time left for is
    /// asked again on the next pass, not dropped for the rest of the sniff.
    /// The deadline is already past, so no request is ever started.
    #[tokio::test]
    async fn a_glomex_lookup_cut_by_the_pass_limit_is_asked_again() {
        let auto = "https://player.glomex.com/integration/1/iframe-player.html?integrationId=i1&playlistId=auto";
        let items = vec![serde_json::json!({ "type": "glomex", "url": auto })];
        let candidates = Mutex::new(Vec::new());
        let meta = Mutex::new(HashMap::new());
        let mut handled: HashMap<String, Option<String>> = HashMap::new();
        // A look-up that failed on its own earlier stays handled.
        handled.insert("https://player.glomex.com/old".into(), None);
        let spent = tokio::time::Instant::now();
        StreamSniffer::add_dom_items_until(&items, &candidates, &meta, &mut handled, "https://news.example/a", spent).await;
        assert!(!handled.contains_key(auto), "the cut look-up must be asked again: {handled:?}");
        assert!(handled.contains_key("https://player.glomex.com/old"));
        assert!(candidates.lock().await.is_empty());
    }

    /// P17.16: no script run in the page and no glomex look-up is awaited
    /// without a limit of its own.
    #[test]
    fn every_page_call_in_the_sniff_is_bounded() {
        let production = production_source();
        let start = production.find("async fn sniff_page(").unwrap();
        let end = production.find("async fn consent_all_frames").unwrap();
        for line in production[start..end].lines() {
            if line.contains(".evaluate(") || line.contains("get_cookies(") {
                assert!(line.contains("timeout("), "an unbounded page call: {line}");
            }
        }
        let start = production.find("async fn add_dom_items").unwrap();
        let body = &production[start..];
        let body = &body[..body.find("\n}").unwrap_or(body.len())];
        assert!(body.contains("glomex::resolve("));
        for line in body.lines().filter(|l| l.contains("glomex::resolve(")) {
            assert!(line.contains("timeout_at("), "an unbounded glomex look-up: {line}");
        }
    }

    /// The blocker is process-wide and no longer self-initializes from a
    /// CWD-relative path (plan P0.1). Point it at a scratch directory; with no
    /// cached lists present it falls back to the built-in seed domains, which
    /// is what these scoring tests exercise.
    fn init_blocker() {
        crate::adblock::UnifiedAdBlocker::init(
            std::env::temp_dir().join("omni-adblock-unit-tests"),
        );
    }

    #[test]
    fn test_is_ad_or_tracking() {
        init_blocker();
        assert!(StreamSniffer::is_ad_or_tracking(
            "https://cdn.exitbee.com/user-template-uploads/HOTB_Survive_16x9-1-_1789034729.mp4"
        ));
        assert!(StreamSniffer::is_ad_or_tracking(
            "https://securepubads.g.doubleclick.net/gampad/ads?env=vp&gdfp_req=1"
        ));
        assert!(StreamSniffer::is_ad_or_tracking(
            "https://s.teads.tv/media/vast.xml"
        ));
        assert!(StreamSniffer::is_ad_or_tracking(
            "https://ads.smartadserver.com/diff/123/vast.json"
        ));
        assert!(StreamSniffer::is_ad_or_tracking(
            "https://www.newsbomb.gr/static/images/logo.png"
        ));

        // Greek ad servers
        assert!(StreamSniffer::is_ad_or_tracking(
            "https://ads.e-go.gr/gbanner/sponsor.png"
        ));
        assert!(StreamSniffer::is_ad_or_tracking(
            "https://astrack.mediacdn.com/ipquery?siteorigin=sportfm"
        ));

        // Legitimate broadcast media streams
        assert!(!StreamSniffer::is_ad_or_tracking(
            "https://stream.star.gr/star/live/master.m3u8"
        ));
        assert!(!StreamSniffer::is_ad_or_tracking(
            "https://video.twimg.com/amplify_video/2100498150641283072/pl/avc1/master.m3u8"
        ));
        assert!(!StreamSniffer::is_ad_or_tracking(
            "https://videostream.protothema.gr/vod/hls/video.m3u8"
        ));
        assert!(!StreamSniffer::is_ad_or_tracking(
            "https://player.glomex.com/integration/1/iframe-player.html?playlistId=v-123"
        ));
    }

    #[test]
    fn test_score_stream_url() {
        init_blocker();
        assert_eq!(
            StreamSniffer::score_stream_url("https://stream.star.gr/star/live/master.m3u8"),
            100
        );
        assert_eq!(
            StreamSniffer::score_stream_url("https://dash.news.com/video/manifest.mpd"),
            90
        );
        assert_eq!(
            StreamSniffer::score_stream_url(
                "https://video.twimg.com/amplify_video/2100498150641283072/vid/avc1/video.mp4"
            ),
            85
        );
        assert_eq!(
            StreamSniffer::score_stream_url("https://cdn.example.com/videos/sample.mp4"),
            40
        );
        // Ad should score 0
        assert_eq!(
            StreamSniffer::score_stream_url(
                "https://cdn.exitbee.com/user-template-uploads/HOTB_Survive_16x9-1-_1789034729.mp4"
            ),
            0
        );
    }

    /// neakriti.gr, 2026-10-05: the network saw the stream of the clip a
    /// contextual player played, and the same clip was found as its player.
    /// One video, not two, and the player URL is the one downloaded.
    #[test]
    fn a_glomex_clip_seen_as_player_and_as_stream_is_one_candidate() {
        let player = "https://player.glomex.com/integration/1/iframe-player.html?integrationId=eexbs17mbtfi1y9&playlistId=v-dlso19wczcdl";
        let stream = "https://video-cdn-jwt-new.mes.glomex.cloud/v2/77a350/v-dlso19wczcdl/eyJ0.eyJl.-wps/stream.mp4";
        let other = "https://video-cdn-jwt-new.mes.glomex.cloud/v2/77a350/v-another/eyJ0.eyJl.-wps/stream.mp4";
        let tiktok = "https://www.tiktok.com/@someone/video/7690626350159318305";
        let (out, _) = final_candidates(
            vec![(80, stream.into()), (95, player.into()), (80, other.into()), (95, tiktok.into())],
            &HashMap::new(),
        );
        let urls: Vec<&str> = out.iter().map(|(_, u)| u.as_str()).collect();
        assert_eq!(urls, vec![player, tiktok, other]);
    }

    /// P3.14: the order the primary is chosen in.
    #[test]
    fn a_contextual_playlist_and_an_out_of_article_embed_rank_below_the_articles_own() {
        let fb = "https://www.facebook.com/someone/videos/1/";
        let yt = "https://www.youtube.com/watch?v=sIdEbAr0001";
        let cl = "https://player.glomex.com/integration/1/iframe-player.html?integrationId=i1&playlistId=cl-abc";
        let m = |in_article, contextual| StreamMeta { in_article, contextual, ..Default::default() };
        let dom: HashMap<String, StreamMeta> =
            [(fb.to_string(), m(Some(true), false)), (yt.to_string(), m(Some(false), false)), (cl.to_string(), m(Some(true), true))].into();
        // Found in the order the page lists them: glomex, widget, article video.
        let (out, meta) = final_candidates(vec![(95, cl.into()), (95, yt.into()), (95, fb.into())], &dom);
        let urls: Vec<&str> = out.iter().map(|(_, u)| u.as_str()).collect();
        assert_eq!(urls, vec![fb, yt, cl]);
        assert_eq!(meta[cl].rank(true), 2);
        // A lower score does not put a widget's video ahead of the article's own.
        let (out, _) = final_candidates(vec![(95, yt.into()), (40, fb.into())], &dom);
        assert_eq!(out[0].1, fb);
        // The control: alone, the contextual playlist is still the primary.
        let (out, _) = final_candidates(vec![(95, cl.into())], &dom);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].1, cl);
    }

    #[test]
    fn the_stream_a_contextual_player_plays_is_contextual_too() {
        let cl = "https://player.glomex.com/integration/1/iframe-player.html?integrationId=i1&playlistId=cl-abc";
        let cdn = "https://video-cdn-jwt-new.mes.glomex.cloud/v2/77a350/v-live0000001/eyJ0.eyJl.-wps/master.m3u8";
        let x = "https://x.com/i/status/1900000000000000001";
        let dom: HashMap<String, StreamMeta> =
            [(cl.to_string(), StreamMeta { in_article: Some(true), contextual: true, ..Default::default() })].into();
        let (out, meta) = final_candidates(vec![(100, cdn.into()), (95, cl.into()), (95, x.into())], &dom);
        assert_eq!(out[0].1, x, "{out:?}");
        assert!(meta[cdn].contextual);
        // Without a contextual player on the page the same stream is just a stream.
        let (out, meta) = final_candidates(vec![(100, cdn.into()), (95, x.into())], &HashMap::new());
        assert_eq!(out[0].1, cdn);
        assert!(meta.is_empty());
    }

    #[test]
    fn an_outside_embed_is_demoted_only_below_in_article_ones_never_below_unknowns_alone() {
        let yt = "https://www.youtube.com/watch?v=sIdEbAr0001";
        let preroll = "https://cdn.news.example/preroll.mp4";
        let dom: HashMap<String, StreamMeta> =
            [(yt.to_string(), StreamMeta { in_article: Some(false), contextual: false, ..Default::default() })].into();
        // Nothing in the article to prefer: the score decides, as before.
        let (out, _) = final_candidates(vec![(95, yt.into()), (40, preroll.into())], &dom);
        assert_eq!(out[0].1, yt);
        let (out, _) = final_candidates(vec![(100, preroll.into()), (95, yt.into())], &dom);
        assert_eq!(out[0].1, preroll);
        // An unknown placement is not "outside".
        let dom: HashMap<String, StreamMeta> = [(yt.to_string(), StreamMeta::default())].into();
        let (out, _) = final_candidates(vec![(95, yt.into()), (40, preroll.into())], &dom);
        assert_eq!(out[0].1, yt);
    }

    /// An `auto` glomex player resolves to the article's own clip (neakriti.gr):
    /// neither the clip's player URL nor its CDN stream is contextual or
    /// demoted, and the order is the plain score order.
    #[test]
    fn a_resolved_auto_glomex_clip_is_an_ordinary_candidate() {
        let embed = glomex::GlomexEmbed { integration_id: Some("i1".into()), playlist_id: "auto".into() };
        assert!(!embed.is_contextual_list());
        // What `add_dom_items` stores for it: the resolved clip's player URL.
        let clip = glomex::GlomexEmbed { integration_id: Some("i1".into()), playlist_id: "v-dlso19wczcdl".into() }.embed_url();
        let cdn = "https://video-cdn-jwt-new.mes.glomex.cloud/v2/77a350/v-another0001/eyJ0.eyJl.-wps/master.m3u8";
        let yt = "https://www.youtube.com/watch?v=aRtIcLeVid1";
        let contextual = embed.is_contextual_list();
        let dom: HashMap<String, StreamMeta> = [
            (clip.clone(), StreamMeta { in_article: Some(true), contextual, ..Default::default() }),
            (yt.to_string(), StreamMeta { in_article: Some(true), contextual: false, ..Default::default() }),
        ]
        .into();
        let (out, meta) = final_candidates(vec![(95, clip.clone()), (100, cdn.into()), (95, yt.into())], &dom);
        let urls: Vec<&str> = out.iter().map(|(_, u)| u.as_str()).collect();
        assert_eq!(urls, vec![cdn, clip.as_str(), yt]);
        assert!(meta.values().all(|m| !m.contextual), "{meta:?}");
    }

    /// P3.14: a platform link in the page header is behind every embed and
    /// stream, but a lone one is still the primary and one in the article body is ordinary.
    #[test]
    fn a_link_outside_the_article_body_ranks_behind_embeds_but_a_lone_one_stays() {
        let show = "https://www.youtube.com/watch?v=sTuDiOsHoW1";
        let fb = "https://www.facebook.com/examplepage/videos/4242424242/";
        let link = |in_article| StreamMeta { in_article, link: true, ..Default::default() };
        let dom: HashMap<String, StreamMeta> = [(show.to_string(), link(None))].into();
        let (out, _) = final_candidates(vec![(95, show.into()), (95, fb.into())], &dom);
        assert_eq!(out[0].1, fb);
        let (out, _) = final_candidates(vec![(95, show.into())], &dom);
        assert_eq!(out[0].1, show);
        // Inside the article body a link is as good as an embed (page order).
        let dom: HashMap<String, StreamMeta> = [(show.to_string(), link(Some(true)))].into();
        let (out, _) = final_candidates(vec![(95, show.into()), (95, fb.into())], &dom);
        assert_eq!(out[0].1, show);
    }

    /// `is_demoted` is true exactly for the candidates `final_candidates`
    /// sorts behind the page's non-demoted ones.
    #[test]
    fn is_demoted_agrees_with_what_final_candidates_puts_behind() {
        let fb = "https://www.facebook.com/someone/videos/1/";
        let yt_out = "https://www.youtube.com/watch?v=sIdEbAr0001";
        let cl = "https://player.glomex.com/integration/1/iframe-player.html?integrationId=i1&playlistId=cl-abc";
        let link = "https://www.youtube.com/watch?v=sTuDiOsHoW1";
        let net = "https://cdn.news.example/master.m3u8";
        let m = |in_article, contextual, link| StreamMeta { in_article, contextual, link, elsewhere: false, declared: false, fallback: false, frame: false, embedded: false };
        let all: Vec<(u32, String)> = vec![
            (95, cl.into()), (95, link.into()), (95, yt_out.into()), (100, net.into()), (95, fb.into()),
        ];
        // An in-article video exists: contextual, outside embed and outside link are demoted.
        let dom: HashMap<String, StreamMeta> = [
            (fb.to_string(), m(Some(true), false, false)),
            (yt_out.to_string(), m(Some(false), false, false)),
            (cl.to_string(), m(Some(true), true, false)),
            (link.to_string(), m(None, false, true)),
        ]
        .into();
        let (out, meta) = final_candidates(all.clone(), &dom);
        let flags: Vec<bool> = out.iter().map(|(_, u)| is_demoted(&meta, u)).collect();
        // Demoted ones are all after the non-demoted ones, and only the right ones are.
        assert_eq!(flags, vec![false, false, true, true, true], "{out:?}");
        assert!(!is_demoted(&meta, fb) && !is_demoted(&meta, net));
        assert!(is_demoted(&meta, yt_out) && is_demoted(&meta, cl) && is_demoted(&meta, link));
        // Nothing in the article: an outside embed is not demoted (the score decides); a contextual list and an outside link still are.
        let dom: HashMap<String, StreamMeta> = [
            (yt_out.to_string(), m(Some(false), false, false)),
            (cl.to_string(), m(None, true, false)),
            (link.to_string(), m(Some(false), false, true)),
        ]
        .into();
        let (out, meta) = final_candidates(all, &dom);
        assert!(!is_demoted(&meta, yt_out) && !is_demoted(&meta, net));
        assert!(is_demoted(&meta, cl) && is_demoted(&meta, link));
        let flags: Vec<bool> = out.iter().map(|(_, u)| is_demoted(&meta, u)).collect();
        assert_eq!(flags, vec![false, false, false, true, true], "{out:?}");
    }

    // P18.20. Invented ids; the media path shape (`/<id>/v3/…`) is invented
    // too: the vendor's real media path was not observed.
    const CNX_ID: &str = "11111111-2222-4333-8444-555555555555";
    const CNX_OTHER: &str = "99999999-8888-4777-8666-555555555555";

    fn cnx_pass() -> VendorPass {
        VendorPass { media_ids: vec![CNX_ID.to_string()] }
    }

    /// KEY (P18.20): a Connatix stream scores only inside the pass for its
    /// own embed id; the built-in block still holds everywhere else.
    #[test]
    fn a_connatix_stream_scores_only_inside_its_pass() {
        init_blocker();
        let pass = cnx_pass();
        let u = format!("https://vid.connatix.com/{CNX_ID}/v3/playlist.m3u8");
        assert_eq!(StreamSniffer::score_stream_url(&u), 0, "the built-in block must still hold");
        assert_eq!(StreamSniffer::score_candidate(&u, None), 0, "no pass, no score");
        assert_eq!(StreamSniffer::score_candidate(&u, Some(&pass)), 100);
        let other = format!("https://vid.connatix.com/{CNX_OTHER}/v3/playlist.m3u8");
        assert_eq!(StreamSniffer::score_candidate(&other, Some(&pass)), 0, "another embed's media");
        let ad = format!("https://gcdn.2mdn.net/x/{CNX_ID}/a.mp4");
        assert_eq!(StreamSniffer::score_candidate(&ad, Some(&pass)), 0, "an ad host with the id in its path");
        let hi = format!("https://vid.connatix.com/{CNX_ID}/v3/1080_h264.mp4");
        let lo = format!("https://vid.connatix.com/{CNX_ID}/v3/360_h264.mp4");
        assert!(StreamSniffer::score_candidate(&hi, Some(&pass)) > StreamSniffer::score_candidate(&lo, Some(&pass)));
        assert!(StreamSniffer::score_candidate(&lo, Some(&pass)) > 0);
        // An ordinary stream scores as always inside the pass.
        let plain = "https://stream.star.gr/star/live/master.m3u8";
        assert_eq!(StreamSniffer::score_candidate(plain, Some(&pass)), StreamSniffer::score_stream_url(plain));
    }

    #[test]
    fn lifting_removes_only_the_connatix_pattern() {
        init_blocker();
        let page = "https://www.example.gr/news/a-story";
        let input = blocked_patterns_for(page);
        assert!(input.iter().any(|p| p == vendor::CONNATIX_CDP_PATTERN), "the pattern must be in the global list");
        let lifted = vendor::lift_patterns(input.clone(), Some(&cnx_pass()));
        assert!(!lifted.iter().any(|p| p == "*connatix.com*"));
        assert!(lifted.iter().any(|p| p.contains("doubleclick")));
        assert!(lifted.iter().any(|p| p == "*/vpaid*"));
        assert_eq!(lifted.len(), input.len() - 1);
        assert_eq!(vendor::lift_patterns(input.clone(), None), input);
    }

    fn sniffed_with(streams: &[&str], meta: HashMap<String, StreamMeta>) -> Sniffed {
        Sniffed::new(
            Ok(DiscoveredMedia {
                primary_stream: streams[0].to_string(),
                all_streams: streams.iter().map(|s| s.to_string()).collect(),
                meta,
                user_agent: "UA".into(),
                referer: "https://www.example.gr/news/a-story".into(),
                cookies: None,
                frame_of: HashMap::new(),
                players: ArticlePlayers::default(),
            }),
            PageSnapshot::new("https://www.example.gr/news/a-story"),
        )
    }

    /// Review G1: the second sniff gives only the embed's own media; whatever
    /// else it found (a pre-roll on a host no list blocks, a `<video>` the
    /// player put in the article) never reaches the result.
    #[test]
    fn pick_pass_takes_only_the_embeds_media_from_the_second_sniff() {
        let pass = cnx_pass();
        let header = "https://www.youtube.com/watch?v=hEaDeRsHoW1";
        let header_meta = StreamMeta { link: true, ..Default::default() };
        let first = || sniffed_with(&[header], [(header.to_string(), header_meta)].into());
        let ad = "https://cdn.adhost.example/x/ad.m3u8";
        let lo = format!("https://vid.connatix.com/{CNX_ID}/v3/360_h264.mp4");
        let hi = format!("https://vid.connatix.com/{CNX_ID}/v3/1080_h264.mp4");
        let in_article = StreamMeta { in_article: Some(true), ..Default::default() };
        let no_leak = |out: &Sniffed, bad: &str| {
            let m = out.media.as_ref().unwrap();
            assert!(!m.all_streams.iter().any(|u| u == bad), "{bad} in {:?}", m.all_streams);
            assert!(!m.meta.contains_key(bad));
            assert!(!serde_json::to_string(m).unwrap().contains(bad), "{bad} serialised");
            assert!(!out.snapshot.network.iter().any(|n| n.url == bad), "{bad} in the evidence");
        };

        // (a) A pre-roll with no meta, found first and scoring higher.
        let mut second = sniffed_with(&[ad, lo.as_str()], [(lo.clone(), in_article)].into());
        second.snapshot.network.push(NetworkEntry { url: ad.into(), method: None, status: None, mime: None, resource_type: None, frame_id: None });
        let out = pick_pass(first(), second, &pass);
        assert_eq!(out.media.as_ref().unwrap().primary_stream, lo);
        no_leak(&out, ad);

        // (b) A `<video src>` in the article on another host: dropped too.
        let dom = "https://media.player.example/clip.mp4";
        let second = sniffed_with(&[dom, lo.as_str()], [(dom.to_string(), in_article), (lo.clone(), in_article)].into());
        let out = pick_pass(first(), second, &pass);
        no_leak(&out, dom);

        // (c) The first sniff's header link stays, after the embed's media, with its own meta.
        let second = sniffed_with(&[ad, lo.as_str()], [(lo.clone(), in_article)].into());
        let out = pick_pass(first(), second, &pass);
        let m = out.media.unwrap();
        assert_eq!(m.all_streams, vec![lo.clone(), header.to_string()]);
        assert_eq!(m.meta.get(header), Some(&header_meta));

        // (d) Two renditions: the better one is the primary, whatever the order found, and the only one kept.
        let second = sniffed_with(&[lo.as_str(), hi.as_str()], HashMap::new());
        let out = pick_pass(first(), second, &pass);
        let m = out.media.unwrap();
        assert_eq!(m.primary_stream, hi);
        assert_eq!(m.all_streams, vec![hi.clone(), header.to_string()]);
    }

    /// P18.20 (live run): the embed's master playlist and its renditions are
    /// one video, given once; a banner link in the article is held beside
    /// it, never queued; a real first-sniff video keeps its placement.
    #[test]
    fn pick_pass_gives_one_address_for_the_embed_and_holds_the_banner_link() {
        let pass = cnx_pass();
        // Invented path shape after the live one: <id>/mmid-<uuid>/<file>.
        let base = format!("https://vid.connatix.com/{CNX_ID}/mmid-22222222-3333-4444-8555-666666666666");
        let master = format!("{base}/playlist.m3u8");
        let (v0, v2, mp4) = (format!("{base}/0.m3u8"), format!("{base}/2.m3u8"), format!("{base}/0.mp4"));
        let banner = "https://www.youtube.com/watch?v=bAnNeRlInK1";
        let menu = "https://www.youtube.com/watch?v=mEnUlInKaa1";
        let own = "https://cdn.news.example/article-clip.mp4";
        let first_meta: HashMap<String, StreamMeta> = [
            (banner.to_string(), StreamMeta { in_article: Some(true), link: true, ..Default::default() }),
            (menu.to_string(), StreamMeta { in_article: Some(false), link: true, ..Default::default() }),
            (own.to_string(), StreamMeta { in_article: Some(true), ..Default::default() }),
        ]
        .into();
        let in_article = StreamMeta { in_article: Some(true), ..Default::default() };
        for order in [
            vec![&v0, &v2, &master, &mp4],
            vec![&mp4, &v2, &v0, &master],
            vec![&v2, &master, &mp4, &v0],
        ] {
            let urls: Vec<&str> = order.iter().map(|s| s.as_str()).collect();
            let meta2: HashMap<String, StreamMeta> = order.iter().map(|u| ((*u).clone(), in_article)).collect();
            let out = pick_pass(sniffed_with(&[banner, own, menu], first_meta.clone()), sniffed_with(&urls, meta2), &pass);
            let m = out.media.unwrap();
            assert_eq!(m.primary_stream, master, "{urls:?}");
            assert_eq!(m.all_streams, vec![master.clone(), banner.to_string(), own.to_string(), menu.to_string()], "{urls:?}");
            let text = serde_json::to_string(&m).unwrap();
            for r in [&v0, &v2, &mp4] {
                assert!(!text.contains(r.as_str()), "the rendition {r} is in the result");
            }
            // The banner link is held (what the worker asks: is_demoted, and no placement inside).
            assert_eq!(m.meta[banner], StreamMeta { in_article: None, link: true, ..Default::default() });
            assert!(is_demoted(&m.meta, banner));
            assert_eq!(m.meta[menu], first_meta[menu]);
            // A real video of the first sniff is left alone.
            assert_eq!(m.meta[own], first_meta[own]);
            assert!(!is_demoted(&m.meta, own) && !is_demoted(&m.meta, &master));
        }
        // Without the embed's media the first sniff is returned as it was, banner placement included.
        let out = pick_pass(sniffed_with(&[banner, menu], first_meta.clone()), sniffed_with(&[menu], HashMap::new()), &pass);
        assert_eq!(out.media.unwrap().meta[banner].in_article, Some(true));
    }

    #[test]
    fn pick_pass_keeps_the_first_unless_the_second_has_the_embed() {
        let pass = cnx_pass();
        let header = "https://www.youtube.com/watch?v=hEaDeRsHoW1";
        let header_meta = || -> HashMap<String, StreamMeta> {
            [(header.to_string(), StreamMeta { link: true, ..Default::default() })].into()
        };
        let cnx = format!("https://vid.connatix.com/{CNX_ID}/v3/playlist.m3u8");

        let out = pick_pass(sniffed_with(&[header], header_meta()), sniffed_with(&[cnx.as_str(), header], header_meta()), &pass);
        assert_eq!(out.media.unwrap().primary_stream, cnx, "the second found the embed");

        let out = pick_pass(sniffed_with(&[header], header_meta()), sniffed_with(&[header], header_meta()), &pass);
        assert_eq!(out.media.unwrap().all_streams, vec![header.to_string()], "only the header link: the first");

        let other = format!("https://vid.connatix.com/{CNX_OTHER}/v3/playlist.m3u8");
        let out = pick_pass(sniffed_with(&[header], header_meta()), sniffed_with(&[other.as_str()], HashMap::new()), &pass);
        assert_eq!(out.media.unwrap().primary_stream, header, "another embed's media: the first");

        let failed = Sniffed::new(Err(anyhow!("no stream")), PageSnapshot::new("https://www.example.gr/x"));
        let out = pick_pass(sniffed_with(&[header], header_meta()), failed, &pass);
        assert_eq!(out.media.unwrap().primary_stream, header, "the second failed: the first");

        // A first run that failed stays failed when the second found nothing either.
        let first = Sniffed::new(Err(anyhow!("first")), PageSnapshot::new("https://www.example.gr/x"));
        let second = Sniffed::new(Err(anyhow!("second")), PageSnapshot::new("https://www.example.gr/y"));
        let out = pick_pass(first, second, &pass);
        assert_eq!(format!("{:#}", out.media.unwrap_err()), "first");
    }

    /// With a story video found by the first sniff (anything not demoted),
    /// no second sniff runs and the first is returned as it is.
    #[test]
    fn a_found_story_video_means_no_second_sniff() {
        let ids = vec![CNX_ID.to_string()];
        let net = "https://cdn.news.example/master.m3u8";
        let first = sniffed_with(&[net], HashMap::new());
        let m = first.media.as_ref().unwrap();
        let found_story = has_story_video(&m.meta, m.all_streams.iter());
        assert!(found_story);
        assert!(!vendor::needs_vendor_pass(found_story, &ids));
        // A lone header link is demoted: the second sniff may run.
        let header = "https://www.youtube.com/watch?v=hEaDeRsHoW1";
        let first = sniffed_with(&[header], [(header.to_string(), StreamMeta { link: true, ..Default::default() })].into());
        let m = first.media.as_ref().unwrap();
        assert!(vendor::needs_vendor_pass(has_story_video(&m.meta, m.all_streams.iter()), &ids));
        // That the flow then makes no second sniff is T9 (`no_vendor_pass_where_1_1_3_had_none`).
        // The embed ids are read only by a run without a pass, by one page call in one place.
        let production = production_source();
        let start = production.find("async fn sniff_page(").unwrap();
        let sniff = &production[start..production.find("async fn consent_all_frames").unwrap()];
        assert_eq!(sniff.matches("read_connatix_ids(").count(), 1);
        assert!(sniff.contains("if pass.is_none() && !has_story_video(&meta, sorted_candidates.iter().map(|(_, u)| u))"));
        assert_eq!(production.matches("evaluate(CONNATIX_EMBEDS_JS)").count(), 1);
    }

    // P18.20c: the vendor pass's retries and its review outcome, without a browser.

    const ARTICLE: &str = "https://www.example.gr/news/a-story";
    const BANNER: &str = "https://www.youtube.com/watch?v=bAnNeRlInK1";
    const MENU: &str = "https://www.youtube.com/watch?v=mEnUlInKaa1";

    fn cnx_media() -> String {
        format!("https://vid.connatix.com/{CNX_ID}/v3/playlist.m3u8")
    }

    /// The first sniff of a links-only article: a banner anchor in the
    /// article and a menu anchor outside it, no story video.
    fn links_only(network: &[&str]) -> Sniffed {
        let meta: HashMap<String, StreamMeta> = [
            (BANNER.to_string(), StreamMeta { in_article: Some(true), link: true, ..Default::default() }),
            (MENU.to_string(), StreamMeta { in_article: Some(false), link: true, ..Default::default() }),
        ]
        .into();
        let mut s = sniffed_with(&[BANNER, MENU], meta);
        for u in network {
            s.snapshot.network.push(NetworkEntry { url: u.to_string(), method: None, status: None, mime: None, resource_type: None, frame_id: None });
        }
        s
    }

    fn embed_found() -> Sniffed {
        let u = cnx_media();
        sniffed_with(&[u.as_str()], [(u.clone(), StreamMeta { in_article: Some(true), ..Default::default() })].into())
    }

    fn failed_open() -> Sniffed {
        Sniffed::new(Err(anyhow!("Failed opening page: x")), PageSnapshot::new(ARTICLE))
    }

    fn failed_with(e: BrowserError) -> Sniffed {
        Sniffed::new(Err(e.into()), PageSnapshot::new(ARTICLE))
    }

    fn json(s: &Sniffed) -> String {
        match &s.media {
            Ok(m) => serde_json::to_string(m).unwrap(),
            Err(e) => format!("Err({e:#})"),
        }
    }

    /// Run the flow with `seconds` handed out in order; returns the result and the call count.
    async fn flow(first: Sniffed, check: EmbedCheck, seconds: Vec<Sniffed>) -> (Sniffed, usize) {
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let queue = Arc::new(std::sync::Mutex::new(std::collections::VecDeque::from(seconds)));
        let (c, q) = (calls.clone(), queue.clone());
        let out = vendor_pass_flow(first, check, ARTICLE, move |pass| {
            let (c, q) = (c.clone(), q.clone());
            async move {
                assert_eq!(pass.media_ids, vec![CNX_ID.to_string()]);
                c.fetch_add(1, Ordering::SeqCst);
                q.lock().unwrap().pop_front().unwrap_or_else(failed_open)
            }
        })
        .await;
        (out, calls.load(Ordering::SeqCst))
    }

    fn ids() -> EmbedCheck {
        EmbedCheck::Answered(vec![CNX_ID.to_string()])
    }

    /// T1: a page call that did not answer is asked once more; an answer,
    /// even an empty one, is final; two misses give nothing after two calls.
    #[tokio::test]
    async fn ask_twice_asks_once_more_only_after_no_answer() {
        let ask = |answers: Vec<Option<Vec<String>>>| async move {
            let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let c = calls.clone();
            let got = ask_twice(
                move |n| {
                    let i = c.fetch_add(1, Ordering::SeqCst);
                    assert_eq!(n as usize, i + 1, "the attempt number");
                    let a = answers.get(i).cloned().flatten();
                    async move { a }
                },
                Duration::ZERO,
            )
            .await;
            (got, calls.load(Ordering::SeqCst))
        };
        assert_eq!(ask(vec![None, Some(vec![CNX_ID.to_string()])]).await, (Some(vec![CNX_ID.to_string()]), 2));
        assert_eq!(ask(vec![Some(vec![]), Some(vec![CNX_ID.to_string()])]).await, (Some(vec![]), 1), "an empty answer is final");
        assert_eq!(ask(vec![None, None, Some(vec![])]).await, (None, 2), "two misses, no third call");
    }

    /// T2: ids read (after a retry), the second look finds the embed: the embed's media, `Supplied`.
    #[tokio::test]
    async fn an_answered_check_runs_the_pass_and_supplies_the_embed() {
        let (out, calls) = flow(links_only(&[]), ids(), vec![embed_found()]).await;
        assert_eq!(calls, 1);
        assert_eq!(out.media.as_ref().unwrap().primary_stream, cnx_media());
        assert_eq!(out.vendor, VendorOutcome::Supplied);
    }

    /// T3: the check failed twice and the page loads Connatix: review, no second look.
    #[tokio::test]
    async fn a_failed_check_on_a_connatix_page_goes_to_review() {
        let first = links_only(&["https://cdn.news.example/a.js", "https://assets.connatix.com/x/video.js"]);
        let before = json(&first);
        let (out, calls) = flow(first, EmbedCheck::Failed, vec![]).await;
        assert_eq!(calls, 0);
        assert_eq!(json(&out), before, "the first sniff's media, unchanged");
        assert_eq!(out.vendor, VendorOutcome::Unread(VendorStep::EmbedCheck));
    }

    /// T4: the check failed twice and nothing came from a Connatix host
    /// (a look-alike host is not one): the first look is kept, as in 1.1.3.
    #[tokio::test]
    async fn a_failed_check_without_connatix_keeps_the_first_look() {
        let first = links_only(&["https://cdn.news.example/a.js", "https://evilconnatix.com/a.js"]);
        let before = json(&first);
        let (out, calls) = flow(first, EmbedCheck::Failed, vec![]).await;
        assert_eq!(calls, 0);
        assert_eq!(json(&out), before);
        assert_eq!(out.vendor, VendorOutcome::NotNeeded);
    }

    /// T5: a second look that did not open is run once more, and its find is used.
    #[tokio::test]
    async fn a_second_look_that_did_not_open_is_run_once_more() {
        let (out, calls) = flow(links_only(&[]), ids(), vec![failed_open(), embed_found()]).await;
        assert_eq!(calls, 2);
        assert_eq!(out.vendor, VendorOutcome::Supplied);
        let m = out.media.unwrap();
        assert_eq!(m.primary_stream, cnx_media());
        assert!(is_demoted(&m.meta, BANNER), "the banner link is held beside the embed");
    }

    /// T6: a look that does not open twice: no third, review.
    #[tokio::test]
    async fn a_second_look_that_never_opens_goes_to_review_after_two_tries() {
        let first = links_only(&[]);
        let before = json(&first);
        let (out, calls) = flow(first, ids(), vec![failed_open(), failed_open(), embed_found()]).await;
        assert_eq!(calls, 2);
        assert_eq!(json(&out), before);
        assert_eq!(out.vendor, VendorOutcome::Unread(VendorStep::SecondLook));
    }

    /// T7: a cut look and a look that showed nothing are not run again, and go to review.
    #[tokio::test]
    async fn a_cut_or_empty_second_look_is_not_retried_and_goes_to_review() {
        for second in [failed_with(BrowserError::Timeout("x".into())), failed_with(BrowserError::NoStreamFound("x".into()))] {
            let (out, calls) = flow(links_only(&[]), ids(), vec![second, embed_found()]).await;
            assert_eq!(calls, 1);
            assert!(out.media.is_ok());
            assert_eq!(out.vendor, VendorOutcome::Unread(VendorStep::SecondLook));
        }
    }

    /// T8 (case c): the look ran and the embed requested no media: the first sniff, as in 1.1.3.
    #[tokio::test]
    async fn a_pass_that_found_no_embed_media_keeps_the_first_sniff() {
        let first = links_only(&[]);
        let before = json(&first);
        let second = sniffed_with(&[BANNER, MENU], HashMap::new());
        let (out, calls) = flow(first, ids(), vec![second]).await;
        assert_eq!(calls, 1);
        assert_eq!(json(&out), before);
        assert_eq!(out.media.unwrap().meta[BANNER].in_article, Some(true));
        assert_eq!(out.vendor, VendorOutcome::NoEmbedMedia);
    }

    /// T9 (the 1.1.3 guarantee): with a story video, an empty answer, or no
    /// check, there is no second look and the first is returned unchanged.
    #[tokio::test]
    async fn no_vendor_pass_where_1_1_3_had_none() {
        let net = "https://cdn.news.example/master.m3u8";
        for (first, check) in [
            (sniffed_with(&[net], HashMap::new()), ids()),
            (links_only(&["https://assets.connatix.com/x/video.js"]), EmbedCheck::Answered(vec![])),
            (links_only(&["https://assets.connatix.com/x/video.js"]), EmbedCheck::NotAsked),
        ] {
            let before = json(&first);
            let (out, calls) = flow(first, check, vec![embed_found()]).await;
            assert_eq!(calls, 0);
            assert_eq!(json(&out), before);
            assert_eq!(out.vendor, VendorOutcome::NotNeeded);
        }
    }

    /// T10 (A1): a first sniff that found nothing keeps its error whatever
    /// the pass does; never review.
    #[tokio::test]
    async fn a_first_sniff_that_found_nothing_is_never_sent_to_review() {
        let first = || failed_with(BrowserError::NoStreamFound("x".into()));
        let (out, calls) = flow(first(), ids(), vec![failed_open(), failed_open()]).await;
        assert_eq!(calls, 2);
        assert_eq!(json(&out), json(&first()));
        assert_eq!(out.vendor, VendorOutcome::NotNeeded);
        // A failed check on a Connatix page: also the first's error.
        let mut f = first();
        f.snapshot.network.push(NetworkEntry { url: "https://assets.connatix.com/x/video.js".into(), method: None, status: None, mime: None, resource_type: None, frame_id: None });
        let (out, calls) = flow(f, EmbedCheck::Failed, vec![]).await;
        assert_eq!((calls, out.vendor), (0, VendorOutcome::NotNeeded));
        assert!(out.media.is_err());
    }

    /// P18.20 (live gazzetta run): a promotional banner anchor in the article
    /// column is no story video; an embedded player, a `<video>` or a
    /// network stream in the article is.
    #[test]
    fn only_link_anchors_are_no_story_video() {
        let banner = "https://www.youtube.com/watch?v=bAnNeRlInK1".to_string();
        let menu = "https://www.youtube.com/watch?v=mEnUlInKaa1".to_string();
        let iframe = "https://www.youtube.com/watch?v=iFrAmEeMbd1".to_string();
        let net = "https://cdn.news.example/master.m3u8".to_string();
        let anchor = |in_article| StreamMeta { in_article, link: true, ..Default::default() };
        let embed = StreamMeta { in_article: Some(true), ..Default::default() };
        let links: HashMap<String, StreamMeta> = [(banner.clone(), anchor(Some(true))), (menu.clone(), anchor(Some(false)))].into();
        // The banner is rank 0 (it is in the article), yet only a link.
        assert!(!is_demoted(&links, &banner));
        assert!(!has_story_video(&links, [&banner, &menu].into_iter()));
        assert!(!has_story_video(&links, std::iter::empty()));
        // A real embed or a network stream beside the anchors is a story video.
        let mut with_embed = links.clone();
        with_embed.insert(iframe.clone(), embed);
        assert!(has_story_video(&with_embed, [&banner, &iframe, &menu].into_iter()));
        assert!(has_story_video(&links, [&banner, &net, &menu].into_iter()));
        // A demoted embed is not.
        let outside: HashMap<String, StreamMeta> = [(iframe.clone(), StreamMeta { contextual: true, ..embed })].into();
        assert!(!has_story_video(&outside, [&iframe].into_iter()));
    }

    #[test]
    fn the_vendor_pass_is_only_in_the_normal_extraction() {
        let production = production_source();
        let body = |from: &str, to: &str| {
            let s = production.find(from).unwrap_or_else(|| panic!("{from}"));
            let e = production[s..].find(to).unwrap_or_else(|| panic!("{to}")) + s;
            &production[s..e]
        };
        assert!(body("pub async fn extract_with_evidence(", "pub async fn extract_within(").contains("sniff_with_vendor_pass("));
        assert!(!body("pub async fn extract_within(", "pub async fn diagnose(").contains("sniff_with_vendor_pass"));
        assert!(!body("async fn diagnose_page(", "async fn run_live_actions").contains("sniff_with_vendor_pass"));
        assert!(!body("async fn diagnose_with(", "async fn diagnose_page(").contains("sniff_with_vendor_pass"));
        assert!(!body("pub async fn self_test()", "pub async fn extract_media_bundle").contains("sniff_with_vendor_pass"));
        // One caller only: extract_with_evidence (plus its own definition).
        assert_eq!(production.matches("sniff_with_vendor_pass(").count(), 2);
        // Fixed text: no placeholder, nothing spliced.
        // (Its only `{}` are empty JS catch blocks.)
        assert!(!CONNATIX_EMBEDS_JS.replace("catch (e) {}", "").contains("{}") && !CONNATIX_EMBEDS_JS.contains("${"));
        for line in production.lines().filter(|l| l.contains("CONNATIX_EMBEDS_JS") && !l.trim_start().starts_with("///")) {
            for bad in ["format!", ".replace(", "concat!", " + ", "push_str"] {
                assert!(!line.contains(bad), "`{bad}` on a line with the embed script: {line}");
            }
        }
    }

    /// P21.5 KEY: a video of another article's card is behind the page's
    /// others whether or not the article has a video of its own, and a merge
    /// keeps the mark only when both sightings had it.
    #[test]
    fn an_elsewhere_card_is_ranked_behind_even_without_an_in_article_video() {
        let card = StreamMeta { elsewhere: true, ..Default::default() };
        assert_eq!(card.rank(false), 1);
        assert_eq!(card.rank(true), 1);
        assert_eq!(StreamMeta { in_article: Some(true), ..card }.rank(false), 1, "a card inside a story box is still another story's");
        assert_eq!(StreamMeta { contextual: true, ..card }.rank(false), 2, "contextual stays last");
        // Found first, same score: the card's mp4 goes behind an unknown one found later.
        let card_mp4 = "https://media.news.example/cards/other-story-hor.mp4";
        let unknown = "https://media.news.example/clip.mp4";
        let dom: HashMap<String, StreamMeta> = [(card_mp4.to_string(), card)].into();
        let (out, meta) = final_candidates(vec![(40, card_mp4.into()), (40, unknown.into())], &dom);
        assert_eq!(out[0].1, unknown, "{out:?}");
        assert!(is_demoted(&meta, card_mp4) && !is_demoted(&meta, unknown));
        // Alone, it is still listed (the worker decides it is not the job's).
        let (out, _) = final_candidates(vec![(40, card_mp4.into())], &dom);
        assert_eq!(out.len(), 1);
        // Merged: elsewhere only when both sightings say so.
        assert!(card.merged(card).elsewhere);
        assert!(!card.merged(StreamMeta::default()).elsewhere);
        assert!(!StreamMeta::default().merged(card).elsewhere);
    }

    /// P21.5: a card of another article inside the story box is not the
    /// article's own video, so it does not push an outside embed behind it.
    #[test]
    fn an_elsewhere_card_in_the_article_does_not_count_as_its_own_video() {
        let card_mp4 = "https://media.news.example/cards/other-story-hor.mp4";
        let side = "https://www.youtube.com/watch?v=sIdEbAr0009";
        let dom: HashMap<String, StreamMeta> = [
            (card_mp4.to_string(), StreamMeta { in_article: Some(true), elsewhere: true, ..Default::default() }),
            (side.to_string(), StreamMeta { in_article: Some(false), ..Default::default() }),
        ]
        .into();
        let (out, meta) = final_candidates(vec![(40, card_mp4.into()), (95, side.into())], &dom);
        assert!(!is_demoted(&meta, side), "no own video: the outside embed is not held");
        assert!(is_demoted(&meta, card_mp4));
        assert_eq!(out[0].1, side, "{out:?}");
    }

    /// P22.3: another article's card video whose address is also in the page's
    /// text stays the card's, whichever sighting comes first: as the
    /// article's own it would be queued by itself.
    #[tokio::test]
    async fn a_card_video_named_in_the_pages_text_stays_the_cards() {
        init_blocker();
        let url = "https://cdn.news.example/hls/card/master.m3u8";
        let card = serde_json::json!({ "type": "source_src", "url": url, "in_article": true, "elsewhere": true });
        let text = serde_json::json!({ "type": "script_hls", "url": url });
        for items in [[card.clone(), text.clone()], [text, card]] {
            let (candidates, meta, mut handled) = (Mutex::new(Vec::new()), Mutex::new(HashMap::new()), HashMap::new());
            StreamSniffer::add_dom_items(&items, &candidates, &meta, &mut handled, "https://news.example/a").await;
            assert!(meta.lock().await[url].elsewhere, "{items:?}");
        }
    }

    #[test]
    fn a_video_ads_address_is_told_from_a_display_ads_and_an_articles() {
        for u in [
            "https://imasdk.googleapis.com/js/sdkloader/ima3.js",
            "https://cdn.portal.example/lib/ima3_dai.js",
            "https://ads.portal.example/vast.xml?z=1",
            "https://ads.portal.example/api/VMAP/1",
            "https://pubads.g.doubleclick.net/gampad/ads?iu=/1/x&output=xml_vast4",
            "https://pubads.g.doubleclick.net/gampad/live/ads?env=vp",
            "https://googleads.g.doubleclick.net/pagead/ads?ad_type=video_text_image",
            "https://x.googlesyndication.com/videoplayback/spot.mp4",
        ] {
            assert!(is_video_ad_address(u), "{u}");
        }
        for u in [
            "https://pagead2.googlesyndication.com/pagead/js/adsbygoogle.js",
            "https://securepubads.g.doubleclick.net/tag/js/gpt.js",
            "https://securepubads.g.doubleclick.net/gampad/ads?iu=/1/box&sz=300x250",
            "https://www.portal.example/news/vast-majority-of-voters",
            "https://cdn.portal.example/vastness.js",
            "not an address",
        ] {
            assert!(!is_video_ad_address(u), "{u}");
        }
    }

    #[test]
    fn the_poll_stops_for_the_articles_own_and_only_then() {
        let secs = Duration::from_secs;
        let none = PollState {
            elapsed: secs(24),
            strong: false,
            strong_demoted: false,
            canonical_done: true,
            own_player: false,
            quiet: secs(20),
            empty_player: false,
            video_ads: false,
        };
        let settled = PollState { own_player: true, elapsed: secs(12), quiet: secs(5), ..none };
        let strong = PollState { strong: true, elapsed: secs(4), quiet: secs(0), ..none };
        let demoted = PollState { strong_demoted: true, elapsed: secs(12), quiet: secs(0), ..none };
        for (name, s, stop) in [
            ("nothing found", none, false),
            ("strong", strong, true),
            ("strong, too early", PollState { elapsed: secs(3), ..strong }, false),
            ("demoted at 4 s", PollState { elapsed: secs(4), ..demoted }, false),
            ("demoted at 12 s", demoted, true),
            ("settled", settled, true),
            ("settled, too early", PollState { elapsed: secs(11), ..settled }, false),
            ("canonical not visited", PollState { canonical_done: false, ..settled }, false),
            ("still loading", PollState { quiet: secs(4), ..settled }, false),
            ("a player still empty", PollState { empty_player: true, ..settled }, false),
            ("a video ad asked for", PollState { video_ads: true, ..settled }, false),
        ] {
            assert_eq!(poll_may_stop(&s), stop, "{name}");
        }
    }

    #[test]
    fn only_the_articles_own_embedded_file_is_an_own_player() {
        let u = "https://cdn.portal.example/a.mp4";
        let own = StreamMeta { in_article: Some(true), embedded: true, ..Default::default() };
        let is = |score: u32, m: StreamMeta| best_is_own_player(&[(score, u.to_string())], &[(u.to_string(), m)].into());
        assert!(is(40, own));
        assert!(!is(35, own) && !is(40, StreamMeta { embedded: false, ..own }) && !is(40, StreamMeta { in_article: None, ..own }));
        assert!(!is(40, StreamMeta { elsewhere: true, ..own }) && !is(40, StreamMeta { frame: true, ..own }));
        // A better candidate with no place on the page is not the article's own.
        let list = [(40, u.to_string()), (60, "https://cdn.portal.example/b.mp4".to_string())];
        assert!(!best_is_own_player(&list, &[(u.to_string(), own)].into()));
    }

    #[test]
    fn a_stream_meta_stored_by_1_3_0_still_parses() {
        let m: StreamMeta = serde_json::from_str(r#"{"in_article":true,"contextual":false,"frame":true}"#).unwrap();
        assert!(m.frame && !m.embedded);
    }

    /// The DOM embed script as the sniffer runs it.
    fn dom_embed_script() -> &'static str {
        let production = production_source();
        let s = production.find("let dom_embed_js = r#\"").expect("the DOM embed script");
        let e = production[s..].find("\"#;").expect("its end") + s;
        &production[s..e]
    }

    /// P21.5 (HANDOFF 4.12): the Telegram and Daily Mail addresses are fixed
    /// text with only checked ids appended, never a template.
    #[test]
    fn the_telegram_and_daily_mail_addresses_are_fixed_text() {
        let script = dom_embed_script();
        for fixed in ["'https://t.me/' + ", "'https://www.dailymail.co.uk/embed/video/' + "] {
            let lines: Vec<&str> = script.lines().filter(|l| l.contains(fixed)).collect();
            assert!(!lines.is_empty(), "{fixed} not in the script");
            for l in lines {
                assert!(!l.contains("${"), "a template on: {l}");
            }
        }
        // The card test is in the script and every item gets its answer.
        assert!(script.contains("item.elsewhere = el ? elsewhereCard(el) : false;"));
    }

    // P21.7: the page's declared video against the renditions it plays.
    const SHD: &str = "https://video.example-news.test/mp4/SHD/12/34/56/01/SHD_NEWS_1234567_20261201120000.mp4";
    const FHD: &str = "https://video.example-news.test/mp4/FHD/12/34/56/01/FHD_NEWS_1234567_20261201120000.mp4";
    const FHDV: &str = "https://video.example-news.test/mp4/FHDV/76/54/32/01/FHDV_NEWS_7654321_20261201120500.mp4";
    const NEWS_PAGE: &str = "https://www.example-news.test/video/2026/12/01/a-story";

    #[test]
    fn rendition_key_pairs_two_renditions_of_one_file() {
        assert_eq!(rendition_key(SHD), rendition_key(FHD));
        assert_eq!(
            rendition_key(SHD).as_deref(),
            Some("video.example-news.test/mp4/*/12/34/56/01/*_NEWS_1234567_20261201120000.mp4")
        );
        assert_eq!(rendition_key("https://cdn.example.test/v/720p/clip.mp4"), rendition_key("https://cdn.example.test/v/1080p/clip.mp4"));
        assert_eq!(rendition_key("https://cdn.example.test/v/clip-1280x720.mp4"), rendition_key("https://cdn.example.test/v/clip-1920x1080.mp4"));
        assert_eq!(rendition_key(&format!("{SHD}?t=1")), rendition_key(&format!("{FHD}?t=2")), "the query is ignored");
    }

    #[test]
    fn rendition_key_keeps_other_files_apart() {
        assert_ne!(rendition_key(FHDV), rendition_key(FHD), "a vertical short edit is another file");
        assert_ne!(rendition_key(SHD), rendition_key(&SHD.replace("video.example-news.test", "video.other.test")));
        assert_ne!(rendition_key(SHD), rendition_key(&FHD.replace("1234567", "1234568")));
        assert_eq!(rendition_key("https://cdn.example.test/v/index.m3u8"), None);
        assert_eq!(rendition_key("https://cdn.example.test/v/page.html"), None);
        assert_eq!(rendition_key("ftp://cdn.example.test/v/clip.mp4"), None);
        // Whole tokens only: a rendition word inside a longer one is not a rendition.
        assert_ne!(rendition_key("https://cdn.example.test/shdmovie/clip.mp4"), rendition_key("https://cdn.example.test/fhdmovie/clip.mp4"));
    }

    fn declared_meta() -> StreamMeta {
        StreamMeta { declared: true, ..Default::default() }
    }

    #[test]
    fn supersede_renditions_a_declared_file_takes_its_renditions_place() {
        let meta: HashMap<String, StreamMeta> =
            [(SHD.to_string(), StreamMeta { in_article: Some(true), ..Default::default() }), (FHD.to_string(), declared_meta())].into();
        // The SHD file found twice is one candidate (the list is deduplicated); its network copy is the same address.
        let list = vec![(40, SHD.to_string()), (45, FHD.to_string())];
        let (out, m) = supersede_renditions(list, &meta, NEWS_PAGE, &HashSet::new());
        assert_eq!(out, vec![(45, FHD.to_string())]);
        assert_eq!(m[FHD], StreamMeta { in_article: Some(true), declared: true, ..Default::default() });
        assert!(!m.contains_key(SHD));
        // An HLS rendition outscores it: the declared file takes the best score.
        let hls_list = vec![(40, SHD.to_string()), (45, FHD.to_string()), (100, "https://video.example-news.test/a.m3u8".to_string())];
        let (out, _) = supersede_renditions(hls_list, &meta, NEWS_PAGE, &HashSet::new());
        assert_eq!(out.len(), 2, "{out:?}");
    }

    #[test]
    fn supersede_renditions_drops_several_declared_files_that_replace_nothing() {
        let other = "https://video.example-news.test/mp4/FHD/99/FHD_NEWS_9999999_20261201120000.mp4";
        let meta: HashMap<String, StreamMeta> = [(FHD.to_string(), declared_meta()), (other.to_string(), declared_meta())].into();
        let (out, m) = supersede_renditions(vec![(45, FHD.to_string()), (45, other.to_string())], &meta, NEWS_PAGE, &HashSet::new());
        assert!(out.is_empty(), "{out:?}");
        assert!(m.is_empty(), "{m:?}");
    }

    #[test]
    fn supersede_renditions_keeps_the_pages_one_declared_file_behind_an_embed() {
        let yt = "https://www.youtube.com/watch?v=aBcDeFgHiJk";
        let meta: HashMap<String, StreamMeta> =
            [(FHD.to_string(), declared_meta()), (yt.to_string(), StreamMeta { in_article: Some(true), ..Default::default() })].into();
        let (out, m) = supersede_renditions(vec![(45, FHD.to_string()), (95, yt.to_string())], &meta, NEWS_PAGE, &HashSet::new());
        assert_eq!(out.len(), 2, "{out:?}");
        let (sorted, _) = final_candidates(out, &m);
        assert_eq!(sorted[0].1, yt);
        // The same one file on another site is not taken.
        let (out, _) = supersede_renditions(vec![(45, FHD.to_string())], &meta, "https://www.elsewhere.test/story", &HashSet::new());
        assert!(out.is_empty(), "{out:?}");
    }

    #[test]
    fn supersede_renditions_keeps_the_placement_of_the_file_it_replaces() {
        let own = "https://www.youtube.com/watch?v=0wnSt0ryVid";
        let meta: HashMap<String, StreamMeta> = [
            (SHD.to_string(), StreamMeta { in_article: Some(false), elsewhere: true, ..Default::default() }),
            (FHD.to_string(), declared_meta()),
            (own.to_string(), StreamMeta { in_article: Some(true), ..Default::default() }),
        ]
        .into();
        let list = vec![(40, SHD.to_string()), (45, FHD.to_string()), (95, own.to_string())];
        let (out, m) = supersede_renditions(list, &meta, NEWS_PAGE, &HashSet::new());
        assert_eq!(m[FHD].in_article, Some(false), "{m:?}");
        assert!(m[FHD].elsewhere && m[FHD].declared, "{m:?}");
        assert!(is_demoted(&m, FHD));
        assert_eq!(final_candidates(out, &m).0[0].1, own);
    }

    #[test]
    fn supersede_renditions_keeps_the_first_of_two_declared_renditions() {
        let meta: HashMap<String, StreamMeta> = [(FHD.to_string(), declared_meta()), (SHD.to_string(), declared_meta())].into();
        let (out, m) = supersede_renditions(vec![(45, FHD.to_string()), (45, SHD.to_string())], &meta, NEWS_PAGE, &HashSet::new());
        assert_eq!(out, vec![(ORPHAN_DECLARED_MAX_SCORE, FHD.to_string())], "one declared file, replacing nothing: behind every element");
        assert!(!m.contains_key(SHD));
    }

    #[test]
    fn supersede_renditions_treats_a_requested_address_as_a_stream() {
        // A hub that plays one of the clips it declares: the played one stays.
        let other = "https://video.example-news.test/mp4/FHD/99/FHD_NEWS_9999999_20261201120000.mp4";
        let meta: HashMap<String, StreamMeta> = [(FHD.to_string(), declared_meta()), (other.to_string(), declared_meta())].into();
        let played: HashSet<String> = [FHD.to_string()].into();
        let (out, m) = supersede_renditions(vec![(45, FHD.to_string()), (45, other.to_string())], &meta, NEWS_PAGE, &played);
        assert_eq!(out, vec![(45, FHD.to_string())]);
        assert!(!m[FHD].declared);
    }

    #[test]
    fn supersede_renditions_keeps_a_declared_file_only_as_dailymotions_fallback() {
        let dm = "https://www.dailymotion.com/video/x9zzzz1";
        let meta: HashMap<String, StreamMeta> = [
            (SHD.to_string(), StreamMeta { in_article: Some(true), ..Default::default() }),
            (FHD.to_string(), declared_meta()),
            (dm.to_string(), StreamMeta { in_article: Some(true), ..Default::default() }),
        ]
        .into();
        let list = vec![(40, SHD.to_string()), (45, FHD.to_string()), (95, dm.to_string())];
        let (out, m) = supersede_renditions(list.clone(), &meta, NEWS_PAGE, &HashSet::new());
        assert_eq!(out, vec![(1, FHD.to_string()), (95, dm.to_string())]);
        assert!(m[FHD].fallback && !m[dm].fallback, "{m:?}");
        assert!(!m.contains_key(SHD));
        let (sorted, _) = final_candidates(out, &m);
        assert_eq!(sorted.iter().map(|(_, u)| u.as_str()).collect::<Vec<_>>(), vec![dm, FHD], "Dailymotion first, its fallback last");
        // A Dailymotion video in another story's card does not count.
        let mut card = meta.clone();
        card.insert(dm.to_string(), StreamMeta { in_article: Some(false), elsewhere: true, ..Default::default() });
        let (out, m) = supersede_renditions(list, &card, NEWS_PAGE, &HashSet::new());
        assert!(out.contains(&(45, FHD.to_string())) && !m[FHD].fallback, "{out:?}");
    }

    #[test]
    fn a_declared_sighting_never_changes_an_elements_placement() {
        let card = StreamMeta { in_article: Some(false), elsewhere: true, ..Default::default() };
        let declared = StreamMeta { declared: true, ..Default::default() };
        // The card's element first, then og:video names the same file.
        assert_eq!(StreamMeta::merge_sighting(Some(card), declared), card);
        // og:video first, then the card's element: the element's placement, not declared.
        assert_eq!(StreamMeta::merge_sighting(Some(declared), card), card);
        // Two elements still merge as before.
        let inside = StreamMeta { in_article: Some(true), ..Default::default() };
        assert_eq!(StreamMeta::merge_sighting(Some(card), inside).in_article, Some(true));
    }

    #[test]
    fn a_declared_full_file_replaces_a_played_rendition_the_json_ld_names() {
        // JSON-LD names the SHD file the player requested; og:video names the FHD.
        let meta: HashMap<String, StreamMeta> =
            [(SHD.to_string(), StreamMeta { in_article: Some(true), declared: true, ..Default::default() }), (FHD.to_string(), declared_meta())].into();
        let played: HashSet<String> = [SHD.to_string()].into();
        let (out, m) = supersede_renditions(vec![(40, SHD.to_string()), (45, FHD.to_string())], &meta, NEWS_PAGE, &played);
        assert_eq!(out, vec![(45, FHD.to_string())]);
        assert_eq!(m[FHD].in_article, Some(true));
    }

    #[test]
    fn a_declared_manifest_alone_is_behind_an_article_embed() {
        let hls = "https://video.example-news.test/hls/1234567/master.m3u8";
        let yt = "https://www.youtube.com/watch?v=aBcDeFgHiJk";
        let meta: HashMap<String, StreamMeta> =
            [(hls.to_string(), declared_meta()), (yt.to_string(), StreamMeta { in_article: Some(true), ..Default::default() })].into();
        let (out, m) = supersede_renditions(vec![(100, hls.to_string()), (95, yt.to_string())], &meta, NEWS_PAGE, &HashSet::new());
        assert!(out.contains(&(ORPHAN_DECLARED_MAX_SCORE, hls.to_string())), "{out:?}");
        assert_eq!(final_candidates(out, &m).0[0].1, yt);
    }

    #[test]
    fn rendition_key_keeps_files_that_differ_by_their_query() {
        assert_ne!(rendition_key("https://cdn.example.test/v/hd.mp4?id=111"), rendition_key("https://cdn.example.test/v/sd.mp4?id=222"));
        assert_eq!(rendition_key("https://cdn.example.test/v/hd.mp4?id=111"), rendition_key("https://cdn.example.test/v/sd.mp4?id=111"));
        // Signing and expiry parameters are not the file.
        assert_eq!(
            rendition_key("https://cdn.example.test/v/hd.mp4?id=1&token=a&Expires=5&X-Amz-Signature=s"),
            rendition_key("https://cdn.example.test/v/sd.mp4?Signature=z&id=1&token=b")
        );
    }

    /// P21.7 (HANDOFF 4.12): the declared-video block only parses markup,
    /// and the Dailymotion address is fixed text with a checked id.
    #[test]
    fn the_declared_video_block_only_reads_markup() {
        let script = dom_embed_script();
        assert!(script.contains("JSON.parse("));
        assert!(script.contains("'https://www.dailymotion.com/video/' + "));
        let s = script.find("// 11c.").expect("the 11c block");
        let e = script[s..].find("// 12.").expect("its end") + s;
        let block = &script[s..e];
        for bad in ["eval(", "new Function", "${", "short"] {
            assert!(!block.contains(bad), "{bad} in the 11c block");
        }
        assert!(block.contains(r#"meta[name$=":video"]"#));
    }

    // P21.6a: an unnamed cross-site player page as the last resort.
    const FRAME_NEWS_PAGE: &str = "https://www.example-news.gr/a";
    const FRAME: &str = "https://player.example-video.test/e/1";

    fn loopback() -> omni_core::net::CidrSet {
        omni_core::net::CidrSet::parse(&["127.0.0.0/8".to_string(), "::1/128".to_string()]).unwrap()
    }

    #[test]
    fn frame_page_ok_admits_only_a_public_player_of_another_site() {
        init_blocker();
        let none = omni_core::net::CidrSet::default();
        let ok = |u: &str| frame_page_ok_with(u, FRAME_NEWS_PAGE, &none);
        assert!(ok(FRAME));
        assert!(ok("https://not-youtube.com/e/1"), "a host that only ends like youtube.com is not youtube");
        assert!(ok("https://youtube.com.evil.test/e/1"), "youtube.com as a left label is not youtube");
        let long = format!("{FRAME}?{}", "a".repeat(2049 - FRAME.len() - 1));
        assert_eq!(long.len(), 2049);
        for bad in [
            "https://video.example-news.gr/e/1",
            "http://192.168.1.5/p",
            "http://localhost/p",
            "http://intranet/p",
            "https://x.local/p",
            "https://box.home.arpa/p",
            "https://u:pw@player.example-video.test/e/1",
            "ftp://player.example-video.test/e/1",
            long.as_str(),
            "https://www.youtube.com/embed/videoseries",
            "https://w.soundcloud.com/player",
            "https://www.google.com/maps/embed",
            "https://docs.google.com/forms/x",
            "https://player.example.test/share/1",
            "https://example.test/poll.php",
            "https://comments.example-video.test/Comments/1",
            "http://[::1]:5555/p",
        ] {
            assert!(!ok(bad), "{bad} must not be taken");
        }
        // The admin's admitted networks (the fixture tests' loopback).
        let lo = loopback();
        assert!(frame_page_ok_with("http://[::1]:5555/p", "http://127.0.0.1:4444/a", &lo));
        assert!(!frame_page_ok_with("http://127.0.0.1:5555/p", "http://127.0.0.1:4444/a", &lo), "same site");
        assert!(!frame_page_ok_with("http://192.168.1.5/p", "http://127.0.0.1:4444/a", &lo), "not admitted");
    }

    #[tokio::test]
    async fn an_iframe_page_item_is_never_scored_as_a_named_embed() {
        init_blocker();
        let frame = |url: &str, in_article: Value, elsewhere: bool| {
            serde_json::json!({ "type": "iframe_page", "url": url, "in_article": in_article, "elsewhere": elsewhere })
        };
        let items = vec![
            frame(FRAME, Value::Bool(true), false),
            frame("https://player.example-video.test/e/unplaced", Value::Null, false),
            frame("https://player.example-video.test/e/card", Value::Bool(true), true),
            frame("https://cdn.example-news.gr/player/1", Value::Bool(true), false),
        ];
        let candidates = Mutex::new(Vec::new());
        let meta = Mutex::new(HashMap::new());
        let mut handled: HashMap<String, Option<String>> = HashMap::new();
        let until = tokio::time::Instant::now() + Duration::from_secs(1);
        StreamSniffer::add_dom_items_until(&items, &candidates, &meta, &mut handled, FRAME_NEWS_PAGE, until).await;
        // Seen again on the next poll: still a frame.
        StreamSniffer::add_dom_items_until(&items[..1], &candidates, &meta, &mut handled, FRAME_NEWS_PAGE, until).await;
        assert_eq!(*candidates.lock().await, vec![(FRAME_PAGE_SCORE, FRAME.to_string())]);
        let m = meta.lock().await;
        assert!(m[FRAME].frame && m[FRAME].in_article == Some(true), "{m:?}");
        assert_eq!(m.len(), 1, "{m:?}");
    }

    #[test]
    fn frames_are_dropped_beside_the_pages_own_video() {
        let frame_meta = StreamMeta { in_article: Some(true), frame: true, ..Default::default() };
        let own = "https://www.example-news.gr/media/own/clip.mp4";
        let side = "https://www.youtube.com/watch?v=sIdEbArViD1";
        let net = "https://cdn.example-news.gr/hls/master.m3u8";

        // The article's own <video>: the frame goes.
        let meta: HashMap<String, StreamMeta> =
            [(FRAME.to_string(), frame_meta), (own.to_string(), StreamMeta { in_article: Some(true), ..Default::default() })].into();
        let (list, m) = frames_only_alone(vec![(FRAME_PAGE_SCORE, FRAME.to_string()), (40, own.to_string())], meta);
        assert_eq!(list, vec![(40, own.to_string())]);
        assert!(!m.contains_key(FRAME));

        // A sidebar embed is not the page's own: the frame stays and comes first.
        let meta: HashMap<String, StreamMeta> =
            [(FRAME.to_string(), frame_meta), (side.to_string(), StreamMeta { in_article: Some(false), ..Default::default() })].into();
        let (list, m) = frames_only_alone(vec![(FRAME_PAGE_SCORE, FRAME.to_string()), (95, side.to_string())], meta);
        assert_eq!(list.len(), 2);
        let (sorted, m) = final_candidates(list, &m);
        assert_eq!(sorted[0].1, FRAME, "{sorted:?}");
        assert!(is_demoted(&m, side));

        // A network stream (no meta) is the page's own.
        let meta: HashMap<String, StreamMeta> = [(FRAME.to_string(), frame_meta)].into();
        let (list, m) = frames_only_alone(vec![(FRAME_PAGE_SCORE, FRAME.to_string()), (100, net.to_string())], meta);
        assert_eq!(list, vec![(100, net.to_string())]);
        assert!(m.is_empty());

        // Alone, the frame is the candidate.
        let meta: HashMap<String, StreamMeta> = [(FRAME.to_string(), frame_meta)].into();
        let (list, _) = frames_only_alone(vec![(FRAME_PAGE_SCORE, FRAME.to_string())], meta);
        assert_eq!(list, vec![(FRAME_PAGE_SCORE, FRAME.to_string())]);
    }

    #[test]
    fn a_frame_is_no_story_video_and_stays_a_frame_only_with_another_frame() {
        let frame_meta = StreamMeta { in_article: Some(true), frame: true, ..Default::default() };
        let meta: HashMap<String, StreamMeta> = [(FRAME.to_string(), frame_meta)].into();
        assert!(!has_story_video(&meta, [FRAME.to_string()].iter()));
        let embed = StreamMeta { in_article: Some(true), ..Default::default() };
        assert!(frame_meta.merged(frame_meta).frame);
        assert!(!frame_meta.merged(embed).frame);
        assert!(!embed.merged(frame_meta).frame);
    }

    /// P28.1: the player above the article's body is `Some(false)`, its rendition only a network
    /// request. The master in the rendition's place stays ahead of the body's embed, and the page's own
    /// video beside an unnamed frame, as the rendition was.
    #[test]
    fn a_master_is_ranked_no_lower_than_the_rendition_it_stands_for() {
        let (master, child, embed) = ("https://cdn.example/id/master.m3u8", "https://cdn.example/id/720p/index.m3u8", "https://www.youtube.com/watch?v=iNtHeBoDy01");
        let outside = StreamMeta { in_article: Some(false), ..Default::default() };
        let inside = StreamMeta { in_article: Some(true), ..Default::default() };
        let found = Masters { masters: vec![(master.into(), vec![child.into()])], ..Default::default() };
        for other in [(embed, inside), (FRAME, StreamMeta { frame: true, ..inside })] {
            for place in [outside, StreamMeta { elsewhere: true, ..outside }, StreamMeta { declared: true, ..Default::default() }] {
                let mut list = vec![(100, master.to_string()), (100, child.to_string()), (95, other.0.to_string())];
                let mut meta: HashMap<String, StreamMeta> = [(master.to_string(), place), (other.0.to_string(), other.1)].into();
                take_masters(&found, &mut list, &mut meta, &mut HashMap::new());
                let (list, meta) = frames_only_alone(list, meta);
                let (sorted, _) = final_candidates(list, &meta);
                assert_eq!(sorted[0].1, master, "{} {place:?}", other.0);
                assert!(!sorted.iter().any(|(_, u)| u == child || u == FRAME), "{sorted:?}");
            }
        }
        // Both placed outside: it stays behind the article's own.
        let mut list = vec![(100, master.to_string()), (100, child.to_string()), (95, embed.to_string())];
        let mut meta: HashMap<String, StreamMeta> = [(master.to_string(), outside), (child.to_string(), outside), (embed.to_string(), inside)].into();
        take_masters(&found, &mut list, &mut meta, &mut HashMap::new());
        assert_eq!(final_candidates(list, &meta).0[0].1, embed);
    }

    #[test]
    fn a_vendor_pass_drops_the_first_sniffs_frames() {
        let frame_meta = StreamMeta { in_article: Some(true), frame: true, ..Default::default() };
        let pass = cnx_pass();
        let header = "https://www.youtube.com/watch?v=hEaDeRsHoW2";
        let header_meta = StreamMeta { link: true, ..Default::default() };
        let first = sniffed_with(&[FRAME, header], [(FRAME.to_string(), frame_meta), (header.to_string(), header_meta)].into());
        let hi = format!("https://vid.connatix.com/{CNX_ID}/v3/1080_h264.mp4");
        let second = sniffed_with(&[hi.as_str()], HashMap::new());
        let out = pick_pass(first, second, &pass).media.unwrap();
        assert_eq!(out.all_streams, vec![hi, header.to_string()], "the frame must go beside the pass's video");
        assert!(!out.meta.contains_key(FRAME));
    }

    /// P21.6a (HANDOFF 4.12): the unnamed-player block reads markup only and
    /// never builds an address from a template.
    #[test]
    fn the_unnamed_player_block_reads_markup_only() {
        let script = dom_embed_script();
        assert!(script.contains("namedEls.add(el)"));
        let s = script.find("// 10g.").expect("the 10g block");
        let e = script[s..].find("// 11.").expect("its end") + s;
        let block = &script[s..e];
        assert!(block.contains("type: 'iframe_page'"));
        assert!(block.contains("inArticle(f) !== true || elsewhereCard(f)"));
        assert!(block.contains("namedEls.has(f)"));
        for bad in ["${", "eval(", "new Function"] {
            assert!(!block.contains(bad), "{bad} in the 10g block");
        }
    }
}
