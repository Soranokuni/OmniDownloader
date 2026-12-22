//! What the MCR mail view shows about one mail (plan P7.6, P7.7).
//!
//! The watcher stores a [`MailParseSummary`] with each handled mail, so the
//! desk can say who the mail was filed under and why, which sections it had
//! and what the parser warned about, without parsing the mail again (the
//! roster and the parser may have changed since).
//!
//! [`build`] turns a stored mail and its jobs into what the desk draws: the
//! text as the parser saw it (what it read, what it skipped as quoted history
//! or signature), every link in it with the jobs it became or why it became
//! none, and the jobs in the order the desk lists them. It is pure: the same
//! row and jobs always give the same view, and the tests pin it down.
//!
//! Nothing here is markup. The text goes out as plain strings and the panel
//! puts it in text nodes; a mail whose body is `<img onerror=…>` is shown as
//! exactly that.

use std::collections::{BTreeMap, HashMap, HashSet};

use serde::{Deserialize, Serialize};

use omni_core::models::{Job, ProcessedMail};
use omni_core::urlnorm;

use crate::groups::ResolvedGroup;
use crate::mail::AttachmentMeta;
use crate::parser::{self, warnings, LineRole, Outcome, ParsedEmail, ParserConfig, Resolution, Tier, Warning};
use crate::watcher::QueuedFromMail;

/// What the parser decided about one mail, as stored in
/// `processed_mail.parse_json`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MailParseSummary {
    pub journalist: String,
    pub how: Resolution,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group: Option<ResolvedGroup>,
    #[serde(default)]
    pub urgent: bool,
    pub outcome: Outcome,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<Warning>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ignored_urls: Vec<String>,
    /// Links past [`parser::MAX_AUTO_JOBS_PER_MAIL`], not queued (P17.67).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub over_limit: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sections: Vec<SectionSummary>,
    /// Where the mail comes from (P18.18), set by the watcher: a later copy of
    /// the same mail is told by it. `None` on mail recorded before.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin: Option<parser::MailOrigin>,
    /// Links and attached videos an earlier copy of the same mail already
    /// made a job for (P18.18): not queued again, and not in `jobs_json`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub same_as_earlier: Vec<SameAsEarlier>,
    /// Links the mail view offers («Λήψη και αυτού») that `ignored_urls` and
    /// `over_limit` do not list (P19.2): a quoted reply's, a forwarded header's,
    /// any other the parser did not read. Counted at ingest by the view's own
    /// walk ([`text_offers`]). `None` on a summary stored before: unknown.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unread_offers: Option<u32>,
    /// The mail's headers say no person wrote it to us (P22.1,
    /// [`crate::mail::InboundMail::is_bulk`]). False on mail recorded before.
    #[serde(default)]
    pub bulk: bool,
    /// The whole text speaks of video or archive work (P22.1,
    /// [`crate::novideo::asks_for_something`]); worked out when the mail was
    /// read, since the list reads only the start of the text. `None` on mail
    /// recorded before.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub asks: Option<bool>,
    /// What the journalist asks beyond the links, in one line (P23.2), as the
    /// model read it and the assist checked it. `None`: nothing, or not asked.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub desk_note: Option<String>,
}

/// A link (or attached video) of a mail that an earlier copy of the same mail
/// already made a job for (P18.18).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SameAsEarlier {
    /// The link, as the parser gave it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    /// This mail's attachment id, for an attached video.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attachment_id: Option<String>,
    /// The earlier mail's job.
    pub job_id: i64,
    /// The earlier mail's key.
    pub mail: String,
    /// Its sender's name, else address.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from: Option<String>,
    /// When it arrived, else when it was handled; `None` when unknown.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub at: Option<chrono::DateTime<chrono::Utc>>,
}

/// One numbered section of the mail: the number the journalist wrote, the
/// title and the keyword its files were named with.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SectionSummary {
    pub index_str: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub keyword: Option<String>,
    /// "2 ΠΡΩΤΑ ΒΙΝΤΕΟ" in this section (plan P4.33).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_videos: Option<u32>,
}

impl MailParseSummary {
    pub fn of(parsed: &ParsedEmail) -> Self {
        Self {
            journalist: parsed.journalist.surname.clone(),
            how: parsed.journalist.how,
            group: parsed.group.clone(),
            urgent: parsed.urgent,
            outcome: parsed.outcome,
            warnings: parsed.warnings.clone(),
            ignored_urls: parsed.ignored_urls.clone(),
            over_limit: parsed.over_limit.clone(),
            sections: parsed
                .sections
                .iter()
                .map(|s| SectionSummary {
                    index_str: s.index_str.clone(),
                    title: s.title.clone(),
                    keyword: s.keyword.clone(),
                    max_videos: s.jobs.iter().find_map(|j| j.max_videos),
                })
                .collect(),
            origin: None,
            same_as_earlier: Vec::new(),
            unread_offers: None,
            bulk: false,
            asks: None,
            desk_note: parsed.desk_note.clone(),
        }
    }

    /// This summary with [`Self::unread_offers`] and [`Self::asks`] worked out over the text the mail
    /// is stored with (`body`, as [`stored_text`] keeps it) and what was queued
    /// from it. Every path that stores a summary calls it last (P19.2).
    pub fn with_offers(mut self, body: &str, subject: &str, outcome: &str, queued: &[QueuedFromMail], cfg: &ParserConfig) -> Self {
        self.unread_offers = Some(text_offers(body, subject, &self, outcome, queued, cfg));
        self.asks = Some(crate::novideo::asks_for_something(subject, body));
        self
    }

    /// The summary stored with `mail`, if any (none before plan P7.6).
    pub fn stored(mail: &ProcessedMail) -> Option<Self> {
        mail.parse_json.as_deref().and_then(|j| serde_json::from_str(j).ok())
    }
}

