//! Whether a video nobody at MCR has vouched for goes to the watchfolder by
//! itself (plan P28.2): one an unnamed player of the article gave, or one the
//! repair found. Decided from what the page showed and what MCR decided
//! before; a person is asked only in doubt. Pure: the caller reads the store.
//!
//! `Auto` still depends on the downloaded file: it must have sound and be at
//! least `min_secs` long ([`judge_source`], `DeliveryMode::Judged`).

use crate::article::MAX_AD_SECS;
use crate::probe::SourceProbe;

/// Longer than any advertisement ([`MAX_AD_SECS`]).
pub const PAST_ADS_SECS: u32 = MAX_AD_SECS as u32 + 1;
/// Shorter than this is no story's video.
pub const MIN_STORY_SECS: u32 = 5;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Decision {
    /// Delivered without approval when the file has sound and is this long.
    Auto { min_secs: u32 },
    /// Waits for MCR. `None`: nothing speaks against the video, but it may
    /// not go by itself (approvals only, or the store could not be read).
    Hold(Option<Why>),
}

/// Why a video waits for MCR. The texts are stored (`held_outputs.why`) and
/// read by the desk: never change one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Why {
    NoSound,
    Short,
    PictureOnly,
    NoId,
    SeveralPlayers,
    RejectedBefore,
    Recipe,
    Llm,
    WrongBefore,
}

impl Why {
    pub fn as_str(self) -> &'static str {
        match self {
            Why::NoSound => "no_sound",
            Why::Short => "short",
            Why::PictureOnly => "picture_only",
            Why::NoId => "no_id",
            Why::SeveralPlayers => "several_players",
            Why::RejectedBefore => "rejected_before",
            Why::Recipe => "recipe",
            Why::Llm => "llm",
            Why::WrongBefore => "wrong_before",
        }
    }
}

/// MCR's last decision on the videos of a player's host.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HostStanding {
    Approved,
    Rejected,
    Unknown,
    /// The address has no host, or the store did not answer.
    Unreadable,
}

/// What is known of a video that an unnamed player of the article gave.
#[derive(Debug, Clone, Copy)]
pub struct PlayerEvidence<'a> {
    /// `repair.auto_approve`.
    pub auto_approve: bool,
    pub host: HostStanding,
    /// The player's own page: never the server its stream is on.
    pub page: &'a str,
    /// The address the job downloads.
    pub stream: &'a str,
    /// The unnamed player pages of the article body.
    pub frame_pages: &'a [String],
    /// Streams known to be a picture without its sound.
    pub picture_only: &'a [String],
    /// The site shows the player's page on its other articles too (P3.16): what it
    /// plays is new every time (its latest video), whatever its address says.
    pub page_on_other_articles: bool,
    /// The page or the player asked for video advertising.
    pub video_ads: bool,
}

/// Whether the video of an unnamed player goes to the watchfolder by itself.
pub fn judge_player(e: &PlayerEvidence) -> Decision {
    let past_ads = |least: u32| Decision::Auto { min_secs: if e.video_ads { PAST_ADS_SECS } else { least } };
    match e.host {
        HostStanding::Unreadable => return Decision::Hold(None),
        HostStanding::Rejected => return Decision::Hold(Some(Why::RejectedBefore)),
        HostStanding::Approved if !e.auto_approve => return past_ads(0),
        HostStanding::Unknown if !e.auto_approve => return Decision::Hold(None),
        HostStanding::Approved | HostStanding::Unknown => {}
    }
    if e.picture_only.iter().any(|u| u == e.stream) {
        return Decision::Hold(Some(Why::PictureOnly));
    }
    if e.host == HostStanding::Approved {
        return past_ads(0);
    }
    if e.page_on_other_articles {
        return Decision::Hold(Some(Why::NoId));
    }
    let own = omni_core::urlnorm::player_host(e.page);
    if e.frame_pages.iter().any(|p| omni_core::urlnorm::player_host(p) != own) {
        return Decision::Hold(Some(Why::SeveralPlayers));
    }
    if !names_one_video(e.page) {
        return Decision::Hold(Some(Why::NoId));
    }
    past_ads(MIN_STORY_SECS)
}

/// What is known of a verified video the repair found, when its recipe has not
/// yet earned MCR's trust on the site.
#[derive(Debug, Clone, Copy)]
pub struct RepairEvidence {
    /// `repair.auto_approve`.
    pub auto_approve: bool,
    /// `repair.auto_deliver_after_approvals`: 0 = nothing repaired goes by itself.
    pub after_approvals: i64,
    /// A stored recipe gave the address.
    pub stored_recipe: bool,
    /// The model gave the address, or wrote the recipe.
    pub by_model: bool,
    /// MCR rejected a video of this job, or sent it back after an automatic delivery.
    pub wrong_before: bool,
    /// MCR rejected a video of this recipe on this site.
    pub recipe_rejected: bool,
    /// The video is queued already as a sibling of this job: it would air twice.
    pub already_queued: bool,
    pub checks_ok: bool,
    pub in_article: Option<bool>,
    /// The length is the one the page states.
    pub length_matched: bool,
    /// No other video passed the checks, and every other one the search met was looked at.
    pub only_verified: bool,
    /// The page showed an advertisement's media file.
    pub ad_media: bool,
    pub duration_secs: f64,
}

