//! The MCR mail view's list (plan P7.7): one entry per handled mail and per
//! link added by hand, newest first, each with the state an operator
//! filters by. Pure; the repository supplies the rows.

use std::collections::{HashMap, HashSet};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use omni_core::models::{DismissHow, InboxJobRow, InboxMailRow, JobStatus, Journalist, MailDismissal, SenderHistory};
use omni_core::translit::translit;

use crate::mail::AttachmentMeta;
use crate::mail_view::{how_el, index_order, preview, MailParseSummary};
use crate::novideo::{self, Advice, JobFact, MailFacts, Section};
use crate::parser::ParserConfig;
use crate::watcher::QueuedFromMail;

/// How long the list's one-line preview may be.
pub const PREVIEW_CHARS: usize = 180;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum EntryKind {
    Mail,
    /// A link added in the MCR form or a journalist's own page.
    Manual,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum EntryState {
    /// The mail could not be read; nothing was queued.
    Failed,
    /// A video needs a person: review, a manual download, a failure.
    Attention,
    /// A video is made and held for MCR's approval (P10.7); nothing else needs a person.
    Approval,
    /// Waiting or being worked on.
    Active,
    /// Everything delivered (or discarded).
    Done,
    /// Nothing to download: photos only, no links.
    Empty,
    /// An ignore rule matched it (P18.13) and nothing was queued: only the
    /// «Αγνοημένα» filter lists it.
    Ignored,
    /// MCR's «Απόρριψη» (P18.14): only the «Αρχειοθετημένα» filter lists it,
    /// whatever its videos are doing. Also an entry whose last visible video
    /// MCR archived (P18.17).
    Archived,
}

/// The filter chips of the list.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum InboxFilter {
    #[default]
    All,
    Active,
    Attention,
    Done,
    Empty,
    Ignored,
    Archived,
}

impl InboxFilter {
    pub fn admits(self, state: EntryState) -> bool {
        match self {
            // An ignored mail is kept apart (P18.13): only «Αγνοημένα» lists it;
            // an archived one (P18.14) only «Αρχειοθετημένα».
            Self::All => !matches!(state, EntryState::Ignored | EntryState::Archived),
            Self::Ignored => state == EntryState::Ignored,
            Self::Archived => state == EntryState::Archived,
            Self::Active => state == EntryState::Active,
            Self::Attention => matches!(state, EntryState::Attention | EntryState::Approval | EntryState::Failed),
            Self::Done => state == EntryState::Done,
            Self::Empty => state == EntryState::Empty,
        }
    }
}

/// A job, as the list's progress bar needs it.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct EntryJob {
    pub id: i64,
    pub index_str: String,
    pub status: String,
    pub stage: String,
    pub progress: f64,
    pub parent_job_id: Option<i64>,
    /// Only for the colour of a photo (CANCELLED with IS_PHOTO, P15.5).
    pub error_code: Option<String>,
    /// MCR's «Ολοκληρώθηκε» (P18.17): CANCELLED, and done.
    pub done_at: Option<DateTime<Utc>>,
    /// MCR's «Έγινε ingest» (P18.28): COMPLETED, and taken into Dalet.
    pub ingested_at: Option<DateTime<Utc>>,
    /// «Ingest στο Dalet» (P27.1): the state of the copy and its code.
    pub ingest_copy_state: Option<String>,
    pub ingest_copy_code: Option<String>,
}

/// The dismissal of an archived mail, as its row says it (P22.1).
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Dismissed {
    pub at: Option<DateTime<Utc>>,
    pub by: String,
    /// By a recommended button, not by the operator's own judgement.
    pub advised: bool,
    /// The advice the desk had for it then.
    pub code: Option<String>,
}

/// What the advice needs beside the mails and their jobs (P22.1). With the
/// default no mail is advised (no roster: nobody is known to be outside).
#[derive(Debug, Clone, Default)]
pub struct AdviceContext {
    pub roster: Vec<Journalist>,
    /// The senders MCR dismissed before, by lowercase address.
    pub senders: HashMap<String, SenderHistory>,
    /// The dismissals that still stand, by the mail's Message-ID.
    pub dismissals: HashMap<String, MailDismissal>,
}