/// The stored text is capped: a mail is read by a person on the desk, and a
/// newsletter that renders to megabytes of text is not one they will read.
pub const MAX_STORED_TEXT: usize = 256 * 1024;

/// `text` cut to at most [`MAX_STORED_TEXT`] bytes, on a character boundary.
pub fn stored_text(text: &str) -> String {
    if text.len() <= MAX_STORED_TEXT {
        return text.to_string();
    }
    let mut end = MAX_STORED_TEXT;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}\n…", &text[..end])
}

// ---------------------------------------------------------------------------
// The view
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize)]
pub struct MailView {
    /// The text in runs of lines with the same role. `None` when it was not
    /// kept: mail handled before plan P7.6, or past the retention period.
    pub text: Option<Vec<TextBlock>>,
    /// Every link in the text, in order; `Segment::Link::l` points here.
    pub links: Vec<LinkView>,
    pub attachments: Vec<AttachmentView>,
    /// The mail's jobs in the order the desk lists them: as the parser queued
    /// them, each followed by the videos found in its article.
    pub jobs: Vec<JobPlace>,
    /// What the parser noticed, for a person, in Greek.
    pub notes: Vec<Note>,
    /// The number a link queued from this mail by MCR gets.
    pub next_index: String,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct TextBlock {
    pub role: LineRole,
    pub lines: Vec<Vec<Segment>>,
}

/// A run of a line: plain text, or a link (`l` is its [`LinkView::id`]).
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(untagged)]
pub enum Segment {
    Link { l: String, t: String },
    Text { t: String },
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct LinkView {
    pub id: String,
    /// The address as the parser reads it: scheme added, redirects unwrapped.
    pub url: String,
    pub role: LineRole,
    /// The jobs filed under this link: the one it became and the videos
    /// found in its article. Empty when it became none.
    pub jobs: Vec<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub skip: Option<Skip>,
}

/// Why a link became no job, and whether MCR may queue it from the mail.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Skip {
    pub reason: String,
    pub can_queue: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct AttachmentView {
    pub id: String,
    pub name: String,
    pub size: u64,
    pub content_type: String,
    pub jobs: Vec<i64>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct JobPlace {
    pub job_id: i64,
    /// The link (`l…`) or attachment (`a…`) it came from, when it is there.
    pub link: Option<String>,
    /// The job whose article it was found in.
    pub parent: Option<i64>,
    /// The link was already queued (by another mail, or by hand): this is
    /// that job, not one of this mail's own.
    pub shared: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum NoteLevel {
    Info,
    Warn,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Note {
    pub level: NoteLevel,
    pub text: String,
}

/// How the journalist was found, as the desk says it.
pub fn how_el(how: Resolution) -> &'static str {
    match how {
        Resolution::BodyOverride => "από το κείμενο («ΣΤΟ ΟΝΟΜΑ …»)",
        Resolution::BodyOverrideSender => "από το κείμενο («ΣΤΟ ΟΝΟΜΑ ΜΟΥ»)",
        Resolution::Subject => "από το θέμα του email",
        Resolution::BodyFor => "από το κείμενο («ΓΙΑ …»)",
        Resolution::Sender => "από τη διεύθυνση του αποστολέα",
        Resolution::LockerSender => "από το όνομα του αποστολέα στην ειδοποίηση μεταφοράς",
        Resolution::Forwarded => "από το προωθημένο μήνυμα",
        Resolution::Unresolved => "δεν βρέθηκε· τα αρχεία πήραν το όνομα MCR",
        Resolution::LlmAssist => "πρόταση του LLM, επιβεβαιωμένη από τη λίστα",
    }
}

/// The view of `mail`. `jobs` holds the mail's own jobs (those with its
/// Message-ID, article siblings included) and the jobs its duplicate links
/// pointed at; a job missing from it was discarded.
pub fn build(mail: &ProcessedMail, jobs: &[Job], cfg: &ParserConfig) -> MailView {
    let subject = mail.subject.as_deref().unwrap_or("");
    let summary = MailParseSummary::stored(mail);
    // Why a link became no job: the same reasons the ingest count uses (P19.2).
    let reasons = Reasons::new(summary.as_ref(), &mail.outcome, cfg);
    let queued: Vec<QueuedFromMail> = serde_json::from_str(&mail.jobs_json).unwrap_or_default();
    let by_id: HashMap<i64, &Job> = jobs.iter().map(|j| (j.id, j)).collect();

    // Videos found in an article, by the job of the article.
    let mut children: BTreeMap<i64, Vec<&Job>> = BTreeMap::new();
    for j in jobs {
        if let Some(p) = j.parent_job_id.filter(|p| by_id.contains_key(p) && *p != j.id) {
            children.entry(p).or_default().push(j);
        }
    }
    for list in children.values_mut() {
        list.sort_by(|a, b| index_order(&a.index_str, &b.index_str).then(a.id.cmp(&b.id)));
    }
    let with_children = |id: i64| -> Vec<i64> {
        let mut out = vec![id];
        if let Some(list) = children.get(&id) {
            out.extend(list.iter().map(|c| c.id));
        }
        out
    };

    // What the watcher (and MCR, from the mail) queued for each link, by [`link_key`].
    let why = |url: &str, key: &str, role: LineRole, removed: bool| reasons.skip(url, key, role, removed);
    let mut recorded: Vec<(String, i64)> = Vec::new();
    let mut by_attachment: HashMap<String, Vec<i64>> = HashMap::new();
    for q in &queued {
        let id = q.result.job_id();
        match &q.attachment_id {
            Some(a) => by_attachment.entry(a.clone()).or_default().push(id),
            None => recorded.push((link_key(&q.url), id)),
        }
    }
    let filed_under = |key: &str| -> (Vec<i64>, bool) {
        let mut out: Vec<i64> = Vec::new();
        let mut gone = false;
        for (k, id) in &recorded {
            if k != key {
                continue;
            }
            if by_id.contains_key(id) {
                for x in with_children(*id) {
                    if !out.contains(&x) {
                        out.push(x);
                    }
                }
            } else {
                gone = true;
            }
        }
        let removed = gone && out.is_empty();
        (out, removed)
    };

    // The text.
    let mut links: Vec<LinkView> = Vec::new();
    let text = mail.body_text.as_deref().map(|body| {
        let mut blocks: Vec<TextBlock> = Vec::new();
        for line in parser::view_lines(body, subject) {
            let mut segs = Vec::new();
            let mut at = 0;
            for (range, url) in &line.links {
                if range.start > at {
                    segs.push(Segment::Text { t: line.text[at..range.start].to_string() });
                }
                let id = format!("l{}", links.len() + 1);
                let key = link_key(url);
                let (ids, removed) = filed_under(&key);
                let skip = ids.is_empty().then(|| why(url, &key, line.role, removed));
                links.push(LinkView { id: id.clone(), url: url.clone(), role: line.role, jobs: ids, skip });
                segs.push(Segment::Link { l: id, t: line.text[range.clone()].to_string() });
                at = range.end;
            }
            if at < line.text.len() || segs.is_empty() {
                segs.push(Segment::Text { t: line.text[at..].to_string() });
            }
            match blocks.last_mut() {
                Some(b) if b.role == line.role => b.lines.push(segs),
                _ => blocks.push(TextBlock { role: line.role, lines: vec![segs] }),
            }
        }
        blocks
    });

    // Links past the limit that the kept text does not show (cut at
    // MAX_STORED_TEXT, or dropped after the retention period): listed after
    // the text's links, so MCR can still queue them (P17.67).
    if let Some(s) = &summary {
        let mut shown: HashSet<String> = links.iter().map(|l| link_key(&l.url)).collect();
        // So are the links an earlier copy of the same mail queued (P18.18).
        let earlier = s.same_as_earlier.iter().filter_map(|e| e.url.as_ref());
        for url in s.over_limit.iter().chain(earlier) {
            let key = link_key(url);
            if !shown.insert(key.clone()) {
                continue;
            }
            let (ids, removed) = filed_under(&key);
            let skip = ids.is_empty().then(|| why(url, &key, LineRole::Read, removed));
            links.push(LinkView { id: format!("l{}", links.len() + 1), url: url.clone(), role: LineRole::Read, jobs: ids, skip });
        }
    }

    // Attachments.
    let metas: Vec<AttachmentMeta> =
        mail.attachments_json.as_deref().and_then(|j| serde_json::from_str(j).ok()).unwrap_or_default();
    let attachments: Vec<AttachmentView> = metas
        .iter()
        .enumerate()
        .map(|(i, a)| AttachmentView {
            id: format!("a{}", i + 1),
            name: a.name.clone(),
            size: a.size,
            content_type: a.content_type.clone(),
            jobs: by_attachment
                .get(&a.id)
                .map(|ids| ids.iter().copied().filter(|id| by_id.contains_key(id)).collect())
                .unwrap_or_default(),
        })
        .collect();

    // Where each job sits: the first link (or attachment) filed with it.
    let mut place_of: HashMap<i64, String> = HashMap::new();
    for l in &links {
        for id in &l.jobs {
            place_of.entry(*id).or_insert_with(|| l.id.clone());
        }
    }
    for a in &attachments {
        for id in &a.jobs {
            place_of.entry(*id).or_insert_with(|| a.id.clone());
        }
    }

    // The desk's order: as queued, each followed by its article's videos;
    // then anything of the mail's own queued since (by MCR, from the mail).
    let own = |j: &Job| j.email_message_id.as_deref() == Some(mail.internet_message_id.as_str());
    // A link that was already queued elsewhere (another mail, or by hand):
    // the job shown for it is that one.
    let duplicates: HashSet<i64> = queued.iter().filter(|q| !q.result.is_new()).map(|q| q.result.job_id()).collect();
    let shared = |j: &Job| duplicates.contains(&j.id) && !own(j);
    let mut order: Vec<JobPlace> = Vec::new();
    let mut seen: HashSet<i64> = HashSet::new();
    let push = |order: &mut Vec<JobPlace>, seen: &mut HashSet<i64>, j: &Job, parent: Option<i64>| {
        if !seen.insert(j.id) {
            return;
        }
        order.push(JobPlace {
            job_id: j.id,
            link: place_of.get(&j.id).cloned(),
            parent,
            shared: shared(j),
        });
        if let Some(list) = children.get(&j.id) {
            for c in list {
                if seen.insert(c.id) {
                    order.push(JobPlace { job_id: c.id, link: place_of.get(&c.id).cloned(), parent: Some(j.id), shared: false });
                }
            }
        }
    };
    for q in &queued {
        if let Some(j) = by_id.get(&q.result.job_id()) {
            push(&mut order, &mut seen, j, None);
        }
    }
    let mut rest: Vec<&Job> = jobs.iter().filter(|j| own(j) && !seen.contains(&j.id)).collect();
    rest.sort_by_key(|j| j.id);
    for j in rest {
        if seen.contains(&j.id) {
            continue;
        }
        let parent = j.parent_job_id.filter(|p| by_id.contains_key(p));
        match parent.and_then(|p| order.iter().rposition(|x| x.job_id == p || x.parent == Some(p))) {
            Some(at) if seen.insert(j.id) => {
                order.insert(at + 1, JobPlace { job_id: j.id, link: place_of.get(&j.id).cloned(), parent, shared: false });
            }
            _ => push(&mut order, &mut seen, j, parent),
        }
    }

    MailView {
        notes: notes(mail, summary.as_ref(), !queued.is_empty()),
        next_index: next_index(&queued, jobs.iter().filter(|j| own(j))),
        text,
        links,
        attachments,
        jobs: order,
    }
}

/// `1` < `1A` < `1B` < `2` < `10`: the number first, then the letters.
pub fn index_order(a: &str, b: &str) -> std::cmp::Ordering {
    let split = |s: &str| {
        let digits: String = s.chars().take_while(|c| c.is_ascii_digit()).collect();
        (digits.parse::<u32>().unwrap_or(u32::MAX), s[digits.len()..].len(), s[digits.len()..].to_string())
    };
    split(a).cmp(&split(b))
}

/// One more than the highest section number this mail has used.
fn next_index<'a>(queued: &[QueuedFromMail], own: impl Iterator<Item = &'a Job>) -> String {
    let lead = |s: &str| s.chars().take_while(|c| c.is_ascii_digit()).collect::<String>().parse::<u32>().ok();
    let max = queued
        .iter()
        .filter_map(|q| lead(&q.index_str))
        .chain(own.filter_map(|j| lead(&j.index_str)))
        .max()
        .unwrap_or(0);
    (max + 1).to_string()
}

/// Why a link in the text became no job. `notice`: the mail is a transfer
/// service's notice (P15.1). `outsider`: the mail came from outside the
/// newsroom and its links to unknown sites were held (P15.2). `over_limit`:
/// the link came after the first [`parser::MAX_AUTO_JOBS_PER_MAIL`] (P17.67).
/// `ignored`: an ignore rule matched the mail (P18.13).
fn skip_for(url: &str, role: LineRole, removed: bool, over_limit: bool, mail: MailFlags, cfg: &ParserConfig) -> Skip {
    let kind = skip_kind(url, removed, over_limit, mail, cfg);
    // What is told by the link itself comes first; then where in the text it sat
    // (only the full text knows); then the read text's own reasons.
    if kind.is_about_the_link() || role == LineRole::Read {
        return kind.skip();
    }
    let skip = |reason: &str, can_queue: bool| Skip { reason: reason.to_string(), can_queue };
    match role {
        LineRole::Signature => skip("Στην υπογραφή, που το σύστημα δεν διαβάζει.", false),
        LineRole::Quoted => skip("Σε παλιότερο μήνυμα από κάτω, που το σύστημα δεν διαβάζει.", true),
        LineRole::Forwarded => skip("Στις κεφαλίδες του προωθημένου μηνύματος.", true),
        LineRole::Read => kind.skip(),
    }
}

/// Why a link became no job, as far as it is known without the mail's text:
/// from the link, the parser's settings and what is stored about the mail
/// (P19.2). The mail view words it ([`SkipKind::skip`], with the line's role on
/// top); the Email tab's list counts the links still worth a look
/// ([`SkipKind::worth_a_look`]). Both take it from [`skip_kind`], so they
/// cannot disagree.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SkipKind {
    /// MCR removed the job it became.
    Removed,
    /// After the first [`parser::MAX_AUTO_JOBS_PER_MAIL`] links (P17.67).
    OverLimit,
    /// A link of the mail program, not of the sender.
    MailClient,
    /// Delete, unsubscribe, account.
    Action,
    /// A transfer service's own page, not a file.
    TransferPage,
    /// A photo for certain: an image extension.
    Photo,
    /// A photo by its server only (P15.5): may be a misread video.
    PhotoByServer,
    /// A document.
    Document,
    /// The mail matched an ignore rule (P18.13).
    IgnoredByRule,
    /// A transfer service's notice about our own files, or its own message.
    TransferNotice,
    /// A front page, profile, map or form.
    NotAStory,
    /// An outsider's link to an unknown site, held (P15.2).
    UnknownSiteHeld,
    /// Not chosen (e.g. «ΓΙΑ ΠΛΑΝΑ» pointed at other links).
    NotChosen,
}

impl SkipKind {
    /// Every kind, for the tests that walk them.
    pub const ALL: [SkipKind; 13] = [
        Self::Removed,
        Self::OverLimit,
        Self::MailClient,
        Self::Action,
        Self::TransferPage,
        Self::Photo,
        Self::PhotoByServer,
        Self::Document,
        Self::IgnoredByRule,
        Self::TransferNotice,
        Self::NotAStory,
        Self::UnknownSiteHeld,
        Self::NotChosen,
    ];

