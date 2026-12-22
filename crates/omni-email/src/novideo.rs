//! Mail that is no video request (P22.1): the desk's advice to dismiss it, the
//! section a mail is listed under, and the ignore rules worth suggesting after
//! MCR dismissed the same kind of mail a few times.
//!
//! Pure. The advice never acts: MCR presses the button, and a suggested rule
//! is made only through the ignore-rule dialog. Mail of the station's own
//! people is never advised, and whatever is unknown (a text not read whole, a
//! link count never taken) counts against the advice.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::LazyLock;

use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};

use omni_core::models::{
    JobStatus, Journalist, MailDismissal, MailIgnoreRule, NewMailIgnoreRule, RuleCandidate, SenderHistory, SenderMail,
    SuggestionDecline,
};

use crate::ignore_rules;
use crate::inbox::EntryState;
use crate::locker_notice::fold;
use crate::mail::AttachmentMeta;
use crate::parser::{self, LineRole};

// ---------------------------------------------------------------------------
// Does the text ask for something?
// ---------------------------------------------------------------------------

/// The start of a word that speaks of video or archive work, compared folded
/// (`fold`: no accents, one script for the letters both have, so «μοντα» is
/// `monta` too). Generous on purpose: a word too many only keeps a mail in sight.
static STEMS: LazyLock<Vec<String>> = LazyLock::new(|| {
    [
        "βιντε", "video", "vinteo", "πλανα", "πλανο", "πλανων", "plana", "κατεβ", "download", "youtube", "mxf", "mp4", "mov",
        "νταλετ", "dalet", "ρεπορταζ", "ηχητικ", "δηλωσ", "μοντα", "υλικο", "αρχει", "arxei", "archei", "archiv", "raw", "footage",
        "ingest", "import", "εισαγωγη", "συνεντευξ", "ζωντανα", "live", "trailer", "τρειλερ",
    ]
    .iter()
    .map(|s| fold(s))
    .collect()
});

/// The first line of a forwarded message's header, below a `--` signature
/// (the line roles call everything there the signature).
static FORWARD_HEADERS: LazyLock<Vec<String>> = LazyLock::new(|| ["from:", "απο:"].iter().map(|s| fold(s)).collect());

static FORWARD_PREFIXES: LazyLock<Vec<String>> = LazyLock::new(|| ["fw:", "fwd:", "πρ:", "πρθ:"].iter().map(|s| fold(s)).collect());

/// Headings that start a legal notice whatever follows on the line.
static LEGAL_HEADINGS: LazyLock<Vec<String>> =
    LazyLock::new(|| ["disclaimer", "αποποιηση ευθυνης", "confidentiality notice"].iter().map(|s| fold(s)).collect());
/// How a legal notice's sentence starts; only with one of [`LEGAL_WORDS`] on
/// the same line («This email is about the video» is a request).
static LEGAL_STARTS: LazyLock<Vec<String>> = LazyLock::new(|| {
    [
        "this e-mail", "this email", "this message", "the information", "the contents", "το παρον", "αυτο το", "το μηνυμα αυτο",
        "οι πληροφοριες",
    ]
    .iter()
    .map(|s| fold(s))
    .collect()
});
static LEGAL_WORDS: LazyLock<Vec<String>> = LazyLock::new(|| {
    ["confidential", "privileged", "intended recipient", "intended only", "intended solely", "εμπιστευτικ", "απορρητ", "παραληπτη"]
        .iter()
        .map(|s| fold(s))
        .collect()
});

fn starts_a_legal_notice(folded_line: &str) -> bool {
    let line = folded_line.trim_start_matches(|c: char| !c.is_alphanumeric());
    LEGAL_HEADINGS.iter().any(|h| line.starts_with(h.as_str()))
        || (LEGAL_STARTS.iter().any(|s| line.starts_with(s.as_str())) && LEGAL_WORDS.iter().any(|w| line.contains(w.as_str())))
}

fn has_a_stem(folded: &str) -> bool {
    folded.split(|c: char| !c.is_alphanumeric()).any(|word| {
        // «important» is in every announcement and is no `import`.
        !word.starts_with("IMPORTAN") && STEMS.iter().any(|s| word.starts_with(s.as_str()))
    })
}

/// A file or folder on the station's network or a PC (`\\\\server\\share`, `D:\\…`): staff
/// send these for MCR to import, and no link or attachment says so.
fn names_a_path(line: &str) -> bool {
    let b = line.as_bytes();
    b.windows(3).enumerate().any(|(i, w)| {
        (w[0] == b'\\' && w[1] == b'\\' && w[2].is_ascii_alphanumeric())
            || (w[0].is_ascii_alphabetic() && w[1] == b':' && w[2] == b'\\' && (i == 0 || !b[i - 1].is_ascii_alphanumeric()))
    })
}