#[derive(Debug, Clone, Serialize)]
pub struct Entry {
    pub kind: EntryKind,
    /// The Message-ID of a mail; the job id of a manual entry.
    pub key: String,
    /// When the mail arrived, or the link was added.
    pub at: Option<DateTime<Utc>>,
    pub subject: String,
    pub from_name: Option<String>,
    pub from_address: Option<String>,
    pub journalist: Option<String>,
    /// How the journalist was found, in Greek.
    pub how: Option<String>,
    pub group_code: Option<String>,
    pub urgent: bool,
    /// `JOBS`, `PHOTOS_ONLY`, `NO_LINKS`, `FAILED` or `IGNORED`; `None` for manual.
    pub outcome: Option<String>,
    pub state: EntryState,
    pub preview: String,
    pub attachments: usize,
    /// Who added a manual entry (a user id; `None` for an MCR desk without
    /// a sign-in).
    pub added_by: Option<i64>,
    pub jobs: Vec<EntryJob>,
    /// What its first named video is called («OFI PAOK»): the row of a mail
    /// with no subject says this (P22.2).
    pub video_name: Option<String>,
    /// Videos MCR removed (P18.12): left out of `jobs` and of `state`; the
    /// mail view shows them behind «Εμφάνιση αφαιρεμένων».
    pub removed: usize,
    /// Videos MCR archived one by one (P18.17): left out of `jobs` like the
    /// removed ones; the mail view shows them behind «Εμφάνιση αρχειοθετημένων».
    pub archived_jobs: usize,
    /// The mail itself is archived (`processed_mail.archived_at`); false for a
    /// manual entry. An entry can be Archived without it (P18.17: every
    /// visible video archived), and then has no mail-level «Επαναφορά».
    pub mail_archived: bool,
    /// The name of the ignore rule that matched the mail (P18.13), as stored then.
    pub ignored_rule: Option<String>,
    /// Shown videos the system delivered that MCR has not marked «Έγινε ingest» yet (P18.28).
    pub to_ingest: usize,
    /// Shown videos marked «Έγινε ingest».
    pub ingested: usize,
    /// Links of the mail that became no job, that its view offers and MCR may
    /// well want (P19.2, [`crate::mail_view::link_counts`]): the row says so.
    /// 0 for a manual entry.
    pub open_links: usize,
    /// Links its view offers that are unlikely to be a video (a front page, a
    /// profile), and 1 when it is not known (no stored count, or no summary and
    /// no job): the row says nothing of them. A mail with no video, no
    /// journalist and neither kind of link needs no action.
    pub other_links: usize,
    /// Where today's list shows it (P22.1), grouped by need.
    pub section: Section,
    /// The desk recommends to dismiss it (P22.1); `None` for a manual entry.
    pub advice: Option<Advice>,
    /// MCR's dismissal that archived it (P22.1); `None` when it is not
    /// archived, or was by «Καθαρισμός λίστας» or the nightly archive.
    pub dismissed: Option<Dismissed>,
    /// It is the desk's today's ([`Self::is_todays`]); set by [`page_with_focus`].
    pub today: bool,
    /// Lowercase text the search looks in, in both scripts.
    #[serde(skip)]
    haystack: String,
    /// A listed video waits for a person (review, manual, failed or approval; P19.7a).
    #[serde(skip)]
    waits: bool,
    /// The latest `retry_from`, else `created_at`, of those waiting videos;
    /// `None` when none is readable. Decides the Attention chip's today split.
    #[serde(skip)]
    waiting_from: Option<DateTime<Utc>>,
    /// The latest `retry_from` of its listed videos, whatever they do now: a mail MCR works on
    /// again today stays in today's list while it runs and when it is ready (P22.2).
    #[serde(skip)]
    retried_at: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct InboxCounts {
    pub all: usize,
    pub active: usize,
    pub attention: usize,
    pub done: usize,
    pub empty: usize,
    /// Mails an ignore rule matched (P18.13); not part of `all`.
    pub ignored: usize,
    /// Mails MCR archived (P18.14); not part of `all` nor of any other count.
    pub archived: usize,
    /// The part of `attention` that waits since the desk's today began (P19.7a).
    pub attention_today: usize,
    /// The rest of `attention`: `attention == attention_today + attention_older`.
    pub attention_older: usize,
}

/// How many of today's entries under filter=all each section holds (P22.1).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct SectionCounts {
    pub needs: usize,
    pub ask: usize,
    pub active: usize,
    pub ready: usize,
    pub finished: usize,
    pub novideo: usize,
}

#[derive(Debug, Clone, Serialize)]
pub struct InboxPage {
    pub entries: Vec<Entry>,
    pub total: usize,
    pub page: usize,
    pub per_page: usize,
    /// How many pages there are: with today's all on page 1 (P22.1), not `total / per_page`.
    pub pages: usize,
    /// Per filter chip, for what the search matches.
    pub counts: InboxCounts,
    /// Today's entries per section, for what the search matches (P22.1).
    pub sections: SectionCounts,
}