    /// MCR may well want it («Λήψη και αυτού»): the row says so. Only what is
    /// certainly no video page is not; when in doubt, it is. An offered link
    /// that is not still keeps its mail out of «Χωρίς βίντεο» ([`Self::counted`]).
    /// No wildcard: a new kind does not compile until it is decided here.
    pub fn worth_a_look(self) -> bool {
        match self {
            Self::MailClient | Self::Action | Self::Photo | Self::Document | Self::NotAStory => false,
            Self::Removed
            | Self::OverLimit
            | Self::TransferPage
            | Self::PhotoByServer
            | Self::IgnoredByRule
            | Self::TransferNotice
            | Self::UnknownSiteHeld
            | Self::NotChosen => true,
        }
    }

    /// How the list counts a link of this kind (P19.2): `None` when the view does not
    /// offer it (`can_queue: false`); otherwise `Some(worth_a_look)`: `open` or `other`.
    /// Read from the view's own words, so whatever the view offers is counted.
    pub fn counted(self) -> Option<bool> {
        self.skip().can_queue.then(|| self.worth_a_look())
    }

    /// Told by the link itself, wherever it sits in the text (before the line's role).
    fn is_about_the_link(self) -> bool {
        match self {
            Self::Removed
            | Self::OverLimit
            | Self::MailClient
            | Self::Action
            | Self::TransferPage
            | Self::Photo
            | Self::PhotoByServer
            | Self::Document => true,
            Self::IgnoredByRule | Self::TransferNotice | Self::NotAStory | Self::UnknownSiteHeld | Self::NotChosen => false,
        }
    }