/// Whether a mail speaks of video or archive work, or names a file on the
/// network, so a person should read it. Links do not count, nor quoted history, the signature, or a legal
/// notice and what follows it, up to a forwarded message: a forward comes
/// below the sender's own signature and notice.
pub fn asks_for_something(subject: &str, body: &str) -> bool {
    if has_a_stem(&fold(subject)) {
        return true;
    }
    // Below a signature or a notice, until a forwarded message's header. Under a
    // reply's signature that header is only history.
    let subject_folded = fold(subject.trim_start());
    let forward = FORWARD_PREFIXES.iter().any(|p| subject_folded.starts_with(p.as_str()));
    let mut skipping = false;
    for line in parser::view_lines(body, subject) {
        let header = fold(line.text.trim_start());
        if line.role == LineRole::Forwarded || (forward && line.role == LineRole::Signature && FORWARD_HEADERS.iter().any(|h| header.starts_with(h.as_str()))) {
            skipping = false;
            continue;
        }
        if line.text.trim() == "--" {
            skipping = true;
        }
        if skipping || line.role == LineRole::Quoted {
            continue;
        }
        if names_a_path(&line.text) {
            return true;
        }
        let mut text = line.text.clone();
        for (range, _) in line.links.iter().rev() {
            text.replace_range(range.clone(), " ");
        }
        let folded = fold(&text);
        if starts_a_legal_notice(&folded) {
            skipping = true;
            continue;
        }
        if has_a_stem(&folded) {
            return true;
        }
    }
    false
}

// ---------------------------------------------------------------------------
// The advice
// ---------------------------------------------------------------------------

/// Why the desk advises to dismiss a mail.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AdviceCode {
    /// Bulk mail by its headers that made no job.
    Bulk,
    /// MCR dismissed this sender before, and no mail of theirs made a job.
    SenderHistory,
    /// Every link of it was opened and held no video.
    NoVideoFound,
    /// From outside, with nothing to download and no request in its text.
    OutsideNoLink,
}

impl AdviceCode {
    /// The name it has in the API and in `mail_dismissals.advice`.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Bulk => "bulk",
            Self::SenderHistory => "sender_history",
            Self::NoVideoFound => "no_video_found",
            Self::OutsideNoLink => "outside_no_link",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Advice {
    pub code: AdviceCode,
    /// Only a sure one may be dismissed together with others.
    pub sure: bool,
}

/// A visible job of the mail.
#[derive(Debug, Clone, Copy)]
pub struct JobFact<'a> {
    pub status: &'a str,
    pub error_code: Option<&'a str>,
}

impl JobFact<'_> {
    /// It ended because its page had no video, or was a photo; not one that
    /// runs again, was delivered, or waits for a manual download.
    pub(crate) fn ended_without_video(&self) -> bool {
        matches!(JobStatus::parse(self.status), Some(JobStatus::RequiresReview | JobStatus::Failed | JobStatus::Cancelled))
            && matches!(self.error_code, Some("NO_VIDEO_ON_PAGE" | "IS_PHOTO"))
    }
}

/// What [`advise`] looks at. `Default` advises nothing.
#[derive(Debug, Clone, Default)]
pub struct MailFacts<'a> {
    /// Listed as usual: not archived, ignored or failed.
    pub listed: bool,
    /// [`sender_can_be_advised`].
    pub sender_ok: bool,
    pub bulk: bool,
    /// A video or audio file is attached ([`has_media_attachment`]).
    pub media_attached: bool,
    /// Links its view offers that the parser did not read, or it is not known.
    pub unread_offers: bool,
    /// Links past the per-mail limit.
    pub over_limit: bool,
    pub jobs: Vec<JobFact<'a>>,
    /// It had jobs that are not in `jobs`: removed, archived one by one, or
    /// made by an earlier copy of the same mail.
    pub other_jobs: bool,
    /// Links MCR may well want ([`crate::inbox::Entry::open_links`]).
    pub open_links: usize,
    /// [`asks_for_something`], or it is not known.
    pub asks: bool,
    pub sender: SenderHistory,
}

/// Earlier dismissals of a sender that make the next one sure.
const HISTORY_DISMISSALS: usize = 2;

/// Whether to advise MCR to dismiss a mail; the first reason that holds.
pub fn advise(f: &MailFacts) -> Option<Advice> {
    if !f.listed || !f.sender_ok || f.media_attached || f.unread_offers || f.over_limit {
        return None;
    }
    if !f.jobs.is_empty() {
        let none_found = f.jobs.iter().all(JobFact::ended_without_video);
        // A link the mail view still offers may be the video: a person looks first.
        return (none_found && !f.asks && f.open_links == 0).then_some(Advice { code: AdviceCode::NoVideoFound, sure: true });
    }
    if f.other_jobs {
        return None;
    }
    if f.bulk {
        return Some(Advice { code: AdviceCode::Bulk, sure: true });
    }
    if f.asks {
        return None;
    }
    if f.open_links > 0 {
        return None;
    }
    if f.sender.dismissed >= HISTORY_DISMISSALS && !f.sender.made_jobs {
        return Some(Advice { code: AdviceCode::SenderHistory, sure: true });
    }
    Some(Advice { code: AdviceCode::OutsideNoLink, sure: false })
}