/// The jobs the mails' duplicate links point at: they may be older than the
/// list's window, so the repository is asked for them by id.
pub fn referenced_job_ids(mails: &[InboxMailRow]) -> Vec<i64> {
    let mut ids: Vec<i64> = mails
        .iter()
        .flat_map(|m| serde_json::from_str::<Vec<QueuedFromMail>>(&m.jobs_json).unwrap_or_default())
        .map(|q| q.result.job_id())
        .collect();
    ids.sort_unstable();
    ids.dedup();
    ids
}

/// The list, newest first: every mail in `mails`, and every job in `jobs`
/// added by hand since `since` (older ones are there only because a mail's
/// duplicate link points at them).
/// `cfg`: the parser's settings now, for [`Entry::open_links`].
pub fn entries(mails: Vec<InboxMailRow>, jobs: Vec<InboxJobRow>, since: DateTime<Utc>, cfg: &ParserConfig) -> Vec<Entry> {
    entries_advised(mails, jobs, since, cfg, &AdviceContext::default())
}

/// [`entries`] with what the desk's advice needs (P22.1). The advice, the
/// section and the request test are worked out here, once per build.
pub fn entries_advised(
    mails: Vec<InboxMailRow>,
    jobs: Vec<InboxJobRow>,
    since: DateTime<Utc>,
    cfg: &ParserConfig,
    ctx: &AdviceContext,
) -> Vec<Entry> {
    // Whether each sender may be advised at all: the roster is read once per address.
    let mut sender_ok: HashMap<String, bool> = HashMap::new();
    let by_id: HashMap<i64, &InboxJobRow> = jobs.iter().map(|j| (j.id, j)).collect();
    let mut by_mail: HashMap<&str, Vec<&InboxJobRow>> = HashMap::new();
    let mut children: HashMap<i64, Vec<&InboxJobRow>> = HashMap::new();
    for j in &jobs {
        if let Some(k) = j.email_message_id.as_deref() {
            by_mail.entry(k).or_default().push(j);
        }
        if let Some(p) = j.parent_job_id.filter(|p| *p != j.id) {
            children.entry(p).or_default().push(j);
        }
    }
    for list in children.values_mut().chain(by_mail.values_mut()) {
        list.sort_by(|a, b| index_order(&a.index_str, &b.index_str).then(a.id.cmp(&b.id)));
    }

    let mut out = Vec::with_capacity(mails.len());
    for m in &mails {
        let queued: Vec<QueuedFromMail> = serde_json::from_str(&m.jobs_json).unwrap_or_default();
        let mut seen = HashSet::new();
        let mut js: Vec<&InboxJobRow> = Vec::new();
        for q in &queued {
            gather(q.result.job_id(), &by_id, &children, &mut seen, &mut js);
        }
        for j in by_mail.get(m.internet_message_id.as_str()).into_iter().flatten() {
            gather(j.id, &by_id, &children, &mut seen, &mut js);
        }
        let (removed, archived_jobs) = take_removed(&mut js);
        let summary: Option<MailParseSummary> = m.parse_json.as_deref().and_then(|p| serde_json::from_str(p).ok());
        let subject = m.subject.clone().unwrap_or_default();
        let preview = m.body_head.as_deref().map(|b| preview(b, &subject, PREVIEW_CHARS)).unwrap_or_default();
        let attachments = m
            .attachments_json
            .as_deref()
            .and_then(|a| serde_json::from_str::<Vec<AttachmentMeta>>(a).ok())
            .map(|v| v.len())
            .unwrap_or(0);
        // Ignored (P18.13) while it has no job; once MCR queued one from it by hand, its jobs decide.
        let ignored = m.outcome == crate::watcher::IGNORED_OUTCOME && js.is_empty() && removed == 0 && archived_jobs == 0;
        let state = match if m.archived_at.is_some() {
            // Archived (P18.14) before anything else: its videos no longer decide where it is listed.
            EntryState::Archived
        } else if m.outcome == "FAILED" {
            EntryState::Failed
        } else if ignored {
            EntryState::Ignored
        } else if js.is_empty() && removed == 0 && archived_jobs == 0 && summary.as_ref().is_some_and(|s| !s.same_as_earlier.is_empty()) {
            // Every video of it came in with an earlier copy of the same mail (P18.18):
            // that mail's jobs are where they are followed; this one is done.
            EntryState::Done
        } else {
            state_after_removal(&js, removed, archived_jobs)
        } {
            // Links past the limit still wait for MCR (P17.67): not done yet. A mail MCR
            // archived itself stays archived; one archived by its videos (P18.17) does not.
            EntryState::Done if links_wait_past_limit(summary.as_ref(), &queued) => EntryState::Attention,
            EntryState::Archived if m.archived_at.is_none() && links_wait_past_limit(summary.as_ref(), &queued) => {
                EntryState::Attention
            }
            s => s,
        };
        let links = match &summary {
            Some(s) => crate::mail_view::link_counts(s, &m.outcome, &queued, cfg),
            // Unknown: never folded, and nothing claimed (the quiet count).
            None if js.is_empty() => crate::mail_view::LinkCounts { open: 0, other: 1 },
            None => crate::mail_view::LinkCounts::default(),
        };
        let journalist = summary
            .as_ref()
            .map(|s| s.journalist.clone())
            .or_else(|| js.first().map(|j| j.journalist.clone()));
        let haystack = haystack(
            [Some(subject.as_str()), m.from_name.as_deref(), m.from_address.as_deref(), journalist.as_deref(), Some(preview.as_str())]
                .into_iter()
                .flatten()
                .chain(js.iter().flat_map(|j| [j.slug.as_str(), j.url.as_str()])),
        );
        let to_ingest = ingest_counts(&js).0;
        let other_jobs = removed > 0
            || archived_jobs > 0
            || !queued.is_empty()
            || summary.as_ref().is_some_and(|s| !s.same_as_earlier.is_empty());
        let facts = MailFacts {
            listed: !matches!(state, EntryState::Archived | EntryState::Ignored | EntryState::Failed),
            jobs: js.iter().map(|j| JobFact { status: &j.status, error_code: j.error_code.as_deref() }).collect(),
            other_jobs,
            open_links: links.open,
            ..Default::default()
        };
        // A mail with a video in play has neither advice nor a request to look for.
        let (advice, asks) = if facts.listed && facts.jobs.iter().all(JobFact::ended_without_video) {
            advice_for(m, summary.as_ref(), &subject, facts, ctx, &mut sender_ok)
        } else {
            (None, false)
        };
        // It made or matched a video whose row is gone (retention): never folded as
        // «Χωρίς βίντεο», nothing is known of that video any more.
        let asks = asks || (!queued.is_empty() && js.is_empty() && removed == 0 && archived_jobs == 0);
        let dismissed = ctx.dismissals.get(&m.internet_message_id).filter(|_| m.archived_at.is_some()).map(|d| Dismissed {
            at: d.dismissed_at,
            by: d.actor.clone(),
            advised: d.how != DismissHow::Manual.as_str(),
            code: d.advice.clone(),
        });
        let (waits, waiting_from) = waiting_of(&js);
        out.push(Entry {
            kind: EntryKind::Mail,
            key: m.internet_message_id.clone(),
            at: m.received_at.or(m.processed_at),
            subject,
            from_name: m.from_name.clone().filter(|n| !n.trim().is_empty()),
            from_address: m.from_address.clone(),
            how: summary.as_ref().map(|s| how_el(s.how).to_string()),
            group_code: summary
                .as_ref()
                .and_then(|s| s.group.as_ref().map(|g| g.code.clone()))
                .or_else(|| js.iter().find_map(|j| j.group_code.clone())),
            urgent: summary.as_ref().is_some_and(|s| s.urgent),
            outcome: Some(m.outcome.clone()),
            state,
            preview,
            attachments,
            added_by: None,
            to_ingest,
            ingested: ingest_counts(&js).1,
            jobs: js.iter().map(|j| entry_job(j)).collect(),
            video_name: js.iter().find_map(|j| video_name(j)),
            removed,
            archived_jobs,
            mail_archived: m.archived_at.is_some(),
            ignored_rule: m.ignored_rule_name.clone().filter(|_| m.outcome == crate::watcher::IGNORED_OUTCOME),
            open_links: links.open,
            other_links: links.other,
            section: novideo::section_of(state, advice, asks, links.open, to_ingest),
            advice,
            dismissed,
            today: false,
            journalist,
            haystack,
            waits,
            waiting_from,
            retried_at: js.iter().filter_map(|j| j.retry_from).max(),
        });
    }

    let added_by_hand = |j: &&InboxJobRow| {
        j.email_message_id.is_none() && j.parent_job_id.is_none() && j.created_at.is_some_and(|at| at >= since)
    };
    for j in jobs.iter().filter(added_by_hand) {
        let mut seen = HashSet::new();
        let mut js: Vec<&InboxJobRow> = Vec::new();
        gather(j.id, &by_id, &children, &mut seen, &mut js);
        let (removed, archived_jobs) = take_removed(&mut js);
        let (waits, waiting_from) = waiting_of(&js);
        let state = state_after_removal(&js, removed, archived_jobs);
        let to_ingest = ingest_counts(&js).0;
        out.push(Entry {
            kind: EntryKind::Manual,
            key: j.id.to_string(),
            at: j.created_at,
            subject: short_url(&j.url),
            from_name: None,
            from_address: None,
            journalist: Some(j.journalist.clone()),
            how: None,
            group_code: j.group_code.clone(),
            urgent: false,
            outcome: None,
            state,
            preview: j.url.clone(),
            attachments: 0,
            added_by: j.submitted_by_user_id,
            to_ingest,
            ingested: ingest_counts(&js).1,
            haystack: haystack(
                [j.journalist.as_str()].into_iter().chain(js.iter().flat_map(|x| [x.slug.as_str(), x.url.as_str()])),
            ),
            jobs: js.iter().map(|x| entry_job(x)).collect(),
            video_name: None,
            removed,
            archived_jobs,
            mail_archived: false,
            ignored_rule: None,
            open_links: 0,
            other_links: 0,
            section: novideo::section_of(state, None, false, 0, to_ingest),
            advice: None,
            dismissed: None,
            today: false,
            waits,
            waiting_from,
            retried_at: js.iter().filter_map(|j| j.retry_from).max(),
        });
    }

    out.sort_by(|a, b| b.at.cmp(&a.at).then_with(|| b.key.cmp(&a.key)));
    out
}