    /// The words the mail view shows for it.
    pub fn skip(self) -> Skip {
        let skip = |reason: &str, can_queue: bool| Skip { reason: reason.to_string(), can_queue };
        match self {
            Self::Removed => skip("Αφαιρέθηκε από το MCR.", true),
            Self::OverLimit => {
                let max = parser::MAX_AUTO_JOBS_PER_MAIL;
                skip(
                    &format!(
                        "Το email είχε πάνω από {max} συνδέσμους: αυτός ήταν μετά τον {max}ό και δεν μπήκε αυτόματα στην ουρά."
                    ),
                    true,
                )
            }
            Self::MailClient => skip("Σύνδεσμος του προγράμματος email, όχι του αποστολέα.", false),
            Self::Action => skip("Σύνδεσμος ενέργειας (διαγραφή, απεγγραφή, λογαριασμός): δεν ανοίγει ποτέ.", false),
            Self::TransferPage => skip("Σελίδα της υπηρεσίας μεταφοράς, όχι αρχείο.", true),
            Self::Photo => skip("Φωτογραφία: κατεβαίνουν μόνο βίντεο.", false),
            // A photo by its server only (P15.5) may be a misread video: MCR can still queue it.
            Self::PhotoByServer => skip("Φωτογραφία: κατεβαίνουν μόνο βίντεο.", true),
            Self::Document => skip("Έγγραφο, όχι σελίδα με βίντεο.", false),
            Self::IgnoredByRule => skip("Το email αγνοήθηκε από κανόνα: δεν μπήκε αυτόματα στην ουρά.", true),
            Self::TransferNotice => {
                skip("Ειδοποίηση της υπηρεσίας μεταφοράς για αρχεία που στείλαμε εμείς ή μήνυμα της υπηρεσίας.", true)
            }
            Self::NotAStory => skip("Δεν μοιάζει με σελίδα είδησης: αρχική σελίδα, προφίλ, χάρτης ή φόρμα.", true),
            Self::UnknownSiteHeld => {
                skip("Σύνδεσμος σε άγνωστο site από αποστολέα εκτός σύνταξης: δεν ανοίγει αυτόματα.", true)
            }
            Self::NotChosen => skip("Δεν επιλέχθηκε, π.χ. επειδή το «ΓΙΑ ΠΛΑΝΑ» έδειξε άλλους συνδέσμους.", true),
        }
    }
}

/// The kind of a skipped link `url`, as if it sat in the text the parser read.
/// `removed`: MCR removed the job it became; `over_limit`: it came after the
/// first [`parser::MAX_AUTO_JOBS_PER_MAIL`].
pub fn skip_kind(url: &str, removed: bool, over_limit: bool, mail: MailFlags, cfg: &ParserConfig) -> SkipKind {
    let MailFlags { notice, outsider, ignored } = mail;
    if removed {
        return SkipKind::Removed;
    }
    if over_limit {
        return SkipKind::OverLimit;
    }
    if crate::decontaminate::is_mail_client_link(url) {
        return SkipKind::MailClient;
    }
    if parser::is_action_link(url) {
        return SkipKind::Action;
    }
    if parser::is_transfer_service_page(url) {
        return SkipKind::TransferPage;
    }
    let tier = parser::classify(url, cfg);
    if tier == Tier::Image {
        return if parser::has_image_extension(url) { SkipKind::Photo } else { SkipKind::PhotoByServer };
    }
    if parser::is_document_link(url) {
        return SkipKind::Document;
    }
    if ignored {
        SkipKind::IgnoredByRule
    } else if notice {
        SkipKind::TransferNotice
    } else if tier == Tier::Other && !parser::could_be_a_story(url) {
        SkipKind::NotAStory
    } else if outsider && tier == Tier::Other {
        SkipKind::UnknownSiteHeld
    } else {
        SkipKind::NotChosen
    }
}

/// A link as the view files it: without a "-ΒΙΝΤΕΟ" glued on (P3.12; mail
/// handled before the parser cut those off recorded "…-ΒΙΝΤΕΟ"), normalised.
fn link_key(u: &str) -> String {
    urlnorm::normalize(parser::without_annotation(u))
}

/// Why a link of one mail became no job, from what is stored about the mail:
/// the view's reasons ([`build`]) and the ingest count's ([`text_offers`]), one code.
struct Reasons<'a> {
    flags: MailFlags,
    /// Links past the per-mail limit (P17.67).
    over: HashSet<String>,
    /// Links an earlier copy of the same mail already queued (P18.18).
    same: HashMap<String, i64>,
    cfg: &'a ParserConfig,
}