/// Whether mail from `from` may be advised at all: a whole address of someone
/// outside the station, and no transfer service (which may deliver files).
/// While the roster gives no domain of the station's own (a fresh
/// installation), nobody is known to be outside, so nobody is advised.
pub fn sender_can_be_advised(from: &str, roster: &[Journalist]) -> bool {
    let rule = NewMailIgnoreRule { sender: from.into(), ..Default::default() };
    // `validate` refuses what is no address, and a transfer service without a phrase.
    ignore_rules::validate(&rule, roster, &|_| None).is_ok()
        && !ignore_rules::is_protected(from, roster)
        && parser::is_outsider(from, roster)
}

const MEDIA_EXTENSIONS: &[&str] =
    &["mp4", "mov", "mxf", "avi", "mkv", "m4v", "webm", "mts", "wmv", "mp3", "wav", "m4a", "aac"];

/// Whether a video or audio file is attached, by its type or its name.
pub fn has_media_attachment(attachments: &[AttachmentMeta]) -> bool {
    attachments.iter().any(|a| {
        let kind = a.content_type.trim().to_ascii_lowercase();
        let extension = a.name.trim().rsplit_once('.').map(|(_, e)| e.to_ascii_lowercase());
        kind.starts_with("video/")
            || kind.starts_with("audio/")
            || extension.is_some_and(|e| MEDIA_EXTENSIONS.contains(&e.as_str()))
    })
}

// ---------------------------------------------------------------------------
// The section
// ---------------------------------------------------------------------------

/// Where today's list shows a mail, in the order of the list (owner
/// 2026-12-21: grouped by need).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Section {
    /// A video, or the mail itself, needs a person.
    Needs,
    /// No video, but the text asks for something, or a link was left out.
    Ask,
    /// Waiting or being worked on.
    Active,
    /// Delivered, not marked «Έγινε ingest» yet.
    Ready,
    Finished,
    /// Nothing to download and nothing asked: folded.
    NoVideo,
}

/// The section of an entry with this state.
pub fn section_of(state: EntryState, advice: Option<Advice>, asks: bool, open_links: usize, to_ingest: usize) -> Section {
    match state {
        EntryState::Attention | EntryState::Approval | EntryState::Failed => {
            if advice.is_some_and(|a| a.code == AdviceCode::NoVideoFound) {
                Section::NoVideo
            } else {
                Section::Needs
            }
        }
        EntryState::Active => Section::Active,
        EntryState::Done if to_ingest > 0 => Section::Ready,
        EntryState::Done => Section::Finished,
        EntryState::Empty => {
            // A newsletter that says "video" asks nothing of MCR.
            if advice.is_some_and(|a| a.sure) {
                Section::NoVideo
            } else if asks || open_links > 0 {
                Section::Ask
            } else {
                Section::NoVideo
            }
        }
        EntryState::Archived | EntryState::Ignored => Section::Finished,
    }
}

// ---------------------------------------------------------------------------
// Suggested ignore rules
// ---------------------------------------------------------------------------

/// Dismissals older than this no longer count towards a suggestion.
pub const SUGGESTION_DAYS: i64 = 60;
/// A declined suggestion stays away this long.
pub const DECLINE_DAYS: i64 = 90;
/// Dismissed mails of one kind before a rule is suggested.
pub const SUGGESTION_DISMISSALS: usize = 3;
pub const MAX_SUGGESTIONS: usize = 5;

/// An ignore rule worth offering to MCR, for one exact address.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Suggestion {
    pub sender: String,
    pub sender_name: Option<String>,
    /// Only mail with this in its subject; `None`: every mail of the sender.
    pub phrase: Option<String>,
    /// Different mails MCR dismissed.
    pub dismissed: usize,
    /// Stored mails the rule would have matched.
    pub seen: usize,
    /// The newest dismissed mail, to make the rule from.
    pub last_key: String,
}

/// What the suggestions are worked out from.
#[derive(Debug, Clone, Copy)]
pub struct SuggestFacts<'a> {
    /// Those that still stand.
    pub dismissals: &'a [MailDismissal],
    /// Every stored mail of the senders in `dismissals`.
    pub mails: &'a [SenderMail],
    pub rules: &'a [MailIgnoreRule],
    pub declines: &'a [SuggestionDecline],
    pub roster: &'a [Journalist],
    pub now: DateTime<Utc>,
}