/// The keyword in a house slug (`01A_SURNAME_OFI_PAOK` -> `OFI PAOK`); none for
/// a name that says nothing.
fn video_name(j: &InboxJobRow) -> Option<String> {
    let (_, name) = j.slug.split_once(&format!("_{}_", j.journalist))?;
    (!matches!(name, "" | "ASSET" | "VIDEO")).then(|| name.replace('_', " "))
}

/// The advice for the mail `m` and whether it asks for something (P22.1).
/// `facts` holds its jobs and links; the rest is read here.
fn advice_for(
    m: &InboxMailRow,
    summary: Option<&MailParseSummary>,
    subject: &str,
    facts: MailFacts,
    ctx: &AdviceContext,
    sender_ok: &mut HashMap<String, bool>,
) -> (Option<Advice>, bool) {
    // Worked out over the whole text when the mail was read; for mail recorded before,
    // over the start the list reads. A text not seen whole may ask: it stays in sight.
    let asks = match (summary.and_then(|s| s.asks), m.body_head.as_deref()) {
        (Some(asks), _) => asks,
        (None, Some(head)) if head.chars().count() < omni_core::repository::INBOX_BODY_HEAD_CHARS => {
            novideo::asks_for_something(subject, head)
        }
        _ => true,
    };
    let from = m.from_address.as_deref().unwrap_or("").trim().to_lowercase();
    let attachments: Option<Vec<AttachmentMeta>> = match m.attachments_json.as_deref() {
        None => Some(Vec::new()),
        Some(json) => serde_json::from_str(json).ok(),
    };
    let facts = MailFacts {
        sender_ok: *sender_ok.entry(from.clone()).or_insert_with(|| novideo::sender_can_be_advised(&from, &ctx.roster)),
        bulk: summary.is_some_and(|s| s.bulk),
        // An unreadable list may hold one.
        media_attached: attachments.is_none_or(|a| novideo::has_media_attachment(&a)),
        // `None`: never counted.
        unread_offers: summary.and_then(|s| s.unread_offers) != Some(0),
        over_limit: summary.is_some_and(|s| !s.over_limit.is_empty()),
        asks,
        sender: ctx.senders.get(&from).copied().unwrap_or_default(),
        ..facts
    };
    (novideo::advise(&facts), asks)
}