impl<'a> Reasons<'a> {
    fn new(summary: Option<&MailParseSummary>, outcome: &str, cfg: &'a ParserConfig) -> Self {
        Self {
            flags: MailFlags::of(summary, outcome),
            over: summary.iter().flat_map(|s| s.over_limit.iter()).map(|u| link_key(u)).collect(),
            same: summary
                .iter()
                .flat_map(|s| s.same_as_earlier.iter())
                .filter_map(|e| e.url.as_deref().map(|u| (link_key(u), e.job_id)))
                .collect(),
            cfg,
        }
    }

    /// `removed`: the job it became is gone (MCR removed it).
    fn skip(&self, url: &str, key: &str, role: LineRole, removed: bool) -> Skip {
        match self.same.get(key) {
            Some(id) if !removed => Skip {
                reason: format!("Ίδιο με προηγούμενο email: υπάρχει ήδη η εργασία #{id}. Δεν μπήκε ξανά στην ουρά."),
                can_queue: true,
            },
            _ => skip_for(url, role, removed, self.over.contains(key), self.flags, self.cfg),
        }
    }
}

/// How many links the view of a just-handled mail offers («Λήψη και αυτού»:
/// no job, `can_queue`) that `summary` does not list in `ignored_urls` or
/// `over_limit` ([`MailParseSummary::unread_offers`]). The view's own walk:
/// the stored text's lines ([`parser::view_lines`]), then the listed links the
/// text does not show, each with the view's [`Reasons`]. Once each.
pub fn text_offers(body: &str, subject: &str, summary: &MailParseSummary, outcome: &str, queued: &[QueuedFromMail], cfg: &ParserConfig) -> u32 {
    let reasons = Reasons::new(Some(summary), outcome, cfg);
    let listed: HashSet<String> = summary.ignored_urls.iter().chain(summary.over_limit.iter()).map(|u| link_key(u)).collect();
    // A link with a job (all of them still there, at ingest) is offered nowhere.
    let mut seen: HashSet<String> = queued.iter().filter(|q| q.attachment_id.is_none()).map(|q| link_key(&q.url)).collect();
    let in_text = parser::view_lines(body, subject).into_iter().flat_map(|line| {
        let role = line.role;
        line.links.into_iter().map(move |(_, url)| (url, role))
    });
    let after = summary.over_limit.iter().chain(summary.same_as_earlier.iter().filter_map(|e| e.url.as_ref()));
    let mut n = 0;
    for (url, role) in in_text.chain(after.map(|u| (u.clone(), LineRole::Read))) {
        let key = link_key(&url);
        if !seen.insert(key.clone()) || listed.contains(&key) {
            continue;
        }
        if reasons.skip(&url, &key, role, false).can_queue {
            n += 1;
        }
    }
    n
}