/// The rules worth suggesting now, the newest dismissal first, at most
/// [`MAX_SUGGESTIONS`]. A suggestion makes no rule by itself.
pub fn suggest(f: &SuggestFacts) -> Vec<Suggestion> {
    let mut all = every_suggestion(f);
    all.truncate(MAX_SUGGESTIONS);
    all
}

/// The suggestion there is now for one of `senders` (the first that has one),
/// beyond the cap of [`suggest`] too. Works them out once, however many are asked.
pub fn suggest_for(f: &SuggestFacts, senders: &[&str]) -> Option<Suggestion> {
    let all = every_suggestion(f);
    senders.iter().find_map(|s| {
        let sender = s.trim().to_lowercase();
        all.iter().find(|x| x.sender == sender).cloned()
    })
}

fn every_suggestion(f: &SuggestFacts) -> Vec<Suggestion> {
    let since = f.now - Duration::days(SUGGESTION_DAYS);
    // Per sender, each dismissed mail once.
    let mut seen = HashSet::new();
    let mut by_sender: BTreeMap<&str, Vec<&MailDismissal>> = BTreeMap::new();
    for d in f.dismissals {
        let Some(sender) = d.sender.as_deref().filter(|s| !s.is_empty()) else { continue };
        if d.dismissed_at.is_some_and(|at| at >= since) && seen.insert(d.key.as_str()) {
            by_sender.entry(sender).or_default().push(d);
        }
    }
    let mut mails_of: HashMap<&str, Vec<&SenderMail>> = HashMap::new();
    for m in f.mails {
        mails_of.entry(m.sender.as_str()).or_default().push(m);
    }

    let mut out: Vec<(Option<DateTime<Utc>>, Suggestion)> = Vec::new();
    for (sender, mut dismissed) in by_sender {
        if dismissed.len() < SUGGESTION_DISMISSALS || !sender_can_be_advised(sender, f.roster) {
            continue;
        }
        // What a rule already stops from now on counts for nothing here.
        dismissed.retain(|d| !f.rules.iter().any(|r| rule_covers(r, sender, d)));
        let mails = mails_of.get(sender).map(Vec::as_slice).unwrap_or_default();
        if !mails.iter().any(|m| m.has_jobs) {
            out.extend(one_suggestion(f, sender, None, &dismissed, mails));
            continue;
        }
        // Some of their mail is wanted: only a kind that never made a job.
        let mut kinds: BTreeMap<String, Vec<&MailDismissal>> = BTreeMap::new();
        for d in &dismissed {
            if let Some(p) = d.phrase.as_deref().map(fold).filter(|p| p.split_whitespace().count() >= 2) {
                kinds.entry(p).or_default().push(d);
            }
        }
        for (folded, of_kind) in kinds {
            let matching: Vec<&SenderMail> =
                mails.iter().filter(|m| fold(m.subject.as_deref().unwrap_or("")).contains(&folded)).copied().collect();
            if !matching.iter().any(|m| m.has_jobs) {
                let phrase = of_kind.iter().max_by_key(|d| d.dismissed_at).and_then(|d| d.phrase.as_deref());
                out.extend(one_suggestion(f, sender, phrase, &of_kind, &matching));
            }
        }
    }
    out.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.sender.cmp(&b.1.sender)).then_with(|| a.1.phrase.cmp(&b.1.phrase)));
    out.into_iter().map(|(_, s)| s).collect()
}

/// The suggestion of one rule, unless too few mails, declined, not a rule
/// [`ignore_rules::validate`] takes, or with no mail left to make it from.
/// `mails`: the stored mails the rule would have matched, newest first.
fn one_suggestion(
    f: &SuggestFacts,
    sender: &str,
    phrase: Option<&str>,
    dismissed: &[&MailDismissal],
    mails: &[&SenderMail],
) -> Option<(Option<DateTime<Utc>>, Suggestion)> {
    if dismissed.len() < SUGGESTION_DISMISSALS {
        return None;
    }
    let declined_since = f.now - Duration::days(DECLINE_DAYS);
    let folded = phrase.map(fold).unwrap_or_default();
    let declined = f.declines.iter().any(|d| {
        d.sender == sender && fold(&d.phrase) == folded && d.declined_at.is_some_and(|at| at >= declined_since)
    });
    if declined {
        return None;
    }
    let rule = NewMailIgnoreRule { sender: sender.into(), subject_phrase: phrase.map(String::from), ..Default::default() };
    ignore_rules::validate(&rule, f.roster, &|_| None).ok()?;
    let last = dismissed.iter().filter(|d| mails.iter().any(|m| m.key == d.key)).max_by_key(|d| d.dismissed_at)?;
    Some((
        last.dismissed_at,
        Suggestion {
            sender: sender.into(),
            sender_name: mails.iter().filter_map(|m| m.from_name.as_deref()).map(str::trim).find(|n| !n.is_empty()).map(String::from),
            phrase: phrase.map(String::from),
            dismissed: dismissed.len(),
            seen: mails.len(),
            last_key: last.key.clone(),
        },
    ))
}