/// The advice for one mail on the rows given, as [`entries_advised`] works it
/// out for the list (P22.1): what a dismissal checks inside its transaction.
pub fn advice_of(mail: InboxMailRow, jobs: Vec<InboxJobRow>, cfg: &ParserConfig, ctx: &AdviceContext) -> Option<Advice> {
    let entries = entries_advised(vec![mail], jobs, Utc::now(), cfg, ctx);
    entries.into_iter().find(|e| e.kind == EntryKind::Mail).and_then(|e| e.advice)
}

/// Where a recent entry's videos stand, for the desk's chime (plan P5.4).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Settlement {
    /// [`Entry::id`].
    pub id: String,
    pub subject: String,
    pub journalist: Option<String>,
    /// Every video has reached an end state: nothing waits or runs.
    pub settled: bool,
    /// Settled with every video delivered (or discarded by MCR).
    pub ok: bool,
    pub delivered: usize,
    pub total: usize,
    /// The entry is the desk's today's ([`Entry::is_todays`], P19.7a): only
    /// then may a settled entry that needs MCR sound its call.
    #[serde(default)]
    pub today: bool,
}

/// The entries received at or after `since` that have videos, each with
/// whether all of them have ended. The desk compares two answers and chimes
/// for an entry that went from unsettled to settled: "this email is done".
/// Settled is not [`EntryState::Done`]: a mail with one video in review and
/// another still downloading is Attention, and not finished yet.
pub fn settlements(entries: &[Entry], since: DateTime<Utc>) -> Vec<Settlement> {
    settlements_at(entries, since, omni_core::timestamps::desk_today_since(Utc::now()))
}