/// The links of a mail that became no job and that its view offers (P19.2),
/// counted from what the list has: `open`, those MCR may well want; `other`,
/// those offered but unlikely (a front page, a profile). What the view does
/// not offer counts in neither.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct LinkCounts {
    pub open: usize,
    pub other: usize,
}

/// [`LinkCounts`] of a mail: its stored `ignored_urls` and `over_limit` links,
/// once each, without those that have a job (here, or with an earlier copy of
/// the mail, P18.18), by [`skip_kind`]; plus [`MailParseSummary::unread_offers`]
/// in `open`; when it was not counted, 1 in `other` (unknown is never "nothing
/// to see", but the row claims nothing).
pub fn link_counts(summary: &MailParseSummary, outcome: &str, queued: &[QueuedFromMail], cfg: &ParserConfig) -> LinkCounts {
    let flags = MailFlags::of(Some(summary), outcome);
    let over: HashSet<String> = summary.over_limit.iter().map(|u| link_key(u)).collect();
    let mut had: HashSet<String> = queued.iter().filter(|q| q.attachment_id.is_none()).map(|q| link_key(&q.url)).collect();
    had.extend(summary.same_as_earlier.iter().filter_map(|e| e.url.as_deref()).map(link_key));
    // Not counted (a summary stored before): unknown, so the mail never folds, but
    // nothing is claimed about it: the 1 goes to the quiet count, not to `open`.
    let mut counts = match summary.unread_offers {
        Some(n) => LinkCounts { open: n as usize, other: 0 },
        None => LinkCounts { open: 0, other: 1 },
    };
    for u in summary.ignored_urls.iter().chain(summary.over_limit.iter()) {
        let k = link_key(u);
        if !had.insert(k.clone()) {
            continue;
        }
        match skip_kind(u, false, over.contains(&k), flags, cfg).counted() {
            Some(true) => counts.open += 1,
            Some(false) => counts.other += 1,
            None => {}
        }
    }
    counts
}

/// What [`skip_kind`] needs to know about the whole mail, from what is stored.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct MailFlags {
    /// A transfer service's notice (P15.1).
    pub notice: bool,
    /// From outside the newsroom, its links to unknown sites held (P15.2).
    pub outsider: bool,
    /// An ignore rule matched it (P18.13).
    pub ignored: bool,
}

impl MailFlags {
    /// The flags of a mail with the stored `summary` and `outcome`: the mail
    /// view and the Email tab's list read them the same way.
    pub fn of(summary: Option<&MailParseSummary>, outcome: &str) -> Self {
        let warned = |code: &str| summary.is_some_and(|s| s.warnings.iter().any(|w| w.code == code));
        Self {
            notice: warned(warnings::LOCKER_NOTICE),
            outsider: warned(warnings::OUTSIDER_UNKNOWN_SITES),
            ignored: outcome == crate::watcher::IGNORED_OUTCOME,
        }
    }
}