/// Whether the enabled rule `r` a person made is for mail like `d`, by its
/// sender and subject (a phrase of the text is not looked at: the rule is
/// taken to cover it). The built-in rules saw the mail and let it through.
fn rule_covers(r: &MailIgnoreRule, sender: &str, d: &MailDismissal) -> bool {
    let (true, None, Some(of)) = (r.enabled, &r.builtin, &r.sender) else { return false };
    let rule = NewMailIgnoreRule {
        sender: of.clone(),
        sender_is_domain: r.sender_is_domain,
        subject_phrase: r.subject_phrase.clone(),
        ..Default::default()
    };
    let mail = RuleCandidate { from_address: Some(sender.into()), subject: d.subject.clone(), ..Default::default() };
    ignore_rules::preview(&rule, &[mail]).matched > 0
}

#[cfg(test)]
mod tests {
    use super::*;

    fn person(surname: &str, email: &str) -> Journalist {
        serde_json::from_value(serde_json::json!({
            "id": 0, "surname": surname, "full_name": surname, "emails": [email], "aliases": [], "default_priority": 0
        }))
        .unwrap()
    }
    fn roster() -> Vec<Journalist> {
        vec![person("GEORGIOU", "e.georgiou@station.example"), person("MCR", "desk@station.example")]
    }