/// [`settlements`] with the start of the desk's today given (P19.7a), for
/// [`Settlement::today`]; it does not narrow the list.
pub fn settlements_at(entries: &[Entry], since: DateTime<Utc>, today_since: DateTime<Utc>) -> Vec<Settlement> {
    use JobStatus::*;
    entries
        .iter()
        // An archived mail (P18.14) was decided by a person: it never chimes; nor
        // does one with a video MCR closed with «Ολοκληρώθηκε» (P18.17).
        .filter(|e| {
            !e.jobs.is_empty()
                && e.state != EntryState::Archived
                && !e.jobs.iter().any(|j| j.done_at.is_some())
                && e.at.is_some_and(|at| at >= since)
        })
        .map(|e| {
            let status = |j: &EntryJob| JobStatus::parse(&j.status);
            Settlement {
                id: e.id(),
                subject: e.subject.clone(),
                journalist: e.journalist.clone(),
                settled: !e.jobs.iter().any(|j| matches!(status(j), Some(Pending | Running))),
                ok: e.state == EntryState::Done,
                delivered: e.jobs.iter().filter(|j| matches!(status(j), Some(Completed | CompletedManual))).count(),
                total: e.jobs.len(),
                today: e.is_todays(today_since),
            }
        })
        .collect()
}

impl Entry {
    /// The entry is the desk's today's (P19.7a): its waiting videos were made
    /// or MCR last retried one at or after `since`; with none waiting (a
    /// failed mail, links waiting past the limit, all ended), it came in then.
    /// The Attention chip's split and [`Settlement::today`] both use it.
    pub fn is_todays(&self, since: DateTime<Utc>) -> bool {
        if self.waits {
            self.waiting_from.is_some_and(|t| t >= since)
        } else {
            self.at.is_some_and(|t| t >= since)
        }
    }

    /// The entry is listed under today: it came in today (a link sent again that points at an
    /// older video too), or MCR retried one of its videos today, or [`Self::is_todays`].
    fn is_listed_today(&self, since: DateTime<Utc>) -> bool {
        self.is_todays(since) || [self.at, self.retried_at].into_iter().flatten().any(|t| t >= since)
    }

    /// `mail:<Message-ID>` or `manual:<job id>`: what the desk calls it.
    pub fn id(&self) -> String {
        match self.kind {
            EntryKind::Mail => format!("mail:{}", self.key),
            EntryKind::Manual => format!("manual:{}", self.key),
        }
    }
}

/// One page of `entries` for a filter chip and a search.
pub fn page(entries: Vec<Entry>, filter: InboxFilter, search: &str, page: usize, per_page: usize) -> InboxPage {
    page_with_focus(entries, filter, search, page, per_page, None, omni_core::timestamps::desk_today_since(Utc::now()))
}