/// What the parser noticed, for a person. `has_jobs`: the mail's record
/// lists at least one job (a mail given up on lists those its readings made, P17.7).
fn notes(mail: &ProcessedMail, summary: Option<&MailParseSummary>, has_jobs: bool) -> Vec<Note> {
    let info = |text: String| Note { level: NoteLevel::Info, text };
    let warn = |text: String| Note { level: NoteLevel::Warn, text };
    let mut out = Vec::new();
    if mail.outcome == "FAILED" {
        out.push(warn(if has_jobs {
            "Το σύστημα δεν μπόρεσε να διαβάσει ολόκληρο αυτό το email μετά από επανειλημμένες προσπάθειες. \
             Τα βίντεο που πρόλαβαν να μπουν στην ουρά φαίνονται εδώ· ελέγξτε αν λείπει κάποιο."
                .into()
        } else {
            "Το σύστημα δεν μπόρεσε να διαβάσει αυτό το email μετά από επανειλημμένες προσπάθειες. \
             Δεν μπήκε κανένα βίντεο στην ουρά."
                .into()
        }));
        return out;
    }
    if mail.outcome == crate::watcher::IGNORED_OUTCOME {
        let name = mail.ignored_rule_name.as_deref().unwrap_or("—");
        out.push(info(format!(
            "Αγνοήθηκε από τον κανόνα «{name}». Δεν μπήκε τίποτα στην ουρά. Με «Επεξεργασία κανονικά» διαβάζεται όπως κάθε email."
        )));
    }
    let Some(s) = summary else {
        if mail.body_text.is_none() {
            out.push(info("Το κείμενο αυτού του email δεν κρατήθηκε (παλιότερο email).".into()));
        }
        return out;
    };
    if s.urgent {
        out.push(info("Επείγον: τα βίντεο αυτού του email μπήκαν μπροστά στην ουρά.".into()));
    }
    // A copy of a mail already taken in (P18.18).
    if let Some(first) = s.same_as_earlier.first() {
        let from = first.from.as_deref().filter(|f| !f.trim().is_empty()).unwrap_or(first.mail.as_str());
        // No time known: none shown, never "now".
        let when = first
            .at
            .map(|at| format!(" ({})", at.with_timezone(&chrono::Local).format("%d/%m %H:%M")))
            .unwrap_or_default();
        let links = s.same_as_earlier.iter().filter(|e| e.url.is_some()).count();
        if !has_jobs {
            out.push(info(format!("Ίδιο με το email από {from}{when}: δεν μπήκε κανένα νέο βίντεο στην ουρά.")));
        } else if links > 0 {
            out.push(info(format!(
                "{links} από τους συνδέσμους είναι ίδιοι με το email από {from}{when} και δεν μπήκαν ξανά στην ουρά."
            )));
        }
        let metas: Vec<AttachmentMeta> =
            mail.attachments_json.as_deref().and_then(|j| serde_json::from_str(j).ok()).unwrap_or_default();
        for e in &s.same_as_earlier {
            let Some(id) = e.attachment_id.as_deref() else {
                continue;
            };
            let name = metas.iter().find(|a| a.id == id).map(|a| a.name.as_str()).unwrap_or(id);
            let from = e.from.as_deref().filter(|f| !f.trim().is_empty()).unwrap_or(e.mail.as_str());
            out.push(info(format!("Το συνημμένο «{name}» είναι ίδιο με του email από {from}: εργασία #{}.", e.job_id)));
        }
    }
    for sec in &s.sections {
        if let Some(n) = sec.max_videos {
            out.push(info(if n == 1 {
                format!("Θέμα {}: «ΜΟΝΟ ΤΟ ΠΡΩΤΟ ΒΙΝΤΕΟ». Από το άρθρο κατεβαίνει μόνο το πρώτο· τα υπόλοιπα προτείνονται.", sec.index_str)
            } else {
                format!("Θέμα {}: «{n} ΠΡΩΤΑ ΒΙΝΤΕΟ». Από το άρθρο κατεβαίνουν μόνο τα {n} πρώτα· τα υπόλοιπα προτείνονται.", sec.index_str)
            }));
        }
    }
    for w in &s.warnings {
        let detail = w.detail.clone().unwrap_or_default();
        let note = match w.code.as_str() {
            warnings::JOURNALIST_UNRESOLVED => {
                warn("Δεν βρέθηκε δημοσιογράφος: τα αρχεία πήραν το όνομα MCR.".into())
            }
            // P18.2: the subject's name and who it matches, when the parser
            // says («ΑΝΤΩΝΗ: Αντώνης Μαρκάκης, Αντώνης Τζανάκης»).
            warnings::JOURNALIST_AMBIGUOUS => match detail.split_once(": ") {
                Some((name, people)) => warn(format!(
                    "«{name}» ταιριάζει σε περισσότερους από έναν δημοσιογράφους: {people}. Ελέγξτε ποιος είναι."
                )),
                None => warn("Το όνομα ταιριάζει σε περισσότερους από έναν δημοσιογράφους· ελέγξτε ποιος είναι.".into()),
            },
            warnings::JOURNALIST_OVERRIDE_UNKNOWN => warn(format!(
                "Το «ΣΤΟ ΟΝΟΜΑ» αναφέρει «{detail}», που δεν είναι στη λίστα δημοσιογράφων."
            )),
            warnings::JOURNALIST_SUGGESTED => warn(format!(
                "Το email απευθύνεται σε «{detail}», που δεν είναι στη λίστα δημοσιογράφων. Αν είναι συνάδελφος, προσθέστε τον."
            )),
            warnings::PREAMBLE_URLS => info("Υπήρχαν σύνδεσμοι πριν από το πρώτο θέμα· μπήκαν στο θέμα 1.".into()),
            warnings::LOCKER_NOTICE if w.detail.as_deref() == Some(warnings::LOCKER_NOTICE_FILE_LINK) => warn(
                "Μήνυμα υπηρεσίας μεταφοράς που δεν αναγνωρίστηκε, με σύνδεσμο αρχείου: ελέγξτε το και βάλτε το στην ουρά αν χρειάζεται."
                    .into(),
            ),
            warnings::OUTSIDER_UNKNOWN_SITES => info(
                "Το email ήρθε από αποστολέα εκτός σύνταξης: οι σύνδεσμοι σε άγνωστα sites δεν άνοιξαν αυτόματα. \
                 Βάλτε στην ουρά όποιον χρειάζεται."
                    .into(),
            ),
            warnings::LOCKER_NOTICE => info(
                "Ειδοποίηση υπηρεσίας μεταφοράς για αρχεία που στείλαμε εμείς ή μήνυμα της υπηρεσίας: δεν κατεβαίνει τίποτα.".into(),
            ),
            warnings::SECTION_WITHOUT_LINKS => warn(format!("Το θέμα {detail} δεν είχε σύνδεσμο ή βίντεο.")),
            warnings::DUPLICATE_SECTION_NUMBER => warn("Ο ίδιος αριθμός θέματος γράφτηκε δύο φορές.".into()),
            warnings::MARKER_WITHOUT_URL => warn(format!("Στο θέμα {detail} υπήρχε «ΓΙΑ ΠΛΑΝΑ:» χωρίς σύνδεσμο.")),
            warnings::ATTACHMENT_TOO_LARGE => warn(format!(
                "Το συνημμένο «{detail}» είναι πολύ μεγάλο για αυτόματη λήψη: κατεβάστε το από το email."
            )),
            warnings::GROUP_AMBIGUOUS => info("Η ομάδα δεν ήταν σαφής από το email.".into()),
            warnings::LLM_ASSIST_APPLIED => info("Το LLM βοήθησε στο όνομα ή στη λέξη-κλειδί.".into()),
            warnings::KEYWORD_FROM_TITLES => info(format!("Λέξεις-κλειδιά από τους τίτλους των ίδιων των βίντεο: {detail}.")),
            warnings::KEYWORD_UNCERTAIN => warn(format!(
                "Λέξη-κλειδί αβέβαιη (δεν ξεχωρίζει τα βίντεο ή είναι γενική λέξη): {detail}. Ελέγξτε το όνομα του αρχείου."
            )),
            warnings::BODY_TRUNCATED => warn(
                "Το κείμενο του email ξεπερνούσε το 1 MB: διαβάστηκε μόνο η αρχή του. Ελέγξτε το email για συνδέσμους πιο κάτω."
                    .into(),
            ),
            warnings::TOO_MANY_LINKS => {
                let max = parser::MAX_AUTO_JOBS_PER_MAIL;
                warn(format!(
                    "{detail} σύνδεσμοι μετά τον {max}ό δεν μπήκαν αυτόματα στην ουρά (όριο {max} ανά email). \
                     Βάλτε στην ουρά όσους χρειάζονται."
                ))
            }
            _ => continue,
        };
        out.push(note);
    }
    match s.outcome {
        Outcome::PhotosOnly => out.push(info("Μόνο φωτογραφίες: δεν υπάρχει βίντεο για λήψη.".into())),
        // A notice, or the held links, say why already (P15.1, P15.2).
        Outcome::NoLinks
            if s.warnings.iter().any(|w| w.code == warnings::LOCKER_NOTICE || w.code == warnings::OUTSIDER_UNKNOWN_SITES) => {}
        Outcome::NoLinks => out.push(info("Δεν βρέθηκε σύνδεσμος ή συνημμένο βίντεο σε αυτό το email.".into())),
        Outcome::Jobs => {}
    }
    out
}