    fn code(f: &MailFacts) -> Option<(AdviceCode, bool)> {
        advise(f).map(|a| (a.code, a.sure))
    }
    /// An outsider's mail with nothing in it.
    fn outside() -> MailFacts<'static> {
        MailFacts { listed: true, sender_ok: true, ..Default::default() }
    }
    fn job(status: &'static str, error_code: Option<&'static str>) -> JobFact<'static> {
        JobFact { status, error_code }
    }

    /// Negative control: without the `-- ` / quote / notice cuts the four «no» bodies ask.
    #[test]
    fn a_text_asks_when_it_speaks_of_video_or_archive_work() {
        for (subject, body) in [
            ("ΘΕΜΑΤΑ", "Να βρεθούν από το αρχείο μας για αύριο"),
            ("Θέματα", "Καλημέρα, στέλνω βιντεάκι"),
            ("ΠΛΆΝΑ ΛΙΜΑΝΙ", ""),
            ("x", "Θα κατέβει το Mp4;"),
            ("x", "στειλε μου ta vinteo kai ta plana"),
            ("x", "apo to arxeio"),
            ("Ηχητικό δηλώσεων", ""),
            ("x", "This email is about the video of the port"),
            ("x", "Θέλουμε live σύνδεση"),
            ("x", "για το μοντάζ"),
        ] {
            assert!(asks_for_something(subject, body), "{subject} / {body}");
        }
        for (subject, body) in [
            ("Φωτογραφίες", "Σας στέλνω τους τίτλους και δύο φωτογραφίες"),
            ("Important news", "An important zoom call"),
            ("Τίτλοι", "https://www.portal.example/video/plana.mp4"),
            ("Τίτλοι", "Τίτλοι ημέρας\n--\nΤμήμα Αρχείου\nwww.portal.example"),
            ("RE: Τίτλοι", "Εντάξει https://youtu.be/abc12345678\nFrom: A <a@b.example>\nSent: today\nSubject: x\nτο βίντεο"),
            ("Offer", "Hello\nThis email is confidential and intended only for the recipient.\nThe archive of video is ours"),
            ("Offer", "Γεια\nΑποποίηση ευθύνης\nΤα αρχεία που επισυνάπτονται"),
        ] {
            assert!(!asks_for_something(subject, body), "{subject} / {body}");
        }
    }

    /// Negative control: without `names_a_path` every first line here fails.
    #[test]
    fn a_path_on_the_network_is_a_request() {
        for path in [r"\\media1\READY\season 4", r"πάρτε το από \\10.0.0.4\Public\x", r#""C:\Users\x\READY\clip""#, r"D:\deltio"] {
            assert!(asks_for_something("από την Ελένη", path), "{path}");
        }
        for no in [r"a\b", "ώρα 12:30", "http://portal.example/x", r"n\\ x", "Σχόλιο: ευχαριστώ"] {
            assert!(!asks_for_something("Τίτλοι", no), "{no}");
        }
    }

    /// A forward comes below the sender's own signature and legal notice.
    /// Negative control: returning at the first notice fails the first case.
    #[test]
    fn a_request_forwarded_below_a_signature_or_notice_is_read() {
        let forwarded = "From: A <a@b.example>\nSent: today\nSubject: x\nβρείτε το βίντεο";
        for own in ["Το μήνυμα αυτό είναι εμπιστευτικό", "--\nΤμήμα Ειδήσεων", "--\nΤμήμα\nDisclaimer"] {
            assert!(asks_for_something("FW: Αίτημα", &format!("{own}\n{forwarded}")), "{own}");
            assert!(!asks_for_something("FW: Αίτημα", &format!("{own}\nαρχείο βίντεο")), "{own}");
        }
        // Under a reply's signature it is history.
        assert!(!asks_for_something("RE: Αίτημα", &format!("Ευχαριστώ\n--\nΤμήμα\n{forwarded}")));
    }

    #[test]
    fn only_an_outside_person_or_list_can_be_advised() {
        let r = roster();
        assert!(sender_can_be_advised("news@casino.example", &r));
        for no in [
            "e.georgiou@station.example",
            // Not on the roster, but the station's own domain: staff newsletters too.
            "newsletter@news.station.example",
            "noreply@wetransfer.com",
            "no-reply@em-s.dropbox.com",
            "",
            "not an address",
            "@casino.example",
        ] {
            assert!(!sender_can_be_advised(no, &r), "{no}");
        }
        // No own domain known: nobody is known to be outside.
        assert!(!sender_can_be_advised("news@casino.example", &[]));
    }

    #[test]
    fn each_reason_holds_in_its_order() {
        use AdviceCode::*;
        let known = omni_core::models::SenderHistory { dismissed: 2, made_jobs: false };
        // A casino newsletter with 7 links left out and «video» in its text.
        let casino = MailFacts { bulk: true, open_links: 7, asks: true, ..outside() };
        assert_eq!(code(&casino), Some((Bulk, true)));
        assert_eq!(code(&MailFacts { sender: known, ..outside() }), Some((SenderHistory, true)));
        // A link the view still offers may be the video: only a newsletter is advised with one.
        assert_eq!(code(&MailFacts { sender: known, open_links: 1, ..outside() }), None);
        assert_eq!(code(&outside()), Some((OutsideNoLink, false)));
        assert_eq!(code(&MailFacts { open_links: 1, ..outside() }), None);
        assert_eq!(code(&MailFacts { asks: true, ..outside() }), None);
        assert_eq!(code(&MailFacts { asks: true, sender: known, ..outside() }), None);
        // One dismissal, or a job of this sender at some time, is no history.
        for sender in [omni_core::models::SenderHistory { dismissed: 1, made_jobs: false }, omni_core::models::SenderHistory { dismissed: 9, made_jobs: true }] {
            assert_eq!(code(&MailFacts { sender, ..outside() }), Some((OutsideNoLink, false)), "{sender:?}");
        }
        let none = vec![job("REQUIRES_REVIEW", Some("NO_VIDEO_ON_PAGE")), job("CANCELLED", Some("IS_PHOTO"))];
        assert_eq!(code(&MailFacts { jobs: none.clone(), ..outside() }), Some((NoVideoFound, true)));
        assert_eq!(code(&MailFacts { jobs: none.clone(), open_links: 1, ..outside() }), None);
        assert_eq!(code(&MailFacts { jobs: none, asks: true, ..outside() }), None);
        for (code, name) in [(Bulk, "bulk"), (SenderHistory, "sender_history"), (NoVideoFound, "no_video_found"), (OutsideNoLink, "outside_no_link")] {
            assert_eq!(code.as_str(), name);
            assert_eq!(serde_json::to_value(code).unwrap(), name);
        }
    }

    /// Every guard alone takes the surest advice away.
    /// Negative control: dropping `f.media_attached` from `advise` fails its line.
    #[test]
    fn each_guard_alone_stops_the_advice() {
        let sure = MailFacts { bulk: true, ..outside() };
        assert!(advise(&sure).is_some());
        let guards: Vec<(&str, MailFacts)> = vec![
            ("not listed", MailFacts { listed: false, ..sure.clone() }),
            ("staff or a service", MailFacts { sender_ok: false, ..sure.clone() }),
            ("a video or audio file", MailFacts { media_attached: true, ..sure.clone() }),
            ("links not read", MailFacts { unread_offers: true, ..sure.clone() }),
            ("links past the limit", MailFacts { over_limit: true, ..sure.clone() }),
            ("a job that was removed", MailFacts { other_jobs: true, ..sure.clone() }),
        ];
        for (why, f) in guards {
            assert_eq!(advise(&f), None, "{why}");
        }
        for (status, error) in [
            ("PENDING", Some("NO_VIDEO_ON_PAGE")),
            ("RUNNING", Some("NO_VIDEO_ON_PAGE")),
            ("COMPLETED", None),
            ("AWAITING_APPROVAL", None),
            ("MANUAL_DOWNLOAD", Some("NO_VIDEO_ON_PAGE")),
            ("REQUIRES_REVIEW", Some("LOGIN_REQUIRED")),
            ("CANCELLED", None),
        ] {
            let jobs = vec![job("REQUIRES_REVIEW", Some("NO_VIDEO_ON_PAGE")), job(status, error)];
            assert_eq!(advise(&MailFacts { jobs, ..sure.clone() }), None, "{status} {error:?}");
        }
    }

    #[test]
    fn a_media_file_is_told_by_type_or_name() {
        let file = |name: &str, content_type: &str| {
            has_media_attachment(&[AttachmentMeta { id: "1".into(), name: name.into(), content_type: content_type.into(), size: 1 }])
        };
        assert!(file("Ηχητικό.MP3", "application/octet-stream"));
        assert!(file("x", "video/mp4") && file("x", "Audio/mpeg") && file("a.b.webm", ""));
        assert!(!file("mp3", "") && !file("deltio.pdf", "application/pdf") && !file("p.jpg", "image/jpeg"));
    }

    #[test]
    fn each_state_has_its_section() {
        use EntryState as S;
        let advice = |code, sure| Some(Advice { code, sure });
        let none_found = advice(AdviceCode::NoVideoFound, true);
        let maybe = advice(AdviceCode::OutsideNoLink, false);
        for (state, advice, asks, open, to_ingest, want) in [
            (S::Attention, None, false, 0, 0, Section::Needs),
            (S::Approval, None, false, 0, 0, Section::Needs),
            (S::Failed, None, false, 0, 0, Section::Needs),
            (S::Attention, none_found, false, 0, 0, Section::NoVideo),
            (S::Active, None, true, 3, 0, Section::Active),
            (S::Done, None, false, 0, 1, Section::Ready),
            (S::Done, None, false, 0, 0, Section::Finished),
            (S::Empty, None, true, 0, 0, Section::Ask),
            // A newsletter that says «video» asks nothing of MCR.
            (S::Empty, advice(AdviceCode::Bulk, true), true, 7, 0, Section::NoVideo),
            (S::Empty, maybe, false, 2, 0, Section::Ask),
            (S::Empty, None, false, 2, 0, Section::Ask),
            (S::Empty, advice(AdviceCode::Bulk, true), false, 7, 0, Section::NoVideo),
            (S::Empty, maybe, false, 0, 0, Section::NoVideo),
            // Photos only, from staff.
            (S::Empty, None, false, 0, 0, Section::NoVideo),
        ] {
            assert_eq!(section_of(state, advice, asks, open, to_ingest), want, "{state:?} {advice:?} {asks} {open} {to_ingest}");
        }
        assert_eq!(serde_json::to_value(Section::NoVideo).unwrap(), "novideo");
        assert!(Section::Needs < Section::Ask && Section::Ready < Section::Finished && Section::Finished < Section::NoVideo);
    }

    // ---- suggestions ----

    const NEWS: &str = "news@casino.example";

    struct Desk {
        dismissals: Vec<MailDismissal>,
        mails: Vec<SenderMail>,
        rules: Vec<MailIgnoreRule>,
        declines: Vec<SuggestionDecline>,
        now: DateTime<Utc>,
    }
    impl Desk {
        fn new() -> Self {
            Self { dismissals: vec![], mails: vec![], rules: vec![], declines: vec![], now: Utc::now() }
        }
        /// A stored mail `days` old, dismissed when it came.
        fn dismissed(&mut self, key: &str, sender: &str, subject: &str, days: i64) {
            self.stored(key, sender, subject, days, false);
            let phrase = ignore_rules::propose_subject_phrase(subject);
            self.dismissals.push(MailDismissal {
                key: key.into(),
                sender: Some(sender.into()),
                subject: Some(subject.into()),
                phrase: Some(phrase).filter(|p| !p.is_empty()),
                how: "manual".into(),
                actor: "mcr".into(),
                dismissed_at: Some(self.now - Duration::days(days)),
                ..Default::default()
            });
        }
        fn stored(&mut self, key: &str, sender: &str, subject: &str, days: i64, has_jobs: bool) {
            self.mails.push(SenderMail {
                key: key.into(),
                sender: sender.into(),
                from_name: Some("Casino News".into()),
                subject: Some(subject.into()),
                at: Some(self.now - Duration::days(days)),
                has_jobs,
            });
        }
        fn rule(&mut self, sender: &str, phrase: Option<&str>, enabled: bool) {
            self.rules = vec![MailIgnoreRule {
                id: 9,
                builtin: None,
                name: "x".into(),
                sender: Some(sender.into()),
                sender_is_domain: !sender.contains('@'),
                subject_phrase: phrase.map(String::from),
                body_phrase: None,
                enabled,
                created_at: None,
                created_by: "mcr".into(),
                updated_at: None,
                match_count: 0,
                last_matched_at: None,
            }];
        }
        fn suggest(&self) -> Vec<Suggestion> {
            suggest(&SuggestFacts {
                dismissals: &self.dismissals,
                mails: &self.mails,
                rules: &self.rules,
                declines: &self.declines,
                roster: &roster(),
                now: self.now,
            })
        }
    }

    /// Negative control: `SUGGESTION_DISMISSALS = 2` fails the first check.
    #[test]
    fn the_third_dismissal_of_a_sender_suggests_a_rule() {
        let mut d = Desk::new();
        d.dismissed("<1>", NEWS, "Προσφορές", 3);
        d.dismissed("<2>", NEWS, "Νέα παιχνίδια", 2);
        // Neither the same mail twice nor one of long ago is a third.
        d.dismissals.push(d.dismissals[0].clone());
        d.dismissed("<old>", NEWS, "Παλιό", SUGGESTION_DAYS + 1);
        assert_eq!(d.suggest(), vec![]);
        d.dismissed("<3>", NEWS, "Δώρο", 1);
        assert_eq!(
            d.suggest(),
            vec![Suggestion {
                sender: NEWS.into(),
                sender_name: Some("Casino News".into()),
                phrase: None,
                dismissed: 3,
                seen: 4,
                last_key: "<3>".into(),
            }]
        );
        // A rule for the sender or for its whole domain, while enabled, covers it.
        for of in [NEWS, "casino.example"] {
            d.rule(of, None, true);
            assert_eq!(d.suggest(), vec![], "{of}");
            d.rule(of, None, false);
            assert_eq!(d.suggest().len(), 1, "{of} off");
        }
        // A rule that covers one of the three leaves two.
        d.rule(NEWS, Some("Νέα παιχνίδια"), true);
        assert_eq!(d.suggest(), vec![]);
        d.rules.clear();
        // Declined, for DECLINE_DAYS.
        d.declines = vec![SuggestionDecline { sender: NEWS.into(), phrase: "".into(), declined_at: Some(d.now - Duration::days(1)) }];
        assert_eq!(d.suggest(), vec![]);
        d.declines[0].declined_at = Some(d.now - Duration::days(DECLINE_DAYS + 1));
        assert_eq!(d.suggest().len(), 1);
    }

    /// Negative control: ignoring `has_jobs` in `every_suggestion` suggests the whole sender.
    #[test]
    fn a_sender_whose_mail_made_a_job_gets_only_a_rule_for_the_kind() {
        let mut d = Desk::new();
        d.stored("<job>", NEWS, "Πλάνα από το λιμάνι", 10, true);
        for (i, subject) in ["Δώρο", "Κλήρωση", "Νέα"].iter().enumerate() {
            d.dismissed(&format!("<n{i}>"), NEWS, subject, 5);
        }
        assert_eq!(d.suggest(), vec![], "one word is no phrase, and the sender is wanted");
        for i in 0..3 {
            d.dismissed(&format!("<w{i}>"), NEWS, &format!("Εβδομαδιαίο Δελτίο Προσφορών {i}"), 3 - i);
        }
        let got = d.suggest();
        assert_eq!(got.len(), 1, "{got:?}");
        assert_eq!((got[0].phrase.as_deref(), got[0].dismissed, got[0].seen), (Some("Εβδομαδιαίο Δελτίο Προσφορών"), 3, 3));
        assert_eq!(got[0].last_key, "<w2>");
        // The phrase is declined in any case and accent; the empty phrase is another suggestion.
        let decline = |phrase: &str| vec![SuggestionDecline { sender: NEWS.into(), phrase: phrase.into(), declined_at: Some(d.now) }];
        let (other, same) = (decline(""), decline("ΕΒΔΟΜΑΔΙΑΙΟ ΔΕΛΤΙΟ ΠΡΟΣΦΟΡΩΝ"));
        d.declines = other;
        assert_eq!(d.suggest().len(), 1);
        d.declines = same;
        assert_eq!(d.suggest(), vec![]);
        d.declines.clear();
        // One of that kind made a job: it is wanted.
        d.stored("<w-job>", NEWS, "ΕΒΔΟΜΑΔΙΑΙΟ ΔΕΛΤΙΟ ΠΡΟΣΦΟΡΩΝ με βίντεο", 9, true);
        assert_eq!(d.suggest(), vec![]);
    }

    #[test]
    fn staff_and_services_get_no_suggestion_and_five_is_the_most() {
        let mut d = Desk::new();
        for sender in ["e.georgiou@station.example", "titles@station.example", "noreply@wetransfer.com", "broken"] {
            for i in 0..4 {
                d.dismissed(&format!("<{sender}{i}>"), sender, "Τίτλοι ημέρας", 1);
            }
        }
        assert_eq!(d.suggest(), vec![]);
        for s in 0..7 {
            for i in 0..3 {
                d.dismissed(&format!("<s{s}-{i}>"), &format!("news{s}@letter.example"), "Νέα", 10 - s);
            }
        }
        let got: Vec<String> = d.suggest().into_iter().map(|s| s.sender).collect();
        assert_eq!(got, ["news6", "news5", "news4", "news3", "news2"].map(|s| format!("{s}@letter.example")), "newest first");
    }
}