/// [`page`], but the page that holds the entry `focus` (an [`Entry::id`])
/// when it is in the list: the desk opening a mail from a video.
/// `today_since`: the start of the desk's today, for the Attention chip's split (P19.7a), the
/// sections and, under filter=all without a search, today's entries first (P22.1).
pub fn page_with_focus(
    entries: Vec<Entry>,
    filter: InboxFilter,
    search: &str,
    page: usize,
    per_page: usize,
    focus: Option<&str>,
    today_since: DateTime<Utc>,
) -> InboxPage {
    let q = search.trim().to_lowercase();
    let q_latin = translit(search.trim()).to_lowercase();
    let mut matching: Vec<Entry> = if q.is_empty() {
        entries
    } else {
        entries.into_iter().filter(|e| e.haystack.contains(&q) || e.haystack.contains(&q_latin)).collect()
    };

    let mut counts = InboxCounts::default();
    let mut sections = SectionCounts::default();
    for e in &mut matching {
        e.today = e.is_listed_today(today_since);
        if InboxFilter::All.admits(e.state) {
            counts.all += 1;
            if e.today {
                *match e.section {
                    Section::Needs => &mut sections.needs,
                    Section::Ask => &mut sections.ask,
                    Section::Active => &mut sections.active,
                    Section::Ready => &mut sections.ready,
                    Section::Finished => &mut sections.finished,
                    Section::NoVideo => &mut sections.novideo,
                } += 1;
            }
        }
        match e.state {
            EntryState::Active => counts.active += 1,
            EntryState::Attention | EntryState::Approval | EntryState::Failed => {
                counts.attention += 1;
                // The chime's notion of today (P19.7a), not the list's.
                if e.is_todays(today_since) {
                    counts.attention_today += 1;
                } else {
                    counts.attention_older += 1;
                }
            }
            EntryState::Done => counts.done += 1,
            EntryState::Empty => counts.empty += 1,
            EntryState::Ignored => counts.ignored += 1,
            EntryState::Archived => counts.archived += 1,
        }
    }

    let mut filtered: Vec<Entry> = matching.into_iter().filter(|e| filter.admits(e.state)).collect();
    let per_page = per_page.clamp(5, 100);
    let total = filtered.len();
    // Page 1 of the whole list holds all of today, by section and newest first in
    // each (P22.1), then older mail up to a page; the rest follows by the page.
    // Both sorts are stable over a list that is newest first.
    let first = if filter == InboxFilter::All && q.is_empty() {
        filtered.sort_by_key(|e| if e.today { (0, e.section) } else { (1, Section::Needs) });
        filtered.iter().take_while(|e| e.today).count().max(per_page)
    } else {
        per_page
    };
    let pages = 1 + total.saturating_sub(first).div_ceil(per_page);
    let page = match focus.and_then(|id| filtered.iter().position(|e| e.id() == id)) {
        Some(at) if at < first => 1,
        Some(at) => (at - first) / per_page + 2,
        None => page.clamp(1, pages),
    };
    let (skip, take) = if page == 1 { (0, first) } else { (first + (page - 2) * per_page, per_page) };
    InboxPage {
        entries: filtered.into_iter().skip(skip).take(take).collect(),
        total,
        page,
        per_page,
        pages,
        counts,
        sections,
    }
}

/// A job and the videos found in its article, once each.
fn gather<'a>(
    root: i64,
    by_id: &HashMap<i64, &'a InboxJobRow>,
    children: &HashMap<i64, Vec<&'a InboxJobRow>>,
    seen: &mut HashSet<i64>,
    out: &mut Vec<&'a InboxJobRow>,
) {
    if let Some(j) = by_id.get(&root) {
        if seen.insert(root) {
            out.push(j);
        }
        for c in children.get(&root).into_iter().flatten() {
            if seen.insert(c.id) {
                out.push(c);
            }
        }
    }
}

/// Whether a listed video waits for a person, and the latest moment one of
/// them was made or retried by MCR (P19.7a): [`Entry::waits`], [`Entry::waiting_from`].
fn waiting_of(js: &[&InboxJobRow]) -> (bool, Option<DateTime<Utc>>) {
    let waiting: Vec<&&InboxJobRow> = js
        .iter()
        .filter(|j| matches!(j.status.as_str(), "REQUIRES_REVIEW" | "MANUAL_DOWNLOAD" | "FAILED" | "AWAITING_APPROVAL"))
        .collect();
    (!waiting.is_empty(), waiting.iter().filter_map(|j| j.retry_from.or(j.created_at)).max())
}

/// Take the jobs MCR removed (P18.12) or archived (P18.17) out of an
/// entry's list: (removed, archived).
fn take_removed(js: &mut Vec<&InboxJobRow>) -> (usize, usize) {
    let archived = js.iter().filter(|j| j.removed && j.archived).count();
    let before = js.len();
    js.retain(|j| !j.removed);
    (before - js.len() - archived, archived)
}

/// [`state_of`] the jobs still listed. An entry with no video left that MCR
/// archived one (P18.17) is Archived; one whose every video MCR removed
/// (P18.12) was decided by a person, so it is Done, not «no video».
fn state_after_removal(js: &[&InboxJobRow], removed: usize, archived: usize) -> EntryState {
    if js.is_empty() && archived > 0 {
        EntryState::Archived
    } else if js.is_empty() && removed > 0 {
        EntryState::Done
    } else {
        state_of(js)
    }
}