/// Journalist, keyword and number for a link MCR queues from the mail's
/// text: the mail's journalist; the keyword of the nearest link before it
/// that became a job (the same story, most likely), else after it, else the
/// mail's first section, else the link's own words, else `ASSET`.
pub fn naming_for_link(mail: &ProcessedMail, view: &MailView, jobs: &[Job], link_id: &str) -> Option<(String, String, String)> {
    let at = view.links.iter().position(|l| l.id == link_id)?;
    let summary = MailParseSummary::stored(mail);
    let by_id: HashMap<i64, &Job> = jobs.iter().map(|j| (j.id, j)).collect();
    let keyword_of = |l: &LinkView| l.jobs.first().and_then(|id| by_id.get(id)).map(|j| j.keyword.clone());
    let keyword = view.links[..at]
        .iter()
        .rev()
        .find_map(keyword_of)
        .or_else(|| view.links[at + 1..].iter().find_map(keyword_of))
        .or_else(|| summary.as_ref().and_then(|s| s.sections.first()).and_then(|s| s.keyword.clone()))
        .or_else(|| parser::keyword_from_url(&view.links[at].url))
        .unwrap_or_else(|| "ASSET".into());
    let journalist = summary
        .as_ref()
        .map(|s| s.journalist.clone())
        .or_else(|| jobs.iter().find(|j| !j.journalist.is_empty()).map(|j| j.journalist.clone()))
        .unwrap_or_else(|| "MCR".into());
    Some((journalist, keyword, view.next_index.clone()))
}

/// The first words of what the parser read, links shortened, for the list.
pub fn preview(body: &str, subject: &str, max_chars: usize) -> String {
    let mut out = String::new();
    for line in parser::view_lines(body, subject) {
        if line.role != LineRole::Read {
            continue;
        }
        let mut text = line.text.clone();
        for (r, _) in line.links.iter().rev() {
            let raw = &line.text[r.clone()];
            let lower = raw.to_ascii_lowercase();
            let cut = ["https://www.", "http://www.", "https://", "http://", "www."]
                .iter()
                .find(|p| lower.starts_with(*p))
                .map(|p| p.len())
                .unwrap_or(0);
            text.replace_range(r.clone(), &raw[cut..]);
        }
        let words = text.split_whitespace().collect::<Vec<_>>().join(" ");
        if words.is_empty() {
            continue;
        }
        if !out.is_empty() {
            out.push(' ');
        }
        out.push_str(&words);
        if out.chars().count() > max_chars {
            break;
        }
    }
    if out.chars().count() > max_chars {
        let cut: String = out.chars().take(max_chars).collect();
        return format!("{}…", cut.trim_end());
    }
    out
}