/// Whether a repaired video goes to the watchfolder by itself.
pub fn judge_repaired(e: &RepairEvidence) -> Decision {
    if e.by_model {
        return Decision::Hold(Some(Why::Llm));
    }
    if e.wrong_before {
        return Decision::Hold(Some(Why::WrongBefore));
    }
    let may = e.auto_approve && e.after_approvals > 0 && e.stored_recipe && !e.recipe_rejected && !e.already_queued;
    if may && e.checks_ok && e.in_article == Some(true) {
        if e.length_matched {
            return Decision::Auto { min_secs: MIN_STORY_SECS };
        }
        if e.only_verified && !e.ad_media && e.duration_secs > MAX_AD_SECS {
            return Decision::Auto { min_secs: PAST_ADS_SECS };
        }
    }
    Decision::Hold(Some(Why::Recipe))
}

/// What the downloaded file says against delivering it by itself; `None`: nothing.
pub fn judge_source(source: &SourceProbe, min_secs: u32) -> Option<Why> {
    if source.audio.is_none() {
        return Some(Why::NoSound);
    }
    let secs = source.picture_secs();
    let known = secs.is_finite() && secs > 0.0;
    (!known || secs < f64::from(min_secs)).then_some(Why::Short)
}

/// Query keys that never name a video.
const NOT_AN_ID: &[&str] = &[
    "ref", "referrer", "referer", "autoplay", "width", "height", "ver", "version", "host", "domain", "origin", "fbclid", "gclid", "cb", "cache",
    "cachebuster", "nocache", "rnd", "rand", "random", "ts", "t", "timestamp", "_",
];

/// Query keys, without `_` and `-`, that name an account, a channel, a list or
/// the player itself: it plays what is newest there.
const NAMES_A_SOURCE: &[&str] = &[
    "channel", "channelid", "playlist", "playlistid", "list", "site", "siteid", "publisher", "publisherid", "account", "accountid", "partner",
    "partnerid", "client", "clientid", "playerid", "player", "uiconfid", "widgetid", "wid", "category", "tag",
];

/// Path segments whose next one names such a source.
const BEFORE_A_SOURCE: &[&str] =
    &["playlist", "playlists", "channel", "channels", "list", "category", "tag", "p", "sp", "uiconf_id", "partner_id"];

/// Words of a player page's own name.
const PLAYER_WORDS: &[&str] = &[
    "responsive", "content", "default", "article", "iframe", "player", "stream", "widget", "embed", "frame", "index", "media", "video", "html",
    "live", "main", "page", "view", "home", "show", "playkit", "web", "jw", "js", "tv",
];

/// Whether a player's address names one video: a path segment or a query
/// value is an id or a slug. `/player` and `/embed/live` play whatever the
/// site puts there, and an account, a channel or a list what is newest in it.
pub fn names_one_video(url: &str) -> bool {
    let Ok(url) = url::Url::parse(url.trim()) else { return false };
    let mut of_a_source = false;
    let in_path = url.path_segments().into_iter().flatten().any(|seg| {
        let counts = !std::mem::replace(&mut of_a_source, BEFORE_A_SOURCE.contains(&seg.to_ascii_lowercase().as_str()));
        counts && is_id(&decoded(seg))
    });
    in_path
        || url.query_pairs().any(|(key, value)| {
            let key = key.to_ascii_lowercase();
            let source = NAMES_A_SOURCE.contains(&key.replace(['_', '-'], "").as_str());
            let named = !source && !NOT_AN_ID.contains(&key.as_str()) && !key.starts_with("utm_") && !key.contains("color") && !(key == "v" && is_version(&value));
            named && is_id(&value)
        })
}

fn decoded(segment: &str) -> String {
    let query = format!("s={}", segment.replace('+', "%2B").replace('&', "%26"));
    url::form_urlencoded::parse(query.as_bytes()).next().map(|(_, v)| v.into_owned()).unwrap_or_default()
}

fn is_id(token: &str) -> bool {
    let token = [".html", ".htm", ".php", ".aspx", ".mp4", ".m3u8", ".mpd", ".webm"].iter().find_map(|e| token.strip_suffix(e)).unwrap_or(token);
    // A host, an address or a dotted version keeps its punctuation.
    if !token.chars().all(|c| c.is_alphanumeric() || c == '-' || c == '_') {
        return false;
    }
    let words: Vec<&str> = token.split(['-', '_']).filter(|w| !w.is_empty() && !(w.starts_with(['v', 'V']) && is_version(w)) && !is_size(w)).collect();
    words.iter().any(|w| is_id_word(w)) || (words.len() >= 3 && words.iter().any(|w| !is_player_word(w)))
}

fn is_id_word(word: &str) -> bool {
    let len = word.chars().count();
    let digits = word.chars().filter(char::is_ascii_digit).count();
    if digits == len {
        return len >= 5;
    }
    let mixed = word.chars().any(char::is_uppercase) && word.chars().any(char::is_lowercase);
    ((len >= 6 && digits > 0) || (len >= 8 && mixed)) && !is_player_word(word)
}

/// `player`, `EmbedPlayer`, `html5player2`: only the page's own name.
fn is_player_word(word: &str) -> bool {
    if word.chars().filter(char::is_ascii_digit).count() > 4 {
        return false;
    }
    let mut rest: String = word.chars().filter(|c| !c.is_ascii_digit()).collect::<String>().to_lowercase();
    for w in PLAYER_WORDS {
        rest = rest.replace(w, "");
    }
    rest.is_empty()
}

/// `3`, `v12`, `1.2.3`.
fn is_version(s: &str) -> bool {
    s.strip_prefix(['v', 'V']).unwrap_or(s).split('.').all(|n| !n.is_empty() && n.chars().all(|c| c.is_ascii_digit()))
}

fn is_size(s: &str) -> bool {
    let number = |n: &str| !n.is_empty() && n.len() <= 4 && n.chars().all(|c| c.is_ascii_digit());
    s.to_ascii_lowercase().split_once('x').is_some_and(|(w, h)| number(w) && number(h))
}

#[cfg(test)]
#[path = "auto_decision_tests.rs"]
mod tests;