fn entry_job(j: &InboxJobRow) -> EntryJob {
    EntryJob {
        id: j.id,
        index_str: j.index_str.clone(),
        status: j.status.clone(),
        stage: j.stage.clone(),
        progress: j.progress,
        parent_job_id: j.parent_job_id,
        error_code: j.error_code.clone(),
        done_at: j.done_at,
        ingested_at: j.ingested_at,
        ingest_copy_state: j.ingest_copy_state.clone(),
        ingest_copy_code: j.ingest_copy_code.clone(),
    }
}

/// «Έγινε ingest» (P18.28) of an entry's shown videos: (still to mark, marked).
/// Only a video the system delivered counts: COMPLETED with a file.
fn ingest_counts(js: &[&InboxJobRow]) -> (usize, usize) {
    let delivered = js.iter().filter(|j| j.status == JobStatus::Completed.as_str() && j.has_file);
    delivered.fold((0, 0), |(to, done), j| if j.ingested_at.is_some() { (to, done + 1) } else { (to + 1, done) })
}

fn state_of(jobs: &[&InboxJobRow]) -> EntryState {
    use JobStatus::*;
    let status = |j: &&InboxJobRow| JobStatus::parse(&j.status);
    // An unreadable status is shown as needing a person, never as done.
    if jobs.iter().any(|j| matches!(status(j), Some(RequiresReview | ManualDownload | Failed) | None)) {
        EntryState::Attention
    } else if jobs.iter().any(|j| matches!(status(j), Some(AwaitingApproval))) {
        EntryState::Approval
    } else if jobs.iter().any(|j| matches!(status(j), Some(Pending | Running))) {
        EntryState::Active
    } else if jobs.is_empty() {
        EntryState::Empty
    } else {
        EntryState::Done
    }
}

/// The mail had links past [`MAX_AUTO_JOBS_PER_MAIL`](crate::parser::MAX_AUTO_JOBS_PER_MAIL)
/// and MCR has not queued every one of them yet (P17.67). A link MCR queued
/// and later discarded counts as decided.
fn links_wait_past_limit(summary: Option<&MailParseSummary>, queued: &[QueuedFromMail]) -> bool {
    let Some(s) = summary.filter(|s| s.warnings.iter().any(|w| w.code == crate::parser::warnings::TOO_MANY_LINKS)) else {
        return false;
    };
    let key = |u: &str| omni_core::urlnorm::normalize(crate::parser::without_annotation(u));
    let recorded: HashSet<String> = queued.iter().filter(|q| q.attachment_id.is_none()).map(|q| key(&q.url)).collect();
    s.over_limit.iter().any(|u| !recorded.contains(&key(u)))
}

/// [`links_wait_past_limit`] on a mail as stored (`parse_json`, `jobs_json`):
/// the rule «Καθαρισμός λίστας» and the nightly archive keep a mail open by
/// (P18.15), the same as the Email tab's.
pub fn stored_links_wait_past_limit(parse_json: Option<&str>, jobs_json: &str) -> bool {
    // Most mail has no such warning: not parsed at all.
    let Some(parse_json) = parse_json.filter(|p| p.contains(crate::parser::warnings::TOO_MANY_LINKS)) else {
        return false;
    };
    let summary: Option<MailParseSummary> = serde_json::from_str(parse_json).ok();
    let queued: Vec<QueuedFromMail> = serde_json::from_str(jobs_json).unwrap_or_default();
    links_wait_past_limit(summary.as_ref(), &queued)
}

/// `www.portal.gr/kosmos/…/arthro`: enough of a link to recognise it.
fn short_url(url: &str) -> String {
    let lower = url.to_ascii_lowercase();
    let cut = ["https://www.", "http://www.", "https://", "http://"]
        .iter()
        .find(|p| lower.starts_with(*p))
        .map(|p| p.len())
        .unwrap_or(0);
    let rest = &url[cut..];
    if rest.chars().count() <= 70 {
        return rest.to_string();
    }
    let head: String = rest.chars().take(67).collect();
    format!("{head}…")
}

/// What the search looks in: the text lowercased, and its ELOT 743 Latin
/// form, so `seismos` finds «Σεισμός» and «σεισμος» finds «ΣΕΙΣΜΟΣ».
fn haystack<'a>(parts: impl Iterator<Item = &'a str>) -> String {
    let joined = parts.collect::<Vec<_>>().join(" ");
    format!("{} {}", joined.to_lowercase(), translit(&joined).to_lowercase())
}
