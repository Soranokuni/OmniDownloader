use anyhow::{Context, Result};
use chrono::{DateTime, Duration, Utc};
use r2d2::Pool;
use r2d2_sqlite::SqliteConnectionManager;
use rusqlite::params;
use rusqlite::OptionalExtension;
use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;
use tracing::{error, info, warn};

use crate::auth::{hash_password, verify_password};
use crate::busy::BusyJobs;
use crate::migrations;
use crate::models::{
    AuditLog, DismissHow, Enqueued, Job, JobEvent, JobStage, JobStatus, Journalist, LoginAttempt, NewJob,
    ProcessedMail, QueueSummary, QueueWatch, User,
    UserRole,
};
use crate::site_health::{self, SiteOutcome, SiteRow, SiteState};
use crate::taxonomy::{Group, ImportReport, Person, Taxonomy};
use crate::timestamps;

/// Default window for treating a re-sent link as already delivered.
///
/// A day covers the realistic case (the same story forwarded again during one
/// news cycle) without blocking a genuine re-ingest the next day.
pub const DEFAULT_DEDUP_WINDOW_HOURS: i64 = 24;

/// Rows per transaction when the keys are made again (P14.8b).
pub const RENORMALIZE_BATCH: usize = 500;

/// One page-evidence file of a failed job (plan P10.1).
#[derive(Debug, Clone)]
pub struct EvidenceRow {
    pub job_id: i64,
    pub path: String,
    pub bytes: i64,
    /// `None` when the stored text does not parse; never shown as "now".
    pub created_at: Option<chrono::DateTime<Utc>>,
}

/// Self-heal runs kept (P10.14).
pub const SELFHEAL_MAX_ROWS: i64 = 500;
/// Cap of `recipe_site_rejections` (one row per rejected recipe steps and site; the oldest go first).
pub const REJECTIONS_MAX_ROWS: i64 = 20_000;

/// `last_seen_at` is rewritten at most this often (P2.19).
pub const SESSION_TOUCH_INTERVAL_SECS: i64 = 60;

/// What `sessions.token` holds for a cookie token (P2.19): its SHA-256, lowercase
/// hex. The cookie value is a 256-bit random bearer token, so a plain hash is
/// enough; a copy of omni.db then cannot be replayed as a session.
pub fn session_key(token: &str) -> String {
    use sha2::{Digest, Sha256};
    Sha256::digest(token.as_bytes()).iter().map(|b| format!("{b:02x}")).collect()
}
/// Days a self-heal run is kept.
pub const SELFHEAL_KEEP_DAYS: i64 = 30;
/// Days a finished job (and its events, repair attempts and evidence row) is kept (P1.21).
pub const JOB_KEEP_DAYS: i64 = 90;
/// Days an audit entry is kept (P1.21).
pub const AUDIT_KEEP_DAYS: i64 = 365;
/// Days a handled-mail record is kept (P1.21). Must stay above the mail watcher's
/// `MAX_MAIL_AGE`, or a purged record could let an old mail in again.
pub const MAIL_KEEP_DAYS: i64 = 90;
/// Days a mail folder's number is kept in `mail_folders` (P21.1), by its mail day. As long
/// as the handled-mail record, so a mail MCR can still read again keeps its folder.
pub const MAIL_FOLDER_KEEP_DAYS: i64 = MAIL_KEEP_DAYS;
/// Rows removed per transaction by the scheduled retention, so a lease heartbeat never waits long.
pub const RETENTION_BATCH: i64 = 5000;
/// The `mail_auto_retries.cause` of a mail a person asked to read again (P11.11b).
pub const MAIL_RETRY_BY_A_PERSON: &str = "person";
/// How `mail_reprocess.requested_by` starts for the system's own re-read (P11.11b).
const MAIL_RETRY_AUTOMATIC_PREFIX: &str = "automatic (";
/// Addresses one journalist may have (the journalist card refuses more too).
pub const MAX_JOURNALIST_EMAILS: usize = 20;

/// What a change to a mail ignore rule did (P18.13).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RuleChange {
    Done,
    /// No rule with that id.
    Missing,
    /// A built-in rule is only switched on or off, never edited or deleted.
    BuiltIn,
}

/// How long after making it the desk may take back its own ignore rule (P19.5a).
pub const DESK_RULE_UNDO_MINS: i64 = 10;

/// What [`Repository::undo_mail_ignore_rule`] did (P19.5a).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RuleUndo {
    /// Deleted; `matched` mails it ignored before keep their record.
    Done { name: String, matched: i64 },
    /// No rule with that id (already taken back or deleted).
    Missing,
    BuiltIn,
    /// Another user, or another desk address, made it.
    NotYours,
    /// The administrator edited it or switched it on or off since.
    Changed,
    /// Older than [`DESK_RULE_UNDO_MINS`], or its creation time is unreadable.
    TooOld,
}

/// What [`Repository::add_journalist_email`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AddressAdded {
    Added,
    /// The address was already this journalist's: nothing changed.
    AlreadyTheirs,
    /// The address is another journalist's (their surname): nothing changed.
    TakenBy(String),
    NoSuchJournalist,
    /// The journalist already has [`MAX_JOURNALIST_EMAILS`] addresses.
    Full,
}

/// What [`Repository::add_new_journalist`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NewJournalist {
    Added,
    /// The surname is on the list already: nothing changed.
    AlreadyListed,
    /// `address` belongs to the journalist `surname`: nothing changed.
    AddressTaken { address: String, surname: String },
}

/// Parser aliases as stored: trimmed, blank entries dropped.
fn clean_aliases(aliases: &[String]) -> Vec<String> {
    aliases.iter().map(|a| a.trim().to_string()).filter(|a| !a.is_empty()).collect()
}

/// The finished jobs retention may delete: terminal, past the cutoff (?1), with
/// no held video waiting or approved (?2 = batch).
pub const PURGE_JOB_IDS_SQL: &str = "SELECT id FROM queue
     WHERE status IN ('COMPLETED','COMPLETED_MANUAL','FAILED','REQUIRES_REVIEW','MANUAL_DOWNLOAD','CANCELLED')
       AND COALESCE(completed_at, updated_at) < ?1
       AND NOT EXISTS (SELECT 1 FROM held_outputs h WHERE h.job_id = queue.id
                       AND (h.decision IS NULL OR h.decision = 'approved'))
     LIMIT ?2";
/// The admin purge's pick: [`PURGE_JOB_IDS_SQL`] for completed jobs only.
pub const PURGE_COMPLETED_IDS_SQL: &str = "SELECT id FROM queue
     WHERE status IN ('COMPLETED','COMPLETED_MANUAL')
       AND COALESCE(completed_at, updated_at) < ?1
       AND NOT EXISTS (SELECT 1 FROM held_outputs h WHERE h.job_id = queue.id
                       AND (h.decision IS NULL OR h.decision = 'approved'))
     LIMIT ?2";
/// One batch (?1) of decided held-video records whose job is gone. A waiting or
/// approved record whose job is gone stays the held sweep's (`Forget`).
pub const PURGE_ORPHAN_HELD_SQL: &str = "DELETE FROM held_outputs WHERE job_id IN
     (SELECT h.job_id FROM held_outputs h
      WHERE h.decision IS NOT NULL AND h.decision <> 'approved'
        AND NOT EXISTS (SELECT 1 FROM queue q WHERE q.id = h.job_id)
      LIMIT ?1)";
/// One batch of old audit entries (?1 = cutoff, ?2 = batch). Never the newest entry:
/// an empty audit table would let `ensure_default_admin` create Admin / Admin again.
pub const PURGE_AUDIT_SQL: &str = "DELETE FROM audit_logs WHERE id IN
     (SELECT id FROM audit_logs WHERE timestamp < ?1 AND id < (SELECT MAX(id) FROM audit_logs) LIMIT ?2)";
/// Mail folder numbers of a mail day before ?1 (`YYYY-MM-DD`, P21.1), in batches of ?2.
pub const PURGE_MAIL_FOLDERS_SQL: &str = "DELETE FROM mail_folders WHERE rowid IN
     (SELECT rowid FROM mail_folders WHERE mail_day < ?1 LIMIT ?2)";
/// One batch of old handled-mail records (?1 = cutoff, ?2 = batch).
pub const PURGE_MAIL_SQL: &str = "DELETE FROM processed_mail WHERE rowid IN
     (SELECT rowid FROM processed_mail WHERE COALESCE(received_at, processed_at) < ?1 LIMIT ?2)";
/// One batch of old mail dismissals (?1 = cutoff, ?2 = batch, P22.1): kept as long as the audit rows.
pub const PURGE_DISMISSALS_SQL: &str = "DELETE FROM mail_dismissals WHERE id IN
     (SELECT id FROM mail_dismissals WHERE dismissed_at < ?1 LIMIT ?2)";
/// One batch of old declined rule suggestions (?1 = cutoff, ?2 = batch, P22.1).
pub const PURGE_DECLINES_SQL: &str = "DELETE FROM mail_suggestion_declines WHERE id IN
     (SELECT id FROM mail_suggestion_declines WHERE declined_at < ?1 LIMIT ?2)";

/// The polled queries that migration 31 indexes; pub so a test can ask SQLite for their plans.
pub const USER_JOBS_SQL: &str = "SELECT * FROM queue WHERE submitted_by_user_id = ? ORDER BY created_at DESC";
/// How much of a mail's text the Email tab's list reads (the 4000 in [`INBOX_MAIL_SQL`]).
pub const INBOX_BODY_HEAD_CHARS: usize = 4000;
/// The columns of `processed_mail` the Email tab's list reads, for one mail or for many.
macro_rules! inbox_mail_select {
    () => {
        "SELECT internet_message_id, received_at, processed_at, outcome, from_address, from_name, subject,
            substr(body_text, 1, 4000) AS body_head, attachments_json, parse_json, jobs_json,
            ignored_rule_id, ignored_rule_name, archived_at
     FROM processed_mail"
    };
}
/// The columns of `queue` the Email tab's list reads.
macro_rules! inbox_job_select {
    () => {
        "SELECT id, url, slug, journalist, index_str, status, stage, progress, email_message_id,
            parent_job_id, submitted_by_user_id, group_code, created_at, error_code,
            removed_at IS NOT NULL AS removed, done_at,
            (removed_at IS NOT NULL AND removed_kind = 'archive') AS archived,
            ingested_at, ingest_copy_state, ingest_copy_code,
            (file_path IS NOT NULL AND file_path <> '') AS has_file, retry_from
     FROM queue"
    };
}
pub const INBOX_MAIL_SQL: &str =
    concat!(inbox_mail_select!(), "\n     WHERE COALESCE(received_at, processed_at) >= ?");
pub const INBOX_JOB_SQL: &str =
    concat!(inbox_job_select!(), "\n     WHERE created_at >= ? OR id IN (SELECT value FROM json_each(?))");
/// One mail as the list reads it, and its jobs (P22.1): its own, those in ?2 (its duplicate
/// links'), and the videos found in their articles.
const INBOX_ONE_MAIL_SQL: &str = concat!(inbox_mail_select!(), "\n     WHERE internet_message_id = ?");
const INBOX_JOBS_OF_MAIL_SQL: &str = concat!(
    inbox_job_select!(),
    "
     WHERE email_message_id = ?1
        OR id IN (SELECT value FROM json_each(?2))
        OR parent_job_id IN (SELECT value FROM json_each(?2))
        OR parent_job_id IN (SELECT q.id FROM queue q WHERE q.email_message_id = ?1)"
);
/// The desk's tab badges (P17.31): one pass over `idx_queue_counts`, folded in
/// `job_counts_since`. ?1 is the start of today, stored format.
pub const JOB_COUNTS_SQL: &str =
    "SELECT status, cleared_at IS NULL, COUNT(*), COALESCE(SUM(completed_at >= ?1), 0) FROM queue GROUP BY 1, 2";
/// Waiting-for-a-person jobs split at the desk's "today" (P19.7a). ?1 = since, stored format.
pub const WAITING_SPLIT_SQL: &str =
    "SELECT status = 'AWAITING_APPROVAL', COALESCE(retry_from, created_at, '') >= ?1, COUNT(*), MIN(updated_at)
     FROM queue
     WHERE status IN ('REQUIRES_REVIEW','MANUAL_DOWNLOAD','FAILED','AWAITING_APPROVAL')
       AND cleared_at IS NULL AND removed_at IS NULL
     GROUP BY 1, 2";

/// The other job that has the attachment of the job `w` (P25.10), lowest id: one
/// of the same mail for the same attachment that was delivered or done by hand
/// (hidden or not: archiving a delivered job sets `removed_at`), or that is
/// neither removed nor cancelled and has the file or is newer (an operator had
/// the mail read again). `w` must not get the file too, or one video airs
/// twice. `+o.id`: found by the mail's index, never by walking the rows by id.
macro_rules! attachment_holder_sql {
    () => {
        "(SELECT MIN(+o.id) FROM queue o
           WHERE o.email_message_id = w.email_message_id AND o.url = w.url AND +o.id <> w.id
             AND (o.status IN ('COMPLETED', 'COMPLETED_MANUAL') OR o.done_at IS NOT NULL
                  OR (o.removed_at IS NULL AND o.status <> 'CANCELLED'
                      AND (o.id > w.id OR o.source_path IS NOT NULL))))"
    };
}

/// The attachment jobs waiting for another download try (P25.10), read at every mail poll.
pub const ATTACHMENTS_WAITING_SQL: &str = concat!(
    "SELECT w.id, w.url, w.email_message_id, w.created_at, w.not_before, ",
    attachment_holder_sql!(),
    " FROM queue w
     WHERE w.status = 'MANUAL_DOWNLOAD' AND w.source_path IS NULL AND w.not_before IS NOT NULL
       AND w.removed_at IS NULL AND w.url LIKE 'attachment://%'
     ORDER BY w.not_before, w.id"
);

/// The other job that has the attachment of job ?1 (P25.10), read for its card at every desk poll.
pub const ATTACHMENT_TAKEN_BY_SQL: &str =
    concat!("SELECT ", attachment_holder_sql!(), " FROM queue w WHERE w.id = ?1 AND w.url LIKE 'attachment://%'");

/// A mail attachment's job that waits for another download try (P25.10).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WaitingAttachment {
    pub job_id: i64,
    pub url: String,
    pub email_message_id: Option<String>,
    pub created_at: Option<DateTime<Utc>>,
    pub not_before: Option<DateTime<Utc>>,
    /// The other job of the same mail that has this attachment
    /// ([`Repository::attachment_taken_by`]): this one must not get it too.
    pub other: Option<i64>,
}

/// One group of `WAITING_SPLIT_SQL`.
struct WaitingGroup {
    approval: bool,
    today: bool,
    count: i64,
    oldest_updated: Option<DateTime<Utc>>,
}

/// The late badge (P17.31): the late rule of `late_clause`, four bound values.
pub fn late_count_sql() -> String {
    format!("SELECT COUNT(*) FROM queue WHERE {}", Repository::late_clause_sql())
}

/// Debug builds only (`dev-seed-load`, P17.30): how one seeded job is aged and settled.
#[cfg(debug_assertions)]
#[derive(Debug, Clone)]
pub struct SeedRow {
    pub id: i64,
    pub status: JobStatus,
    pub stage: JobStage,
    pub progress: f64,
    pub error_code: Option<String>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    pub completed_at: Option<DateTime<Utc>>,
    pub cleared_at: Option<DateTime<Utc>>,
    /// `delivered_at` is `completed_at` when this is set.
    pub file_path: Option<String>,
    pub stage_timings_json: Option<String>,
    pub compliance_json: Option<String>,
    pub candidates_json: Option<String>,
    pub submitted_by_user_id: Option<i64>,
    pub not_before: Option<DateTime<Utc>>,
    pub lease_owner: Option<String>,
    pub lease_expires_at: Option<DateTime<Utc>>,
}

/// Debug builds only (`dev-seed-load`, P17.30): one `held_outputs` row.
#[cfg(debug_assertions)]
#[derive(Debug, Clone)]
pub struct SeedHeld {
    pub job_id: i64,
    pub path: String,
    pub bytes: i64,
    pub sha256: String,
    pub duration: Option<f64>,
    pub created_at: DateTime<Utc>,
    pub expires_at: DateTime<Utc>,
    /// `None`: waiting for MCR.
    pub decision: Option<String>,
    pub decided_by: Option<String>,
    pub decided_at: Option<DateTime<Utc>>,
    pub reason: Option<String>,
    pub delivered_path: Option<String>,
}

/// What one `purge_old_records` run removed.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RetentionCounts {
    /// One line per part that failed; the other parts still ran.
    pub errors: Vec<String>,
    pub jobs: usize,
    /// Timeline rows that went with those jobs.
    pub job_events: usize,
    pub evidence: usize,
    /// Held-video records of purged jobs, and decided ones whose job was already gone.
    pub held: usize,
    pub audit: usize,
    pub mail: usize,
    pub sessions: usize,
    /// Autonomy outcome rows older than [`OUTCOME_KEEP_DAYS`] (P11.0).
    pub outcomes: usize,
    /// Mail folder numbers whose mail day is older than [`MAIL_FOLDER_KEEP_DAYS`] (P21.1).
    pub mail_folders: usize,
    /// Mail dismissals and declined rule suggestions older than [`AUDIT_KEEP_DAYS`] (P22.1).
    pub dismissals: usize,
}

impl RetentionCounts {
    pub fn total(&self) -> usize {
        self.jobs + self.job_events + self.evidence + self.held + self.audit + self.mail + self.sessions + self.outcomes + self.mail_folders + self.dismissals
    }
}

/// One overnight self-heal run on a broken site (plan P10.14).
#[derive(Debug, Clone)]
pub struct SelfhealReport {
    pub id: i64,
    pub domain: String,
    /// `None` when the stored text does not parse; never shown as "now".
    pub at: Option<chrono::DateTime<Utc>>,
    /// `found` | `nothing` | `skipped` | `outage`.
    pub outcome: String,
    pub recipe_hash: Option<String>,
    pub origin: Option<String>,
    pub pages: i64,
    pub detail: Option<String>,
}

/// One site for the admin's Sites card (P10.15a): its health row and its canaries.
#[derive(Debug, Clone)]
pub struct SiteListRow {
    pub site: SiteRow,
    /// Canaries whose page is still there.
    pub canaries: usize,
    /// ...of which the last check passed.
    pub canaries_ok: usize,
    /// The newest canary check; `None` = never checked.
    pub canary_checked_at: Option<chrono::DateTime<Utc>>,
}

/// One (recipe, site) row of the admin's Recipes card.
#[derive(Debug, Clone)]
pub struct RecipeSiteView {
    pub domain: String,
    pub state: String,
    pub suspended_reason: Option<String>,
    pub rank: f64,
    pub approvals: i64,
    pub rejections: i64,
    pub uses: i64,
    pub last_used_at: Option<chrono::DateTime<Utc>>,
    pub last_ok_at: Option<chrono::DateTime<Utc>>,
}

/// One stored recipe with its per-site scores (P10.15a).
#[derive(Debug, Clone)]
pub struct RecipeListRow {
    pub id: i64,
    pub hash: String,
    pub scope_kind: String,
    pub scope_key: String,
    pub family: Option<String>,
    pub origin: String,
    pub state: String,
    pub created_at: Option<chrono::DateTime<Utc>>,
    pub retired_at: Option<chrono::DateTime<Utc>>,
    pub retired_reason: Option<String>,
    pub recipe_json: String,
    /// Score over all the sites it has a row on.
    pub rank: f64,
    pub sites: Vec<RecipeSiteView>,
}

/// A recipe for the admin's export file.
#[derive(Debug, Clone)]
pub struct RecipeExportRow {
    pub scope_kind: String,
    pub scope_key: String,
    pub family: Option<String>,
    pub recipe_json: String,
}

/// What an admin's retirement of a recipe did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AdminRetire {
    Retired,
    NotFound,
    /// A shipped recipe leaves with the program, never by hand.
    Shipped,
    AlreadyRetired,
}

/// A recipe an admin's import pushed out to make room.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EvictedRecipe {
    pub id: i64,
    pub scope_kind: String,
    pub scope_key: String,
    /// `its scope was full` | `the store was full`.
    pub why: String,
}

/// What one entry of an import did, and whom it evicted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecipeImportResult {
    pub outcome: crate::recipe_score::InsertOutcome,
    pub evicted: Vec<EvictedRecipe>,
}

/// An image distance up to this counts as «the article's picture is in the video» (P10.11b's card).
pub const IMAGE_MATCH_MAX: i64 = 10;

/// What the repair ladder did on one site in a period (P10.15a), the owner's
/// evidence for moving `repair.mode`. Every rate is `None` when nothing could
/// be measured (never a made-up 0 %).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct SiteReport {
    /// `(unknown)` for runs that never found the site.
    pub domain: String,
    /// Ladder runs; the «Επόμενη επιλογή» rows are counted apart in `next_choices`.
    pub attempts: i64,
    /// MCR's «next choice» downloads.
    pub next_choices: i64,
    pub shadow_attempts: i64,
    pub hold_attempts: i64,
    /// Ended with a held video or, in shadow mode, one that would have been held.
    pub found: i64,
    pub held: i64,
    /// Delivered without approval by a trusted recipe (P10.16a).
    pub auto_delivered: i64,
    pub approved: i64,
    /// MCR's «Λάθος βίντεο».
    pub rejected_wrong_video: i64,
    /// Rejected for any other reason.
    pub rejected_other: i64,
    pub expired: i64,
    /// Found runs whose page stated a length (the gate has already dropped a video that did not match it).
    pub length_stated: i64,
    /// Found runs with an article-picture comparison, and those within [`IMAGE_MATCH_MAX`].
    pub image_known: i64,
    pub image_matched: i64,
    pub llm_calls: i64,
    pub tokens_in: i64,
    pub tokens_out: i64,
    pub median_duration_ms: Option<i64>,
    /// Overnight / daytime self-heal runs on the site, and those that found a way.
    pub heal_runs: i64,
    pub heal_found: i64,
}

impl SiteReport {
    pub fn length_stated_rate(&self) -> Option<f64> {
        (self.found > 0).then(|| self.length_stated as f64 / self.found as f64)
    }

    pub fn image_match_rate(&self) -> Option<f64> {
        (self.image_known > 0).then(|| self.image_matched as f64 / self.image_known as f64)
    }
}

/// One attempt as the report reads it.
struct ReportRow {
    domain: Option<String>,
    mode: String,
    outcome: Option<String>,
    decision: Option<String>,
    rung: Option<String>,
    wrong_video: bool,
    expected_secs: Option<f64>,
    image_distance: Option<i64>,
    llm_calls: i64,
    tokens_in: i64,
    tokens_out: i64,
    duration_ms: Option<i64>,
}

/// Median of the values, the mean of the middle two when there is an even number.
fn median(mut v: Vec<i64>) -> Option<i64> {
    if v.is_empty() {
        return None;
    }
    v.sort_unstable();
    let n = v.len();
    Some(if n % 2 == 1 { v[n / 2] } else { (v[n / 2 - 1] + v[n / 2]) / 2 })
}

fn aggregate_report(rows: Vec<ReportRow>) -> Vec<SiteReport> {
    use std::collections::BTreeMap;
    let mut by: BTreeMap<String, (SiteReport, Vec<i64>)> = BTreeMap::new();
    for r in rows {
        let domain = r.domain.clone().filter(|d| !d.is_empty()).unwrap_or_else(|| "(unknown)".to_string());
        let (rep, durations) = by.entry(domain.clone()).or_insert_with(|| (SiteReport { domain, ..Default::default() }, Vec::new()));
        let next = r.rung.as_deref() == Some("next");
        if next {
            rep.next_choices += 1;
        } else {
            rep.attempts += 1;
            match r.mode.as_str() {
                "shadow" => rep.shadow_attempts += 1,
                "hold" => rep.hold_attempts += 1,
                _ => {}
            }
            durations.extend(r.duration_ms);
        }
        rep.llm_calls += r.llm_calls;
        rep.tokens_in += r.tokens_in;
        rep.tokens_out += r.tokens_out;
        let outcome = r.outcome.as_deref();
        let found = !next && matches!(outcome, Some("held" | "shadow_found" | "auto_delivered"));
        if found {
            rep.found += 1;
            if r.expected_secs.is_some() {
                rep.length_stated += 1;
            }
            if let Some(d) = r.image_distance {
                rep.image_known += 1;
                if d <= IMAGE_MATCH_MAX {
                    rep.image_matched += 1;
                }
            }
        }
        if outcome == Some("auto_delivered") {
            rep.auto_delivered += 1;
        }
        if outcome == Some("held") {
            rep.held += 1;
        }
        match r.decision.as_deref() {
            Some("approved") => rep.approved += 1,
            Some("rejected") if r.wrong_video => rep.rejected_wrong_video += 1,
            Some("rejected") => rep.rejected_other += 1,
            Some("expired") => rep.expired += 1,
            _ => {}
        }
    }
    by.into_values()
        .map(|(mut rep, durations)| {
            rep.median_duration_ms = median(durations);
            rep
        })
        .collect()
}

/// One run of the repair ladder on a job (plan P10.11a).
#[derive(Debug, Clone)]
pub struct RepairAttempt {
    pub id: i64,
    pub job_id: i64,
    /// `None` when the stored text does not parse; never shown as "now".
    pub started_at: Option<chrono::DateTime<Utc>>,
    pub finished_at: Option<chrono::DateTime<Utc>>,
    /// `shadow` | `hold`.
    pub mode: String,
    pub rung: Option<String>,
    pub outcome: Option<String>,
    /// The full `recipes.hash` behind the top candidate.
    pub recipe_hash: Option<String>,
    pub recipe_id: Option<i64>,
    pub domain: Option<String>,
    pub llm_calls: i64,
    pub tokens_in: i64,
    pub tokens_out: i64,
    /// The verified candidates with their checks, in rank order.
    pub candidates_json: Option<String>,
    pub next_index: i64,
    pub duration_ms: Option<i64>,
    /// The exact address that was held, when the attempt held one.
    pub held_url: Option<String>,
    /// What MCR decided about the held video: approved | rejected | expired.
    pub mcr_decision: Option<String>,
    /// dHash distance between the article picture and the closest preview frame (P10.11b); `None` = no comparison.
    pub image_distance: Option<i64>,
    /// Time of that frame in the preview.
    pub image_frame_secs: Option<f64>,
    /// The host the article picture came from.
    pub image_host: Option<String>,
    /// The length the page itself stated for its video.
    pub expected_secs: Option<f64>,
}

/// What a repair attempt concluded, for [`Repository::finish_attempt`].
#[derive(Debug, Clone, Default)]
pub struct AttemptEnd {
    pub rung: Option<String>,
    pub outcome: Option<String>,
    pub recipe_hash: Option<String>,
    pub recipe_id: Option<i64>,
    pub domain: Option<String>,
    pub candidates_json: Option<String>,
    pub duration_ms: Option<i64>,
    pub held_url: Option<String>,
    /// Place of the held video in `candidates_json`.
    pub next_index: i64,
    pub expected_secs: Option<f64>,
    /// Model calls this run made, and the tokens they used (P10.12).
    pub llm_calls: i64,
    pub tokens_in: i64,
    pub tokens_out: i64,
}

/// A finished video held back until MCR approves it (plan P10.5).
#[derive(Debug, Clone)]
pub struct HeldOutput {
    pub job_id: i64,
    pub path: String,
    pub bytes: i64,
    /// Lower-case hex SHA-256 of the file as held; approval names it and
    /// delivery re-checks it.
    pub sha256: String,
    pub duration: Option<f64>,
    /// `None` when the stored text does not parse; never shown as "now".
    pub created_at: Option<chrono::DateTime<Utc>>,
    pub expires_at: Option<chrono::DateTime<Utc>>,
    /// `None` while waiting, then approved | rejected | expired | superseded | delivered.
    pub decision: Option<String>,
    pub decided_by: Option<String>,
    pub decided_at: Option<chrono::DateTime<Utc>>,
    pub reason: Option<String>,
    /// Where the approved file was copied in the watchfolder; set together
    /// with the job's `file_path` right after the copy, so a restart can tell
    /// that THIS file was delivered.
    pub delivered_path: Option<String>,
    /// Why it waits (`auto_decision::Why`, P28.2); `None`: not recorded.
    pub why: Option<String>,
}

/// Longest e-mail address stored in `login_attempts` (RFC 5321 path limit).
const LOGIN_EMAIL_MAX_CHARS: usize = 254;

/// `s` cut to at most `max` characters, always on a char boundary.
fn truncate_chars(s: &str, max: usize) -> String {
    match s.char_indices().nth(max) {
        Some((i, _)) => s[..i].to_string(),
        None => s.to_string(),
    }
}

/// The first-run administrator of a new installation (see
/// [`Repository::ensure_default_admin`]). Logins are matched lowercased, so
/// "Admin" and "admin" both work.
pub const DEFAULT_ADMIN_LOGIN: &str = "admin";
pub const DEFAULT_ADMIN_PASSWORD: &str = "Admin";

/// Days an autonomy outcome row is kept (P11.0): longer than a year, so the
/// report can compare a month with the same month last year.
pub const OUTCOME_KEEP_DAYS: i64 = 400;

/// The rows `autonomy_report` reads (?1 = since); pub so a test can ask SQLite for its plan.
pub const AUTONOMY_ROWS_SQL: &str =
    "SELECT outcome, touched, touch_reason, first_error_code, site, from_mail
     FROM job_outcomes WHERE ended_at >= ?1";

/// One batch of old outcome rows (?1 = cutoff, ?2 = batch).
pub const PURGE_OUTCOMES_SQL: &str = "DELETE FROM job_outcomes WHERE id IN
     (SELECT id FROM job_outcomes WHERE ended_at < ?1 LIMIT ?2)";

/// The statuses of a job that has not ended (P11.0): discarding one of these
/// is an ending of its own. A COMPLETED, COMPLETED_MANUAL or CANCELLED job
/// already has the outcome row of its ending.
const NOT_ENDED_STATUSES: &[&str] =
    &["PENDING", "RUNNING", "REQUIRES_REVIEW", "MANUAL_DOWNLOAD", "AWAITING_APPROVAL", "FAILED"];

/// The calendar day of `at` in the server's local time, as the desk's
/// "today" counts it ([`timestamps::local_midnight`]).
fn local_day(at: chrono::DateTime<Utc>) -> String {
    at.with_timezone(&chrono::Local).format("%Y-%m-%d").to_string()
}

/// The site an outcome row may name: the registrable domain of a web link's
/// plain host, nothing else. The host is cut out first (no path, query,
/// fragment, `user:pass@` or `:port`), so no part of the address can reach
/// the row. An attachment's address (it holds a message id), an IP address or
/// anything that is not a dotted host name is `None`.
fn outcome_site(url: &str) -> Option<String> {
    let trimmed = url.trim();
    let scheme_end = trimmed.find("://")?;
    if !matches!(trimmed[..scheme_end].to_ascii_lowercase().as_str(), "http" | "https") {
        return None;
    }
    let rest = &trimmed[scheme_end + 3..];
    let authority = &rest[..rest.find(['/', '?', '#', '\\']).unwrap_or(rest.len())];
    let host_port = authority.rsplit('@').next()?;
    if host_port.starts_with('[') {
        return None; // an IPv6 literal
    }
    let host = host_port.split(':').next()?.trim_end_matches('.').to_ascii_lowercase();
    let plain = |h: &str| {
        h.contains('.')
            && h.split('.').all(|l| !l.is_empty() && l.chars().all(|c| c.is_ascii_alphanumeric() || c == '-'))
            && !h.split('.').all(|l| l.chars().all(|c| c.is_ascii_digit()))
    };
    if !plain(&host) {
        return None;
    }
    crate::urlnorm::registrable_domain(&format!("https://{host}/")).filter(|d| plain(d))
}

/// [`record_outcome`] that can never fail the ending it records (P11.0): it
/// runs inside a savepoint of the caller's transaction, and on any error the
/// savepoint is rolled back, a warning names the job and the outcome, and the
/// caller's transaction goes on to commit the ending exactly as without the
/// statistic. A delivery must never be undone by its own bookkeeping.
fn record_outcome_best_effort(conn: &rusqlite::Connection, id: i64, outcome: &str, ended_at: &str, discard: bool) {
    best_effort_outcome_write(conn, id, outcome, || record_outcome(conn, id, outcome, ended_at, discard));
}

/// Run `write` (a write to `job_outcomes` only) inside a savepoint; on error roll
/// it back and log a warning instead of failing the caller.
fn best_effort_outcome_write(conn: &rusqlite::Connection, id: i64, outcome: &str, write: impl FnOnce() -> Result<()>) {
    let result = conn.execute_batch("SAVEPOINT job_outcome").map_err(anyhow::Error::from).and_then(|()| {
        match write() {
            Ok(()) => conn.execute_batch("RELEASE job_outcome").map_err(anyhow::Error::from),
            Err(e) => {
                let _ = conn.execute_batch("ROLLBACK TO job_outcome; RELEASE job_outcome");
                Err(e)
            }
        }
    });
    if let Err(e) = result {
        warn!(job_id = id, outcome, "Autonomy outcome row not written; the job's ending stands: {e:#}");
    }
}

/// The one `job_outcomes` row of an ending of job `id` (P11.0), copied from
/// the job row as it is now. Call it through [`record_outcome_best_effort`] in
/// the caller's transaction, after its guarded write ended the row (or, for a
/// discard, before the DELETE). `discard` records the operator's discard as
/// the touch. Writes nothing for a job that is gone.
fn record_outcome(conn: &rusqlite::Connection, id: i64, outcome: &str, ended_at: &str, discard: bool) -> Result<()> {
    type Row = Option<(String, i64, Option<String>, Option<String>, Option<String>)>;
    let row: Row = conn
        .query_row(
            "SELECT url, human_touched, touch_reason, first_error_code, email_message_id FROM queue WHERE id = ?",
            params![id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
        )
        .optional()?;
    let Some((url, touched, reason, first_error, mail)) = row else {
        return Ok(());
    };
    let (touched, reason) = if discard { (true, Some("discard".to_string())) } else { (touched != 0, reason) };
    let from_mail = mail.is_some_and(|m| !m.trim().is_empty());
    let day = local_day(timestamps::parse(ended_at).unwrap_or_else(Utc::now));
    conn.execute(
        "INSERT INTO job_outcomes (job_id, ended_at, day, site, outcome, touched, touch_reason, first_error_code, from_mail)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)",
        params![id, ended_at, day, outcome_site(&url), outcome, touched, reason, first_error, from_mail],
    )?;
    Ok(())
}

/// What [`Repository::cancel_job`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CancelOutcome {
    Cancelled,
    /// The job is already delivering; the file cannot be stopped.
    TooLate,
    /// Not waiting or running (or no such job).
    NotCancellable,
}

/// What [`Repository::remove_job`] did (P18.12).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RemoveOutcome {
    /// Hidden (and cancelled when `was` waited or ran); `was` is the status before.
    Removed { was: JobStatus },
    /// The job is already delivering; nothing was changed.
    TooLate,
    /// Delivered, already removed, or no such job.
    NotRemovable,
}

/// What MCR's «Ολοκληρώθηκε» ([`Repository::mark_job_done`], P18.17) did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DoneOutcome {
    /// The job waited for a person (review, a manual download, a failure, an
    /// approval): recorded as put into Dalet by hand, COMPLETED_MANUAL, exactly
    /// as [`Repository::mark_completed_manually`] does. No undo.
    ManualDelivery { was: JobStatus },
    /// The job waited, ran or was cancelled: it is CANCELLED with `done_at`, and
    /// the system sends no file. [`Repository::unmark_job_done`] takes the mark back.
    Closed { was: JobStatus },
    /// The file is on its way to the watchfolder, or may already be there (a
    /// delivery whose result is unknown): nothing was changed.
    TooLate,
    /// Delivered, removed, already marked, or no such job: nothing was changed.
    NotMarkable,
}

/// The states of a job's copy into the Dalet folder («Ingest στο Dalet», P27.1).
/// Stable strings: the panels read them.
pub mod ingest_copy {
    pub const RUNNING: &str = "running";
    pub const FAILED: &str = "failed";
    pub const DONE: &str = "done";
    /// The ingest was taken back; the copy stays in the folder.
    pub const UNDONE: &str = "undone";
}

/// What a copy that failed leaves of its marker (P27.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CopyMarker<'a> {
    /// Nobody knows whether it landed: the marker stays.
    Keep,
    /// It did not land: back to the marker (path, size) an earlier copy left, if one did.
    Earlier(Option<(&'a str, Option<i64>)>),
}

/// One job's line for the desk that follows a running copy (P27.1).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IngestCopyState {
    pub id: i64,
    pub state: Option<String>,
    pub code: Option<String>,
    pub ingested: bool,
    pub file_path: Option<String>,
    /// Its path in the Dalet folder: where a `done` copy is.
    pub copy_to: Option<String>,
}

/// One job as MCR's «Έγινε ingest» (P18.28, `omni_broadcast::ingest`) reads it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IngestRow {
    pub status: String,
    /// The delivered file as recorded; `None` (or empty) when the system delivered none.
    pub file_path: Option<String>,
    pub delivered: bool,
    pub delivery_wait: bool,
    pub ingested: bool,
    /// The delivered path before the move; `None` when nothing was moved.
    pub ingest_from: Option<String>,
    /// A move under way, or one a crash cut short after the rename.
    pub ingest_to: Option<String>,
    /// When the current file was delivered (a re-download sets it anew);
    /// `None` when unset or unreadable.
    pub delivered_at: Option<DateTime<Utc>>,
    /// When the job was marked ingested; `None` when not marked or unreadable.
    pub ingested_at: Option<DateTime<Utc>>,
    /// The copy into the Dalet folder (P27.1, [`ingest_copy`]); `None`: none was asked.
    pub copy_state: Option<String>,
    /// Its final path there and its size, written right before its rename.
    pub copy_to: Option<String>,
    pub copy_bytes: Option<i64>,
    /// `copy_to` is of an earlier copy, kept while a confirmed second one is not
    /// yet at its own marker: a staging file there says nothing of the earlier one.
    pub copy_earlier: bool,
    /// When the copy landed, once it did (its undo does not change it); before that, the last change of `copy_state`.
    pub copy_at: Option<DateTime<Utc>>,
}

/// Another job's recorded file, as «Έγινε ingest» weighs which job owns a
/// path (P18.28b): the newer one. Times are `None` when unset or unreadable.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OtherJobFile {
    pub id: i64,
    pub file_path: String,
    pub delivered_at: Option<DateTime<Utc>>,
    pub ingested_at: Option<DateTime<Utc>>,
}

/// What MCR's «Αρχειοθέτηση» of one job ([`Repository::archive_job`], P18.17) did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JobArchiveOutcome {
    /// Hidden; status, lease and files untouched. `was` is its status.
    Archived { was: JobStatus },
    /// It waits, runs or waits for approval: nothing was changed.
    InWork,
    /// Already removed or archived, or no such job.
    NotArchivable,
}

/// A job [`Repository::archive_mail`] removed (P18.14), and its status before.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ArchivedJob {
    pub id: i64,
    pub was: JobStatus,
}

/// What the archive of one mail did to its jobs (P18.14).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MailArchive {
    /// Cancelled (when they waited or ran) and hidden; «Επαναφορά» restores them.
    pub removed: Vec<ArchivedJob>,
    /// Left alone: the file is on its way to the watchfolder.
    pub delivering: usize,
    /// Left alone: delivered (or otherwise not removable).
    pub finished: usize,
    /// Removed one by one before; left as they are.
    pub already_removed: usize,
}

/// What [`Repository::archive_mail`] did (P18.14).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ArchiveOutcome {
    Archived(MailArchive),
    /// Archived before; nothing was changed.
    AlreadyArchived,
    NoSuchMail,
}

/// What the desk advises for a mail (P22.1): the code stored with its dismissal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MailAdvice {
    pub code: String,
    pub sure: bool,
}

/// The mail rules a dismissal needs, which live with the parser (`omni_email::novideo`,
/// P22.1); called inside the dismissal's transaction, so none may use the repository.
pub struct DismissTools<'a> {
    /// The subject phrase an ignore rule would use; empty for none.
    pub phrase: fn(&str) -> String,
    /// The jobs the mails' records point at.
    pub referenced: fn(&[crate::models::InboxMailRow]) -> Vec<i64>,
    /// The advice for a mail with these jobs.
    pub advice: &'a MailAdvisor<'a>,
}

pub type MailAdvisor<'a> =
    dyn Fn(crate::models::InboxMailRow, Vec<crate::models::InboxJobRow>) -> Option<MailAdvice> + 'a;

/// What [`Repository::dismiss_advised_mails`] did (P22.1).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DismissedBatch {
    /// Each dismissed mail with what its archive did to its jobs.
    pub done: Vec<(String, MailArchive)>,
    /// Left as they are: no sure advice any more, archived before, or no such mail.
    pub skipped: Vec<String>,
}

/// [`Repository::request_mail_reprocess`] refused: MCR archived the mail
/// (P18.14). «Επαναφορά» first.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MailArchived(pub String);

impl std::fmt::Display for MailArchived {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "the mail {} is archived; restore it on the Email tab before it is read again", self.0)
    }
}

impl std::error::Error for MailArchived {}

/// Which mail [`Repository::archive_finished_mail`] looks at (P18.15).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct FinishedScope {
    /// Only mail received (or, with no received time, read) at or after this:
    /// the Email tab's window.
    pub since: Option<DateTime<Utc>>,
    /// Only mail whose last activity (received, read, or a change to one of
    /// its videos) was before this: the nightly run's start of today.
    pub active_before: Option<DateTime<Utc>>,
}

/// The finished mail of a [`FinishedScope`] (P18.15).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FinishedMail {
    /// Finished: archived by [`Repository::archive_finished_mail`], or would be.
    pub keys: Vec<String>,
    /// Not finished: a video still waits, runs, delivers or needs a person,
    /// or a re-read is asked for. Left as they are.
    pub kept_open: usize,
}

/// Whether a stored mail (its `parse_json`, `jobs_json`) still has links
/// waiting past the per-mail limit (P18.15): the Email tab's rule, which lives
/// with the parser (`omni_email::inbox::stored_links_wait_past_limit`).
pub type LinksWait = fn(Option<&str>, &str) -> bool;

/// What [`Repository::unarchive_mail`] did (P18.14).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UnarchiveOutcome {
    /// Listed again; `restored` are the jobs shown again.
    Unarchived { restored: Vec<i64> },
    NotArchived,
    NoSuchMail,
}

/// Which ready jobs a lease may take.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LeaseScope {
    /// Any job.
    Any,
    /// Jobs that download and encode nothing: an approved held video, or a
    /// finished video that waits for the watchfolder (P10.5, P11.2a).
    DeliverOnly,
    /// Only a finished video that waits for the watchfolder (P11.2a).
    WaitingOnly,
}

/// What the watchfolder holds at a RUNNING job's `delivering_to` marker, read
/// once at start-up (P1.22), and before a waiting video is delivered (P11.2a).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MarkerCheck {
    /// The delivered path was recorded for this attempt after the rename: delivered,
    /// whether or not the file is still in the watchfolder (no file check is made).
    Recorded { path: String },
    /// A file of exactly the recorded size: the rename happened.
    Delivered { path: String },
    /// Nothing there, and the folder answers: the rename did not happen (or Dalet took the file).
    Missing,
    /// A file is there, but not of the recorded size: not ours to claim.
    WrongSize { path: String, found: u64, expected: u64 },
    /// The folder cannot be read (an unreachable share): nobody knows.
    Unknown { path: String, reason: String },
}

/// What ended the run [`Repository::recover_if_delivered`] finishes; words its events.
#[derive(Debug, Clone, Copy)]
enum RecoveryCause {
    /// The daemon restarted (start-up recovery).
    Restart,
    /// The run holding the lease hit an internal error (a panic, P11.8).
    InternalError,
    /// The lease reaper found the lease expired (P17.6).
    LeaseExpired,
}

/// What start-up recovery did (P17.6): each row is recovered on its own, so one
/// row that cannot be written leaves the others recovered.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Recovery {
    /// This host's RUNNING rows found.
    pub found: usize,
    /// Rows put back in the queue (from scratch, or to wait for the watchfolder).
    pub requeued: usize,
    /// Rows finished as delivered.
    pub finished: usize,
    /// Rows sent to review: cut at delivery, their file not in the watchfolder
    /// (P17.68), or out of attempts or past the age limit (P25.7).
    pub reviewed: usize,
    /// Rows that changed while the watchfolder was asked (cancelled by MCR, or
    /// another marker written): nothing written, nothing to try again.
    pub skipped: usize,
    /// Rows that could not be recovered: job id and the reason; they stay RUNNING.
    pub failed: Vec<(i64, String)>,
}

/// What start-up recovery did with one row.
enum Recovered {
    Requeued,
    Finished,
    /// Sent to review: to check Dalet (P17.68), or not run again (P25.7).
    Review,
    /// The row changed while the watchfolder was asked: nothing written.
    Skipped,
}

/// A RUNNING row whose run was cut, as start-up recovery and the reaper read it
/// inside the transaction that writes it.
struct CutRun {
    marker: Option<(String, i64, bool)>,
    /// `delivery_wait` = 1: its finished video waits for the watchfolder.
    waiting: bool,
    attempts: i32,
    max_attempts: i32,
    /// MCR approved its held video: the run only delivers it.
    approved: bool,
    /// When its age starts: `retry_from`, else `created_at`; `None` when neither can be read.
    since: Option<DateTime<Utc>>,
}

/// Why a cut run does not go back to the queue on its own (P25.7).
enum NotAgain {
    Attempts,
    Age,
}

impl CutRun {
    /// The columns [`Self::from_row`] reads, in its order.
    const COLUMNS: &'static str = "delivering_to, delivering_bytes, delivering_recorded, delivery_wait = 1, attempts, max_attempts,
         EXISTS (SELECT 1 FROM held_outputs h WHERE h.job_id = queue.id AND h.decision = 'approved'), retry_from, created_at";

    fn from_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<Self> {
        Ok(Self {
            marker: marker_from_columns(r.get(0)?, r.get(1)?, r.get(2)?),
            waiting: r.get(3)?,
            attempts: r.get(4)?,
            max_attempts: r.get(5)?,
            approved: r.get(6)?,
            since: timestamps::parse_opt(r.get(7).ok().flatten()).or_else(|| timestamps::parse_opt(r.get(8).ok().flatten())),
        })
    }

    /// The one bound of an automatic run from scratch after a cut: attempts left, and
    /// younger than `max_age`, as the retry policy of a failed run counts it (an
    /// unreadable time is young). A finished video that only has to be delivered (it
    /// waits, or MCR approved it) has no age limit, but its attempts still count.
    fn not_again(&self, max_age: Duration) -> Option<NotAgain> {
        if self.attempts >= self.max_attempts {
            return Some(NotAgain::Attempts);
        }
        let any_age = self.waiting || self.approved;
        let old = self.since.is_some_and(|t| Utc::now() - t >= max_age);
        (old && !any_age).then_some(NotAgain::Age)
    }
}

/// What the reaper did with one expired row.
enum Reaped {
    Requeued,
    Review,
    Finished,
    /// The row changed while the watchfolder was asked: nothing written this tick.
    Skipped,
}

/// What [`Repository::settle_after_delivery_panic`] did with the job.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeliverySettled {
    /// The video is provably in the watchfolder: COMPLETED, as start-up recovery finishes it.
    Completed,
    /// Not provably delivered: REQUIRES_REVIEW with DELIVERY_UNCONFIRMED, never requeued.
    Review,
    /// The lease is no longer this worker's: nothing written.
    NotOurs,
}

/// How long start-up recovery (and the lease reaper) waits for the watchfolder to
/// say what is at a job's `delivering_to` path.
const MARKER_CHECK_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(15);

/// Run `f` on a thread and wait up to `timeout`; `None` when it has not finished
/// (the thread is left to end on its own).
fn run_with_timeout<T: Send + 'static>(timeout: std::time::Duration, f: impl FnOnce() -> T + Send + 'static) -> Option<T> {
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(f());
    });
    rx.recv_timeout(timeout).ok()
}

/// What is at `path` compared with the `expected` size (blocking file I/O).
fn inspect_marker_file(path: String, expected: u64) -> MarkerCheck {
    let found = match std::fs::metadata(&path) {
        Ok(m) if m.is_file() => Ok(m.len()),
        Ok(_) => Err(None),
        Err(e) => Err(Some(e)),
    };
    match found {
        Ok(len) if len == expected => MarkerCheck::Delivered { path },
        Ok(len) => MarkerCheck::WrongSize { path, found: len, expected },
        Err(None) => MarkerCheck::Missing,
        Err(Some(e)) => {
            // An unreachable share reads as "not found" on Windows, so a missing
            // file only counts when its folder answers. A per-journalist day
            // folder (P18.3) MCR emptied and removed answers through the
            // watchfolder above it: gone, not unreachable. So does a mail's folder
            // (P21.1) inside a day folder, with or without that day folder.
            let parent_ok = std::path::Path::new(&path).parent().is_some_and(folder_answers);
            if e.kind() == std::io::ErrorKind::NotFound && parent_ok {
                MarkerCheck::Missing
            } else {
                MarkerCheck::Unknown { path, reason: e.to_string() }
            }
        }
    }
}

/// Whether the folder of a missing delivered file answers (blocking): it is a
/// directory, or it is a mail folder (P21.1) and/or a day folder (P18.3) that
/// is not found while the first folder above them that exists is a directory.
/// Every level is checked by its name; never more than those two levels up.
fn folder_answers(dir: &std::path::Path) -> bool {
    let is_dir = |p: &std::path::Path| std::fs::metadata(p).map(|m| m.is_dir()).unwrap_or(false);
    let gone = |p: &std::path::Path| matches!(std::fs::metadata(p), Err(e) if e.kind() == std::io::ErrorKind::NotFound);
    let named = |p: &std::path::Path, test: fn(&str) -> bool| p.file_name().is_some_and(|n| test(&n.to_string_lossy()));
    if is_dir(dir) {
        return true;
    }
    let mut dir = dir;
    if named(dir, crate::slug::is_mail_folder_name) {
        let Some(day) = dir.parent().filter(|d| named(d, crate::slug::is_day_folder_name)) else {
            return false;
        };
        if !gone(dir) {
            return false;
        }
        if is_dir(day) {
            return true;
        }
        dir = day;
    }
    named(dir, crate::slug::is_day_folder_name) && gone(dir) && dir.parent().is_some_and(is_dir)
}

/// A marker from its columns (`delivering_to`, `delivering_bytes`,
/// `delivering_recorded`): path, size, and whether that path's delivery was recorded.
fn marker_from_columns(path: Option<String>, bytes: Option<i64>, recorded: Option<i64>) -> Option<(String, i64, bool)> {
    match (path, bytes) {
        (Some(p), Some(b)) if !p.is_empty() => Some((p, b, recorded == Some(1))),
        _ => None,
    }
}

/// The file name of a watchfolder path, for events (never the folder, which may be a UNC share).
fn marker_file_name(path: &str) -> String {
    std::path::Path::new(path)
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.to_string())
}

/// One job reached a final status (plan P6.5). Called after the commit of a
/// transition that really changed a row, never for a refused or no-op one.
fn count_finished(status: JobStatus) {
    metrics::counter!("omni_jobs_finished_total", "status" => status.as_str()).increment(1);
}

/// A stage that was just closed: the new `stage_timings_json` text, and what to
/// report to the metrics once the transaction has committed.
struct StageClose {
    json: String,
    stage: String,
    ms: i64,
}

impl StageClose {
    /// One `omni_stage_duration_seconds` sample (plan P6.5). The label is the
    /// stage's fixed name; a stored value that is not a known stage is not reported.
    fn observe(close: &Option<StageClose>) {
        let Some(c) = close else { return };
        let Some(stage) = JobStage::parse(&c.stage) else { return };
        metrics::histogram!("omni_stage_duration_seconds", "stage" => stage.as_str().to_ascii_lowercase())
            .record(c.ms as f64 / 1000.0);
    }

    fn json(close: &Option<StageClose>) -> Option<&str> {
        close.as_ref().map(|c| c.json.as_str())
    }
}

/// The stage clock of a leased job, as the new `stage_timings_json` text: the
/// existing object with the milliseconds since `stage_started_at` added to the
/// key of the current stage (repeats of a stage sum). `None` when there is
/// nothing to write: no such leased job, no start time, or no stage. Malformed
/// stored JSON starts a fresh object, since a stage change must not fail over
/// it. Negative elapsed time (a clock step) counts as 0.
fn stage_timings_for(
    conn: &rusqlite::Connection,
    guard: &str,
    args: impl rusqlite::Params,
    at: chrono::DateTime<Utc>,
) -> Result<Option<StageClose>> {
    let row: Option<(Option<String>, Option<String>, Option<String>)> = conn
        .query_row(
            &format!("SELECT stage, stage_started_at, stage_timings_json FROM queue WHERE {guard}"),
            args,
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?;
    let Some((Some(stage), Some(started), existing)) = row else {
        return Ok(None);
    };
    let Some(started) = timestamps::parse(&started) else {
        return Ok(None);
    };
    if stage.is_empty() {
        return Ok(None);
    }
    let ms = (at - started).num_milliseconds().max(0);
    let mut map = match existing.as_deref().map(serde_json::from_str::<serde_json::Value>) {
        Some(Ok(serde_json::Value::Object(m))) => m,
        _ => serde_json::Map::new(),
    };
    let prev = map.get(&stage).and_then(|v| v.as_i64()).unwrap_or(0).max(0);
    map.insert(stage.clone(), serde_json::Value::from(prev.saturating_add(ms)));
    Ok(Some(StageClose { json: serde_json::Value::Object(map).to_string(), stage, ms }))
}

/// What [`Repository::cancel_own_pending`] did. A job that is not the
/// caller's is `NotFound`, the same as one that does not exist.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OwnCancelOutcome {
    Cancelled,
    /// No such job, or it belongs to someone else.
    NotFound,
    /// The caller's own job, but no longer waiting.
    NotCancellable,
}

// The jobs that have the video `?1` (a normalised address), other than `?2`: by their link, or as
// the video they took from a post (`own_video`, P25.3). For `Repository::duplicate_of`, which says
// what they mean, and `Repository::twin_of_rerun`. `+status` keeps SQLite on the two address
// indexes: by the status index it would read every delivered job.
const ACTIVE_TWIN_SQL: &str = "SELECT id FROM queue
     WHERE (url_normalized = ?1 OR own_video = ?1) AND id <> ?2
       AND ((status IN ('PENDING','RUNNING')
             AND (?4 OR journalist = ?3 OR journalist = 'MCR' OR ?3 = 'MCR'))
            OR (status = 'AWAITING_APPROVAL' AND journalist = ?3))
     ORDER BY id ASC LIMIT 1";
const RECENT_TWIN_SQL: &str = "SELECT id FROM queue
     WHERE (url_normalized = ?1 OR own_video = ?1) AND id <> ?2
       AND (?5 OR journalist = ?3)
       AND +status IN ('COMPLETED','COMPLETED_MANUAL')
       AND COALESCE(completed_at, updated_at) >= ?4
     ORDER BY id DESC LIMIT 1";
const REVIEW_TWIN_SQL: &str = "SELECT id FROM queue
     WHERE (url_normalized = ?1 OR own_video = ?1) AND id <> ?2 AND +status = 'REQUIRES_REVIEW'
       AND (error_code = 'DELIVERY_UNCONFIRMED' OR delivering_to IS NOT NULL
            OR file_path IS NOT NULL OR delivered_at IS NOT NULL)
     ORDER BY id ASC LIMIT 1";

/// What [`Repository::claim_own_video`] answered.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Claim {
    /// The video is this job's.
    Taken,
    /// Another job already has it, by `enqueue`'s duplicate rules. Its id.
    Held { by: i64 },
    /// The job is no longer this worker's: nothing was looked at or written.
    NotOurs,
}

/// Which of `enqueue`'s duplicate rules another job matched, with its id.
enum Duplicate {
    Active(i64),
    Recent(i64),
}

impl Duplicate {
    fn job_id(&self) -> i64 {
        match self {
            Duplicate::Active(id) | Duplicate::Recent(id) => *id,
        }
    }
}

/// What an MCR action that runs a job again did (P17.63): «Δοκιμή ξανά»,
/// «Χρήση αυτού του συνδέσμου» or «Νέα λήψη».
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunAgain {
    /// The job is PENDING for a clean new run.
    Queued,
    /// The job is not in a state the action applies to: nothing changed.
    NotAllowed,
    /// Another job already has the link under `second_chance`'s duplicate
    /// rules (queued, running, waiting for approval, or delivered recently for
    /// any journalist), or a review row whose file may already be in Dalet:
    /// nothing changed. Its id.
    Twin(i64),
}

/// What the repair ladder in shadow mode would have fixed (P11.9).
#[derive(Debug, Clone, Default, PartialEq, serde::Serialize)]
pub struct ShadowSummary {
    /// Shadow runs of the ladder.
    pub runs: i64,
    /// Runs that verified a video they would have used.
    pub would_fix: i64,
    /// Jobs with at least one such run.
    pub jobs: i64,
    /// Per site, the most would-have-fixed first.
    pub sites: Vec<ShadowSite>,
    /// The latest would-have-fixed runs, newest first (at most 10).
    pub latest: Vec<ShadowJob>,
}

/// One site's shadow runs (P11.9).
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct ShadowSite {
    /// The registrable domain; empty when the run recorded none.
    pub domain: String,
    pub runs: i64,
    pub would_fix: i64,
    pub jobs: i64,
}

/// A job the ladder would have fixed (P11.9).
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct ShadowJob {
    pub job_id: i64,
    pub slug: String,
    pub domain: String,
    pub at: Option<DateTime<Utc>>,
    /// The job's status now (`REQUIRES_REVIEW`, `COMPLETED_MANUAL`, ...).
    pub status: String,
}

/// A job in review behind a login wall (P11.12). The link is for grouping by
/// site only and is never sent to a client.
#[derive(Debug, Clone, PartialEq)]
pub struct LoginWallJob {
    pub id: i64,
    pub slug: String,
    pub url: String,
    pub created_at: Option<DateTime<Utc>>,
}

/// The one rule for whether the desk may choose what of a long video is made
/// (P23.3), over a `queue` row: it waits for the choice, or it ended without a
/// delivery after one. Never while a file of this run may be in Dalet, waits
/// for the watchfolder, or is held for approval.
const CAN_CHOOSE_PIECE: &str = "(
    (clip_state = 'wait' AND status = 'REQUIRES_REVIEW')
    OR (clip_state IN ('cut','whole') AND status IN ('REQUIRES_REVIEW','FAILED','CANCELLED')))
  AND done_at IS NULL AND removed_at IS NULL AND lease_owner IS NULL
  AND file_path IS NULL AND delivered_at IS NULL AND delivering_to IS NULL
  AND COALESCE(delivery_wait, 0) = 0 AND COALESCE(error_code, '') <> 'DELIVERY_UNCONFIRMED'
  AND NOT EXISTS (SELECT 1 FROM held_outputs h
                  WHERE h.job_id = queue.id AND (h.decision IS NULL OR h.decision = 'approved'))";

/// What the desk's cards need beyond the job rows, for one page (P14.6,
/// [`Repository::desk_extras`]).
#[derive(Debug, Default)]
pub struct DeskExtras {
    /// Undecided held videos, by job.
    pub held: HashMap<i64, HeldOutput>,
    /// The latest attempt that ended held, of each job awaiting approval.
    pub held_attempts: HashMap<i64, RepairAttempt>,
    /// The latest attempt of each completed job.
    pub attempts: HashMap<i64, RepairAttempt>,
    /// Recipe origins, by recipe id.
    pub origins: HashMap<i64, String>,
    /// MCR approvals of a recipe on a site.
    pub approvals: HashMap<(i64, String), i64>,
    /// The jobs whose choice of a piece is open (P23.3).
    pub can_choose_piece: std::collections::HashSet<i64>,
    /// Where the archive kept each job's source, as [`Repository::archived_source`] gives it (P23.4).
    pub archived: HashMap<i64, String>,
    /// The completed jobs whose video an unnamed player gave without approval (P28.2).
    pub players: HashMap<i64, PlayerDelivery>,
}

/// A video that an unnamed player gave and nobody approved before its delivery (P28.2).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlayerDelivery {
    pub host: String,
    /// MCR called it a wrong video.
    pub wrong_video: bool,
    /// MCR's last decision on the player's host is an approval.
    pub approved: bool,
}

impl DeskExtras {
    /// The approvals of `recipe_id` on `domain`, 0 when none are recorded.
    pub fn approvals_of(&self, recipe_id: Option<i64>, domain: Option<&str>) -> i64 {
        match (recipe_id, domain) {
            (Some(id), Some(d)) => self.approvals.get(&(id, d.to_string())).copied().unwrap_or(0),
            _ => 0,
        }
    }
}

/// Copy `conn`'s whole database into a new file `dest` with SQLite's online
/// backup API: one consistent snapshot (a read transaction), including what is
/// still in the WAL, written as one self-contained file (journal_mode DELETE).
/// An existing `dest` is replaced. Leaves `conn` with no open transaction.
/// Blocking.
///
/// Shared by the nightly backup ([`Repository::backup_database_with`]) and the
/// pre-migration backup (P17.11), which runs on the migration connection: a
/// read left open there would make the migration's own transaction fail, so
/// that case is an error here, never a silent success.
pub(crate) fn copy_database(conn: &rusqlite::Connection, dest: &Path, during_copy: &mut dyn FnMut()) -> Result<()> {
    match std::fs::remove_file(dest) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e).with_context(|| format!("could not replace {dest:?}")),
    }
    let mut copy = rusqlite::Connection::open(dest).with_context(|| format!("could not create {dest:?}"))?;
    // The snapshot: a read transaction the backup step then uses as its own.
    // Under WAL it neither blocks another process's writer nor waits for it.
    conn.execute_batch("BEGIN DEFERRED").context("could not start the backup's read")?;
    let snapshot = conn
        .query_row("SELECT COUNT(*) FROM sqlite_master", [], |r| r.get::<_, i64>(0))
        .context("could not start the backup's read");
    if let Err(e) = snapshot {
        let _ = conn.execute_batch("ROLLBACK");
        ensure_read_ended(conn)?;
        return Err(e);
    }
    during_copy();
    let copied = copy_pages(conn, &mut copy);
    let _ = conn.execute_batch("ROLLBACK");
    ensure_read_ended(conn)?;
    copied?;
    // The copy carries the live file's WAL flag: one self-contained file
    // instead, so no `-wal`/`-shm` is left beside it (restoring it, the
    // daemon turns WAL on again). Set on the copy only, never on `conn`.
    copy.query_row("PRAGMA journal_mode = DELETE", [], |r| r.get::<_, String>(0))
        .context("could not finish the backup file")?;
    copy.close().map_err(|(_, e)| e).context("could not close the backup file")?;
    Ok(())
}

/// After the backup's `ROLLBACK`: `conn` must be back in autocommit.
fn ensure_read_ended(conn: &rusqlite::Connection) -> Result<()> {
    anyhow::ensure!(conn.is_autocommit(), "the backup's read could not be ended");
    Ok(())
}

/// Every page of `conn`'s database into `copy`, in one backup step.
fn copy_pages(conn: &rusqlite::Connection, copy: &mut rusqlite::Connection) -> Result<()> {
    {
        use rusqlite::backup::StepResult;
        let backup = rusqlite::backup::Backup::new(conn, copy).context("could not start the backup")?;
        // -1: every page in one step. Busy or locked (another process holds
        // the database): try again for up to a minute, then fail.
        let mut waits = 0;
        loop {
            match backup.step(-1).context("the backup did not complete")? {
                StepResult::Done => break,
                StepResult::More => {}
                StepResult::Busy | StepResult::Locked if waits < 240 => {
                    waits += 1;
                    std::thread::sleep(std::time::Duration::from_millis(250));
                }
                other => anyhow::bail!("the backup could not get the database: {other:?}"),
            }
        }
    }
    Ok(())
}

/// The SQL functions every pooled connection has (P14.8c):
/// `omni_normalize(url)` is [`crate::urlnorm::normalize`], so a statement that
/// brings a row back to the queue writes its dedup key by today's rules in the
/// same UPDATE (`url_normalized = omni_normalize(url)`). NULL stays NULL.
fn register_sql_functions(c: &rusqlite::Connection) -> rusqlite::Result<()> {
    use rusqlite::functions::FunctionFlags;
    c.create_scalar_function(
        "omni_normalize",
        1,
        FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC,
        |ctx| Ok(ctx.get::<Option<String>>(0)?.map(|url| crate::urlnorm::normalize(&url))),
    )
}

/// The columns [`attempt_from_row`] reads, in its order.
const ATTEMPT_COLUMNS: &str = "id, job_id, started_at, finished_at, mode, rung, outcome, recipe_hash, recipe_id, domain,
    llm_calls, tokens_in, tokens_out, candidates_json, next_index, duration_ms,
    held_url, mcr_decision, image_distance, image_frame_secs, image_host, expected_secs";

fn attempt_from_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<RepairAttempt> {
    Ok(RepairAttempt {
        id: r.get(0)?,
        job_id: r.get(1)?,
        started_at: timestamps::parse(&r.get::<_, String>(2)?),
        finished_at: timestamps::parse_opt(r.get(3)?),
        mode: r.get(4)?,
        rung: r.get(5)?,
        outcome: r.get(6)?,
        recipe_hash: r.get(7)?,
        recipe_id: r.get(8)?,
        domain: r.get(9)?,
        llm_calls: r.get(10)?,
        tokens_in: r.get(11)?,
        tokens_out: r.get(12)?,
        candidates_json: r.get(13)?,
        next_index: r.get(14)?,
        duration_ms: r.get(15)?,
        held_url: r.get(16)?,
        mcr_decision: r.get(17)?,
        image_distance: r.get(18)?,
        image_frame_secs: r.get(19)?,
        image_host: r.get(20)?,
        expected_secs: r.get(21)?,
    })
}

/// A job that waits for a person (P11.14), and since when.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WaitingForPerson {
    pub id: i64,
    pub slug: String,
    /// `REQUIRES_REVIEW`, `MANUAL_DOWNLOAD` or `AWAITING_APPROVAL`.
    pub status: String,
    pub since: DateTime<Utc>,
}

/// A link's title as it is kept in `queue.source_title` (P23.2): one line, at
/// most 200 characters, never empty.
fn kept_source_title(title: &str) -> Option<String> {
    let line = title.split_whitespace().collect::<Vec<_>>().join(" ");
    Some(line.chars().take(200).collect::<String>()).filter(|t| !t.is_empty())
}

#[derive(Clone)]
pub struct Repository {
    pool: Arc<Pool<SqliteConnectionManager>>,
    /// Used for the pre-migration backup; `None` for in-memory test databases.
    db_path: Option<Arc<Path>>,
    /// Live-update bus; `None` in tests and tools that nobody watches.
    events: Option<crate::events::EventBus>,
    /// The log redactor: every cookie jar read joins it, so a jar written by
    /// another process (the sign-in command) is redacted from its first use.
    redactions: Option<crate::logging::Redactions>,
    /// How old (from `retry_from`, else `created_at`) a job in review may be and still get
    /// a second chance (P11.5, `retry.second_chance_window_mins`, clamped).
    second_chance_window: Duration,
    /// A cut run of a job older than this (from `retry_from`, else `created_at`) is not
    /// put back in the queue (P25.7, `retry.max_age_mins`, clamped).
    retry_max_age: Duration,
}

/// `retry.max_age_mins` as the engine reads it for a failed run: 30..=360 minutes.
fn retry_max_age(retry: &crate::config::RetryConfig) -> Duration {
    Duration::minutes(retry.max_age_mins.clamp(30, 360))
}

impl Repository {
    pub fn new<P: AsRef<Path>>(db_path: P) -> Result<Self> {
        let path = db_path.as_ref();
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("Failed creating directory for DB {:?}", parent))?;
        }

        let manager = SqliteConnectionManager::file(path).with_init(|c| {
            c.execute_batch(migrations::PER_CONNECTION_PRAGMAS)?;
            register_sql_functions(c)
        });
        let pool = Pool::builder()
            .max_size(16)
            .build(manager)
            .with_context(|| format!("Failed creating SQLite connection pool for {:?}", path))?;

        let repo = Self {
            pool: Arc::new(pool),
            db_path: Some(Arc::from(path.to_path_buf())),
            events: None,
            redactions: None,
            second_chance_window: crate::second_chance::window(crate::second_chance::DEFAULT_WINDOW_MINS),
            retry_max_age: retry_max_age(&crate::config::RetryConfig::default()),
        };
        repo.run_migrations()?;
        Ok(repo)
    }

    /// Announce job changes on `bus` after they are written (P1.10).
    pub fn with_events(mut self, bus: crate::events::EventBus) -> Self {
        self.events = Some(bus);
        self
    }

    /// Register the values of every cookie jar this repository opens with `r`.
    pub fn with_cookie_redactions(mut self, r: crate::logging::Redactions) -> Self {
        self.redactions = Some(r);
        self
    }

    /// Keep `values` out of every log line while the returned guard lives
    /// (P11.15a2, P11.15a4: the keys of a file-locker share's direct address,
    /// for the length of its run). `None` without a redactor.
    #[must_use = "the values are redacted only while the guard lives"]
    pub fn redact_in_logs(&self, values: Vec<String>) -> Option<crate::logging::TemporaryRedaction> {
        self.redactions.as_ref().map(|r| r.add_temporary(values))
    }

    /// The second-chance window (P11.5) from the `retry` config, read through
    /// [`crate::second_chance::window_for`]: 30..=360 minutes, and never longer
    /// than `retry.max_age_mins`.
    pub fn with_second_chance_window(mut self, retry: &crate::config::RetryConfig) -> Self {
        self.second_chance_window = crate::second_chance::window_for(retry);
        self
    }

    /// The age limit of a cut run (P25.7) from the `retry` config: the limit the
    /// engine has for a failed one, 30..=360 minutes.
    pub fn with_retry_max_age(mut self, retry: &crate::config::RetryConfig) -> Self {
        self.retry_max_age = retry_max_age(retry);
        self
    }

    /// Bring the stored dedup keys (`queue.url_normalized`) up to
    /// [`crate::urlnorm::NORMALIZE_VERSION`] (P14.8b, P14.8c). Does nothing when
    /// the version stored in `app_meta` is current. Otherwise EVERY row gets
    /// `normalize(url)` again, whatever its status and age: a finished row can be
    /// brought back to the queue (re-download, retry), and its old key would let
    /// the same link in twice. In batches of [`RENORMALIZE_BATCH`] rows by id,
    /// each read and written in one transaction; a row whose `url` changed in
    /// between is left to the statement that changed it (which writes its key,
    /// `omni_normalize`). The version is stored last, so a stop half-way does
    /// the rest at the next start. Returns how many keys changed.
    pub fn renormalize_if_needed(conn: &mut rusqlite::Connection) -> Result<usize> {
        let stored: Option<String> = conn
            .query_row("SELECT value FROM app_meta WHERE key = 'url_normalize_version'", [], |r| r.get(0))
            .optional()?;
        let stored = stored.and_then(|v| v.trim().parse::<i64>().ok()).unwrap_or(1);
        if stored == crate::urlnorm::NORMALIZE_VERSION {
            return Ok(0);
        }
        let mut changed = 0;
        let mut after: i64 = i64::MIN;
        loop {
            let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
            type Keys = (i64, String, Option<String>, Option<String>);
            let batch: Vec<Keys> = {
                let mut stmt = tx.prepare("SELECT id, url, url_normalized, own_video FROM queue WHERE id > ? ORDER BY id LIMIT ?")?;
                let rows = stmt.query_map(params![after, RENORMALIZE_BATCH as i64], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?;
                rows.collect::<rusqlite::Result<Vec<_>>>()?
            };
            let Some(last) = batch.last().map(|(id, ..)| *id) else {
                tx.commit()?;
                break;
            };
            for (id, url, old, own) in &batch {
                let key = crate::urlnorm::normalize(url);
                if old.as_deref() != Some(key.as_str()) {
                    changed += tx.execute("UPDATE queue SET url_normalized = ? WHERE id = ? AND url = ?", params![key, id, url])?;
                }
                // The video taken from a post (P25.3) is compared with these keys.
                if let Some(own) = own {
                    let key = crate::urlnorm::normalize(own);
                    if *own != key {
                        changed += tx.execute("UPDATE queue SET own_video = ? WHERE id = ? AND own_video = ?", params![key, id, own])?;
                    }
                }
            }
            tx.commit()?;
            after = last;
        }
        conn.execute(
            "INSERT INTO app_meta (key, value) VALUES ('url_normalize_version', ?)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![crate::urlnorm::NORMALIZE_VERSION.to_string()],
        )?;
        if changed > 0 {
            info!("Dedup keys: {changed} brought up to normalization version {}", crate::urlnorm::NORMALIZE_VERSION);
        }
        Ok(changed)
    }

    /// The window the second-chance triggers use (P11.5).
    pub fn second_chance_window(&self) -> Duration {
        self.second_chance_window
    }

    fn run_migrations(&self) -> Result<()> {
        let mut conn = self.pool.get()?;

        conn.execute_batch(migrations::DATABASE_PRAGMAS)?;
        let before = migrations::current_version(&conn)?;
        migrations::apply(&mut conn, self.db_path.as_deref())
            .context("Schema migration failed; refusing to start against a half-migrated database")?;
        // Before the first write to the stored rows by another SQLite version (P24.2).
        migrations::back_up_for_new_sqlite(&conn, self.db_path.as_deref(), before);
        // The dedup keys of the rows a duplicate check can still meet, made again
        // when the normalization rules changed (P14.8b): a link sent before an
        // upgrade and again after it must still be one job.
        Self::renormalize_if_needed(&mut conn).context("Could not bring the stored dedup keys up to date")?;

        // No default admin is seeded (plan P2.4, defect W-04).
        //
        // The old code created `admin@newsroom.local / admin123` on every
        // database that had no admin — including production. Published
        // credentials on a box that can repoint the playout watchfolder is not
        // a convenience, it is a back door, and nothing ever removed it.
        //
        // First run is instead the daemon's `Admin` / `Admin` account on a brand-new
        // database (`ensure_default_admin`), which signs in only from this machine
        // and is replaced by the setup wizard (P13.3: there is no /setup page).
        let admin_count: i64 = conn.query_row(
            "SELECT COUNT(*) FROM users WHERE role = 'admin' AND is_active = 1",
            [],
            |r| r.get(0),
        )?;
        if admin_count == 0 {
            warn!(
                "No active administrator account exists yet. A new installation gets the \
                 first-run account when the service starts; otherwise reactivate one with \
                 `omni-ingest admin activate <login>`, or create one with \
                 `omni-ingest admin create-admin <login>`. Until then the panels cannot be administered."
            );
        }

        self.seed_journalists_from_file(&conn)?;
        self.seed_taxonomy_from_file(&conn)?;

        Ok(())
    }

    /// Seed the journalist roster from `data/journalists.seed.json`, if present
    /// and the table is empty.
    ///
    /// The roster is real newsroom staff -- names and work addresses -- so it
    /// lives in a deployment data file, not in source control. Ship
    /// `data/journalists.seed.example.json` as the shape and let each station
    /// provide its own. A missing file is normal: the admin panel is the
    /// primary way to manage the roster, and `MCR` is always present as the
    /// fallback for unresolved journalists.
    fn seed_journalists_from_file(&self, conn: &rusqlite::Connection) -> Result<()> {
        let existing: i64 = conn.query_row("SELECT COUNT(*) FROM journalists", [], |r| r.get(0))?;
        if existing > 0 {
            return Ok(());
        }

        // MCR is structural, not staff: the parser assigns it whenever it
        // cannot resolve a journalist, and delivery uses it as a folder name.
        conn.execute(
            "INSERT INTO journalists (surname, full_name, emails) VALUES ('MCR', 'Master Control Room', '[]')",
            [],
        )?;

        let seed_file = match self.db_path.as_deref().and_then(|p| p.parent()) {
            Some(dir) => dir.join("journalists.seed.json"),
            None => return Ok(()),
        };
        let raw = match std::fs::read_to_string(&seed_file) {
            Ok(raw) => raw,
            Err(_) => {
                info!(
                    "No journalist roster at {:?}; add journalists in Admin -> Journalists",
                    seed_file
                );
                return Ok(());
            }
        };

        #[derive(serde::Deserialize)]
        struct SeedJournalist {
            surname: String,
            #[serde(default)]
            full_name: String,
            #[serde(default)]
            emails: Vec<String>,
            #[serde(default)]
            default_priority: i32,
            #[serde(default)]
            aliases: Vec<String>,
        }

        let roster: Vec<SeedJournalist> = serde_json::from_str(&raw)
            .with_context(|| format!("Failed parsing journalist roster {:?}", seed_file))?;

        let mut seeded = 0usize;
        for j in roster {
            let surname = j.surname.trim().to_uppercase();
            if surname.is_empty() || surname == "MCR" {
                continue;
            }
            let emails_json = serde_json::to_string(&j.emails).unwrap_or_else(|_| "[]".into());
            let full_name = if j.full_name.is_empty() {
                surname.clone()
            } else {
                j.full_name
            };
            let aliases_json = serde_json::to_string(&j.aliases).unwrap_or_else(|_| "[]".into());
            conn.execute(
                "INSERT OR IGNORE INTO journalists (surname, full_name, emails, default_priority, aliases)
                 VALUES (?, ?, ?, ?, ?)",
                params![surname, full_name, emails_json, j.default_priority, aliases_json],
            )?;
            seeded += 1;
        }
        info!("Seeded {seeded} journalists from {:?}", seed_file);
        Ok(())
    }

    // ==========================================
    // Job Queue Operations
    // ==========================================

    /// Convenience wrapper around [`Repository::enqueue`], used by tests only.
    ///
    /// It routes through `enqueue`, so rows created this way still get a
    /// `url_normalized` dedup key and the journalist's priority floor.
    ///
    /// Returns the job id, which for a duplicate is the *existing* job's id.
    /// Callers that need to tell the difference use `enqueue` directly.
    #[cfg(any(test, feature = "test-support"))]
    pub fn add_job(
        &self,
        url: &str,
        slug: &str,
        journalist: &str,
        keyword: &str,
        index_str: &str,
        priority: i32,
        status: JobStatus,
        submitted_by: Option<i64>,
        notes: Option<&str>,
        email_source: Option<&str>,
    ) -> Result<i64> {
        let job = NewJob {
            url: url.to_string(),
            slug: slug.to_string(),
            journalist: journalist.to_string(),
            keyword: keyword.to_string(),
            index_str: index_str.to_string(),
            priority,
            status,
            submitted_by_user_id: submitted_by,
            notes: notes.map(str::to_string),
            email_source: email_source.map(str::to_string),
            email_message_id: None,
            extraction_method: None,
            group_code: None,
            max_videos: None,
            parent_job_id: None,
            queued_by_operator: false,
            mail_subject: None,
            mail_day: None,
            keyword_source: None,
            source_title: None,
        };
        Ok(self.enqueue(&job, DEFAULT_DEDUP_WINDOW_HOURS)?.job_id())
    }

    /// The duplicate rules of [`Self::enqueue`] (plan P1.1), shared with
    /// [`Self::second_chance`] (P11.5) so the two cannot drift: another job with
    /// the link `normalized`, or that took it from a post (P25.3), that is queued or
    /// running, or waits for MCR's approval, for this same journalist (`Active`); or one
    /// delivered for this journalist inside `dedup_window_hours` (`Recent`; a zero window has none).
    /// `except` is left out of both (the job being re-queued). With
    /// `any_journalist_for_completed`, a delivery for any journalist counts as
    /// `Recent` and a job queued or running for any journalist as `Active` (a
    /// second chance must not deliver a video MCR already delivered under
    /// another name); `enqueue` passes `false`. With `false`, another
    /// journalist's job never blocks (P18.18, owner 2026-12-11: each journalist
    /// gets the video in their own folder under their own name), except that a
    /// queued or running job blocks as before when either side is the `MCR`
    /// placeholder of an unresolved mail, whose journalist is not known.
    fn duplicate_of(
        conn: &rusqlite::Connection,
        normalized: &str,
        journalist: &str,
        dedup_window_hours: i64,
        except: Option<i64>,
        any_journalist_for_completed: bool,
    ) -> Result<Option<Duplicate>> {
        let journalist = journalist.to_uppercase();
        let except = except.unwrap_or(-1);
        // Already queued or running, or finished and waiting for MCR's approval
        // for this same journalist (a re-sent link must not deliver the story
        // twice; another journalist needs their own slug, as with the
        // completed-job rule below)?
        let active: Option<i64> = conn
            .query_row(
                ACTIVE_TWIN_SQL,
                params![normalized, except, journalist, any_journalist_for_completed],
                |r| r.get(0),
            )
            .optional()?;
        if let Some(id) = active {
            return Ok(Some(Duplicate::Active(id)));
        }
        // Recently delivered for this same journalist? A zero window means
        // nothing counts as recent: without this, a job completed in the same
        // millisecond as the cutoff still matched `>=` (P1.19 exposed it).
        if dedup_window_hours <= 0 {
            return Ok(None);
        }
        let cutoff = timestamps::format(Utc::now() - Duration::hours(dedup_window_hours));
        let recent: Option<i64> = conn
            .query_row(
                RECENT_TWIN_SQL,
                params![normalized, except, journalist, cutoff, any_journalist_for_completed],
                |r| r.get(0),
            )
            .optional()?;
        Ok(recent.map(Duplicate::Recent))
    }

    /// The twin of job `id` as its row now stands (P17.63): call it inside the
    /// transaction that has just made the row PENDING again, after its link
    /// and key were written. The rules are `second_chance`'s (`duplicate_of`
    /// with a delivery for any journalist counting), the job itself left out.
    fn twin_of_rerun(conn: &rusqlite::Connection, id: i64) -> Result<Option<i64>> {
        let row: Option<(Option<String>, String)> = conn
            .query_row("SELECT url_normalized, journalist FROM queue WHERE id = ?", params![id], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })
            .optional()?;
        let Some((Some(normalized), journalist)) = row else {
            return Ok(None);
        };
        for key in std::iter::once(normalized).chain(Self::decided_own_video(conn, id)?) {
            if let Some(twin) = Self::duplicate_of(conn, &key, &journalist, DEFAULT_DEDUP_WINDOW_HOURS, Some(id), true)? {
                return Ok(Some(twin.job_id()));
            }
            // Also a review row whose file may already be in Dalet: a delivery cut and sent to
            // "check Dalet" (P17.68), a marker kept, or a delivered file or time recorded (the
            // columns `second_chance` reads as "may be on air already"). Ordinary review rows
            // are not twins. MCR-only: `enqueue` and `second_chance` keep their rules.
            let review: Option<i64> = conn.query_row(REVIEW_TWIN_SQL, params![key, id], |r| r.get(0)).optional()?;
            if review.is_some() {
                return Ok(review);
            }
        }
        Ok(None)
    }

    /// The video job `id` took from a post, when the desk has chosen what of it goes to
    /// Dalet (P23.3): the next run may make it from the file kept for that, without
    /// asking for it again ([`Self::claim_own_video`]). Any other run asks.
    fn decided_own_video(conn: &rusqlite::Connection, id: i64) -> Result<Option<String>> {
        Ok(conn
            .query_row("SELECT own_video FROM queue WHERE id = ? AND clip_state IN ('cut','whole')", params![id], |r| r.get(0))
            .optional()?
            .flatten())
    }

    /// Job `job_id`, sent as a post that holds several videos, takes the video `key` (its
    /// normalised address) as its own (P25.3), unless another job already has it by the
    /// rules of [`Self::enqueue`], which from now on counts the video as this job's. One
    /// immediate transaction, so of two jobs that ask at once one gets it. Asked again for
    /// the same video it answers the same; for another one, the job then has that one.
    pub fn claim_own_video(&self, job_id: i64, owner: &str, key: &str, dedup_window_hours: i64) -> Result<Claim> {
        let mut conn = self.pool.get()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let journalist: Option<String> = tx
            .query_row(
                "SELECT journalist FROM queue WHERE id = ? AND lease_owner = ? AND status = 'RUNNING'",
                params![job_id, owner],
                |r| r.get(0),
            )
            .optional()?;
        let Some(journalist) = journalist else {
            return Ok(Claim::NotOurs);
        };
        if let Some(twin) = Self::duplicate_of(&tx, key, &journalist, dedup_window_hours, Some(job_id), false)? {
            return Ok(Claim::Held { by: twin.job_id() });
        }
        let n = tx.execute(
            "UPDATE queue SET own_video = ?, updated_at = ? WHERE id = ? AND lease_owner = ? AND status = 'RUNNING'",
            params![key, timestamps::now_string(), job_id, owner],
        )?;
        tx.commit()?;
        Ok(if n == 1 { Claim::Taken } else { Claim::NotOurs })
    }

    /// The video job `job_id` took from the post it was sent as ([`Self::claim_own_video`]).
    pub fn own_video(&self, job_id: i64) -> Result<Option<String>> {
        let conn = self.pool.get()?;
        Ok(conn.query_row("SELECT own_video FROM queue WHERE id = ?", params![job_id], |r| r.get(0)).optional()?.flatten())
    }

    /// Queue a job, deduplicating by normalized URL (plan P1.1, defect D-10).
    ///
    /// Three outcomes rather than an error, because "we already have this" is a
    /// normal thing for a newsroom to do -- two journalists forward the same
    /// story, or an email is re-sent after a correction:
    ///
    /// * an active job with the same normalized URL for the same journalist ->
    ///   `DuplicateActive`; queuing it again would put two identical files in
    ///   their folder.
    /// * the same URL completed for the same journalist inside
    ///   `dedup_window_hours` -> `DuplicateRecent`; the reply tells them it is
    ///   already delivered.
    /// * otherwise a new job.
    ///
    /// A *different* journalist queuing the same URL is deliberately not a
    /// duplicate, whatever the first job's state (P18.18, owner 2026-12-11):
    /// they need their own slug in their own folder. Their job is marked
    /// `same_video_as` the earliest other journalist's job for that URL inside
    /// the window, and runs as any other. See [`Self::duplicate_of`] for the
    /// `MCR` placeholder.
    ///
    /// Priority is raised to the journalist's default if that is higher
    /// (defect D-20 -- `journalists.default_priority` was never applied).
    pub fn enqueue(&self, job: &NewJob, dedup_window_hours: i64) -> Result<Enqueued> {
        self.enqueue_with(job, dedup_window_hours, false)
    }

    /// [`Self::enqueue`] for a job the system makes again on its own from a mail
    /// it re-reads automatically (P11.11b): a link delivered recently under *any*
    /// journalist is a duplicate, as for a second chance. MCR may have queued the
    /// failed mail's link by hand under the right name while the mail itself
    /// went to the `MCR` placeholder; a second job would be a second MXF on air.
    pub fn enqueue_automatic(&self, job: &NewJob, dedup_window_hours: i64) -> Result<Enqueued> {
        self.enqueue_with(job, dedup_window_hours, true)
    }

    fn enqueue_with(&self, job: &NewJob, dedup_window_hours: i64, any_journalist_for_completed: bool) -> Result<Enqueued> {
        let normalized = crate::urlnorm::normalize(&job.url);
        let mut conn = self.pool.get()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;

        match Self::duplicate_of(&tx, &normalized, &job.journalist, dedup_window_hours, None, any_journalist_for_completed)? {
            Some(Duplicate::Active(existing_id)) => {
                tx.commit()?;
                self.log_audit(
                    "INFO",
                    "QUEUE",
                    &format!("Duplicate of active job #{existing_id} ignored ({})", crate::urlnorm::site_for_log(&job.url)),
                )?;
                return Ok(Enqueued::DuplicateActive { existing_id });
            }
            Some(Duplicate::Recent(existing_id)) => {
                tx.commit()?;
                self.log_audit(
                    "INFO",
                    "QUEUE",
                    &format!("Duplicate of recently completed job #{existing_id} ({})", crate::urlnorm::site_for_log(&job.url)),
                )?;
                return Ok(Enqueued::DuplicateRecent { existing_id });
            }
            None => {}
        }

        let journalist = job.journalist.to_uppercase();
        let default_priority: i32 = tx
            .query_row(
                "SELECT default_priority FROM journalists WHERE surname = ?",
                params![journalist],
                |r| r.get(0),
            )
            .optional()?
            .unwrap_or(0);
        let priority = job.priority.max(default_priority);

        // The same video queued for another journalist inside the window (P18.18): the
        // earliest such job, never a removed one; the `MCR` placeholder is nobody known.
        let same_video_as: Option<i64> = if dedup_window_hours > 0 && journalist != "MCR" {
            let cutoff = timestamps::format(Utc::now() - Duration::hours(dedup_window_hours));
            tx.query_row(
                "SELECT MIN(id) FROM queue
                 WHERE url_normalized = ?1 AND journalist <> ?2 AND journalist <> 'MCR'
                   AND removed_at IS NULL AND created_at >= ?3",
                params![normalized, journalist, cutoff],
                |r| r.get(0),
            )?
        } else {
            None
        };

        // The mail's folder in the journalist's day folder (P21.1). Decided here, inside the
        // Immediate transaction: it holds SQLite's write lock, so two enqueues (two workers, the
        // watcher, a `mail-ingest` process) never read the same highest number. A duplicate
        // returned above consumes no number.
        let (mail_folder, mail_day) = Self::mail_folder_for(&tx, job, &journalist)?;

        let now = timestamps::now_string();
        tx.execute(
            r#"
            INSERT INTO queue (
                url, url_normalized, slug, journalist, keyword, index_str, priority,
                status, stage, submitted_by_user_id, notes, email_source,
                email_message_id, extraction_method, group_code, max_videos, parent_job_id,
                created_at, updated_at, human_touched, touch_reason, same_video_as,
                mail_folder, mail_day, keyword_source, source_title
            ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, 'QUEUED', ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
            "#,
            params![
                job.url,
                normalized,
                job.slug,
                journalist,
                job.keyword.to_uppercase(),
                job.index_str,
                priority,
                job.status.as_str(),
                job.submitted_by_user_id,
                job.notes,
                job.email_source,
                job.email_message_id,
                job.extraction_method,
                job.group_code,
                job.max_videos.filter(|n| *n > 0),
                job.parent_job_id,
                now,
                now,
                // MCR queued an offered video or a skipped mail link by hand (P11.0).
                job.queued_by_operator,
                job.queued_by_operator.then_some("queued"),
                same_video_as,
                mail_folder,
                mail_day,
                job.keyword_source,
                job.source_title.as_deref().and_then(kept_source_title)
            ],
        )?;
        let id = tx.last_insert_rowid();
        tx.execute(
            "INSERT INTO job_events (job_id, at, stage, level, message) VALUES (?, ?, 'QUEUED', 'INFO', ?)",
            params![id, now, format!("Queued as {} (priority {priority})", job.slug)],
        )?;
        tx.commit()?;

        self.log_audit(
            "INFO",
            "QUEUE",
            &format!("Added Job #{id} ({}) status {}", job.slug, job.status.as_str()),
        )?;
        Ok(Enqueued::Created { id })
    }

    /// The `(mail_folder, mail_day)` a new job is stored with (P21.1), on the enqueue
    /// transaction (its write lock serializes two enqueues, so no number is given twice).
    /// Every number given is kept in `mail_folders`, a table no job discard or clear touches:
    /// a job of a mail that already has a row for this journalist (a sibling, an offer, a
    /// mail-view link, a re-read, a retry, even after its jobs were discarded) takes that
    /// folder and day, so a mail is never split and never numbered twice. A mail's first job
    /// with its received day gets the highest number of that journalist and day in the table
    /// plus one, so a number is never handed out again while its row is kept (the nightly
    /// retention prunes rows after [`MAIL_FOLDER_KEEP_DAYS`]). No mail key: none.
    fn mail_folder_for(
        conn: &rusqlite::Connection,
        job: &NewJob,
        journalist: &str,
    ) -> Result<(Option<String>, Option<String>)> {
        let Some(key) = job.email_message_id.as_deref() else {
            return Ok((None, None));
        };
        let existing: Option<(String, String)> = conn
            .query_row(
                "SELECT folder, mail_day FROM mail_folders
                 WHERE journalist = ?1 AND mail_key = ?2 ORDER BY rowid ASC LIMIT 1",
                params![journalist, key],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        if let Some((folder, day)) = existing {
            return Ok((Some(folder), Some(day)));
        }
        let Some(day) = job.mail_day else {
            return Ok((None, None));
        };
        let day = day.format("%Y-%m-%d").to_string();
        let highest: i64 = conn.query_row(
            "SELECT COALESCE(MAX(number), 0) FROM mail_folders WHERE journalist = ?1 AND mail_day = ?2",
            params![journalist, day],
            |r| r.get(0),
        )?;
        let number = u32::try_from(highest).unwrap_or(0).saturating_add(1);
        let folder = crate::slug::mail_folder_name(number, job.mail_subject.as_deref().unwrap_or_default());
        conn.execute(
            "INSERT INTO mail_folders (journalist, mail_day, mail_key, folder, number) VALUES (?1, ?2, ?3, ?4, ?5)",
            params![journalist, day, key, folder, number],
        )?;
        Ok((Some(folder), Some(day)))
    }

    /// Finish a leased job in a terminal state and release the lease.
    ///
    /// Ownership is checked: a worker whose lease was reaped mid-stage must not
    /// be able to mark the job completed after somebody else picked it up.
    /// Returns `false` when the job was no longer ours.
    pub fn finish(
        &self,
        job_id: i64,
        owner: &str,
        status: JobStatus,
        error_code: Option<&str>,
        error_message: Option<&str>,
        file_path: Option<&str>,
    ) -> Result<bool> {
        self.finish_at(job_id, owner, status, error_code, error_message, file_path, Utc::now())
    }

    /// `finish` with the clock passed in; the time the last stage took is
    /// added to `stage_timings_json` in the same transaction.
    fn finish_at(
        &self,
        job_id: i64,
        owner: &str,
        status: JobStatus,
        error_code: Option<&str>,
        error_message: Option<&str>,
        file_path: Option<&str>,
        at: chrono::DateTime<Utc>,
    ) -> Result<bool> {
        let mut conn = self.pool.get()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let now = timestamps::format(at);
        let close = stage_timings_for(&tx, "id = ? AND lease_owner = ?", params![job_id, owner], at)?;
        let timings = StageClose::json(&close);
        let delivered = matches!(status, JobStatus::Completed);
        let changed = tx.execute(
            r#"
            UPDATE queue
            SET status = ?,
                stage_timings_json = COALESCE(?, stage_timings_json),
                stage = CASE WHEN ? = 'COMPLETED' THEN 'DONE' ELSE stage END,
                lease_owner = NULL,
                lease_expires_at = NULL,
                error_code = ?,
                first_error_code = COALESCE(first_error_code, ?),
                error_message = ?,
                file_path = COALESCE(?, file_path),
                progress = CASE WHEN ? = 'COMPLETED' THEN 100.0 ELSE progress END,
                completed_at = CASE WHEN ? = 'AWAITING_APPROVAL' THEN completed_at ELSE ? END,
                delivered_at = CASE WHEN ? THEN ? ELSE delivered_at END,
                delivering_to = NULL,
                delivering_bytes = NULL,
                delivery_wait = 0,
                ready_path = NULL,
                ready_bytes = NULL,
                ready_sha256 = NULL,
                ready_at = NULL,
                updated_at = ?
            WHERE id = ? AND lease_owner = ?
            "#,
            params![
                status.as_str(),
                timings,
                status.as_str(),
                error_code,
                error_code,
                error_message,
                file_path,
                status.as_str(),
                status.as_str(),
                now,
                delivered,
                now,
                now,
                job_id,
                owner
            ],
        )?;
        // The lease guard makes this once per ending: the write above clears the lease.
        if changed == 1 && delivered {
            record_outcome_best_effort(&tx, job_id, "delivered", &now, false);
        }
        tx.commit()?;
        if changed == 1 {
            StageClose::observe(&close);
            if status.is_terminal() {
                count_finished(status);
            }
            // A photo link (P15.5) is closed quietly: nothing went wrong.
            let photo = status == JobStatus::Cancelled && error_code == Some("IS_PHOTO");
            let level = if photo || matches!(status, JobStatus::Completed | JobStatus::AwaitingApproval) { "INFO" } else { "ERROR" };
            // The row is written: a line that cannot be is no reason to say it was not (P17.5).
            if let Err(e) = self.record_event(
                job_id,
                level,
                None,
                &match error_code {
                    Some(code) => format!("Finished as {} ({code})", status.as_str()),
                    None => format!("Finished as {}", status.as_str()),
                },
            ) {
                warn!("Job #{job_id}: the finish event could not be recorded: {e:#}");
            }
            if let Some(bus) = &self.events {
                let done = delivered;
                bus.job(job_id, status.as_str(), done.then_some("DONE"), done.then_some(100.0));
            }
        }
        Ok(changed == 1)
    }

    /// A long video waits for the desk's choice (P23.3): REQUIRES_REVIEW with
    /// LONG_VIDEO, `clip_state` `wait` and the lease released, in one statement
    /// of the lease holder; `false` (nothing written) when the lease is not
    /// its any more. An earlier choice is dropped: it was for another file.
    /// Not a failure: an INFO line, no first error, no failed-ending count.
    /// `clip_source` is the kept file's name in `temp/clip/{id}`, if it is kept.
    pub fn wait_for_clip(
        &self,
        job_id: i64,
        owner: &str,
        clip_source: Option<&str>,
        source_secs: f64,
        message: &str,
    ) -> Result<bool> {
        let mut conn = self.pool.get()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let at = Utc::now();
        let now = timestamps::format(at);
        let close = stage_timings_for(&tx, "id = ? AND lease_owner = ?", params![job_id, owner], at)?;
        let n = tx.execute(
            r#"
            UPDATE queue
            SET status = 'REQUIRES_REVIEW', error_code = 'LONG_VIDEO', error_message = ?1,
                clip_state = 'wait', clip_in_ms = NULL, clip_out_ms = NULL, clip_source = ?2, source_secs = ?3,
                stage_timings_json = COALESCE(?4, stage_timings_json),
                lease_owner = NULL, lease_expires_at = NULL, not_before = NULL,
                completed_at = ?5, cleared_at = NULL, updated_at = ?5
            WHERE id = ?6 AND lease_owner = ?7 AND status = 'RUNNING'
            "#,
            params![message, clip_source, source_secs, StageClose::json(&close), now, job_id, owner],
        )?;
        if n != 1 {
            return Ok(false);
        }
        tx.execute(
            "INSERT INTO job_events (job_id, at, stage, level, message) VALUES (?, ?, 'TRANSCODE', 'INFO', ?)",
            params![job_id, now, message],
        )?;
        tx.commit()?;
        StageClose::observe(&close);
        if let Some(bus) = &self.events {
            bus.job(job_id, "REQUIRES_REVIEW", None, None);
        }
        Ok(true)
    }

    /// The desk's choice for a long video (P23.3): the whole or a piece. The
    /// job goes back to the queue as after «Δοκιμή ξανά» and keeps the source
    /// it has. [`RunAgain::NotAllowed`] (nothing written) when the choice is
    /// not open ([`CAN_CHOOSE_PIECE`]), so the second of two people is told. A
    /// choice made again is a run started again: a twin of its link refuses it
    /// as it refuses a retry; a job that waits exists legitimately.
    pub fn decide_clip_outcome(&self, job_id: i64, decision: crate::clip::ClipDecision, actor: &str) -> Result<RunAgain> {
        use crate::clip::{ClipDecision, CUT, WAIT, WHOLE};
        let (state, piece, said) = match decision {
            ClipDecision::Whole => (WHOLE, None, "the whole video".to_string()),
            ClipDecision::Piece(c) => {
                (CUT, Some(c), format!("the piece {:.2} s to {:.2} s", c.in_ms() as f64 / 1000.0, c.out_ms() as f64 / 1000.0))
            }
        };
        let mut conn = self.pool.get()?;
        let now = timestamps::now_string();
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let before: Option<String> = tx
            .query_row(&format!("SELECT clip_state FROM queue WHERE id = ? AND {CAN_CHOOSE_PIECE}"), params![job_id], |r| r.get(0))
            .optional()?;
        let Some(before) = before else { return Ok(RunAgain::NotAllowed) };
        tx.execute(
            r#"
            UPDATE queue
            SET clip_state = ?1, clip_in_ms = ?2, clip_out_ms = ?3,
                status = 'PENDING', stage = 'QUEUED', progress = 0.0, speed = '0 Mbps', eta = '--:--',
                attempts = 0, error_message = NULL, error_code = NULL, not_before = NULL,
                lease_owner = NULL, lease_expires_at = NULL, stage_started_at = NULL,
                completed_at = NULL, cleared_at = NULL, url_normalized = omni_normalize(url),
                human_touched = 1, touch_reason = COALESCE(touch_reason, 'clip'),
                retry_from = ?4, updated_at = ?4
            WHERE id = ?5
            "#,
            params![state, piece.map(|c| c.in_ms()), piece.map(|c| c.out_ms()), now, job_id],
        )?;
        if before != WAIT {
            if let Some(twin) = Self::twin_of_rerun(&tx, job_id)? {
                tx.rollback()?;
                return Ok(RunAgain::Twin(twin));
            }
            // A «next candidate» run that never started is dropped, as a retry drops it (P10.13).
            tx.execute(
                "UPDATE repair_attempts SET outcome = 'superseded', finished_at = ?
                 WHERE job_id = ? AND rung = 'next' AND outcome IS NULL",
                params![now, job_id],
            )?;
        }
        tx.execute(
            "INSERT INTO job_events (job_id, at, stage, level, message) VALUES (?, ?, 'QUEUED', 'INFO', ?)",
            params![job_id, now, format!("The desk chose {said}")],
        )?;
        tx.execute(
            "INSERT INTO audit_logs (level, category, message, timestamp) VALUES ('INFO', 'QUEUE', ?, ?)",
            params![format!("Job #{job_id}: {actor} chose {said}"), now],
        )?;
        tx.commit()?;
        Ok(RunAgain::Queued)
    }

    /// [`Self::decide_clip_outcome`]: whether the choice was taken.
    pub fn decide_clip(&self, job_id: i64, decision: crate::clip::ClipDecision, actor: &str) -> Result<bool> {
        Ok(self.decide_clip_outcome(job_id, decision, actor)? == RunAgain::Queued)
    }

    /// The kept source of a decided job is no good (P23.3): the row stops
    /// naming it. Once per choice, and only for the worker that holds the lease.
    pub fn forget_kept_source(&self, job_id: i64, owner: &str) -> Result<bool> {
        let n = self.pool.get()?.execute(
            "UPDATE queue SET clip_source = NULL, updated_at = ?
             WHERE id = ? AND lease_owner = ? AND status = 'RUNNING' AND clip_source IS NOT NULL",
            params![timestamps::now_string(), job_id, owner],
        )?;
        Ok(n == 1)
    }

    /// Release a lease and requeue the job after a backoff (plan P1.9).
    ///
    /// Used for the retryable error codes: transient network trouble, a full
    /// disk, a delivery share that was briefly unreachable (through
    /// [`Self::requeue_retry`] since P11.3a), and once after a panic. `not_before` keeps
    /// the worker from immediately re-leasing the same job and burning all its
    /// attempts inside a second. The retry is a full run: a video that waited
    /// for the watchfolder (P11.2a) and failed for another reason no longer
    /// waits, so its next lease spends an attempt like any other.
    pub fn requeue_after(
        &self,
        job_id: i64,
        owner: &str,
        backoff: Duration,
        error_code: &str,
        error_message: &str,
    ) -> Result<bool> {
        self.requeue(job_id, owner, backoff, error_code, error_message, None)
    }

    /// Whether job `job_id` was ever re-queued with `error_code` (P11.7b): its
    /// history has the line `requeue` writes, «{code}: retrying in …».
    pub fn was_requeued_with(&self, job_id: i64, error_code: &str) -> Result<bool> {
        let conn = self.pool.get()?;
        let prefix = format!("{error_code}: retrying in ");
        Ok(conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM job_events WHERE job_id = ? AND substr(message, 1, ?) = ?)",
            params![job_id, prefix.chars().count() as i64, prefix],
            |r| r.get::<_, bool>(0),
        )?)
    }

    /// [`Self::requeue_after`] for a retry the policy decided (P11.3a): the
    /// attempt the lease spent stays spent, and `max_attempts` becomes the
    /// code's budget (first run plus its retries), so the desk's «έγιναν N
    /// από M» is true. Only for the lease holder; `false` otherwise (nothing
    /// written).
    pub fn requeue_retry(
        &self,
        job_id: i64,
        owner: &str,
        backoff: Duration,
        error_code: &str,
        error_message: &str,
        max_attempts: i32,
    ) -> Result<bool> {
        self.requeue(job_id, owner, backoff, error_code, error_message, Some(max_attempts))
    }

    fn requeue(
        &self,
        job_id: i64,
        owner: &str,
        backoff: Duration,
        error_code: &str,
        error_message: &str,
        max_attempts: Option<i32>,
    ) -> Result<bool> {
        let conn = self.pool.get()?;
        let now = timestamps::now_string();
        let not_before = timestamps::format(Utc::now() + backoff);
        let changed = conn.execute(
            "UPDATE queue SET status='PENDING', stage='QUEUED', url_normalized=omni_normalize(url), lease_owner=NULL,
             lease_expires_at=NULL, not_before=?, error_code=?, first_error_code = COALESCE(first_error_code, ?),
             error_message=?, max_attempts = COALESCE(?, max_attempts),
             progress=0.0, delivery_wait=0, ready_path=NULL, ready_bytes=NULL, ready_sha256=NULL, ready_at=NULL,
             updated_at=?
             WHERE id=? AND lease_owner=?",
            params![not_before, error_code, error_code, error_message, max_attempts, now, job_id, owner],
        )?;
        if changed == 1 {
            // The row is written: a line that cannot be is no reason to say it was not (P17.5).
            if let Err(e) = self.record_event(
                job_id,
                "WARN",
                Some(JobStage::Queued),
                &format!(
                    "{error_code}: retrying in {} s -- {error_message}",
                    backoff.num_seconds()
                ),
            ) {
                warn!("Job #{job_id}: the requeue event could not be recorded: {e:#}");
            }
        }
        Ok(changed == 1)
    }

    /// The watchfolder could not be written (P11.2a): the finished, verified
    /// file at `ready_path` waits for it, with its size and SHA-256. Only the
    /// lease holder of a RUNNING job may write it; `false` otherwise (nothing
    /// written). The `delivering_*` marker of the rename that was attempted is
    /// kept: it is what the delivery after the wait asks first.
    ///
    /// The attempt the lease spent is given back the first time a run parks
    /// the job; a run that leased an already waiting job spent none (see
    /// `lease_next`), so parking it again leaves `attempts` as it is. Waiting
    /// for the share therefore never uses up the job's attempts, and nothing
    /// else gets this.
    ///
    /// `ready_at` (P11.2b) is the time of that first park, under the same
    /// condition: a later park of the same wait keeps it.
    pub fn park_for_delivery(
        &self,
        job_id: i64,
        owner: &str,
        ready_path: &str,
        bytes: u64,
        sha256: &str,
        duration: f64,
    ) -> Result<bool> {
        let conn = self.pool.get()?;
        let now = timestamps::now_string();
        let n = conn.execute(
            "UPDATE queue SET attempts = CASE WHEN delivery_wait = 1 THEN attempts ELSE MAX(attempts - 1, 0) END,
                    ready_at = CASE WHEN delivery_wait = 1 THEN ready_at ELSE ? END,
                    delivery_wait = 1, ready_path = ?, ready_bytes = ?, ready_sha256 = ?, duration_secs = ?, updated_at = ?
             WHERE id = ? AND lease_owner = ? AND status = 'RUNNING'",
            params![now, ready_path, bytes as i64, sha256, duration, now, job_id, owner],
        )?;
        Ok(n == 1)
    }

    /// Put a job whose video waits for the watchfolder back in the queue for
    /// `backoff` (P11.2a). Unlike [`Self::requeue_after`] it keeps the wait,
    /// the `ready_*` file and the delivery marker, and it never spends an
    /// attempt (see [`Self::park_for_delivery`]), however often it repeats.
    /// Only for the lease holder of a RUNNING job that waits; `false` otherwise.
    ///
    /// The queue line is written only when `error_message` (the cause) is not
    /// the one the row already carries: a share that stays down for hours
    /// does not fill the job's history with the same line (P11.2a).
    pub fn requeue_waiting_delivery(&self, job_id: i64, owner: &str, backoff: Duration, error_message: &str) -> Result<bool> {
        let conn = self.pool.get()?;
        let now = timestamps::now_string();
        let not_before = timestamps::format(Utc::now() + backoff);
        let before: Option<String> = conn
            .query_row("SELECT error_message FROM queue WHERE id = ?", params![job_id], |r| r.get(0))
            .optional()?
            .flatten();
        let changed = conn.execute(
            "UPDATE queue SET status='PENDING', stage='QUEUED', url_normalized=omni_normalize(url), lease_owner=NULL, lease_expires_at=NULL,
             not_before=?, error_code='DELIVERY_FAILED', first_error_code = COALESCE(first_error_code, 'DELIVERY_FAILED'),
             error_message=?, progress=0.0, speed='0 Mbps', eta='--:--',
             updated_at=?
             WHERE id=? AND lease_owner=? AND status='RUNNING' AND delivery_wait=1",
            params![not_before, error_message, now, job_id, owner],
        )?;
        if changed == 1 && before.as_deref() != Some(error_message) {
            // The row is written: a line that cannot be is no reason to say it was not (P17.5).
            if let Err(e) = self.record_event(
                job_id,
                "WARN",
                Some(JobStage::Queued),
                &format!("DELIVERY_FAILED: waiting for the watchfolder; trying again in {} s", backoff.num_seconds()),
            ) {
                warn!("Job #{job_id}: the requeue event could not be recorded: {e:#}");
            }
        }
        Ok(changed == 1)
    }

    /// The video that waited for the watchfolder is gone or no longer the
    /// one that was verified (P11.2a): the job runs again from its link. The
    /// wait, the `ready_*` file and the delivery marker are cleared; the next
    /// lease is a normal one and spends an attempt. Only for the lease holder
    /// of a RUNNING job; `false` otherwise.
    pub fn requeue_for_rerun(&self, job_id: i64, owner: &str, error_message: &str) -> Result<bool> {
        let conn = self.pool.get()?;
        let now = timestamps::now_string();
        let changed = conn.execute(
            "UPDATE queue SET status='PENDING', stage='QUEUED', url_normalized=omni_normalize(url), lease_owner=NULL, lease_expires_at=NULL,
             not_before=NULL, error_code=NULL, error_message=?, progress=0.0, speed='0 Mbps', eta='--:--',
             delivery_wait=0, ready_path=NULL, ready_bytes=NULL, ready_sha256=NULL, ready_at=NULL,
             delivering_to=NULL, delivering_bytes=NULL, delivering_recorded=NULL, updated_at=?
             WHERE id=? AND lease_owner=? AND status='RUNNING'",
            params![error_message, now, job_id, owner],
        )?;
        if changed == 1 {
            // The row is written: a line that cannot be is no reason to say it was not (P17.5).
            if let Err(e) = self.record_event(job_id, "WARN", Some(JobStage::Queued), "Requeued to run again from its link") {
                warn!("Job #{job_id}: the requeue event could not be recorded: {e:#}");
            }
        }
        Ok(changed == 1)
    }

    /// Jobs whose finished video waits for the watchfolder (P11.2a), queued or
    /// being delivered: their `temp/jobs/{id}` holds that video, so the
    /// start-up sweep must leave it.
    pub fn parked_job_ids(&self) -> Result<Vec<i64>> {
        let conn = self.pool.get()?;
        let mut stmt = conn.prepare("SELECT id FROM queue WHERE delivery_wait = 1 AND status IN ('PENDING','RUNNING')")?;
        let rows = stmt.query_map([], |r| r.get(0))?;
        Ok(rows.collect::<rusqlite::Result<Vec<i64>>>()?)
    }

    /// Job `id`'s delivery marker as stored: the path a rename was about to
    /// go to, its size, and whether that delivery was recorded. No file I/O.
    pub fn delivery_marker(&self, id: i64) -> Result<Option<(String, i64, bool)>> {
        Self::read_delivery_marker(&*self.pool.get()?, id)
    }

    /// A waiting video whose delivery a person must settle (P11.2a): a rename
    /// was attempted and its file is not in the watchfolder now (MCR may have
    /// moved it into Dalet), or the watchfolder changed while it waited
    /// (`error_code` DELIVERY_UNCONFIRMED, P11.2b); or the waiting file could
    /// not be read for too long (PIPELINE_FAILED). The lease holder sends it
    /// to REQUIRES_REVIEW with `error_code` and `message`, an ERROR event and
    /// a WARN DELIVERY audit row, in one transaction. Unlike `finish`, the
    /// marker, the wait and the `ready_*` file are kept: nothing is lost, and
    /// nothing is delivered on its own. Only the lease holder of a RUNNING
    /// job; `false` otherwise. With DELIVERY_UNCONFIRMED and a latest repair
    /// attempt still `auto_delivering`, the same transaction also writes the
    /// P10.16b note and ends that attempt as `interrupted`.
    pub fn review_waiting_delivery(&self, id: i64, owner: &str, error_code: &str, message: &str) -> Result<bool> {
        let mut conn = self.pool.get()?;
        let now = timestamps::now_string();
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let n = tx.execute(
            "UPDATE queue SET status='REQUIRES_REVIEW', lease_owner=NULL, lease_expires_at=NULL,
             error_code=?, first_error_code = COALESCE(first_error_code, ?), error_message=?, completed_at=?, updated_at=?
             WHERE id=? AND lease_owner=? AND status='RUNNING'",
            params![error_code, error_code, message, now, now, id, owner],
        )?;
        if n != 1 {
            return Ok(false);
        }
        tx.execute(
            "INSERT INTO job_events (job_id, at, stage, level, message) VALUES (?, ?, 'DELIVER', 'ERROR', ?)",
            params![id, now, message],
        )?;
        tx.execute(
            "INSERT INTO audit_logs (level, category, message, timestamp) VALUES ('WARN', 'DELIVERY', ?, ?)",
            params![format!("Job {id}: {message}"), now],
        )?;
        // A trusted recipe's delivery nobody approved, whose arrival is now in doubt: MCR is
        // told it was one (P10.16b, as start-up recovery tells it), and the marker ends, so it
        // never reads as an automatic delivery later (P11.2b).
        if error_code == "DELIVERY_UNCONFIRMED" {
            Self::close_waiting_auto_delivery(&tx, id, &now)?;
        }
        tx.commit()?;
        count_finished(JobStatus::RequiresReview);
        if let Some(bus) = &self.events {
            bus.job(id, JobStatus::RequiresReview.as_str(), None, None);
        }
        Ok(true)
    }

    /// The watchfolder is being changed (P13.2) with no job running: every
    /// finished video still queued to wait for the old folder goes to review as
    /// DELIVERY_UNCONFIRMED with `message`, as [`Self::review_waiting_delivery`]
    /// does for one (event, audit row, the P10.16b note); its file, marker and
    /// wait are kept, and nothing is delivered to the new folder on its own.
    /// Returns the jobs moved.
    pub fn review_parked_deliveries(&self, message: &str) -> Result<Vec<i64>> {
        let mut conn = self.pool.get()?;
        let now = timestamps::now_string();
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let ids: Vec<i64> = {
            let mut stmt = tx.prepare("SELECT id FROM queue WHERE delivery_wait = 1 AND status = 'PENDING' ORDER BY id")?;
            let rows = stmt.query_map([], |r| r.get(0))?;
            rows.collect::<rusqlite::Result<_>>()?
        };
        let mut moved = Vec::new();
        for id in ids {
            let n = tx.execute(
                "UPDATE queue SET status='REQUIRES_REVIEW', lease_owner=NULL, lease_expires_at=NULL,
                 error_code='DELIVERY_UNCONFIRMED', first_error_code = COALESCE(first_error_code, 'DELIVERY_UNCONFIRMED'),
                 error_message=?, completed_at=?, updated_at=?
                 WHERE id=? AND status='PENDING' AND delivery_wait = 1",
                params![message, now, now, id],
            )?;
            if n != 1 {
                continue;
            }
            tx.execute(
                "INSERT INTO job_events (job_id, at, stage, level, message) VALUES (?, ?, 'DELIVER', 'ERROR', ?)",
                params![id, now, message],
            )?;
            tx.execute(
                "INSERT INTO audit_logs (level, category, message, timestamp) VALUES ('WARN', 'DELIVERY', ?, ?)",
                params![format!("Job {id}: {message}"), now],
            )?;
            Self::close_waiting_auto_delivery(&tx, id, &now)?;
            moved.push(id);
        }
        tx.commit()?;
        for id in &moved {
            count_finished(JobStatus::RequiresReview);
            if let Some(bus) = &self.events {
                bus.job(*id, JobStatus::RequiresReview.as_str(), None, None);
            }
        }
        Ok(moved)
    }

    /// A waiting job leaves the wait without a proven delivery (P11.2b): to
    /// review as DELIVERY_UNCONFIRMED, cancelled, retried, or after an internal
    /// error. When its latest repair attempt is still `auto_delivering` (a
    /// trusted recipe's delivery nobody approved, which may be in Dalet
    /// already), MCR gets the P10.16b note and the attempt ends `interrupted`.
    /// `true` when it did. Call it inside the caller's transaction, after the
    /// caller's own guarded write changed the row.
    fn close_waiting_auto_delivery(conn: &rusqlite::Connection, id: i64, now: &str) -> Result<bool> {
        let latest: Option<(i64, Option<String>)> = conn
            .query_row(
                "SELECT id, outcome FROM repair_attempts WHERE job_id = ? ORDER BY id DESC LIMIT 1",
                params![id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        let Some((attempt, Some(outcome))) = latest else {
            return Ok(false);
        };
        if outcome != "auto_delivering" {
            return Ok(false);
        }
        Self::note_interrupted_auto_delivery(conn, id, now)?;
        conn.execute(
            "UPDATE repair_attempts SET outcome = 'interrupted' WHERE id = ? AND outcome = 'auto_delivering'",
            params![attempt],
        )?;
        Ok(true)
    }

    /// Whether job `id` waits for the watchfolder (P11.2a) right now.
    fn waits_for_watchfolder(conn: &rusqlite::Connection, id: i64) -> Result<bool> {
        Ok(conn
            .query_row("SELECT delivery_wait = 1 FROM queue WHERE id = ?", params![id], |r| r.get(0))
            .optional()?
            .unwrap_or(false))
    }

    /// The trusted recipe's automatic delivery that waited for the
    /// watchfolder has now landed (P11.2a): its attempt's `auto_delivering`
    /// becomes `auto_delivered`. `true` only for the call that changed it, so
    /// the delivery is counted once.
    pub fn promote_attempt_auto_delivered(&self, attempt_id: i64) -> Result<bool> {
        let conn = self.pool.get()?;
        let n = conn.execute(
            "UPDATE repair_attempts SET outcome = 'auto_delivered' WHERE id = ? AND outcome = 'auto_delivering'",
            params![attempt_id],
        )?;
        Ok(n == 1)
    }

    /// What the watchfolder says about job `id`'s `delivering_to` marker
    /// (P11.2a): `None` with no marker. Looks at the watchfolder for up to 15 s
    /// (a share that does not answer is `Unknown`): blocking, call it from a
    /// blocking thread.
    pub fn check_delivery_marker(&self, id: i64) -> Result<Option<MarkerCheck>> {
        // The connection goes back to the pool before the watchfolder is asked.
        let marker = Self::read_delivery_marker(&*self.pool.get()?, id)?;
        Ok(Self::look_at_marker(marker, MARKER_CHECK_TIMEOUT, inspect_marker_file))
    }

    /// Store the pre-delivery compliance report (plan P1.6).
    ///
    /// Kept whether the job passed or failed: on a failure it is what the MCR
    /// drawer shows the operator, and on a success it is the record of what was
    /// verified about a file that is now on air.
    ///
    /// Only for the run that holds the lease: an older run's report must not
    /// replace the one for the file actually delivered. False when nothing was written.
    pub fn set_compliance_report(&self, job_id: i64, owner: &str, report_json: &str) -> Result<bool> {
        let conn = self.pool.get()?;
        let n = conn.execute(
            "UPDATE queue SET compliance_json = ?, updated_at = ?
             WHERE id = ? AND lease_owner = ? AND status = 'RUNNING'",
            params![report_json, timestamps::now_string(), job_id, owner],
        )?;
        Ok(n == 1)
    }

    /// Jobs currently leased by this host, for the status endpoint and the
    /// start-up temp sweep.
    pub fn running_job_ids(&self) -> Result<Vec<i64>> {
        let conn = self.pool.get()?;
        let mut stmt = conn.prepare("SELECT id FROM queue WHERE status = 'RUNNING'")?;
        let rows = stmt.query_map([], |r| r.get(0))?;
        Ok(rows.collect::<rusqlite::Result<Vec<i64>>>()?)
    }

    /// Lease the highest-priority ready job for `owner`.
    ///
    /// The caller **must already hold a worker permit** before calling this
    /// (plan P1.1, defect D-01). The old code leased first and then waited on
    /// the semaphore, so with two workers and twenty pending jobs, eighteen sat
    /// in DOWNLOADING with nobody working on them and the MCR panel showed
    /// eighteen phantom downloads.
    ///
    /// Runs in one IMMEDIATE transaction so two workers cannot select the same
    /// row before either updates it.
    pub fn lease_job(&self, owner: &str, lease_secs: i64) -> Result<Option<Job>> {
        self.lease_job_when(owner, lease_secs, true)
    }

    /// [`Self::lease_job`] for the worker loop: while `deliver_ok` is false (the
    /// watchfolder does not answer, P11.2a) a job whose finished video waits for
    /// it is not taken; every other job is, in the usual order.
    pub fn lease_job_when(&self, owner: &str, lease_secs: i64, deliver_ok: bool) -> Result<Option<Job>> {
        self.lease_next(owner, lease_secs, LeaseScope::Any, None, deliver_ok)
    }

    /// [`Self::lease_job_when`] that passes over the jobs whose link `skip` names (P26.1): the
    /// first ready one that is left, in the usual order. A job passed over is not touched: no
    /// attempt, no event, its place kept. A job with nothing to download (an approved or a waiting
    /// video, a long video the desk decided on) is never passed over.
    pub fn lease_job_skipping(&self, owner: &str, lease_secs: i64, deliver_ok: bool, skip: &dyn Fn(&str) -> bool) -> Result<Option<Job>> {
        let next = {
            let conn = self.pool.get()?;
            let mut stmt = conn.prepare(
                r#"
                SELECT id, url,
                       delivery_wait = 1 OR COALESCE(clip_state, '') IN ('cut', 'whole')
                         OR id IN (SELECT job_id FROM held_outputs WHERE decision = 'approved')
                FROM queue
                WHERE status = 'PENDING'
                  AND (not_before IS NULL OR not_before <= ?)
                  AND (delivery_wait = 0 OR ?)
                ORDER BY priority DESC, created_at ASC, id ASC
                "#,
            )?;
            let mut rows = stmt.query(params![timestamps::now_string(), deliver_ok])?;
            let mut next = None;
            while let Some(r) = rows.next()? {
                let (id, url, no_download): (i64, String, bool) = (r.get(0)?, r.get(1)?, r.get(2)?);
                if no_download || !skip(&url) {
                    next = Some(id);
                    break;
                }
            }
            next
        };
        // Exactly that one, and only while it is still ready: `None` when another worker took it.
        match next {
            Some(id) => self.lease_next(owner, lease_secs, LeaseScope::Any, Some(id), deliver_ok),
            None => Ok(None),
        }
    }

    /// Only a job whose finished video waits for the watchfolder (P11.2a), and
    /// only while `deliver_ok`: what the worker loop may still start when the
    /// `disk` check is red. It needs no temp space, and delivering it frees some.
    pub fn lease_waiting_delivery_when(&self, owner: &str, lease_secs: i64, deliver_ok: bool) -> Result<Option<Job>> {
        self.lease_next(owner, lease_secs, LeaseScope::WaitingOnly, None, deliver_ok)
    }

    /// Lease exactly job `id`, and only while it is PENDING and ready; any
    /// other job is left alone. For tools that made a job themselves and must
    /// never take someone else's. `false`: nothing leased.
    pub fn lease_job_by_id(&self, id: i64, owner: &str, lease_secs: i64) -> Result<bool> {
        Ok(self.lease_next(owner, lease_secs, LeaseScope::Any, Some(id), true)?.is_some())
    }

    /// [`Self::lease_job`] limited to jobs MCR approved a held video for
    /// (P10.5), and to jobs whose finished video waits for the watchfolder
    /// (P11.2a). Delivering such a job downloads and encodes nothing, so the
    /// worker loop may take one when every download slot is busy.
    #[cfg(any(test, feature = "test-support"))]
    pub fn lease_approved_held_job(&self, owner: &str, lease_secs: i64) -> Result<Option<Job>> {
        self.lease_approved_held_job_when(owner, lease_secs, true)
    }

    /// [`Self::lease_approved_held_job`] that leaves the waiting videos alone
    /// while `deliver_ok` is false.
    pub fn lease_approved_held_job_when(&self, owner: &str, lease_secs: i64, deliver_ok: bool) -> Result<Option<Job>> {
        self.lease_next(owner, lease_secs, LeaseScope::DeliverOnly, None, deliver_ok)
    }

    /// A row with `delivery_wait` = 1 (P11.2a) is leased straight to DELIVER
    /// without spending an attempt, and keeps its delivery marker and its
    /// `ready_*` file: the run delivers that file and nothing else.
    fn lease_next(
        &self,
        owner: &str,
        lease_secs: i64,
        scope: LeaseScope,
        only_id: Option<i64>,
        deliver_ok: bool,
    ) -> Result<Option<Job>> {
        let mut conn = self.pool.get()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;

        let now = timestamps::now_string();
        let select = if only_id.is_some() {
            r#"
                SELECT id, delivery_wait FROM queue
                WHERE status = 'PENDING'
                  AND (not_before IS NULL OR not_before <= ?)
                  AND (delivery_wait = 0 OR ?)
                  AND id = ?
                "#
        } else if scope == LeaseScope::WaitingOnly {
            r#"
                SELECT id, delivery_wait FROM queue
                WHERE status = 'PENDING'
                  AND (not_before IS NULL OR not_before <= ?)
                  AND delivery_wait = 1 AND ?
                ORDER BY priority DESC, created_at ASC, id ASC
                LIMIT 1
                "#
        } else if scope == LeaseScope::DeliverOnly {
            r#"
                SELECT id, delivery_wait FROM queue
                WHERE status = 'PENDING'
                  AND (not_before IS NULL OR not_before <= ?)
                  AND (delivery_wait = 0 OR ?)
                  AND (delivery_wait = 1 OR id IN (SELECT job_id FROM held_outputs WHERE decision = 'approved'))
                ORDER BY priority DESC, created_at ASC, id ASC
                LIMIT 1
                "#
        } else {
            r#"
                SELECT id, delivery_wait FROM queue
                WHERE status = 'PENDING'
                  AND (not_before IS NULL OR not_before <= ?)
                  AND (delivery_wait = 0 OR ?)
                ORDER BY priority DESC, created_at ASC, id ASC
                LIMIT 1
                "#
        };
        let picked: Option<(i64, bool)> = tx
            .query_row(
                select,
                rusqlite::params_from_iter(
                    [rusqlite::types::Value::Text(now.clone()), rusqlite::types::Value::Integer(deliver_ok as i64)]
                        .into_iter()
                        .chain(only_id.map(rusqlite::types::Value::Integer)),
                ),
                |r| Ok((r.get(0)?, r.get::<_, i64>(1)? != 0)),
            )
            .optional()?;

        let (id, waiting) = match picked {
            Some(p) => p,
            None => {
                tx.commit()?;
                return Ok(None);
            }
        };

        let expires = timestamps::format(Utc::now() + Duration::seconds(lease_secs));
        tx.execute(
            r#"
            UPDATE queue
            SET status = 'RUNNING',
                stage = CASE WHEN delivery_wait = 1 THEN 'DELIVER' ELSE 'EXTRACT' END,
                lease_owner = ?,
                lease_expires_at = ?,
                stage_started_at = ?,
                attempts = CASE WHEN delivery_wait = 1 THEN attempts ELSE attempts + 1 END,
                not_before = NULL,
                progress = 0.0,
                speed = '0 Mbps',
                eta = '--:--',
                delivering_to = CASE WHEN delivery_wait = 1 THEN delivering_to ELSE NULL END,
                delivering_bytes = CASE WHEN delivery_wait = 1 THEN delivering_bytes ELSE NULL END,
                -- A new run may be of another link: what the last one was made from is not its (P22.4).
                archived_source = NULL,
                -- Nor has it delivered a player's video yet (P28.2).
                auto_player_host = CASE WHEN delivery_wait = 1 THEN auto_player_host ELSE NULL END,
                updated_at = ?
            WHERE id = ?
            "#,
            params![owner, expires, now, now, id],
        )?;
        tx.execute(
            "INSERT INTO job_events (job_id, at, stage, level, message) VALUES (?, ?, ?, 'INFO', ?)",
            params![id, now, if waiting { "DELIVER" } else { "EXTRACT" }, format!("Leased by {owner}")],
        )?;
        // A new lease means the earlier run is over: an automatic-delivery marker it left
        // (a run cancelled and killed, a failed finish_attempt) must never read as one (P10.16b).
        // A waiting video's marker stays: that run is not over, its delivery is (P11.2a).
        if !waiting {
            tx.execute(
                "UPDATE repair_attempts SET outcome = 'interrupted' WHERE job_id = ? AND outcome = 'auto_delivering'",
                params![id],
            )?;
        }
        tx.commit()?;

        self.get_job(id)
    }

    /// 1-based place in the queue of every PENDING job `lease_job` could take
    /// now, in its order. Jobs in back-off have no place (plan P7.19).
    pub fn pending_positions(&self) -> Result<std::collections::HashMap<i64, i64>> {
        let conn = self.pool.get()?;
        let mut stmt = conn.prepare(
            r#"
            SELECT id FROM queue
            WHERE status = 'PENDING'
              AND (not_before IS NULL OR not_before <= ?)
            ORDER BY priority DESC, created_at ASC, id ASC
            "#,
        )?;
        let ids = stmt
            .query_map(params![timestamps::now_string()], |r| r.get::<_, i64>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(ids.into_iter().zip(1..).collect())
    }

    /// Waiting and running figures for the `queue` health check (plan P7.19).
    pub fn queue_watch(&self, now: chrono::DateTime<Utc>) -> Result<QueueWatch> {
        let conn = self.pool.get()?;
        let now_s = timestamps::format(now);
        let (waiting, oldest): (i64, Option<String>) = conn.query_row(
            r#"
            SELECT COUNT(*), MIN(updated_at) FROM queue
            WHERE status = 'PENDING' AND (not_before IS NULL OR not_before <= ?)
            "#,
            params![now_s],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        let running: i64 = conn.query_row(
            "SELECT COUNT(*) FROM queue WHERE status = 'RUNNING'",
            [],
            |r| r.get(0),
        )?;
        let step: Option<(i64, String, Option<String>)> = conn
            .query_row(
                r#"
                SELECT id, stage, stage_started_at FROM queue
                WHERE status = 'RUNNING' AND stage_started_at IS NOT NULL
                ORDER BY stage_started_at ASC LIMIT 1
                "#,
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()?;
        let secs = |raw: Option<String>| {
            timestamps::parse_opt(raw).map(|t| (now - t).num_seconds().max(0))
        };
        Ok(QueueWatch {
            waiting,
            running,
            oldest_ready_wait_secs: secs(oldest),
            longest_step: step.and_then(|(id, stage, at)| secs(at).map(|s| (id, stage, s))),
        })
    }

    /// Extend the lease. Called every ~30 s by the worker that holds it.
    ///
    /// Returns `false` when the job is no longer ours -- the reaper requeued it,
    /// or an operator cancelled it. The worker must then abandon its work
    /// rather than deliver a file for a job somebody else now owns.
    pub fn heartbeat(&self, job_id: i64, owner: &str, lease_secs: i64) -> Result<bool> {
        let conn = self.pool.get()?;
        let expires = timestamps::format(Utc::now() + Duration::seconds(lease_secs));
        let changed = conn.execute(
            "UPDATE queue SET lease_expires_at = ?, updated_at = ?
             WHERE id = ? AND lease_owner = ? AND status = 'RUNNING'",
            params![expires, timestamps::now_string(), job_id, owner],
        )?;
        Ok(changed == 1)
    }

    /// Whether `owner` still holds the lease on a RUNNING job. Read-only: a
    /// check before long work, where `set_stage` would write a stage event.
    pub fn owns_lease(&self, job_id: i64, owner: &str) -> Result<bool> {
        let conn = self.pool.get()?;
        let held: Option<i64> = conn
            .query_row(
                "SELECT 1 FROM queue WHERE id = ? AND lease_owner = ? AND status = 'RUNNING'",
                params![job_id, owner],
                |r| r.get(0),
            )
            .optional()?;
        Ok(held.is_some())
    }

    /// Take job `job_id`'s one second route through the pipeline (P11.6) for
    /// the worker holding its lease. `false` when the job already took it or is
    /// not `owner`'s running job: then nothing is written.
    pub fn claim_second_route(&self, job_id: i64, owner: &str) -> Result<bool> {
        let conn = self.pool.get()?;
        let now = timestamps::now_string();
        let n = conn.execute(
            "UPDATE queue SET second_route_at = ?, updated_at = ?
             WHERE id = ? AND lease_owner = ? AND status = 'RUNNING' AND second_route_at IS NULL",
            params![now, now, job_id, owner],
        )?;
        Ok(n == 1)
    }

    /// When job `job_id` took its second route (P11.6); `None` if it has not,
    /// or the row is gone.
    pub fn second_route_at(&self, job_id: i64) -> Result<Option<DateTime<Utc>>> {
        let conn = self.pool.get()?;
        let at: Option<Option<String>> = conn
            .query_row("SELECT second_route_at FROM queue WHERE id = ?", params![job_id], |r| r.get(0))
            .optional()?;
        Ok(at.flatten().as_deref().and_then(timestamps::parse))
    }

    /// Move a leased job to the next stage and reset the stage clock.
    pub fn set_stage(&self, job_id: i64, owner: &str, stage: JobStage) -> Result<bool> {
        self.set_stage_at(job_id, owner, stage, Utc::now())
    }

    /// `set_stage` with the clock passed in. The time the stage being left took
    /// is added to `stage_timings_json` in the same transaction; a refused move
    /// (lease lost) writes nothing.
    pub fn set_stage_at(&self, job_id: i64, owner: &str, stage: JobStage, at: chrono::DateTime<Utc>) -> Result<bool> {
        let mut conn = self.pool.get()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let now = timestamps::format(at);
        let close = stage_timings_for(
            &tx,
            "id = ? AND lease_owner = ? AND status = 'RUNNING'",
            params![job_id, owner],
            at,
        )?;
        let timings = StageClose::json(&close);
        let changed = tx.execute(
            "UPDATE queue SET stage = ?, stage_started_at = ?, updated_at = ?,
                 stage_timings_json = COALESCE(?, stage_timings_json)
             WHERE id = ? AND lease_owner = ? AND status = 'RUNNING'",
            params![stage.as_str(), now, now, timings, job_id, owner],
        )?;
        if changed == 1 {
            tx.execute(
                "INSERT INTO job_events (job_id, at, stage, level, message) VALUES (?, ?, ?, 'INFO', ?)",
                params![job_id, now, stage.as_str(), format!("Stage {}", stage.as_str())],
            )?;
        }
        tx.commit()?;
        if changed == 1 {
            StageClose::observe(&close);
            if let Some(bus) = &self.events {
                bus.job(job_id, "RUNNING", Some(stage.as_str()), None);
            }
        }
        Ok(changed == 1)
    }

    /// Give a running job a new index and slug — `1` becomes `1A` when the
    /// sniffer finds sibling videos in its article. Only the worker holding
    /// the lease may do it, like every other change to a running job.
    pub fn rename_leased_job(&self, job_id: i64, owner: &str, index_str: &str, slug: &str) -> Result<bool> {
        let conn = self.pool.get()?;
        let now = timestamps::now_string();
        let changed = conn.execute(
            "UPDATE queue SET index_str = ?, slug = ?, updated_at = ?
             WHERE id = ? AND lease_owner = ? AND status = 'RUNNING'",
            params![index_str, slug, now, job_id, owner],
        )?;
        if changed == 1 {
            conn.execute(
                "INSERT INTO job_events (job_id, at, stage, level, message) VALUES (?, ?, 'EXTRACT', 'INFO', ?)",
                params![job_id, now, format!("Renamed to {slug}: the article has more videos")],
            )?;
        }
        Ok(changed == 1)
    }

    /// The worker holding the lease names a mail job that only its link (or
    /// nothing) named from its page's title (P21.4b): `keyword`, `slug`, and
    /// `keyword_source = 'page_title'`, so it happens at most once per job,
    /// across retries. Only before extraction ends (stage QUEUED or EXTRACT), on
    /// a job no person has renamed or acted on (`human_touched = 0`; this does not
    /// set it), with no video held or waiting for the watchfolder. One statement:
    /// a person's rename, a cancel or a reaped lease meanwhile makes it `false`
    /// and nothing is written.
    pub fn rename_leased_job_keyword(&self, job_id: i64, owner: &str, keyword: &str, slug: &str) -> Result<bool> {
        let conn = self.pool.get()?;
        let changed = conn.execute(
            "UPDATE queue SET keyword = ?, slug = ?, keyword_source = 'page_title', updated_at = ?
             WHERE id = ? AND lease_owner = ? AND human_touched = 0
               AND keyword_source IN ('url', 'fallback')
               AND status = 'RUNNING' AND stage IN ('QUEUED', 'EXTRACT')
               AND delivery_wait = 0
               AND NOT EXISTS (SELECT 1 FROM held_outputs h
                               WHERE h.job_id = queue.id AND (h.decision IS NULL OR h.decision = 'approved'))",
            params![keyword.to_uppercase(), slug, timestamps::now_string(), job_id, owner],
        )?;
        Ok(changed == 1)
    }

    /// The worker holding the lease asked the page for a name and found none
    /// new (P21.4b): `keyword_source = 'page_title_none'`, so no retry asks
    /// again. The name stays. `false` when the job is no longer this worker's
    /// or no longer named by its link only.
    pub fn mark_leased_job_title_tried(&self, job_id: i64, owner: &str) -> Result<bool> {
        let conn = self.pool.get()?;
        let changed = conn.execute(
            "UPDATE queue SET keyword_source = 'page_title_none', updated_at = ?
             WHERE id = ? AND lease_owner = ? AND status = 'RUNNING'
               AND keyword_source IN ('url', 'fallback')",
            params![timestamps::now_string(), job_id, owner],
        )?;
        Ok(changed == 1)
    }

    /// Remember what a job's link calls its video (P23.2), once: only while
    /// nothing is known, and only while the job still has the link that was
    /// asked (`url`), so a lookup that ends after an operator's new link writes
    /// nothing. Not an act on the job: `updated_at` stays.
    pub fn set_source_title(&self, job_id: i64, url: &str, title: &str) -> Result<bool> {
        let Some(title) = kept_source_title(title) else {
            return Ok(false);
        };
        let conn = self.pool.get()?;
        let changed = conn.execute(
            "UPDATE queue SET source_title = ? WHERE id = ? AND url = ? AND source_title IS NULL",
            params![title, job_id, url],
        )?;
        Ok(changed == 1)
    }

    /// MCR gives a job a better keyword (P7.12): `{index}_{JOURNALIST}_{KEYWORD}`
    /// becomes its slug, the file name it is delivered under. Only while the
    /// file is not being made yet: waiting, needing review, or running up to
    /// the transcode (the worker reads the slug again when it starts the
    /// rewrap, which names the clip). A job whose finished video waits for the
    /// watchfolder (P11.2a) is past that point too. One statement, so a job that moves on
    /// meanwhile is refused rather than half-renamed. `(old, new)` slug, or
    /// `None` when it is too late (or the job is gone).
    pub fn rename_job_keyword(&self, job_id: i64, keyword: &str) -> Result<Option<(String, String)>> {
        let Some(job) = self.get_job(job_id)? else {
            return Ok(None);
        };
        let slug = crate::slug::compose(&job.index_str, &job.journalist, keyword);
        let conn = self.pool.get()?;
        let changed = conn.execute(
            // A waiting job keeps its updated_at: it is the start of its wait (plan P7.19).
            "UPDATE queue SET keyword = ?, slug = ?,
                    updated_at = CASE WHEN status = 'PENDING' THEN updated_at ELSE ? END,
                    human_touched = 1, touch_reason = COALESCE(touch_reason, 'rename')
             WHERE id = ?
               AND (status IN ('PENDING', 'REQUIRES_REVIEW', 'MANUAL_DOWNLOAD', 'FAILED')
                    OR (status = 'RUNNING' AND stage IN ('QUEUED', 'EXTRACT', 'DOWNLOAD', 'TRANSCODE')))
               AND NOT EXISTS (SELECT 1 FROM held_outputs h
                               WHERE h.job_id = queue.id AND (h.decision IS NULL OR h.decision = 'approved'))
               -- A video that waits for the watchfolder (P11.2a) is made: its clip carries the slug.
               AND delivery_wait = 0",
            params![keyword, slug, timestamps::now_string(), job_id],
        )?;
        drop(conn);
        // The assist journal counts a mail's renames (P18.30). Best effort: the rename stands.
        if changed == 1 && job.keyword != keyword {
            if let Some(mail_key) = job.email_message_id.as_deref() {
                if let Err(e) = self.note_assist_rename(mail_key, &job.journalist, &job.keyword, keyword) {
                    warn!("assist journal: rename not noted: {e:#}");
                }
            }
        }
        Ok((changed == 1).then_some((job.slug, slug)))
    }

    /// Correct a running job's address (a word the sender glued to it,
    /// plan P3.12), dedup key included, so the desk opens and dedups the
    /// address that works. Only the worker holding the lease may do it.
    pub fn set_leased_job_url(&self, job_id: i64, owner: &str, url: &str) -> Result<bool> {
        let conn = self.pool.get()?;
        let changed = conn.execute(
            "UPDATE queue SET url = ?, url_normalized = ?, own_video = NULL, updated_at = ?
             WHERE id = ? AND lease_owner = ? AND status = 'RUNNING'",
            params![url, crate::urlnorm::normalize(url), timestamps::now_string(), job_id, owner],
        )?;
        Ok(changed == 1)
    }

    /// The length a video was seen to have when its job was queued (P22.3), so a
    /// later look at its article knows it again. Only while nothing was made
    /// from it: the delivered file's own length replaces it.
    pub fn set_expected_duration(&self, job_id: i64, secs: f64) -> Result<bool> {
        let conn = self.pool.get()?;
        let n = conn.execute(
            "UPDATE queue SET duration_secs = ?
             WHERE id = ? AND status IN ('PENDING','RUNNING') AND file_path IS NULL AND COALESCE(duration_secs, 0) = 0",
            params![secs, job_id],
        )?;
        Ok(n == 1)
    }

    /// Where the archive kept the file job `job_id`'s last delivery was made
    /// from (P22.4), if it did. The file may be gone since.
    pub fn archived_source(&self, job_id: i64) -> Result<Option<String>> {
        let conn = self.pool.get()?;
        Ok(conn
            .query_row("SELECT archived_source FROM queue WHERE id = ?", params![job_id], |r| r.get(0))
            .optional()?
            .flatten())
    }

    /// Where the archive keeps the file this run was made from (P22.4), written
    /// by the worker holding the lease. Not for a video that was ever held for
    /// MCR (an unnamed player's, a repaired one): it is not the link's plain video.
    pub fn set_archived_source(&self, job_id: i64, owner: &str, path: &str) -> Result<bool> {
        let conn = self.pool.get()?;
        let n = conn.execute(
            "UPDATE queue SET archived_source = ?
             WHERE id = ? AND lease_owner = ? AND status = 'RUNNING'
               AND NOT EXISTS (SELECT 1 FROM held_outputs h WHERE h.job_id = queue.id)",
            params![path, job_id, owner],
        )?;
        Ok(n == 1)
    }

    /// The archived source job `job_id` may be made from instead of a new
    /// download (P22.4): that of the job it is marked `same_video_as`, as
    /// `(that job, the file)`. `None` whenever that is not plainly the same
    /// one video: the first job is not delivered, was removed, now has another
    /// link, was given a file by hand, took its video from an unnamed player
    /// or a repair, or stands for an article or a post of several videos, which this
    /// job must find itself. And only in the job's first run: a retry, by MCR
    /// or by itself, downloads. Whether the file is still there is the caller's.
    pub fn reusable_source(&self, job_id: i64) -> Result<Option<(i64, String)>> {
        let conn = self.pool.get()?;
        Ok(conn
            .query_row(
                "SELECT f.id, f.archived_source FROM queue j JOIN queue f ON f.id = j.same_video_as
                 WHERE j.id = ? AND j.attempts <= 1 AND j.retry_from IS NULL AND j.max_videos IS NULL AND j.source_path IS NULL
                   AND f.status = 'COMPLETED' AND f.removed_at IS NULL AND f.archived_source IS NOT NULL
                   AND f.url_normalized = j.url_normalized AND f.max_videos IS NULL AND f.source_path IS NULL
                   -- One video of a post that may hold more (P25.3): this job reads the post itself.
                   AND f.own_video IS NULL
                   AND COALESCE(f.extraction_method, '') <> 'player'
                   AND f.candidates_json IS NULL
                   -- `1A`: the first of an article's videos, also when the others were other jobs already.
                   AND (f.parent_job_id IS NOT NULL OR f.index_str NOT GLOB '*[A-Za-z]')
                   AND NOT EXISTS (SELECT 1 FROM queue c WHERE c.parent_job_id = f.id)
                   AND NOT EXISTS (SELECT 1 FROM held_outputs h WHERE h.job_id = f.id)
                   AND NOT EXISTS (SELECT 1 FROM repair_attempts r WHERE r.job_id = f.id)",
                params![job_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?)
    }

    /// How this job's video was found (`extraction_method`), written by the
    /// worker holding the lease. `false` when the job is no longer its own.
    pub fn set_leased_extraction_method(&self, job_id: i64, owner: &str, method: Option<&str>) -> Result<bool> {
        let conn = self.pool.get()?;
        let changed = conn.execute(
            "UPDATE queue SET extraction_method = ?, updated_at = ?
             WHERE id = ? AND lease_owner = ? AND status = 'RUNNING'",
            params![method, timestamps::now_string(), job_id, owner],
        )?;
        Ok(changed == 1)
    }

    /// A run of the repair ladder begins (P10.11a). Returns the attempt's id.
    pub fn start_attempt(&self, job_id: i64, mode: &str, now: chrono::DateTime<Utc>) -> Result<i64> {
        let conn = self.pool.get()?;
        conn.execute(
            "INSERT INTO repair_attempts (job_id, started_at, mode) VALUES (?, ?, ?)",
            params![job_id, timestamps::format(now), mode],
        )?;
        Ok(conn.last_insert_rowid())
    }

    /// The run ended: what it concluded, and the verified candidates in rank order.
    pub fn finish_attempt(&self, id: i64, end: &AttemptEnd, now: chrono::DateTime<Utc>) -> Result<()> {
        let conn = self.pool.get()?;
        conn.execute(
            "UPDATE repair_attempts
             SET finished_at = ?, rung = ?, outcome = ?, recipe_hash = ?, recipe_id = ?, domain = ?,
                 candidates_json = ?, duration_ms = ?, held_url = ?, next_index = ?, expected_secs = ?,
                 llm_calls = ?, tokens_in = ?, tokens_out = ?
             WHERE id = ?",
            params![
                timestamps::format(now),
                end.rung,
                end.outcome,
                end.recipe_hash,
                end.recipe_id,
                end.domain,
                end.candidates_json,
                end.duration_ms,
                end.held_url,
                end.next_index,
                end.expected_secs,
                end.llm_calls,
                end.tokens_in,
                end.tokens_out,
                id
            ],
        )?;
        Ok(())
    }

    /// The job's most recent repair attempt.
    pub fn latest_attempt(&self, job_id: i64) -> Result<Option<RepairAttempt>> {
        self.attempt_where(job_id, "")
    }

    /// The job's most recent attempt that ended with a held video (the one the
    /// approval card describes).
    pub fn latest_held_attempt(&self, job_id: i64) -> Result<Option<RepairAttempt>> {
        self.attempt_where(job_id, "AND outcome = 'held'")
    }

    /// `extra` is fixed text from the two callers above, never a value.
    fn attempt_where(&self, job_id: i64, extra: &str) -> Result<Option<RepairAttempt>> {
        let conn = self.pool.get()?;
        let sql = format!("SELECT {ATTEMPT_COLUMNS} FROM repair_attempts WHERE job_id = ? {extra} ORDER BY id DESC LIMIT 1");
        Ok(conn.query_row(&sql, params![job_id], attempt_from_row).optional()?)
    }

    /// The latest attempt (`held_only`: the latest that ended held) of each of
    /// `job_ids`, in one query (P14.6: the desk's pages without one query per
    /// job). Only the placeholders are formatted in; the ids are bound.
    fn latest_attempts_of(conn: &rusqlite::Connection, job_ids: &[i64], held_only: bool) -> Result<HashMap<i64, RepairAttempt>> {
        if job_ids.is_empty() {
            return Ok(HashMap::new());
        }
        let marks = vec!["?"; job_ids.len()].join(",");
        let held = if held_only { "AND outcome = 'held'" } else { "" };
        let sql = format!(
            "SELECT {ATTEMPT_COLUMNS} FROM repair_attempts
              WHERE id IN (SELECT MAX(id) FROM repair_attempts WHERE job_id IN ({marks}) {held} GROUP BY job_id)"
        );
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map(rusqlite::params_from_iter(job_ids.iter()), attempt_from_row)?;
        let mut out = HashMap::new();
        for a in rows {
            let a = a?;
            out.insert(a.job_id, a);
        }
        Ok(out)
    }

    /// What the desk's cards need beyond the job rows (P14.6), for a whole page
    /// in a handful of queries instead of several per job: the waiting held
    /// video and latest held attempt of each job awaiting approval, the latest
    /// attempt of each completed job, and the origin and site approvals of the
    /// recipes those attempts name.
    pub fn desk_extras(&self, jobs: &[&crate::models::Job]) -> Result<DeskExtras> {
        let conn = self.pool.get()?;
        let ids_of = |s: JobStatus| jobs.iter().filter(|j| j.status == s).map(|j| j.id).collect::<Vec<_>>();
        let (waiting, completed) = (ids_of(JobStatus::AwaitingApproval), ids_of(JobStatus::Completed));
        let mut extras = DeskExtras::default();
        if !waiting.is_empty() {
            let marks = vec!["?"; waiting.len()].join(",");
            let mut stmt = conn.prepare(&format!("SELECT * FROM held_outputs WHERE job_id IN ({marks}) AND decision IS NULL"))?;
            for h in stmt.query_map(rusqlite::params_from_iter(waiting.iter()), Self::held_from_row)? {
                let h = h?;
                extras.held.insert(h.job_id, h);
            }
        }
        if !jobs.is_empty() {
            let marks = vec!["?"; jobs.len()].join(",");
            let mut stmt = conn.prepare(&format!("SELECT id, archived_source FROM queue WHERE id IN ({marks}) AND archived_source IS NOT NULL"))?;
            extras.archived = stmt
                .query_map(rusqlite::params_from_iter(jobs.iter().map(|j| j.id)), |r| Ok((r.get(0)?, r.get(1)?)))?
                .collect::<rusqlite::Result<_>>()?;
        }
        let long: Vec<i64> = jobs.iter().filter(|j| j.clip_state.is_some()).map(|j| j.id).collect();
        if !long.is_empty() {
            let marks = vec!["?"; long.len()].join(",");
            let mut stmt = conn.prepare(&format!("SELECT id FROM queue WHERE id IN ({marks}) AND {CAN_CHOOSE_PIECE}"))?;
            extras.can_choose_piece = stmt.query_map(rusqlite::params_from_iter(long.iter()), |r| r.get(0))?.collect::<rusqlite::Result<_>>()?;
        }
        if !completed.is_empty() {
            let marks = vec!["?"; completed.len()].join(",");
            let mut stmt = conn.prepare(&format!(
                "SELECT id, auto_player_host, auto_player_wrong = 1,
                        EXISTS (SELECT 1 FROM player_hosts p WHERE p.host = auto_player_host AND p.last_decision = 'approved' AND p.approvals >= 1)
                   FROM queue WHERE id IN ({marks}) AND auto_player_host IS NOT NULL"
            ))?;
            extras.players = stmt
                .query_map(rusqlite::params_from_iter(completed.iter()), |r| {
                    Ok((r.get(0)?, PlayerDelivery { host: r.get(1)?, wrong_video: r.get(2)?, approved: r.get(3)? }))
                })?
                .collect::<rusqlite::Result<_>>()?;
        }
        extras.held_attempts = Self::latest_attempts_of(&conn, &waiting, true)?;
        extras.attempts = Self::latest_attempts_of(&conn, &completed, false)?;
        let recipes: Vec<(i64, Option<String>)> = extras
            .held_attempts
            .values()
            .chain(extras.attempts.values())
            .filter_map(|a| a.recipe_id.map(|id| (id, a.domain.clone())))
            .collect();
        if !recipes.is_empty() {
            let ids: Vec<i64> = recipes.iter().map(|(id, _)| *id).collect();
            let marks = vec!["?"; ids.len()].join(",");
            let mut stmt = conn.prepare(&format!("SELECT id, origin FROM recipes WHERE id IN ({marks})"))?;
            for row in stmt.query_map(rusqlite::params_from_iter(ids.iter()), |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)))? {
                let (id, origin) = row?;
                extras.origins.insert(id, origin);
            }
            let mut stmt = conn.prepare(&format!("SELECT recipe_id, domain, approvals FROM recipe_sites WHERE recipe_id IN ({marks})"))?;
            for row in stmt.query_map(rusqlite::params_from_iter(ids.iter()), |r| {
                Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?, r.get::<_, i64>(2)?))
            })? {
                let (id, domain, n) = row?;
                if recipes.iter().any(|(rid, d)| *rid == id && d.as_deref() == Some(domain.as_str())) {
                    extras.approvals.insert((id, domain), n);
                }
            }
        }
        Ok(extras)
    }

    /// The article-picture evidence of a held attempt (P10.11b), written only
    /// while `owner` still holds the job's lease. `false` when it does not
    /// (nothing is written then).
    pub fn record_card_evidence(
        &self,
        attempt_id: i64,
        job_id: i64,
        owner: &str,
        distance: Option<i64>,
        frame_secs: Option<f64>,
        host: Option<&str>,
    ) -> Result<bool> {
        let conn = self.pool.get()?;
        let changed = conn.execute(
            "UPDATE repair_attempts SET image_distance = ?, image_frame_secs = ?, image_host = ?
             WHERE id = ? AND job_id = ?
               AND EXISTS (SELECT 1 FROM queue WHERE id = ? AND lease_owner = ? AND status = 'RUNNING')",
            params![distance, frame_secs, host, attempt_id, job_id, job_id, owner],
        )?;
        Ok(changed == 1)
    }

    /// How many times MCR approved this recipe's video on `domain` (0 when it has no row there).
    pub fn recipe_site_approvals(&self, recipe_id: i64, domain: &str) -> Result<i64> {
        let conn = self.pool.get()?;
        let n: Option<i64> = conn
            .query_row(
                "SELECT approvals FROM recipe_sites WHERE recipe_id = ? AND domain = ?",
                params![recipe_id, domain],
                |r| r.get(0),
            )
            .optional()?;
        Ok(n.unwrap_or(0))
    }

    /// Whether MCR pressed «Νέα λήψη» on this job after a trusted recipe delivered it:
    /// its next run is held whatever the trust, so the same video cannot go on air twice
    /// unapproved (P10.16). Also after «Δοκιμή ξανά» on a waiting job whose
    /// trusted-recipe delivery was cut and may be in Dalet already (P11.2b):
    /// that attempt is `interrupted` and `superseded`. `retry_job` writes that
    /// pair; so does «Νέα λήψη» on a job whose attempt was still
    /// `auto_delivering` (it marks it `superseded`), followed by the next
    /// ordinary lease (which ends it `interrupted`).
    pub fn job_auto_delivery_superseded(&self, job_id: i64) -> Result<bool> {
        let conn = self.pool.get()?;
        Ok(conn.query_row(
            "SELECT EXISTS (SELECT 1 FROM repair_attempts WHERE job_id = ? AND outcome IN ('auto_delivered','auto_delivering','interrupted') AND mcr_decision = 'superseded')",
            params![job_id],
            |r| r.get(0),
        )?)
    }

    /// May a video this recipe found on `domain` skip MCR's approval (P10.16a)?
    /// Only when `min_approvals > 0`, the recipe is that exact one (ids are
    /// reused, so the hash must match), is not retired, and on this domain is
    /// Active with at least `min_approvals` MCR approvals, no rejection ever (the
    /// site row's count, and no attempt of this recipe there that MCR rejected for
    /// any reason: «Δεν είναι αξιοποιήσιμο» and «Άλλο» end the trust too) and its
    /// steps not barred there.
    pub fn recipe_trusted_on(&self, recipe_id: i64, recipe_hash: &str, domain: &str, min_approvals: i64) -> Result<bool> {
        if min_approvals <= 0 || recipe_hash.is_empty() || domain.is_empty() {
            return Ok(false);
        }
        let steps_hash: Option<String> = {
            let conn = self.pool.get()?;
            conn.query_row(
                "SELECT r.steps_hash FROM recipes r JOIN recipe_sites s ON s.recipe_id = r.id
                 WHERE r.id = ? AND r.hash = ? AND r.state <> 'retired' AND s.domain = ?
                   AND s.state = 'active' AND s.approvals >= ? AND s.rejections = 0
                   AND NOT EXISTS (SELECT 1 FROM repair_attempts a WHERE a.recipe_id = r.id AND a.recipe_hash = r.hash
                                   AND a.domain = s.domain AND a.mcr_decision = 'rejected')
                   AND NOT EXISTS (SELECT 1 FROM recipe_site_rejections x WHERE x.steps_hash = r.steps_hash AND x.domain = s.domain)",
                params![recipe_id, recipe_hash, domain, min_approvals],
                |r| r.get(0),
            )
            .optional()?
        };
        match steps_hash {
            Some(steps) => Ok(!self.recipe_steps_barred(&steps, domain)?),
            None => Ok(false),
        }
    }

    /// What MCR and the store say of a recipe that is not trusted yet (P28.2), for
    /// [`Self::recipe_trusted_on`]'s exact recipe on `domain`: its rejections are
    /// looked for in the same three places. `None`: gone, retired or another recipe.
    pub fn recipe_record_on(&self, recipe_id: i64, recipe_hash: &str, domain: &str) -> Result<Option<RecipeRecord>> {
        let row: Option<(String, bool, bool)> = {
            let conn = self.pool.get()?;
            conn.query_row(
                "SELECT r.steps_hash, r.origin = 'llm',
                        EXISTS (SELECT 1 FROM recipe_sites s WHERE s.recipe_id = r.id AND s.domain = ?1 AND s.rejections > 0)
                        OR EXISTS (SELECT 1 FROM repair_attempts a WHERE a.recipe_id = r.id AND a.recipe_hash = r.hash
                                   AND a.domain = ?1 AND a.mcr_decision = 'rejected')
                        OR EXISTS (SELECT 1 FROM recipe_site_rejections x WHERE x.steps_hash = r.steps_hash AND x.domain = ?1)
                 FROM recipes r WHERE r.id = ?2 AND r.hash = ?3 AND r.state <> 'retired'",
                params![domain, recipe_id, recipe_hash],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()?
        };
        let Some((steps, by_model, rejected)) = row else { return Ok(None) };
        Ok(Some(RecipeRecord { by_model, rejected: rejected || self.recipe_steps_barred(&steps, domain)? }))
    }

    /// Whether MCR ever refused a video of this job (P28.2): a held one, or one
    /// that was delivered without approval.
    pub fn job_had_wrong_video(&self, job_id: i64) -> Result<bool> {
        let conn = self.pool.get()?;
        Ok(conn.query_row(
            "SELECT EXISTS (SELECT 1 FROM repair_attempts WHERE job_id = ?1 AND mcr_decision = 'rejected')
                 OR EXISTS (SELECT 1 FROM held_outputs WHERE job_id = ?1 AND decision = 'rejected')
                 OR EXISTS (SELECT 1 FROM queue WHERE id = ?1 AND (auto_player_wrong = 1 OR first_error_code = 'REJECTED_BY_MCR'))",
            params![job_id],
            |r| r.get(0),
        )?)
    }

    /// The recipe's own full hash, or `None` when it is gone.
    pub fn recipe_hash_of(&self, recipe_id: i64) -> Result<Option<String>> {
        let conn = self.pool.get()?;
        Ok(conn
            .query_row("SELECT hash FROM recipes WHERE id = ?", params![recipe_id], |r| r.get(0))
            .optional()?)
    }

    /// `shipped` | `admin` | `llm`, or `None` when the recipe is gone.
    #[cfg(any(test, feature = "test-support"))]
    pub fn recipe_origin(&self, recipe_id: i64) -> Result<Option<String>> {
        let conn = self.pool.get()?;
        Ok(conn
            .query_row("SELECT origin FROM recipes WHERE id = ?", params![recipe_id], |r| r.get(0))
            .optional()?)
    }

    /// Every address MCR rejected for this job: the `held_url` of each of its
    /// attempts with `mcr_decision = 'rejected'`. An expired or approved hold
    /// is not in it.
    pub fn rejected_held_urls(&self, job_id: i64) -> Result<Vec<String>> {
        let conn = self.pool.get()?;
        rejected_urls_in(&conn, job_id)
    }

    /// Reserve one model call for local day `day` (`YYYY-MM-DD`) under `cap`
    /// calls per day, over all jobs. `false`: the cap is reached (nothing is
    /// counted). One immediate transaction, so concurrent jobs cannot both take
    /// the last call; the count is in the database, so a restart keeps it.
    pub fn reserve_llm_call(&self, day: &str, cap: u32) -> Result<bool> {
        let mut conn = self.pool.get()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        tx.execute("INSERT OR IGNORE INTO llm_usage (day, calls, tokens_in, tokens_out) VALUES (?, 0, 0, 0)", params![day])?;
        let calls: i64 = tx.query_row("SELECT calls FROM llm_usage WHERE day = ?", params![day], |r| r.get(0))?;
        if calls >= i64::from(cap) {
            return Ok(false);
        }
        tx.execute("UPDATE llm_usage SET calls = calls + 1 WHERE day = ?", params![day])?;
        tx.commit()?;
        Ok(true)
    }

    /// Add the tokens a model call used to the day's total.
    pub fn add_llm_tokens(&self, day: &str, tokens_in: u32, tokens_out: u32) -> Result<()> {
        let mut conn = self.pool.get()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        tx.execute("INSERT OR IGNORE INTO llm_usage (day, calls, tokens_in, tokens_out) VALUES (?, 0, 0, 0)", params![day])?;
        tx.execute(
            "UPDATE llm_usage SET tokens_in = tokens_in + ?, tokens_out = tokens_out + ? WHERE day = ?",
            params![i64::from(tokens_in), i64::from(tokens_out), day],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// The calls and tokens counted for `day`: (calls, tokens_in, tokens_out).
    pub fn llm_usage_for(&self, day: &str) -> Result<(i64, i64, i64)> {
        let conn = self.pool.get()?;
        Ok(conn
            .query_row("SELECT calls, tokens_in, tokens_out FROM llm_usage WHERE day = ?", params![day], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?))
            })
            .optional()?
            .unwrap_or((0, 0, 0)))
    }

    /// Was a page bundle with this hash sent to the model at or after `since`?
    pub fn llm_bundle_sent_since(&self, hash: &str, since: chrono::DateTime<Utc>) -> Result<bool> {
        let conn = self.pool.get()?;
        Ok(conn
            .query_row(
                "SELECT 1 FROM repair_llm_sent WHERE hash = ? AND at >= ?",
                params![hash, timestamps::format(since)],
                |_| Ok(()),
            )
            .optional()?
            .is_some())
    }

    /// Remember that a bundle was sent (a later send of the same hash replaces the time).
    pub fn record_llm_bundle(&self, hash: &str, domain: &str, now: chrono::DateTime<Utc>) -> Result<()> {
        let conn = self.pool.get()?;
        conn.execute(
            "INSERT INTO repair_llm_sent (hash, domain, at) VALUES (?, ?, ?)
             ON CONFLICT(hash) DO UPDATE SET domain = excluded.domain, at = excluded.at",
            params![hash, domain, timestamps::format(now)],
        )?;
        Ok(())
    }

    /// Repair attempts on `domain` since `since` that called the model and
    /// found nothing (not held, not shadow-found, not lost with the lease).
    pub fn llm_misses_since(&self, domain: &str, since: chrono::DateTime<Utc>) -> Result<u32> {
        let conn = self.pool.get()?;
        let n: i64 = conn.query_row(
            "SELECT COUNT(*) FROM repair_attempts
             WHERE domain = ? AND llm_calls > 0 AND started_at >= ?
               AND COALESCE(outcome, '') NOT IN ('held', 'shadow_found', 'lost')",
            params![domain, timestamps::format(since)],
            |r| r.get(0),
        )?;
        Ok(n.max(0) as u32)
    }

    /// Stop asking the model about `domain` until `until`.
    pub fn open_llm_breaker(&self, domain: &str, until: chrono::DateTime<Utc>) -> Result<()> {
        let conn = self.pool.get()?;
        conn.execute(
            "INSERT INTO site_stats (domain, llm_breaker_until, updated_at) VALUES (?, ?, ?)
             ON CONFLICT(domain) DO UPDATE SET llm_breaker_until = excluded.llm_breaker_until, updated_at = excluded.updated_at",
            params![domain.trim().to_lowercase(), timestamps::format(until), timestamps::now_string()],
        )?;
        Ok(())
    }

    /// Is the model rung shut for `domain` at `now`?
    pub fn llm_breaker_open(&self, domain: &str, now: chrono::DateTime<Utc>) -> Result<bool> {
        let conn = self.pool.get()?;
        let until: Option<Option<String>> = conn
            .query_row(
                "SELECT llm_breaker_until FROM site_stats WHERE domain = ?",
                params![domain.trim().to_lowercase()],
                |r| r.get(0),
            )
            .optional()?;
        Ok(until.flatten().and_then(|t| timestamps::parse_opt(Some(t))).is_some_and(|t| t > now))
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn close_llm_breaker(&self, domain: &str) -> Result<()> {
        let conn = self.pool.get()?;
        conn.execute(
            "UPDATE site_stats SET llm_breaker_until = NULL WHERE domain = ?",
            params![domain.trim().to_lowercase()],
        )?;
        Ok(())
    }

    /// Every site's model breaker closes (a new yt-dlp build is kept).
    pub fn close_all_llm_breakers(&self) -> Result<usize> {
        let conn = self.pool.get()?;
        Ok(conn.execute("UPDATE site_stats SET llm_breaker_until = NULL WHERE llm_breaker_until IS NOT NULL", [])?)
    }

    /// Retention: bundles sent before `sent_before` and day totals before day
    /// `usage_before` (`YYYY-MM-DD`).
    pub fn purge_llm_limits(&self, sent_before: chrono::DateTime<Utc>, usage_before: &str) -> Result<usize> {
        let conn = self.pool.get()?;
        let a = conn.execute("DELETE FROM repair_llm_sent WHERE at < ?", params![timestamps::format(sent_before)])?;
        let b = conn.execute("DELETE FROM llm_usage WHERE day < ?", params![usage_before])?;
        Ok(a + b)
    }

    /// Retention: attempts that started more than `days` days ago (their jobs'
    /// own deletion removes the rest). An automatic delivery of a job that still
    /// exists stays (P10.16b): it carries the «Λάθος βίντεο» card and the «Νέα λήψη» guard;
    /// so does a retried waiting delivery's `interrupted` + `superseded` attempt, the same guard (P11.2b).
    pub fn purge_repair_attempts(&self, days: i64) -> Result<usize> {
        let conn = self.pool.get()?;
        let cutoff = timestamps::format(Utc::now() - Duration::days(days));
        Ok(conn.execute(
            "DELETE FROM repair_attempts WHERE started_at < ?
               AND NOT ((COALESCE(outcome, '') IN ('auto_delivered','auto_delivering')
                         OR (COALESCE(outcome, '') = 'interrupted' AND COALESCE(mcr_decision, '') = 'superseded'))
                        AND EXISTS (SELECT 1 FROM queue q WHERE q.id = repair_attempts.job_id))",
            params![cutoff],
        )?)
    }

    /// The ladder is about to hand a trusted recipe's video to the delivery (P10.16b):
    /// the open attempt says so first, so a crash after the watchfolder rename still
    /// leaves the marker behind. `finish_attempt` overwrites it with the real outcome.
    pub fn mark_attempt_auto_delivering(&self, attempt_id: i64, recipe_id: i64, recipe_hash: &str, domain: &str, held_url: &str) -> Result<()> {
        let conn = self.pool.get()?;
        conn.execute(
            "UPDATE repair_attempts SET outcome = 'auto_delivering', recipe_id = ?, recipe_hash = ?, domain = ?, held_url = ? WHERE id = ?",
            params![recipe_id, recipe_hash, domain, held_url, attempt_id],
        )?;
        Ok(())
    }

    /// The marked candidate did not reach the watchfolder: the attempt is open again.
    pub fn clear_attempt_auto_delivering(&self, attempt_id: i64) -> Result<()> {
        let conn = self.pool.get()?;
        conn.execute(
            "UPDATE repair_attempts SET outcome = NULL WHERE id = ? AND outcome = 'auto_delivering'",
            params![attempt_id],
        )?;
        Ok(())
    }

    /// Store the videos offered to MCR for this job (`candidates_json`).
    pub fn set_candidates(&self, job_id: i64, candidates_json: Option<&str>) -> Result<()> {
        let conn = self.pool.get()?;
        conn.execute(
            "UPDATE queue SET candidates_json = ?, updated_at = ? WHERE id = ?",
            params![candidates_json, timestamps::now_string(), job_id],
        )?;
        Ok(())
    }

    /// Append to the job's timeline. Shown in the MCR job drawer.
    pub fn record_event(
        &self,
        job_id: i64,
        level: &str,
        stage: Option<JobStage>,
        message: &str,
    ) -> Result<()> {
        let conn = self.pool.get()?;
        conn.execute(
            "INSERT INTO job_events (job_id, at, stage, level, message) VALUES (?, ?, ?, ?, ?)",
            params![
                job_id,
                timestamps::now_string(),
                stage.map(|s| s.as_str()),
                level,
                message
            ],
        )?;
        Ok(())
    }

    /// The job's timeline, oldest first.
    pub fn get_job_events(&self, job_id: i64, limit: usize) -> Result<Vec<JobEvent>> {
        let conn = self.pool.get()?;
        let mut stmt = conn.prepare(
            "SELECT id, job_id, at, stage, level, message FROM job_events
             WHERE job_id = ? ORDER BY id ASC LIMIT ?",
        )?;
        let rows = stmt.query_map(params![job_id, limit as i64], |row| {
            Ok(JobEvent {
                id: row.get(0)?,
                job_id: row.get(1)?,
                at: timestamps::parse_opt(row.get(2).ok()),
                stage: row.get(3)?,
                level: row.get(4)?,
                message: row.get(5)?,
            })
        })?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    /// The newest `limit` lines of the job's timeline, oldest first: a job
    /// retried many times keeps its latest story, not its first.
    pub fn recent_job_events(&self, job_id: i64, limit: usize) -> Result<Vec<JobEvent>> {
        let conn = self.pool.get()?;
        let mut stmt = conn.prepare(
            "SELECT id, job_id, at, stage, level, message FROM (
                 SELECT * FROM job_events WHERE job_id = ? ORDER BY id DESC LIMIT ?
             ) ORDER BY id ASC",
        )?;
        let rows = stmt.query_map(params![job_id, limit as i64], |row| {
            Ok(JobEvent {
                id: row.get(0)?,
                job_id: row.get(1)?,
                at: timestamps::parse_opt(row.get(2).ok()),
                stage: row.get(3)?,
                level: row.get(4)?,
                message: row.get(5)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// Requeue jobs whose lease expired (plan P1.1).
    ///
    /// A lease expires when the worker died without releasing it -- a crash, a
    /// power cut, a `taskkill`. Jobs with attempts left and younger than the age
    /// limit go back to PENDING ([`CutRun::not_again`]); the rest go to
    /// REQUIRES_REVIEW so a human sees them rather than the daemon retrying the
    /// same failure forever.
    ///
    /// A lease also expires while the computer sleeps, with its run alive. So a job
    /// that a run of this process is still `busy` with, under whichever owner, is
    /// left exactly as it is, its attempts and age included (P25.8): that run's next
    /// heartbeat renews the lease, or its end settles the row.
    ///
    /// A row whose delivery marker the watchfolder cannot answer about is not
    /// requeued from scratch but waits for the watchfolder, whatever its attempts,
    /// and one whose marker proves the delivery is finished (P17.6): the rule
    /// start-up recovery applies. Blocking: the watchfolder is asked for up to
    /// 15 s per marker, outside any transaction. Each row is handled on its own:
    /// one that cannot be written is logged and left for the next tick.
    ///
    /// Returns `(requeued, sent_to_review)`.
    pub fn reap_expired_leases_except(&self, busy: &BusyJobs) -> Result<(usize, usize)> {
        self.reap_expired_leases_with(busy, MARKER_CHECK_TIMEOUT, inspect_marker_file)
    }

    /// [`Self::reap_expired_leases_except`] with no run in this process. Tests only:
    /// in the daemon it would give away a job whose run still works on it (P25.8).
    #[cfg(any(test, feature = "test-support"))]
    pub fn reap_expired_leases(&self) -> Result<(usize, usize)> {
        self.reap_expired_leases_except(&BusyJobs::new())
    }

    /// [`Self::reap_expired_leases_except`] with the marker look and its time limit passed in.
    fn reap_expired_leases_with(
        &self,
        busy: &BusyJobs,
        timeout: std::time::Duration,
        inspect: fn(String, u64) -> MarkerCheck,
    ) -> Result<(usize, usize)> {
        let mut conn = self.pool.get()?;
        let now = timestamps::now_string();

        // Read without a write transaction: the share is asked per row before any is opened.
        type MarkerColumns = (Option<String>, Option<i64>, Option<i64>);
        let expired: Vec<(i64, MarkerColumns)> = {
            let mut stmt = conn.prepare(
                "SELECT id, delivering_to, delivering_bytes, delivering_recorded FROM queue
                 WHERE status = 'RUNNING' AND lease_expires_at IS NOT NULL AND lease_expires_at < ?",
            )?;
            let rows = stmt.query_map(params![now], |r| Ok((r.get(0)?, (r.get(1)?, r.get(2)?, r.get(3)?))))?;
            rows.collect::<rusqlite::Result<Vec<_>>>()?
        };

        let (mut requeued, mut review) = (0usize, 0usize);
        for (id, (to, bytes, recorded)) in expired {
            // Asked per row, not once before the loop: the looks at the watchfolder take time.
            if busy.contains(id) {
                warn!("Job #{id}: the lease expired while its run still works here (the computer slept, or the database was busy); left to that run");
                continue;
            }
            let marker = marker_from_columns(to, bytes, recorded);
            match Self::reap_one_expired(&mut conn, id, marker, &now, self.retry_max_age, timeout, inspect) {
                Ok(Reaped::Requeued) => requeued += 1,
                Ok(Reaped::Review) => review += 1,
                Ok(Reaped::Finished | Reaped::Skipped) => {}
                Err(e) => error!("Lease reaper: job #{id} could not be handled: {e:#}"),
            }
        }
        Ok((requeued, review))
    }

    /// One expired row of the reaper: the marker is looked at first, outside any
    /// transaction; then, in one IMMEDIATE transaction, the row is checked to be
    /// still expired with that marker before anything is written.
    fn reap_one_expired(
        conn: &mut rusqlite::Connection,
        id: i64,
        marker: Option<(String, i64, bool)>,
        now: &str,
        max_age: Duration,
        timeout: std::time::Duration,
        inspect: fn(String, u64) -> MarkerCheck,
    ) -> Result<Reaped> {
        // The watchfolder is asked before the transaction opens: a UNC path can block.
        let check = Self::look_at_marker(marker.clone(), timeout, inspect);
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        // While the share was asked, the run may have renewed its lease, finished, been
        // cancelled or written another marker: then the look is stale and nothing is written.
        let row = tx
            .query_row(
                &format!(
                    "SELECT {} FROM queue
                     WHERE id = ? AND status = 'RUNNING' AND lease_expires_at IS NOT NULL AND lease_expires_at < ?",
                    CutRun::COLUMNS
                ),
                params![id, now],
                CutRun::from_row,
            )
            .optional()?;
        let Some(run) = row else {
            return Ok(Reaped::Skipped);
        };
        if run.marker != marker {
            return Ok(Reaped::Skipped);
        }
        // Already in the watchfolder: finishing it is the only safe
        // recovery, a requeue would put a second copy on air.
        let unknown = matches!(check, Some(MarkerCheck::Unknown { .. }));
        if Self::recover_if_delivered(&tx, id, now, check.as_ref(), RecoveryCause::LeaseExpired, unknown)? {
            tx.commit()?;
            count_finished(JobStatus::Completed);
            return Ok(Reaped::Finished);
        }
        if !run.waiting {
            if let Some(MarkerCheck::Unknown { path, reason }) = &check {
                // The rename may have happened and the share cannot say: the row waits for
                // the watchfolder (P11.2b), never requeued from scratch nor sent to review.
                Self::wait_for_the_watchfolder(&tx, id, now, path, reason, "The lease expired", "the lease expired")?;
                tx.commit()?;
                return Ok(Reaped::Requeued);
            }
            if let (Some(MarkerCheck::Missing), Some((path, _, _))) = (&check, &marker) {
                // Dalet may already have taken the file (P17.68): review, never a requeue.
                Self::review_missing_delivery(&tx, id, now, path, "the lease expired")?;
                tx.commit()?;
                count_finished(JobStatus::RequiresReview);
                return Ok(Reaped::Review);
            }
        }
        if let Some(why) = run.not_again(max_age) {
            Self::review_cut_run(&tx, id, now, "Lease expired", &why, run.attempts, max_age)?;
            tx.commit()?;
            count_finished(JobStatus::RequiresReview);
            return Ok(Reaped::Review);
        }
        tx.execute(
            "UPDATE queue SET status='PENDING', stage='QUEUED', url_normalized=omni_normalize(url), lease_owner=NULL,
             lease_expires_at=NULL, progress=0.0, updated_at=? WHERE id=?",
            params![now, id],
        )?;
        tx.execute(
            "INSERT INTO job_events (job_id, at, stage, level, message) VALUES (?, ?, 'QUEUED', 'WARN', ?)",
            params![
                id,
                now,
                format!("Lease expired; requeued (attempt {}/{})", run.attempts, run.max_attempts)
            ],
        )?;
        tx.commit()?;
        Ok(Reaped::Requeued)
    }

    /// A cut run that may not start again on its own (P25.7) goes to review as
    /// LEASE_EXPIRED, any delivery marker kept. `cut` starts both texts and names
    /// what ended the run ("Lease expired").
    fn review_cut_run(
        tx: &rusqlite::Connection,
        id: i64,
        now: &str,
        cut: &str,
        why: &NotAgain,
        attempts: i32,
        max_age: Duration,
    ) -> Result<()> {
        let (message, event) = match why {
            NotAgain::Attempts => (
                format!("{cut} after {attempts} attempts without completing"),
                format!("{cut}; attempts exhausted, sent to review"),
            ),
            NotAgain::Age => {
                let line = format!(
                    "{cut}; the job is older than {} minutes, so it is not retried automatically",
                    max_age.num_minutes()
                );
                (line.clone(), format!("{line}; sent to review"))
            }
        };
        tx.execute(
            "UPDATE queue SET status='REQUIRES_REVIEW', lease_owner=NULL, lease_expires_at=NULL,
             error_code='LEASE_EXPIRED', first_error_code = COALESCE(first_error_code, 'LEASE_EXPIRED'),
             error_message=?, updated_at=? WHERE id=?",
            params![message, now, id],
        )?;
        tx.execute(
            "INSERT INTO job_events (job_id, at, stage, level, message) VALUES (?, ?, NULL, 'ERROR', ?)",
            params![id, now, event],
        )?;
        Ok(())
    }

    /// A RUNNING row whose marker the share cannot answer about (P11.2b) waits for
    /// the watchfolder: the rename may have happened, so a requeue could put a second
    /// copy on air. Marker kept; the delivery after the wait asks the marker first.
    /// The run's workspace is not trusted, so nothing is `ready_*`: a job that must
    /// still deliver runs again from its link. Not leased again for 30 s; the attempt
    /// the lost lease spent is not given back. `opening` starts the event's sentence
    /// ("The daemon restarted"), `before` ends the log line ("the restart").
    fn wait_for_the_watchfolder(
        tx: &rusqlite::Connection,
        id: i64,
        now: &str,
        path: &str,
        reason: &str,
        opening: &str,
        before: &str,
    ) -> Result<()> {
        let name = marker_file_name(path);
        let line = format!("{opening} while delivering {name}; waiting for the watchfolder to answer");
        warn!("Job #{id}: cannot tell whether {name} was delivered before {before}: {reason}");
        tx.execute(
            "UPDATE queue SET status='PENDING', stage='QUEUED', url_normalized=omni_normalize(url), lease_owner=NULL, lease_expires_at=NULL,
             not_before=?, progress=0.0, speed='0 Mbps', eta='--:--', delivery_wait=1,
             ready_path=NULL, ready_bytes=NULL, ready_sha256=NULL, ready_at=NULL,
             error_code='DELIVERY_FAILED', first_error_code = COALESCE(first_error_code, 'DELIVERY_FAILED'),
             error_message=?, updated_at=?
             WHERE id=?",
            params![timestamps::format(Utc::now() + Duration::seconds(30)), line, now, id],
        )?;
        tx.execute(
            "INSERT INTO job_events (job_id, at, stage, level, message) VALUES (?, ?, 'QUEUED', 'WARN', ?)",
            params![id, now, line],
        )?;
        tx.execute(
            "INSERT INTO audit_logs (level, category, message, timestamp) VALUES ('WARN', 'DELIVERY', ?, ?)",
            params![format!("Job {id}: {line}"), now],
        )?;
        Ok(())
    }

    /// A RUNNING row that does not wait, cut between its marker and the recorded
    /// delivery, whose file the watchfolder answers it does not have (P17.68): the
    /// rename may have landed and Dalet taken the file, so a requeue could put a
    /// second copy on air. It goes to review as DELIVERY_UNCONFIRMED with the words
    /// the waited path uses for the same state (`earlier_rename`, P11.2a), the
    /// marker kept, for MCR to check Dalet; no new attempt. `cause` names what cut
    /// the run in the audit row ("the daemon restarted").
    fn review_missing_delivery(tx: &rusqlite::Connection, id: i64, now: &str, path: &str, cause: &str) -> Result<()> {
        let name = marker_file_name(path);
        let message = format!(
            "The delivery of {name} was interrupted and the file is not in the watchfolder now. Check Dalet for {name} before retrying"
        );
        tx.execute(
            "UPDATE queue SET status='REQUIRES_REVIEW', lease_owner=NULL, lease_expires_at=NULL,
             error_code='DELIVERY_UNCONFIRMED', first_error_code = COALESCE(first_error_code, 'DELIVERY_UNCONFIRMED'),
             error_message=?, completed_at=?, updated_at=?
             WHERE id=? AND status='RUNNING'",
            params![message, now, now, id],
        )?;
        tx.execute(
            "INSERT INTO job_events (job_id, at, stage, level, message) VALUES (?, ?, 'DELIVER', 'ERROR', ?)",
            params![id, now, message],
        )?;
        tx.execute(
            "INSERT INTO audit_logs (level, category, message, timestamp) VALUES ('WARN', 'DELIVERY', ?, ?)",
            params![format!("Job {id}: {cause} while delivering {name}; sent to review, not requeued"), now],
        )?;
        Self::close_waiting_auto_delivery(tx, id, now)?;
        Ok(())
    }

    /// Requeue jobs this host was running when it died (plan P1.1, defect D-02).
    ///
    /// Called once at start-up, before the worker pool starts. Without it, a
    /// crash during a transcode strands the job in RUNNING forever: no worker
    /// owns it, no lease will expire that anyone is watching, and the operator
    /// sees a job that has been "transcoding" since Tuesday.
    ///
    /// Only this host's jobs are touched, so two daemons sharing a database
    /// never steal each other's work.
    ///
    /// The count of rows put back in the queue; `Err` when any row could not be
    /// recovered ([`Self::recover_on_startup_report`] says which).
    pub fn recover_on_startup(&self, hostname: &str) -> Result<usize> {
        let report = self.recover_on_startup_report(hostname)?;
        match report.failed.first() {
            None => Ok(report.requeued),
            Some((id, reason)) => Err(anyhow::anyhow!(
                "{} job(s) could not be recovered after the restart; the first, #{id}: {reason}",
                report.failed.len()
            )),
        }
    }

    /// [`Self::recover_on_startup`], row by row (P17.6): a row that cannot be
    /// recovered is rolled back, named in [`Recovery::failed`] and stays RUNNING,
    /// and the rows after it are still recovered. `Err` only when the rows
    /// cannot be listed at all.
    pub fn recover_on_startup_report(&self, hostname: &str) -> Result<Recovery> {
        self.recover_on_startup_with(hostname, MARKER_CHECK_TIMEOUT, inspect_marker_file)
    }

    /// [`Self::recover_on_startup_report`] with the marker look and its time limit passed in.
    fn recover_on_startup_with(
        &self,
        hostname: &str,
        timeout: std::time::Duration,
        inspect: fn(String, u64) -> MarkerCheck,
    ) -> Result<Recovery> {
        let mut conn = self.pool.get()?;
        let now = timestamps::now_string();
        let prefix = format!("{hostname}:%");

        let ids: Vec<i64> = {
            let mut stmt = conn.prepare("SELECT id FROM queue WHERE status = 'RUNNING' AND lease_owner LIKE ?")?;
            let rows = stmt.query_map(params![prefix], |r| r.get(0))?;
            rows.collect::<rusqlite::Result<Vec<_>>>()?
        };

        let mut report = Recovery { found: ids.len(), ..Recovery::default() };
        for &id in &ids {
            // A row that fails is rolled back (its transaction is dropped) and stays RUNNING.
            match Self::recover_one_on_startup(&mut conn, id, &prefix, &now, self.retry_max_age, timeout, inspect) {
                Ok(Recovered::Finished) => report.finished += 1,
                Ok(Recovered::Requeued) => report.requeued += 1,
                Ok(Recovered::Review) => report.reviewed += 1,
                Ok(Recovered::Skipped) => report.skipped += 1,
                Err(e) => {
                    let reason = format!("{e:#}");
                    warn!("Job #{id}: could not be recovered after the restart: {reason}");
                    report.failed.push((id, reason));
                }
            }
        }
        if !ids.is_empty() {
            let line = format!(
                "Recovered {} orphaned job(s) after restart ({} requeued, {} to review)",
                ids.len(),
                report.requeued,
                report.reviewed
            );
            if let Err(e) = self.log_audit("WARN", "QUEUE", &line) {
                warn!("Could not write the recovery audit line ({line}): {e:#}");
            }
        }
        Ok(report)
    }

    /// One of this host's RUNNING rows at start-up (`prefix` is the host's
    /// `lease_owner` pattern): finished as delivered, put back in the queue, sent
    /// to review, or skipped when it changed while the watchfolder was asked.
    fn recover_one_on_startup(
        conn: &mut rusqlite::Connection,
        id: i64,
        prefix: &str,
        now: &str,
        max_age: Duration,
        timeout: std::time::Duration,
        inspect: fn(String, u64) -> MarkerCheck,
    ) -> Result<Recovered> {
        // The watchfolder is asked before the transaction opens: a UNC path can block.
        let marker = Self::read_delivery_marker(conn, id)?;
        let check = Self::look_at_marker(marker.clone(), timeout, inspect);
        // Each job's change and its event land together or not at all.
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        // The panels are up during recovery: MCR may have cancelled the job, or the marker
        // changed, while the share was asked. Then the look is stale and nothing is written.
        let row = tx
            .query_row(
                &format!("SELECT {} FROM queue WHERE id = ? AND status = 'RUNNING' AND lease_owner LIKE ?", CutRun::COLUMNS),
                params![id, prefix],
                CutRun::from_row,
            )
            .optional()?;
        let Some(run) = row else {
            return Ok(Recovered::Skipped);
        };
        if run.marker != marker {
            return Ok(Recovered::Skipped);
        }
        // A marker the share cannot answer about makes the row wait below (P11.2b): it is
        // recovered as a waiting row, so a trusted recipe's marker survives until the wait ends.
        let unknown = matches!(check, Some(MarkerCheck::Unknown { .. }));
        if Self::recover_if_delivered(&tx, id, now, check.as_ref(), RecoveryCause::Restart, run.waiting || unknown)? {
            tx.commit()?;
            count_finished(JobStatus::Completed);
            return Ok(Recovered::Finished);
        }
        if run.waiting {
            // Its finished video waits for the watchfolder (P11.2a): the daemon stopped
            // between parking it and the requeue, or while delivering it after the wait.
            // It waits again, marker and file kept; the delivery after the wait asks the
            // marker first, so neither an unreadable share nor a rename that landed sends
            // it to review or delivers it twice. The attempt was given back when it parked.
            tx.execute(
                "UPDATE queue SET status='PENDING', stage='QUEUED', url_normalized=omni_normalize(url), lease_owner=NULL,
                 lease_expires_at=NULL, not_before=NULL, progress=0.0, speed='0 Mbps', eta='--:--',
                 error_code='DELIVERY_FAILED', first_error_code = COALESCE(first_error_code, 'DELIVERY_FAILED'),
                 updated_at=?
                 WHERE id=?",
                params![now, id],
            )?;
            tx.execute(
                "INSERT INTO job_events (job_id, at, stage, level, message) VALUES (?, ?, 'QUEUED', 'WARN', ?)",
                params![id, now, "Recovered after daemon restart; the finished video still waits for the watchfolder"],
            )?;
            tx.commit()?;
            return Ok(Recovered::Requeued);
        }
        if let Some(MarkerCheck::Unknown { path, reason }) = &check {
            // The rename may have happened and the share cannot say (it did not answer, or
            // not in time): the job waits for the watchfolder instead of a requeue.
            Self::wait_for_the_watchfolder(&tx, id, now, path, reason, "The daemon restarted", "the restart")?;
            tx.commit()?;
            return Ok(Recovered::Requeued);
        }
        if let (Some(MarkerCheck::Missing), Some((path, _, _))) = (&check, &marker) {
            // Dalet may already have taken the file (P17.68): review, never a requeue.
            Self::review_missing_delivery(&tx, id, now, path, "the daemon restarted")?;
            tx.commit()?;
            count_finished(JobStatus::RequiresReview);
            return Ok(Recovered::Review);
        }
        // Without the bound a job that crashes the program would run at every start, for ever (P25.7).
        let stopped = run.not_again(max_age);
        if let Some(why) = &stopped {
            Self::review_cut_run(&tx, id, now, "Interrupted by a daemon restart", why, run.attempts, max_age)?;
        } else {
            tx.execute(
                "UPDATE queue SET status='PENDING', stage='QUEUED', url_normalized=omni_normalize(url), lease_owner=NULL,
                 lease_expires_at=NULL, progress=0.0, speed='0 Mbps', eta='--:--',
                 delivering_to=NULL, delivering_bytes=NULL, updated_at=?
                 WHERE id=?",
                params![now, id],
            )?;
            tx.execute(
                "INSERT INTO job_events (job_id, at, stage, level, message) VALUES (?, ?, 'QUEUED', 'WARN', ?)",
                params![id, now, "Recovered after daemon restart; requeued"],
            )?;
        }
        if let Some(MarkerCheck::WrongSize { path, found, expected }) = &check {
            let (stage, so) = if stopped.is_some() { (None, "") } else { (Some("QUEUED"), ", so the job was requeued") };
            tx.execute(
                "INSERT INTO job_events (job_id, at, stage, level, message) VALUES (?, ?, ?, 'WARN', ?)",
                params![
                    id,
                    now,
                    stage,
                    format!("{} is in the watchfolder with {found} bytes, not the {expected} this job was delivering; it is not treated as this job's video{so}. Check Dalet for a duplicate", marker_file_name(path))
                ],
            )?;
        }
        tx.commit()?;
        if stopped.is_some() {
            count_finished(JobStatus::RequiresReview);
            return Ok(Recovered::Review);
        }
        Ok(Recovered::Requeued)
    }

    /// A RUNNING job whose video is provably in the watchfolder is finished as
    /// COMPLETED instead of requeued (plan P1.7): a requeue would deliver it a
    /// second time as `_1`. Provable means stage ARCHIVE alone: a lease always
    /// resets the stage to EXTRACT, and the engine enters ARCHIVE only after the
    /// watchfolder rename and the recorded file, so ARCHIVE can only mean this
    /// run delivered. A DELIVER row is not recovered even with a `file_path`
    /// (it may be stale from an earlier attempt, and losing a video is worse
    /// than a duplicate); it requeues as ever. A job whose held output is
    /// approved keeps its own idempotent re-delivery. `delivered_at` is left
    /// as it is: the moment of delivery is not known. The update and its event
    /// are one transaction when `conn` is one.
    ///
    /// The other proof is the `delivering_to` marker (P1.22): when the caller
    /// looked at it (`check` is `Some`: start-up recovery, the lease reaper
    /// (P17.6), a run's internal error) a marker whose file is at that path with
    /// that size means the rename happened, at any stage and for a held delivery
    /// too, so the job is finished with that file recorded (and its held row
    /// delivered). A marker is written only by the run that holds the lease (a new
    /// lease clears it unless the job waits), so it is this run's.
    ///
    /// `cause` only words the events of the marker case: a restart, a run's
    /// internal error at a delivering stage (P11.8), or an expired lease.
    ///
    /// `will_wait`: the caller makes the row wait for the watchfolder when it is
    /// not finished here (start-up recovery or the reaper, of a marker the share
    /// cannot answer about, P11.2b). Such a row is treated as one that already waits: its
    /// automatic-delivery marker stays and no "check Dalet" warning is written,
    /// since nothing has been judged yet.
    fn recover_if_delivered(
        conn: &rusqlite::Connection,
        id: i64,
        now: &str,
        check: Option<&MarkerCheck>,
        cause: RecoveryCause,
        will_wait: bool,
    ) -> Result<bool> {
        // A video that waited for the watchfolder (P11.2a) and is found delivered waits no more.
        let mut changed = conn.execute(
            "UPDATE queue SET status='COMPLETED', stage='DONE', lease_owner=NULL,
             lease_expires_at=NULL, progress=100.0, completed_at=?, error_code=NULL, error_message=NULL,
             delivering_to=NULL, delivering_bytes=NULL,
             delivery_wait=0, ready_path=NULL, ready_bytes=NULL, ready_sha256=NULL, ready_at=NULL, updated_at=?
             WHERE id=? AND status='RUNNING' AND stage = 'ARCHIVE'
               AND NOT EXISTS (SELECT 1 FROM held_outputs h WHERE h.job_id = queue.id AND h.decision = 'approved')",
            params![now, now, id],
        )?;
        if changed == 1 {
            conn.execute(
                "INSERT INTO job_events (job_id, at, stage, level, message) VALUES (?, ?, 'DONE', 'WARN', ?)",
                params![id, now, "RECOVERED_AFTER_DELIVERY: the video was already in the watchfolder; finished, not requeued"],
            )?;
        } else if let Some(delivered) = check.filter(|c| matches!(c, MarkerCheck::Delivered { .. } | MarkerCheck::Recorded { .. })) {
            let (path, recorded) = match delivered {
                MarkerCheck::Delivered { path } => (path, false),
                MarkerCheck::Recorded { path } => (path, true),
                _ => unreachable!("filtered above"),
            };
            changed = conn.execute(
                "UPDATE queue SET status='COMPLETED', stage='DONE', lease_owner=NULL,
                 lease_expires_at=NULL, progress=100.0, completed_at=?, error_code=NULL, error_message=NULL,
                 file_path=?, delivering_to=NULL, delivering_bytes=NULL,
                 delivery_wait=0, ready_path=NULL, ready_bytes=NULL, ready_sha256=NULL, ready_at=NULL, updated_at=?
                 WHERE id=? AND status='RUNNING'",
                params![now, path, now, id],
            )?;
            if changed == 1 {
                let name = marker_file_name(path);
                conn.execute(
                    "UPDATE held_outputs SET decision = 'delivered', decided_at = ?, delivered_path = ?
                     WHERE job_id = ? AND decision = 'approved'",
                    params![now, path, id],
                )?;
                let (after, what) = match cause {
                    RecoveryCause::Restart => ("a restart", "restart"),
                    RecoveryCause::InternalError => ("an internal error", "internal error"),
                    RecoveryCause::LeaseExpired => ("an expired lease", "lease expired"),
                };
                let (event, audit) = if recorded {
                    (
                        format!("Recovered after {after}: already delivered as {name}; archive skipped"),
                        format!("Job {id}: {what} after the delivery was recorded; {name} was already delivered, so the job was finished, not requeued"),
                    )
                } else {
                    (
                        format!("Recovered after {after}: already delivered to the watchfolder as {name}; archive skipped"),
                        format!("Job {id}: {what} after the rename; {name} was already in the watchfolder, so the job was finished, not requeued"),
                    )
                };
                conn.execute(
                    "INSERT INTO job_events (job_id, at, stage, level, message) VALUES (?, ?, 'DONE', 'WARN', ?)",
                    params![id, now, event],
                )?;
                conn.execute(
                    "INSERT INTO audit_logs (level, category, message, timestamp) VALUES ('WARN', 'DELIVERY', ?, ?)",
                    params![audit, now],
                )?;
            }
        }
        if changed == 1 {
            // Both completions above are guarded by status RUNNING, so a job is counted once.
            record_outcome_best_effort(conn, id, "delivered", now, false);
            // A trusted recipe's delivery that a crash cut short: the marker the ladder wrote
            // before the pipeline ran becomes the outcome, and MCR is told (P10.16b).
            let marked = conn.execute(
                "UPDATE repair_attempts SET outcome = 'auto_delivered'
                 WHERE id = (SELECT id FROM repair_attempts WHERE job_id = ? ORDER BY id DESC LIMIT 1)
                   AND outcome = 'auto_delivering'",
                params![id],
            )?;
            if marked == 1 {
                conn.execute(
                    "INSERT INTO job_events (job_id, at, stage, level, message) VALUES (?, ?, 'DONE', 'WARN', ?)",
                    params![id, now, "Παραδόθηκε χωρίς έγκριση: αυτόματη επισκευή (ανάκτηση μετά από διακοπή)"],
                )?;
                conn.execute(
                    "INSERT INTO audit_logs (level, category, message, timestamp) VALUES ('WARN', 'REPAIR', ?, ?)",
                    params![format!("Job {id}: delivered without approval by the repair; recovered after an interruption"), now],
                )?;
            }
        }
        // A video that waits for the watchfolder (P11.2a) keeps its marker: its delivery is not
        // over, and the delivery after the wait asks the watchfolder before it copies.
        if changed == 0 {
            let waiting: bool = will_wait
                || conn
                    .query_row("SELECT delivery_wait = 1 FROM queue WHERE id = ?", params![id], |r| r.get(0))
                    .optional()?
                    .unwrap_or(false);
            if waiting {
                return Ok(false);
            }
        }
        // Any marker still left belongs to a run that stopped before ARCHIVE: it must never read
        // as an automatic delivery later (P10.16b). At DELIVER the rename may already have
        // happened (or ARCHIVE is off), so MCR is warned to look in the watchfolder.
        if changed == 0 {
            let at_deliver: bool = conn
                .query_row(
                    "SELECT EXISTS (SELECT 1 FROM queue q JOIN repair_attempts a ON a.job_id = q.id
                     WHERE q.id = ? AND q.stage = 'DELIVER' AND a.outcome = 'auto_delivering')",
                    params![id],
                    |r| r.get(0),
                )?;
            if at_deliver {
                Self::note_interrupted_auto_delivery(conn, id, now)?;
            }
        }
        conn.execute(
            "UPDATE repair_attempts SET outcome = 'interrupted' WHERE job_id = ? AND outcome = 'auto_delivering'",
            params![id],
        )?;
        Ok(changed == 1)
    }

    /// MCR's note that a trusted recipe's delivery without approval was cut at
    /// DELIVER and may already be in the watchfolder (P10.16b): a WARN job event
    /// and a WARN REPAIR audit row. The caller ends the attempt's marker.
    fn note_interrupted_auto_delivery(conn: &rusqlite::Connection, id: i64, now: &str) -> Result<()> {
        conn.execute(
            "INSERT INTO job_events (job_id, at, stage, level, message) VALUES (?, ?, 'DELIVER', 'WARN', ?)",
            params![id, now, "Διακοπή κατά την αυτόματη παράδοση χωρίς έγκριση: ελέγξτε αν το βίντεο είναι ήδη στο Dalet"],
        )?;
        conn.execute(
            "INSERT INTO audit_logs (level, category, message, timestamp) VALUES ('WARN', 'REPAIR', ?, ?)",
            params![format!("Job {id}: interrupted at DELIVER during a trusted recipe's delivery without approval; the video may already be in the watchfolder"), now],
        )?;
        Ok(())
    }

    /// The run holding the lease hit an internal error (a panic) while the job was
    /// at DELIVER, ARCHIVE or DONE (P11.8). The rename may already have happened, so
    /// the job is never requeued: the rule start-up recovery applies decides. A
    /// marker whose file is in the watchfolder whole, a recorded delivery, or stage
    /// ARCHIVE finishes it COMPLETED exactly as recovery does; anything else goes to
    /// REQUIRES_REVIEW with DELIVERY_UNCONFIRMED (P11.2b), the marker kept, for MCR to check Dalet.
    /// Only while `owner` holds the lease (checked in the same IMMEDIATE transaction);
    /// otherwise nothing is written. Blocking: looks at the watchfolder for up to
    /// 15 s first, outside the transaction.
    pub fn settle_after_delivery_panic(&self, id: i64, owner: &str) -> Result<DeliverySettled> {
        let mut conn = self.pool.get()?;
        // The watchfolder is asked before the transaction opens: a UNC path can block.
        let check = Self::check_delivery_marker_with(&conn, id, MARKER_CHECK_TIMEOUT, inspect_marker_file)?;
        let now = timestamps::now_string();
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let ours: bool = tx.query_row(
            "SELECT EXISTS (SELECT 1 FROM queue WHERE id = ? AND lease_owner = ? AND status = 'RUNNING')",
            params![id, owner],
            |r| r.get(0),
        )?;
        if !ours {
            return Ok(DeliverySettled::NotOurs);
        }
        if Self::recover_if_delivered(&tx, id, &now, check.as_ref(), RecoveryCause::InternalError, false)? {
            tx.commit()?;
            count_finished(JobStatus::Completed);
            return Ok(DeliverySettled::Completed);
        }
        let marker: Option<String> = tx
            .query_row("SELECT delivering_to FROM queue WHERE id = ?", params![id], |r| r.get(0))?;
        let name = marker.filter(|p| !p.is_empty()).map(|p| marker_file_name(&p)).unwrap_or_else(|| "the video".to_string());
        let seen = match &check {
            Some(MarkerCheck::Missing) => "the watchfolder does not have it".to_string(),
            Some(MarkerCheck::WrongSize { found, expected, .. }) => {
                format!("the watchfolder has a file of {found} bytes there, not the {expected} this job was delivering")
            }
            Some(MarkerCheck::Unknown { reason, .. }) => {
                warn!("Job #{id}: cannot tell whether {name} was delivered before the internal error: {reason}");
                "the watchfolder cannot be read".to_string()
            }
            _ => "no delivery to the watchfolder was recorded".to_string(),
        };
        let n = tx.execute(
            "UPDATE queue SET status='REQUIRES_REVIEW', lease_owner=NULL, lease_expires_at=NULL,
             error_code='DELIVERY_UNCONFIRMED', first_error_code = COALESCE(first_error_code, 'DELIVERY_UNCONFIRMED'),
             error_message=?, updated_at=?
             WHERE id=? AND lease_owner=? AND status='RUNNING'",
            params![
                format!("An internal error happened while delivering {name}; check Dalet before retrying"),
                now,
                id,
                owner
            ],
        )?;
        if n != 1 {
            return Ok(DeliverySettled::NotOurs);
        }
        tx.execute(
            "INSERT INTO job_events (job_id, at, stage, level, message) VALUES (?, ?, 'DELIVER', 'ERROR', ?)",
            params![id, now, format!("Internal error during delivery of {name}; {seen}. Not requeued")],
        )?;
        tx.execute(
            "INSERT INTO audit_logs (level, category, message, timestamp) VALUES ('WARN', 'DELIVERY', ?, ?)",
            params![format!("Job {id}: internal error during delivery of {name}; sent to review, not requeued"), now],
        )?;
        // A waiting trusted-recipe delivery keeps its marker through `recover_if_delivered`;
        // it ends here, with MCR's note (P11.2b). A row that did not wait was already
        // closed there, so this finds nothing and writes nothing twice.
        Self::close_waiting_auto_delivery(&tx, id, &now)?;
        tx.commit()?;
        count_finished(JobStatus::RequiresReview);
        Ok(DeliverySettled::Review)
    }

    /// Tests only (P17.55): sets any status with no lease, event or outcome row.
    #[cfg(any(test, feature = "test-support"))]
    pub fn update_job_status(&self, id: i64, status: JobStatus, error_message: Option<&str>, file_path: Option<&str>, duration: Option<f64>) -> Result<()> {
        let conn = self.pool.get()?;
        conn.execute(
            r#"
            UPDATE queue
            SET status = ?1,
                -- Back to PENDING: the key of the link by today's rules (P14.8c).
                url_normalized = CASE WHEN ?1 = 'PENDING' THEN omni_normalize(url) ELSE url_normalized END,
                error_message = COALESCE(?2, error_message),
                file_path = COALESCE(?3, file_path),
                duration_secs = COALESCE(?4, duration_secs),
                updated_at = strftime('%Y-%m-%dT%H:%M:%fZ','now')
            WHERE id = ?5
            "#,
            params![status.as_str(), error_message, file_path, duration, id],
        )?;
        Ok(())
    }

    /// Record the delivered file and its duration on a job, without touching
    /// its status: the worker holding the lease decides the terminal status
    /// (`finish`). Only the lease holder may write it. The `delivering_to`
    /// marker is left for `finish` to clear: until then a crash is still a
    /// delivery that must not be repeated (P1.22). A video that waited for the
    /// watchfolder (P11.2a) stops waiting in the same write.
    pub fn set_delivered_file(&self, id: i64, owner: &str, file_path: &str, duration: f64) -> Result<bool> {
        let conn = self.pool.get()?;
        let n = conn.execute(
            "UPDATE queue SET file_path = ?, duration_secs = ?, updated_at = ?,
                    delivering_recorded = CASE WHEN delivering_to = ? THEN 1 ELSE delivering_recorded END,
                    delivery_wait = 0, ready_path = NULL, ready_bytes = NULL, ready_sha256 = NULL, ready_at = NULL
             WHERE id = ? AND lease_owner = ? AND status = 'RUNNING'",
            params![file_path, duration, timestamps::now_string(), file_path, id, owner],
        )?;
        Ok(n == 1)
    }

    /// Record where the lease holder is about to rename a finished file, and its
    /// size, immediately before the rename into the watchfolder (P1.22). A job
    /// found RUNNING at start-up with a file of that size at that path was
    /// delivered and is finished, not requeued. The marker stays until the job
    /// finishes (`finish`, `finish_held_delivery`) or is leased again. Only the
    /// lease holder may write it; `false` when the lease is gone (nothing written).
    pub fn mark_delivering(&self, id: i64, owner: &str, path: &str, bytes: u64) -> Result<bool> {
        let conn = self.pool.get()?;
        let n = conn.execute(
            "UPDATE queue SET delivering_to = ?, delivering_bytes = ?, delivering_recorded = 0, updated_at = ?
             WHERE id = ? AND lease_owner = ? AND status = 'RUNNING'",
            params![path, bytes as i64, timestamps::now_string(), id, owner],
        )?;
        Ok(n == 1)
    }

    /// What the watchfolder says about a job's `delivering_to` marker. Does file
    /// I/O (a UNC path may block), so never inside a transaction.
    fn check_delivery_marker_with(
        conn: &rusqlite::Connection,
        id: i64,
        timeout: std::time::Duration,
        inspect: fn(String, u64) -> MarkerCheck,
    ) -> Result<Option<MarkerCheck>> {
        let marker = Self::read_delivery_marker(conn, id)?;
        Ok(Self::look_at_marker(marker, timeout, inspect))
    }

    /// Job `id`'s marker: path, size, and whether the delivery of that very path was recorded.
    fn read_delivery_marker(conn: &rusqlite::Connection, id: i64) -> Result<Option<(String, i64, bool)>> {
        let marker: Option<(Option<String>, Option<i64>, Option<i64>)> = conn
            .query_row(
                "SELECT delivering_to, delivering_bytes, delivering_recorded FROM queue WHERE id = ?",
                params![id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()?;
        Ok(marker.and_then(|(p, b, rec)| marker_from_columns(p, b, rec)))
    }

    /// What the watchfolder says about `marker` (file I/O, no database).
    fn look_at_marker(
        marker: Option<(String, i64, bool)>,
        timeout: std::time::Duration,
        inspect: fn(String, u64) -> MarkerCheck,
    ) -> Option<MarkerCheck> {
        let (path, expected, recorded) = marker?;
        if recorded {
            // This attempt wrote the delivered path right after the rename. MCR moves
            // files out of the watchfolder by hand, so a missing file proves nothing.
            return Some(MarkerCheck::Recorded { path });
        }
        let expected = expected.max(0) as u64;
        // A UNC path can hang for the better part of a minute: the look runs on its own
        // thread, and a share that does not answer in time is "unknown", not "absent".
        let probe_path = path.clone();
        let looked = run_with_timeout(timeout, move || inspect(probe_path, expected));
        Some(looked.unwrap_or_else(|| MarkerCheck::Unknown {
            path,
            reason: format!("no answer from the watchfolder within {} ms", timeout.as_millis()),
        }))
    }

    /// Progress of the run that holds the lease; a run that lost it writes
    /// nothing and sends no event. False when nothing was written.
    pub fn update_job_progress(&self, id: i64, owner: &str, progress: f64, speed: &str, eta: &str) -> Result<bool> {
        let conn = self.pool.get()?;
        let n = conn.execute(
            "UPDATE queue SET progress = ?, speed = ?, eta = ?, updated_at = strftime('%Y-%m-%dT%H:%M:%fZ','now')
             WHERE id = ? AND lease_owner = ? AND status = 'RUNNING'",
            params![progress, speed, eta, id, owner],
        )?;
        if n != 1 {
            return Ok(false);
        }
        if let Some(bus) = &self.events {
            // The status and stage are looked up only when the throttle lets an event through.
            bus.job_progress(id, progress, speed, eta, || {
                let row = conn
                    .query_row("SELECT status, stage FROM queue WHERE id = ?", params![id], |r| {
                        Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?))
                    })
                    .optional();
                row.ok().flatten()
            });
        }
        Ok(true)
    }

    pub fn get_job(&self, id: i64) -> Result<Option<Job>> {
        let conn = self.pool.get()?;
        let mut stmt = conn.prepare("SELECT * FROM queue WHERE id = ?")?;
        let mut rows = stmt.query(params![id])?;
        if let Some(row) = rows.next()? {
            Ok(Some(Self::map_job_row(row)?))
        } else {
            Ok(None)
        }
    }

    pub fn get_all_jobs(&self) -> Result<Vec<Job>> {
        let conn = self.pool.get()?;
        let mut stmt = conn.prepare("SELECT * FROM queue ORDER BY priority DESC, created_at DESC")?;
        let rows = stmt.query_map([], Self::map_job_row)?;
        let mut list = Vec::new();
        for r in rows {
            list.push(r?);
        }
        Ok(list)
    }

    /// Queue depth by status, plus the age of the oldest waiting job.
    ///
    /// One query rather than `get_all_jobs().len()`: the status panel refreshes
    /// every few seconds and the archive grows without bound, so counting rows
    /// by loading them would make the panel slower the longer the station runs
    /// (defect W-12's smaller sibling).
    pub fn queue_summary(&self, late: crate::models::LateAfter) -> Result<QueueSummary> {
        self.queue_summary_at(late, timestamps::desk_today_since(Utc::now()))
    }

    /// `queue_summary` with the start of the desk's "today" given (P19.7a), so a test can pin it.
    pub fn queue_summary_at(
        &self,
        late: crate::models::LateAfter,
        today_since: DateTime<Utc>,
    ) -> Result<QueueSummary> {
        let conn = self.pool.get()?;

        let mut summary = QueueSummary { today_since: Some(today_since), ..Default::default() };
        // Late: the same rule as `Job::is_late` and the desk's late view (P11.3b).
        let (late_sql, late_values) = Self::late_clause(late);
        summary.late = conn.query_row(
            &format!("SELECT COUNT(*) FROM queue WHERE {late_sql}"),
            rusqlite::params_from_iter(late_values.iter()),
            |r| r.get(0),
        )?;
        let mut stmt = conn.prepare("SELECT status, COUNT(*) FROM queue GROUP BY status")?;
        let rows = stmt.query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
        })?;
        for row in rows {
            let (status, count) = row?;
            match status.as_str() {
                "PENDING" => summary.pending += count,
                "REQUIRES_REVIEW" => summary.review += count,
                "MANUAL_DOWNLOAD" => summary.manual += count,
                "AWAITING_APPROVAL" => summary.approval += count,
                "COMPLETED" | "COMPLETED_MANUAL" => summary.completed += count,
                "FAILED" => summary.failed += count,
                "RUNNING" => summary.running += count,
                "CANCELLED" => summary.cancelled += count,
                // An unknown status is only part of the total: it must not
                // pose as work in progress.
                _ => {}
            }
            summary.total += count;
        }

        // How long the front of the queue has been waiting. This is the number
        // that tells an operator the pipeline has stalled, which a plain
        // pending count does not: twenty pending jobs are normal after a big
        // rundown and alarming an hour later.
        let oldest: Option<String> = conn
            .query_row(
                "SELECT MIN(created_at) FROM queue WHERE status = 'PENDING'",
                [],
                |r| r.get(0),
            )
            .optional()?
            .flatten();
        summary.oldest_pending_age_secs = oldest
            .and_then(|s| timestamps::parse_opt(Some(s)))
            .map(|t| (Utc::now() - t).num_seconds().max(0));

        // What the desk's sound and reminder count (P19.7a): approval is not
        // part of it, and hidden or removed jobs never are.
        for g in Self::waiting_split(&conn, today_since)? {
            if g.approval {
                continue;
            }
            if g.today {
                summary.waiting_today += g.count;
                summary.oldest_today_at = g.oldest_updated;
            } else {
                summary.waiting_older += g.count;
            }
        }

        Ok(summary)
    }

    /// The groups of `WAITING_SPLIT_SQL` (P19.7a) at `since`.
    fn waiting_split(conn: &rusqlite::Connection, since: DateTime<Utc>) -> Result<Vec<WaitingGroup>> {
        let mut stmt = conn.prepare(WAITING_SPLIT_SQL)?;
        let rows = stmt
            .query_map(params![timestamps::format(since)], |r| {
                Ok(WaitingGroup {
                    approval: r.get::<_, bool>(0)?,
                    today: r.get::<_, bool>(1)?,
                    count: r.get(2)?,
                    oldest_updated: timestamps::parse_opt(r.get::<_, Option<String>>(3)?),
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn get_jobs_by_status(&self, status: JobStatus) -> Result<Vec<Job>> {
        let conn = self.pool.get()?;
        let mut stmt = conn.prepare("SELECT * FROM queue WHERE status = ? ORDER BY priority DESC, created_at DESC")?;
        let rows = stmt.query_map(params![status.as_str()], Self::map_job_row)?;
        let mut list = Vec::new();
        for r in rows {
            list.push(r?);
        }
        Ok(list)
    }

    /// The last `limit` jobs that ended without a delivery (FAILED, in
    /// review, or waiting for a manual download), newest first: the
    /// diagnostics package (P13.8).
    pub fn recent_failed_jobs(&self, limit: usize) -> Result<Vec<Job>> {
        let conn = self.pool.get()?;
        let mut stmt = conn.prepare(
            "SELECT * FROM queue WHERE status IN ('FAILED','REQUIRES_REVIEW','MANUAL_DOWNLOAD')
             ORDER BY updated_at DESC, id DESC LIMIT ?",
        )?;
        let rows = stmt.query_map(params![limit as i64], Self::map_job_row)?;
        rows.collect::<rusqlite::Result<Vec<_>>>().map_err(Into::into)
    }

    pub fn get_user_jobs(&self, user_id: i64) -> Result<Vec<Job>> {
        let conn = self.pool.get()?;
        let mut stmt = conn.prepare(USER_JOBS_SQL)?;
        let rows = stmt.query_map(params![user_id], Self::map_job_row)?;
        let mut list = Vec::new();
        for r in rows {
            list.push(r?);
        }
        Ok(list)
    }

    /// One page of an MCR desk list (plan P7.1). The WHERE clauses are
    /// fixed text chosen by `view`; every value is a bound parameter.
    pub fn list_jobs_page(
        &self,
        view: crate::models::JobsView,
        filter: &crate::models::JobsFilter,
        page: i64,
        per_page: i64,
    ) -> Result<crate::models::JobPage> {
        use crate::models::JobsView;
        let per_page = per_page.clamp(5, 100);
        let page = page.max(1);

        // The late view's two cutoffs, bound first: the scope is the first clause (P11.3b).
        let mut values: Vec<String> = Vec::new();
        let late_scope;
        let (scope, order) = match view {
            JobsView::Late => {
                let (sql, late_values) = Self::late_clause(filter.late_after);
                values.extend(late_values);
                late_scope = sql;
                (late_scope.as_str(), "COALESCE(retry_from, created_at) ASC, id ASC")
            }
            JobsView::Live => (
                "(status IN ('PENDING','RUNNING') OR (status IN ('COMPLETED','COMPLETED_MANUAL') AND cleared_at IS NULL))",
                // Working first, then waiting in the order they will run,
                // then delivered, newest first.
                "CASE WHEN status = 'RUNNING' THEN 0 WHEN status = 'PENDING' THEN 1 ELSE 2 END, \
                 CASE WHEN status IN ('RUNNING','PENDING') THEN -priority ELSE 0 END, \
                 CASE WHEN status IN ('RUNNING','PENDING') THEN created_at END ASC, \
                 COALESCE(completed_at, updated_at) DESC, id DESC",
            ),
            JobsView::Review => (
                if filter.include_hidden {
                    "status IN ('REQUIRES_REVIEW','MANUAL_DOWNLOAD','FAILED')"
                } else {
                    "status IN ('REQUIRES_REVIEW','MANUAL_DOWNLOAD','FAILED') AND cleared_at IS NULL"
                },
                "updated_at DESC, id DESC",
            ),
            JobsView::Approval => ("status = 'AWAITING_APPROVAL'", "created_at ASC, id ASC"),
            JobsView::Completed => (
                "status IN ('COMPLETED','COMPLETED_MANUAL')",
                "COALESCE(completed_at, updated_at) DESC, id DESC",
            ),
        };

        let mut clauses = vec![scope.to_string()];
        let search = filter.search.trim();
        if !search.is_empty() {
            let like = format!(
                "%{}%",
                search.replace('\\', "\\\\").replace('%', "\\%").replace('_', "\\_")
            );
            clauses.push(
                "(slug LIKE ? ESCAPE '\\' OR url LIKE ? ESCAPE '\\' OR keyword LIKE ? ESCAPE '\\' OR journalist LIKE ? ESCAPE '\\')"
                    .into(),
            );
            values.extend(std::iter::repeat_n(like, 4));
        }
        if !filter.journalist.trim().is_empty() {
            clauses.push("journalist = ?".into());
            values.push(filter.journalist.trim().to_uppercase());
        }
        match filter.group.trim() {
            "" => {}
            "-" => clauses.push("group_code IS NULL".into()),
            code => {
                clauses.push("group_code = ?".into());
                values.push(code.to_string());
            }
        }
        let where_sql = clauses.join(" AND ");

        // Two phases in one read snapshot (P17.33): the sort carries ids only,
        // then the page's rows are fetched by id. Phase 1 alone decides the
        // order and the page; the transaction is never written, so dropping it
        // ends it.
        let mut conn = self.pool.get()?;
        let tx = conn.transaction()?;
        let total: i64 = tx.query_row(
            &format!("SELECT COUNT(*) FROM queue WHERE {where_sql}"),
            rusqlite::params_from_iter(values.iter()),
            |r| r.get(0),
        )?;
        let page_ids: Vec<i64> = {
            let mut stmt = tx.prepare(&format!(
                "SELECT id FROM queue WHERE {where_sql} ORDER BY {order} LIMIT {per_page} OFFSET {}",
                (page - 1) * per_page
            ))?;
            let ids = stmt
                .query_map(rusqlite::params_from_iter(values.iter()), |r| r.get(0))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            ids
        };
        if page_ids.is_empty() {
            return Ok(crate::models::JobPage { jobs: Vec::new(), total, page, per_page });
        }
        let mut by_id: HashMap<i64, Job> = {
            let mut stmt = tx.prepare("SELECT * FROM queue WHERE id IN (SELECT value FROM json_each(?))")?;
            let rows = stmt
                .query_map(params![serde_json::to_string(&page_ids)?], Self::map_job_row)?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            rows.into_iter().map(|j| (j.id, j)).collect()
        };
        drop(tx);
        let mut jobs = Vec::with_capacity(page_ids.len());
        for id in page_ids {
            match by_id.remove(&id) {
                Some(job) => jobs.push(job),
                // Cannot happen inside one snapshot; never panic on it.
                None => tracing::debug!(job_id = id, "list_jobs_page: a phase-1 id had no row in phase 2"),
            }
        }
        Ok(crate::models::JobPage { jobs, total, page, per_page })
    }

    /// Tab badge counts for the MCR desk, in one query.
    pub fn job_counts(&self, late: crate::models::LateAfter) -> Result<crate::models::JobCounts> {
        // "Today" is the station's day, not UTC's: local midnight, stored as UTC.
        let now = Utc::now();
        self.job_counts_at(timestamps::local_midnight(now), timestamps::desk_today_since(now), late)
    }

    /// The stored-format cutoffs of "late" (P11.3b): a job whose age starts at
    /// or before the first (urgent) or the second (normal) is late.
    fn late_cutoffs(late: crate::models::LateAfter) -> (String, String) {
        use crate::models::URGENT_PRIORITY_BOOST;
        let now = Utc::now();
        (
            timestamps::format(now - Duration::minutes(late.mins_for(URGENT_PRIORITY_BOOST))),
            timestamps::format(now - Duration::minutes(late.mins_for(0))),
        )
    }

    /// The late rule in SQL (P11.3b, P11.7), the same as `Job::is_late`: the
    /// clause and its bound values, in order. Waiting or running and at least
    /// the limit old, or a stream still live that waits for its next check
    /// (PENDING, LIVE_STREAM, `not_before` ahead) whatever its age.
    fn late_clause(late: crate::models::LateAfter) -> (String, [String; 4]) {
        let (urgent_cutoff, normal_cutoff) = Self::late_cutoffs(late);
        let values = [urgent_cutoff, normal_cutoff, crate::models::LIVE_STREAM_CODE.to_string(), timestamps::now_string()];
        (Self::late_clause_sql(), values)
    }

    /// The SQL text of `late_clause`; its four values are bound in that order.
    fn late_clause_sql() -> String {
        // The integer is a compile-time constant, not input; every value is bound.
        format!(
            "((status IN ('PENDING','RUNNING') AND COALESCE(retry_from, created_at) <= \
             CASE WHEN priority >= {} THEN ? ELSE ? END) \
             OR (status = 'PENDING' AND error_code = ? AND not_before > ?))",
            crate::models::URGENT_PRIORITY_BOOST
        )
    }

    /// Jobs per status, every status present (0 when none), for `/metrics`.
    /// A stored status this build does not know is not counted.
    pub fn job_counts_by_status(&self) -> Result<Vec<(JobStatus, i64)>> {
        let conn = self.pool.get()?;
        let mut stmt = conn.prepare("SELECT status, COUNT(*) FROM queue GROUP BY status")?;
        let rows = stmt
            .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(JobStatus::ALL
            .iter()
            .map(|s| {
                let n = rows.iter().filter(|(name, _)| name == s.as_str()).map(|(_, n)| *n).sum();
                (*s, n)
            })
            .collect())
    }

    /// `job_counts` with the start of "today" given (UTC), so a test can pin it.
    /// The desk's today split (P19.7a) uses the same start.
    pub fn job_counts_since(
        &self,
        day_start_utc: chrono::DateTime<Utc>,
        late: crate::models::LateAfter,
    ) -> Result<crate::models::JobCounts> {
        self.job_counts_at(day_start_utc, day_start_utc, late)
    }

    /// `job_counts` with the start of the calendar day (`completed_today`) and
    /// of the desk's "today" (`review_today`, P19.7a) given, so a test can pin them.
    pub fn job_counts_at(
        &self,
        day_start_utc: chrono::DateTime<Utc>,
        today_since: chrono::DateTime<Utc>,
        late: crate::models::LateAfter,
    ) -> Result<crate::models::JobCounts> {
        let today_start = timestamps::format(day_start_utc);
        let (_, late_values) = Self::late_clause(late);
        let mut conn = self.pool.get()?;
        // One deferred read transaction: the three statements see the same snapshot.
        let tx = conn.transaction()?;
        let groups = {
            let mut stmt = tx.prepare(JOB_COUNTS_SQL)?;
            let rows = stmt
                .query_map(params![today_start], |r| {
                    Ok((r.get::<_, String>(0)?, r.get::<_, bool>(1)?, r.get::<_, i64>(2)?, r.get::<_, i64>(3)?))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            rows
        };
        let late: i64 =
            tx.query_row(&late_count_sql(), rusqlite::params_from_iter(late_values.iter()), |r| r.get(0))?;
        let split = Self::waiting_split(&tx, today_since)?;
        tx.commit()?;

        let mut c = crate::models::JobCounts { late, ..Default::default() };
        for g in split {
            if g.today {
                c.review_today += g.count;
            } else {
                c.review_older += g.count;
            }
        }
        for (status, uncleared, n, today) in groups {
            match status.as_str() {
                "PENDING" | "RUNNING" => c.active += n,
                "COMPLETED" | "COMPLETED_MANUAL" => {
                    c.completed += n;
                    c.completed_today += today;
                    if uncleared {
                        c.finished += n;
                    }
                }
                "REQUIRES_REVIEW" | "MANUAL_DOWNLOAD" | "FAILED" => {
                    if uncleared {
                        c.review += n;
                    } else {
                        c.review_hidden += n;
                    }
                }
                "AWAITING_APPROVAL" => c.approval += n,
                _ => {}
            }
        }
        Ok(c)
    }

    /// Tidy the review tab (plan P7.21): review-status jobs untouched for
    /// `older_than_hours` leave the list and its badge. Nothing is deleted;
    /// «Εμφάνιση κρυμμένων» brings them back. Returns how many were hidden.
    pub fn hide_old_review(&self, older_than_hours: i64) -> Result<usize> {
        let cutoff = timestamps::format(Utc::now() - Duration::hours(older_than_hours.max(0)));
        let conn = self.pool.get()?;
        Ok(conn.execute(
            "UPDATE queue SET cleared_at = ?
             WHERE status IN ('REQUIRES_REVIEW','MANUAL_DOWNLOAD','FAILED')
               AND cleared_at IS NULL AND updated_at < ?",
            params![timestamps::now_string(), cutoff],
        )?)
    }

    /// Take delivered jobs off the live queue. They are not deleted: the
    /// Completed list still has them. Returns how many were cleared.
    pub fn clear_finished_jobs(&self) -> Result<usize> {
        let conn = self.pool.get()?;
        Ok(conn.execute(
            "UPDATE queue SET cleared_at = ? WHERE status IN ('COMPLETED','COMPLETED_MANUAL') AND cleared_at IS NULL",
            params![timestamps::now_string()],
        )?)
    }

    /// Run a delivered job again from its link (plan P7.1): the file was
    /// deleted, or the wrong video came out. Everything about the last run
    /// is reset (the age limit on automatic retries counts from now,
    /// P11.3a); the new file is delivered next to the old one if that is
    /// still there (`_2`), never over it. `false` if the job is not a
    /// delivered one, or its link has a twin ([`Self::redownload_job_outcome`]).
    pub fn redownload_job(&self, id: i64) -> Result<bool> {
        Ok(self.redownload_job_outcome(id)? == RunAgain::Queued)
    }

    /// [`Self::redownload_job`], saying why nothing changed (P17.63): another
    /// job that already has the link (queued, running, waiting for approval or
    /// delivered recently) refuses it in the same transaction, or a second file
    /// of the same video would go on air.
    pub fn redownload_job_outcome(&self, id: i64) -> Result<RunAgain> {
        let mut conn = self.pool.get()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let n = tx.execute(
            r#"
            UPDATE queue
            SET status = 'PENDING', stage = 'QUEUED', url_normalized = omni_normalize(url), progress = 0.0, speed = '0 Mbps', eta = '--:--',
                -- A choice made for a long video was for the file it was made of (P23.3).
                clip_state = NULL, clip_in_ms = NULL, clip_out_ms = NULL, clip_source = NULL, source_secs = NULL,
                attempts = 0, error_message = NULL, error_code = NULL, not_before = NULL,
                lease_owner = NULL, lease_expires_at = NULL, stage_started_at = NULL,
                file_path = NULL, delivered_at = NULL, completed_at = NULL, cleared_at = NULL, removed_at = NULL, removed_kind = NULL,
                -- The ingested file stays in `Ingested\`; the new run's file is not ingested (P18.28).
                ingested_at = NULL, ingested_by = NULL, ingest_from = NULL, ingest_to = NULL,
                -- Nor is it copied to Dalet: the copy there is of the old file (P27.1).
                ingest_copy_state = NULL, ingest_copy_to = NULL, ingest_copy_bytes = NULL, ingest_copy_at = NULL, ingest_copy_code = NULL,
                -- The new run is not reset to untouched: the re-download is itself a person's
                -- act, so its own outcome row counts as touched (P11.0).
                human_touched = 1, touch_reason = COALESCE(touch_reason, 'redownload'),
                retry_from = ?1, updated_at = ?1
            WHERE id = ?2 AND status IN ('COMPLETED','COMPLETED_MANUAL')
            "#,
            params![timestamps::now_string(), id],
        )?;
        if n == 0 {
            return Ok(RunAgain::NotAllowed);
        }
        if let Some(twin) = Self::twin_of_rerun(&tx, id)? {
            tx.rollback()?;
            return Ok(RunAgain::Twin(twin));
        }
        // The delivered file this run made is no longer this job's: no «Λάθος βίντεο» for it (P10.16a).
        tx.execute(
            "UPDATE repair_attempts SET mcr_decision = 'superseded'
             WHERE job_id = ? AND outcome IN ('auto_delivered','auto_delivering') AND mcr_decision IS NULL",
            params![id],
        )?;
        tx.commit()?;
        Ok(RunAgain::Queued)
    }

    /// MCR's «Δοκιμή ξανά» / «Χρήση αυτού του συνδέσμου»: the job starts a
    /// clean new run, like a fresh queue entry (attempts, error, back-off and
    /// lease all reset; the age limit on automatic retries counts from now,
    /// `retry_from`, P11.3a). `cleared_at` is reset too (P7.21): a job tidied away
    /// from the review tab that comes back to life behaves normally. Refused (`false`) for a running or delivered job:
    /// a worker still holds the lease of the first, and the second has its
    /// own action, `redownload_job`. Refused too when the link it would run
    /// with has a twin ([`Self::retry_job_outcome`]).
    pub fn retry_job(&self, id: i64, new_url: Option<&str>) -> Result<bool> {
        Ok(self.retry_job_outcome(id, new_url)? == RunAgain::Queued)
    }

    /// [`Self::retry_job`], saying why nothing changed (P17.63): another job
    /// that already has the link the job would run with (queued, running,
    /// waiting for approval or delivered recently, for any journalist) refuses
    /// it in the same transaction, or a second file of the same video would go
    /// on air.
    pub fn retry_job_outcome(&self, id: i64, new_url: Option<&str>) -> Result<RunAgain> {
        let mut conn = self.pool.get()?;
        let now = timestamps::now_string();
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let waiting = Self::waits_for_watchfolder(&tx, id)?;
        let n = tx.execute(
            r#"
            UPDATE queue
            SET status = 'PENDING', stage = 'QUEUED', progress = 0.0, speed = '0 Mbps', eta = '--:--',
                attempts = 0, error_message = NULL, error_code = NULL, not_before = NULL,
                lease_owner = NULL, lease_expires_at = NULL, stage_started_at = NULL,
                completed_at = NULL, cleared_at = NULL, removed_at = NULL, removed_kind = NULL,
                -- The title belongs to the link it was read from (P23.2).
                source_title = CASE WHEN COALESCE(?, url) = url THEN source_title END,
                -- So does the video taken from a post (P25.3).
                own_video = CASE WHEN COALESCE(?, url) = url THEN own_video END,
                url = COALESCE(?, url),
                -- The key of the link it runs with, by today's rules (P14.8c).
                url_normalized = COALESCE(?, omni_normalize(url)),
                delivery_wait = 0, ready_path = NULL, ready_bytes = NULL, ready_sha256 = NULL, ready_at = NULL,
                human_touched = 1, touch_reason = COALESCE(touch_reason, ?),
                retry_from = ?, updated_at = ?
            WHERE id = ? AND status IN ('PENDING','REQUIRES_REVIEW','MANUAL_DOWNLOAD','FAILED','CANCELLED','AWAITING_APPROVAL')
              -- MCR closed it with «Ολοκληρώθηκε» (P18.17): «Αναίρεση» first.
              AND done_at IS NULL
            "#,
            params![
                new_url,
                new_url,
                new_url,
                new_url.map(crate::urlnorm::normalize),
                if new_url.is_some() { "override" } else { "retry" },
                now,
                now,
                id
            ],
        )?;
        if n == 0 {
            return Ok(RunAgain::NotAllowed);
        }
        if let Some(twin) = Self::twin_of_rerun(&tx, id)? {
            tx.rollback()?;
            return Ok(RunAgain::Twin(twin));
        }
        // A choice made for a long video stays with its video (P23.3): a new link, or a
        // job that still waits for the choice, is asked about anew.
        tx.execute(
            "UPDATE queue SET clip_state = NULL, clip_in_ms = NULL, clip_out_ms = NULL, clip_source = NULL, source_secs = NULL
             WHERE id = ? AND (? OR clip_state = 'wait')",
            params![id, new_url.is_some()],
        )?;
        {
            // A new run, possibly of another link: a file held (or approved
            // but not yet delivered) for the old run must not be delivered
            // for it (P10.5).
            tx.execute(
                "UPDATE held_outputs SET decision = 'superseded', decided_at = ?
                 WHERE job_id = ? AND (decision IS NULL OR decision = 'approved')",
                params![timestamps::now_string(), id],
            )?;
            // The repair attempts that made those holds are settled too, so a
            // later MCR decision can only land on the new run's attempt (P10.11a).
            tx.execute(
                "UPDATE repair_attempts SET mcr_decision = 'superseded'
                 WHERE job_id = ? AND outcome = 'held' AND mcr_decision IS NULL",
                params![id],
            )?;
            // A «next candidate» run that has not started is dropped: the retry
            // is a clean new run, not the old pick (P10.13).
            tx.execute(
                "UPDATE repair_attempts SET outcome = 'superseded', finished_at = ?
                 WHERE job_id = ? AND rung = 'next' AND outcome IS NULL",
                params![timestamps::now_string(), id],
            )?;
            // A waiting trusted-recipe delivery nobody approved may already be in Dalet
            // (P11.2b): MCR is told, and the new run is held for approval whatever the
            // trust, as after «Νέα λήψη» (`job_auto_delivery_superseded`), so the same
            // video cannot go on air a second time unapproved. Also when the attempt was
            // closed before this call (P11.3a): a DELIVERY_UNCONFIRMED review that kept
            // the wait already ended it `interrupted`. `interrupted` is only ever written
            // over `auto_delivering`, a trusted recipe's unapproved delivery, so a latest
            // attempt that says it with no MCR decision is always such a delivery whose
            // arrival nobody confirmed (this wait's, or one an earlier run of this job
            // left cut): holding the next run is the safe side either way.
            if waiting {
                Self::close_waiting_auto_delivery(&tx, id, &now)?;
                tx.execute(
                    "UPDATE repair_attempts SET mcr_decision = 'superseded'
                     WHERE id = (SELECT id FROM repair_attempts WHERE job_id = ? ORDER BY id DESC LIMIT 1)
                       AND outcome = 'interrupted' AND mcr_decision IS NULL",
                    params![id],
                )?;
            }
        }
        tx.commit()?;
        self.log_audit("INFO", "QUEUE", &format!("Retried Job #{}", id))?;
        Ok(RunAgain::Queued)
    }

    /// A second chance (P11.5): jobs waiting in review with one of `codes`, whose
    /// cause has just gone away (a new yt-dlp, a cookie jar, a site that works
    /// again), go back to the queue on their own, once per `cause`.
    ///
    /// A job qualifies while it is REQUIRES_REVIEW, no person has acted on it
    /// (`human_touched = 0`), it is younger than `window` (from `retry_from`, else
    /// `created_at`; a job whose age cannot be read is left), its `second_chances`
    /// allow `cause` ([`crate::second_chance::allows`]: once per cause, one `site:`
    /// cause, three in all), and, with `site`, its link is on that site (the jar
    /// domain of the link, [`crate::second_chance::url_is_on`]). A job whose video
    /// waits for or may already be in the watchfolder (a delivered file or time
    /// recorded), one with a held output not yet decided or approved, one tidied off
    /// the review tab, and one with a twin under `enqueue`'s duplicate rules (one
    /// batch moves at most one job per link) are left for a person.
    ///
    /// Each job moved becomes PENDING with `attempts = 0`, no back-off and no lease;
    /// `error_code`, `first_error_code`, `retry_from` and `human_touched` stay as
    /// they were, `cause` joins `second_chances`, and the job's history gets one INFO
    /// line «Αυτόματη επανάληψη: {note_el}». One immediate transaction; the update is
    /// guarded on the status and `human_touched`, so an operator's action wins.
    /// Returns the ids moved.
    pub fn second_chance(
        &self,
        codes: &[&str],
        site: Option<&str>,
        window: Duration,
        cause: &str,
        note_el: &str,
    ) -> Result<Vec<i64>> {
        use crate::second_chance::{self as sc, SEPARATOR};
        anyhow::ensure!(
            !cause.trim().is_empty() && !cause.contains(SEPARATOR),
            "a second-chance cause must be one non-empty line"
        );
        if codes.is_empty() {
            return Ok(Vec::new());
        }
        let now = Utc::now();
        let stamp = timestamps::format(now);
        let site = site.map(crate::cookies::canonical_jar_domain);
        let mut conn = self.pool.get()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        // Placeholders only: the codes themselves are bound.
        let marks = vec!["?"; codes.len()].join(",");
        // A delivered file or a delivery time recorded: the video may be on air already.
        let select = format!(
            "SELECT id, url, journalist, created_at, retry_from, second_chances FROM queue
             WHERE status = 'REQUIRES_REVIEW' AND error_code IN ({marks})
               AND delivery_wait = 0 AND delivering_to IS NULL AND cleared_at IS NULL
               AND file_path IS NULL AND delivered_at IS NULL
               AND NOT EXISTS (SELECT 1 FROM held_outputs h
                               WHERE h.job_id = queue.id AND (h.decision IS NULL OR h.decision = 'approved'))
             ORDER BY id ASC"
        );
        type Candidate = (i64, String, String, Option<String>, Option<String>, Option<String>);
        let candidates: Vec<Candidate> = {
            let mut stmt = tx.prepare(&select)?;
            let rows = stmt.query_map(rusqlite::params_from_iter(codes.iter()), |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?))
            })?;
            rows.collect::<rusqlite::Result<Vec<_>>>()?
        };
        let mut moved = Vec::new();
        for (id, url, journalist, created_at, retry_from, used) in candidates {
            // No "now" is invented for a job whose age cannot be read: it is left.
            let Some(since) = timestamps::parse_opt(retry_from).or_else(|| timestamps::parse_opt(created_at)) else {
                continue;
            };
            if now - since >= window {
                continue;
            }
            if !sc::allows(used.as_deref(), cause) {
                continue;
            }
            if let Some(site) = site.as_deref() {
                if !sc::url_is_on(&url, site) {
                    continue;
                }
            }
            // `enqueue`'s duplicate rules, checked against the rows as this batch left
            // them: a twin that is queued, running, waiting for approval or just
            // delivered keeps this job in review, and one batch moves one job per link.
            // Stricter than `enqueue` on deliveries: one for any journalist blocks
            // (MCR may have settled the job with «Νέα λήψη» under its own name).
            let mut twin = false;
            for key in std::iter::once(crate::urlnorm::normalize(&url)).chain(Self::decided_own_video(&tx, id)?) {
                twin |= Self::duplicate_of(&tx, &key, &journalist, DEFAULT_DEDUP_WINDOW_HOURS, Some(id), true)?.is_some();
            }
            if twin {
                continue;
            }
            let n = tx.execute(
                "UPDATE queue
                 SET status = 'PENDING', stage = 'QUEUED', url_normalized = omni_normalize(url), progress = 0.0, speed = '0 Mbps', eta = '--:--',
                     attempts = 0, not_before = NULL, lease_owner = NULL, lease_expires_at = NULL,
                     stage_started_at = NULL, completed_at = NULL,
                     second_chances = CASE WHEN second_chances IS NULL OR second_chances = '' THEN ?1
                                           ELSE second_chances || char(10) || ?1 END,
                     updated_at = ?2
                 WHERE id = ?3 AND status = 'REQUIRES_REVIEW' AND human_touched = 0",
                params![cause, stamp, id],
            )?;
            if n == 1 {
                tx.execute(
                    "INSERT INTO job_events (job_id, at, stage, level, message) VALUES (?, ?, 'QUEUED', 'INFO', ?)",
                    params![id, stamp, format!("Αυτόματη επανάληψη: {note_el}")],
                )?;
                moved.push(id);
            }
        }
        tx.commit()?;
        if let Some(bus) = &self.events {
            for id in &moved {
                bus.job(*id, JobStatus::Pending.as_str(), Some(JobStage::Queued.as_str()), Some(0.0));
            }
        }
        Ok(moved)
    }

    /// MCR queued something on behalf of job `id` (an offered video from its
    /// article, P11.5 review): the job counts as acted on (`human_touched`, first
    /// reason kept, else `reason`), so no second chance moves it and the autonomy
    /// report counts it as touched. `false` for no such job.
    pub fn mark_acted_on(&self, id: i64, reason: &str) -> Result<bool> {
        let conn = self.pool.get()?;
        let n = conn.execute(
            "UPDATE queue SET human_touched = 1, touch_reason = COALESCE(touch_reason, ?) WHERE id = ?",
            params![reason, id],
        )?;
        Ok(n == 1)
    }

    /// The second-chance causes job `id` was already given (P11.5), oldest
    /// first; empty for none or no such job.
    pub fn second_chances(&self, id: i64) -> Result<Vec<String>> {
        let conn = self.pool.get()?;
        let used: Option<String> = conn
            .query_row("SELECT second_chances FROM queue WHERE id = ?", params![id], |r| r.get(0))
            .optional()?
            .flatten();
        Ok(crate::second_chance::causes(used.as_deref()).map(str::to_string).collect())
    }

    /// MCR's «Τώρα» (P11.3b): a job waiting out an automatic retry's back-off is
    /// taken by the next free worker at once. Only a PENDING job that has a
    /// `not_before` and is not waiting for the watchfolder
    /// (that wait is released by the share answering, not by a click); `false`
    /// when nothing changed. Attempts, error and age are left as they are.
    pub fn run_now(&self, id: i64) -> Result<bool> {
        let conn = self.pool.get()?;
        let n = conn.execute(
            "UPDATE queue SET not_before = NULL, updated_at = ?,
                    human_touched = 1, touch_reason = COALESCE(touch_reason, 'now')
             WHERE id = ? AND status = 'PENDING' AND not_before IS NOT NULL AND delivery_wait = 0",
            params![timestamps::now_string(), id],
        )?;
        Ok(n > 0)
    }

    /// MCR put the video into Dalet by hand (plan P7.16). Only a job that is
    /// waiting for a person can be marked; `false` otherwise. The error code
    /// and message stay as the history of why it was done by hand, and
    /// `file_path` stays empty: no file was made here. A video that waited
    /// for the watchfolder leaves the wait (P11.3a): when it was a trusted
    /// recipe's delivery nobody approved, still `auto_delivering`, MCR gets
    /// the P10.16b note and the attempt ends `interrupted`, in the same
    /// transaction, as a cancel or a retry does.
    pub fn mark_completed_manually(&self, id: i64) -> Result<bool> {
        let mut conn = self.pool.get()?;
        let now = timestamps::now_string();
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let n = Self::mark_completed_manually_in(&tx, id, &now)?;
        tx.commit()?;
        if n > 0 {
            count_finished(JobStatus::CompletedManual);
        }
        Ok(n > 0)
    }

    /// The statuses [`Self::mark_completed_manually`] accepts: the job waits for a person.
    fn manual_delivery_accepts(status: JobStatus) -> bool {
        matches!(
            status,
            JobStatus::RequiresReview | JobStatus::ManualDownload | JobStatus::Failed | JobStatus::AwaitingApproval
        )
    }

    /// [`Self::mark_completed_manually`] inside the caller's transaction, so
    /// «Ολοκληρώθηκε» ([`Self::mark_job_done`], P18.17) records it the same
    /// way. Rows changed (0 or 1).
    fn mark_completed_manually_in(tx: &rusqlite::Connection, id: i64, now: &str) -> Result<usize> {
        let waiting = Self::waits_for_watchfolder(tx, id)?;
        let n = tx.execute(
            r#"
            UPDATE queue
            SET status = 'COMPLETED_MANUAL', stage = 'DONE', progress = 100.0, speed = '0 Mbps', eta = '--:--',
                lease_owner = NULL, lease_expires_at = NULL, not_before = NULL,
                delivery_wait = 0, ready_path = NULL, ready_bytes = NULL, ready_sha256 = NULL, ready_at = NULL,
                completed_at = ?, delivered_at = ?, updated_at = ?, cleared_at = NULL, removed_at = NULL, removed_kind = NULL,
                human_touched = 1, touch_reason = COALESCE(touch_reason, 'manual_done')
            WHERE id = ? AND status IN ('REQUIRES_REVIEW','MANUAL_DOWNLOAD','FAILED','AWAITING_APPROVAL')
            "#,
            params![now, now, now, id],
        )?;
        if n > 0 && waiting {
            Self::close_waiting_auto_delivery(tx, id, now)?;
        }
        // The status guard above makes this once per ending.
        if n > 0 {
            record_outcome_best_effort(tx, id, "delivered_manual", now, false);
        }
        Ok(n)
    }

    /// MCR cancels a video that waits or downloads (plan P7.20). The row and
    /// its history stay as CANCELLED; the lease is taken away, so a worker
    /// still running the job stops before its next stage (P1.14). Once the
    /// job is in DELIVER the file is on its way to the watchfolder and the
    /// cancel is refused.
    pub fn cancel_job(&self, id: i64) -> Result<CancelOutcome> {
        let mut conn = self.pool.get()?;
        let now = timestamps::now_string();
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let n = Self::cancel_in(&tx, id, &now)?;
        if n > 0 {
            tx.commit()?;
            count_finished(JobStatus::Cancelled);
            self.log_audit("WARN", "QUEUE", &format!("Cancelled Job #{}", id))?;
            return Ok(CancelOutcome::Cancelled);
        }
        let row: Option<(String, String)> = tx
            .query_row("SELECT status, stage FROM queue WHERE id = ?", params![id], |r| Ok((r.get(0)?, r.get(1)?)))
            .optional()?;
        let unknown = Self::delivery_unknown(&tx, id)?;
        drop(tx);
        Ok(match row {
            Some((status, stage)) if status == "RUNNING" && matches!(stage.as_str(), "DELIVER" | "ARCHIVE" | "DONE") => CancelOutcome::TooLate,
            Some((status, _)) if unknown && matches!(status.as_str(), "PENDING" | "RUNNING" | "AWAITING_APPROVAL") => {
                CancelOutcome::TooLate
            }
            _ => CancelOutcome::NotCancellable,
        })
    }

    /// The job waits for the watchfolder after a rename whose result is not
    /// known (`delivery_wait = 1` with its `delivering_to` marker kept): its
    /// file may already be in Dalet. A desk action leaves it alone (R2): the
    /// worker's marker check settles it when the share answers. The same
    /// predicate is in [`Self::cancel_in`]'s guard.
    fn delivery_unknown(conn: &rusqlite::Connection, id: i64) -> Result<bool> {
        Ok(conn
            .query_row(
                "SELECT delivery_wait = 1 AND delivering_to IS NOT NULL FROM queue WHERE id = ?",
                params![id],
                |r| r.get::<_, Option<bool>>(0),
            )
            .optional()?
            .flatten()
            .unwrap_or(false))
    }

    /// The cancel of [`Self::cancel_job`] and [`Self::remove_job`] inside the
    /// caller's transaction: a waiting or running job (not yet delivering)
    /// becomes CANCELLED with its lease taken away, and gets its one
    /// `cancelled` outcome row. A job whose delivery result is unknown is
    /// left alone (R2). The number of rows changed (0 or 1).
    fn cancel_in(tx: &rusqlite::Connection, id: i64, now: &str) -> Result<usize> {
        let waiting = Self::waits_for_watchfolder(tx, id)?;
        let n = tx.execute(
            r#"
            UPDATE queue
            SET status = 'CANCELLED', lease_owner = NULL, lease_expires_at = NULL, not_before = NULL,
                delivery_wait = 0, ready_path = NULL, ready_bytes = NULL, ready_sha256 = NULL, ready_at = NULL,
                completed_at = ?, updated_at = ?,
                human_touched = 1, touch_reason = COALESCE(touch_reason, 'cancel')
            WHERE id = ? AND (status IN ('PENDING','AWAITING_APPROVAL') OR (status = 'RUNNING' AND stage NOT IN ('DELIVER','ARCHIVE','DONE')))
              AND NOT (delivery_wait = 1 AND delivering_to IS NOT NULL)
            "#,
            params![now, now, id],
        )?;
        if n > 0 {
            // A waiting trusted-recipe delivery may already be in Dalet (P11.2b).
            if waiting {
                Self::close_waiting_auto_delivery(tx, id, now)?;
            }
            // A CANCELLED job never matches the guard again, so it is counted once.
            record_outcome_best_effort(tx, id, "cancelled", now, false);
        }
        Ok(n)
    }

    /// MCR's «Αφαίρεση» (P18.12): cancel and hide, never a delete. A job that
    /// waits or runs (not yet delivering) is cancelled as [`Self::cancel_job`]
    /// does, so a worker still running it loses its lease and can record no
    /// delivery; a job that waits for a person keeps its status, so
    /// «Επαναφορά» ([`Self::restore_job`]) puts it back exactly. Either way
    /// `cleared_at` and `removed_at` are set. One transaction.
    pub fn remove_job(&self, id: i64) -> Result<RemoveOutcome> {
        let mut conn = self.pool.get()?;
        let now = timestamps::now_string();
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let outcome = Self::remove_in(&tx, id, &now)?;
        let RemoveOutcome::Removed { was } = outcome else {
            return Ok(outcome);
        };
        tx.commit()?;
        if Self::removal_cancels(was) {
            count_finished(JobStatus::Cancelled);
        }
        self.log_audit("WARN", "QUEUE", &format!("Removed Job #{}", id))?;
        Ok(outcome)
    }

    /// Whether removing a job in status `was` cancelled it (it waited or ran).
    fn removal_cancels(was: JobStatus) -> bool {
        matches!(was, JobStatus::Pending | JobStatus::AwaitingApproval | JobStatus::Running)
    }

    /// The removal of [`Self::remove_job`] inside the caller's transaction, so
    /// [`Self::archive_mail`] (P18.14) removes each job of a mail by the same
    /// rules. Nothing is written unless the outcome is `Removed`.
    fn remove_in(tx: &rusqlite::Connection, id: i64, now: &str) -> Result<RemoveOutcome> {
        let row: Option<(String, String, bool)> = tx
            .query_row(
                "SELECT status, stage, removed_at IS NOT NULL FROM queue WHERE id = ?",
                params![id],
                |r| Ok((r.get(0)?, r.get::<_, Option<String>>(1)?.unwrap_or_default(), r.get(2)?)),
            )
            .optional()?;
        let Some((status, stage, removed)) = row else {
            return Ok(RemoveOutcome::NotRemovable);
        };
        if removed {
            return Ok(RemoveOutcome::NotRemovable);
        }
        let Some(was) = JobStatus::parse(&status) else {
            return Ok(RemoveOutcome::NotRemovable);
        };
        // R2: its file may already be in Dalet; a job that waits or runs stays visible until the
        // marker check settles it. A job in review (DELIVERY_UNCONFIRMED) is removable, as before.
        if Self::removal_cancels(was) && Self::delivery_unknown(tx, id)? {
            return Ok(RemoveOutcome::TooLate);
        }
        match was {
            JobStatus::Running if matches!(stage.as_str(), "DELIVER" | "ARCHIVE" | "DONE") => return Ok(RemoveOutcome::TooLate),
            JobStatus::Pending | JobStatus::AwaitingApproval | JobStatus::Running => {
                if Self::cancel_in(tx, id, now)? == 0 {
                    // Not reachable inside the IMMEDIATE transaction; refuse rather than guess.
                    return Ok(RemoveOutcome::NotRemovable);
                }
            }
            JobStatus::RequiresReview | JobStatus::ManualDownload | JobStatus::Failed | JobStatus::Cancelled => {
                tx.execute(
                    "UPDATE queue SET human_touched = 1, touch_reason = COALESCE(touch_reason, 'remove') WHERE id = ?",
                    params![id],
                )?;
            }
            _ => return Ok(RemoveOutcome::NotRemovable),
        }
        tx.execute(
            "UPDATE queue SET cleared_at = ?1, removed_at = ?1, removed_kind = NULL, updated_at = ?1 WHERE id = ?2",
            params![now, id],
        )?;
        Ok(RemoveOutcome::Removed { was })
    }

    /// MCR's «Επαναφορά» (P18.12): a removed job is shown again, with the
    /// status it has (a job that was cancelled by its removal stays
    /// CANCELLED; «Δοκιμή ξανά» runs it). `false` when it is not removed.
    pub fn restore_job(&self, id: i64) -> Result<bool> {
        let conn = self.pool.get()?;
        let n = Self::restore_in(&conn, id, &timestamps::now_string(), None)?;
        if n > 0 {
            self.log_audit("INFO", "QUEUE", &format!("Restored Job #{}", id))?;
        }
        Ok(n > 0)
    }

    /// The restore of [`Self::restore_job`] on `conn`; with `removed_at`, only
    /// while the job still carries that removal (P18.14: a job restored and
    /// removed again since is another person's decision). Rows changed.
    fn restore_in(conn: &rusqlite::Connection, id: i64, now: &str, removed_at: Option<&str>) -> Result<usize> {
        Ok(conn.execute(
            "UPDATE queue SET removed_at = NULL, removed_kind = NULL, cleared_at = NULL, updated_at = ?1
             WHERE id = ?2 AND removed_at IS NOT NULL AND (?3 IS NULL OR removed_at = ?3)",
            params![now, id, removed_at],
        )?)
    }

    /// MCR's «Ολοκληρώθηκε» (P18.17), one button for two things, decided
    /// here in one IMMEDIATE transaction by the job's status:
    /// - waiting for a person (review, manual download, failed, approval):
    ///   put into Dalet by hand, exactly [`Self::mark_completed_manually`];
    /// - waiting, running (not yet delivering) or cancelled: closed. The job
    ///   is cancelled as «Αφαίρεση» cancels it (a worker still running it loses
    ///   its lease and can record no delivery), marked `done_at` / `done_by`,
    ///   and stays on the desk. Its outcome row (`cancelled`) carries the touch
    ///   `marked_done`.
    ///
    /// Refused (`TooLate`) while the file goes to the watchfolder or when its
    /// delivery result is unknown (R2); a delivered, removed or already marked
    /// job is `NotMarkable`. Nothing is written unless the job was marked.
    pub fn mark_job_done(&self, id: i64, actor: &str) -> Result<DoneOutcome> {
        let mut conn = self.pool.get()?;
        let now = timestamps::now_string();
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let row: Option<(String, String, bool, bool)> = tx
            .query_row(
                "SELECT status, stage, removed_at IS NOT NULL, done_at IS NOT NULL FROM queue WHERE id = ?",
                params![id],
                |r| Ok((r.get(0)?, r.get::<_, Option<String>>(1)?.unwrap_or_default(), r.get(2)?, r.get(3)?)),
            )
            .optional()?;
        let Some((status, stage, removed, done)) = row else {
            return Ok(DoneOutcome::NotMarkable);
        };
        let Some(was) = JobStatus::parse(&status) else {
            return Ok(DoneOutcome::NotMarkable);
        };
        if removed || done {
            return Ok(DoneOutcome::NotMarkable);
        }
        // R2 is for a job that waits or runs; one in review with the marker kept
        // (DELIVERY_UNCONFIRMED) is put into Dalet by hand, as before (its hint says so).
        if !Self::manual_delivery_accepts(was)
            && (Self::delivery_unknown(&tx, id)?
                || (was == JobStatus::Running && matches!(stage.as_str(), "DELIVER" | "ARCHIVE" | "DONE")))
        {
            return Ok(DoneOutcome::TooLate);
        }
        if Self::manual_delivery_accepts(was) {
            if Self::mark_completed_manually_in(&tx, id, &now)? == 0 {
                return Ok(DoneOutcome::NotMarkable);
            }
            tx.commit()?;
            count_finished(JobStatus::CompletedManual);
            self.log_audit("INFO", "QUEUE", &format!("Marked done Job #{id} by {actor}: put into Dalet by hand"))?;
            return Ok(DoneOutcome::ManualDelivery { was });
        }
        match was {
            JobStatus::Pending | JobStatus::Running => {
                // The touch first, so the outcome row the cancel writes carries it.
                tx.execute(
                    "UPDATE queue SET human_touched = 1, touch_reason = COALESCE(touch_reason, 'marked_done') WHERE id = ?",
                    params![id],
                )?;
                if Self::cancel_in(&tx, id, &now)? == 0 {
                    // Not reachable inside the IMMEDIATE transaction; dropping `tx` rolls the touch back.
                    return Ok(DoneOutcome::NotMarkable);
                }
            }
            JobStatus::Cancelled => {
                // Ended before: it has its outcome row already.
                tx.execute(
                    "UPDATE queue SET human_touched = 1, touch_reason = COALESCE(touch_reason, 'marked_done') WHERE id = ?",
                    params![id],
                )?;
            }
            _ => return Ok(DoneOutcome::NotMarkable),
        }
        tx.execute(
            "UPDATE queue SET done_at = ?1, done_by = ?2, updated_at = ?1 WHERE id = ?3 AND done_at IS NULL",
            params![now, actor, id],
        )?;
        tx.commit()?;
        if was != JobStatus::Cancelled {
            count_finished(JobStatus::Cancelled);
        }
        self.log_audit("INFO", "QUEUE", &format!("Marked done Job #{id} by {actor}"))?;
        Ok(DoneOutcome::Closed { was })
    }

    /// «Αναίρεση» of «Ολοκληρώθηκε» (P18.17): the mark goes; the job stays
    /// CANCELLED («Δοκιμή ξανά» runs it). `false` when it is not marked, or
    /// is hidden (restore it first).
    pub fn unmark_job_done(&self, id: i64, actor: &str) -> Result<bool> {
        let conn = self.pool.get()?;
        let n = conn.execute(
            "UPDATE queue SET done_at = NULL, done_by = NULL, updated_at = ?
             WHERE id = ? AND done_at IS NOT NULL AND removed_at IS NULL",
            params![timestamps::now_string(), id],
        )?;
        if n > 0 {
            self.log_audit("INFO", "QUEUE", &format!("Unmarked done Job #{id} by {actor}"))?;
        }
        Ok(n > 0)
    }

    // ==========================================
    // «Έγινε ingest» (P18.28): the moves are `omni_broadcast::ingest`'s
    // ==========================================

    /// Job `id` as «Έγινε ingest» reads it; `None` when there is no such job.
    pub fn ingest_candidate(&self, id: i64) -> Result<Option<IngestRow>> {
        let conn = self.pool.get()?;
        Ok(conn
            .query_row(
                "SELECT status, file_path, delivered_at IS NOT NULL, COALESCE(delivery_wait, 0) <> 0,
                        ingested_at IS NOT NULL, ingest_from, ingest_to, delivered_at, ingested_at,
                        ingest_copy_state, ingest_copy_to, ingest_copy_bytes, ingest_copy_at
                 FROM queue WHERE id = ?",
                params![id],
                |r| {
                    Ok(IngestRow {
                        status: r.get(0)?,
                        file_path: r.get(1)?,
                        delivered: r.get(2)?,
                        delivery_wait: r.get(3)?,
                        ingested: r.get(4)?,
                        ingest_from: r.get(5)?,
                        ingest_to: r.get(6)?,
                        delivered_at: timestamps::parse_opt(r.get(7)?),
                        ingested_at: timestamps::parse_opt(r.get(8)?),
                        copy_state: r.get(9)?,
                        copy_to: r.get(10)?,
                        copy_bytes: r.get::<_, Option<i64>>(11)?.map(i64::abs),
                        copy_earlier: r.get::<_, Option<i64>>(11)?.is_some_and(|b| b < 0),
                        copy_at: timestamps::parse_opt(r.get(12)?),
                    })
                },
            )
            .optional()?)
    }

    /// Record the move about to be made, right before the rename: a crash
    /// after the rename leaves the job pointing at `from` with the file at
    /// `to`, and the next press finishes it. Only on a delivered job not yet
    /// ingested whose file is still `from`; `false` when nothing was written.
    pub fn set_ingest_intent(&self, id: i64, from: &str, to: &str) -> Result<bool> {
        let conn = self.pool.get()?;
        let n = conn.execute(
            "UPDATE queue SET ingest_to = ?1
             WHERE id = ?2 AND status = 'COMPLETED' AND ingested_at IS NULL AND file_path = ?3",
            params![to, id, from],
        )?;
        Ok(n == 1)
    }

    /// The move recorded by [`Self::set_ingest_intent`] did not happen: it goes,
    /// only while it is still `to`.
    pub fn clear_ingest_intent(&self, id: i64, to: &str) -> Result<bool> {
        let conn = self.pool.get()?;
        let n = conn.execute(
            "UPDATE queue SET ingest_to = NULL WHERE id = ?1 AND ingest_to = ?2",
            params![id, to],
        )?;
        Ok(n == 1)
    }

    /// Mark job `id` ingested by `actor`, in one IMMEDIATE transaction with its
    /// job event: with `moved_to`, its file was moved from `current` (kept as
    /// `ingest_from`) to `moved_to`; without, nothing was moved. Only a
    /// delivered job not yet ingested whose recorded file is still `current`
    /// (a job delivered again meanwhile is another file). `false` when nothing
    /// was written. The audit row names both paths.
    pub fn finish_ingest(
        &self,
        id: i64,
        actor: &str,
        current: &str,
        moved_to: Option<&str>,
        event: &str,
    ) -> Result<bool> {
        let mut conn = self.pool.get()?;
        let now = timestamps::now_string();
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let n = tx.execute(
            "UPDATE queue SET file_path = COALESCE(?1, file_path),
                    ingest_from = CASE WHEN ?1 IS NULL THEN NULL ELSE file_path END,
                    ingested_at = ?2, ingested_by = ?3, ingest_to = NULL, ingest_copy_code = NULL, updated_at = ?2
             WHERE id = ?4 AND status = 'COMPLETED' AND ingested_at IS NULL AND file_path = ?5",
            params![moved_to, now, actor, id, current],
        )?;
        if n == 0 {
            return Ok(false);
        }
        tx.execute(
            "INSERT INTO job_events (job_id, at, stage, level, message) VALUES (?, ?, NULL, 'INFO', ?)",
            params![id, now, format!("Ingest done by {actor}: {event}")],
        )?;
        tx.commit()?;
        let audit = match moved_to {
            Some(to) => format!("Ingest done Job #{id} by {actor}: {current} -> {to}"),
            None => format!("Ingest done Job #{id} by {actor}: {current} (not in its folder; nothing moved)"),
        };
        self.log_audit("INFO", "QUEUE", &audit)?;
        Ok(true)
    }

    /// «Αναίρεση» of «Έγινε ingest»: the mark goes, in one IMMEDIATE
    /// transaction with its job event. With `back`, the file was moved back
    /// from `current` to `back`; without, it stays where it is. Only while
    /// the job is ingested and its recorded file is still `current`. `false`
    /// when nothing was written.
    pub fn clear_ingest(&self, id: i64, actor: &str, current: &str, back: Option<&str>, event: &str) -> Result<bool> {
        let mut conn = self.pool.get()?;
        let now = timestamps::now_string();
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let n = tx.execute(
            "UPDATE queue SET file_path = COALESCE(?1, file_path),
                    ingested_at = NULL, ingested_by = NULL, ingest_from = NULL, ingest_to = NULL, updated_at = ?2,
                    -- The copy in Dalet stays, and so does its time; only the record says the ingest was taken back (P27.1).
                    ingest_copy_state = CASE WHEN ingest_copy_state = 'done' THEN 'undone' ELSE ingest_copy_state END,
                    ingest_copy_code = NULL
             WHERE id = ?3 AND ingested_at IS NOT NULL AND file_path = ?4",
            params![back, now, id, current],
        )?;
        if n == 0 {
            return Ok(false);
        }
        tx.execute(
            "INSERT INTO job_events (job_id, at, stage, level, message) VALUES (?, ?, NULL, 'INFO', ?)",
            params![id, now, format!("Ingest undone by {actor}: {event}")],
        )?;
        tx.commit()?;
        let audit = match back {
            Some(to) => format!("Ingest undone Job #{id} by {actor}: {current} -> {to}"),
            None => format!("Ingest undone Job #{id} by {actor}: the file stays at {current}"),
        };
        self.log_audit("INFO", "QUEUE", &audit)?;
        Ok(true)
    }

    /// The recorded files of every job but `id` whose file name is `name`
    /// (ASCII case-insensitive), for «Έγινε ingest» to tell its own file from
    /// another job's that took the same name (P18.28b). Any status, archived
    /// or removed rows too. A longer name ending in `name` may be listed: the
    /// caller compares full paths. Not `LIKE`: `_` is a wildcard there.
    /// `ingested_only`: only jobs marked ingested (a file in `Ingested\` is
    /// owned by its marked job; an unmarked row naming it took its mark back
    /// when its own file was gone). Each with its delivery and ingest times,
    /// parsed here (legacy formats too), for the caller to tell the newer job.
    pub fn other_jobs_files_named(&self, id: i64, name: &str, ingested_only: bool) -> Result<Vec<OtherJobFile>> {
        let conn = self.pool.get()?;
        let mut stmt = conn.prepare(
            "SELECT id, file_path, delivered_at, ingested_at FROM queue
             WHERE id <> ?1 AND file_path IS NOT NULL AND length(file_path) >= length(?2)
               AND lower(substr(file_path, -length(?2))) = lower(?2)
               AND (?3 = 0 OR ingested_at IS NOT NULL)",
        )?;
        let rows = stmt.query_map(params![id, name, ingested_only], |r| {
            Ok(OtherJobFile {
                id: r.get(0)?,
                file_path: r.get(1)?,
                delivered_at: timestamps::parse_opt(r.get(2)?),
                ingested_at: timestamps::parse_opt(r.get(3)?),
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// Tests: write `delivered_at` and `ingested_at` of job `id` raw (a tie, an
    /// unreadable value), for «Έγινε ingest»'s newer-job rule; `None` keeps it.
    #[cfg(any(test, feature = "test-support"))]
    pub fn set_ingest_times_raw(&self, id: i64, delivered_at: Option<&str>, ingested_at: Option<&str>) -> Result<()> {
        let conn = self.pool.get()?;
        conn.execute(
            "UPDATE queue SET delivered_at = COALESCE(?1, delivered_at), ingested_at = COALESCE(?2, ingested_at)
             WHERE id = ?3",
            params![delivered_at, ingested_at, id],
        )?;
        Ok(())
    }

    /// The videos of the mail `key` that «Έγινε ingest (n)» marks: shown
    /// (not removed or archived), delivered by the system, not yet ingested.
    pub fn mail_ingest_jobs(&self, key: &str) -> Result<Vec<i64>> {
        let conn = self.pool.get()?;
        let mut stmt = conn.prepare(
            "SELECT id FROM queue
             WHERE email_message_id = ? AND removed_at IS NULL AND status = 'COMPLETED'
               AND ingested_at IS NULL AND file_path IS NOT NULL AND file_path <> ''
             ORDER BY id",
        )?;
        let ids = stmt.query_map(params![key], |r| r.get(0))?;
        Ok(ids.collect::<rusqlite::Result<Vec<i64>>>()?)
    }

    // ==========================================
    // «Ingest στο Dalet» (P27.1): the copies are `omni_broadcast::ingest_copy`'s.
    // Each write only on a delivered job not yet ingested whose file is still
    // `current`; `false` when nothing was written.
    // ==========================================

    /// A copy was asked for: `running`. `keep_marker`: an earlier one landed or
    /// may have, and its marker stays until this one has its own. Its size is
    /// then stored negative ([`IngestRow::copy_earlier`]), so no staging file
    /// this copy leaves is ever read as "the earlier one did not land".
    pub fn start_ingest_copy(&self, id: i64, current: &str, keep_marker: bool) -> Result<bool> {
        let conn = self.pool.get()?;
        let n = conn.execute(
            "UPDATE queue SET ingest_copy_state = 'running',
                    ingest_copy_to = CASE WHEN ?4 THEN ingest_copy_to END,
                    ingest_copy_bytes = CASE WHEN ?4 THEN -abs(ingest_copy_bytes) END,
                    ingest_copy_code = NULL, ingest_copy_at = ?1, updated_at = ?1
             WHERE id = ?2 AND status = 'COMPLETED' AND ingested_at IS NULL AND file_path = ?3",
            params![timestamps::now_string(), id, current, keep_marker],
        )?;
        Ok(n == 1)
    }

    /// The marker: the running copy is complete and is about to be renamed to
    /// `to`. A crash after the rename is settled from it, never by a second copy.
    pub fn set_ingest_copy_marker(&self, id: i64, current: &str, to: &str, bytes: u64) -> Result<bool> {
        let conn = self.pool.get()?;
        let n = conn.execute(
            "UPDATE queue SET ingest_copy_to = ?1, ingest_copy_bytes = ?2
             WHERE id = ?3 AND ingest_copy_state = 'running'
               AND status = 'COMPLETED' AND ingested_at IS NULL AND file_path = ?4",
            params![to, bytes as i64, id, current],
        )?;
        Ok(n == 1)
    }

    /// The running copy landed at its marker `to`: `done`, with its job event,
    /// in one IMMEDIATE transaction, and an audit row.
    pub fn finish_ingest_copy(&self, id: i64, actor: &str, current: &str, to: &str, event: &str) -> Result<bool> {
        self.ingest_copy_landed(id, actor, current, to, event, true)
    }

    /// The copy an earlier press marked `to` was found there: `done` as in
    /// [`Self::finish_ingest_copy`], whatever its state was.
    pub fn adopt_ingest_copy(&self, id: i64, actor: &str, current: &str, to: &str, event: &str) -> Result<bool> {
        self.ingest_copy_landed(id, actor, current, to, event, false)
    }

    fn ingest_copy_landed(&self, id: i64, actor: &str, current: &str, to: &str, event: &str, running_only: bool) -> Result<bool> {
        let mut conn = self.pool.get()?;
        let now = timestamps::now_string();
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let n = tx.execute(
            "UPDATE queue SET ingest_copy_state = 'done', ingest_copy_bytes = abs(ingest_copy_bytes),
                    ingest_copy_code = NULL, ingest_copy_at = ?1, updated_at = ?1
             WHERE id = ?2 AND ingest_copy_to = ?3 AND (?4 = 0 OR ingest_copy_state = 'running')
               AND status = 'COMPLETED' AND ingested_at IS NULL AND file_path = ?5",
            params![now, id, to, running_only, current],
        )?;
        if n == 0 {
            return Ok(false);
        }
        tx.execute(
            "INSERT INTO job_events (job_id, at, stage, level, message) VALUES (?, ?, NULL, 'INFO', ?)",
            params![id, now, event],
        )?;
        tx.commit()?;
        // Written by now: an error here would read as "nothing was written".
        if let Err(e) = self.log_audit("INFO", "QUEUE", &format!("Copied to Dalet Job #{id} by {actor}: {current} -> {to}")) {
            error!("Job #{id}: copied to Dalet by {actor}, but its audit row could not be written: {e:#}");
        }
        Ok(true)
    }

    /// The running copy did not land, or nobody knows (`marker`): `failed`
    /// with `code` and its WARN event, in one IMMEDIATE transaction.
    pub fn fail_ingest_copy(&self, id: i64, current: &str, code: &str, event: &str, marker: CopyMarker<'_>) -> Result<bool> {
        let (keep, earlier) = match marker {
            CopyMarker::Keep => (true, None),
            CopyMarker::Earlier(earlier) => (false, earlier),
        };
        let mut conn = self.pool.get()?;
        let now = timestamps::now_string();
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let n = tx.execute(
            "UPDATE queue SET ingest_copy_state = 'failed', ingest_copy_code = ?1, ingest_copy_at = ?2, updated_at = ?2,
                    ingest_copy_to = CASE WHEN ?3 THEN ingest_copy_to ELSE ?6 END,
                    ingest_copy_bytes = CASE WHEN ?3 THEN ingest_copy_bytes ELSE -abs(?7) END
             WHERE id = ?4 AND ingest_copy_state = 'running'
               AND status = 'COMPLETED' AND ingested_at IS NULL AND file_path = ?5",
            params![code, now, keep, id, current, earlier.map(|(to, _)| to), earlier.and_then(|(_, bytes)| bytes)],
        )?;
        if n == 0 {
            return Ok(false);
        }
        tx.execute(
            "INSERT INTO job_events (job_id, at, stage, level, message) VALUES (?, ?, NULL, 'WARN', ?)",
            params![id, now, event],
        )?;
        tx.commit()?;
        Ok(true)
    }

    /// The copy is in Dalet but the original did not move into `Ingested\`:
    /// it stays `done`, with the time it landed, `code` and its WARN event.
    pub fn ingest_copy_not_moved(&self, id: i64, current: &str, code: &str, event: &str) -> Result<bool> {
        let mut conn = self.pool.get()?;
        let now = timestamps::now_string();
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let n = tx.execute(
            "UPDATE queue SET ingest_copy_code = ?1, updated_at = ?2
             WHERE id = ?3 AND ingest_copy_state = 'done'
               AND status = 'COMPLETED' AND ingested_at IS NULL AND file_path = ?4",
            params![code, now, id, current],
        )?;
        if n == 0 {
            return Ok(false);
        }
        tx.execute(
            "INSERT INTO job_events (job_id, at, stage, level, message) VALUES (?, ?, NULL, 'WARN', ?)",
            params![id, now, event],
        )?;
        tx.commit()?;
        Ok(true)
    }

    /// The move of a `done` copy is tried again: the code of the last try goes.
    pub fn retry_ingest_copy_move(&self, id: i64, current: &str) -> Result<bool> {
        let conn = self.pool.get()?;
        let n = conn.execute(
            "UPDATE queue SET ingest_copy_code = NULL
             WHERE id = ?1 AND ingest_copy_state = 'done'
               AND status = 'COMPLETED' AND ingested_at IS NULL AND file_path = ?2",
            params![id, current],
        )?;
        Ok(n == 1)
    }

    /// The marker paths of every job but `id` whose file name is `name` (ASCII
    /// case-insensitive). A longer name ending in `name` may be listed: the
    /// caller compares full paths.
    pub fn other_ingest_copies_named(&self, id: i64, name: &str) -> Result<Vec<String>> {
        let conn = self.pool.get()?;
        let mut stmt = conn.prepare(
            "SELECT ingest_copy_to FROM queue
             WHERE id <> ?1 AND ingest_copy_to IS NOT NULL AND length(ingest_copy_to) >= length(?2)
               AND lower(substr(ingest_copy_to, -length(?2))) = lower(?2)",
        )?;
        let rows = stmt.query_map(params![id, name], |r| r.get(0))?;
        Ok(rows.collect::<rusqlite::Result<Vec<String>>>()?)
    }

    /// Whether a job but `id` that was ever delivered has a file named exactly
    /// `name` (any folder, ASCII case-insensitive), now or before its move into
    /// `Ingested\`: an operator may have dragged that file into Dalet by hand.
    /// Archived and removed rows count too.
    pub fn another_delivered_job_named(&self, id: i64, name: &str) -> Result<bool> {
        let conn = self.pool.get()?;
        // `/name` against the end of `/path`, so a longer name is no match. Not `LIKE`: `_` is a wildcard there.
        Ok(conn.query_row(
            "SELECT EXISTS (SELECT 1 FROM queue
             WHERE id <> ?1 AND (delivered_at IS NOT NULL OR ingested_at IS NOT NULL OR status IN ('COMPLETED', 'COMPLETED_MANUAL'))
               AND (lower(substr('/' || replace(file_path, '\\', '/'), -length(?2) - 1)) = lower('/' || ?2)
                 OR lower(substr('/' || replace(ingest_from, '\\', '/'), -length(?2) - 1)) = lower('/' || ?2)))",
            params![id, name],
            |r| r.get(0),
        )?)
    }

    /// At start-up, before any press: a copy recorded as `running` was cut by
    /// the last stop. It becomes `failed` (`INTERRUPTED`) with one event; its
    /// marker stays, so the next press asks the folder before it copies again.
    /// Returns how many.
    pub fn settle_interrupted_ingest_copies(&self) -> Result<usize> {
        let mut conn = self.pool.get()?;
        let now = timestamps::now_string();
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let cut: Vec<(i64, Option<String>)> = tx
            .prepare("SELECT id, file_path FROM queue WHERE ingest_copy_state = 'running' ORDER BY id")?
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<rusqlite::Result<_>>()?;
        for (id, file) in &cut {
            tx.execute(
                "UPDATE queue SET ingest_copy_state = 'failed', ingest_copy_code = 'INTERRUPTED', ingest_copy_at = ?1, updated_at = ?1
                 WHERE id = ?2",
                params![now, id],
            )?;
            let name = file.as_deref().and_then(|f| f.rsplit(['\\', '/']).next()).unwrap_or_default();
            tx.execute(
                "INSERT INTO job_events (job_id, at, stage, level, message) VALUES (?, ?, NULL, 'WARN', ?)",
                params![id, now, format!("Copy to Dalet failed (INTERRUPTED) for system: {name}: the program stopped during the copy")],
            )?;
        }
        tx.commit()?;
        Ok(cut.len())
    }

    /// Tests: the database refuses to write how a copy ended (`done`, `failed`
    /// or a code), as a full or locked one would, until `on` is false again.
    #[cfg(any(test, feature = "test-support"))]
    pub fn refuse_ingest_copy_ends(&self, on: bool) -> Result<()> {
        let conn = self.pool.get()?;
        conn.execute_batch(if on {
            "CREATE TRIGGER test_refuse_copy_ends BEFORE UPDATE ON queue
             WHEN NEW.ingest_copy_state IN ('done', 'failed')
               AND (NEW.ingest_copy_state IS NOT OLD.ingest_copy_state OR NEW.ingest_copy_code IS NOT NULL)
             BEGIN SELECT RAISE(ABORT, 'a test refuses the end of a copy'); END;"
        } else {
            "DROP TRIGGER test_refuse_copy_ends;"
        })?;
        Ok(())
    }

    /// The copy states of `ids`, for the desk that follows them; an unknown id is left out.
    pub fn ingest_copy_states(&self, ids: &[i64]) -> Result<Vec<IngestCopyState>> {
        let conn = self.pool.get()?;
        let mut stmt = conn.prepare(
            "SELECT id, ingest_copy_state, ingest_copy_code, ingested_at IS NOT NULL, file_path, ingest_copy_to FROM queue
             WHERE id IN (SELECT value FROM json_each(?)) ORDER BY id",
        )?;
        let rows = stmt.query_map(params![serde_json::to_string(ids)?], |r| {
            Ok(IngestCopyState {
                id: r.get(0)?,
                state: r.get(1)?,
                code: r.get(2)?,
                ingested: r.get(3)?,
                file_path: r.get(4)?,
                copy_to: r.get(5)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// MCR's «Αρχειοθέτηση» of one job (P18.17): hidden from the lists like
    /// «Αφαίρεση», but nothing is stopped, cancelled or deleted. Only a job
    /// that neither waits nor runs: delivered, cancelled (or marked done), or
    /// one that waits for a person (which is then touched, so no second chance
    /// revives it). «Επαναφορά» ([`Self::restore_job`]) shows it again. One
    /// IMMEDIATE transaction.
    pub fn archive_job(&self, id: i64) -> Result<JobArchiveOutcome> {
        let mut conn = self.pool.get()?;
        let now = timestamps::now_string();
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let row: Option<(String, bool)> = tx
            .query_row("SELECT status, removed_at IS NOT NULL FROM queue WHERE id = ?", params![id], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })
            .optional()?;
        let Some((status, removed)) = row else {
            return Ok(JobArchiveOutcome::NotArchivable);
        };
        let Some(was) = JobStatus::parse(&status) else {
            return Ok(JobArchiveOutcome::NotArchivable);
        };
        if removed {
            return Ok(JobArchiveOutcome::NotArchivable);
        }
        match was {
            JobStatus::Pending | JobStatus::Running | JobStatus::AwaitingApproval => return Ok(JobArchiveOutcome::InWork),
            JobStatus::Completed | JobStatus::CompletedManual | JobStatus::Cancelled => {}
            JobStatus::RequiresReview | JobStatus::ManualDownload | JobStatus::Failed => {
                tx.execute(
                    "UPDATE queue SET human_touched = 1, touch_reason = COALESCE(touch_reason, 'archive') WHERE id = ?",
                    params![id],
                )?;
            }
        }
        tx.execute(
            "UPDATE queue SET removed_at = ?1, cleared_at = ?1, removed_kind = 'archive', updated_at = ?1 WHERE id = ?2",
            params![now, id],
        )?;
        tx.commit()?;
        self.log_audit("INFO", "QUEUE", &format!("Archived Job #{id}"))?;
        Ok(JobArchiveOutcome::Archived { was })
    }

    // ==========================================
    // MCR's «Απόρριψη» of a whole mail (P18.14)
    // ==========================================

    /// Stop and hide every video of the mail `key` and list the mail under
    /// «Αρχειοθετημένα»; nothing is deleted, no file is touched. Each job the
    /// mail made (its Message-ID, article videos included; never another
    /// mail's job a duplicate link points at) goes through the removal of
    /// [`Self::remove_job`]: a job already delivering and a delivered one are
    /// left as they are. The removed jobs are recorded with the mail, so
    /// [`Self::unarchive_mail`] restores exactly those. A pending re-read of
    /// the mail is dropped. One IMMEDIATE transaction with its audit row.
    pub fn archive_mail(&self, key: &str, actor: &str) -> Result<ArchiveOutcome> {
        let mut conn = self.pool.get()?;
        let now = timestamps::now_string();
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let outcome = Self::archive_mail_in(&tx, key, actor, &now)?;
        if let ArchiveOutcome::Archived(report) = &outcome {
            tx.commit()?;
            Self::count_archived(report);
        }
        Ok(outcome)
    }

    /// [`Self::archive_mail`] inside the caller's transaction. Writes nothing
    /// unless the outcome is `Archived`.
    fn archive_mail_in(tx: &rusqlite::Connection, key: &str, actor: &str, now: &str) -> Result<ArchiveOutcome> {
        let archived: Option<Option<String>> = tx
            .query_row(
                "SELECT archived_at FROM processed_mail WHERE internet_message_id = ?",
                params![key],
                |r| r.get(0),
            )
            .optional()?;
        match archived {
            None => return Ok(ArchiveOutcome::NoSuchMail),
            Some(Some(_)) => return Ok(ArchiveOutcome::AlreadyArchived),
            Some(None) => {}
        }
        let jobs: Vec<(i64, bool)> = {
            let mut stmt =
                tx.prepare("SELECT id, removed_at IS NOT NULL FROM queue WHERE email_message_id = ? ORDER BY id")?;
            let rows = stmt.query_map(params![key], |r| Ok((r.get(0)?, r.get(1)?)))?;
            rows.collect::<rusqlite::Result<_>>()?
        };
        let mut report = MailArchive::default();
        for (id, removed) in jobs {
            if removed {
                report.already_removed += 1;
                continue;
            }
            match Self::remove_in(tx, id, now)? {
                RemoveOutcome::Removed { was } => {
                    tx.execute(
                        "INSERT INTO mail_archive_jobs (internet_message_id, job_id, was, removed_at) VALUES (?, ?, ?, ?)",
                        params![key, id, was.as_str(), now],
                    )?;
                    report.removed.push(ArchivedJob { id, was });
                }
                RemoveOutcome::TooLate => report.delivering += 1,
                RemoveOutcome::NotRemovable => report.finished += 1,
            }
        }
        tx.execute(
            "UPDATE processed_mail SET archived_at = ? WHERE internet_message_id = ?",
            params![now, key],
        )?;
        // An archived mail is not read again by itself (P11.11b) or by a request made before.
        tx.execute("DELETE FROM mail_reprocess WHERE internet_message_id = ?", params![key])?;
        let ids: Vec<String> = report.removed.iter().map(|j| format!("#{}", j.id)).collect();
        tx.execute(
            "INSERT INTO audit_logs (level, category, message, timestamp) VALUES ('WARN', 'EMAIL', ?, strftime('%Y-%m-%dT%H:%M:%fZ','now'))",
            params![format!(
                "Mail {key} archived by {actor}: removed {} [{}], left delivering {}, left finished {}",
                report.removed.len(),
                ids.join(", "),
                report.delivering,
                report.finished
            )],
        )?;
        Ok(ArchiveOutcome::Archived(report))
    }

    /// «Επαναφορά» of an archived mail (P18.14): it is listed again and the
    /// jobs its archive removed are restored as [`Self::restore_job`] does (a
    /// job cancelled by the archive stays CANCELLED). A job removed one by one,
    /// before or after, stays removed. One IMMEDIATE transaction.
    pub fn unarchive_mail(&self, key: &str, actor: &str) -> Result<UnarchiveOutcome> {
        let mut conn = self.pool.get()?;
        let now = timestamps::now_string();
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let outcome = Self::unarchive_mail_in(&tx, key, actor, &now)?;
        if matches!(outcome, UnarchiveOutcome::Unarchived { .. }) {
            tx.commit()?;
        }
        Ok(outcome)
    }

    /// [`Self::unarchive_mail`] inside the caller's transaction. Writes
    /// nothing unless the outcome is `Unarchived`.
    fn unarchive_mail_in(tx: &rusqlite::Connection, key: &str, actor: &str, now: &str) -> Result<UnarchiveOutcome> {
        let archived: Option<Option<String>> = tx
            .query_row(
                "SELECT archived_at FROM processed_mail WHERE internet_message_id = ?",
                params![key],
                |r| r.get(0),
            )
            .optional()?;
        match archived {
            None => return Ok(UnarchiveOutcome::NoSuchMail),
            Some(None) => return Ok(UnarchiveOutcome::NotArchived),
            Some(Some(_)) => {}
        }
        let recorded: Vec<(i64, String)> = {
            let mut stmt = tx.prepare(
                "SELECT job_id, removed_at FROM mail_archive_jobs WHERE internet_message_id = ? ORDER BY job_id",
            )?;
            let rows = stmt.query_map(params![key], |r| Ok((r.get(0)?, r.get(1)?)))?;
            rows.collect::<rusqlite::Result<_>>()?
        };
        let mut restored = Vec::new();
        for (id, removed_at) in recorded {
            if Self::restore_in(tx, id, now, Some(&removed_at))? > 0 {
                restored.push(id);
            }
        }
        tx.execute("DELETE FROM mail_archive_jobs WHERE internet_message_id = ?", params![key])?;
        tx.execute(
            "UPDATE processed_mail SET archived_at = NULL WHERE internet_message_id = ?",
            params![key],
        )?;
        // Its dismissal does not count any more (P22.1); a mail archived otherwise has none.
        tx.execute(
            "UPDATE mail_dismissals SET undone_at = ? WHERE internet_message_id = ? AND undone_at IS NULL",
            params![now, key],
        )?;
        let ids: Vec<String> = restored.iter().map(|id| format!("#{id}")).collect();
        tx.execute(
            "INSERT INTO audit_logs (level, category, message, timestamp) VALUES ('INFO', 'EMAIL', ?, strftime('%Y-%m-%dT%H:%M:%fZ','now'))",
            params![format!("Mail {key} restored from the archive by {actor}: restored {} [{}]", restored.len(), ids.join(", "))],
        )?;
        Ok(UnarchiveOutcome::Unarchived { restored })
    }

    /// The jobs the archive of mail `key` removed and «Επαναφορά» would
    /// restore (P18.14); empty when it is not archived.
    pub fn mail_archive_job_ids(&self, key: &str) -> Result<Vec<i64>> {
        let conn = self.pool.get()?;
        let mut stmt = conn.prepare(
            "SELECT a.job_id FROM mail_archive_jobs a JOIN queue q ON q.id = a.job_id
             WHERE a.internet_message_id = ? AND q.removed_at = a.removed_at ORDER BY a.job_id",
        )?;
        let rows = stmt.query_map(params![key], |r| r.get(0))?;
        Ok(rows.collect::<rusqlite::Result<Vec<i64>>>()?)
    }

    /// When the mail `key` was archived (P18.14); `None` when it is not, or
    /// there is no such mail.
    pub fn mail_archived_at(&self, key: &str) -> Result<Option<DateTime<Utc>>> {
        let conn = self.pool.get()?;
        let at: Option<Option<String>> = conn
            .query_row(
                "SELECT archived_at FROM processed_mail WHERE internet_message_id = ?",
                params![key],
                |r| r.get(0),
            )
            .optional()?;
        Ok(timestamps::parse_opt(at.flatten()))
    }

    // ==========================================
    // The record of MCR's dismissals (P22.1)
    // ==========================================

    /// MCR's «Απόρριψη» of the mail `key`: [`Self::archive_mail`] and its row in
    /// `mail_dismissals`, in one IMMEDIATE transaction, so neither is there
    /// without the other and two desks at once leave one row. A mail archived
    /// before gets no second row.
    pub fn dismiss_mail(&self, key: &str, actor: &str, advised: bool, tools: &DismissTools) -> Result<ArchiveOutcome> {
        let mut conn = self.pool.get()?;
        let now = timestamps::now_string();
        let how = if advised { DismissHow::Advised } else { DismissHow::Manual };
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let outcome = match Self::dismiss_in(&tx, key, actor, how, tools, &now)? {
            Some(outcome) => outcome,
            None => ArchiveOutcome::NoSuchMail,
        };
        if let ArchiveOutcome::Archived(report) = &outcome {
            tx.commit()?;
            Self::count_archived(report);
        }
        Ok(outcome)
    }

    /// Dismiss those of `keys` whose advice is still sure, each worked out on
    /// the rows of this one IMMEDIATE transaction: a mail that got a job, was
    /// archived or went away a moment ago is left as it is (`skipped`).
    pub fn dismiss_advised_mails(&self, keys: &[String], actor: &str, tools: &DismissTools) -> Result<DismissedBatch> {
        let mut conn = self.pool.get()?;
        let now = timestamps::now_string();
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let mut out = DismissedBatch::default();
        let mut seen = std::collections::HashSet::new();
        for key in keys.iter().filter(|k| seen.insert(k.as_str())) {
            match Self::dismiss_in(&tx, key, actor, DismissHow::AdvisedAll, tools, &now)? {
                Some(ArchiveOutcome::Archived(report)) => out.done.push((key.clone(), report)),
                _ => out.skipped.push(key.clone()),
            }
        }
        if !out.done.is_empty() {
            tx.commit()?;
            for (_, report) in &out.done {
                Self::count_archived(report);
            }
        }
        Ok(out)
    }

    fn count_archived(report: &MailArchive) {
        for _ in report.removed.iter().filter(|j| Self::removal_cancels(j.was)) {
            count_finished(JobStatus::Cancelled);
        }
    }

    /// One dismissal inside the caller's transaction. `None`: `how` is
    /// `AdvisedAll` and the mail's advice, read here, is not sure (any more),
    /// or the mail waits to be read again.
    /// Writes nothing unless the outcome is `Archived`.
    fn dismiss_in(
        tx: &rusqlite::Connection,
        key: &str,
        actor: &str,
        how: DismissHow,
        tools: &DismissTools,
        now: &str,
    ) -> Result<Option<ArchiveOutcome>> {
        let Some(mail) = tx.query_row(INBOX_ONE_MAIL_SQL, params![key], Self::map_inbox_mail_row).optional()? else {
            return Ok(Some(ArchiveOutcome::NoSuchMail));
        };
        if mail.archived_at.is_some() {
            return Ok(Some(ArchiveOutcome::AlreadyArchived));
        }
        let sender = mail.from_address.as_deref().map(|a| a.trim().to_lowercase()).filter(|a| !a.is_empty());
        let subject = mail.subject.clone();
        let phrase = Some((tools.phrase)(subject.as_deref().unwrap_or(""))).filter(|p| !p.is_empty());
        // Before the archive: it takes the mail's videos away.
        let jobs: Vec<crate::models::InboxJobRow> = {
            let also = serde_json::to_string(&(tools.referenced)(std::slice::from_ref(&mail)))?;
            let mut stmt = tx.prepare_cached(INBOX_JOBS_OF_MAIL_SQL)?;
            let rows = stmt.query_map(params![key, also], Self::map_inbox_job_row)?;
            rows.collect::<rusqlite::Result<_>>()?
        };
        let advice = (tools.advice)(mail, jobs);
        if how == DismissHow::AdvisedAll {
            // Someone asked to have this mail read again: the archive would drop the
            // request, and with it the video they saw. Only a click on the mail itself may.
            let reread: bool = tx.query_row(
                "SELECT EXISTS (SELECT 1 FROM mail_reprocess WHERE internet_message_id = ?)",
                params![key],
                |r| r.get(0),
            )?;
            if reread || !advice.as_ref().is_some_and(|a| a.sure) {
                return Ok(None);
            }
        }
        let outcome = Self::archive_mail_in(tx, key, actor, now)?;
        if matches!(outcome, ArchiveOutcome::Archived(_)) {
            tx.execute(
                "INSERT INTO mail_dismissals (internet_message_id, sender, subject, phrase, how, advice, actor, dismissed_at)
                 VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
                params![key, sender, subject, phrase, how.as_str(), advice.map(|a| a.code), actor, now],
            )?;
        }
        Ok(Some(outcome))
    }

    /// The dismissals that still stand (the mail was not restored) made at or
    /// after `since`, newest first.
    pub fn mail_dismissals_since(&self, since: DateTime<Utc>) -> Result<Vec<crate::models::MailDismissal>> {
        let conn = self.pool.get()?;
        let mut stmt = conn.prepare(
            "SELECT internet_message_id, sender, subject, phrase, how, advice, actor, dismissed_at
             FROM mail_dismissals WHERE undone_at IS NULL AND dismissed_at >= ? ORDER BY dismissed_at DESC, id DESC",
        )?;
        let rows = stmt.query_map(params![timestamps::format(since)], |r| {
            Ok(crate::models::MailDismissal {
                key: r.get(0)?,
                sender: r.get(1)?,
                subject: r.get(2)?,
                phrase: r.get(3)?,
                how: r.get(4)?,
                advice: r.get(5)?,
                actor: r.get(6)?,
                dismissed_at: timestamps::parse_opt(r.get(7)?),
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// Every sender MCR dismissed a mail of (and did not restore it), and
    /// whether a stored mail of that address ever made a job: one in its
    /// record, one still in the queue, or one an earlier copy of it made
    /// (P18.18).
    pub fn dismissed_senders(&self) -> Result<HashMap<String, crate::models::SenderHistory>> {
        let conn = self.pool.get()?;
        let mut stmt = conn.prepare(
            r#"SELECT d.sender, d.n,
                      EXISTS (SELECT 1 FROM processed_mail p
                              WHERE lower(trim(p.from_address)) = d.sender
                                AND (COALESCE(p.jobs_json, '[]') NOT IN ('[]', '')
                                     OR instr(COALESCE(p.parse_json, ''), '"same_as_earlier"') > 0
                                     OR EXISTS (SELECT 1 FROM queue q WHERE q.email_message_id = p.internet_message_id)))
               FROM (SELECT sender, COUNT(DISTINCT internet_message_id) AS n FROM mail_dismissals
                     WHERE undone_at IS NULL AND sender IS NOT NULL GROUP BY sender) d"#,
        )?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                crate::models::SenderHistory { dismissed: r.get::<_, i64>(1)?.max(0) as usize, made_jobs: r.get(2)? },
            ))
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Every stored mail of the addresses `senders` (lowercase), newest first.
    /// `has_jobs` as in [`Self::dismissed_senders`].
    pub fn mails_of_senders(&self, senders: &[String]) -> Result<Vec<crate::models::SenderMail>> {
        let conn = self.pool.get()?;
        let mut stmt = conn.prepare(
            r#"SELECT p.internet_message_id, lower(trim(p.from_address)), p.from_name, p.subject,
                      COALESCE(p.received_at, p.processed_at),
                      (COALESCE(p.jobs_json, '[]') NOT IN ('[]', '')
                       OR instr(COALESCE(p.parse_json, ''), '"same_as_earlier"') > 0
                       OR EXISTS (SELECT 1 FROM queue q WHERE q.email_message_id = p.internet_message_id))
               FROM processed_mail p
               WHERE lower(trim(p.from_address)) IN (SELECT value FROM json_each(?))
               ORDER BY COALESCE(p.received_at, p.processed_at) DESC"#,
        )?;
        let rows = stmt.query_map(params![serde_json::to_string(senders)?], |r| {
            Ok(crate::models::SenderMail {
                key: r.get(0)?,
                sender: r.get(1)?,
                from_name: r.get(2)?,
                subject: r.get(3)?,
                at: timestamps::parse_opt(r.get(4)?),
                has_jobs: r.get(5)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// MCR said no to a rule suggestion (an empty `phrase`: the rule for the
    /// sender alone). Saying it again moves its time on.
    pub fn decline_mail_suggestion(&self, sender: &str, phrase: &str, by: &str) -> Result<()> {
        let conn = self.pool.get()?;
        conn.execute(
            "INSERT INTO mail_suggestion_declines (sender, phrase, declined_at, declined_by) VALUES (?, ?, ?, ?)
             ON CONFLICT(sender, phrase) DO UPDATE SET declined_at = excluded.declined_at, declined_by = excluded.declined_by",
            params![sender.trim().to_lowercase(), phrase.trim(), timestamps::now_string(), by],
        )?;
        Ok(())
    }

    /// The suggestions MCR declined at or after `since`.
    pub fn mail_suggestion_declines(&self, since: DateTime<Utc>) -> Result<Vec<crate::models::SuggestionDecline>> {
        let conn = self.pool.get()?;
        let mut stmt =
            conn.prepare("SELECT sender, phrase, declined_at FROM mail_suggestion_declines WHERE declined_at >= ?")?;
        let rows = stmt.query_map(params![timestamps::format(since)], |r| {
            Ok(crate::models::SuggestionDecline {
                sender: r.get(0)?,
                phrase: r.get(1)?,
                declined_at: timestamps::parse_opt(r.get(2)?),
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    // ==========================================
    // «Καθαρισμός λίστας» and the nightly archive (P18.15)
    // ==========================================

    /// The mail of `scope` not archived yet, split into finished and open.
    /// Finished: every video of the mail is COMPLETED, COMPLETED_MANUAL,
    /// CANCELLED, removed, or FAILED and cleared by MCR (an uncleared failure
    /// is still on the review list), or the mail made none (no links, ignored,
    /// photos only); and the mail itself did not fail, has no re-read asked
    /// for, and has no links waiting past the limit (`links_wait`, the Email
    /// tab's rule on the stored `parse_json` and `jobs_json`). Reads only.
    pub fn finished_mail(&self, scope: FinishedScope, links_wait: LinksWait) -> Result<FinishedMail> {
        let conn = self.pool.get()?;
        Self::finished_mail_in(&conn, scope, links_wait)
    }

    fn finished_mail_in(conn: &rusqlite::Connection, scope: FinishedScope, links_wait: LinksWait) -> Result<FinishedMail> {
        // The window is the Email tab's own test (`INBOX_MAIL_SQL`), so the
        // count asked about is the list the desk sees.
        let mut stmt = conn.prepare(
            "SELECT p.internet_message_id, p.received_at, p.processed_at,
                    (SELECT MAX(q.updated_at) FROM queue q WHERE q.email_message_id = p.internet_message_id),
                    p.outcome = 'FAILED'
                    OR EXISTS (SELECT 1 FROM queue q
                               WHERE q.email_message_id = p.internet_message_id AND q.removed_at IS NULL
                                 AND (q.status NOT IN ('COMPLETED', 'COMPLETED_MANUAL', 'FAILED', 'CANCELLED')
                                      OR (q.status = 'FAILED' AND q.cleared_at IS NULL)))
                    OR EXISTS (SELECT 1 FROM mail_reprocess r WHERE r.internet_message_id = p.internet_message_id),
                    p.parse_json, p.jobs_json
             FROM processed_mail p
             WHERE p.archived_at IS NULL AND (?1 IS NULL OR COALESCE(p.received_at, p.processed_at) >= ?1)
             ORDER BY COALESCE(p.received_at, p.processed_at), p.internet_message_id",
        )?;
        let since = scope.since.map(timestamps::format);
        let rows = stmt.query_map(params![since], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, Option<String>>(1)?,
                r.get::<_, Option<String>>(2)?,
                r.get::<_, Option<String>>(3)?,
                r.get::<_, bool>(4)?,
                r.get::<_, Option<String>>(5)?,
                r.get::<_, Option<String>>(6)?,
            ))
        })?;
        let mut out = FinishedMail::default();
        for row in rows {
            let (key, received, processed, jobs_changed, open, parse_json, jobs_json) = row?;
            if let Some(before) = scope.active_before {
                let last = [received, processed, jobs_changed].into_iter().filter_map(timestamps::parse_opt).max();
                // A mail with no readable time is not "before today".
                if last.is_none_or(|at| at >= before) {
                    continue;
                }
            }
            if open || links_wait(parse_json.as_deref(), jobs_json.as_deref().unwrap_or("[]")) {
                out.kept_open += 1;
            } else {
                out.keys.push(key);
            }
        }
        Ok(out)
    }

    /// Archive every finished mail of `scope` (P18.15); with `only`, just
    /// those of its keys still finished (the list MCR confirmed). Only the
    /// mail is marked: its videos have all ended and are left exactly as they
    /// are (no status, `cleared_at`, `removed_at` or `human_touched` changes),
    /// so «Αναίρεση» has no video to restore. One IMMEDIATE transaction, so
    /// the check and the archive see the same rows, with an audit row per mail
    /// and one for the batch. Returns the keys archived.
    pub fn archive_finished_mail(
        &self,
        scope: FinishedScope,
        only: Option<&[String]>,
        actor: &str,
        links_wait: LinksWait,
    ) -> Result<FinishedMail> {
        let mut conn = self.pool.get()?;
        let now = timestamps::now_string();
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let finished = Self::finished_mail_in(&tx, scope, links_wait)?;
        let only: Option<std::collections::HashSet<&str>> = only.map(|keys| keys.iter().map(String::as_str).collect());
        let mut out = FinishedMail { kept_open: finished.kept_open, ..FinishedMail::default() };
        for key in finished.keys {
            if only.as_ref().is_some_and(|only| !only.contains(key.as_str())) {
                continue;
            }
            let n = tx.execute(
                "UPDATE processed_mail SET archived_at = ? WHERE internet_message_id = ? AND archived_at IS NULL",
                params![now, key],
            )?;
            if n == 1 {
                tx.execute(
                    "INSERT INTO audit_logs (level, category, message, timestamp) VALUES ('INFO', 'EMAIL', ?, strftime('%Y-%m-%dT%H:%M:%fZ','now'))",
                    params![format!("Mail {key} archived by {actor}: finished, no video changed")],
                )?;
                out.keys.push(key);
            }
        }
        if !out.keys.is_empty() {
            tx.execute(
                "INSERT INTO audit_logs (level, category, message, timestamp) VALUES ('INFO', 'EMAIL', ?, strftime('%Y-%m-%dT%H:%M:%fZ','now'))",
                params![format!(
                    "Finished mail archived by {actor}: {} archived, {} still open",
                    out.keys.len(),
                    out.kept_open
                )],
            )?;
            tx.commit()?;
        }
        Ok(out)
    }

    /// The nightly run (P18.15): the finished mail whose last activity was
    /// before the start of the local day `now` falls in.
    pub fn archive_finished_before_today(&self, now: DateTime<Utc>, actor: &str, links_wait: LinksWait) -> Result<FinishedMail> {
        let scope = FinishedScope { since: None, active_before: Some(timestamps::local_midnight(now)) };
        self.archive_finished_mail(scope, None, actor, links_wait)
    }

    /// «Αναίρεση» of a batch archive (P18.15): each mail of `keys` still
    /// archived is restored as [`Self::unarchive_mail`] does; one IMMEDIATE
    /// transaction. Returns each restored mail with the jobs it restored.
    pub fn unarchive_mails(&self, keys: &[String], actor: &str) -> Result<Vec<(String, Vec<i64>)>> {
        let mut conn = self.pool.get()?;
        let now = timestamps::now_string();
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let mut done = Vec::new();
        for key in keys {
            if let UnarchiveOutcome::Unarchived { restored } = Self::unarchive_mail_in(&tx, key, actor, &now)? {
                done.push((key.clone(), restored));
            }
        }
        if !done.is_empty() {
            tx.commit()?;
        }
        Ok(done)
    }

    /// A journalist cancels one of their own videos while it still waits
    /// (P7.3). One guarded UPDATE: ownership and PENDING are checked in the
    /// same statement that changes the row, so nothing can slip in between.
    pub fn cancel_own_pending(&self, id: i64, user_id: i64) -> Result<OwnCancelOutcome> {
        let mut conn = self.pool.get()?;
        let now = timestamps::now_string();
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let waiting = Self::waits_for_watchfolder(&tx, id)?;
        let n = tx.execute(
            r#"
            UPDATE queue
            SET status = 'CANCELLED', lease_owner = NULL, lease_expires_at = NULL, not_before = NULL,
                delivery_wait = 0, ready_path = NULL, ready_bytes = NULL, ready_sha256 = NULL, ready_at = NULL,
                completed_at = ?, updated_at = ?,
                human_touched = 1, touch_reason = COALESCE(touch_reason, 'cancel')
            WHERE id = ? AND submitted_by_user_id = ? AND status = 'PENDING'
              -- R2: its file may already be in Dalet; the marker check settles it.
              AND NOT (delivery_wait = 1 AND delivering_to IS NOT NULL)
            "#,
            params![now, now, id, user_id],
        )?;
        if n > 0 {
            // A waiting trusted-recipe delivery may already be in Dalet (P11.2b).
            if waiting {
                Self::close_waiting_auto_delivery(&tx, id, &now)?;
            }
            record_outcome_best_effort(&tx, id, "cancelled", &now, false);
            tx.commit()?;
            count_finished(JobStatus::Cancelled);
            return Ok(OwnCancelOutcome::Cancelled);
        }
        drop(tx);
        let owned: Option<i64> = conn
            .query_row(
                "SELECT id FROM queue WHERE id = ? AND submitted_by_user_id = ?",
                params![id, user_id],
                |r| r.get(0),
            )
            .optional()?;
        Ok(if owned.is_some() { OwnCancelOutcome::NotCancellable } else { OwnCancelOutcome::NotFound })
    }

    /// The account's "notify me on completion" choice; `None` for no such user.
    pub fn get_notify_on_completion(&self, user_id: i64) -> Result<Option<bool>> {
        let conn = self.pool.get()?;
        let v: Option<i64> = conn
            .query_row(
                "SELECT notify_on_completion FROM users WHERE id = ?",
                params![user_id],
                |r| r.get(0),
            )
            .optional()?;
        Ok(v.map(|n| n != 0))
    }

    /// Store the choice for this account only; `false` when there is no such user.
    pub fn set_notify_on_completion(&self, user_id: i64, on: bool) -> Result<bool> {
        let conn = self.pool.get()?;
        let n = conn.execute(
            "UPDATE users SET notify_on_completion = ? WHERE id = ?",
            params![on as i64, user_id],
        )?;
        Ok(n > 0)
    }

    /// MCR discards a job: the row and its history go. A job that had not
    /// ended gets its `discarded` outcome row first, in the same transaction
    /// (P11.0); a finished one (COMPLETED, COMPLETED_MANUAL, CANCELLED) already
    /// has the row of its ending, so tidying it away writes none.
    pub fn delete_job(&self, id: i64) -> Result<()> {
        let mut conn = self.pool.get()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let status: Option<String> = tx
            .query_row("SELECT status FROM queue WHERE id = ?", params![id], |r| r.get(0))
            .optional()?;
        if status.is_some_and(|s| NOT_ENDED_STATUSES.contains(&s.as_str())) {
            record_outcome_best_effort(&tx, id, "discarded", &timestamps::now_string(), true);
        }
        tx.execute("DELETE FROM queue WHERE id = ?", params![id])?;
        tx.commit()?;
        self.log_audit("WARN", "QUEUE", &format!("Deleted Job #{}", id))?;
        Ok(())
    }

    /// The admin page's purge: retention's batched path with the admin's
    /// cutoff; the route writes the one audit row. Each batch commits on its
    /// own, so a later batch's error comes with the jobs already purged.
    pub fn purge_completed_jobs(&self, older_than_days: i64) -> (usize, Option<anyhow::Error>) {
        let (counts, error) = self.purge_completed_jobs_with(older_than_days, RETENTION_BATCH);
        (counts.jobs, error)
    }

    /// [`Self::purge_completed_jobs`] with the batch size a test can make small.
    fn purge_completed_jobs_with(&self, older_than_days: i64, batch: i64) -> (RetentionCounts, Option<anyhow::Error>) {
        let mut counts = RetentionCounts::default();
        let cutoff = timestamps::format(Utc::now() - Duration::days(older_than_days));
        let error = self.purge_jobs_in_batches(PURGE_COMPLETED_IDS_SQL, &cutoff, batch, &mut counts).err();        (counts, error)
    }

    /// Discard every failed and review job; each gets its `discarded` outcome
    /// row (P11.0) in the transaction that deletes it.
    pub fn clear_failed_jobs(&self) -> Result<usize> {
        let mut conn = self.pool.get()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let ids: Vec<i64> = {
            let mut stmt = tx.prepare("SELECT id FROM queue WHERE status IN ('FAILED', 'REQUIRES_REVIEW')")?;
            let rows = stmt.query_map([], |r| r.get(0))?;
            rows.collect::<rusqlite::Result<Vec<_>>>()?
        };
        let now = timestamps::now_string();
        for id in &ids {
            record_outcome_best_effort(&tx, *id, "discarded", &now, true);
        }
        let count = tx.execute(
            "DELETE FROM queue WHERE status IN ('FAILED', 'REQUIRES_REVIEW')",
            [],
        )?;
        tx.commit()?;
        self.log_audit("WARN", "ADMIN", &format!("Cleared {} failed/review jobs from queue", count))?;
        Ok(count)
    }

    /// Compact the database, then truncate the WAL the VACUUM filled (P17.21).
    /// Blocking; callers go through `maintenance::vacuum_when_idle`. The
    /// checkpoint is best effort: it never turns a done VACUUM into an error.
    pub fn vacuum_database(&self) -> Result<()> {
        let conn = self.pool.get()?;
        conn.execute_batch("VACUUM;")?;
        self.log_audit("INFO", "ADMIN", "SQLite database vacuum executed.")?;
        match conn.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |r| {
            Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?, r.get::<_, i64>(2)?))
        }) {
            Ok((0, _, _)) => info!("WAL truncated after VACUUM"),
            Ok((busy, log, checkpointed)) => {
                warn!(busy, log, checkpointed, "WAL not truncated after VACUUM: readers still held it")
            }
            Err(e) => warn!("WAL checkpoint after VACUUM failed: {e}"),
        }
        Ok(())
    }

    /// Copy the live database into `dest` with SQLite's online backup API
    /// (P11.13): one step, so the copy is one consistent snapshot, taken under
    /// a read transaction that does not stop the workers writing (WAL). An
    /// existing `dest` is replaced. Blocking: call it off the async threads.
    pub fn backup_database(&self, dest: &Path) -> Result<()> {
        self.backup_database_with(dest, &mut || {})
    }

    /// [`Self::backup_database`], running `during_copy` once the backup holds
    /// its snapshot (a read transaction on the source) and before it copies:
    /// whatever commits meanwhile is not in the copy, and is not held up.
    pub fn backup_database_with(&self, dest: &Path, during_copy: &mut dyn FnMut()) -> Result<()> {
        let conn = self.pool.get()?;
        copy_database(&conn, dest, during_copy)
    }

    /// Jobs waiting for a person (P11.14): in review, for a manual download, or
    /// held for approval, not cleared from the desk, with when they started
    /// waiting (held: when the video was held; otherwise when the job ended
    /// there). A row whose time cannot be read is left out. All of them, the
    /// longest waiting first: a cap would hide the newest, which are the ones
    /// about to cross the alert's limit.
    pub fn jobs_waiting_for_person(&self) -> Result<Vec<WaitingForPerson>> {
        let conn = self.pool.get()?;
        let mut stmt = conn.prepare(
            "SELECT q.id, q.slug, q.status,
                    CASE WHEN q.status = 'AWAITING_APPROVAL' THEN COALESCE(h.created_at, q.updated_at)
                         ELSE COALESCE(q.completed_at, q.updated_at) END AS since
               FROM queue q
               LEFT JOIN held_outputs h ON h.job_id = q.id
              WHERE q.status IN ('REQUIRES_REVIEW', 'MANUAL_DOWNLOAD', 'AWAITING_APPROVAL')
                AND q.cleared_at IS NULL
              ORDER BY since ASC",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?, r.get::<_, Option<String>>(3)?))
        })?;
        let mut out = Vec::new();
        for row in rows {
            let (id, slug, status, since) = row?;
            if let Some(since) = since.as_deref().and_then(timestamps::parse) {
                out.push(WaitingForPerson { id, slug, status, since });
            }
        }
        Ok(out)
    }

    /// `PRAGMA quick_check` of the live database (P11.13): `["ok"]` when it
    /// is sound, otherwise up to 20 lines naming the problems. Blocking.
    pub fn quick_check(&self) -> Result<Vec<String>> {
        let conn = self.pool.get()?;
        Self::quick_check_on(&conn)
    }

    /// `PRAGMA quick_check` of the database file at `path`, opened read-only
    /// (a fresh backup is checked before it counts). Blocking.
    pub fn quick_check_file(path: &Path) -> Result<Vec<String>> {
        let conn = rusqlite::Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
            .with_context(|| format!("could not open {path:?}"))?;
        Self::quick_check_on(&conn)
    }

    fn quick_check_on(conn: &rusqlite::Connection) -> Result<Vec<String>> {
        let mut stmt = conn.prepare("PRAGMA quick_check(20)")?;
        let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    fn map_job_row(row: &rusqlite::Row) -> rusqlite::Result<Job> {
        let status_str: String = row.get("status")?;
        let stage_str: String = row.get("stage").unwrap_or_else(|_| "QUEUED".to_string());

        // An unrecognised status means the row is corrupt or was written by a
        // newer build. Surfacing it as REQUIRES_REVIEW puts it in front of an
        // operator instead of hiding it behind a plausible state (defect D-21),
        // and the warning names the value so it is diagnosable.
        let status = JobStatus::parse(&status_str).unwrap_or_else(|| {
            tracing::warn!(
                job_id = row.get::<_, i64>("id").unwrap_or(-1),
                status = %status_str,
                "Unrecognised job status in database; treating as REQUIRES_REVIEW"
            );
            JobStatus::RequiresReview
        });

        Ok(Job {
            id: row.get("id")?,
            url: row.get("url")?,
            slug: row.get("slug")?,
            journalist: row.get("journalist")?,
            keyword: row.get("keyword")?,
            index_str: row.get("index_str")?,
            status,
            stage: JobStage::parse(&stage_str).unwrap_or(JobStage::Queued),
            progress: row.get("progress")?,
            speed: row.get("speed")?,
            eta: row.get("eta")?,
            priority: row.get("priority")?,
            error_message: row.get("error_message")?,
            media_format: row.get("media_format")?,
            file_path: row.get("file_path")?,
            duration_secs: row.get("duration_secs")?,
            submitted_by_user_id: row.get("submitted_by_user_id")?,
            email_source: row.get("email_source")?,
            notes: row.get("notes")?,

            url_normalized: row.get("url_normalized").ok().flatten(),
            attempts: row.get("attempts").unwrap_or(0),
            max_attempts: row.get("max_attempts").unwrap_or(3),
            lease_owner: row.get("lease_owner").ok().flatten(),
            lease_expires_at: timestamps::parse_opt(row.get("lease_expires_at").ok().flatten()),
            stage_started_at: timestamps::parse_opt(row.get("stage_started_at").ok().flatten()),
            not_before: timestamps::parse_opt(row.get("not_before").ok().flatten()),
            error_code: row.get("error_code").ok().flatten(),
            source_path: row.get("source_path").ok().flatten(),
            compliance_json: row.get("compliance_json").ok().flatten(),
            candidates_json: row.get("candidates_json").ok().flatten(),
            extraction_method: row.get("extraction_method").ok().flatten(),
            stage_timings_json: row.get("stage_timings_json").ok().flatten(),
            email_message_id: row.get("email_message_id").ok().flatten(),
            group_code: row.get("group_code").ok().flatten(),
            max_videos: row.get("max_videos").ok().flatten(),
            parent_job_id: row.get("parent_job_id").ok().flatten(),
            delivered_at: timestamps::parse_opt(row.get("delivered_at").ok().flatten()),
            completed_at: timestamps::parse_opt(row.get("completed_at").ok().flatten()),
            cleared_at: timestamps::parse_opt(row.get("cleared_at").ok().flatten()),
            removed_at: timestamps::parse_opt(row.get("removed_at").ok().flatten()),
            done_at: timestamps::parse_opt(row.get("done_at").ok().flatten()),
            done_by: row.get("done_by").ok().flatten(),
            removed_kind: row.get("removed_kind").ok().flatten(),
            ingested_at: timestamps::parse_opt(row.get("ingested_at").ok().flatten()),
            ingested_by: row.get("ingested_by").ok().flatten(),
            ingest_from: row.get("ingest_from").ok().flatten(),
            ingest_to: row.get("ingest_to").ok().flatten(),
            ingest_copy_state: row.get("ingest_copy_state").ok().flatten(),
            ingest_copy_code: row.get("ingest_copy_code").ok().flatten(),
            ingest_copy_at: timestamps::parse_opt(row.get("ingest_copy_at").ok().flatten()),
            delivery_wait: row.get::<_, Option<i64>>("delivery_wait").ok().flatten().unwrap_or(0) != 0,
            ready_path: row.get("ready_path").ok().flatten(),
            ready_bytes: row.get("ready_bytes").ok().flatten(),
            ready_sha256: row.get("ready_sha256").ok().flatten(),
            ready_at: timestamps::parse_opt(row.get("ready_at").ok().flatten()),
            retry_from: timestamps::parse_opt(row.get("retry_from").ok().flatten()),
            human_touched: row.get::<_, Option<i64>>("human_touched").ok().flatten().unwrap_or(0) != 0,
            touch_reason: row.get("touch_reason").ok().flatten(),
            first_error_code: row.get("first_error_code").ok().flatten(),
            same_video_as: row.get("same_video_as").ok().flatten(),
            mail_folder: row.get("mail_folder").ok().flatten(),
            mail_day: row
                .get::<_, Option<String>>("mail_day")
                .ok()
                .flatten()
                .and_then(|d| chrono::NaiveDate::parse_from_str(&d, "%Y-%m-%d").ok()),
            keyword_source: row.get("keyword_source").ok().flatten(),
            clip_state: row.get("clip_state").ok().flatten(),
            clip_in_ms: row.get("clip_in_ms").ok().flatten(),
            clip_out_ms: row.get("clip_out_ms").ok().flatten(),
            clip_source: row.get("clip_source").ok().flatten(),
            source_secs: row.get("source_secs").ok().flatten(),
            source_title: row.get("source_title").ok().flatten(),

            created_at: timestamps::parse_opt(row.get("created_at").ok()),
            updated_at: timestamps::parse_opt(row.get("updated_at").ok()),
        })
    }

    // ==========================================
    // User & Authentication Operations
    // ==========================================

    pub fn create_user(
        &self,
        email: &str,
        password: &str,
        role: UserRole,
        full_name: &str,
        journalist_surname: Option<&str>,
    ) -> Result<i64> {
        let conn = self.pool.get()?;
        let password_hash = hash_password(password)?;
        let mut stmt = conn.prepare(
            "INSERT INTO users (email, password_hash, role, full_name, journalist_surname, is_active)
             VALUES (?, ?, ?, ?, ?, 1)",
        )?;
        let id = stmt.insert(params![
            email.trim().to_lowercase(),
            password_hash,
            role.as_str(),
            full_name,
            journalist_surname
        ])?;
        self.log_audit("INFO", "AUTH", &format!("Created User #{}: {} ({})", id, email, role.as_str()))?;
        Ok(id)
    }

    pub fn get_user_by_email(&self, email: &str) -> Result<Option<User>> {
        let conn = self.pool.get()?;
        let mut stmt = conn.prepare("SELECT * FROM users WHERE email = ? AND is_active = 1")?;
        let mut rows = stmt.query(params![email.trim().to_lowercase()])?;
        if let Some(row) = rows.next()? {
            let role_str: String = row.get("role")?;
            Ok(Some(User {
                id: row.get("id")?,
                email: row.get("email")?,
                password_hash: row.get("password_hash")?,
                role: UserRole::from_str_lossy(&role_str),
                full_name: row.get("full_name")?,
                journalist_surname: row.get("journalist_surname")?,
                is_active: row.get::<_, i32>("is_active")? == 1,
                created_at: timestamps::parse_opt(row.get("created_at").ok()),
            }))
        } else {
            Ok(None)
        }
    }

    pub fn get_user_by_id(&self, id: i64) -> Result<Option<User>> {
        let conn = self.pool.get()?;
        let mut stmt = conn.prepare("SELECT * FROM users WHERE id = ?")?;
        let mut rows = stmt.query(params![id])?;
        if let Some(row) = rows.next()? {
            let role_str: String = row.get("role")?;
            Ok(Some(User {
                id: row.get("id")?,
                email: row.get("email")?,
                password_hash: row.get("password_hash")?,
                role: UserRole::from_str_lossy(&role_str),
                full_name: row.get("full_name")?,
                journalist_surname: row.get("journalist_surname")?,
                is_active: row.get::<_, i32>("is_active")? == 1,
                created_at: timestamps::parse_opt(row.get("created_at").ok()),
            }))
        } else {
            Ok(None)
        }
    }

    /// Create the first-run administrator, `Admin` / `Admin` (owner's
    /// decision, 2026-10-08: a fresh installation holds nothing yet, and the
    /// person installing it replaces the account from the panel).
    ///
    /// Only on a database that has never had a user *or* an audit entry: a
    /// brand-new installation, once. An installation whose users were all
    /// removed has an audit trail of it, so the account never comes back on
    /// its own. Returns whether it was created.
    pub fn ensure_default_admin(&self) -> Result<bool> {
        let (users, audit): (i64, i64) = {
            let conn = self.pool.get()?;
            let users = conn.query_row("SELECT COUNT(*) FROM users", [], |r| r.get(0))?;
            let audit = conn.query_row("SELECT COUNT(*) FROM audit_logs", [], |r| r.get(0))?;
            (users, audit)
        };
        if users > 0 || audit > 0 {
            return Ok(false);
        }
        self.create_user(DEFAULT_ADMIN_LOGIN, DEFAULT_ADMIN_PASSWORD, UserRole::Admin, "First-run administrator", None)?;
        self.log_audit(
            "WARN",
            "AUTH",
            "First-run administrator Admin / Admin created for a new installation: create your own administrator and deactivate it",
        )?;
        Ok(true)
    }

    /// Whether the first-run `Admin` / `Admin` account still logs in.
    pub fn default_admin_still_works(&self) -> bool {
        matches!(
            self.get_user_by_email(DEFAULT_ADMIN_LOGIN),
            Ok(Some(u)) if u.is_active && verify_password(DEFAULT_ADMIN_PASSWORD, &u.password_hash)
        )
    }

    /// Whether any active administrator exists.
    ///
    /// Asked, not cached: an account reactivated from the command line while the
    /// daemon runs counts at once.
    pub fn has_active_admin(&self) -> Result<bool> {
        let conn = self.pool.get()?;
        let count: i64 = conn.query_row(
            "SELECT COUNT(*) FROM users WHERE role = 'admin' AND is_active = 1",
            [],
            |r| r.get(0),
        )?;
        Ok(count > 0)
    }

    pub fn list_users(&self) -> Result<Vec<User>> {
        let conn = self.pool.get()?;
        let mut stmt = conn.prepare("SELECT * FROM users ORDER BY id ASC")?;
        let rows = stmt.query_map([], |row| {
            let role_str: String = row.get("role")?;
            Ok(User {
                id: row.get("id")?,
                email: row.get("email")?,
                password_hash: row.get("password_hash")?,
                role: UserRole::from_str_lossy(&role_str),
                full_name: row.get("full_name")?,
                journalist_surname: row.get("journalist_surname")?,
                is_active: row.get::<_, i32>("is_active")? == 1,
                created_at: timestamps::parse_opt(row.get("created_at").ok()),
            })
        })?;
        let mut list = Vec::new();
        for u in rows {
            list.push(u?);
        }
        Ok(list)
    }

    pub fn update_user_password(&self, user_id: i64, new_pass: &str) -> Result<()> {
        let conn = self.pool.get()?;
        let hash = hash_password(new_pass)?;
        conn.execute(
            "UPDATE users SET password_hash = ?, updated_at = strftime('%Y-%m-%dT%H:%M:%fZ','now') WHERE id = ?",
            params![hash, user_id],
        )?;
        // A password change that leaves the old sessions alive has revoked
        // nothing: whoever the change was meant to lock out is still logged in.
        let ended = self.delete_sessions_for_user(user_id)?;
        self.log_audit(
            "INFO",
            "AUTH",
            &format!(
                "Password updated for User #{} ({} session(s) ended)",
                user_id, ended
            ),
        )?;
        Ok(())
    }

    /// Replace a stored hash with a stronger one for the same password (P2.18).
    /// Only if the row still holds `old_hash`, so a password change that raced the
    /// login is never overwritten. Ends no sessions: the password did not change.
    pub fn upgrade_password_hash(&self, user_id: i64, old_hash: &str, new_hash: &str) -> Result<bool> {
        let conn = self.pool.get()?;
        let n = conn.execute(
            "UPDATE users SET password_hash = ? WHERE id = ? AND password_hash = ?",
            params![new_hash, user_id, old_hash],
        )?;
        Ok(n == 1)
    }

    pub fn set_user_active_status(&self, user_id: i64, active: bool) -> Result<()> {
        let conn = self.pool.get()?;
        let val = if active { 1 } else { 0 };
        conn.execute("UPDATE users SET is_active = ? WHERE id = ?", params![val, user_id])?;
        Ok(())
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn create_session(&self, user_id: i64, token: &str, expires_in_days: i64) -> Result<()> {
        self.create_session_for(user_id, token, Duration::days(expires_in_days))
    }

    /// Create a session recording where it came from (plan P2.2).
    ///
    /// The IP and user agent exist so that "end other sessions" and the audit
    /// trail can answer *which* session, from *where* — not for access control.
    /// Nothing authenticates on them.
    pub fn create_session_with_meta(
        &self,
        user_id: i64,
        token: &str,
        lifetime: Duration,
        ip: Option<&str>,
        user_agent: Option<&str>,
    ) -> Result<()> {
        let conn = self.pool.get()?;
        let now = Utc::now();
        conn.execute(
            "INSERT INTO sessions (token, user_id, expires_at, created_at, last_seen_at, ip, user_agent)
             VALUES (?, ?, ?, ?, ?, ?, ?)",
            params![
                session_key(token),
                user_id,
                timestamps::format(now + lifetime),
                timestamps::format(now),
                timestamps::format(now),
                ip,
                user_agent.map(|ua| ua.chars().take(256).collect::<String>()),
            ],
        )?;
        Ok(())
    }

    /// Refresh `last_seen_at` and report whether the session is idle-expired.
    ///
    /// Returns `false` when the session has not been used within `idle`, in
    /// which case it is deleted. The absolute expiry is still enforced by
    /// [`Self::get_user_by_session_token`]; this is the second, shorter clock.
    pub fn touch_session(&self, token: &str, idle: Duration) -> Result<bool> {
        self.touch_session_at(token, idle, Utc::now())
    }

    /// [`Self::touch_session`] with the clock passed in, so tests need no sleeping.
    pub fn touch_session_at(&self, token: &str, idle: Duration, now: DateTime<Utc>) -> Result<bool> {
        let key = session_key(token);
        let conn = self.pool.get()?;
        let last_seen: Option<String> = conn
            .query_row(
                "SELECT last_seen_at FROM sessions WHERE token = ?",
                params![key],
                |r| r.get(0),
            )
            .optional()?;

        let Some(last_seen) = last_seen else {
            return Ok(false);
        };

        // A row backfilled by migration 3 (or written before it) has an empty
        // string here. Treat that as "seen now" rather than as expired: the
        // upgrade must not log the newsroom out.
        let seen = if last_seen.is_empty() { None } else { timestamps::parse_opt(Some(last_seen)) };
        if let Some(seen) = seen {
            if now - seen > idle {
                conn.execute("DELETE FROM sessions WHERE token = ?", params![key])?;
                return Ok(false);
            }
            // Every request lands here; one write a minute is enough for an
            // idle clock measured in minutes. A `seen` in the future (the
            // wall clock stepped back) is rewritten, or the idle limit would
            // stretch by the size of the step.
            if now >= seen && now - seen < Duration::seconds(SESSION_TOUCH_INTERVAL_SECS) {
                return Ok(true);
            }
        }

        conn.execute(
            "UPDATE sessions SET last_seen_at = ? WHERE token = ?",
            params![timestamps::format(now), key],
        )?;
        Ok(true)
    }

    /// End every session for a user. Used by "sign out everywhere" and after a
    /// password change — a changed password that leaves old sessions alive has
    /// not actually revoked anything.
    pub fn delete_sessions_for_user(&self, user_id: i64) -> Result<usize> {
        let conn = self.pool.get()?;
        let n = conn.execute("DELETE FROM sessions WHERE user_id = ?", params![user_id])?;
        Ok(n)
    }

    /// Drop sessions that are past their absolute expiry. Called at start-up
    /// and by the nightly maintenance tick.
    pub fn purge_expired_sessions(&self) -> Result<usize> {
        let conn = self.pool.get()?;
        let n = conn.execute(
            "DELETE FROM sessions WHERE expires_at <= strftime('%Y-%m-%dT%H:%M:%fZ','now')",
            [],
        )?;
        Ok(n)
    }

    /// Record a login attempt, successful or not (plan P2.2).
    pub fn record_login_attempt(
        &self,
        email: Option<&str>,
        ip: Option<&str>,
        successful: bool,
        reason: Option<&str>,
    ) -> Result<()> {
        let conn = self.pool.get()?;
        conn.execute(
            "INSERT INTO login_attempts (at, email, ip, successful, reason) VALUES (?, ?, ?, ?, ?)",
            params![
                timestamps::format(Utc::now()),
                // The e-mail is attacker-supplied: cap what a single row can hold.
                email.map(|e| truncate_chars(&e.to_lowercase(), LOGIN_EMAIL_MAX_CHARS)),
                ip,
                if successful { 1 } else { 0 },
                reason
            ],
        )?;
        Ok(())
    }

    /// Most recent login attempts, newest first — the data behind the admin
    /// panel's "recent sign-ins" list.
    pub fn recent_login_attempts(&self, limit: i64) -> Result<Vec<LoginAttempt>> {
        let conn = self.pool.get()?;
        let mut stmt = conn.prepare(
            "SELECT id, at, email, ip, successful, reason FROM login_attempts
             ORDER BY id DESC LIMIT ?",
        )?;
        let rows = stmt.query_map(params![limit], |row| {
            Ok(LoginAttempt {
                id: row.get("id")?,
                at: timestamps::parse_opt(row.get("at").ok()),
                email: row.get("email")?,
                ip: row.get("ip")?,
                successful: row.get::<_, i64>("successful")? == 1,
                reason: row.get("reason")?,
            })
        })?;
        let mut list = Vec::new();
        for a in rows {
            list.push(a?);
        }
        Ok(list)
    }

    /// Move a session's `last_seen_at` back in time.
    ///
    /// Test-only, but it lives here because it is the only honest way to
    /// exercise the idle timeout: the alternative is a test that sleeps for
    /// hours or one that asserts against the clock arithmetic rather than
    /// against the query.
    #[doc(hidden)]
    pub fn backdate_session_last_seen(&self, token: &str, by: Duration) -> Result<()> {
        let conn = self.pool.get()?;
        conn.execute(
            "UPDATE sessions SET last_seen_at = ? WHERE token = ?",
            params![timestamps::format(Utc::now() - by), session_key(token)],
        )?;
        Ok(())
    }

    // ==========================================
    // Scheduled maintenance (plan P6.6)
    // ==========================================

    /// Make sure every task this build knows about has a row.
    ///
    /// A task added in a later version gets its first `next_run` here. It is
    /// scheduled *forward*, not immediately: an upgrade that ran every
    /// maintenance task at once — including a VACUUM — the moment the daemon
    /// came back would be a surprising thing for an upgrade to do.
    pub fn ensure_scheduled_tasks(&self, tasks: &[crate::scheduler::TaskSpec]) -> Result<()> {
        let conn = self.pool.get()?;
        let now = Utc::now();
        for task in tasks {
            conn.execute(
                "INSERT OR IGNORE INTO scheduled_tasks (name, enabled, next_run)
                 VALUES (?, 1, ?)",
                params![task.name, timestamps::format(task.cadence.next_after(now))],
            )?;
        }
        Ok(())
    }

    /// Tasks whose time has come.
    ///
    /// A task whose `next_run` passed while the machine was off is returned at
    /// the next tick rather than waiting for tomorrow — the old hourly
    /// `hour == "03"` check simply lost that day's run.
    pub fn due_tasks(&self) -> Result<Vec<String>> {
        let conn = self.pool.get()?;
        let mut stmt = conn.prepare(
            "SELECT name FROM scheduled_tasks
             WHERE enabled = 1 AND next_run IS NOT NULL AND next_run <= ?
             ORDER BY next_run ASC",
        )?;
        let rows = stmt.query_map(params![timestamps::format(Utc::now())], |r| r.get(0))?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    /// Make a run that a stop cut short due again, when that is still useful
    /// ([`crate::scheduler::lost_run`], P17.21): its claim moved `next_run`
    /// forward but no run was recorded. Returns the names re-armed.
    pub fn rearm_lost_runs(
        &self,
        specs: &[crate::scheduler::TaskSpec],
        now: chrono::DateTime<Utc>,
    ) -> Result<Vec<String>> {
        let mut rearmed = Vec::new();
        for task in self.list_scheduled_tasks(specs)? {
            let Some(spec) = specs.iter().find(|s| s.name == task.name) else {
                continue;
            };
            if !crate::scheduler::lost_run(spec.cadence, task.enabled, task.next_run, task.last_run, now) {
                continue;
            }
            let conn = self.pool.get()?;
            let changed = conn.execute(
                "UPDATE scheduled_tasks SET next_run = ? WHERE name = ? AND enabled = 1",
                params![timestamps::format(now - Duration::seconds(1)), task.name],
            )?;
            if changed == 1 {
                rearmed.push(task.name);
            }
        }
        Ok(rearmed)
    }

    /// Claim a task for this process.
    ///
    /// Pushes `next_run` forward *before* the work starts, so a task that
    /// takes longer than the tick interval is not started again on the next
    /// tick — and so a task that panics does not spin. `false` means someone
    /// else got there first.
    pub fn claim_task(
        &self,
        name: &str,
        next_run: chrono::DateTime<Utc>,
    ) -> Result<bool> {
        let conn = self.pool.get()?;
        let changed = conn.execute(
            "UPDATE scheduled_tasks SET next_run = ?
             WHERE name = ? AND enabled = 1 AND next_run IS NOT NULL AND next_run <= ?",
            params![
                timestamps::format(next_run),
                name,
                timestamps::format(Utc::now())
            ],
        )?;
        Ok(changed == 1)
    }

    /// Record how a run went.
    pub fn record_task_run(
        &self,
        name: &str,
        outcome: crate::scheduler::TaskOutcome,
        error: Option<&str>,
        elapsed_ms: i64,
    ) -> Result<()> {
        let conn = self.pool.get()?;
        conn.execute(
            "UPDATE scheduled_tasks
                SET last_run = ?, last_outcome = ?, last_error = ?, last_ms = ?
              WHERE name = ?",
            params![
                timestamps::format(Utc::now()),
                outcome.as_str(),
                error.map(|e| e.chars().take(500).collect::<String>()),
                elapsed_ms,
                name
            ],
        )?;
        Ok(())
    }

    /// Schedule a task to run at the next tick — the admin panel's "Run now".
    pub fn run_task_now(&self, name: &str) -> Result<bool> {
        let conn = self.pool.get()?;
        let changed = conn.execute(
            "UPDATE scheduled_tasks SET next_run = ?, enabled = 1 WHERE name = ?",
            params![timestamps::format(Utc::now() - Duration::seconds(1)), name],
        )?;
        Ok(changed == 1)
    }

    /// Move a task's next run to `at` (P17.21: a VACUUM skipped for running
    /// jobs is tried again the next night, not a cadence later).
    pub fn set_task_next_run(&self, name: &str, at: DateTime<Utc>) -> Result<bool> {
        let conn = self.pool.get()?;
        let changed = conn.execute(
            "UPDATE scheduled_tasks SET next_run = ? WHERE name = ?",
            params![timestamps::format(at), name],
        )?;
        Ok(changed == 1)
    }

    /// Every task, for the maintenance panel.
    pub fn list_scheduled_tasks(
        &self,
        specs: &[crate::scheduler::TaskSpec],
    ) -> Result<Vec<crate::scheduler::TaskStatus>> {
        let conn = self.pool.get()?;
        let mut stmt = conn.prepare(
            "SELECT name, enabled, next_run, last_run, last_outcome, last_error, last_ms
               FROM scheduled_tasks",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok(crate::scheduler::TaskStatus {
                name: row.get(0)?,
                description: String::new(),
                enabled: row.get::<_, i64>(1)? == 1,
                next_run: timestamps::parse_opt(row.get(2).ok()),
                last_run: timestamps::parse_opt(row.get(3).ok()),
                last_outcome: row.get(4)?,
                last_error: row.get(5)?,
                last_ms: row.get(6)?,
            })
        })?;

        let mut out = Vec::new();
        for r in rows {
            let mut status = r?;
            // The description lives in code, not in the database, so editing
            // the wording does not need a migration.
            if let Some(spec) = specs.iter().find(|s| s.name == status.name) {
                status.description = spec.description.to_string();
            }
            out.push(status);
        }
        // Stable order for the panel.
        out.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(out)
    }

    /// Delete login attempts older than `days`.
    pub fn purge_login_attempts(&self, days: i64) -> Result<usize> {
        let conn = self.pool.get()?;
        let cutoff = timestamps::format(Utc::now() - Duration::days(days));
        let n = conn.execute("DELETE FROM login_attempts WHERE at < ?", params![cutoff])?;
        Ok(n)
    }

    /// Fold one outcome into a site's row (plan P10.3). Read-modify-write in
    /// one immediate transaction so two workers finishing at once both count.
    /// Returns the state before and after.
    pub fn record_site_outcome(
        &self,
        domain: &str,
        outcome: SiteOutcome,
    ) -> Result<(SiteState, SiteState)> {
        let domain = domain.trim().to_lowercase();
        let mut conn = self.pool.get()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let row = read_site(&tx, &domain)?.unwrap_or_else(|| SiteRow::new(&domain));
        let before = row.state;
        let now = Utc::now();
        let row = site_health::apply(row, outcome, now);
        let after = row.state;
        tx.execute(
            r#"
            INSERT INTO site_stats (domain, recent, consecutive_fail, last_ok_at, last_fail_at,
                                    last_code, state, state_since, llm_breaker_until, updated_at)
            VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
            ON CONFLICT(domain) DO UPDATE SET
                recent = excluded.recent,
                consecutive_fail = excluded.consecutive_fail,
                last_ok_at = excluded.last_ok_at,
                last_fail_at = excluded.last_fail_at,
                last_code = excluded.last_code,
                state = excluded.state,
                state_since = excluded.state_since,
                llm_breaker_until = excluded.llm_breaker_until,
                updated_at = excluded.updated_at
            "#,
            params![
                row.domain,
                row.recent,
                row.consecutive_fail,
                row.last_ok_at.map(timestamps::format),
                row.last_fail_at.map(timestamps::format),
                row.last_code,
                row.state.as_str(),
                row.state_since.map(timestamps::format),
                row.llm_breaker_until.map(timestamps::format),
                timestamps::format(now),
            ],
        )?;
        tx.commit()?;
        if before != SiteState::Healthy && after == SiteState::Healthy {
            crate::second_chance::after_site_healthy(self, &domain, now);
        }
        Ok((before, after))
    }

    pub fn get_site(&self, domain: &str) -> Result<Option<SiteRow>> {
        let conn = self.pool.get()?;
        read_site(&conn, &domain.trim().to_lowercase())
    }

    /// Sites that are degraded or broken, oldest trouble first.
    pub fn list_sites_not_healthy(&self) -> Result<Vec<SiteRow>> {
        let conn = self.pool.get()?;
        let mut stmt = conn.prepare(
            "SELECT domain, recent, consecutive_fail, last_ok_at, last_fail_at, last_code,
                    state, state_since, llm_breaker_until
             FROM site_stats WHERE state <> 'healthy' ORDER BY state_since ASC, domain ASC",
        )?;
        let rows = stmt
            .query_map([], site_from_row)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    /// Set a site's state from outside the outcome stream (canaries).
    /// Returns false when the site has no row. A degraded or broken site set
    /// healthy gives its jobs in review a second chance (P11.5).
    pub fn set_site_state(&self, domain: &str, state: SiteState) -> Result<bool> {
        let domain = domain.trim().to_lowercase();
        let mut conn = self.pool.get()?;
        let at = Utc::now();
        let now = timestamps::format(at);
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let before: Option<String> = tx
            .query_row("SELECT state FROM site_stats WHERE domain = ?", params![domain], |r| r.get(0))
            .optional()?;
        let n = tx.execute(
            "UPDATE site_stats
             SET state = ?, state_since = CASE WHEN state <> ? THEN ? ELSE state_since END, updated_at = ?
             WHERE domain = ?",
            params![state.as_str(), state.as_str(), now, now, domain],
        )?;
        tx.commit()?;
        let before = before.map(|s| SiteState::parse(&s));
        if n == 1 && state == SiteState::Healthy && before.is_some_and(|b| b != SiteState::Healthy) {
            crate::second_chance::after_site_healthy(self, &domain, at);
        }
        Ok(n == 1)
    }

    /// Delete rows whose last success and last failure are both older than
    /// `days` (or never happened). Retention.
    pub fn purge_idle_sites(&self, days: i64) -> Result<usize> {
        let conn = self.pool.get()?;
        let cutoff = timestamps::format(Utc::now() - Duration::days(days));
        let n = conn.execute(
            "DELETE FROM site_stats
             WHERE (last_ok_at IS NULL OR last_ok_at < ?) AND (last_fail_at IS NULL OR last_fail_at < ?)
               AND (llm_breaker_until IS NULL OR llm_breaker_until < ?)",
            params![cutoff, cutoff, timestamps::now_string()],
        )?;
        Ok(n)
    }

    /// Note that an article of `domain` showed these videos (P3.16). `identities` are the hashes of
    /// every address the article is known by, the address asked for first. They are aliases of one
    /// article: the one an alias already belongs to (a short link first, the direct link later, or the
    /// other way round), else a new one named after the first. When the aliases belong to two
    /// articles stored so far, these are one article and are merged. Hashes only. Seeing the same
    /// video on the same article again moves its `seen_at`, so it is one sighting.
    pub fn record_site_videos(
        &self,
        domain: &str,
        identities: &[String],
        video_hashes: &[String],
        at: chrono::DateTime<Utc>,
    ) -> Result<()> {
        let Some(first) = identities.first() else { return Ok(()) };
        if video_hashes.is_empty() {
            return Ok(());
        }
        let domain = domain.trim().to_lowercase();
        let seen = timestamps::format(at);
        let mut conn = self.pool.get()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let mut known: Vec<String> = Vec::new();
        {
            let mut stmt = tx.prepare("SELECT article_id FROM site_video_pages WHERE page_hash = ?")?;
            for id in identities {
                if let Some(a) = stmt.query_row(params![id], |r| r.get::<_, String>(0)).optional()? {
                    if !known.contains(&a) {
                        known.push(a);
                    }
                }
            }
        }
        let article = known.first().cloned().unwrap_or_else(|| first.clone());
        for other in known.iter().skip(1) {
            // The other article's sightings move to the survivor; where both saw a video the newer sighting stays.
            tx.execute(
                "INSERT INTO site_videos (domain, video_hash, article_id, seen_at)
                 SELECT domain, video_hash, ?, seen_at FROM site_videos WHERE article_id = ? 
                 ON CONFLICT(domain, video_hash, article_id) DO UPDATE SET seen_at = MAX(seen_at, excluded.seen_at)",
                params![article, other],
            )?;
            tx.execute("DELETE FROM site_videos WHERE article_id = ?", params![other])?;
            tx.execute("UPDATE site_video_pages SET article_id = ? WHERE article_id = ?", params![article, other])?;
        }
        {
            let mut alias = tx.prepare(
                "INSERT INTO site_video_pages (domain, page_hash, article_id, seen_at) VALUES (?, ?, ?, ?)
                 ON CONFLICT(page_hash) DO UPDATE SET seen_at = excluded.seen_at",
            )?;
            for id in identities {
                alias.execute(params![domain, id, article, seen])?;
            }
            let mut sight = tx.prepare(
                "INSERT INTO site_videos (domain, video_hash, article_id, seen_at) VALUES (?, ?, ?, ?)
                 ON CONFLICT(domain, video_hash, article_id) DO UPDATE SET seen_at = excluded.seen_at",
            )?;
            for v in video_hashes {
                sight.execute(params![domain, v, article, seen])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    /// Of `video_hashes`, those seen on at least `SITE_WIDE_MIN_ARTICLES`
    /// different articles of `domain` since `since`, with that number of
    /// articles. `this_article` is every identity of the article being asked about
    /// (see `PageKey::identities`): the articles those addresses belong to are not
    /// other articles, and the article itself counts as one, stored or not. Empty:
    /// only the stored articles count.
    pub fn site_wide(
        &self,
        domain: &str,
        video_hashes: &[String],
        since: chrono::DateTime<Utc>,
        this_article: &[String],
    ) -> Result<std::collections::HashMap<String, usize>> {
        let mut out = std::collections::HashMap::new();
        if video_hashes.is_empty() {
            return Ok(out);
        }
        let domain = domain.trim().to_lowercase();
        let since = timestamps::format(since);
        let conn = self.pool.get()?;
        let mut mine: std::collections::HashSet<String> = std::collections::HashSet::new();
        {
            let mut stmt = conn.prepare("SELECT article_id FROM site_video_pages WHERE page_hash = ?")?;
            for id in this_article {
                if let Some(a) = stmt.query_row(params![id], |r| r.get::<_, String>(0)).optional()? {
                    mine.insert(a);
                }
            }
        }
        let mut stmt = conn
            .prepare("SELECT article_id FROM site_videos WHERE domain = ? AND video_hash = ? AND seen_at >= ?")?;
        for v in video_hashes {
            let mut pages: std::collections::HashSet<String> = stmt
                .query_map(params![domain, v, since], |r| r.get::<_, String>(0))?
                .collect::<rusqlite::Result<_>>()?;
            let mut n = {
                pages.retain(|a| !mine.contains(a));
                pages.len()
            };
            if !this_article.is_empty() {
                n += 1;
            }
            if n >= crate::site_videos::SITE_WIDE_MIN_ARTICLES {
                out.insert(v.clone(), n);
            }
        }
        Ok(out)
    }

    /// Delete sightings last seen before `before`, and the aliases of articles with no sighting
    /// left. Returns the sightings removed. Retention.
    pub fn purge_site_videos(&self, before: chrono::DateTime<Utc>) -> Result<usize> {
        let conn = self.pool.get()?;
        let n = conn.execute("DELETE FROM site_videos WHERE seen_at < ?", params![timestamps::format(before)])?;
        conn.execute(
            "DELETE FROM site_video_pages WHERE article_id NOT IN (SELECT DISTINCT article_id FROM site_videos)",
            [],
        )?;
        Ok(n)
    }

    /// Clear a site's run of failures after a canary passed (plan P10.4).
    pub fn reset_site_failures(&self, domain: &str) -> Result<()> {
        let conn = self.pool.get()?;
        conn.execute(
            "UPDATE site_stats SET consecutive_fail = 0, llm_breaker_until = NULL, updated_at = ? WHERE domain = ?",
            params![timestamps::now_string(), domain.trim().to_lowercase()],
        )?;
        Ok(())
    }

    /// Page links of jobs that completed on their own in the last `days`:
    /// the pool the canaries are drawn from (plan P10.4). Not hand-finished
    /// jobs, not an article's sibling videos, not attachments.
    pub fn completed_pages_since(&self, days: i64) -> Result<Vec<crate::models::CompletedPage>> {
        let conn = self.pool.get()?;
        let cutoff = timestamps::format(Utc::now() - Duration::days(days));
        let mut stmt = conn.prepare(
            "SELECT id, url, COALESCE(completed_at, updated_at) FROM queue
             WHERE status = 'COMPLETED' AND parent_job_id IS NULL
               AND (url LIKE 'http://%' OR url LIKE 'https://%')
               AND COALESCE(completed_at, updated_at) >= ?
             ORDER BY COALESCE(completed_at, updated_at) DESC, id DESC",
        )?;
        let rows = stmt.query_map(params![cutoff], |r| {
            Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?))
        })?;
        let mut out = Vec::new();
        for r in rows {
            let (job_id, url, at) = r?;
            if let Some(finished_at) = timestamps::parse(&at) {
                out.push(crate::models::CompletedPage { job_id, url, finished_at });
            }
        }
        Ok(out)
    }

    /// Every canary, newest first.
    pub fn list_canaries(&self) -> Result<Vec<crate::models::SiteCanary>> {
        let conn = self.pool.get()?;
        read_canaries(&conn, None)
    }

    /// The canaries of one site, newest first.
    pub fn list_canaries_for(&self, domain: &str) -> Result<Vec<crate::models::SiteCanary>> {
        let conn = self.pool.get()?;
        read_canaries(&conn, Some(&domain.trim().to_lowercase()))
    }

    /// Domains that have at least one canary.
    pub fn canary_domains(&self) -> Result<Vec<String>> {
        let conn = self.pool.get()?;
        let mut stmt = conn.prepare("SELECT DISTINCT domain FROM site_canaries ORDER BY domain")?;
        let rows = stmt.query_map([], |r| r.get::<_, String>(0))?.collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    /// Add a canary; a link already in the pool is left as it is.
    pub fn add_canary(
        &self,
        domain: &str,
        url: &str,
        job_id: Option<i64>,
        added_at: chrono::DateTime<Utc>,
    ) -> Result<bool> {
        let conn = self.pool.get()?;
        let n = conn.execute(
            "INSERT OR IGNORE INTO site_canaries (domain, url, job_id, added_at) VALUES (?, ?, ?, ?)",
            params![domain.trim().to_lowercase(), url, job_id, timestamps::format(added_at)],
        )?;
        Ok(n == 1)
    }

    pub fn delete_canary(&self, id: i64) -> Result<()> {
        let conn = self.pool.get()?;
        conn.execute("DELETE FROM site_canaries WHERE id = ?", params![id])?;
        Ok(())
    }

    /// The canary's page answered 404/410: the article was taken down. The
    /// row stays, marked, so the link is not added again.
    pub fn mark_canary_gone(&self, id: i64) -> Result<()> {
        let conn = self.pool.get()?;
        conn.execute(
            "UPDATE site_canaries SET last_checked_at = ?, last_ok = 0, last_detail = ? WHERE id = ?",
            params![timestamps::now_string(), crate::models::CANARY_GONE, id],
        )?;
        Ok(())
    }

    /// Store a canary check. A pass clears the failure count; a failure adds one.
    pub fn record_canary_result(&self, id: i64, ok: bool, detail: &str) -> Result<()> {
        let conn = self.pool.get()?;
        conn.execute(
            "UPDATE site_canaries
             SET last_checked_at = ?, last_ok = ?, last_detail = ?,
                 fail_count = CASE WHEN ? THEN 0 ELSE fail_count + 1 END
             WHERE id = ?",
            params![timestamps::now_string(), ok as i64, detail, ok, id],
        )?;
        Ok(())
    }

    /// Create a session with an arbitrary lifetime.
    ///
    /// `expires_at` is stored in the same RFC3339 format the expiry query
    /// compares against. The previous code wrote `to_rfc3339()`
    /// (`2026-09-19T16:00:00+00:00`) and compared it with `CURRENT_TIMESTAMP`
    /// (`2026-09-19 17:00:00`); SQLite compares those as text and `'T'` (0x54)
    /// sorts above `' '` (0x20), so any session expiring *earlier the same day*
    /// still authenticated.
    #[cfg(any(test, feature = "test-support"))]
    pub fn create_session_for(&self, user_id: i64, token: &str, lifetime: Duration) -> Result<()> {
        self.create_session_with_meta(user_id, token, lifetime, None, None)
    }

    pub fn get_user_by_session_token(&self, token: &str) -> Result<Option<User>> {
        let conn = self.pool.get()?;
        let mut stmt = conn.prepare(
            r#"
            SELECT u.*
            FROM users u
            JOIN sessions s ON u.id = s.user_id
            WHERE s.token = ? AND s.expires_at > strftime('%Y-%m-%dT%H:%M:%fZ','now') AND u.is_active = 1
            "#,
        )?;
        let mut rows = stmt.query(params![session_key(token)])?;
        if let Some(row) = rows.next()? {
            let role_str: String = row.get("role")?;
            Ok(Some(User {
                id: row.get("id")?,
                email: row.get("email")?,
                password_hash: row.get("password_hash")?,
                role: UserRole::from_str_lossy(&role_str),
                full_name: row.get("full_name")?,
                journalist_surname: row.get("journalist_surname")?,
                is_active: row.get::<_, i32>("is_active")? == 1,
                created_at: timestamps::parse_opt(row.get("created_at").ok()),
            }))
        } else {
            Ok(None)
        }
    }

    pub fn delete_session(&self, token: &str) -> Result<()> {
        let conn = self.pool.get()?;
        conn.execute("DELETE FROM sessions WHERE token = ?", params![session_key(token)])?;
        Ok(())
    }

    // ==========================================
    // Journalist Mapping Operations
    // ==========================================

    pub fn list_journalists(&self) -> Result<Vec<Journalist>> {
        let conn = self.pool.get()?;
        let mut memberships: std::collections::HashMap<i64, Vec<String>> = std::collections::HashMap::new();
        {
            let mut stmt = conn.prepare(
                "SELECT jg.journalist_id, g.code FROM journalist_groups jg JOIN groups g ON g.id = jg.group_id
                 ORDER BY jg.journalist_id, jg.position, g.code",
            )?;
            let rows = stmt.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)))?;
            for row in rows {
                let (id, code) = row?;
                memberships.entry(id).or_default().push(code);
            }
        }
        let mut stmt = conn.prepare("SELECT * FROM journalists ORDER BY surname ASC")?;
        let rows = stmt.query_map([], |row| {
            let emails_raw: String = row.get("emails")?;
            let emails: Vec<String> = serde_json::from_str(&emails_raw).unwrap_or_default();
            let aliases_raw: String = row.get("aliases")?;
            let aliases: Vec<String> = serde_json::from_str(&aliases_raw).unwrap_or_default();
            let id: i64 = row.get("id")?;
            Ok(Journalist {
                id,
                surname: row.get("surname")?,
                full_name: row.get("full_name")?,
                emails,
                default_priority: row.get("default_priority")?,
                aliases,
                groups: memberships.get(&id).cloned().unwrap_or_default(),
                created_at: timestamps::parse_opt(row.get("created_at").ok()),
            })
        })?;
        let mut list = Vec::new();
        for j in rows {
            list.push(j?);
        }
        Ok(list)
    }

    pub fn save_journalist(&self, surname: &str, full_name: &str, emails: &[String], priority: i32) -> Result<()> {
        let conn = self.pool.get()?;
        let emails_json = serde_json::to_string(emails)?;
        conn.execute(
            r#"
            INSERT INTO journalists (surname, full_name, emails, default_priority)
            VALUES (?, ?, ?, ?)
            ON CONFLICT(surname) DO UPDATE SET
                full_name = excluded.full_name,
                emails = excluded.emails,
                default_priority = excluded.default_priority
            "#,
            params![surname.to_uppercase(), full_name, emails_json, priority],
        )?;
        Ok(())
    }

    /// Replace a journalist's parser aliases (plan P4.3). Blank entries are
    /// dropped; a missing journalist is an error, not a silent no-op.
    pub fn set_journalist_aliases(&self, surname: &str, aliases: &[String]) -> Result<()> {
        let clean = clean_aliases(aliases);
        let conn = self.pool.get()?;
        let n = conn.execute(
            "UPDATE journalists SET aliases = ? WHERE surname = ?",
            params![serde_json::to_string(&clean)?, surname.to_uppercase()],
        )?;
        if n == 0 {
            anyhow::bail!("no journalist named {surname}");
        }
        Ok(())
    }

    /// Add `address` to the addresses of the journalist `surname` (P11.11a: MCR's «Να το
    /// θυμάμαι για αυτή τη διεύθυνση»), so the next mail from it is filed under them. An
    /// address already on someone else is never moved: the parser takes the first journalist
    /// an address is on, and a silent move would refile their mail. Checked and written in
    /// one transaction, so two desks cannot give one address to two people.
    pub fn add_journalist_email(&self, surname: &str, address: &str) -> Result<AddressAdded> {
        let address = address.trim().to_lowercase();
        let surname = surname.trim().to_uppercase();
        if address.is_empty() || !address.contains('@') {
            anyhow::bail!("not an email address");
        }
        let mut conn = self.pool.get()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let rows: Vec<(String, String)> = {
            let mut stmt = tx.prepare("SELECT surname, emails FROM journalists ORDER BY surname")?;
            let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?;
            rows.collect::<rusqlite::Result<_>>()?
        };
        let mut target: Option<Vec<String>> = None;
        for (who, raw) in &rows {
            let emails: Vec<String> = serde_json::from_str(raw).unwrap_or_default();
            if emails.iter().any(|e| e.trim().to_lowercase() == address) {
                return Ok(if *who == surname { AddressAdded::AlreadyTheirs } else { AddressAdded::TakenBy(who.clone()) });
            }
            if *who == surname {
                target = Some(emails);
            }
        }
        let Some(mut emails) = target else { return Ok(AddressAdded::NoSuchJournalist) };
        if emails.len() >= MAX_JOURNALIST_EMAILS {
            return Ok(AddressAdded::Full);
        }
        emails.push(address);
        tx.execute(
            "UPDATE journalists SET emails = ? WHERE surname = ?",
            params![serde_json::to_string(&emails)?, surname],
        )?;
        tx.commit()?;
        Ok(AddressAdded::Added)
    }

    /// Add a journalist who is not on the list (P13.4b, the wizard's import):
    /// never changes one who is, and refuses an address that belongs to
    /// someone else. The check and the insert are one transaction, so a save
    /// on the desk between an import's preview and the import is kept.
    pub fn add_new_journalist(&self, surname: &str, full_name: &str, emails: &[String]) -> Result<NewJournalist> {
        self.add_new_journalist_with_aliases(surname, full_name, emails, &[])
    }

    /// [`Self::add_new_journalist`] with parser aliases, stored as
    /// [`Self::set_journalist_aliases`] stores them, in the same transaction
    /// as the insert (P15.17). Someone already listed keeps their aliases.
    pub fn add_new_journalist_with_aliases(&self, surname: &str, full_name: &str, emails: &[String], aliases: &[String]) -> Result<NewJournalist> {
        let surname = surname.trim().to_uppercase();
        let aliases = clean_aliases(aliases);
        let emails: Vec<String> = emails.iter().map(|e| e.trim().to_lowercase()).filter(|e| !e.is_empty()).collect();
        let mut conn = self.pool.get()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let rows: Vec<(String, String)> = {
            let mut stmt = tx.prepare("SELECT surname, emails FROM journalists ORDER BY surname")?;
            let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?;
            rows.collect::<rusqlite::Result<_>>()?
        };
        if rows.iter().any(|(who, _)| *who == surname) {
            return Ok(NewJournalist::AlreadyListed);
        }
        for (who, raw) in &rows {
            let theirs: Vec<String> = serde_json::from_str(raw).unwrap_or_default();
            if let Some(address) = emails.iter().find(|e| theirs.iter().any(|t| t.trim().to_lowercase() == **e)) {
                return Ok(NewJournalist::AddressTaken { address: address.clone(), surname: who.clone() });
            }
        }
        let n = tx.execute(
            "INSERT INTO journalists (surname, full_name, emails, default_priority, aliases) VALUES (?, ?, ?, 0, ?)
             ON CONFLICT(surname) DO NOTHING",
            params![surname, full_name, serde_json::to_string(&emails)?, serde_json::to_string(&aliases)?],
        )?;
        tx.commit()?;
        Ok(if n == 1 { NewJournalist::Added } else { NewJournalist::AlreadyListed })
    }

    pub fn delete_journalist(&self, surname: &str) -> Result<()> {
        let conn = self.pool.get()?;
        conn.execute("DELETE FROM journalists WHERE surname = ?", params![surname.to_uppercase()])?;
        Ok(())
    }

    // ==========================================
    // Taxonomy: groups and membership (plan P4.17)
    // ==========================================

    /// The directory the database lives in (`data/`), for files that belong
    /// with it: taxonomy backups, the seed files.
    pub fn data_dir(&self) -> Option<std::path::PathBuf> {
        self.db_path.as_deref().and_then(|p| p.parent()).map(|p| p.to_path_buf())
    }

    /// Write the current taxonomy to `data/backups/taxonomy/` (plan P4.27)
    /// and keep the newest [`TAXONOMY_BACKUPS_KEPT`]. `reason` is a short
    /// word in the file name: "manual", "before-import", "before-restore",
    /// "before-delete".
    pub fn backup_taxonomy(&self, reason: &str) -> Result<TaxonomyBackup> {
        let dir = self
            .data_dir()
            .ok_or_else(|| anyhow::anyhow!("no data directory for backups"))?
            .join("backups")
            .join("taxonomy");
        std::fs::create_dir_all(&dir)?;
        let reason: String = reason
            .chars()
            .filter(|c| c.is_ascii_lowercase() || *c == '-')
            .take(20)
            .collect();
        // Milliseconds: two backups in one second (an import right after a
        // manual one) must not overwrite each other.
        let stamp = Utc::now().format("%Y%m%dT%H%M%S%3fZ");
        let name = format!("taxonomy-{stamp}-{}.json", if reason.is_empty() { "manual" } else { &reason });
        let t = self.export_taxonomy()?;
        let body = serde_json::to_string_pretty(&t)? + "\n";
        let tmp = dir.join(format!("{name}.tmp"));
        std::fs::write(&tmp, &body)?;
        std::fs::rename(&tmp, dir.join(&name))?;
        let mut all = self.list_taxonomy_backups()?;
        while all.len() > TAXONOMY_BACKUPS_KEPT {
            if let Some(oldest) = all.pop() {
                let _ = std::fs::remove_file(dir.join(&oldest.name));
            }
        }
        Ok(TaxonomyBackup {
            name,
            bytes: body.len() as u64,
            groups: t.groups.len(),
            people: t.people.len(),
        })
    }

    /// Taxonomy backups, newest first.
    pub fn list_taxonomy_backups(&self) -> Result<Vec<TaxonomyBackup>> {
        let Some(dir) = self.data_dir().map(|d| d.join("backups").join("taxonomy")) else {
            return Ok(Vec::new());
        };
        let Ok(rd) = std::fs::read_dir(&dir) else {
            return Ok(Vec::new());
        };
        let mut out = Vec::new();
        for entry in rd.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if !valid_backup_name(&name) {
                continue;
            }
            let raw = std::fs::read_to_string(entry.path()).unwrap_or_default();
            let (groups, people) = serde_json::from_str::<Taxonomy>(&raw)
                .map(|t| (t.groups.len(), t.people.len()))
                .unwrap_or((0, 0));
            out.push(TaxonomyBackup {
                bytes: raw.len() as u64,
                name,
                groups,
                people,
            });
        }
        out.sort_by(|a, b| b.name.cmp(&a.name));
        Ok(out)
    }

    /// One backup's contents. The name is checked, so no other file can be read.
    pub fn read_taxonomy_backup(&self, name: &str) -> Result<Taxonomy> {
        if !valid_backup_name(name) {
            anyhow::bail!("not a taxonomy backup name: {name}");
        }
        let dir = self.data_dir().ok_or_else(|| anyhow::anyhow!("no data directory"))?;
        let raw = std::fs::read_to_string(dir.join("backups").join("taxonomy").join(name))
            .with_context(|| format!("no backup {name}"))?;
        serde_json::from_str(&raw).with_context(|| format!("backup {name} is not a taxonomy file"))
    }

    /// Put a backup back exactly: groups and people it does not list are
    /// removed. The state before is backed up first.
    pub fn restore_taxonomy_backup(&self, name: &str) -> Result<ImportReport> {
        let t = self.read_taxonomy_backup(name)?;
        self.backup_taxonomy("before-restore")?;
        self.import_taxonomy(&t, true)
    }

    pub fn list_groups(&self) -> Result<Vec<Group>> {
        let conn = self.pool.get()?;
        let mut stmt = conn.prepare("SELECT code, name, kind, keywords, description FROM groups ORDER BY code")?;
        let rows = stmt.query_map([], |r| {
            let keywords: String = r.get(3)?;
            Ok(Group {
                code: r.get(0)?,
                name: r.get(1)?,
                kind: r.get(2)?,
                keywords: serde_json::from_str(&keywords).unwrap_or_default(),
                description: r.get(4)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// Insert or update one group by code. The group is normalised and
    /// validated first; an invalid one is an error naming the problem.
    pub fn save_group(&self, group: &Group) -> Result<Group> {
        let g = group.normalized();
        g.validate().map_err(anyhow::Error::msg)?;
        let conn = self.pool.get()?;
        upsert_group(&conn, &g)?;
        Ok(g)
    }

    /// Delete a group; its memberships go with it (foreign-key cascade).
    /// Jobs keep the label they were given.
    pub fn delete_group(&self, code: &str) -> Result<bool> {
        let conn = self.pool.get()?;
        Ok(conn.execute("DELETE FROM groups WHERE code = ?", params![code.trim().to_uppercase()])? == 1)
    }

    /// Replace a journalist's groups; the first becomes the default. Every
    /// code must exist.
    pub fn set_journalist_groups(&self, surname: &str, codes: &[String]) -> Result<()> {
        let mut conn = self.pool.get()?;
        let tx = conn.transaction()?;
        replace_memberships(&tx, &surname.trim().to_uppercase(), codes)?;
        tx.commit()?;
        Ok(())
    }

    /// The whole taxonomy, for taxonomy.json.
    pub fn export_taxonomy(&self) -> Result<Taxonomy> {
        let people = self
            .list_journalists()?
            .into_iter()
            .filter(|j| j.surname != "MCR")
            .map(|j| Person {
                surname: j.surname,
                full_name: j.full_name,
                emails: j.emails,
                aliases: j.aliases,
                default_priority: j.default_priority,
                groups: j.groups,
            })
            .collect();
        Ok(Taxonomy {
            version: crate::taxonomy::TAXONOMY_VERSION,
            groups: self.list_groups()?,
            people,
        })
    }

    /// Import taxonomy.json in one transaction: all of it or none of it.
    ///
    /// Groups and people in the file are inserted or updated. With
    /// `replace`, groups and people *not* in the file are deleted too (MCR
    /// always stays). A person's groups are replaced by the file's list.
    /// Invalid input is refused with every problem listed.
    pub fn import_taxonomy(&self, input: &Taxonomy, replace: bool) -> Result<ImportReport> {
        let known: Vec<String> = if replace {
            Vec::new()
        } else {
            self.list_groups()?.into_iter().map(|g| g.code).collect()
        };
        let t = input.checked(&known).map_err(|errors| anyhow::anyhow!("taxonomy refused:\n- {}", errors.join("\n- ")))?;
        if t.people.iter().any(|p| p.surname == "MCR") {
            anyhow::bail!("taxonomy refused:\n- MCR is built in and cannot be imported");
        }
        if !replace {
            // A merge must not add `NEA_KRITI` beside `NEA-KRITI`: one person
            // under two tokens with the same file names (P18.11).
            let existing: Vec<String> = self.list_journalists()?.into_iter().map(|j| j.surname).filter(|s| s != "MCR").collect();
            let twins = crate::taxonomy::separator_twins(&t.people, &existing);
            if !twins.is_empty() {
                anyhow::bail!("taxonomy refused:\n- {}", twins.join("\n- "));
            }
        }

        let mut conn = self.pool.get()?;
        let tx = conn.transaction()?;
        let mut report = ImportReport::default();
        for g in &t.groups {
            upsert_group(&tx, g)?;
            report.groups_saved += 1;
        }
        for p in &t.people {
            tx.execute(
                r#"
                INSERT INTO journalists (surname, full_name, emails, default_priority, aliases)
                VALUES (?, ?, ?, ?, ?)
                ON CONFLICT(surname) DO UPDATE SET
                    full_name = excluded.full_name,
                    emails = excluded.emails,
                    default_priority = excluded.default_priority,
                    aliases = excluded.aliases
                "#,
                params![
                    p.surname,
                    p.full_name,
                    serde_json::to_string(&p.emails)?,
                    p.default_priority,
                    serde_json::to_string(&p.aliases)?
                ],
            )?;
            replace_memberships(&tx, &p.surname, &p.groups)?;
            report.people_saved += 1;
        }
        if replace {
            let keep_groups: Vec<&str> = t.groups.iter().map(|g| g.code.as_str()).collect();
            for code in self.list_groups_in(&tx)? {
                if !keep_groups.contains(&code.as_str()) {
                    tx.execute("DELETE FROM groups WHERE code = ?", params![code])?;
                    report.groups_removed += 1;
                }
            }
            let keep_people: Vec<&str> = t.people.iter().map(|p| p.surname.as_str()).collect();
            let surnames: Vec<String> = {
                let mut stmt = tx.prepare("SELECT surname FROM journalists WHERE surname <> 'MCR'")?;
                let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
                rows.collect::<rusqlite::Result<Vec<_>>>()?
            };
            for s in surnames {
                if !keep_people.contains(&s.as_str()) {
                    tx.execute("DELETE FROM journalists WHERE surname = ?", params![s])?;
                    report.people_removed += 1;
                }
            }
        }
        tx.commit()?;
        Ok(report)
    }

    fn list_groups_in(&self, conn: &rusqlite::Connection) -> Result<Vec<String>> {
        let mut stmt = conn.prepare("SELECT code FROM groups")?;
        let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// First start with a `data/taxonomy.json` and no groups yet: import it
    /// (merge). A bad file is logged and skipped; the daemon still starts.
    fn seed_taxonomy_from_file(&self, conn: &rusqlite::Connection) -> Result<()> {
        let groups: i64 = conn.query_row("SELECT COUNT(*) FROM groups", [], |r| r.get(0))?;
        if groups > 0 {
            return Ok(());
        }
        let Some(path) = self.db_path.as_deref().and_then(|p| p.parent()).map(|d| d.join("taxonomy.json")) else {
            return Ok(());
        };
        let Ok(raw) = std::fs::read_to_string(&path) else {
            return Ok(());
        };
        let parsed: Taxonomy = match serde_json::from_str(&raw) {
            Ok(t) => t,
            Err(e) => {
                warn!("Ignoring {:?}: not a taxonomy file ({e})", path);
                return Ok(());
            }
        };
        match self.import_taxonomy(&parsed, false) {
            Ok(r) => info!("Seeded {} groups and {} people from {:?}", r.groups_saved, r.people_saved, path),
            Err(e) => warn!("Ignoring {:?}: {e:#}", path),
        }
        Ok(())
    }

    pub fn find_journalist_by_email(&self, email: &str) -> Result<Option<String>> {
        let clean_email = email.trim().to_lowercase();
        let journalists = self.list_journalists()?;
        for j in journalists {
            for em in j.emails {
                if em.trim().to_lowercase() == clean_email {
                    return Ok(Some(j.surname));
                }
            }
        }
        Ok(None)
    }

    /// Hand a job the source file it will be built from and release it to the
    /// workers (plan P4.6: a video attached to an email).
    ///
    /// Only a job still parked as MANUAL_DOWNLOAD moves: the watcher parks
    /// attachment jobs there while the file downloads, so no worker can lease
    /// one before its source exists. If MCR has already acted on the job,
    /// this changes nothing and returns `false`; so does a job MCR removed
    /// (P18.12), which would otherwise come back to life and be delivered.
    /// The time of the next try (P25.10) goes too: a worker does not lease a
    /// queued job before its `not_before`.
    pub fn attach_source(&self, id: i64, source_path: &str) -> Result<bool> {
        let conn = self.pool.get()?;
        let now = timestamps::now_string();
        let n = conn.execute(
            "UPDATE queue SET source_path = ?, status = 'PENDING', stage = 'QUEUED', url_normalized = omni_normalize(url), updated_at = ?, cleared_at = NULL,
                    not_before = NULL, error_code = NULL, error_message = NULL
             WHERE id = ? AND status = 'MANUAL_DOWNLOAD' AND removed_at IS NULL",
            params![source_path, now, id],
        )?;
        if n == 1 {
            conn.execute(
                "INSERT INTO job_events (job_id, at, stage, level, message) VALUES (?, ?, 'QUEUED', 'INFO', ?)",
                params![id, now, "Attachment saved from the email; queued"],
            )?;
        } else {
            // A removed parked job (P18.12) only learns where its file is, so a later
            // «Επαναφορά» and «Δοκιμή ξανά» runs from it. Nothing else changes: it
            // stays parked, removed and unqueued.
            conn.execute(
                "UPDATE queue SET source_path = ?, not_before = NULL WHERE id = ? AND status = 'MANUAL_DOWNLOAD' AND removed_at IS NOT NULL",
                params![source_path, id],
            )?;
        }
        Ok(n == 1)
    }

    /// An attachment could not be saved for its parked job (P25.10). With
    /// `next_try` the job waits for another try at that time (`not_before`, no
    /// error code), also across a restart; without, it is final: a person takes
    /// the file from the mail. `message` goes to the history, and to the job
    /// when final. `false` (nothing written) when the job is no longer parked
    /// without its file, or MCR removed it.
    pub fn attachment_try_failed(&self, id: i64, message: &str, next_try: Option<DateTime<Utc>>) -> Result<bool> {
        const PARKED: &str = "id = ? AND status = 'MANUAL_DOWNLOAD' AND source_path IS NULL AND removed_at IS NULL";
        let mut conn = self.pool.get()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let now = timestamps::now_string();
        let waited: Option<bool> = tx
            .query_row(&format!("SELECT not_before IS NOT NULL FROM queue WHERE {PARKED}"), params![id], |r| r.get(0))
            .optional()?;
        let Some(waited) = waited else {
            return Ok(false);
        };
        match next_try {
            Some(at) => tx.execute(
                &format!("UPDATE queue SET not_before = ?, error_code = NULL, error_message = NULL, updated_at = ? WHERE {PARKED}"),
                params![timestamps::format(at), now, id],
            )?,
            None => tx.execute(
                &format!(
                    "UPDATE queue SET not_before = NULL, error_code = 'MANUAL_DOWNLOAD',
                            first_error_code = COALESCE(first_error_code, 'MANUAL_DOWNLOAD'),
                            error_message = ?, cleared_at = NULL, updated_at = ?
                     WHERE {PARKED}"
                ),
                params![message, now, id],
            )?,
        };
        tx.execute(
            "INSERT INTO job_events (job_id, at, stage, level, message) VALUES (?, ?, NULL, 'WARN', ?)",
            params![id, now, message],
        )?;
        tx.commit()?;
        // The desk's card changes when the wait starts and when it ends, not at each try.
        if next_try.is_none() || !waited {
            if let Some(bus) = &self.events {
                bus.job(id, "MANUAL_DOWNLOAD", None, None);
            }
        }
        Ok(true)
    }

    /// The attachment jobs that wait for another try (P25.10), due first.
    pub fn attachments_waiting(&self) -> Result<Vec<WaitingAttachment>> {
        let conn = self.pool.get()?;
        let mut stmt = conn.prepare(ATTACHMENTS_WAITING_SQL)?;
        let rows = stmt.query_map([], |r| {
            Ok(WaitingAttachment {
                job_id: r.get(0)?,
                url: r.get(1)?,
                email_message_id: r.get(2)?,
                created_at: timestamps::parse_opt(r.get(3)?),
                not_before: timestamps::parse_opt(r.get(4)?),
                other: r.get(5)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// The other job of the same mail that has the attachment of job `id`
    /// (P25.10): delivered, done by hand, or in line to be. `None`: there is
    /// none, or the job is not a mail attachment's.
    pub fn attachment_taken_by(&self, id: i64) -> Result<Option<i64>> {
        let conn = self.pool.get()?;
        Ok(conn.query_row(ATTACHMENT_TAKEN_BY_SQL, params![id], |r| r.get(0)).optional()?.flatten())
    }

    // ==========================================
    // Processed mail (plan P4.2, defect E-07)
    // ==========================================

    pub fn get_processed_mail(&self, internet_message_id: &str) -> Result<Option<ProcessedMail>> {
        let conn = self.pool.get()?;
        Ok(conn
            .query_row(
                "SELECT * FROM processed_mail WHERE internet_message_id = ?",
                params![internet_message_id],
                Self::map_processed_mail,
            )
            .optional()?)
    }

    fn map_processed_mail(row: &rusqlite::Row) -> rusqlite::Result<ProcessedMail> {
        let list = |col: &str| -> Vec<String> {
            row.get::<_, Option<String>>(col)
                .ok()
                .flatten()
                .and_then(|j| serde_json::from_str(&j).ok())
                .unwrap_or_default()
        };
        Ok(ProcessedMail {
            internet_message_id: row.get("internet_message_id")?,
            source_id: row.get("source_id")?,
            processed_at: timestamps::parse_opt(row.get("processed_at").ok()),
            outcome: row.get("outcome")?,
            from_address: row.get("from_address")?,
            subject: row.get("subject")?,
            jobs_json: row.get("jobs_json")?,
            received_at: timestamps::parse_opt(row.get("received_at").ok().flatten()),
            from_name: row.get("from_name").ok().flatten(),
            to: list("to_addrs"),
            cc: list("cc_addrs"),
            body_text: row.get("body_text").ok().flatten(),
            attachments_json: row.get("attachments_json").ok().flatten(),
            parse_json: row.get("parse_json").ok().flatten(),
            ignored_rule_id: row.get("ignored_rule_id").ok().flatten(),
            ignored_rule_name: row.get("ignored_rule_name").ok().flatten(),
        })
    }

    /// Record (or update) what a message produced. Called only after its
    /// jobs are in the queue, so a row here means "nothing left to do".
    /// Where the last poll of `mailbox` got to (plan P4.8). `None` before the
    /// first poll that saw a message.
    pub fn get_mail_checkpoint(&self, mailbox: &str) -> Result<Option<chrono::DateTime<Utc>>> {
        let conn = self.pool.get()?;
        let raw: Option<String> = conn
            .query_row(
                "SELECT modified_since FROM mail_checkpoints WHERE mailbox = ?",
                params![mailbox],
                |row| row.get(0),
            )
            .optional()?;
        Ok(timestamps::parse_opt(raw))
    }

    pub fn set_mail_checkpoint(&self, mailbox: &str, modified_since: chrono::DateTime<Utc>) -> Result<()> {
        let conn = self.pool.get()?;
        conn.execute(
            r#"
            INSERT INTO mail_checkpoints (mailbox, modified_since, updated_at) VALUES (?, ?, ?)
            ON CONFLICT(mailbox) DO UPDATE SET
                modified_since = excluded.modified_since,
                updated_at     = excluded.updated_at
            "#,
            params![mailbox, timestamps::format(modified_since), timestamps::now_string()],
        )?;
        Ok(())
    }

    // The newest handled mail first, for the admin panel and `mail-history`.
    // ------------------------------------------------------------------
    // Self-check links (plan P6.7)
    // ------------------------------------------------------------------

    pub fn list_selfcheck_links(&self) -> Result<Vec<crate::models::SelfcheckLink>> {
        let conn = self.pool.get()?;
        let mut stmt = conn.prepare("SELECT * FROM selfcheck_links ORDER BY id")?;
        let rows = stmt.query_map([], |row| {
            Ok(crate::models::SelfcheckLink {
                id: row.get("id")?,
                label: row.get("label")?,
                url: row.get("url")?,
                last_checked_at: timestamps::parse_opt(row.get("last_checked_at").ok()),
                last_ok: row.get::<_, Option<i64>>("last_ok")?.map(|v| v != 0),
                last_detail: row.get("last_detail")?,
                last_ok_at: timestamps::parse_opt(row.get("last_ok_at").ok()),
                failing_since: timestamps::parse_opt(row.get("failing_since").ok()),
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// Add a link to the self-check. A link already there is an error, so an
    /// operator is told rather than seeing nothing happen.
    pub fn add_selfcheck_link(&self, label: &str, url: &str) -> Result<i64> {
        let conn = self.pool.get()?;
        let exists: bool = conn
            .query_row("SELECT 1 FROM selfcheck_links WHERE url = ?", params![url], |_| Ok(true))
            .optional()?
            .unwrap_or(false);
        if exists {
            anyhow::bail!("That link is already in the self-check.");
        }
        conn.execute("INSERT INTO selfcheck_links (label, url) VALUES (?, ?)", params![label, url])?;
        Ok(conn.last_insert_rowid())
    }

    pub fn delete_selfcheck_link(&self, id: i64) -> Result<bool> {
        let conn = self.pool.get()?;
        Ok(conn.execute("DELETE FROM selfcheck_links WHERE id = ?", params![id])? > 0)
    }

    /// Store one link's result. Returns the previous `last_ok`, so the caller
    /// can tell a link that just broke (or just recovered) from one that has
    /// been failing for a week.
    pub fn record_selfcheck_result(&self, id: i64, ok: bool, detail: &str) -> Result<Option<bool>> {
        let conn = self.pool.get()?;
        let previous: Option<Option<i64>> = conn
            .query_row("SELECT last_ok FROM selfcheck_links WHERE id = ?", params![id], |r| r.get(0))
            .optional()?;
        let now = timestamps::now_string();
        conn.execute(
            r#"
            UPDATE selfcheck_links
            SET last_checked_at = ?1,
                last_ok = ?2,
                last_detail = ?3,
                last_ok_at = CASE WHEN ?2 = 1 THEN ?1 ELSE last_ok_at END,
                failing_since = CASE
                    WHEN ?2 = 1 THEN NULL
                    WHEN failing_since IS NULL THEN ?1
                    ELSE failing_since END
            WHERE id = ?4
            "#,
            params![now, ok as i64, detail, id],
        )?;
        Ok(previous.flatten().map(|v| v != 0))
    }

    /// Put a self-check link's stored result back as `link` holds it (P11.4):
    /// the result a yt-dlp build stored is withdrawn when that build is not
    /// the one left live. `false` when the link is gone.
    pub fn restore_selfcheck_result(&self, link: &crate::models::SelfcheckLink) -> Result<bool> {
        let conn = self.pool.get()?;
        let at = |t: Option<DateTime<Utc>>| t.map(timestamps::format);
        let changed = conn.execute(
            r#"
            UPDATE selfcheck_links
            SET last_checked_at = ?1, last_ok = ?2, last_detail = ?3, last_ok_at = ?4, failing_since = ?5
            WHERE id = ?6
            "#,
            params![
                at(link.last_checked_at),
                link.last_ok.map(i64::from),
                link.last_detail,
                at(link.last_ok_at),
                at(link.failing_since),
                link.id
            ],
        )?;
        Ok(changed > 0)
    }

    pub fn list_processed_mail(&self, limit: i64) -> Result<Vec<ProcessedMail>> {
        let conn = self.pool.get()?;
        let mut stmt = conn.prepare("SELECT * FROM processed_mail ORDER BY processed_at DESC LIMIT ?")?;
        let rows = stmt.query_map(params![limit.clamp(1, 1000)], Self::map_processed_mail)?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// Ask the watcher to read a handled mail again (plan P4.25). Returns
    /// the mail's record, or an error when there is none, it has no
    /// provider id to fetch it by, or MCR archived it ([`MailArchived`],
    /// P18.14: a re-read would forget the archive and queue its stopped
    /// links again). The check and the insert are one IMMEDIATE transaction,
    /// so an archive cannot slip in between.
    pub fn request_mail_reprocess(&self, internet_message_id: &str, requested_by: &str) -> Result<ProcessedMail> {
        let mut conn = self.pool.get()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let m = tx
            .query_row(
                "SELECT * FROM processed_mail WHERE internet_message_id = ?",
                params![internet_message_id],
                Self::map_processed_mail,
            )
            .optional()?
            .ok_or_else(|| anyhow::anyhow!("no handled mail with Message-ID {internet_message_id}"))?;
        let archived: Option<String> = tx.query_row(
            "SELECT archived_at FROM processed_mail WHERE internet_message_id = ?",
            params![internet_message_id],
            |r| r.get(0),
        )?;
        if archived.is_some() {
            return Err(anyhow::Error::new(MailArchived(m.internet_message_id)));
        }
        let source = m
            .source_id
            .clone()
            .filter(|s| !s.trim().is_empty())
            .ok_or_else(|| anyhow::anyhow!("the mail's mailbox id was not recorded; it cannot be fetched again"))?;
        tx.execute(
            r#"
            INSERT INTO mail_reprocess (internet_message_id, source_id, requested_at, requested_by)
            VALUES (?, ?, ?, ?)
            ON CONFLICT(internet_message_id) DO UPDATE SET
                requested_at = excluded.requested_at,
                requested_by = excluded.requested_by,
                attempts = 0
            "#,
            params![m.internet_message_id, source, timestamps::now_string(), requested_by],
        )?;
        // A mail a person asked to read again is theirs: the system never adds its own
        // automatic reading after that (P11.11b).
        tx.execute(
            "INSERT OR IGNORE INTO mail_auto_retries (internet_message_id, requested_at, cause) VALUES (?, ?, ?)",
            params![m.internet_message_id, timestamps::now_string(), MAIL_RETRY_BY_A_PERSON],
        )?;
        tx.commit()?;
        Ok(m)
    }

    /// Pending reprocess requests, oldest first: (Message-ID, provider id, attempts).
    pub fn pending_mail_reprocess(&self) -> Result<Vec<(String, String, i64)>> {
        let conn = self.pool.get()?;
        let mut stmt =
            conn.prepare("SELECT internet_message_id, source_id, attempts FROM mail_reprocess ORDER BY requested_at")?;
        let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    pub fn note_mail_reprocess_failure(&self, internet_message_id: &str) -> Result<()> {
        let conn = self.pool.get()?;
        conn.execute(
            "UPDATE mail_reprocess SET attempts = attempts + 1 WHERE internet_message_id = ?",
            params![internet_message_id],
        )?;
        Ok(())
    }

    pub fn finish_mail_reprocess(&self, internet_message_id: &str) -> Result<()> {
        let conn = self.pool.get()?;
        conn.execute("DELETE FROM mail_reprocess WHERE internet_message_id = ?", params![internet_message_id])?;
        Ok(())
    }

    /// Ask the watcher to read again, once, every mail it gave up on (FAILED) that was
    /// received at or after `since` (P11.11b). A mail that already had its automatic chance,
    /// one waiting for a reprocess a person asked for, and one with no mailbox id are left
    /// alone. Returns the (Message-ID, subject) of each mail queued for its chance.
    pub fn request_failed_mail_auto_retry(&self, since: DateTime<Utc>, cause: &str) -> Result<Vec<(String, Option<String>)>> {
        let now = timestamps::now_string();
        let mut conn = self.pool.get()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let due: Vec<(String, String, Option<String>)> = {
            let mut stmt = tx.prepare(
                r#"
                SELECT p.internet_message_id, p.source_id, p.subject FROM processed_mail p
                WHERE p.outcome = 'FAILED'
                  AND COALESCE(p.received_at, p.processed_at) >= ?1
                  AND p.source_id IS NOT NULL AND TRIM(p.source_id) <> ''
                  AND NOT EXISTS (SELECT 1 FROM mail_auto_retries a WHERE a.internet_message_id = p.internet_message_id)
                  -- MCR archived it (P18.14): a re-read would undo that.
                  AND p.archived_at IS NULL
                  AND NOT EXISTS (SELECT 1 FROM mail_reprocess r WHERE r.internet_message_id = p.internet_message_id)
                  -- A mail that made any job before it failed is left to a person: MCR may
                  -- have cancelled, reviewed or finished those jobs, and a re-read would undo it.
                  AND NOT EXISTS (SELECT 1 FROM queue q WHERE q.email_message_id = p.internet_message_id)
                ORDER BY COALESCE(p.received_at, p.processed_at)
                "#,
            )?;
            let rows = stmt.query_map(params![timestamps::format(since)], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?;
            rows.collect::<rusqlite::Result<_>>()?
        };
        for (key, source, _) in &due {
            tx.execute(
                "INSERT INTO mail_auto_retries (internet_message_id, requested_at, cause) VALUES (?, ?, ?)",
                params![key, now, cause],
            )?;
            tx.execute(
                "INSERT INTO mail_reprocess (internet_message_id, source_id, requested_at, requested_by) VALUES (?, ?, ?, ?)",
                params![key, source, now, format!("{MAIL_RETRY_AUTOMATIC_PREFIX}{cause})")],
            )?;
        }
        // The chance of a mail long past every window is no longer needed.
        tx.execute(
            "DELETE FROM mail_auto_retries WHERE requested_at < ?",
            params![timestamps::format(Utc::now() - Duration::days(MAIL_KEEP_DAYS))],
        )?;
        tx.commit()?;
        Ok(due.into_iter().map(|(k, _, s)| (k, s)).collect())
    }

    /// Whether the pending reprocess of `internet_message_id` is the system's own
    /// automatic re-read (P11.11b), not one a person asked for.
    pub fn mail_reprocess_is_automatic(&self, internet_message_id: &str) -> Result<bool> {
        let conn = self.pool.get()?;
        let by: Option<Option<String>> = conn
            .query_row(
                "SELECT requested_by FROM mail_reprocess WHERE internet_message_id = ?",
                params![internet_message_id],
                |r| r.get(0),
            )
            .optional()?;
        Ok(by.flatten().is_some_and(|b| b.starts_with(MAIL_RETRY_AUTOMATIC_PREFIX)))
    }

    /// When and why the mail `internet_message_id` was read again automatically, if it was.
    pub fn mail_auto_retry(&self, internet_message_id: &str) -> Result<Option<(Option<DateTime<Utc>>, String)>> {
        let conn = self.pool.get()?;
        Ok(conn
            .query_row(
                "SELECT requested_at, cause FROM mail_auto_retries WHERE internet_message_id = ?",
                params![internet_message_id],
                |r| Ok((timestamps::parse_opt(r.get::<_, Option<String>>(0)?), r.get(1)?)),
            )
            .optional()?)
    }

    /// Forget that a mail was handled, so it is parsed as new. Only the
    /// reprocess path calls this; its jobs are untouched. An archived mail
    /// (P18.14) is never forgotten: the row holds the archive and the jobs it
    /// removed. `false` when nothing was deleted (archived, or no such mail).
    pub fn forget_processed_mail(&self, internet_message_id: &str) -> Result<bool> {
        let conn = self.pool.get()?;
        let n = conn.execute(
            "DELETE FROM processed_mail WHERE internet_message_id = ? AND archived_at IS NULL",
            params![internet_message_id],
        )?;
        Ok(n > 0)
    }

    /// Record what a mail produced, and (plan P7.6) what it said.
    ///
    /// On a second record of the same mail the content columns are replaced
    /// only by a value: a FAILED record, which knows only the headers, must
    /// not erase a text an earlier attempt stored.
    pub fn record_processed_mail(&self, m: &ProcessedMail) -> Result<()> {
        let conn = self.pool.get()?;
        let list = |v: &Vec<String>| (!v.is_empty()).then(|| serde_json::to_string(v).unwrap_or_default());
        conn.execute(
            r#"
            INSERT INTO processed_mail
                (internet_message_id, source_id, processed_at, outcome, from_address, subject, jobs_json,
                 received_at, from_name, to_addrs, cc_addrs, body_text, attachments_json, parse_json,
                 ignored_rule_id, ignored_rule_name)
            VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
            ON CONFLICT(internet_message_id) DO UPDATE SET
                -- Not COALESCE (P18.13): a later normal record clears the ignore mark.
                ignored_rule_id   = excluded.ignored_rule_id,
                ignored_rule_name = excluded.ignored_rule_name,
                source_id        = excluded.source_id,
                processed_at     = excluded.processed_at,
                outcome          = excluded.outcome,
                jobs_json        = excluded.jobs_json,
                received_at      = COALESCE(excluded.received_at, received_at),
                from_name        = COALESCE(excluded.from_name, from_name),
                to_addrs         = COALESCE(excluded.to_addrs, to_addrs),
                cc_addrs         = COALESCE(excluded.cc_addrs, cc_addrs),
                body_text        = COALESCE(excluded.body_text, body_text),
                attachments_json = COALESCE(excluded.attachments_json, attachments_json),
                parse_json       = COALESCE(excluded.parse_json, parse_json)
            "#,
            params![
                m.internet_message_id,
                m.source_id,
                timestamps::now_string(),
                m.outcome,
                m.from_address,
                m.subject,
                m.jobs_json,
                m.received_at.map(timestamps::format),
                m.from_name.as_deref().filter(|s| !s.trim().is_empty()),
                list(&m.to),
                list(&m.cc),
                m.body_text,
                m.attachments_json,
                m.parse_json,
                m.ignored_rule_id,
                m.ignored_rule_name,
            ],
        )?;
        Ok(())
    }

    // ==========================================
    // Mail ignore rules (P18.13)
    // ==========================================

    fn map_mail_ignore_rule(row: &rusqlite::Row) -> rusqlite::Result<crate::models::MailIgnoreRule> {
        Ok(crate::models::MailIgnoreRule {
            id: row.get("id")?,
            builtin: row.get("builtin")?,
            name: row.get("name")?,
            sender: row.get("sender")?,
            sender_is_domain: row.get::<_, i64>("sender_is_domain")? != 0,
            subject_phrase: row.get("subject_phrase")?,
            body_phrase: row.get("body_phrase")?,
            enabled: row.get::<_, i64>("enabled")? != 0,
            created_at: timestamps::parse_opt(row.get("created_at").ok()),
            created_by: row.get("created_by")?,
            updated_at: timestamps::parse_opt(row.get("updated_at").ok().flatten()),
            match_count: row.get("match_count")?,
            last_matched_at: timestamps::parse_opt(row.get("last_matched_at").ok().flatten()),
        })
    }

    /// Every mail ignore rule, by id (the built-ins first: they are rows 1 to 4).
    pub fn list_mail_ignore_rules(&self) -> Result<Vec<crate::models::MailIgnoreRule>> {
        let conn = self.pool.get()?;
        let mut stmt = conn.prepare("SELECT * FROM mail_ignore_rules ORDER BY id")?;
        let rows = stmt.query_map([], Self::map_mail_ignore_rule)?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    pub fn get_mail_ignore_rule(&self, id: i64) -> Result<Option<crate::models::MailIgnoreRule>> {
        let conn = self.pool.get()?;
        Ok(conn
            .query_row("SELECT * FROM mail_ignore_rules WHERE id = ?", params![id], Self::map_mail_ignore_rule)
            .optional()?)
    }

    /// Save a rule a person made; `rule` is already validated. The sender is
    /// stored lowercase. Returns its id.
    pub fn create_mail_ignore_rule(&self, rule: &crate::models::NewMailIgnoreRule, by: &str) -> Result<i64> {
        let conn = self.pool.get()?;
        conn.execute(
            "INSERT INTO mail_ignore_rules (builtin, name, sender, sender_is_domain, subject_phrase, body_phrase, enabled, created_at, created_by)
             VALUES (NULL, ?, ?, ?, ?, ?, 1, ?, ?)",
            params![
                rule.name,
                rule.sender.trim().to_lowercase(),
                rule.sender_is_domain as i64,
                rule.subject_phrase,
                rule.body_phrase,
                timestamps::now_string(),
                by
            ],
        )?;
        let id = conn.last_insert_rowid();
        drop(conn);
        self.log_audit("INFO", "MAIL_RULES", &format!("Mail rule #{id} '{}' created by {by}", rule.name))?;
        Ok(id)
    }

    /// Change a rule a person made. A built-in rule is only switched on or off.
    pub fn update_mail_ignore_rule(&self, id: i64, rule: &crate::models::NewMailIgnoreRule, by: &str) -> Result<RuleChange> {
        let conn = self.pool.get()?;
        let builtin: Option<Option<String>> = conn
            .query_row("SELECT builtin FROM mail_ignore_rules WHERE id = ?", params![id], |r| r.get(0))
            .optional()?;
        match builtin {
            None => return Ok(RuleChange::Missing),
            Some(Some(_)) => return Ok(RuleChange::BuiltIn),
            Some(None) => {}
        }
        conn.execute(
            "UPDATE mail_ignore_rules
             SET name = ?, sender = ?, sender_is_domain = ?, subject_phrase = ?, body_phrase = ?, updated_at = ?
             WHERE id = ? AND builtin IS NULL",
            params![
                rule.name,
                rule.sender.trim().to_lowercase(),
                rule.sender_is_domain as i64,
                rule.subject_phrase,
                rule.body_phrase,
                timestamps::now_string(),
                id
            ],
        )?;
        drop(conn);
        self.log_audit("INFO", "MAIL_RULES", &format!("Mail rule #{id} '{}' changed by {by}", rule.name))?;
        Ok(RuleChange::Done)
    }

    /// Switch a rule (a built-in too) on or off. `false` when there is no such rule.
    pub fn set_mail_ignore_rule_enabled(&self, id: i64, enabled: bool, by: &str) -> Result<bool> {
        let conn = self.pool.get()?;
        let n = conn.execute(
            "UPDATE mail_ignore_rules SET enabled = ?, updated_at = ? WHERE id = ?",
            params![enabled as i64, timestamps::now_string(), id],
        )?;
        drop(conn);
        if n == 1 {
            let what = if enabled { "switched on" } else { "switched off" };
            self.log_audit("INFO", "MAIL_RULES", &format!("Mail rule #{id} {what} by {by}"))?;
        }
        Ok(n == 1)
    }

    /// Delete a rule a person made. The mails it ignored keep their record
    /// (`processed_mail.ignored_rule_id` and the name then).
    pub fn delete_mail_ignore_rule(&self, id: i64, by: &str) -> Result<RuleChange> {
        let conn = self.pool.get()?;
        let found: Option<(Option<String>, String)> = conn
            .query_row("SELECT builtin, name FROM mail_ignore_rules WHERE id = ?", params![id], |r| Ok((r.get(0)?, r.get(1)?)))
            .optional()?;
        let name = match found {
            None => return Ok(RuleChange::Missing),
            Some((Some(_), _)) => return Ok(RuleChange::BuiltIn),
            Some((None, name)) => name,
        };
        conn.execute("DELETE FROM mail_ignore_rules WHERE id = ? AND builtin IS NULL", params![id])?;
        drop(conn);
        self.log_audit("INFO", "MAIL_RULES", &format!("Mail rule #{id} '{name}' deleted by {by}"))?;
        Ok(RuleChange::Done)
    }

    /// The desk takes back an ignore rule it has just made (P19.5a): only
    /// the maker `by` (its audit label), only a rule nobody changed since, and
    /// only within [`DESK_RULE_UNDO_MINS`] of `created_at`. The mails it
    /// ignored keep their record; nothing is read again. One IMMEDIATE
    /// transaction with its audit row, so two undos or an administrator's
    /// edit at the same moment cannot both win.
    pub fn undo_mail_ignore_rule(&self, id: i64, by: &str, now: DateTime<Utc>) -> Result<RuleUndo> {
        let mut conn = self.pool.get()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        type Row = (Option<String>, String, Option<String>, Option<String>, Option<String>, i64);
        let row: Option<Row> = tx
            .query_row(
                "SELECT builtin, name, created_by, created_at, updated_at, match_count FROM mail_ignore_rules WHERE id = ?",
                params![id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?)),
            )
            .optional()?;
        let Some((builtin, name, created_by, created_at, updated_at, matched)) = row else {
            return Ok(RuleUndo::Missing);
        };
        if builtin.is_some() {
            return Ok(RuleUndo::BuiltIn);
        }
        if created_by.as_deref() != Some(by) {
            return Ok(RuleUndo::NotYours);
        }
        if updated_at.is_some() {
            return Ok(RuleUndo::Changed);
        }
        // An unreadable time is too old, never "now"; a clock set back is allowed.
        match timestamps::parse_opt(created_at) {
            Some(at) if now - at <= Duration::minutes(DESK_RULE_UNDO_MINS) => {}
            _ => return Ok(RuleUndo::TooOld),
        }
        let n = tx.execute(
            "DELETE FROM mail_ignore_rules WHERE id = ? AND builtin IS NULL AND created_by = ? AND updated_at IS NULL",
            params![id, by],
        )?;
        if n != 1 {
            // Cannot happen inside the IMMEDIATE transaction; never report a delete that did not happen.
            return Ok(RuleUndo::Missing);
        }
        // In this transaction: `log_audit` would take a second connection and wait on our lock.
        tx.execute(
            "INSERT INTO audit_logs (level, category, message, timestamp) VALUES ('INFO', 'MAIL_RULES', ?, strftime('%Y-%m-%dT%H:%M:%fZ','now'))",
            params![format!("Mail rule #{id} '{name}' taken back by {by}")],
        )?;
        tx.commit()?;
        Ok(RuleUndo::Done { name, matched })
    }

    /// A rule ignored one more mail, at `at`.
    pub fn note_mail_ignore_rule_match(&self, id: i64, at: DateTime<Utc>) -> Result<()> {
        let conn = self.pool.get()?;
        conn.execute(
            "UPDATE mail_ignore_rules SET match_count = match_count + 1, last_matched_at = ? WHERE id = ?",
            params![timestamps::format(at), id],
        )?;
        Ok(())
    }

    /// The handled mails received (or handled) since `since`, as the rule
    /// preview reads them, newest first.
    pub fn mail_rule_candidates(&self, since: DateTime<Utc>) -> Result<Vec<crate::models::RuleCandidate>> {
        let conn = self.pool.get()?;
        let mut stmt = conn.prepare(
            "SELECT internet_message_id, from_address, subject, body_text, received_at, outcome,
                    COALESCE(jobs_json, '[]') NOT IN ('[]', '') AS has_jobs
             FROM processed_mail
             WHERE COALESCE(received_at, processed_at) >= ?
             ORDER BY COALESCE(received_at, processed_at) DESC",
        )?;
        let rows = stmt.query_map(params![timestamps::format(since)], |r| {
            Ok(crate::models::RuleCandidate {
                key: r.get(0)?,
                from_address: r.get(1)?,
                subject: r.get(2)?,
                body_text: r.get(3)?,
                received_at: timestamps::parse_opt(r.get(4)?),
                outcome: r.get(5)?,
                has_jobs: r.get::<_, i64>(6)? != 0,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// How many different sender addresses of handled mail are at `domain`
    /// or under it (P18.13: a whole-domain rule on a domain many people send
    /// from needs a phrase). Every handled mail counts, of any age.
    pub fn mail_senders_in_domain(&self, domain: &str) -> Result<usize> {
        let conn = self.pool.get()?;
        let domain = domain.trim().to_lowercase();
        let n: i64 = conn.query_row(
            "SELECT COUNT(DISTINCT lower(trim(from_address)))
             FROM processed_mail
             WHERE from_address IS NOT NULL
               AND (substr(lower(trim(from_address)), -(length(?1) + 1)) = '@' || ?1
                    OR substr(lower(trim(from_address)), -(length(?1) + 1)) = '.' || ?1)",
            params![domain],
            |r| r.get(0),
        )?;
        Ok(n.max(0) as usize)
    }

    // ==========================================
    // MCR mail view (plan P7.7)
    // ==========================================

    fn map_inbox_mail_row(r: &rusqlite::Row) -> rusqlite::Result<crate::models::InboxMailRow> {
        Ok(crate::models::InboxMailRow {
            internet_message_id: r.get("internet_message_id")?,
            received_at: timestamps::parse_opt(r.get("received_at").ok().flatten()),
            processed_at: timestamps::parse_opt(r.get("processed_at").ok().flatten()),
            outcome: r.get("outcome")?,
            from_address: r.get("from_address")?,
            from_name: r.get("from_name").ok().flatten(),
            subject: r.get("subject")?,
            body_head: r.get("body_head").ok().flatten(),
            attachments_json: r.get("attachments_json").ok().flatten(),
            parse_json: r.get("parse_json").ok().flatten(),
            jobs_json: r.get("jobs_json")?,
            ignored_rule_id: r.get("ignored_rule_id").ok().flatten(),
            ignored_rule_name: r.get("ignored_rule_name").ok().flatten(),
            archived_at: timestamps::parse_opt(r.get("archived_at").ok().flatten()),
        })
    }

    fn map_inbox_job_row(r: &rusqlite::Row) -> rusqlite::Result<crate::models::InboxJobRow> {
        Ok(crate::models::InboxJobRow {
            id: r.get("id")?,
            url: r.get("url")?,
            slug: r.get("slug")?,
            journalist: r.get("journalist")?,
            index_str: r.get("index_str")?,
            status: r.get("status")?,
            stage: r.get::<_, Option<String>>("stage")?.unwrap_or_else(|| "QUEUED".into()),
            progress: r.get::<_, Option<f64>>("progress")?.unwrap_or(0.0),
            email_message_id: r.get("email_message_id")?,
            parent_job_id: r.get("parent_job_id")?,
            submitted_by_user_id: r.get("submitted_by_user_id")?,
            group_code: r.get("group_code")?,
            created_at: timestamps::parse_opt(r.get("created_at").ok().flatten()),
            error_code: r.get("error_code")?,
            removed: r.get::<_, Option<bool>>("removed")?.unwrap_or(false),
            done_at: timestamps::parse_opt(r.get("done_at").ok().flatten()),
            archived: r.get::<_, Option<bool>>("archived")?.unwrap_or(false),
            ingested_at: timestamps::parse_opt(r.get("ingested_at").ok().flatten()),
            ingest_copy_state: r.get("ingest_copy_state").ok().flatten(),
            ingest_copy_code: r.get("ingest_copy_code").ok().flatten(),
            has_file: r.get::<_, Option<bool>>("has_file")?.unwrap_or(false),
            retry_from: timestamps::parse_opt(r.get("retry_from").ok().flatten()),
        })
    }

    /// Every mail received (or, for mail from before plan P7.6, handled)
    /// since `since`, with the start of its text.
    pub fn inbox_mail_rows(&self, since: chrono::DateTime<Utc>) -> Result<Vec<crate::models::InboxMailRow>> {
        let conn = self.pool.get()?;
        let mut stmt = conn.prepare(INBOX_MAIL_SQL)?;
        let rows = stmt.query_map(params![timestamps::format(since)], Self::map_inbox_mail_row)?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// The jobs created since `since`, and the ones in `extra_ids` whenever
    /// they were created (an older job a mail's duplicate link points at).
    pub fn inbox_job_rows(&self, since: chrono::DateTime<Utc>, extra_ids: &[i64]) -> Result<Vec<crate::models::InboxJobRow>> {
        let conn = self.pool.get()?;
        let mut stmt = conn.prepare(INBOX_JOB_SQL)?;
        let extra = serde_json::to_string(extra_ids)?;
        let rows = stmt.query_map(params![timestamps::format(since), extra], Self::map_inbox_job_row)?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// A mail's own jobs (its Message-ID, article siblings included) and the
    /// jobs in `also` (those its duplicate links point at), oldest first.
    pub fn jobs_for_mail(&self, internet_message_id: &str, also: &[i64]) -> Result<Vec<Job>> {
        let conn = self.pool.get()?;
        let mut stmt = conn.prepare(
            "SELECT * FROM queue
             WHERE email_message_id = ? OR id IN (SELECT value FROM json_each(?))
             ORDER BY id",
        )?;
        let rows = stmt.query_map(params![internet_message_id, serde_json::to_string(also)?], Self::map_job_row)?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// The job mail `email_message_id` already made for `url`, in any status and
    /// under any journalist (P17.7): the oldest, with its status; `None` when
    /// there is none. When the system reads a mail again by itself, a link of
    /// that mail that already has a job gets no second one: the watcher asks
    /// this before [`Self::enqueue`], whose duplicate rule only sees active jobs.
    ///
    /// An `attachment://` link is compared exactly (the column's default BINARY
    /// collation): a provider's attachment id may differ only in letter case,
    /// and [`crate::urlnorm::normalize`] lower-cases it. Any other link is
    /// compared by its normalised form, as `enqueue` stores it, also with the video
    /// a job took from the post it was sent as (P25.3).
    pub fn job_of_mail(&self, email_message_id: &str, url: &str) -> Result<Option<(i64, JobStatus)>> {
        let conn = self.pool.get()?;
        let map = |r: &rusqlite::Row| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?));
        let found = if url.starts_with("attachment://") {
            conn.query_row(
                "SELECT id, status FROM queue WHERE email_message_id = ? AND url = ? ORDER BY id ASC LIMIT 1",
                params![email_message_id, url],
                map,
            )
        } else {
            conn.query_row(
                "SELECT id, status FROM queue WHERE email_message_id = ?1 AND (url_normalized = ?2 OR own_video = ?2) ORDER BY id ASC LIMIT 1",
                params![email_message_id, crate::urlnorm::normalize(url)],
                map,
            )
        }
        .optional()?;
        Ok(found.map(|(id, status)| {
            // As `map_job_row` reads it: one odd row must not fail the mail.
            let parsed = JobStatus::parse(&status).unwrap_or_else(|| {
                warn!(job_id = id, status = %status, "Unrecognised job status in database; treating as REQUIRES_REVIEW");
                JobStatus::RequiresReview
            });
            (id, parsed)
        }))
    }

    /// The handled mails whose time (received, else handled) is within
    /// `window_hours` of `at` on either side, other than `except_key`, newest
    /// first (P18.18). Archived and ignored mail are included. Reads only.
    pub fn mails_near(&self, at: DateTime<Utc>, window_hours: i64, except_key: &str) -> Result<Vec<crate::models::NearbyMail>> {
        if window_hours <= 0 {
            return Ok(Vec::new());
        }
        let window = chrono::Duration::hours(window_hours);
        let conn = self.pool.get()?;
        // Spelled as `idx_processed_mail_when` is, so the index serves it.
        let mut stmt = conn.prepare(
            "SELECT internet_message_id, received_at, processed_at, from_address, from_name, parse_json, attachments_json
             FROM processed_mail
             WHERE COALESCE(received_at, processed_at) BETWEEN ?1 AND ?2 AND internet_message_id <> ?3
             ORDER BY COALESCE(received_at, processed_at) DESC, internet_message_id",
        )?;
        let rows = stmt.query_map(
            params![timestamps::format(at - window), timestamps::format(at + window), except_key],
            |r| {
                Ok(crate::models::NearbyMail {
                    internet_message_id: r.get(0)?,
                    received_at: timestamps::parse_opt(r.get(1)?),
                    processed_at: timestamps::parse_opt(r.get(2)?),
                    from_address: r.get(3)?,
                    from_name: r.get(4)?,
                    parse_json: r.get(5)?,
                    attachments_json: r.get(6)?,
                })
            },
        )?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// The jobs mail `email_message_id` made itself, oldest first (P17.7): the
    /// videos found in an article (`parent_job_id` set) are not among them.
    pub fn jobs_of_mail(&self, email_message_id: &str) -> Result<Vec<Job>> {
        let conn = self.pool.get()?;
        let mut stmt = conn.prepare(
            "SELECT * FROM queue
             WHERE email_message_id = ? AND (parent_job_id IS NULL OR parent_job_id = id)
             ORDER BY id",
        )?;
        let rows = stmt.query_map(params![email_message_id], Self::map_job_row)?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// A job added by hand and the videos found in its article.
    pub fn jobs_with_children(&self, id: i64) -> Result<Vec<Job>> {
        let conn = self.pool.get()?;
        let mut stmt = conn.prepare("SELECT * FROM queue WHERE id = ? OR parent_job_id = ? ORDER BY id")?;
        let rows = stmt.query_map(params![id, id], Self::map_job_row)?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// Add one entry to a handled mail's `jobs_json`: a link MCR queued from
    /// the mail's text (plan P7.8), so the view files the job under it.
    /// `false` when the mail is not there.
    pub fn append_mail_job(&self, internet_message_id: &str, entry: &serde_json::Value) -> Result<bool> {
        let conn = self.pool.get()?;
        let n = conn.execute(
            "UPDATE processed_mail SET jobs_json = json_insert(COALESCE(jobs_json, '[]'), '$[#]', json(?))
             WHERE internet_message_id = ?",
            params![entry.to_string(), internet_message_id],
        )?;
        Ok(n == 1)
    }

    /// The subjects of the mails `keys` (plan P7.11): a video on the desk
    /// says which mail it came from.
    pub fn mail_subjects(&self, keys: &[String]) -> Result<std::collections::HashMap<String, String>> {
        let conn = self.pool.get()?;
        let mut stmt = conn.prepare(
            "SELECT internet_message_id, COALESCE(subject, '') FROM processed_mail
             WHERE internet_message_id IN (SELECT value FROM json_each(?))",
        )?;
        let rows = stmt.query_map(params![serde_json::to_string(keys)?], |r| Ok((r.get(0)?, r.get(1)?)))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Forget the text of mail handled more than `older_than_days` ago
    /// (plan P7.6). The row stays: sender, subject and the jobs it produced
    /// are the record of what came in. Returns how many texts were cleared.
    pub fn purge_mail_text(&self, older_than_days: i64) -> Result<usize> {
        let conn = self.pool.get()?;
        let cutoff = timestamps::format(Utc::now() - Duration::days(older_than_days.max(1)));
        Ok(conn.execute(
            "UPDATE processed_mail SET body_text = NULL
             WHERE body_text IS NOT NULL AND COALESCE(received_at, processed_at) < ?",
            params![cutoff],
        )?)
    }

    // ==========================================
    // Audit Logging
    // ==========================================

    pub fn log_audit(&self, level: &str, category: &str, message: &str) -> Result<()> {
        let conn = self.pool.get()?;
        conn.execute(
            "INSERT INTO audit_logs (level, category, message, timestamp) VALUES (?, ?, ?, strftime('%Y-%m-%dT%H:%M:%fZ','now'))",
            params![level, category, message],
        )?;
        Ok(())
    }

    pub fn get_recent_audit_logs(&self, limit: usize) -> Result<Vec<AuditLog>> {
        let conn = self.pool.get()?;
        let mut stmt = conn.prepare("SELECT * FROM audit_logs ORDER BY id DESC LIMIT ?")?;
        let rows = stmt.query_map(params![limit as i64], |row| {
            Ok(AuditLog {
                id: row.get("id")?,
                level: row.get("level")?,
                category: row.get("category")?,
                message: row.get("message")?,
                timestamp: timestamps::parse_opt(row.get("timestamp").ok()),
            })
        })?;
        let mut list = Vec::new();
        for l in rows {
            list.push(l?);
        }
        Ok(list)
    }

    // ---- page evidence (P10.1) ----

    /// Note that the evidence file of a failed job was written.
    pub fn record_evidence(&self, job_id: i64, path: &str, bytes: i64) -> Result<()> {
        let conn = self.pool.get()?;
        conn.execute(
            "INSERT OR REPLACE INTO job_evidence (job_id, path, bytes, created_at) VALUES (?, ?, ?, ?)",
            params![job_id, path, bytes, timestamps::now_string()],
        )?;
        Ok(())
    }

    /// Every evidence row, oldest first.
    pub fn list_evidence(&self) -> Result<Vec<EvidenceRow>> {
        let conn = self.pool.get()?;
        let mut stmt = conn.prepare(
            "SELECT job_id, path, bytes, created_at FROM job_evidence ORDER BY created_at ASC, job_id ASC",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok(EvidenceRow {
                job_id: r.get(0)?,
                path: r.get(1)?,
                bytes: r.get(2)?,
                created_at: timestamps::parse_opt(r.get(3).ok()),
            })
        })?;
        let mut list = Vec::new();
        for row in rows {
            list.push(row?);
        }
        Ok(list)
    }

    pub fn delete_evidence(&self, job_id: i64) -> Result<()> {
        let conn = self.pool.get()?;
        conn.execute("DELETE FROM job_evidence WHERE job_id = ?", params![job_id])?;
        Ok(())
    }
}

/// What the held-output sweep does with one row (P10.5), decided from the
/// row, its job and the clock alone.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HeldSweep {
    Keep,
    /// Past its time, still waiting: the job goes to review.
    Expire,
    /// MCR (or a retry) moved the job on: the held file is no longer wanted.
    Supersede,
    /// The job is gone: the row goes too.
    Forget,
}

/// The sweep's decision for a held row. `job` is `None` when the job no
/// longer exists. A waiting row whose expiry does not parse is expired
/// rather than kept for ever.
pub fn held_sweep_action(
    decision: Option<&str>,
    job: Option<JobStatus>,
    expires_at: Option<chrono::DateTime<Utc>>,
    now: chrono::DateTime<Utc>,
) -> HeldSweep {
    let Some(job) = job else { return HeldSweep::Forget };
    match decision {
        None => match job {
            JobStatus::AwaitingApproval if expires_at.is_none_or(|t| t < now) => HeldSweep::Expire,
            // Running: the hold is being written right now.
            JobStatus::AwaitingApproval | JobStatus::Running => HeldSweep::Keep,
            _ => HeldSweep::Supersede,
        },
        Some("approved") => match job {
            JobStatus::Pending | JobStatus::Running => HeldSweep::Keep,
            _ => HeldSweep::Supersede,
        },
        Some(_) => HeldSweep::Keep,
    }
}

// ---- videos held for approval (P10.5) ----
impl Repository {
    fn held_from_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<HeldOutput> {
        Ok(HeldOutput {
            job_id: r.get("job_id")?,
            path: r.get("path")?,
            bytes: r.get("bytes")?,
            sha256: r.get("sha256")?,
            duration: r.get("duration")?,
            created_at: timestamps::parse_opt(r.get("created_at")?),
            expires_at: timestamps::parse_opt(r.get("expires_at")?),
            decision: r.get("decision")?,
            decided_by: r.get("decided_by")?,
            decided_at: timestamps::parse_opt(r.get("decided_at")?),
            reason: r.get("reason")?,
            delivered_path: r.get("delivered_path")?,
            why: r.get("why")?,
        })
    }

    /// Record the held file of a job this worker still leases. `false` when
    /// the lease is gone: nothing is written. Replaces an older row of the
    /// same job (a retried job holds again).
    pub fn hold_output(
        &self,
        job_id: i64,
        owner: &str,
        path: &str,
        bytes: i64,
        sha256: &str,
        duration: Option<f64>,
        expires_at: chrono::DateTime<Utc>,
    ) -> Result<bool> {
        let mut conn = self.pool.get()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let ours: Option<i64> = tx
            .query_row(
                "SELECT 1 FROM queue WHERE id = ? AND lease_owner = ? AND status = 'RUNNING'",
                params![job_id, owner],
                |r| r.get(0),
            )
            .optional()?;
        if ours.is_none() {
            return Ok(false);
        }
        tx.execute(
            "INSERT OR REPLACE INTO held_outputs
               (job_id, path, bytes, sha256, duration, created_at, expires_at)
             VALUES (?, ?, ?, ?, ?, ?, ?)",
            params![job_id, path, bytes, sha256, duration, timestamps::now_string(), timestamps::format(expires_at)],
        )?;
        // Nothing of this run was delivered, whatever an earlier run left:
        // a stale file_path must never pass for a delivery.
        tx.execute(
            "UPDATE queue SET file_path = NULL, delivered_at = NULL WHERE id = ?",
            params![job_id],
        )?;
        tx.commit()?;
        Ok(true)
    }

    /// The held row of a job, whatever its decision.
    pub fn get_held(&self, job_id: i64) -> Result<Option<HeldOutput>> {
        let conn = self.pool.get()?;
        Ok(conn
            .query_row("SELECT * FROM held_outputs WHERE job_id = ?", params![job_id], Self::held_from_row)
            .optional()?)
    }

    /// The held row while nobody has decided on it.
    pub fn waiting_held(&self, job_id: i64) -> Result<Option<HeldOutput>> {
        Ok(self.get_held(job_id)?.filter(|h| h.decision.is_none()))
    }

    /// The held row once MCR approved it and it is not yet delivered.
    pub fn approved_held(&self, job_id: i64) -> Result<Option<HeldOutput>> {
        Ok(self.get_held(job_id)?.filter(|h| h.decision.as_deref() == Some("approved")))
    }

    /// Bytes held for approval or approved-and-not-yet-delivered, other than
    /// job `except`'s own (which a new hold replaces).
    pub fn held_bytes_in_use(&self, except: i64) -> Result<u64> {
        let conn = self.pool.get()?;
        let n: i64 = conn.query_row(
            "SELECT COALESCE(SUM(bytes), 0) FROM held_outputs
             WHERE job_id != ? AND (decision IS NULL OR decision = 'approved')",
            params![except],
            |r| r.get(0),
        )?;
        Ok(n.max(0) as u64)
    }

    /// Right after the approved file was copied: the job's `file_path` and
    /// the row's `delivered_path` are written together, owner-checked. A
    /// restart that finds both equal knows this file was delivered and
    /// copies nothing again. `false` when the lease is gone (nothing written).
    pub fn record_held_delivery(&self, job_id: i64, owner: &str, path: &str, duration: f64) -> Result<bool> {
        let mut conn = self.pool.get()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        // The `delivering_to` marker stays until `finish_held_delivery`: a crash between
        // this write and that finish must still be recognised as delivered (P1.22).
        let n = tx.execute(
            "UPDATE queue SET file_path = ?, duration_secs = ?, updated_at = ?,
                    delivering_recorded = CASE WHEN delivering_to = ? THEN 1 ELSE delivering_recorded END,
                    delivery_wait = 0, ready_path = NULL, ready_bytes = NULL, ready_sha256 = NULL, ready_at = NULL
             WHERE id = ? AND lease_owner = ? AND status = 'RUNNING'",
            params![path, duration, timestamps::now_string(), path, job_id, owner],
        )?;
        if n != 1 {
            return Ok(false);
        }
        tx.execute(
            "UPDATE held_outputs SET delivered_path = ? WHERE job_id = ? AND decision = 'approved'",
            params![path, job_id],
        )?;
        tx.commit()?;
        Ok(true)
    }

    /// The end of an approved delivery, in one transaction: the job is
    /// COMPLETED with the file the copy recorded, and the held row is
    /// `delivered`. Refused (`false`, nothing written) when the lease is gone
    /// or the job's `file_path` is not the one this approved file was
    /// delivered to.
    pub fn finish_held_delivery(&self, job_id: i64, owner: &str) -> Result<bool> {
        let mut conn = self.pool.get()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let now = timestamps::now_string();
        let close = stage_timings_for(
            &tx,
            "id = ? AND lease_owner = ? AND status = 'RUNNING'",
            params![job_id, owner],
            Utc::now(),
        )?;
        let timings = StageClose::json(&close);
        let n = tx.execute(
            r#"
            UPDATE queue
            SET status = 'COMPLETED', stage = 'DONE', lease_owner = NULL, lease_expires_at = NULL,
                error_code = NULL, error_message = NULL, progress = 100.0,
                completed_at = ?, delivered_at = ?, updated_at = ?,
                delivering_to = NULL, delivering_bytes = NULL,
                delivery_wait = 0, ready_path = NULL, ready_bytes = NULL, ready_sha256 = NULL, ready_at = NULL,
                stage_timings_json = COALESCE(?, stage_timings_json)
            WHERE id = ? AND lease_owner = ? AND status = 'RUNNING'
              AND file_path IS NOT NULL AND file_path != ''
              AND file_path = (SELECT delivered_path FROM held_outputs
                               WHERE job_id = queue.id AND decision = 'approved')
            "#,
            params![now, now, now, timings, job_id, owner],
        )?;
        if n != 1 {
            return Ok(false);
        }
        tx.execute(
            "UPDATE held_outputs SET decision = 'delivered', decided_at = ? WHERE job_id = ? AND decision = 'approved'",
            params![now, job_id],
        )?;
        tx.execute(
            "INSERT INTO job_events (job_id, at, stage, level, message) VALUES (?, ?, NULL, 'INFO', 'Finished as COMPLETED')",
            params![job_id, now],
        )?;
        // The lease guard makes this once per ending, as in `finish_at`.
        record_outcome_best_effort(&tx, job_id, "delivered", &now, false);
        tx.commit()?;
        StageClose::observe(&close);
        count_finished(JobStatus::Completed);
        if let Some(bus) = &self.events {
            bus.job(job_id, "COMPLETED", Some("DONE"), Some(100.0));
        }
        Ok(true)
    }

    /// Set the decision of an approved row (`delivered`, once its file is in
    /// the watchfolder). `false` when the row was not approved.
    pub fn mark_held(&self, job_id: i64, decision: &str) -> Result<bool> {
        let conn = self.pool.get()?;
        let n = conn.execute(
            "UPDATE held_outputs SET decision = ?, decided_at = ?
             WHERE job_id = ? AND decision = 'approved'",
            params![decision, timestamps::now_string(), job_id],
        )?;
        Ok(n == 1)
    }

    /// MCR approves the held file with this SHA-256: the job goes back to
    /// PENDING and the worker that leases it delivers exactly that file.
    /// One transaction; `false` (nothing changed) when the job is not
    /// waiting, the file is not the one named, or it was decided already.
    pub fn approve_held(&self, job_id: i64, sha256: &str, by: &str) -> Result<bool> {
        let mut conn = self.pool.get()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let now = timestamps::now_string();
        let held = tx.execute(
            "UPDATE held_outputs SET decision = 'approved', decided_by = ?, decided_at = ?
             WHERE job_id = ? AND decision IS NULL AND sha256 = ?",
            params![by, now, job_id, sha256],
        )?;
        let queued = tx.execute(
            r#"
            UPDATE queue
            SET status = 'PENDING', stage = 'QUEUED', url_normalized = omni_normalize(url), progress = 0.0, speed = '0 Mbps', eta = '--:--',
                attempts = 0, error_message = NULL, error_code = NULL, not_before = NULL,
                lease_owner = NULL, lease_expires_at = NULL, stage_started_at = NULL,
                completed_at = NULL, cleared_at = NULL, file_path = NULL, delivered_at = NULL,
                human_touched = 1, touch_reason = COALESCE(touch_reason, 'approve'),
                retry_from = ?, updated_at = ?
            WHERE id = ? AND status = 'AWAITING_APPROVAL'
            "#,
            params![now, now, job_id],
        )?;
        if held != 1 || queued != 1 {
            return Ok(false);
        }
        // A player hold (P21.6e) teaches its host, never a stale repair attempt of the job.
        if !learn_player(&tx, job_id, true, &now)? {
            note_mcr_decision(&tx, job_id, "approved", None, Learn::Approved, chrono::Utc::now())?;
        }
        tx.execute(
            "INSERT INTO job_events (job_id, at, stage, level, message) VALUES (?, ?, NULL, 'INFO', ?)",
            params![job_id, now, format!("Approved by {by}; delivering the held file")],
        )?;
        tx.commit()?;
        Ok(true)
    }

    /// MCR rejects the held file: the job goes to review with
    /// REJECTED_BY_MCR and `message`. One transaction; `false` when the job
    /// is not waiting.
    pub fn reject_held(&self, job_id: i64, reason: &str, message: &str, by: &str) -> Result<bool> {
        let mut conn = self.pool.get()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let now = timestamps::now_string();
        let held = tx.execute(
            "UPDATE held_outputs SET decision = 'rejected', decided_by = ?, decided_at = ?, reason = ?
             WHERE job_id = ? AND decision IS NULL",
            params![by, now, reason, job_id],
        )?;
        let queued = tx.execute(
            r#"
            UPDATE queue
            SET status = 'REQUIRES_REVIEW', error_code = 'REJECTED_BY_MCR', error_message = ?,
                clip_state = NULL, clip_in_ms = NULL, clip_out_ms = NULL, clip_source = NULL, source_secs = NULL,
                first_error_code = COALESCE(first_error_code, 'REJECTED_BY_MCR'),
                human_touched = 1, touch_reason = COALESCE(touch_reason, 'reject'),
                lease_owner = NULL, lease_expires_at = NULL, not_before = NULL,
                completed_at = ?, cleared_at = NULL, updated_at = ?
            WHERE id = ? AND status = 'AWAITING_APPROVAL'
            "#,
            params![message, now, now, job_id],
        )?;
        if held != 1 || queued != 1 {
            return Ok(false);
        }
        // Any reason untrusts a player (P21.6e).
        if !learn_player(&tx, job_id, false, &now)? {
            note_mcr_decision(&tx, job_id, "rejected", Some(reason), if reason == "wrong_video" { Learn::WrongVideo } else { Learn::Nothing }, chrono::Utc::now())?;
        }
        tx.execute(
            "INSERT INTO job_events (job_id, at, stage, level, message) VALUES (?, ?, NULL, 'WARN', ?)",
            params![job_id, now, format!("Rejected by {by} ({reason}): {message}")],
        )?;
        tx.commit()?;
        count_finished(JobStatus::RequiresReview);
        Ok(true)
    }

    /// A waiting hold past its time: the job goes to review with
    /// APPROVAL_EXPIRED. `false` when it was decided in the meantime.
    pub fn expire_held(&self, job_id: i64, now: chrono::DateTime<Utc>) -> Result<bool> {
        let mut conn = self.pool.get()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let at = timestamps::format(now);
        let held = tx.execute(
            "UPDATE held_outputs SET decision = 'expired', decided_at = ?
             WHERE job_id = ? AND decision IS NULL",
            params![at, job_id],
        )?;
        let queued = tx.execute(
            r#"
            UPDATE queue
            SET status = 'REQUIRES_REVIEW', error_code = 'APPROVAL_EXPIRED',
                first_error_code = COALESCE(first_error_code, 'APPROVAL_EXPIRED'),
                error_message = 'Nobody approved the video in time; the held file was deleted',
                lease_owner = NULL, lease_expires_at = NULL, not_before = NULL,
                completed_at = ?, cleared_at = NULL, updated_at = ?
            WHERE id = ? AND status = 'AWAITING_APPROVAL'
            "#,
            params![at, at, job_id],
        )?;
        if held != 1 || queued != 1 {
            return Ok(false);
        }
        note_mcr_decision(&tx, job_id, "expired", None, Learn::Nothing, now)?;
        tx.execute(
            "INSERT INTO job_events (job_id, at, stage, level, message) VALUES (?, ?, NULL, 'WARN', ?)",
            params![job_id, at, "Nobody approved the held video in time; it was deleted"],
        )?;
        tx.commit()?;
        count_finished(JobStatus::RequiresReview);
        Ok(true)
    }

    /// MCR's «Επόμενη επιλογή» (P10.13): the held video is called the wrong
    /// one (everything `reject_held(.., "wrong_video", ..)` does: the decision,
    /// the recipe's rejection, the skip) and the job goes back to PENDING with a
    /// new `next` repair attempt that names the next verified candidate of the
    /// same run. The worker that leases it downloads that one, held again; nothing
    /// is searched again. One transaction. `None` (nothing changed): the job is
    /// not waiting, the file is not the one named, or no candidate is left.
    /// Otherwise the place of the chosen candidate in the attempt's list.
    pub fn next_candidate(&self, job_id: i64, sha256: &str, by: &str, now: chrono::DateTime<Utc>) -> Result<Option<usize>> {
        let mut conn = self.pool.get()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let waiting: Option<i64> = tx
            .query_row(
                "SELECT 1 FROM held_outputs h JOIN queue q ON q.id = h.job_id
                 WHERE h.job_id = ? AND h.decision IS NULL AND h.sha256 = ? AND q.status = 'AWAITING_APPROVAL'",
                params![job_id, sha256],
                |r| r.get(0),
            )
            .optional()?;
        if waiting.is_none() {
            return Ok(None);
        }
        let Some(hold) = open_hold(&tx, job_id)? else { return Ok(None) };
        let Some(domain) = hold.domain.clone() else { return Ok(None) };
        let mut excluded = rejected_urls_in(&tx, job_id)?;
        excluded.extend(hold.held_url.clone());
        let skips = skips_of(&tx, &domain, now)?;
        let Some(&index) = next_options(hold.candidates_json.as_deref(), hold.next_index, &excluded, &skips).first() else {
            return Ok(None);
        };
        let at = timestamps::format(now);
        let held = tx.execute(
            "UPDATE held_outputs SET decision = 'rejected', decided_by = ?, decided_at = ?, reason = 'wrong_video'
             WHERE job_id = ? AND decision IS NULL",
            params![by, at, job_id],
        )?;
        // Back to the queue like a retry, but the history of the run stays.
        let queued = tx.execute(
            r#"
            UPDATE queue
            SET status = 'PENDING', stage = 'QUEUED', url_normalized = omni_normalize(url), progress = 0.0, speed = '0 Mbps', eta = '--:--',
                -- A choice made for a long video was for the file it was made of (P23.3).
                clip_state = NULL, clip_in_ms = NULL, clip_out_ms = NULL, clip_source = NULL, source_secs = NULL,
                attempts = 0, error_message = NULL, error_code = NULL, not_before = NULL,
                lease_owner = NULL, lease_expires_at = NULL, stage_started_at = NULL,
                completed_at = NULL, cleared_at = NULL, file_path = NULL, delivered_at = NULL,
                human_touched = 1, touch_reason = COALESCE(touch_reason, 'next'),
                retry_from = ?, updated_at = ?
            WHERE id = ? AND status = 'AWAITING_APPROVAL'
            "#,
            params![at, at, job_id],
        )?;
        if held != 1 || queued != 1 {
            return Ok(None);
        }
        // A player hold (P21.6e2): «next» is a rejection of the player; the
        // repair ladder's notes are left alone, as in `reject_held`.
        if !learn_player(&tx, job_id, false, &at)? {
            note_mcr_decision(&tx, job_id, "rejected", Some("wrong_video"), Learn::WrongVideo, now)?;
        }
        tx.execute(
            "INSERT INTO repair_attempts (job_id, started_at, mode, rung, candidates_json, next_index, domain)
             VALUES (?, ?, 'hold', 'next', ?, ?, ?)",
            params![job_id, at, hold.candidates_json, index as i64, domain],
        )?;
        tx.execute(
            "INSERT INTO job_events (job_id, at, stage, level, message) VALUES (?, ?, NULL, 'WARN', ?)",
            params![job_id, at, format!("Rejected by {by} (wrong video); trying the next verified candidate")],
        )?;
        tx.commit()?;
        Ok(Some(index))
    }

    /// MCR's «Λάθος βίντεο» on a video that was delivered without approval
    /// (P10.16a): the recipe that found it is rejected on that site (trust gone,
    /// recipe suspended there, steps barred) and the address is skipped for 30
    /// days, exactly as for a held video, plus a job event. Never touches the
    /// watchfolder. The attempt's `mcr_decision` makes it once-only. One transaction.
    ///
    /// When an unnamed player gave the video (P28.2: `auto_player_host`, which a run
    /// that delivers a repaired video never leaves set), its host learns the
    /// rejection instead, once: its next videos wait for MCR.
    pub fn wrong_video_after_auto_delivery(&self, job_id: i64, by: &str, now: chrono::DateTime<Utc>) -> Result<WrongVideoOutcome> {
        let mut conn = self.pool.get()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let player: Option<(String, bool)> = tx
            .query_row(
                "SELECT auto_player_host, auto_player_wrong = 1 FROM queue
                 WHERE id = ? AND status = 'COMPLETED' AND auto_player_host IS NOT NULL",
                params![job_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        if let Some((host, pressed)) = player {
            if pressed {
                return Ok(WrongVideoOutcome::AlreadyDone);
            }
            let at = timestamps::format(now);
            tx.execute("UPDATE queue SET auto_player_wrong = 1 WHERE id = ?", params![job_id])?;
            learn_player_host(&tx, job_id, &host, false, &at)?;
            touch_wrong_video(&tx, job_id)?;
            tx.execute(
                "INSERT INTO job_events (job_id, at, stage, level, message) VALUES (?, ?, NULL, 'WARN', ?)",
                params![job_id, at, format!("Λάθος βίντεο (από {by}): τα επόμενα βίντεο αυτού του player περιμένουν έγκριση· το αρχείο είναι ήδη στον φάκελο παράδοσης")],
            )?;
            tx.commit()?;
            return Ok(WrongVideoOutcome::Recorded);
        }
        type Attempt = Option<(i64, Option<i64>, Option<String>, Option<String>, Option<String>, Option<String>, Option<String>)>;
        let attempt: Attempt = tx
            .query_row(
                "SELECT id, recipe_id, recipe_hash, domain, held_url, outcome, mcr_decision FROM repair_attempts
                 WHERE job_id = ? ORDER BY id DESC LIMIT 1",
                params![job_id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?)),
            )
            .optional()?;
        let Some((id, recipe_id, recipe_hash, domain, held_url, outcome, decision)) = attempt else {
            return Ok(WrongVideoOutcome::NotAutoDelivered);
        };
        // 'auto_delivering' (written before the pipeline ran) counts once the job is COMPLETED.
        let delivered = match outcome.as_deref() {
            Some("auto_delivered") => true,
            Some("auto_delivering") => tx
                .query_row("SELECT status = 'COMPLETED' FROM queue WHERE id = ?", params![job_id], |r| r.get::<_, bool>(0))
                .optional()?
                .unwrap_or(false),
            _ => false,
        };
        if !delivered || decision.as_deref() == Some("superseded") {
            return Ok(WrongVideoOutcome::NotAutoDelivered);
        }
        if decision.is_some() {
            return Ok(WrongVideoOutcome::AlreadyDone);
        }
        tx.execute(
            "UPDATE repair_attempts SET mcr_decision = 'rejected', mcr_reason = 'wrong_video' WHERE id = ?",
            params![id],
        )?;
        touch_wrong_video(&tx, job_id)?;
        if let Some(domain) = domain.as_deref() {
            recipe_sql::record_rejection(&tx, recipe_hash.as_deref(), domain, now)?;
        }
        if let (Some(recipe_id), Some(domain)) = (recipe_id, domain.as_deref()) {
            recipe_sql::learn_from_mcr(&tx, recipe_id, recipe_hash.as_deref(), domain, false, now)?;
            if let Some(pattern) = held_url.as_deref().and_then(crate::urlnorm::skip_pattern) {
                write_skip(&tx, domain, &pattern, now)?;
            }
        }
        tx.execute(
            "INSERT INTO job_events (job_id, at, stage, level, message) VALUES (?, ?, NULL, 'WARN', ?)",
            params![
                job_id,
                timestamps::format(now),
                format!("Λάθος βίντεο (από {by}): η συνταγή χάνει την εμπιστοσύνη της στο site· το αρχείο είναι ήδη στον φάκελο παράδοσης")
            ],
        )?;
        tx.commit()?;
        Ok(WrongVideoOutcome::Recorded)
    }

    /// How many verified candidates MCR could still ask for after the held one
    /// of this job (the count behind «Επόμενη επιλογή (n)»).
    #[cfg(any(test, feature = "test-support"))]
    pub fn next_left(&self, job_id: i64, now: chrono::DateTime<Utc>) -> Result<usize> {
        let Some(hold) = self.latest_held_attempt(job_id)? else { return Ok(0) };
        self.next_left_of(&hold, now)
    }

    /// [`Self::next_left`] for the job's latest held attempt `hold`, already
    /// read (P14.6: the desk's page has it from [`Self::desk_extras`]).
    pub fn next_left_of(&self, hold: &RepairAttempt, now: chrono::DateTime<Utc>) -> Result<usize> {
        let job_id = hold.job_id;
        let Some(domain) = hold.domain.as_deref() else { return Ok(0) };
        let mut excluded = self.rejected_held_urls(job_id)?;
        excluded.extend(hold.held_url.clone());
        let skips = self.repair_skip_patterns(domain, now)?;
        Ok(next_options(hold.candidates_json.as_deref(), hold.next_index, &excluded, &skips).len())
    }

    /// The wrong-video patterns MCR set for `domain` that still hold at `now`.
    pub fn repair_skip_patterns(&self, domain: &str, now: chrono::DateTime<Utc>) -> Result<Vec<String>> {
        let conn = self.pool.get()?;
        skips_of(&conn, domain, now)
    }

    /// Retention: skips that ran out before `now`.
    pub fn purge_repair_skips(&self, now: chrono::DateTime<Utc>) -> Result<usize> {
        let conn = self.pool.get()?;
        Ok(conn.execute("DELETE FROM repair_skips WHERE until <= ?", params![timestamps::format(now)])?)
    }

    /// One overnight self-heal run on a broken site (P10.14), kept 30 days and
    /// at most [`SELFHEAL_MAX_ROWS`] rows (the oldest go first). Hosts and a
    /// recipe hash only: no page address ever lands here.
    pub fn record_selfheal(
        &self,
        domain: &str,
        outcome: &str,
        recipe_hash: Option<&str>,
        origin: Option<&str>,
        pages: usize,
        detail: Option<&str>,
        now: chrono::DateTime<Utc>,
    ) -> Result<()> {
        let mut conn = self.pool.get()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        tx.execute(
            "INSERT INTO selfheal_reports (domain, at, outcome, recipe_hash, origin, pages, detail)
             VALUES (?, ?, ?, ?, ?, ?, ?)",
            params![domain.trim().to_lowercase(), timestamps::format(now), outcome, recipe_hash, origin, pages as i64, detail],
        )?;
        tx.execute(
            "DELETE FROM selfheal_reports WHERE id NOT IN (SELECT id FROM selfheal_reports ORDER BY id DESC LIMIT ?)",
            params![SELFHEAL_MAX_ROWS],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// The self-heal runs since `since`, newest first.
    pub fn selfheal_since(&self, since: chrono::DateTime<Utc>) -> Result<Vec<SelfhealReport>> {
        let conn = self.pool.get()?;
        let mut stmt = conn.prepare(
            "SELECT id, domain, at, outcome, recipe_hash, origin, pages, detail FROM selfheal_reports
             WHERE at >= ? ORDER BY at DESC, id DESC",
        )?;
        let rows = stmt
            .query_map(params![timestamps::format(since)], |r| {
                Ok(SelfhealReport {
                    id: r.get(0)?,
                    domain: r.get(1)?,
                    at: timestamps::parse(&r.get::<_, String>(2)?),
                    outcome: r.get(3)?,
                    recipe_hash: r.get(4)?,
                    origin: r.get(5)?,
                    pages: r.get(6)?,
                    detail: r.get(7)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    /// Retention: self-heal runs older than 30 days.
    pub fn purge_selfheal(&self, now: chrono::DateTime<Utc>) -> Result<usize> {
        let conn = self.pool.get()?;
        let cutoff = timestamps::format(now - Duration::days(SELFHEAL_KEEP_DAYS));
        Ok(conn.execute("DELETE FROM selfheal_reports WHERE at < ?", params![cutoff])?)
    }

    /// Scheduled retention (P1.21): finished jobs 90 days after they finished,
    /// audit entries 365 days, handled-mail records 90 days, mail folder numbers 90 days
    /// after their mail day (P21.1), expired sessions.
    ///
    /// Jobs are removed in batches of `RETENTION_BATCH`, one immediate
    /// transaction each. Their events and repair attempts go by CASCADE; the
    /// evidence row (no FK) and the held-video record go in the same transaction,
    /// and the evidence sweep removes the file once its job is gone. A job whose
    /// held video still waits or is approved is never touched; a decided
    /// held record whose job is already gone is removed by the `held` part. The
    /// parts are independent: one failing is recorded
    /// in `errors` and the others still run. When anything was removed one audit
    /// row says so, written last. The audit purge never deletes the newest entry,
    /// so the table is never left empty (`ensure_default_admin` reads it) even if
    /// that row cannot be written.
    pub fn purge_old_records(&self, now: chrono::DateTime<Utc>) -> Result<RetentionCounts> {
        let mut counts = RetentionCounts::default();
        let job_cutoff = timestamps::format(now - Duration::days(JOB_KEEP_DAYS));
        let mut errors: Vec<String> = Vec::new();
        let mut note = |part: &str, r: Result<()>| {
            if let Err(e) = r {
                errors.push(format!("{part}: {e:#}"));
            }
        };
        note("jobs", self.purge_old_jobs(&job_cutoff, &mut counts));
        note("held", self.delete_batches_of(PURGE_ORPHAN_HELD_SQL, &mut counts.held));
        note(
            "audit",
            self.delete_in_batches(PURGE_AUDIT_SQL, &timestamps::format(now - Duration::days(AUDIT_KEEP_DAYS)), &mut counts.audit),
        );
        note(
            "mail",
            self.delete_in_batches(PURGE_MAIL_SQL, &timestamps::format(now - Duration::days(MAIL_KEEP_DAYS)), &mut counts.mail),
        );
        note(
            "mail folders",
            self.delete_in_batches(
                PURGE_MAIL_FOLDERS_SQL,
                &(now.with_timezone(&chrono::Local).date_naive() - Duration::days(MAIL_FOLDER_KEEP_DAYS))
                    .format("%Y-%m-%d")
                    .to_string(),
                &mut counts.mail_folders,
            ),
        );
        let dismissal_cutoff = timestamps::format(now - Duration::days(AUDIT_KEEP_DAYS));
        note("mail dismissals", self.delete_in_batches(PURGE_DISMISSALS_SQL, &dismissal_cutoff, &mut counts.dismissals));
        note("declined suggestions", self.delete_in_batches(PURGE_DECLINES_SQL, &dismissal_cutoff, &mut counts.dismissals));
        note("sessions", self.purge_expired_sessions().map(|n| counts.sessions = n));
        note(
            "outcomes",
            self.delete_in_batches(
                PURGE_OUTCOMES_SQL,
                &timestamps::format(now - Duration::days(OUTCOME_KEEP_DAYS)),
                &mut counts.outcomes,
            ),
        );
        counts.errors = errors;
        if counts.total() > 0 {
            // A failed audit row is one more part failure: the counts of what
            // was removed must still reach the caller's log.
            if let Err(e) = self.log_audit(
                "INFO",
                "retention",
                &format!(
                    "Retention removed {} job(s) with {} timeline row(s) and {} evidence record(s), {} held record(s), {} audit entr(ies), {} mail record(s), {} mail folder number(s), {} expired session(s), {} outcome row(s), {} mail dismissal(s){}",
                    counts.jobs, counts.job_events, counts.evidence, counts.held, counts.audit, counts.mail, counts.mail_folders, counts.sessions, counts.outcomes, counts.dismissals,
                    if counts.errors.is_empty() { String::new() } else { format!("; {} part(s) failed", counts.errors.len()) }
                ),
            ) {
                counts.errors.push(format!("audit row: {e:#}"));
            }
        }
        Ok(counts)
    }

    /// The jobs part of `purge_old_records`; adds to `counts` batch by batch.
    fn purge_old_jobs(&self, cutoff: &str, counts: &mut RetentionCounts) -> Result<()> {
        self.purge_jobs_in_batches(PURGE_JOB_IDS_SQL, cutoff, RETENTION_BATCH, counts)
    }

    /// Delete the jobs `select_sql` (?1 = cutoff, ?2 = batch) picks, with their
    /// evidence and held rows, one immediate transaction per batch, until a
    /// batch comes up short; adds to `counts` after each batch.
    fn purge_jobs_in_batches(&self, select_sql: &str, cutoff: &str, batch: i64, counts: &mut RetentionCounts) -> Result<()> {
        loop {
            let mut conn = self.pool.get()?;
            // Immediate: a heartbeat committing between the select and the delete
            // would otherwise fail a deferred transaction with SQLITE_BUSY_SNAPSHOT.
            let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
            let ids: Vec<i64> = {
                let mut stmt = tx.prepare(select_sql)?;
                let rows = stmt.query_map(params![cutoff, batch], |r| r.get(0))?;
                rows.collect::<rusqlite::Result<Vec<_>>>()?
            };
            if ids.is_empty() {
                return Ok(());
            }
            let json = serde_json::to_string(&ids)?;
            let events = tx.query_row(
                "SELECT COUNT(*) FROM job_events WHERE job_id IN (SELECT value FROM json_each(?))",
                params![json],
                |r| r.get::<_, i64>(0),
            )? as usize;
            let evidence = tx.execute(
                "DELETE FROM job_evidence WHERE job_id IN (SELECT value FROM json_each(?))",
                params![json],
            )?;
            let held = tx.execute(
                "DELETE FROM held_outputs WHERE job_id IN (SELECT value FROM json_each(?))",
                params![json],
            )?;
            let jobs = tx.execute(
                "DELETE FROM queue WHERE id IN (SELECT value FROM json_each(?))",
                params![json],
            )?;
            tx.commit()?;
            counts.job_events += events;
            counts.evidence += evidence;
            counts.held += held;
            counts.jobs += jobs;
            if (ids.len() as i64) < batch {
                return Ok(());
            }
        }
    }

    /// Run a `?1 = cutoff, ?2 = batch` delete until a batch comes up short,
    /// adding to `total` after each batch so a later failure keeps the count.
    fn delete_in_batches(&self, sql: &str, cutoff: &str, total: &mut usize) -> Result<()> {
        let conn = self.pool.get()?;
        loop {
            let n = conn.execute(sql, params![cutoff, RETENTION_BATCH])?;
            *total += n;
            if (n as i64) < RETENTION_BATCH {
                return Ok(());
            }
        }
    }

    /// Run a `?1 = batch` delete until a batch comes up short, adding to
    /// `total` after each batch so a later failure keeps the count.
    fn delete_batches_of(&self, sql: &str, total: &mut usize) -> Result<()> {
        let conn = self.pool.get()?;
        loop {
            let n = conn.execute(sql, params![RETENTION_BATCH])?;
            *total += n;
            if (n as i64) < RETENTION_BATCH {
                return Ok(());
            }
        }
    }

    /// Debug builds only, for `dev-seed-repair`: what MCR decided about an
    /// attempt and the article-picture distance the card measured.
    #[cfg(debug_assertions)]
    pub fn dev_decide_attempt(&self, attempt_id: i64, decision: Option<&str>, image_distance: Option<i64>) -> Result<()> {
        let conn = self.pool.get()?;
        conn.execute(
            "UPDATE repair_attempts SET mcr_decision = ?, image_distance = ? WHERE id = ?",
            params![decision, image_distance, attempt_id],
        )?;
        Ok(())
    }

    /// Debug builds only, for `dev-seed-load` (P17.30): age and settle jobs that
    /// `enqueue` already made ("Jobs are created only via `Repository::enqueue`";
    /// this creates none). One transaction per 500 rows.
    #[cfg(debug_assertions)]
    pub fn dev_settle_seeded(&self, rows: &[SeedRow]) -> Result<()> {
        let mut conn = self.pool.get()?;
        for chunk in rows.chunks(500) {
            let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
            {
                let mut stmt = tx.prepare(
                    "UPDATE queue SET status = ?, stage = ?, progress = ?, error_code = ?,
                        created_at = ?, updated_at = ?, completed_at = ?, delivered_at = ?, cleared_at = ?,
                        file_path = ?, stage_timings_json = ?, compliance_json = ?, candidates_json = ?,
                        submitted_by_user_id = ?, not_before = ?, lease_owner = ?, lease_expires_at = ?
                     WHERE id = ?",
                )?;
                for r in chunk {
                    let delivered_at = r.file_path.as_ref().and(r.completed_at);
                    stmt.execute(params![
                        r.status.as_str(),
                        r.stage.as_str(),
                        r.progress,
                        r.error_code,
                        timestamps::format(r.created_at),
                        timestamps::format(r.updated_at),
                        r.completed_at.map(timestamps::format),
                        delivered_at.map(timestamps::format),
                        r.cleared_at.map(timestamps::format),
                        r.file_path,
                        r.stage_timings_json,
                        r.compliance_json,
                        r.candidates_json,
                        r.submitted_by_user_id,
                        r.not_before.map(timestamps::format),
                        r.lease_owner,
                        r.lease_expires_at.map(timestamps::format),
                        r.id,
                    ])?;
                }
            }
            tx.commit()?;
        }
        Ok(())
    }

    /// Debug builds only, for `dev-seed-load` (P17.30): held-video records of
    /// seeded jobs, with the columns migration 18 defines.
    #[cfg(debug_assertions)]
    pub fn dev_seed_held(&self, rows: &[SeedHeld]) -> Result<()> {
        let mut conn = self.pool.get()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        {
            let mut stmt = tx.prepare(
                "INSERT OR REPLACE INTO held_outputs
                   (job_id, path, bytes, sha256, duration, created_at, expires_at, decision, decided_by, decided_at, reason, delivered_path)
                 VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
            )?;
            for h in rows {
                stmt.execute(params![
                    h.job_id,
                    h.path,
                    h.bytes,
                    h.sha256,
                    h.duration,
                    timestamps::format(h.created_at),
                    timestamps::format(h.expires_at),
                    h.decision,
                    h.decided_by,
                    h.decided_at.map(timestamps::format),
                    h.reason,
                    h.delivered_path,
                ])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    /// Debug builds only, for `dev-seed-load`'s report (P17.30): SQLite's plan
    /// of `sql`, one line per step. `sql` is a constant of this crate, never input.
    #[cfg(debug_assertions)]
    pub fn dev_explain(&self, sql: &str, params: &[String]) -> Result<Vec<String>> {
        let conn = self.pool.get()?;
        let mut stmt = conn.prepare(&format!("EXPLAIN QUERY PLAN {sql}"))?;
        let rows = stmt
            .query_map(rusqlite::params_from_iter(params.iter()), |r| r.get::<_, String>(3))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    /// Debug builds only, for `dev-seed-load`'s report (P17.30): how many ids
    /// `sql` returns and how long that took. `sql` is a constant, never input.
    #[cfg(debug_assertions)]
    pub fn dev_time_ids(&self, sql: &str) -> Result<(usize, std::time::Duration)> {
        let conn = self.pool.get()?;
        let start = std::time::Instant::now();
        let mut stmt = conn.prepare(sql)?;
        let ids = stmt.query_map([], |r| r.get::<_, i64>(0))?.collect::<rusqlite::Result<Vec<_>>>()?;
        Ok((ids.len(), start.elapsed()))
    }

    /// Every site the daemon keeps health for, the broken first, with its
    /// canaries (P10.15a). An LLM breaker that has run out is not reported.
    pub fn list_sites(&self, now: chrono::DateTime<Utc>) -> Result<Vec<SiteListRow>> {
        let conn = self.pool.get()?;
        let mut stmt = conn.prepare(
            "SELECT s.domain, s.recent, s.consecutive_fail, s.last_ok_at, s.last_fail_at, s.last_code,
                    s.state, s.state_since, s.llm_breaker_until,
                    (SELECT COUNT(*) FROM site_canaries c WHERE c.domain = s.domain
                        AND (COALESCE(c.last_ok, -1) <> 0 OR COALESCE(c.last_detail, '') <> ?1)),
                    (SELECT COUNT(*) FROM site_canaries c WHERE c.domain = s.domain AND c.last_ok = 1),
                    (SELECT MAX(c.last_checked_at) FROM site_canaries c WHERE c.domain = s.domain)
             FROM site_stats s
             ORDER BY CASE s.state WHEN 'broken' THEN 0 WHEN 'degraded' THEN 1 ELSE 2 END, s.domain",
        )?;
        let rows = stmt
            .query_map(params![crate::models::CANARY_GONE], |r| {
                let mut site = site_from_row(r)?;
                site.llm_breaker_until = site.llm_breaker_until.filter(|t| *t > now);
                Ok(SiteListRow {
                    site,
                    canaries: r.get::<_, i64>(9)?.max(0) as usize,
                    canaries_ok: r.get::<_, i64>(10)?.max(0) as usize,
                    canary_checked_at: timestamps::parse_opt(r.get::<_, Option<String>>(11)?),
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    /// What the repair ladder in shadow mode would have fixed since `since`
    /// (P11.9): its runs, the ones that verified a video it would have used,
    /// per site, and the latest such jobs (at most 10). Sites only, never an
    /// address.
    pub fn shadow_summary(&self, since: chrono::DateTime<Utc>) -> Result<ShadowSummary> {
        let conn = self.pool.get()?;
        let since = timestamps::format(since);
        let mut stmt = conn.prepare(
            "SELECT COALESCE(domain, ''), COUNT(*), COALESCE(SUM(outcome = 'shadow_found'), 0),
                    COUNT(DISTINCT CASE WHEN outcome = 'shadow_found' THEN job_id END)
               FROM repair_attempts
              WHERE mode = 'shadow' AND started_at >= ?
              GROUP BY COALESCE(domain, '')
              ORDER BY 3 DESC, 1",
        )?;
        let sites = stmt
            .query_map(params![since], |r| {
                Ok(ShadowSite { domain: r.get(0)?, runs: r.get(1)?, would_fix: r.get(2)?, jobs: r.get(3)? })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let jobs: i64 = conn.query_row(
            "SELECT COUNT(DISTINCT job_id) FROM repair_attempts
              WHERE mode = 'shadow' AND outcome = 'shadow_found' AND started_at >= ?",
            params![since],
            |r| r.get(0),
        )?;
        let mut stmt = conn.prepare(
            "SELECT a.job_id, q.slug, COALESCE(a.domain, ''), a.started_at, q.status
               FROM repair_attempts a JOIN queue q ON q.id = a.job_id
              WHERE a.mode = 'shadow' AND a.outcome = 'shadow_found' AND a.started_at >= ?
              ORDER BY a.started_at DESC, a.id DESC
              LIMIT 10",
        )?;
        let latest = stmt
            .query_map(params![since], |r| {
                Ok(ShadowJob {
                    job_id: r.get(0)?,
                    slug: r.get(1)?,
                    domain: r.get(2)?,
                    at: timestamps::parse_opt(r.get(3)?),
                    status: r.get(4)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(ShadowSummary {
            runs: sites.iter().map(|s| s.runs).sum(),
            would_fix: sites.iter().map(|s| s.would_fix).sum(),
            jobs,
            sites,
            latest,
        })
    }

    /// What the repair ladder did per site since `since` (P10.15a). Attempts
    /// with no domain are one row, `(unknown)`. MCR's «next choice» rows are
    /// counted apart from the ladder's own runs. A rejection counts as «wrong
    /// video» by the reason stored with the decision (`mcr_reason`); a row from
    /// before that column has none and counts as another reason.
    pub fn repair_report(&self, since: chrono::DateTime<Utc>) -> Result<Vec<SiteReport>> {
        let conn = self.pool.get()?;
        let since = timestamps::format(since);
        let mut stmt = conn.prepare(
            "SELECT a.domain, a.mode, a.outcome, a.mcr_decision, a.rung, a.expected_secs, a.image_distance,
                    a.llm_calls, a.tokens_in, a.tokens_out, a.duration_ms, a.mcr_reason
             FROM repair_attempts a WHERE a.started_at >= ? ORDER BY a.id",
        )?;
        let rows = stmt
            .query_map(params![since], |r| {
                Ok(ReportRow {
                    domain: r.get(0)?,
                    mode: r.get(1)?,
                    outcome: r.get(2)?,
                    decision: r.get(3)?,
                    rung: r.get(4)?,
                    wrong_video: r.get::<_, Option<String>>(11)?.as_deref() == Some("wrong_video"),
                    expected_secs: r.get(5)?,
                    image_distance: r.get(6)?,
                    llm_calls: r.get(7)?,
                    tokens_in: r.get(8)?,
                    tokens_out: r.get(9)?,
                    duration_ms: r.get(10)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let mut report = aggregate_report(rows);
        let mut stmt = conn.prepare(
            "SELECT domain, COUNT(*), COALESCE(SUM(outcome = 'found'), 0) FROM selfheal_reports
             WHERE at >= ? AND outcome IN ('found', 'nothing') GROUP BY domain",
        )?;
        let heals = stmt
            .query_map(params![since], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?, r.get::<_, i64>(2)?)))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        for (domain, runs, found) in heals {
            match report.iter_mut().find(|s| s.domain == domain) {
                Some(s) => {
                    s.heal_runs = runs;
                    s.heal_found = found;
                }
                None => report.push(SiteReport { domain, heal_runs: runs, heal_found: found, ..Default::default() }),
            }
        }
        report.sort_by(|a, b| b.attempts.cmp(&a.attempts).then_with(|| a.domain.cmp(&b.domain)));
        Ok(report)
    }

    /// The autonomy report since `since` (P11.0), from the outcome rows whose
    /// `ended_at` is at or after it (an index range, never a scan of the queue
    /// or the timeline), plus the jobs waiting for a person right now.
    pub fn autonomy_report(&self, since: chrono::DateTime<Utc>) -> Result<crate::models::AutonomyReport> {
        use crate::models::{AutonomyCount, AutonomyReport, AutonomySite};
        use std::collections::HashMap;
        let conn = self.pool.get()?;
        let mut stmt = conn.prepare(AUTONOMY_ROWS_SQL)?;
        let rows = stmt
            .query_map(params![timestamps::format(since)], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, i64>(1)? != 0,
                    r.get::<_, Option<String>>(2)?,
                    r.get::<_, Option<String>>(3)?,
                    r.get::<_, Option<String>>(4)?,
                    r.get::<_, i64>(5)? != 0,
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let mut report = AutonomyReport::default();
        let mut errors: HashMap<String, i64> = HashMap::new();
        let mut reasons: HashMap<String, i64> = HashMap::new();
        let mut sites: HashMap<String, AutonomySite> = HashMap::new();
        for (outcome, touched, reason, first_error, site, from_mail) in rows {
            report.totals.add(&outcome, touched);
            if from_mail {
                report.from_mail.add(&outcome, touched);
            } else {
                report.manual.add(&outcome, touched);
            }
            let untouched_delivery = outcome == "delivered" && !touched;
            if !untouched_delivery {
                *errors.entry(first_error.unwrap_or_else(|| "(none)".to_string())).or_default() += 1;
            }
            if touched {
                *reasons.entry(reason.unwrap_or_else(|| "(unknown)".to_string())).or_default() += 1;
            }
            if let Some(site) = site.filter(|s| !s.is_empty()) {
                let s = sites.entry(site.clone()).or_insert_with(|| AutonomySite {
                    site,
                    needed_person: 0,
                    delivered_untouched: 0,
                    total: 0,
                });
                s.total += 1;
                if untouched_delivery {
                    s.delivered_untouched += 1;
                } else {
                    s.needed_person += 1;
                }
            }
        }
        report.untouched_rate = report.totals.untouched_rate();
        report.strict_rate = report.totals.strict_rate();
        let ranked = |m: HashMap<String, i64>| {
            let mut v: Vec<AutonomyCount> = m.into_iter().map(|(key, count)| AutonomyCount { key, count }).collect();
            v.sort_by(|a, b| b.count.cmp(&a.count).then_with(|| a.key.cmp(&b.key)));
            v
        };
        report.by_first_error = ranked(errors);
        report.by_touch_reason = ranked(reasons);
        let mut by_site: Vec<AutonomySite> = sites.into_values().collect();
        by_site.sort_by(|a, b| {
            b.needed_person.cmp(&a.needed_person).then_with(|| b.total.cmp(&a.total)).then_with(|| a.site.cmp(&b.site))
        });
        by_site.truncate(15);
        report.by_site = by_site;
        report.waiting_now = conn.query_row(
            "SELECT COUNT(*) FROM queue WHERE status IN ('REQUIRES_REVIEW','MANUAL_DOWNLOAD','AWAITING_APPROVAL')",
            [],
            |r| r.get(0),
        )?;
        Ok(report)
    }

    /// A held row whose job moved on without it: the condition of
    /// [`held_sweep_action`], checked again in SQL.
    pub fn supersede_held(&self, job_id: i64) -> Result<bool> {
        let conn = self.pool.get()?;
        let n = conn.execute(
            "UPDATE held_outputs SET decision = 'superseded', decided_at = ?
             WHERE job_id = ? AND (
               (decision IS NULL AND COALESCE((SELECT status FROM queue WHERE id = job_id), '')
                  NOT IN ('AWAITING_APPROVAL','RUNNING','')) OR
               (decision = 'approved' AND COALESCE((SELECT status FROM queue WHERE id = job_id), '')
                  NOT IN ('PENDING','RUNNING','')))",
            params![timestamps::now_string(), job_id],
        )?;
        Ok(n == 1)
    }

    /// Drop the row of a job that no longer exists.
    pub fn forget_held(&self, job_id: i64) -> Result<bool> {
        let conn = self.pool.get()?;
        let n = conn.execute(
            "DELETE FROM held_outputs WHERE job_id = ? AND NOT EXISTS (SELECT 1 FROM queue WHERE id = ?)",
            params![job_id, job_id],
        )?;
        Ok(n == 1)
    }

    /// Every row that still wants its file (waiting or approved), with its
    /// job's status (`None` when the job is gone).
    pub fn list_live_held(&self) -> Result<Vec<(HeldOutput, Option<JobStatus>)>> {
        let conn = self.pool.get()?;
        let mut stmt = conn.prepare(
            "SELECT h.*, (SELECT status FROM queue WHERE id = h.job_id) AS job_status
             FROM held_outputs h
             WHERE h.decision IS NULL OR h.decision = 'approved'
             ORDER BY h.job_id",
        )?;
        let rows = stmt.query_map([], |r| {
            let status: Option<String> = r.get("job_status")?;
            Ok((Self::held_from_row(r)?, status.as_deref().and_then(JobStatus::parse)))
        })?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// Account the approval clocks of the videos waiting for MCR up to `now`
    /// (P11.10). The time since a row was last accounted (`clock_at`, else
    /// `created_at`) counts against its hold only when `watched` (an MCR desk
    /// was connected over it) and it is no longer than `max_gap`; otherwise
    /// (no desk, or a gap such as the daemon being stopped) `expires_at` moves
    /// on by that time. Only undecided rows of AWAITING_APPROVAL jobs; a row
    /// whose times cannot be read is left to the sweep. One immediate
    /// transaction. Returns how many expiries moved.
    pub fn account_held_clocks(&self, now: chrono::DateTime<Utc>, watched: bool, max_gap: Duration) -> Result<usize> {
        let mut conn = self.pool.get()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        type Row = (i64, Option<String>, Option<String>, Option<String>);
        let rows: Vec<Row> = {
            let mut stmt = tx.prepare(
                "SELECT h.job_id, h.clock_at, h.created_at, h.expires_at
                   FROM held_outputs h JOIN queue q ON q.id = h.job_id
                  WHERE h.decision IS NULL AND q.status = 'AWAITING_APPROVAL'",
            )?;
            let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?;
            rows.collect::<rusqlite::Result<Vec<_>>>()?
        };
        let stamp = timestamps::format(now);
        let mut moved = 0;
        for (job_id, clock_at, created_at, expires_at) in rows {
            let since = timestamps::parse_opt(clock_at).or_else(|| timestamps::parse_opt(created_at));
            let (Some(since), Some(expires_at)) = (since, timestamps::parse_opt(expires_at)) else {
                continue;
            };
            let elapsed = now - since;
            if elapsed <= Duration::zero() {
                continue;
            }
            if watched && elapsed <= max_gap {
                tx.execute(
                    "UPDATE held_outputs SET clock_at = ? WHERE job_id = ? AND decision IS NULL",
                    params![stamp, job_id],
                )?;
            } else {
                tx.execute(
                    "UPDATE held_outputs SET clock_at = ?, expires_at = ? WHERE job_id = ? AND decision IS NULL",
                    params![stamp, timestamps::format(expires_at + elapsed), job_id],
                )?;
                moved += 1;
            }
        }
        tx.commit()?;
        Ok(moved)
    }

    /// The videos waiting for MCR's approval (P11.10), for the desk's reminder:
    /// how many, since when the oldest waits, and the soonest expiry.
    pub fn held_waiting(&self) -> Result<HeldWaiting> {
        let conn = self.pool.get()?;
        let (count, oldest, soonest): (i64, Option<String>, Option<String>) = conn.query_row(
            "SELECT COUNT(*), MIN(h.created_at), MIN(h.expires_at)
               FROM held_outputs h JOIN queue q ON q.id = h.job_id
              WHERE h.decision IS NULL AND q.status = 'AWAITING_APPROVAL'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )?;
        Ok(HeldWaiting { count, oldest_held_at: timestamps::parse_opt(oldest), soonest_expires_at: timestamps::parse_opt(soonest) })
    }
}

/// The videos waiting for MCR's approval (P11.10).
#[derive(Debug, Clone, Default, PartialEq, serde::Serialize)]
pub struct HeldWaiting {
    pub count: i64,
    pub oldest_held_at: Option<DateTime<Utc>>,
    pub soonest_expires_at: Option<DateTime<Utc>>,
}

// ---- players learned from MCR (P21.6e) ----

/// A host of an unnamed in-article player that MCR decided on. Trusted (its
/// videos are delivered without waiting) while the last decision is an approval.
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct PlayerHost {
    pub host: String,
    pub approvals: i64,
    pub rejections: i64,
    pub last_decision: String,
    /// `None` when the stored text does not parse; never shown as "now".
    pub first_at: Option<DateTime<Utc>>,
    pub last_at: Option<DateTime<Utc>>,
    pub last_job_id: Option<i64>,
}

impl PlayerHost {
    pub fn trusted(&self) -> bool {
        self.last_decision == "approved"
    }
}

impl Repository {
    /// The held video of a job this worker still leases came from the unnamed
    /// player at `host`: MCR's decision on it teaches that host. `false` (nothing
    /// written) when the lease is gone or the job has no waiting hold.
    pub fn mark_held_frame(&self, job_id: i64, owner: &str, host: &str) -> Result<bool> {
        let mut conn = self.pool.get()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let ours: Option<i64> = tx
            .query_row(
                "SELECT 1 FROM queue WHERE id = ? AND lease_owner = ? AND status = 'RUNNING'",
                params![job_id, owner],
                |r| r.get(0),
            )
            .optional()?;
        if ours.is_none() {
            return Ok(false);
        }
        let n = tx.execute(
            "UPDATE held_outputs SET frame_host = ? WHERE job_id = ? AND decision IS NULL",
            params![host, job_id],
        )?;
        tx.commit()?;
        Ok(n == 1)
    }

    /// Why the held video of a job this worker still leases waits
    /// (`auto_decision::Why`, P28.2). `false` (nothing written) when the lease is
    /// gone or the job has no waiting hold.
    pub fn set_held_why(&self, job_id: i64, owner: &str, why: &str) -> Result<bool> {
        let conn = self.pool.get()?;
        let n = conn.execute(
            "UPDATE held_outputs SET why = ? WHERE job_id = ? AND decision IS NULL
               AND EXISTS (SELECT 1 FROM queue WHERE id = ? AND lease_owner = ? AND status = 'RUNNING')",
            params![why, job_id, job_id, owner],
        )?;
        Ok(n == 1)
    }

    /// MCR's last decision on a video from the player at `host`: `Some(true)` an
    /// approval, `Some(false)` a rejection, `None` none. An IP literal or an
    /// empty host is never learned.
    pub fn player_host_approved(&self, host: &str) -> Result<Option<bool>> {
        if host.is_empty() || crate::urlnorm::is_ip_host(host) {
            return Ok(None);
        }
        let conn = self.pool.get()?;
        Ok(conn
            .query_row(
                "SELECT last_decision = 'approved' AND approvals >= 1 FROM player_hosts WHERE host = ?",
                params![host],
                |r| r.get(0),
            )
            .optional()?)
    }

    /// The run that holds the lease is about to deliver the video of the unnamed
    /// player at `host` without approval (P28.2): recorded before the pipeline
    /// runs, so a crash after the watchfolder rename still leaves it for «Λάθος
    /// βίντεο». `false`: the lease is gone, nothing may be delivered. An earlier
    /// «Λάθος βίντεο» of the job stays ([`Self::job_had_wrong_video`]).
    pub fn set_auto_player(&self, job_id: i64, owner: &str, host: &str) -> Result<bool> {
        let conn = self.pool.get()?;
        let n = conn.execute(
            "UPDATE queue SET auto_player_host = ?, updated_at = ?
             WHERE id = ? AND lease_owner = ? AND status = 'RUNNING'",
            params![host, timestamps::now_string(), job_id, owner],
        )?;
        Ok(n == 1)
    }

    /// That run delivered nothing. A finished video that waits for the
    /// watchfolder (P11.2a) keeps the mark: its delivery is not over.
    pub fn clear_auto_player(&self, job_id: i64, owner: &str) -> Result<()> {
        let conn = self.pool.get()?;
        conn.execute(
            "UPDATE queue SET auto_player_host = NULL
             WHERE id = ? AND lease_owner = ? AND status = 'RUNNING' AND delivery_wait = 0 AND auto_player_host IS NOT NULL",
            params![job_id, owner],
        )?;
        Ok(())
    }

    /// The learned players, the most recently decided first (at most 500).
    pub fn list_player_hosts(&self) -> Result<Vec<PlayerHost>> {
        let conn = self.pool.get()?;
        let mut stmt = conn.prepare(
            "SELECT host, approvals, rejections, last_decision, first_at, last_at, last_job_id
               FROM player_hosts ORDER BY last_at DESC, host LIMIT 500",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok(PlayerHost {
                host: r.get(0)?,
                approvals: r.get(1)?,
                rejections: r.get(2)?,
                last_decision: r.get(3)?,
                first_at: timestamps::parse_opt(r.get(4)?),
                last_at: timestamps::parse_opt(r.get(5)?),
                last_job_id: r.get(6)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// Admin's «Forget»: the host is removed; its next video is judged as an unknown player's.
    /// `false` when it was not there.
    pub fn forget_player_host(&self, host: &str) -> Result<bool> {
        let conn = self.pool.get()?;
        let n = conn.execute("DELETE FROM player_hosts WHERE host = ?", params![host])?;
        Ok(n == 1)
    }
}

/// A person had to act on the job (P11.0). A wrong video on air is no success: the
/// delivery's outcome row counts as touched too. The only rewrite of an outcome row.
fn touch_wrong_video(tx: &rusqlite::Transaction<'_>, job_id: i64) -> Result<()> {
    tx.execute(
        "UPDATE queue SET human_touched = 1, touch_reason = COALESCE(touch_reason, 'wrong_video') WHERE id = ?",
        params![job_id],
    )?;
    best_effort_outcome_write(tx, job_id, "wrong_video", || {
        tx.execute(
            "UPDATE job_outcomes SET touched = 1, touch_reason = COALESCE(touch_reason, 'wrong_video')
             WHERE id = (SELECT id FROM job_outcomes WHERE job_id = ? AND outcome = 'delivered' ORDER BY id DESC LIMIT 1)",
            params![job_id],
        )?;
        Ok(())
    });
    Ok(())
}

/// MCR decided on a held video: when it came from an unnamed player
/// (`frame_host` set), the host learns the decision, in the decision's own
/// transaction. Returns whether the hold was such a player hold; the caller
/// then leaves the repair ladder's notes alone. An IP literal is a player hold
/// that is never recorded.
fn learn_player(tx: &rusqlite::Transaction<'_>, job_id: i64, approved: bool, now: &str) -> Result<bool> {
    let host: Option<String> = tx
        .query_row("SELECT frame_host FROM held_outputs WHERE job_id = ?", params![job_id], |r| r.get(0))
        .optional()?
        .flatten();
    let Some(host) = host else { return Ok(false) };
    learn_player_host(tx, job_id, &host, approved, now)?;
    Ok(true)
}

/// [`learn_player`] for a host already read; also «Λάθος βίντεο» on a video a player
/// delivered without approval (P28.2). Nothing for an IP literal.
fn learn_player_host(tx: &rusqlite::Transaction<'_>, job_id: i64, host: &str, approved: bool, now: &str) -> Result<()> {
    if crate::urlnorm::is_ip_host(host) {
        return Ok(());
    }
    let (approvals, rejections, decision) = if approved { (1_i64, 0_i64, "approved") } else { (0, 1, "rejected") };
    tx.execute(
        "INSERT INTO player_hosts (host, approvals, rejections, last_decision, first_at, last_at, last_job_id)
         VALUES (?, ?, ?, ?, ?, ?, ?)
         ON CONFLICT(host) DO UPDATE SET
            approvals = approvals + excluded.approvals,
            rejections = rejections + excluded.rejections,
            last_decision = excluded.last_decision,
            last_at = excluded.last_at,
            last_job_id = excluded.last_job_id",
        params![host, approvals, rejections, decision, now, now, job_id],
    )?;
    let (level, message) = if approved {
        ("INFO", format!("MCR approved a video from the player at {host}: its next videos go to the watchfolder without waiting"))
    } else {
        ("WARN", format!("MCR rejected a video from the player at {host}: its next videos wait for approval again"))
    };
    tx.execute(
        "INSERT INTO job_events (job_id, at, stage, level, message) VALUES (?, ?, NULL, ?, ?)",
        params![job_id, now, level, message],
    )?;
    Ok(())
}

// ---------------------------------------------------------------------------
// Recipe store (plan P10.10). Rules live in `recipe_score`; this is the SQL.
//
// Every public method is one IMMEDIATE transaction. A path that answers
// "over cap" or "refused" drops the transaction, so it leaves no trace.
// ---------------------------------------------------------------------------

mod recipe_sql {
    use super::*;
    use crate::recipe_score::{
        self as rs, Event, InsertOutcome, NewRecipe, Origin, PromoSource, RankKey, RankedRecipe, RecipeCounts,
        RecipeGcReport, RecipeMeta, RecipeState, RetiredReason, ScopeKind, ShippedRecipe, SiteRow, SiteState,
        SuspendReason,
    };
    use chrono::DateTime;
    use rusqlite::Connection;
    use std::collections::HashMap;

    // Column lists as macros so statements are built with `concat!`, never `format!`.
    macro_rules! site_cols {
        () => {
            "alpha, beta, scored_at, created_at, approvals, rejections, uses, consecutive_fail, pass_streak, state, suspended_reason, suspended_at, last_used_at, last_ok_at"
        };
    }
    macro_rules! head_cols {
        () => {
            "id, hash, steps_hash, scope_kind, scope_key, family, origin, state, created_at, retired_at, retired_reason, revived_at"
        };
    }

    fn ts(d: DateTime<Utc>) -> String {
        timestamps::format(d)
    }

    fn ts_opt(d: Option<DateTime<Utc>>) -> Option<String> {
        d.map(timestamps::format)
    }

    fn parse_opt(s: Option<String>) -> Option<DateTime<Utc>> {
        s.as_deref().and_then(timestamps::parse)
    }

    /// An unreadable required time counts as the oldest possible one: the row
    /// decays away and retention removes it, instead of looking fresh.
    fn parse_required(s: String) -> DateTime<Utc> {
        timestamps::parse(&s).unwrap_or(DateTime::<Utc>::UNIX_EPOCH)
    }

    fn site_row_at(r: &rusqlite::Row, o: usize) -> rusqlite::Result<SiteRow> {
        let state: String = r.get(o + 9)?;
        let reason: Option<String> = r.get(o + 10)?;
        Ok(SiteRow {
            alpha: r.get(o)?,
            beta: r.get(o + 1)?,
            scored_at: parse_required(r.get(o + 2)?),
            created_at: parse_required(r.get(o + 3)?),
            approvals: r.get(o + 4)?,
            rejections: r.get(o + 5)?,
            uses: r.get(o + 6)?,
            consecutive_fail: r.get(o + 7)?,
            pass_streak: r.get(o + 8)?,
            state: SiteState::parse(&state).unwrap_or(SiteState::Candidate),
            suspended_reason: reason.as_deref().and_then(SuspendReason::parse),
            suspended_at: parse_opt(r.get(o + 11)?),
            last_used_at: parse_opt(r.get(o + 12)?),
            last_ok_at: parse_opt(r.get(o + 13)?),
        })
    }

    fn load_rows(conn: &Connection, recipe_id: i64) -> Result<Vec<(String, SiteRow)>> {
        let mut stmt = conn.prepare(concat!(
            "SELECT domain, ", site_cols!(), " FROM recipe_sites WHERE recipe_id = ? ORDER BY domain"
        ))?;
        let rows = stmt
            .query_map(params![recipe_id], |r| Ok((r.get::<_, String>(0)?, site_row_at(r, 1)?)))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    fn store_row(conn: &Connection, recipe_id: i64, domain: &str, r: &SiteRow) -> Result<()> {
        conn.execute(
            "INSERT INTO recipe_sites (recipe_id, domain, alpha, beta, scored_at, created_at, approvals, rejections,
                 uses, consecutive_fail, pass_streak, state, suspended_reason, suspended_at, last_used_at, last_ok_at)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
             ON CONFLICT(recipe_id, domain) DO UPDATE SET
                 alpha = excluded.alpha, beta = excluded.beta, scored_at = excluded.scored_at,
                 created_at = excluded.created_at, approvals = excluded.approvals,
                 rejections = excluded.rejections, uses = excluded.uses,
                 consecutive_fail = excluded.consecutive_fail, pass_streak = excluded.pass_streak,
                 state = excluded.state, suspended_reason = excluded.suspended_reason,
                 suspended_at = excluded.suspended_at, last_used_at = excluded.last_used_at,
                 last_ok_at = excluded.last_ok_at",
            params![
                recipe_id,
                domain,
                r.alpha,
                r.beta,
                ts(r.scored_at),
                ts(r.created_at),
                r.approvals,
                r.rejections,
                r.uses,
                r.consecutive_fail,
                r.pass_streak,
                r.state.as_str(),
                r.suspended_reason.map(|x| x.as_str()),
                ts_opt(r.suspended_at),
                ts_opt(r.last_used_at),
                ts_opt(r.last_ok_at),
            ],
        )?;
        Ok(())
    }

    /// A recipe's header row. Unreadable enum text falls back to the least
    /// privileged reading; only this code writes the table.
    struct Head {
        id: i64,
        hash: String,
        steps_hash: String,
        scope_kind: ScopeKind,
        scope_key: String,
        origin: Origin,
        state: RecipeState,
        created_at: DateTime<Utc>,
        revived_at: Option<DateTime<Utc>>,
        retired_reason: Option<RetiredReason>,
    }

    fn head_from_row(r: &rusqlite::Row) -> rusqlite::Result<Head> {
        let kind: String = r.get(3)?;
        let origin: String = r.get(6)?;
        let state: String = r.get(7)?;
        let reason: Option<String> = r.get(10)?;
        Ok(Head {
            id: r.get(0)?,
            hash: r.get(1)?,
            steps_hash: r.get(2)?,
            scope_kind: ScopeKind::parse(&kind).unwrap_or(ScopeKind::Site),
            scope_key: r.get(4)?,
            origin: Origin::parse(&origin).unwrap_or(Origin::Llm),
            state: RecipeState::parse(&state).unwrap_or(RecipeState::Candidate),
            created_at: parse_required(r.get(8)?),
            revived_at: parse_opt(r.get(11)?),
            retired_reason: reason.as_deref().and_then(RetiredReason::parse),
        })
    }

    fn head_by_hash(conn: &Connection, hash: &str) -> Result<Option<Head>> {
        Ok(conn
            .query_row(concat!("SELECT ", head_cols!(), " FROM recipes WHERE hash = ?"), params![hash], head_from_row)
            .optional()?)
    }

    fn head_by_id(conn: &Connection, id: i64) -> Result<Option<Head>> {
        Ok(conn
            .query_row(concat!("SELECT ", head_cols!(), " FROM recipes WHERE id = ?"), params![id], head_from_row)
            .optional()?)
    }

    fn count(conn: &Connection, sql: &str) -> Result<usize> {
        let n: i64 = conn.query_row(sql, [], |r| r.get(0))?;
        Ok(n.max(0) as usize)
    }

    /// Recompute a non-retired recipe's state from its site rows.
    fn recompute_state(conn: &Connection, id: i64) -> Result<()> {
        let Some(head) = head_by_id(conn, id)? else { return Ok(()) };
        if head.state == RecipeState::Retired {
            return Ok(());
        }
        let states: Vec<SiteState> = load_rows(conn, id)?.into_iter().map(|(_, r)| r.state).collect();
        let next = rs::recipe_state(head.origin, head.state, &states);
        if next != head.state {
            conn.execute("UPDATE recipes SET state = ? WHERE id = ?", params![next.as_str(), id])?;
        }
        Ok(())
    }

    fn retire(conn: &Connection, id: i64, reason: RetiredReason, now: DateTime<Utc>) -> Result<()> {
        conn.execute(
            "UPDATE recipes SET state = 'retired', retired_at = ?, retired_reason = ? WHERE id = ?",
            params![ts(now), reason.as_str(), id],
        )?;
        Ok(())
    }

    fn delete_recipe(conn: &Connection, id: i64) -> Result<()> {
        // Explicit, so a connection without foreign keys cannot leave orphans.
        conn.execute("DELETE FROM recipe_sites WHERE recipe_id = ?", params![id])?;
        conn.execute("DELETE FROM recipes WHERE id = ?", params![id])?;
        Ok(())
    }

    /// Keep at most `limit` tombstones. Those that refuse nothing go first, oldest
    /// first: a recent `rejected` or `admin` tombstone is the one that must last.
    fn trim_tombstones(conn: &Connection, limit: usize) -> Result<usize> {
        let excess = count(conn, "SELECT COUNT(*) FROM recipe_tombstones")?.saturating_sub(limit);
        if excess == 0 {
            return Ok(0);
        }
        Ok(conn.execute(
            "DELETE FROM recipe_tombstones WHERE hash IN (
                 SELECT hash FROM recipe_tombstones
                 ORDER BY (reason IN ('rejected', 'admin')) ASC, at ASC, hash ASC LIMIT ?)",
            params![excess as i64],
        )?)
    }

    /// These steps produced a video MCR rejected on this domain.
    fn is_barred(conn: &Connection, steps_hash: &str, domain: &str) -> Result<bool> {
        Ok(conn
            .query_row(
                "SELECT 1 FROM recipe_bars WHERE steps_hash = ? AND domain = ?",
                params![steps_hash, domain],
                |_| Ok(()),
            )
            .optional()?
            .is_some())
    }

    /// Keep at most `limit` bars, oldest out.
    fn trim_bars(conn: &Connection, limit: usize) -> Result<usize> {
        let excess = count(conn, "SELECT COUNT(*) FROM recipe_bars")?.saturating_sub(limit);
        if excess == 0 {
            return Ok(0);
        }
        Ok(conn.execute(
            "DELETE FROM recipe_bars WHERE rowid IN (
                 SELECT rowid FROM recipe_bars ORDER BY at ASC, steps_hash ASC, domain ASC LIMIT ?)",
            params![excess as i64],
        )?)
    }

    fn write_bar(conn: &Connection, steps_hash: &str, domain: &str, now: DateTime<Utc>) -> Result<()> {
        conn.execute(
            "INSERT INTO recipe_bars (steps_hash, domain, at) VALUES (?, ?, ?)
             ON CONFLICT(steps_hash, domain) DO UPDATE SET at = excluded.at",
            params![steps_hash, domain, ts(now)],
        )?;
        trim_bars(conn, rs::BAR_CAP)?;
        Ok(())
    }

    /// Remember a hash. Write it BEFORE deleting the recipe: the recipe's steps and
    /// scope are copied onto the tombstone so a rejection can still be matched
    /// against other recipes with the same steps.
    fn write_tombstone(conn: &Connection, hash: &str, reason: RetiredReason, now: DateTime<Utc>) -> Result<()> {
        conn.execute(
            "INSERT INTO recipe_tombstones (hash, reason, at) VALUES (?, ?, ?)
             ON CONFLICT(hash) DO UPDATE SET reason = excluded.reason, at = excluded.at",
            params![hash, reason.as_str(), ts(now)],
        )?;
        conn.execute(
            "UPDATE recipe_tombstones SET
                 steps_hash = COALESCE((SELECT steps_hash FROM recipes WHERE hash = ?1), steps_hash),
                 scope_kind = COALESCE((SELECT scope_kind FROM recipes WHERE hash = ?1), scope_kind),
                 scope_key = COALESCE((SELECT scope_key FROM recipes WHERE hash = ?1), scope_key)
             WHERE hash = ?1",
            params![hash],
        )?;
        trim_tombstones(conn, rs::TOMBSTONE_CAP)?;
        Ok(())
    }

    /// Delete site rows until at most `limit` remain: the oldest by last event,
    /// suspended rows last (a suspension is the memory that stops a retry).
    fn shed_site_rows(conn: &Connection, limit: usize) -> Result<usize> {
        let mut removed = 0;
        while count(conn, "SELECT COUNT(*) FROM recipe_sites")? > limit {
            let victim: Option<(i64, String)> = conn
                .query_row(
                    "SELECT recipe_id, domain FROM recipe_sites
                     ORDER BY (state = 'suspended') ASC, scored_at ASC, recipe_id ASC, domain ASC LIMIT 1",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()?;
            let Some((id, domain)) = victim else { break };
            conn.execute("DELETE FROM recipe_sites WHERE recipe_id = ? AND domain = ?", params![id, domain])?;
            recompute_state(conn, id)?;
            removed += 1;
        }
        Ok(removed)
    }

    /// Retire the lowest-ranked evictable recipe in `scope` (or anywhere).
    /// `llm` goes before `admin`, and `admin` only for an `admin` insert.
    fn evict_one(
        conn: &Connection,
        scope: Option<(ScopeKind, &str)>,
        inserting: Origin,
        protect: &[i64],
        now: DateTime<Utc>,
    ) -> Result<bool> {
        let kind = scope.map(|(k, _)| k.as_str());
        let key = scope.map(|(_, k)| k);
        let mut rows: HashMap<i64, Vec<SiteRow>> = HashMap::new();
        {
            let mut stmt = conn.prepare(concat!(
                "SELECT recipe_id, ", site_cols!(), " FROM recipe_sites WHERE recipe_id IN (
                     SELECT id FROM recipes WHERE state <> 'retired' AND origin <> 'shipped'
                       AND (?1 IS NULL OR (scope_kind = ?1 AND scope_key = ?2)))"
            ))?;
            let it = stmt.query_map(params![kind, key], |r| Ok((r.get::<_, i64>(0)?, site_row_at(r, 1)?)))?;
            for item in it {
                let (id, row) = item?;
                rows.entry(id).or_default().push(row);
            }
        }
        let mut stmt = conn.prepare(
            "SELECT id, hash, origin FROM recipes WHERE state <> 'retired' AND origin <> 'shipped'
               AND (?1 IS NULL OR (scope_kind = ?1 AND scope_key = ?2))",
        )?;
        let cands = stmt
            .query_map(params![kind, key], |r| {
                Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let mut llm: Vec<(i64, RankKey)> = Vec::new();
        let mut admin: Vec<(i64, RankKey)> = Vec::new();
        for (id, hash, origin) in cands.into_iter().filter(|(id, _, _)| !protect.contains(id)) {
            let mine = rows.get(&id).map(Vec::as_slice).unwrap_or(&[]);
            let k = RankKey {
                rank: rs::pooled_rank(mine, now),
                last_ok_at: mine.iter().filter_map(|r| r.last_ok_at).max(),
                hash,
            };
            match Origin::parse(&origin) {
                Some(Origin::Admin) if inserting == Origin::Admin => admin.push((id, k)),
                Some(Origin::Admin) => {}
                _ => llm.push((id, k)),
            }
        }
        let mut pool = if llm.is_empty() { admin } else { llm };
        rs::rank_order(&mut pool, |(_, k)| k.clone());
        match pool.last() {
            Some((id, _)) => {
                retire(conn, *id, RetiredReason::Evicted, now)?;
                Ok(true)
            }
            None => Ok(false),
        }
    }

    /// Scope cap, then the global live cap. False: nothing could be evicted.
    fn make_room(conn: &Connection, kind: ScopeKind, key: &str, inserting: Origin, protect: &[i64], now: DateTime<Utc>) -> Result<bool> {
        if kind != ScopeKind::Generic {
            while count_scope(conn, kind, key)? >= rs::SCOPE_CAP {
                if !evict_one(conn, Some((kind, key)), inserting, protect, now)? {
                    return Ok(false);
                }
            }
        }
        while count(
            conn,
            "SELECT COUNT(*) FROM recipes WHERE state <> 'retired' AND origin <> 'shipped'",
        )? >= rs::NONSHIPPED_LIVE_CAP
        {
            if !evict_one(conn, None, inserting, protect, now)? {
                return Ok(false);
            }
        }
        Ok(true)
    }

    fn count_scope(conn: &Connection, kind: ScopeKind, key: &str) -> Result<usize> {
        let n: i64 = conn.query_row(
            "SELECT COUNT(*) FROM recipes WHERE state <> 'retired' AND origin <> 'shipped'
               AND scope_kind = ? AND scope_key = ?",
            params![kind.as_str(), key],
            |r| r.get(0),
        )?;
        Ok(n.max(0) as usize)
    }

    /// Room for one more non-shipped row: delete the oldest-retired ones (never
    /// those in `protect`), each leaving a tombstone with its reason. False:
    /// there was nothing to delete.
    fn make_row_room(conn: &Connection, protect: &[i64], now: DateTime<Utc>) -> Result<bool> {
        while count(conn, "SELECT COUNT(*) FROM recipes WHERE origin <> 'shipped'")? >= rs::NONSHIPPED_ROW_CAP {
            let mut stmt = conn.prepare(
                "SELECT id, hash, retired_reason FROM recipes WHERE origin <> 'shipped' AND state = 'retired'
                 ORDER BY retired_at ASC, id ASC",
            )?;
            let all = stmt
                .query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?, r.get::<_, Option<String>>(2)?)))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            let Some((id, hash, reason)) = all.into_iter().find(|(id, _, _)| !protect.contains(id)) else {
                return Ok(false);
            };
            let reason = reason.as_deref().and_then(RetiredReason::parse).unwrap_or(RetiredReason::Evicted);
            write_tombstone(conn, &hash, reason, now)?;
            delete_recipe(conn, id)?;
        }
        Ok(true)
    }

    /// An admin re-adding a recipe makes it an admin recipe, so a later llm insert
    /// cannot evict what an admin just chose.
    fn upgrade_origin(conn: &Connection, id: i64, inserting: Origin) -> Result<()> {
        if inserting == Origin::Admin {
            conn.execute("UPDATE recipes SET origin = 'admin' WHERE id = ? AND origin = 'llm'", params![id])?;
        }
        Ok(())
    }

    /// The insert rules, in order. The caller commits unless it is `OverCap` or
    /// `Refused`. `protect`: recipes the row cap must not delete.
    fn insert_in_tx(conn: &Connection, new: &NewRecipe, protect: &[i64], now: DateTime<Utc>) -> Result<InsertOutcome> {
        // b. a tombstone that forbids a return; any other is stale
        let tomb: Option<String> = conn
            .query_row("SELECT reason FROM recipe_tombstones WHERE hash = ?", params![new.hash], |r| r.get(0))
            .optional()?;
        if let Some(reason) = tomb {
            if RetiredReason::parse(&reason).is_some_and(RetiredReason::refuses_return) {
                return Ok(InsertOutcome::Refused(reason));
            }
            conn.execute("DELETE FROM recipe_tombstones WHERE hash = ?", params![new.hash])?;
        }
        // b2. a stored recipe retired as rejected or by an admin: before anything can merge it away
        let existing = head_by_hash(conn, &new.hash)?;
        if let Some(reason) = existing
            .as_ref()
            .filter(|h| h.state == RecipeState::Retired)
            .and_then(|h| h.retired_reason)
            .filter(|r| r.refuses_return())
        {
            return Ok(InsertOutcome::Refused(reason.as_str().to_string()));
        }
        // b3. MCR rejected these steps on this very site: no site recipe may carry them again
        if new.scope_kind == ScopeKind::Site && is_barred(conn, &new.steps_hash, &new.scope_key)? {
            return Ok(InsertOutcome::Refused("rejected".to_string()));
        }
        // c. a player recipe with these steps already covers every site of the family
        if new.scope_kind == ScopeKind::Site {
            if let Some(family) = new.family.as_deref() {
                let id: Option<i64> = conn
                    .query_row(
                        "SELECT id FROM recipes WHERE scope_kind = 'player' AND scope_key = ? AND steps_hash = ?
                           AND state <> 'retired' ORDER BY id LIMIT 1",
                        params![family, new.steps_hash],
                        |r| r.get(0),
                    )
                    .optional()?;
                if let Some(id) = id {
                    upgrade_origin(conn, id, new.origin)?;
                    return Ok(InsertOutcome::Merged(id));
                }
            }
        }
        // d. the same recipe again
        if let Some(head) = existing {
            if head.state != RecipeState::Retired {
                if let Some(f) = new.family.as_deref() {
                    conn.execute("UPDATE recipes SET family = ? WHERE id = ? AND family IS NULL", params![f, head.id])?;
                }
                upgrade_origin(conn, head.id, new.origin)?;
                return Ok(InsertOutcome::Merged(head.id));
            }
            if !make_room(conn, head.scope_kind, &head.scope_key, new.origin, protect, now)? {
                return Ok(InsertOutcome::OverCap);
            }
            conn.execute(
                "UPDATE recipes SET state = 'candidate', retired_at = NULL, retired_reason = NULL, revived_at = ? WHERE id = ?",
                params![ts(now), head.id],
            )?;
            conn.execute(
                "UPDATE recipe_sites SET state = 'candidate', suspended_reason = NULL, suspended_at = NULL,
                        consecutive_fail = 0
                 WHERE recipe_id = ? AND state = 'suspended' AND suspended_reason = 'failing'",
                params![head.id],
            )?;
            upgrade_origin(conn, head.id, new.origin)?;
            return Ok(InsertOutcome::Revived(head.id));
        }
        // e. a new recipe
        if !make_room(conn, new.scope_kind, &new.scope_key, new.origin, protect, now)? || !make_row_room(conn, protect, now)? {
            return Ok(InsertOutcome::OverCap);
        }
        conn.execute(
            "INSERT INTO recipes (hash, steps_hash, scope_kind, scope_key, family, recipe_json, dsl_version, origin,
                                  state, created_at)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, 'candidate', ?)",
            params![
                new.hash,
                new.steps_hash,
                new.scope_kind.as_str(),
                new.scope_key,
                new.family,
                new.recipe_json,
                new.dsl_version,
                new.origin.as_str(),
                ts(now),
            ],
        )?;
        Ok(InsertOutcome::Inserted(conn.last_insert_rowid()))
    }

    /// One scoring event, inside the caller's transaction (the row is created when missing).
    fn event_in_tx(conn: &Connection, recipe_id: i64, domain: &str, event: Event, now: DateTime<Utc>) -> Result<SiteRow> {
        if domain.is_empty() {
            anyhow::bail!("a recipe event needs a domain");
        }
        let Some(head) = head_by_id(conn, recipe_id)? else {
            anyhow::bail!("no recipe #{recipe_id}");
        };
        let current = load_rows(conn, recipe_id)?.into_iter().find(|(d, _)| d == domain).map(|(_, r)| r);
        let row = match current {
            Some(r) => r,
            None => {
                shed_site_rows(conn, rs::SITE_ROW_CAP - 1)?;
                SiteRow::new(now)
            }
        };
        let next = rs::apply(&row, event, now);
        if event == Event::Rejection {
            write_bar(conn, &head.steps_hash, domain, now)?;
        }
        store_row(conn, recipe_id, domain, &next)?;
        recompute_state(conn, recipe_id)?;
        Ok(next)
    }

    /// Retire a recipe for good and remember its hash, inside the caller's transaction.
    fn tombstone_in_tx(conn: &Connection, hash: &str, reason: RetiredReason, now: DateTime<Utc>) -> Result<()> {
        let head = head_by_hash(conn, hash)?;
        if let Some(h) = &head {
            if h.origin == Origin::Shipped {
                anyhow::bail!("a shipped recipe cannot be tombstoned");
            }
            if matches!(reason, RetiredReason::Admin | RetiredReason::Rejected) && h.scope_kind == ScopeKind::Site {
                write_bar(conn, &h.steps_hash, &h.scope_key, now)?;
            }
        }
        write_tombstone(conn, hash, reason, now)?;
        if let Some(h) = head {
            if h.state == RecipeState::Retired {
                conn.execute("UPDATE recipes SET retired_reason = ? WHERE id = ?", params![reason.as_str(), h.id])?;
            } else {
                retire(conn, h.id, reason, now)?;
            }
        }
        Ok(())
    }

    /// What MCR's decision on a held video teaches the recipe that found it
    /// (P10.13), in the decision's own transaction: an approval is an
    /// `Approval` on that domain; «Λάθος βίντεο» is a `Rejection` there (it
    /// suspends the recipe and bars its steps) and, for a recipe the model
    /// wrote that MCR never approved anywhere, a tombstone so it cannot come
    /// back. A recipe that is gone teaches nothing (the decision still stands).
    /// An MCR rejection of a recipe's video on a site, for any reason (P10.16b), kept
    /// for good per recipe steps and site: it outlives the attempt (job deleted, 90-day
    /// purge), the site row, a retirement and a promotion (the player recipe keeps the
    /// steps), so the recipe's trust there never comes back. The steps are found by the
    /// attempt's recipe hash, from the recipe or, when it is gone, its tombstone. The
    /// table is capped, the oldest `last_at` going first. Teaches the recipe nothing.
    pub(super) fn record_rejection(conn: &Connection, recipe_hash: Option<&str>, domain: &str, now: DateTime<Utc>) -> Result<()> {
        if domain.is_empty() {
            return Ok(());
        }
        let steps: Option<String> = match recipe_hash {
            Some(h) if !h.is_empty() => conn
                .query_row("SELECT steps_hash FROM recipes WHERE hash = ?", params![h], |r| r.get(0))
                .optional()?
                .or(conn
                    .query_row("SELECT steps_hash FROM recipe_tombstones WHERE hash = ?", params![h], |r| r.get::<_, Option<String>>(0))
                    .optional()?
                    .flatten()),
            _ => None,
        };
        let Some(steps) = steps else {
            tracing::warn!(domain, "MCR rejection of a video whose recipe steps are unknown: not remembered");
            return Ok(());
        };
        let at = timestamps::format(now);
        conn.execute(
            "INSERT INTO recipe_site_rejections (steps_hash, domain, first_at, last_at, count) VALUES (?, ?, ?, ?, 1)
             ON CONFLICT(steps_hash, domain) DO UPDATE SET count = count + 1, last_at = excluded.last_at",
            params![steps, domain, at, at],
        )?;
        conn.execute(
            "DELETE FROM recipe_site_rejections WHERE rowid IN
               (SELECT rowid FROM recipe_site_rejections ORDER BY last_at DESC, rowid DESC LIMIT -1 OFFSET ?)",
            params![REJECTIONS_MAX_ROWS],
        )?;
        Ok(())
    }

    pub(super) fn learn_from_mcr(
        conn: &Connection,
        recipe_id: i64,
        recipe_hash: Option<&str>,
        domain: &str,
        approved: bool,
        now: DateTime<Utc>,
    ) -> Result<()> {
        if domain.is_empty() {
            return Ok(());
        }
        let Some(head) = head_by_id(conn, recipe_id)? else { return Ok(()) };
        // Ids are reused after a delete: the attempt's hash must be the recipe's, or it is another one.
        if recipe_hash != Some(head.hash.as_str()) {
            return Ok(());
        }
        if approved {
            event_in_tx(conn, recipe_id, domain, Event::Approval, now)?;
            return Ok(());
        }
        event_in_tx(conn, recipe_id, domain, Event::Rejection, now)?;
        let approvals: i64 =
            conn.query_row("SELECT COALESCE(SUM(approvals), 0) FROM recipe_sites WHERE recipe_id = ?", params![recipe_id], |r| r.get(0))?;
        if head.origin == Origin::Llm && approvals == 0 {
            tombstone_in_tx(conn, &head.hash, RetiredReason::Rejected, now)?;
        }
        Ok(())
    }

    fn check_new(new: &NewRecipe) -> Result<()> {
        if new.recipe_json.len() > rs::MAX_RECIPE_JSON {
            anyhow::bail!("recipe is {} bytes, the limit is {}", new.recipe_json.len(), rs::MAX_RECIPE_JSON);
        }
        if new.origin == Origin::Shipped {
            anyhow::bail!("shipped recipes are added with sync_shipped");
        }
        if new.scope_kind == ScopeKind::Generic {
            anyhow::bail!("only shipped recipes have the generic scope");
        }
        if new.hash.is_empty() || new.steps_hash.is_empty() || new.scope_key.is_empty() {
            anyhow::bail!("a recipe needs a hash, a steps hash and a scope key");
        }
        Ok(())
    }

    impl Repository {
        /// Add a recipe, or find the one it already is. See `InsertOutcome`.
        pub fn insert_recipe(&self, new: &NewRecipe, now: DateTime<Utc>) -> Result<InsertOutcome> {
            check_new(new)?;
            let mut conn = self.pool.get()?;
            let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
            let out = insert_in_tx(&tx, new, &[], now)?;
            match out {
                InsertOutcome::OverCap | InsertOutcome::Refused(_) => drop(tx),
                _ => tx.commit()?,
            }
            Ok(out)
        }

        /// MCR rejected a video these steps produced on `domain`: no recipe
        /// with them is offered or stored for it again.
        pub fn recipe_steps_barred(&self, steps_hash: &str, domain: &str) -> Result<bool> {
            let conn = self.pool.get()?;
            is_barred(&conn, steps_hash, domain)
        }

        /// Score one event for a recipe on a domain; the row is created when missing.
        pub fn recipe_event(&self, recipe_id: i64, domain: &str, event: Event, now: DateTime<Utc>) -> Result<SiteRow> {
            let mut conn = self.pool.get()?;
            let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
            let next = event_in_tx(&tx, recipe_id, domain, event, now)?;
            tx.commit()?;
            Ok(next)
        }

        /// The recipes to try for a page of `domain`, best first: this site's
        /// proven recipes, its untried ones, the player family's, then the
        /// shipped generic ones. Never retired, never suspended on `domain`.
        pub fn recipes_for_site(
            &self,
            domain: &str,
            family: Option<&str>,
            now: DateTime<Utc>,
        ) -> Result<Vec<RankedRecipe>> {
            self.ranked_recipes(domain, family, now, false)
        }

        /// The recipes the overnight self-heal tries on a site's canary pages
        /// (P10.14): [`Self::recipes_for_site`] plus every recipe (site, player or
        /// shipped) suspended here as `failing`, so a recipe the site outgrew can
        /// earn its way back; the canary misses that suspend one fast are the same
        /// events that lift it. Never one suspended as `rejected`
        /// (MCR said it gave a wrong video), never barred steps, never retired.
        pub fn recipes_for_canary(
            &self,
            domain: &str,
            family: Option<&str>,
            now: DateTime<Utc>,
        ) -> Result<Vec<RankedRecipe>> {
            self.ranked_recipes(domain, family, now, true)
        }

        fn ranked_recipes(
            &self,
            domain: &str,
            family: Option<&str>,
            now: DateTime<Utc>,
            with_failing: bool,
        ) -> Result<Vec<RankedRecipe>> {
            let conn = self.pool.get()?;
            let mut stmt = conn.prepare(concat!(
                "SELECT ", head_cols!(), ", recipe_json, dsl_version FROM recipes
                 WHERE state <> 'retired' AND ((scope_kind = 'site' AND scope_key = ?1)
                    OR (scope_kind = 'player' AND ?2 IS NOT NULL AND scope_key = ?2)
                    OR scope_kind = 'generic')"
            ))?;
            let found = stmt
                .query_map(params![domain, family], |r| Ok((head_from_row(r)?, r.get::<_, String>(12)?, r.get::<_, u32>(13)?)))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            let prior = rs::lcb(1.0, 1.0);
            let mut out: Vec<(u8, RankKey, RankedRecipe)> = Vec::new();
            for (head, json, dsl) in found {
                let rows = load_rows(&conn, head.id)?;
                let mine = rows.iter().find(|(d, _)| d == domain).map(|(_, r)| r);
                let retry = with_failing && mine.is_some_and(|r| r.suspended_reason == Some(SuspendReason::Failing));
                if mine.is_some_and(SiteRow::is_suspended) && !retry {
                    continue;
                }
                // Steps MCR rejected on this domain stay barred, whatever recipe carries them.
                if is_barred(&conn, &head.steps_hash, domain)? {
                    continue;
                }
                let active = mine.is_some_and(|r| r.state == SiteState::Active);
                let tier = match head.scope_kind {
                    ScopeKind::Site if active => 1,
                    ScopeKind::Site => 2,
                    ScopeKind::Player if active => 3,
                    ScopeKind::Player => 4,
                    ScopeKind::Generic => 5,
                };
                let rank = match (mine, head.scope_kind) {
                    (Some(r), _) => rs::site_rank(r, now),
                    (None, ScopeKind::Player) => {
                        let all: Vec<SiteRow> = rows.iter().map(|(_, r)| r.clone()).collect();
                        rs::pooled_rank(&all, now)
                    }
                    (None, _) => prior,
                };
                let last_ok_at = match mine {
                    Some(r) => r.last_ok_at,
                    None => rows.iter().filter_map(|(_, r)| r.last_ok_at).max(),
                };
                let key = RankKey { rank, last_ok_at, hash: head.hash.clone() };
                out.push((
                    tier,
                    key,
                    RankedRecipe {
                        id: head.id,
                        hash: head.hash,
                        steps_hash: head.steps_hash,
                        scope_kind: head.scope_kind,
                        scope_key: head.scope_key,
                        origin: head.origin,
                        recipe_json: json,
                        dsl_version: dsl,
                        site_state: mine.map(|r| r.state),
                        rank,
                    },
                ));
            }
            out.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| rs::rank_cmp(&a.1, &b.1)));
            Ok(out.into_iter().map(|(_, _, r)| r).collect())
        }

        /// Retire a recipe for good and remember its hash (MCR / admin use).
        /// A shipped recipe is never tombstoned.
        pub fn tombstone_recipe(&self, hash: &str, reason: RetiredReason, now: DateTime<Utc>) -> Result<()> {
            let mut conn = self.pool.get()?;
            let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
            tombstone_in_tx(&tx, hash, reason, now)?;
            tx.commit()?;
            Ok(())
        }

        /// Replace the site recipes that share `steps_hash` by one player recipe
        /// when two different sites of `family` have proven them. The caller
        /// supplies the player recipe and its hash. `Ok(None)`: nothing to do,
        /// or the player recipe may not exist (refused or over cap).
        pub fn promote_to_player(
            &self,
            steps_hash: &str,
            family: &str,
            player_hash: &str,
            player_json: &str,
            dsl_version: u32,
            now: DateTime<Utc>,
        ) -> Result<Option<i64>> {
            let mut conn = self.pool.get()?;
            let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
            let sources: Vec<PromoSource> = {
                let mut stmt = tx.prepare(
                    "SELECT r.id, r.scope_key, r.family, r.origin,
                            EXISTS (SELECT 1 FROM recipe_sites s
                                    WHERE s.recipe_id = r.id AND s.domain = r.scope_key AND s.state = 'active')
                     FROM recipes r
                     WHERE r.scope_kind = 'site' AND r.state <> 'retired' AND r.steps_hash = ?
                     ORDER BY r.id",
                )?;
                let rows = stmt
                    .query_map(params![steps_hash], |r| {
                        let origin: String = r.get(3)?;
                        Ok(PromoSource {
                            id: r.get(0)?,
                            scope_key: r.get(1)?,
                            family: r.get(2)?,
                            origin: Origin::parse(&origin).unwrap_or(Origin::Llm),
                            own_active: r.get(4)?,
                        })
                    })?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                rows
            };
            let Some(plan) = rs::plan_promotion(&sources, family) else { return Ok(None) };
            let new = NewRecipe {
                scope_kind: ScopeKind::Player,
                scope_key: family.to_string(),
                family: Some(family.to_string()),
                recipe_json: player_json.to_string(),
                hash: player_hash.to_string(),
                steps_hash: steps_hash.to_string(),
                dsl_version,
                origin: plan.origin,
            };
            check_new(&new)?;
            // The sources go first: they free the room the player recipe needs.
            for id in &plan.source_ids {
                retire(&tx, *id, RetiredReason::Superseded, now)?;
            }
            let player = match insert_in_tx(&tx, &new, &plan.source_ids, now)? {
                InsertOutcome::Inserted(id) | InsertOutcome::Merged(id) | InsertOutcome::Revived(id) => id,
                InsertOutcome::Refused(_) | InsertOutcome::OverCap => return Ok(None),
            };
            for id in &plan.source_ids {
                for (domain, row) in load_rows(&tx, *id)? {
                    // A rejection stays with its retired source: the bar keeps P off that
                    // domain, and P must not look rejected because of it.
                    if row.state == SiteState::Suspended && row.suspended_reason == Some(SuspendReason::Rejected) {
                        continue;
                    }
                    let existing = load_rows(&tx, player)?.into_iter().find(|(d, _)| *d == domain).map(|(_, r)| r);
                    let moved = match existing {
                        Some(have) => rs::merge_rows(&have, &row, now),
                        None => row,
                    };
                    store_row(&tx, player, &domain, &moved)?;
                    tx.execute("DELETE FROM recipe_sites WHERE recipe_id = ? AND domain = ?", params![id, domain])?;
                }
            }
            recompute_state(&tx, player)?;
            tx.commit()?;
            Ok(Some(player))
        }

        /// Make the shipped generic recipes in the store equal `list`.
        /// Returns (added, removed). No cap and no tombstone applies.
        pub fn sync_shipped(&self, list: &[ShippedRecipe], now: DateTime<Utc>) -> Result<(usize, usize)> {
            let mut conn = self.pool.get()?;
            let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
            let have: Vec<(i64, String)> = {
                let mut stmt = tx.prepare("SELECT id, hash FROM recipes WHERE origin = 'shipped'")?;
                let rows = stmt
                    .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                rows
            };
            let mut removed = 0;
            for (id, hash) in &have {
                if !list.iter().any(|s| &s.hash == hash) {
                    delete_recipe(&tx, *id)?;
                    removed += 1;
                }
            }
            let mut added = 0;
            for s in list {
                if have.iter().any(|(_, h)| *h == s.hash) {
                    continue;
                }
                added += tx.execute(
                    "INSERT OR IGNORE INTO recipes (hash, steps_hash, scope_kind, scope_key, family, recipe_json,
                                                    dsl_version, origin, state, created_at)
                     VALUES (?, ?, 'generic', ?, NULL, ?, ?, 'shipped', 'active', ?)",
                    params![s.hash, s.steps_hash, s.name, s.recipe_json, s.dsl_version, ts(now)],
                )?;
            }
            tx.commit()?;
            Ok((added, removed))
        }

        /// Nightly upkeep: forget stale scores, retire what was not used or keeps
        /// failing, delete what has been retired long enough, expire tombstones,
        /// and hold the caps.
        pub fn recipe_gc(&self, now: DateTime<Utc>) -> Result<RecipeGcReport> {
            let mut conn = self.pool.get()?;
            let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
            let mut rep = RecipeGcReport::default();

            // a. scores nobody has touched for half a year
            let stale = ts(now - Duration::days(rs::STALE_ROW_DAYS));
            let touched: Vec<i64> = {
                let mut stmt = tx.prepare("SELECT DISTINCT recipe_id FROM recipe_sites WHERE scored_at <= ?
                     AND NOT (state = 'suspended' AND suspended_reason = 'rejected')")?;
                let ids = stmt.query_map(params![stale], |r| r.get(0))?.collect::<rusqlite::Result<Vec<_>>>()?;
                ids
            };
            rep.stale_rows = tx.execute(
                "DELETE FROM recipe_sites WHERE scored_at <= ?
                   AND NOT (state = 'suspended' AND suspended_reason = 'rejected')",
                params![stale],
            )?;
            for id in touched {
                recompute_state(&tx, id)?;
            }

            // b. time-driven retirement
            let live: Vec<Head> = {
                let mut stmt = tx.prepare(concat!(
                    "SELECT ", head_cols!(), " FROM recipes WHERE state <> 'retired' AND origin <> 'shipped'"
                ))?;
                let heads = stmt.query_map([], head_from_row)?.collect::<rusqlite::Result<Vec<_>>>()?;
                heads
            };
            for h in live {
                let rows: Vec<SiteRow> = load_rows(&tx, h.id)?.into_iter().map(|(_, r)| r).collect();
                let meta = RecipeMeta { origin: h.origin, state: h.state, created_at: h.created_at, revived_at: h.revived_at };
                if let Some(reason) = rs::due_retirement(&meta, &rows, now) {
                    retire(&tx, h.id, reason, now)?;
                    match reason {
                        RetiredReason::Idle => rep.retired_idle += 1,
                        RetiredReason::Failing => rep.retired_failing += 1,
                        _ => rep.retired_rejected += 1,
                    }
                }
            }

            // c. retired long enough: gone, but remembered under its reason
            let old: Vec<(i64, String, Option<String>)> = {
                let mut stmt = tx.prepare(
                    "SELECT id, hash, retired_reason FROM recipes
                     WHERE origin <> 'shipped' AND state = 'retired' AND retired_at <= ?
                     ORDER BY retired_at, id",
                )?;
                let rows = stmt
                    .query_map(params![ts(now - Duration::days(rs::RETIRED_KEEP_DAYS))], |r| {
                        Ok((r.get(0)?, r.get(1)?, r.get(2)?))
                    })?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                rows
            };
            for (id, hash, reason) in old {
                let reason = reason.as_deref().and_then(RetiredReason::parse).unwrap_or(RetiredReason::Evicted);
                write_tombstone(&tx, &hash, reason, now)?;
                delete_recipe(&tx, id)?;
                rep.deleted_recipes += 1;
            }

            // d. tombstones expire; e. and are capped
            rep.tombstones_expired = tx.execute(
                "DELETE FROM recipe_tombstones WHERE at <= ?",
                params![ts(now - Duration::days(rs::TOMBSTONE_DAYS))],
            )?;
            rep.tombstones_trimmed = trim_tombstones(&tx, rs::TOMBSTONE_CAP)?;
            rep.bars_expired = tx.execute(
                "DELETE FROM recipe_bars WHERE at <= ?",
                params![ts(now - Duration::days(rs::BAR_DAYS))],
            )?;
            rep.bars_trimmed = trim_bars(&tx, rs::BAR_CAP)?;

            // f. the site-row cap
            rep.rows_trimmed = shed_site_rows(&tx, rs::SITE_ROW_CAP)?;
            tx.commit()?;
            Ok(rep)
        }

        /// Every recipe, shipped and retired too, with its per-site scores, newest
        /// first (the admin's Recipes card, P10.15a).
        pub fn list_recipes(&self, now: DateTime<Utc>) -> Result<Vec<super::RecipeListRow>> {
            let conn = self.pool.get()?;
            let mut stmt = conn.prepare(concat!(
                "SELECT ", head_cols!(), ", recipe_json FROM recipes ORDER BY id DESC"
            ))?;
            let heads = stmt
                .query_map([], |r| Ok((head_from_row(r)?, r.get::<_, Option<String>>(5)?, r.get::<_, Option<String>>(9)?, r.get::<_, String>(12)?)))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            let mut out = Vec::with_capacity(heads.len());
            for (h, family, retired_at, json) in heads {
                let rows = load_rows(&conn, h.id)?;
                let all: Vec<SiteRow> = rows.iter().map(|(_, r)| r.clone()).collect();
                out.push(super::RecipeListRow {
                    id: h.id,
                    hash: h.hash,
                    scope_kind: h.scope_kind.as_str().to_string(),
                    scope_key: h.scope_key,
                    family,
                    origin: h.origin.as_str().to_string(),
                    state: h.state.as_str().to_string(),
                    created_at: Some(h.created_at),
                    retired_at: parse_opt(retired_at),
                    retired_reason: h.retired_reason.map(|r| r.as_str().to_string()),
                    recipe_json: json,
                    rank: rs::pooled_rank(&all, now),
                    sites: rows
                        .into_iter()
                        .map(|(domain, r)| super::RecipeSiteView {
                            domain,
                            state: r.state.as_str().to_string(),
                            suspended_reason: r.suspended_reason.map(|x| x.as_str().to_string()),
                            rank: rs::site_rank(&r, now),
                            approvals: r.approvals,
                            rejections: r.rejections,
                            uses: r.uses,
                            last_used_at: r.last_used_at,
                            last_ok_at: r.last_ok_at,
                        })
                        .collect(),
                });
            }
            Ok(out)
        }

        /// The recipes an admin may carry to another installation: live, and written
        /// by an admin or the model. Never a shipped one (the program carries those).
        pub fn export_recipes(&self) -> Result<Vec<super::RecipeExportRow>> {
            let conn = self.pool.get()?;
            let mut stmt = conn.prepare(
                "SELECT scope_kind, scope_key, family, recipe_json FROM recipes
                 WHERE state <> 'retired' AND origin IN ('admin', 'llm')
                   AND NOT (scope_kind = 'site' AND EXISTS
                        (SELECT 1 FROM recipe_bars b WHERE b.steps_hash = recipes.steps_hash AND b.domain = recipes.scope_key))
                 ORDER BY id",
            )?;
            let rows = stmt
                .query_map([], |r| {
                    Ok(super::RecipeExportRow {
                        scope_kind: r.get(0)?,
                        scope_key: r.get(1)?,
                        family: r.get(2)?,
                        recipe_json: r.get(3)?,
                    })
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(rows)
        }

        /// An admin's import, all in ONE immediate transaction: any `Err` leaves
        /// nothing stored. An entry never evicts another entry of the same batch;
        /// when there is no other room it is `OverCap`. An entry that is refused or
        /// over the cap leaves no trace (its own savepoint is rolled back). Each
        /// result names the recipes its insert evicted.
        pub fn import_recipes(&self, entries: &[NewRecipe], now: DateTime<Utc>) -> Result<Vec<super::RecipeImportResult>> {
            let mut conn = self.pool.get()?;
            let mut tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
            let mut mine: Vec<i64> = Vec::new();
            let mut out = Vec::with_capacity(entries.len());
            let live = |c: &Connection| -> Result<Vec<(i64, String, String)>> {
                let mut stmt = c.prepare(
                    "SELECT id, scope_kind, scope_key FROM recipes WHERE state <> 'retired' AND origin <> 'shipped'",
                )?;
                let rows = stmt
                    .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                Ok(rows)
            };
            for new in entries {
                check_new(new)?;
                let before = live(&tx)?;
                let sp = tx.savepoint()?;
                let outcome = insert_in_tx(&sp, new, &mine, now)?;
                let kept = !matches!(outcome, InsertOutcome::OverCap | InsertOutcome::Refused(_));
                let mut evicted = Vec::new();
                if kept {
                    let after: Vec<i64> = live(&sp)?.into_iter().map(|(id, _, _)| id).collect();
                    for (id, kind, key) in before {
                        if !after.contains(&id) {
                            let same = kind == new.scope_kind.as_str() && key == new.scope_key;
                            evicted.push(super::EvictedRecipe {
                                id,
                                scope_kind: kind,
                                scope_key: key,
                                why: if same { "its scope was full" } else { "the store was full" }.to_string(),
                            });
                        }
                    }
                    sp.commit()?;
                }
                if let InsertOutcome::Inserted(id) | InsertOutcome::Merged(id) | InsertOutcome::Revived(id) = outcome {
                    mine.push(id);
                }
                out.push(super::RecipeImportResult { outcome, evicted });
            }
            tx.commit()?;
            Ok(out)
        }

        /// An admin switches a recipe off on one site. It is the same suspension a
        /// run of failures makes (`failing`), so two canary passes in a row lift it
        /// again, and so does a `failing` suspension's 30-day retirement. `false`:
        /// no such live recipe.
        pub fn admin_suspend_recipe(&self, id: i64, domain: &str, now: DateTime<Utc>) -> Result<bool> {
            let domain = domain.trim().to_lowercase();
            if domain.is_empty() {
                anyhow::bail!("a suspension needs a domain");
            }
            let mut conn = self.pool.get()?;
            let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
            match head_by_id(&tx, id)? {
                Some(h) if h.state != RecipeState::Retired => {}
                _ => return Ok(false),
            }
            let current = load_rows(&tx, id)?.into_iter().find(|(d, _)| *d == domain).map(|(_, r)| r);
            let mut row = match current {
                Some(r) => r,
                None => {
                    shed_site_rows(&tx, rs::SITE_ROW_CAP - 1)?;
                    SiteRow::new(now)
                }
            };
            // A rejection's suspension is MCR's word and stays as it is.
            if !(row.state == SiteState::Suspended && row.suspended_reason == Some(SuspendReason::Rejected)) {
                if !row.is_suspended() {
                    row.suspended_at = Some(now);
                }
                row.state = SiteState::Suspended;
                row.suspended_reason = Some(SuspendReason::Failing);
                row.pass_streak = 0;
            }
            store_row(&tx, id, &domain, &row)?;
            recompute_state(&tx, id)?;
            tx.commit()?;
            Ok(true)
        }

        /// An admin retires a recipe for good: its hash is remembered as `admin`, so
        /// it cannot be inserted again, and its steps are barred on its own site.
        pub fn admin_retire_recipe(&self, id: i64, now: DateTime<Utc>) -> Result<super::AdminRetire> {
            use super::AdminRetire;
            let mut conn = self.pool.get()?;
            let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
            let Some(head) = head_by_id(&tx, id)? else { return Ok(AdminRetire::NotFound) };
            if head.origin == Origin::Shipped {
                return Ok(AdminRetire::Shipped);
            }
            // Retired as evicted, superseded or failing it could still be revived: re-label it `admin`.
            if head.state == RecipeState::Retired && head.retired_reason.is_some_and(RetiredReason::refuses_return) {
                return Ok(AdminRetire::AlreadyRetired);
            }
            if head.state == RecipeState::Retired {
                // Only the memory that it may not return: no bar, which would stop the same steps
                // on this site even in the recipe that superseded this one.
                write_tombstone(&tx, &head.hash, RetiredReason::Admin, now)?;
                tx.execute("UPDATE recipes SET retired_reason = 'admin' WHERE id = ?", params![id])?;
            } else {
                tombstone_in_tx(&tx, &head.hash, RetiredReason::Admin, now)?;
            }
            tx.commit()?;
            Ok(AdminRetire::Retired)
        }

        pub fn recipe_counts(&self) -> Result<RecipeCounts> {
            let conn = self.pool.get()?;
            Ok(RecipeCounts {
                live: count(&conn, "SELECT COUNT(*) FROM recipes WHERE origin <> 'shipped' AND state <> 'retired'")?,
                retired: count(&conn, "SELECT COUNT(*) FROM recipes WHERE origin <> 'shipped' AND state = 'retired'")?,
                shipped: count(&conn, "SELECT COUNT(*) FROM recipes WHERE origin = 'shipped'")?,
                sites: count(&conn, "SELECT COUNT(*) FROM recipe_sites")?,
                tombstones: count(&conn, "SELECT COUNT(*) FROM recipe_tombstones")?,
                bars: count(&conn, "SELECT COUNT(*) FROM recipe_bars")?,
                json_bytes: count(&conn, "SELECT COALESCE(SUM(LENGTH(recipe_json)), 0) FROM recipes")?,
            })
        }
    }
}

// ---------------------------------------------------------------- benchmark (P6.4)

/// What asking to start a benchmark run got.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BenchStart {
    /// The run was created, `running`.
    Started(i64),
    /// This run is still going; only one at a time.
    Busy(i64),
}

fn bench_target(r: &rusqlite::Row<'_>) -> rusqlite::Result<crate::benchmark::TargetRow> {
    let expected: String = r.get(6)?;
    Ok(crate::benchmark::TargetRow {
        id: r.get(0)?,
        idx: r.get(1)?,
        url: r.get(2)?,
        domain: r.get(3)?,
        category: r.get(4)?,
        friction: r.get(5)?,
        expected: crate::benchmark::Expected::parse(&expected).unwrap_or(crate::benchmark::Expected::Pass),
        note: r.get::<_, Option<String>>(7)?.unwrap_or_default(),
    })
}

fn bench_run(r: &rusqlite::Row<'_>) -> rusqlite::Result<crate::benchmark::RunRow> {
    let mode: String = r.get(5)?;
    Ok(crate::benchmark::RunRow {
        id: r.get(0)?,
        started_at: timestamps::parse_opt(r.get(1)?),
        finished_at: timestamps::parse_opt(r.get(2)?),
        heartbeat_at: timestamps::parse_opt(r.get(3)?),
        paused: r.get::<_, i64>(4)? != 0,
        mode: crate::benchmark::Mode::parse(&mode).unwrap_or(crate::benchmark::Mode::Extract),
        state: r.get(6)?,
        params_json: r.get(7)?,
        summary_json: r.get(8)?,
        owner: r.get(9)?,
    })
}

const BENCH_RUN_COLUMNS: &str = "id, started_at, finished_at, heartbeat_at, paused, mode, state, params_json, summary_json, owner";

impl Repository {
    /// Store the corpus: one row per link, replacing the text of a row that exists
    /// (the number is the key), so running it again changes nothing.
    pub fn seed_benchmark_targets(&self) -> Result<()> {
        let mut conn = self.pool.get()?;
        let tx = conn.transaction()?;
        for row in crate::benchmark::CORPUS {
            tx.execute(
                "INSERT INTO benchmark_targets (idx, url, domain, category, friction, expected, note)
                 VALUES (?, ?, ?, ?, ?, ?, ?)
                 ON CONFLICT(idx) DO UPDATE SET url = excluded.url, domain = excluded.domain,
                   category = excluded.category, friction = excluded.friction,
                   expected = excluded.expected, note = excluded.note",
                params![row.idx, row.url, row.domain, row.category, row.friction, row.expected.as_str(), row.note],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    pub fn benchmark_targets(&self) -> Result<Vec<crate::benchmark::TargetRow>> {
        let conn = self.pool.get()?;
        let mut stmt = conn.prepare(
            "SELECT id, idx, url, domain, category, friction, expected, note FROM benchmark_targets ORDER BY idx",
        )?;
        let rows = stmt.query_map([], bench_target)?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Open a run, unless one is going. A `running` run older than `stale_after` was
    /// left by a process that died: it is marked `abandoned` first and does not block.
    pub fn begin_benchmark_run(
        &self,
        mode: crate::benchmark::Mode,
        params_json: &str,
        now: chrono::DateTime<Utc>,
        stale_after: Duration,
        owner: &str,
    ) -> Result<BenchStart> {
        let mut conn = self.pool.get()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        tx.execute(
            "UPDATE benchmark_runs SET state = 'abandoned', finished_at = ? WHERE state = 'running' AND heartbeat_at < ?",
            params![timestamps::format(now), timestamps::format(now - stale_after)],
        )?;
        let running: Option<i64> = tx
            .query_row("SELECT id FROM benchmark_runs WHERE state = 'running' ORDER BY id LIMIT 1", [], |r| r.get(0))
            .optional()?;
        if let Some(id) = running {
            return Ok(BenchStart::Busy(id));
        }
        tx.execute(
            "INSERT INTO benchmark_runs (started_at, heartbeat_at, mode, state, params_json, owner) VALUES (?, ?, ?, 'running', ?, ?)",
            params![timestamps::format(now), timestamps::format(now), mode.as_str(), params_json, owner],
        )?;
        let id = tx.last_insert_rowid();
        tx.commit()?;
        Ok(BenchStart::Started(id))
    }

    /// The run is alive: written at start, after each target and while it waits.
    /// A run whose heartbeat stops is abandoned after the stale limit.
    pub fn benchmark_heartbeat(&self, run_id: i64, paused: bool, now: chrono::DateTime<Utc>) -> Result<()> {
        let conn = self.pool.get()?;
        conn.execute(
            "UPDATE benchmark_runs SET heartbeat_at = ?, paused = ? WHERE id = ? AND state = 'running'",
            params![timestamps::format(now), paused as i64, run_id],
        )?;
        Ok(())
    }

    /// At daemon start-up: every `running` run the daemon owned died with the previous
    /// process, whatever its heartbeat says; a command-line run (another process, perhaps
    /// alive) is abandoned only when its heartbeat is older than `cli_stale_after`.
    /// The number of runs still running afterwards.
    pub fn abandon_stale_benchmark_runs(&self, now: chrono::DateTime<Utc>, cli_stale_after: Duration) -> Result<usize> {
        let conn = self.pool.get()?;
        conn.execute(
            "UPDATE benchmark_runs SET state = 'abandoned', finished_at = ?
             WHERE state = 'running' AND (owner = 'daemon' OR heartbeat_at < ?)",
            params![timestamps::format(now), timestamps::format(now - cli_stale_after)],
        )?;
        let n: i64 = conn.query_row("SELECT COUNT(*) FROM benchmark_runs WHERE state = 'running'", [], |r| r.get(0))?;
        Ok(n as usize)
    }

    /// Benchmark runs that are `running` now.
    pub fn benchmark_running_count(&self) -> Result<usize> {
        let conn = self.pool.get()?;
        let n: i64 = conn.query_row("SELECT COUNT(*) FROM benchmark_runs WHERE state = 'running'", [], |r| r.get(0))?;
        Ok(n as usize)
    }

    /// One target's outcome; a second write for the same target replaces the first.
    pub fn record_benchmark_result(&self, r: &crate::benchmark::ResultRow) -> Result<()> {
        let conn = self.pool.get()?;
        conn.execute(
            "INSERT OR REPLACE INTO benchmark_results
               (run_id, target_id, extract_ok, extract_ms, method, candidates, download_ok, download_ms,
                transcode_ms, verify_ok, total_ms, error_code, stream_host)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
            params![
                r.run_id,
                r.target_id,
                r.extract_ok,
                r.extract_ms,
                r.method,
                r.candidates,
                r.download_ok,
                r.download_ms,
                r.transcode_ms,
                r.verify_ok,
                r.total_ms,
                r.error_code,
                r.stream_host
            ],
        )?;
        Ok(())
    }

    /// End a run that is still `running`: `done` or `failed`, with its summary.
    /// A run already marked `abandoned` stays so.
    pub fn finish_benchmark_run(
        &self,
        run_id: i64,
        state: &str,
        summary_json: Option<&str>,
        now: chrono::DateTime<Utc>,
    ) -> Result<bool> {
        let conn = self.pool.get()?;
        let n = conn.execute(
            "UPDATE benchmark_runs SET state = ?, finished_at = ?, summary_json = ? WHERE id = ? AND state = 'running'",
            params![state, timestamps::format(now), summary_json, run_id],
        )?;
        Ok(n > 0)
    }

    /// The runs, newest first.
    pub fn benchmark_runs(&self, limit: usize) -> Result<Vec<crate::benchmark::RunRow>> {
        let conn = self.pool.get()?;
        let mut stmt = conn.prepare(&format!("SELECT {BENCH_RUN_COLUMNS} FROM benchmark_runs ORDER BY id DESC LIMIT ?"))?;
        let rows = stmt.query_map(params![limit as i64], bench_run)?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn benchmark_run(&self, id: i64) -> Result<Option<crate::benchmark::RunRow>> {
        let conn = self.pool.get()?;
        Ok(conn
            .query_row(&format!("SELECT {BENCH_RUN_COLUMNS} FROM benchmark_runs WHERE id = ?"), params![id], bench_run)
            .optional()?)
    }

    /// The latest finished (`done`) run of `mode` before run `before_id`: what a
    /// report is compared with. A run of the other mode is never returned.
    pub fn previous_benchmark_run(
        &self,
        mode: crate::benchmark::Mode,
        before_id: i64,
    ) -> Result<Option<crate::benchmark::RunRow>> {
        let conn = self.pool.get()?;
        Ok(conn
            .query_row(
                &format!(
                    "SELECT {BENCH_RUN_COLUMNS} FROM benchmark_runs
                     WHERE state = 'done' AND mode = ? AND id < ? ORDER BY id DESC LIMIT 1"
                ),
                params![mode.as_str(), before_id],
                bench_run,
            )
            .optional()?)
    }

    pub fn benchmark_results(&self, run_id: i64) -> Result<Vec<crate::benchmark::ResultRow>> {
        let conn = self.pool.get()?;
        let mut stmt = conn.prepare(
            "SELECT run_id, target_id, extract_ok, extract_ms, method, candidates, download_ok, download_ms,
                    transcode_ms, verify_ok, total_ms, error_code, stream_host
             FROM benchmark_results WHERE run_id = ? ORDER BY target_id",
        )?;
        let rows = stmt.query_map(params![run_id], |r| {
            Ok(crate::benchmark::ResultRow {
                run_id: r.get(0)?,
                target_id: r.get(1)?,
                extract_ok: r.get(2)?,
                extract_ms: r.get(3)?,
                method: r.get(4)?,
                candidates: r.get(5)?,
                download_ok: r.get(6)?,
                download_ms: r.get(7)?,
                transcode_ms: r.get(8)?,
                verify_ok: r.get(9)?,
                total_ms: r.get(10)?,
                error_code: r.get(11)?,
                stream_host: r.get(12)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }
}

// ---------------------------------------------------------------- cookie jars (P3.5)

impl Repository {
    /// Store the jar for `domain`, sealed, replacing any earlier one. The
    /// text is never logged. At most [`crate::cookies::MAX_JARS`] jars: a new
    /// domain beyond that is refused, a replacement is not.
    pub fn put_cookie_jar(
        &self,
        domain: &str,
        jar: &crate::cookies::ParsedJar,
        updated_by: &str,
        now: chrono::DateTime<Utc>,
    ) -> Result<()> {
        let sealed = crate::secrets::seal_bytes(jar.text.as_bytes()).context("Could not seal the cookie jar")?;
        let mut conn = self.pool.get()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let exists: bool = tx.query_row("SELECT COUNT(*) FROM cookie_jars WHERE domain = ?", params![domain], |r| r.get::<_, i64>(0))? > 0;
        if !exists {
            let n: i64 = tx.query_row("SELECT COUNT(*) FROM cookie_jars", [], |r| r.get(0))?;
            if n as usize >= crate::cookies::MAX_JARS {
                anyhow::bail!("At most {} cookie jars can be stored.", crate::cookies::MAX_JARS);
            }
        }
        // A new upload starts a new life: the old test result described other cookies.
        // The sample address stays, so the nightly test has something to run.
        tx.execute(
            "INSERT INTO cookie_jars (domain, sealed, cookie_count, expires_min, updated_at, updated_by)
             VALUES (?, ?, ?, ?, ?, ?)
             ON CONFLICT(domain) DO UPDATE SET sealed = excluded.sealed, cookie_count = excluded.cookie_count,
               expires_min = excluded.expires_min, updated_at = excluded.updated_at, updated_by = excluded.updated_by,
               last_test_at = NULL, last_test_ok = NULL, last_test_detail = NULL",
            params![
                domain,
                sealed,
                jar.count as i64,
                jar.expires_min.map(timestamps::format),
                timestamps::format(now),
                updated_by
            ],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// The Netscape text of the jar for `domain`, unsealed. `None` when there is
    /// no jar; an error when it cannot be opened (a database moved to another machine).
    pub fn cookie_jar_text(&self, domain: &str) -> Result<Option<String>> {
        let conn = self.pool.get()?;
        let sealed: Option<Vec<u8>> = conn
            .query_row("SELECT sealed FROM cookie_jars WHERE domain = ?", params![domain], |r| r.get(0))
            .optional()?;
        let Some(sealed) = sealed else { return Ok(None) };
        let plain = crate::secrets::unseal_bytes(&sealed).context("Could not open the cookie jar")?;
        let text = String::from_utf8(plain).context("The cookie jar is not text")?;
        // Before the text goes anywhere: registering a value twice changes nothing.
        if let Some(r) = &self.redactions {
            r.extend(crate::cookies::values_of(&text));
        }
        Ok(Some(text))
    }

    /// Whether a jar exists for `domain`, without opening it.
    pub fn has_cookie_jar(&self, domain: &str) -> Result<bool> {
        let conn = self.pool.get()?;
        Ok(conn.query_row("SELECT COUNT(*) FROM cookie_jars WHERE domain = ?", params![domain], |r| r.get::<_, i64>(0))? > 0)
    }

    /// Every jar's cookie values, for the log redactor. Jars that cannot be
    /// opened are skipped.
    pub fn cookie_values(&self) -> Vec<String> {
        let domains: Vec<String> = match self.list_cookie_jars() {
            Ok(j) => j.into_iter().map(|j| j.domain).collect(),
            Err(_) => return Vec::new(),
        };
        let mut out = Vec::new();
        for d in domains {
            if let Ok(Some(text)) = self.cookie_jar_text(&d) {
                out.extend(text.lines().filter(|l| !l.starts_with('#') || l.starts_with("#HttpOnly_")).filter_map(|l| {
                    let v = l.split('\t').nth(6)?;
                    (!v.is_empty()).then(|| v.to_string())
                }));
            }
        }
        out
    }

    /// The jars, without contents, by domain.
    pub fn list_cookie_jars(&self) -> Result<Vec<crate::cookies::CookieJarInfo>> {
        let conn = self.pool.get()?;
        let mut stmt = conn.prepare(
            "SELECT domain, cookie_count, expires_min, updated_at, updated_by, last_test_at, last_test_ok,
                    last_test_detail, last_sample_url FROM cookie_jars ORDER BY domain",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok(crate::cookies::CookieJarInfo {
                domain: r.get(0)?,
                cookie_count: r.get(1)?,
                expires_min: timestamps::parse_opt(r.get(2)?),
                updated_at: timestamps::parse_opt(r.get(3)?),
                updated_by: r.get(4)?,
                last_test_at: timestamps::parse_opt(r.get(5)?),
                last_test_ok: r.get::<_, Option<i64>>(6)?.map(|v| v != 0),
                last_test_detail: r.get(7)?,
                last_sample_url: r.get(8)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn delete_cookie_jar(&self, domain: &str) -> Result<bool> {
        let conn = self.pool.get()?;
        Ok(conn.execute("DELETE FROM cookie_jars WHERE domain = ?", params![domain])? > 0)
    }

    /// The jobs in review that failed on a login wall (`LOGIN_REQUIRED`, P11.12),
    /// newest first: on the review tab (not tidied off it) and with nothing
    /// delivered or on its way to the watchfolder. One query.
    pub fn login_wall_jobs(&self) -> Result<Vec<LoginWallJob>> {
        let conn = self.pool.get()?;
        let mut stmt = conn.prepare(
            "SELECT id, slug, url, created_at FROM queue
              WHERE status = 'REQUIRES_REVIEW' AND error_code = 'LOGIN_REQUIRED'
                AND cleared_at IS NULL AND file_path IS NULL AND delivered_at IS NULL
                AND delivering_to IS NULL AND delivery_wait = 0
              ORDER BY id DESC",
        )?;
        let rows = stmt
            .query_map(params![], |r| {
                Ok(LoginWallJob {
                    id: r.get(0)?,
                    slug: r.get(1)?,
                    url: r.get(2)?,
                    created_at: timestamps::parse_opt(r.get::<_, Option<String>>(3)?),
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    /// The outcome of a test of the jar for `domain`, and the address it used.
    /// `detail` is already scrubbed (see [`crate::cookies::scrub_detail`]).
    pub fn record_cookie_test(
        &self,
        domain: &str,
        ok: bool,
        detail: &str,
        sample_url: &str,
        now: chrono::DateTime<Utc>,
    ) -> Result<()> {
        let conn = self.pool.get()?;
        conn.execute(
            "UPDATE cookie_jars SET last_test_at = ?, last_test_ok = ?, last_test_detail = ?, last_sample_url = ? WHERE domain = ?",
            params![timestamps::format(now), ok as i64, detail, sample_url, domain],
        )?;
        Ok(())
    }
}

// ---------------------------------------------------------------- assist journal (P18.30)

/// Days an assist journal row is kept (P18.30): as long as the handled-mail record.
pub const ASSIST_JOURNAL_KEEP_DAYS: i64 = 90;
/// At most this many rows; the oldest go first, on write.
pub const ASSIST_JOURNAL_MAX_ROWS: i64 = 20_000;

/// A roster surname or a house-form keyword, or nothing: at most 40
/// characters, letters, digits, `_` and `-` only. Whatever else reaches the
/// journal (an address, a sentence) is dropped, never stored.
fn journal_name(s: Option<&str>) -> Option<String> {
    let s = s?.trim();
    let ok = !s.is_empty() && s.chars().count() <= 40 && s.chars().all(|c| c.is_alphanumeric() || c == '_' || c == '-');
    ok.then(|| s.to_string())
}

/// The newest `cap` rows stay.
fn cap_assist_journal(tx: &rusqlite::Transaction<'_>, cap: i64) -> Result<()> {
    tx.execute(
        "DELETE FROM assist_journal WHERE id IN
           (SELECT id FROM assist_journal ORDER BY id DESC LIMIT -1 OFFSET ?)",
        params![cap.max(0)],
    )?;
    Ok(())
}

impl Repository {
    /// One mail where the rules were not enough (P18.30), by its key: a
    /// re-read of the mail replaces the row's assist columns and never
    /// touches what MCR's renames noted. Every value is checked again here
    /// (stable codes, roster surnames, one bounded word), so nothing from a
    /// mail or a model answer is stored even if a caller passes it. An
    /// unknown call code is an error and writes nothing.
    pub fn record_assist_journal(&self, mail_key: &str, e: &crate::models::AssistJournalEntry, now: DateTime<Utc>) -> Result<()> {
        self.write_assist_journal(mail_key, e, now, ASSIST_JOURNAL_MAX_ROWS)
    }

    /// [`Self::record_assist_journal`] with a smaller cap (tests).
    #[cfg(any(test, feature = "test-support"))]
    pub fn record_assist_journal_capped(
        &self,
        mail_key: &str,
        e: &crate::models::AssistJournalEntry,
        now: DateTime<Utc>,
        cap: i64,
    ) -> Result<()> {
        self.write_assist_journal(mail_key, e, now, cap)
    }

    fn write_assist_journal(
        &self,
        mail_key: &str,
        e: &crate::models::AssistJournalEntry,
        now: DateTime<Utc>,
        cap: i64,
    ) -> Result<()> {
        use crate::models::{journal_word, ASSIST_CALLS, ASSIST_JOURNALIST_OUTCOMES, ASSIST_TRIGGERS};
        if !ASSIST_CALLS.contains(&e.call_outcome.as_str()) {
            anyhow::bail!("assist journal: unknown call outcome");
        }
        let mut triggers: Vec<&str> =
            e.triggers.iter().map(String::as_str).filter(|t| ASSIST_TRIGGERS.contains(t)).collect();
        triggers.sort_unstable();
        triggers.dedup();
        let journalist_outcome =
            e.journalist_outcome.as_deref().filter(|o| ASSIST_JOURNALIST_OUTCOMES.contains(o)).map(str::to_string);
        let rules_how = e
            .rules_how
            .as_deref()
            .filter(|h| h.len() <= 40 && !h.is_empty() && h.chars().all(|c| c.is_ascii_lowercase() || c == '_'))
            .map(str::to_string);
        let for_word = e.for_word.as_deref().and_then(journal_word);
        let latency = e.latency_ms.map(|ms| ms.min(i64::MAX as u64) as i64);
        let mut conn = self.pool.get()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        tx.execute(
            "INSERT INTO assist_journal (mail_key, recorded_at, triggers, rules_how, rules_journalist, call_outcome,
               journalist_outcome, llm_journalist, keywords_set, rejected, latency_ms, for_word)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)
             ON CONFLICT(mail_key) DO UPDATE SET recorded_at = excluded.recorded_at, triggers = excluded.triggers,
               rules_how = excluded.rules_how, rules_journalist = excluded.rules_journalist,
               call_outcome = excluded.call_outcome, journalist_outcome = excluded.journalist_outcome,
               llm_journalist = excluded.llm_journalist, keywords_set = excluded.keywords_set,
               rejected = excluded.rejected, latency_ms = excluded.latency_ms, for_word = excluded.for_word",
            params![
                mail_key,
                timestamps::format(now),
                triggers.join(","),
                rules_how,
                journal_name(e.rules_journalist.as_deref()),
                e.call_outcome,
                journalist_outcome,
                journal_name(e.llm_journalist.as_deref()),
                i64::from(e.keywords_set),
                i64::from(e.rejected),
                latency,
                for_word
            ],
        )?;
        cap_assist_journal(&tx, cap)?;
        tx.commit()?;
        Ok(())
    }

    /// MCR renamed a job of a mail (P18.30): count it on the mail's row, made
    /// here when the model was never asked. Never touches the assist columns.
    fn note_assist_rename(&self, mail_key: &str, journalist: &str, from: &str, to: &str) -> Result<()> {
        let mut conn = self.pool.get()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        tx.execute(
            "INSERT INTO assist_journal (mail_key, recorded_at, triggers, rules_journalist, call_outcome,
               mcr_renames, mcr_keyword_from, mcr_keyword_to, mcr_at)
             VALUES (?1, ?2, 'desk', ?3, 'not_called', 1, ?4, ?5, ?2)
             ON CONFLICT(mail_key) DO UPDATE SET mcr_renames = mcr_renames + 1,
               mcr_keyword_from = excluded.mcr_keyword_from, mcr_keyword_to = excluded.mcr_keyword_to,
               mcr_at = excluded.mcr_at",
            params![
                mail_key,
                timestamps::now_string(),
                journal_name(Some(journalist).filter(|j| *j != "MCR")),
                journal_name(Some(from)),
                journal_name(Some(to))
            ],
        )?;
        cap_assist_journal(&tx, ASSIST_JOURNAL_MAX_ROWS)?;
        tx.commit()?;
        Ok(())
    }

    /// The journal recorded at or after `since`, newest first, at most
    /// `limit` rows. Never the mail key.
    pub fn assist_journal(&self, since: DateTime<Utc>, limit: i64) -> Result<Vec<crate::models::AssistJournalRow>> {
        let conn = self.pool.get()?;
        let mut stmt = conn.prepare(
            "SELECT id, recorded_at, triggers, rules_how, rules_journalist, call_outcome, journalist_outcome,
                    llm_journalist, keywords_set, rejected, latency_ms, for_word, mcr_renames, mcr_keyword_from,
                    mcr_keyword_to, mcr_at
               FROM assist_journal WHERE recorded_at >= ?
              ORDER BY recorded_at DESC, id DESC LIMIT ?",
        )?;
        let rows = stmt.query_map(params![timestamps::format(since), limit.max(0)], |r| {
            let triggers: String = r.get(2)?;
            Ok(crate::models::AssistJournalRow {
                id: r.get(0)?,
                recorded_at: timestamps::parse_opt(r.get(1)?),
                entry: crate::models::AssistJournalEntry {
                    triggers: triggers.split(',').filter(|t| !t.is_empty()).map(str::to_string).collect(),
                    rules_how: r.get(3)?,
                    rules_journalist: r.get(4)?,
                    call_outcome: r.get(5)?,
                    journalist_outcome: r.get(6)?,
                    llm_journalist: r.get(7)?,
                    keywords_set: r.get::<_, i64>(8)?.clamp(0, i64::from(u32::MAX)) as u32,
                    rejected: r.get::<_, i64>(9)?.clamp(0, i64::from(u32::MAX)) as u32,
                    latency_ms: r.get::<_, Option<i64>>(10)?.map(|v| v.max(0) as u64),
                    for_word: r.get(11)?,
                    usage: None,
                },
                mcr_renames: r.get::<_, i64>(12)?.clamp(0, i64::from(u32::MAX)) as u32,
                mcr_keyword_from: r.get(13)?,
                mcr_keyword_to: r.get(14)?,
                mcr_at: timestamps::parse_opt(r.get(15)?),
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Add the assist's calls and tokens to local day `day` (`YYYY-MM-DD`, P23.1).
    /// One statement, so two writers never lose a count.
    pub fn add_assist_usage(&self, day: &str, u: &crate::models::AssistUsage) -> Result<()> {
        let n = |v: u64| v.min(i64::MAX as u64) as i64;
        let conn = self.pool.get()?;
        conn.execute(
            "INSERT INTO assist_usage (day, calls, tokens_in, tokens_cached, tokens_cache_write, tokens_out)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)
             ON CONFLICT(day) DO UPDATE SET calls = calls + excluded.calls,
               tokens_in = tokens_in + excluded.tokens_in, tokens_cached = tokens_cached + excluded.tokens_cached,
               tokens_cache_write = tokens_cache_write + excluded.tokens_cache_write,
               tokens_out = tokens_out + excluded.tokens_out",
            params![day, n(u.calls), n(u.tokens_in), n(u.tokens_cached), n(u.tokens_cache_write), n(u.tokens_out)],
        )?;
        Ok(())
    }

    /// The assist's calls and tokens from local day `from` to day `to`, both included (P23.1).
    pub fn assist_usage_between(&self, from: &str, to: &str) -> Result<crate::models::AssistUsage> {
        let conn = self.pool.get()?;
        let n = |v: i64| v.max(0) as u64;
        Ok(conn.query_row(
            "SELECT COALESCE(SUM(calls), 0), COALESCE(SUM(tokens_in), 0), COALESCE(SUM(tokens_cached), 0),
                    COALESCE(SUM(tokens_cache_write), 0), COALESCE(SUM(tokens_out), 0)
               FROM assist_usage WHERE day BETWEEN ? AND ?",
            params![from, to],
            |r| {
                Ok(crate::models::AssistUsage {
                    calls: n(r.get(0)?),
                    tokens_in: n(r.get(1)?),
                    tokens_cached: n(r.get(2)?),
                    tokens_cache_write: n(r.get(3)?),
                    tokens_out: n(r.get(4)?),
                })
            },
        )?)
    }

    /// The nightly retention (P18.30): rows older than [`ASSIST_JOURNAL_KEEP_DAYS`].
    pub fn purge_assist_journal(&self, now: DateTime<Utc>) -> Result<usize> {
        let conn = self.pool.get()?;
        let cutoff = timestamps::format(now - Duration::days(ASSIST_JOURNAL_KEEP_DAYS));
        Ok(conn.execute("DELETE FROM assist_journal WHERE recorded_at < ?", params![cutoff])?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::NamedTempFile;

    /// P18.18: `mails_near` lists the mail on both sides of `at` within the
    /// window, newest first, archived mail too; never `except_key`, nothing
    /// outside the window, nothing for a window of 0.
    #[test]
    fn mails_near_lists_the_mail_within_the_window_on_both_sides() -> Result<()> {
        let temp_db = NamedTempFile::new()?;
        let repo = Repository::new(temp_db.path())?;
        use chrono::SubsecRound;
        let at = (Utc::now() - chrono::Duration::days(3)).trunc_subsecs(3);
        let record = |key: &str, received: Option<DateTime<Utc>>| {
            repo.record_processed_mail(&ProcessedMail {
                internet_message_id: key.into(),
                outcome: "JOBS".into(),
                from_address: Some("a.sender@example.test".into()),
                received_at: received,
                parse_json: Some("{}".into()),
                ..Default::default()
            })
        };
        record("<before@example.test>", Some(at - chrono::Duration::hours(23)))?;
        record("<after@example.test>", Some(at + chrono::Duration::hours(2)))?;
        record("<self@example.test>", Some(at))?;
        record("<too-old@example.test>", Some(at - chrono::Duration::hours(25)))?;
        record("<too-new@example.test>", Some(at + chrono::Duration::hours(25)))?;
        // No received time: its handled time (now) counts, days after `at`.
        record("<undated@example.test>", None)?;
        record("<archived@example.test>", Some(at - chrono::Duration::hours(1)))?;
        assert!(matches!(repo.archive_mail("<archived@example.test>", "desk")?, ArchiveOutcome::Archived(_)));

        let keys: Vec<String> =
            repo.mails_near(at, DEFAULT_DEDUP_WINDOW_HOURS, "<self@example.test>")?.into_iter().map(|m| m.internet_message_id).collect();
        assert_eq!(keys, ["<after@example.test>", "<archived@example.test>", "<before@example.test>"]);
        let near = repo.mails_near(at, DEFAULT_DEDUP_WINDOW_HOURS, "<x@example.test>")?;
        assert_eq!(near.len(), 4, "{near:?}");
        assert_eq!(near[1].received_at, Some(at), "{near:?}");
        assert_eq!(near[1].from_address.as_deref(), Some("a.sender@example.test"));
        assert!(repo.mails_near(at, 0, "<x@example.test>")?.is_empty());
        Ok(())
    }

    /// P11.2b test 2: a share that does not answer the start-up look in time is
    /// not "no marker": the job waits for the watchfolder with its marker, and is
    /// never requeued from scratch (which could deliver it a second time as `_1`).
    #[test]
    fn a_marker_check_that_times_out_makes_the_job_wait_for_the_watchfolder_not_rerun() -> Result<()> {
        use std::time::Duration;
        let temp_db = NamedTempFile::new()?;
        let repo = Repository::new(temp_db.path())?;
        let id = repo
            .enqueue(&NewJob::new("https://example.invalid/v/9", "9_ANNA_TEST", "ANNA"), DEFAULT_DEDUP_WINDOW_HOURS)?
            .job_id();
        assert!(repo.lease_job("host:1:0", 3600)?.is_some());
        assert!(repo.set_stage(id, "host:1:0", JobStage::Deliver)?);
        assert!(repo.mark_delivering(id, "host:1:0", "X:/share/9_ANNA_TEST.mxf", 100)?);
        let attempts = repo.get_job(id)?.unwrap().attempts;

        // The share hangs past the limit; the file may or may not be there.
        let before = Utc::now();
        repo.recover_on_startup_with("host", Duration::from_millis(50), |_, _| {
            std::thread::sleep(Duration::from_secs(2));
            MarkerCheck::Missing
        })?;

        let job = repo.get_job(id)?.unwrap();
        assert!(job.delivery_wait, "requeued from scratch: the video could be delivered twice");
        assert_eq!((job.status, job.stage), (JobStatus::Pending, JobStage::Queued));
        assert_eq!(job.lease_owner, None);
        assert_eq!(job.attempts, attempts);
        assert_eq!((job.ready_path, job.ready_bytes, job.ready_sha256, job.ready_at), (None, None, None, None));
        assert_eq!(job.error_code.as_deref(), Some("DELIVERY_FAILED"));
        let nb = job.not_before.expect("not before");
        assert!(nb >= before + chrono::Duration::seconds(29), "{nb} vs {before}");
        assert_eq!(repo.delivery_marker(id)?, Some(("X:/share/9_ANNA_TEST.mxf".to_string(), 100, false)));
        assert!(repo.parked_job_ids()?.contains(&id));
        Ok(())
    }

    // ------------------------------------------------ P17.6: row by row, and the reaper asks the marker

    const P176_OWNER: &str = "host:1:0";
    const P176_LOOK: std::time::Duration = std::time::Duration::from_secs(5);

    /// A job `n` leased by `P176_OWNER` at DELIVER, with a marker at `marker` of 100 bytes
    /// when given; its lease expired when `expired`, with `attempts` of `max` spent.
    fn p176_job(repo: &Repository, n: u32, marker: Option<&str>, expired: bool, attempts: i32, max: i32) -> Result<i64> {
        let id = repo
            .enqueue(&NewJob::new(format!("https://example.invalid/v/{n}"), format!("{n}_ANNA_TEST"), "ANNA"), DEFAULT_DEDUP_WINDOW_HOURS)?
            .job_id();
        assert_eq!(repo.lease_job(P176_OWNER, 3600)?.map(|j| j.id), Some(id));
        assert!(repo.set_stage(id, P176_OWNER, JobStage::Deliver)?);
        if let Some(path) = marker {
            assert!(repo.mark_delivering(id, P176_OWNER, path, 100)?);
        }
        if expired {
            repo.pool.get()?.execute(
                "UPDATE queue SET lease_expires_at = '2000-01-01T00:00:00.000Z', attempts = ?, max_attempts = ? WHERE id = ?",
                params![attempts, max, id],
            )?;
        }
        Ok(id)
    }

    fn p176_events(repo: &Repository, id: i64) -> Vec<String> {
        repo.get_job_events(id, 100).unwrap().into_iter().map(|e| e.message).collect()
    }

    /// P17.6 test 1: one row whose write fails ended start-up recovery and left
    /// every later row RUNNING; each row is recovered on its own now.
    #[test]
    fn one_row_that_cannot_be_recovered_does_not_stop_the_others() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let temp_db = NamedTempFile::new()?;
        let repo = Repository::new(temp_db.path())?;
        let path = |n: u32| dir.path().join(format!("{n}_ANNA_TEST.mxf")).to_string_lossy().into_owned();
        let first = p176_job(&repo, 41, Some(&path(41)), false, 1, 3)?;
        let second = p176_job(&repo, 42, Some(&path(42)), false, 1, 3)?;
        for n in [41, 42] {
            std::fs::write(path(n), vec![0u8; 100])?;
        }
        repo.pool.get()?.execute_batch(
            "CREATE TRIGGER p176_stuck BEFORE UPDATE ON queue WHEN OLD.url = 'https://example.invalid/v/41'
             BEGIN SELECT RAISE(ABORT, 'row 41 is stuck'); END;",
        )?;

        let report = repo.recover_on_startup_with("host", P176_LOOK, inspect_marker_file)?;
        assert_eq!((report.found, report.finished, report.requeued), (2, 1, 0), "{report:?}");
        assert_eq!(report.failed.iter().map(|f| f.0).collect::<Vec<_>>(), [first], "{report:?}");
        assert!(report.failed[0].1.contains("row 41 is stuck"), "{report:?}");
        assert_eq!(repo.get_job(second)?.unwrap().status, JobStatus::Completed, "a later row was left RUNNING");
        let job = repo.get_job(first)?.unwrap();
        assert_eq!((job.status, job.lease_owner.as_deref()), (JobStatus::Running, Some(P176_OWNER)), "the failed row was half written");
        // The old signature says so.
        let err = repo.recover_on_startup("host").expect_err("a row that could not be recovered reads as success");
        assert!(format!("{err:#}").contains("1 job(s) could not be recovered"), "{err:#}");

        // Tried again once the row can be written: recovered, nothing failed.
        repo.pool.get()?.execute_batch("DROP TRIGGER p176_stuck;")?;
        let report = repo.recover_on_startup_with("host", P176_LOOK, inspect_marker_file)?;
        assert_eq!((report.found, report.finished, report.requeued, report.failed.len()), (1, 1, 0, 0), "{report:?}");
        let job = repo.get_job(first)?.unwrap();
        assert_eq!(job.status, JobStatus::Completed);
        assert_eq!(job.file_path.as_deref(), Some(path(41).as_str()));
        Ok(())
    }

    /// P17.6 test 2: the reaper requeued an expired job at DELIVER without looking
    /// at the watchfolder, so a video already delivered ran again and went on air twice.
    #[test]
    fn the_reaper_finishes_a_video_its_marker_proves_delivered() -> Result<()> {
        let temp_db = NamedTempFile::new()?;
        let repo = Repository::new(temp_db.path())?;
        let delivered = p176_job(&repo, 51, Some("X:/share/51_ANNA_TEST.mxf"), true, 1, 3)?;
        assert_eq!(repo.reap_expired_leases_with(&BusyJobs::new(), P176_LOOK, |path, _| MarkerCheck::Delivered { path })?, (0, 0));
        let job = repo.get_job(delivered)?.unwrap();
        assert_eq!((job.status, job.stage), (JobStatus::Completed, JobStage::Done), "a delivered video was requeued");
        assert_eq!(job.file_path.as_deref(), Some("X:/share/51_ANNA_TEST.mxf"));
        assert_eq!((job.lease_owner, job.lease_expires_at), (None, None));
        assert!(
            p176_events(&repo, delivered)
                .iter()
                .any(|m| m.starts_with("Recovered after an expired lease: already delivered to the watchfolder as 51_ANNA_TEST.mxf")),
            "{:?}",
            p176_events(&repo, delivered)
        );
        assert!(repo.lease_job("host:1:1", 60)?.is_none(), "the finished job can be leased again");

        // A recorded delivery: finished without a look at the folder (a look would say Missing).
        let recorded = p176_job(&repo, 52, Some("X:/share/52_ANNA_TEST.mxf"), false, 1, 3)?;
        assert!(repo.set_delivered_file(recorded, P176_OWNER, "X:/share/52_ANNA_TEST.mxf", 3.0)?);
        repo.pool.get()?.execute(
            "UPDATE queue SET lease_expires_at = '2000-01-01T00:00:00.000Z' WHERE id = ?",
            params![recorded],
        )?;
        assert_eq!(repo.reap_expired_leases_with(&BusyJobs::new(), P176_LOOK, |_, _| MarkerCheck::Missing)?, (0, 0));
        let job = repo.get_job(recorded)?.unwrap();
        assert_eq!(job.status, JobStatus::Completed, "a recorded delivery was requeued");
        assert_eq!(job.file_path.as_deref(), Some("X:/share/52_ANNA_TEST.mxf"));
        assert!(
            p176_events(&repo, recorded).iter().any(|m| m.starts_with("Recovered after an expired lease: already delivered as 52_ANNA_TEST.mxf")),
            "{:?}",
            p176_events(&repo, recorded)
        );
        assert!(repo.lease_job("host:1:1", 60)?.is_none());
        Ok(())
    }

    /// P17.6 test 3: a share that cannot answer makes an expired row wait for the
    /// watchfolder, whatever its attempts: never a run from scratch, never review.
    #[test]
    fn the_reaper_makes_a_row_wait_when_the_share_cannot_answer() -> Result<()> {
        let temp_db = NamedTempFile::new()?;
        let repo = Repository::new(temp_db.path())?;
        let unknown: fn(String, u64) -> MarkerCheck =
            |path, _| MarkerCheck::Unknown { path, reason: "the test share is down".to_string() };
        for (n, attempts) in [(61u32, 1), (62, 3)] {
            let path = format!("X:/share/{n}_ANNA_TEST.mxf");
            let id = p176_job(&repo, n, Some(&path), true, attempts, 3)?;
            let before = Utc::now();
            assert_eq!(repo.reap_expired_leases_with(&BusyJobs::new(), P176_LOOK, unknown)?, (1, 0), "job {n}");
            let job = repo.get_job(id)?.unwrap();
            assert_eq!((job.status, job.stage), (JobStatus::Pending, JobStage::Queued), "job {n}");
            assert!(job.delivery_wait, "job {n}: requeued from scratch, the video could go on air twice");
            assert_eq!(job.lease_owner, None);
            assert_eq!(job.error_code.as_deref(), Some("DELIVERY_FAILED"));
            let nb = job.not_before.expect("not before");
            assert!(nb >= before + chrono::Duration::seconds(29) && nb <= Utc::now() + chrono::Duration::seconds(31), "{nb}");
            assert_eq!(repo.delivery_marker(id)?, Some((path.clone(), 100, false)), "job {n}: the marker was cleared");
            let line = format!("The lease expired while delivering {n}_ANNA_TEST.mxf; waiting for the watchfolder to answer");
            assert!(p176_events(&repo, id).contains(&line), "{:?}", p176_events(&repo, id));
            assert_eq!(job.error_message.as_deref(), Some(line.as_str()));
        }
        Ok(())
    }

    /// P17.6 test 4: a foreign file at the marker keeps the reaper's old outcome;
    /// a row without a marker is never looked at.
    #[test]
    fn the_reaper_keeps_its_old_outcome_for_a_foreign_file_and_no_marker() -> Result<()> {
        let temp_db = NamedTempFile::new()?;
        let repo = Repository::new(temp_db.path())?;
        let foreign: fn(String, u64) -> MarkerCheck = |path, _| MarkerCheck::WrongSize { path, found: 7, expected: 100 };
        let id = p176_job(&repo, 72, Some("X:/share/72_ANNA_TEST.mxf"), true, 1, 3)?;
        assert_eq!(repo.reap_expired_leases_with(&BusyJobs::new(), P176_LOOK, foreign)?, (1, 0));
        let job = repo.get_job(id)?.unwrap();
        assert_eq!((job.status, job.delivery_wait), (JobStatus::Pending, false));
        assert!(p176_events(&repo, id).iter().any(|m| m == "Lease expired; requeued (attempt 1/3)"), "{:?}", p176_events(&repo, id));
        // The requeued row is set aside, so the next `p176_job` leases its own job.
        repo.pool.get()?.execute("UPDATE queue SET status = 'CANCELLED' WHERE id = ?", params![id])?;

        let id = p176_job(&repo, 82, Some("X:/share/82_ANNA_TEST.mxf"), true, 3, 3)?;
        assert_eq!(repo.reap_expired_leases_with(&BusyJobs::new(), P176_LOOK, foreign)?, (0, 1));
        let job = repo.get_job(id)?.unwrap();
        assert_eq!((job.status, job.error_code.as_deref()), (JobStatus::RequiresReview, Some("LEASE_EXPIRED")));

        // No marker: not looked at (a look would say delivered and finish it).
        let id = p176_job(&repo, 79, None, true, 1, 3)?;
        assert_eq!(repo.reap_expired_leases_with(&BusyJobs::new(), P176_LOOK, |path, _| MarkerCheck::Delivered { path })?, (1, 0));
        let job = repo.get_job(id)?.unwrap();
        assert_eq!((job.status, job.delivery_wait), (JobStatus::Pending, false));
        Ok(())
    }

    /// P17.68: an expired row cut between its marker and the recorded delivery,
    /// whose file the watchfolder answers it does not have, was requeued from its
    /// link; if Dalet had taken the file, that put a second copy on air. It goes to
    /// review for MCR to check Dalet, whatever its attempts, and is never leased again
    /// on its own.
    #[test]
    fn the_reaper_sends_a_missing_marker_file_to_review_to_check_dalet() -> Result<()> {
        let temp_db = NamedTempFile::new()?;
        let repo = Repository::new(temp_db.path())?;
        let missing: fn(String, u64) -> MarkerCheck = |_, _| MarkerCheck::Missing;
        for (n, attempts) in [(71u32, 1), (73, 3)] {
            let path = format!("X:/share/{n}_ANNA_TEST.mxf");
            let id = p176_job(&repo, n, Some(&path), true, attempts, 3)?;
            assert_eq!(repo.reap_expired_leases_with(&BusyJobs::new(), P176_LOOK, missing)?, (0, 1), "job {n}");
            let job = repo.get_job(id)?.unwrap();
            assert_eq!((job.status, job.error_code.as_deref()), (JobStatus::RequiresReview, Some("DELIVERY_UNCONFIRMED")), "job {n}");
            let msg = format!(
                "The delivery of {n}_ANNA_TEST.mxf was interrupted and the file is not in the watchfolder now. Check Dalet for {n}_ANNA_TEST.mxf before retrying"
            );
            assert_eq!(job.error_message.as_deref(), Some(msg.as_str()));
            assert_eq!((job.lease_owner, job.attempts, job.delivery_wait), (None, attempts, false), "job {n}");
            assert_eq!(repo.delivery_marker(id)?, Some((path.clone(), 100, false)), "job {n}: the marker was cleared");
            let events = p176_events(&repo, id);
            assert!(events.contains(&msg), "{events:?}");
            assert!(events.iter().all(|m| !m.contains("requeued")), "{events:?}");
            assert!(repo.lease_job("host:1:1", 60)?.is_none(), "job {n}: leased again after the reaper");
        }
        Ok(())
    }

    // ------------------------------------------------ P17.63: an MCR re-run of a link that has a twin

    fn p1763_job(repo: &Repository, url: &str, n: u32, journalist: &str, status: JobStatus) -> Result<i64> {
        let id = repo.enqueue(&NewJob::new(url, format!("{n}_{journalist}_TEST"), journalist), 0)?.job_id();
        repo.update_job_status(id, status, None, None, None)?;
        Ok(id)
    }

    /// The columns an MCR action changes, to prove a refusal changed nothing.
    fn p1763_row(repo: &Repository, id: i64) -> Result<(String, String, Option<String>, bool, String)> {
        Ok(repo.pool.get()?.query_row(
            "SELECT status, url, url_normalized, human_touched, updated_at FROM queue WHERE id = ?",
            params![id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
        )?)
    }

    /// P17.63: job 1 waits in review; the link is re-sent, job 2 runs and delivers;
    /// «Δοκιμή ξανά» on job 1 put a second file on air. Refused now, with job 2's id.
    #[test]
    fn a_retry_of_a_job_whose_link_has_a_twin_is_refused_with_the_twins_id() -> Result<()> {
        let temp_db = NamedTempFile::new()?;
        let repo = Repository::new(temp_db.path())?;
        let url = "https://example.invalid/p1763/a";
        let first = p1763_job(&repo, url, 1, "ANNA", JobStatus::RequiresReview)?;
        for (n, status) in [(2u32, JobStatus::Completed), (3, JobStatus::Pending), (4, JobStatus::Running), (5, JobStatus::CompletedManual)] {
            let twin = p1763_job(&repo, url, n, "ANNA", status)?;
            let before = p1763_row(&repo, first)?;
            assert_eq!(repo.retry_job_outcome(first, None)?, RunAgain::Twin(twin), "twin {}", status.as_str());
            assert_eq!(p1763_row(&repo, first)?, before, "a refused retry changed job 1");
            assert!(!repo.retry_job(first, None)?);
            repo.update_job_status(twin, JobStatus::Failed, None, None, None)?;
        }
        // A delivery for another journalist counts too (the second-chance rule).
        let other = p1763_job(&repo, url, 6, "BETA", JobStatus::Completed)?;
        assert_eq!(repo.retry_job_outcome(first, None)?, RunAgain::Twin(other));
        // A delivery older than the window does not.
        repo.pool.get()?.execute(
            "UPDATE queue SET completed_at = '2000-01-01T00:00:00.000Z', updated_at = '2000-01-01T00:00:00.000Z' WHERE id = ?",
            params![other],
        )?;
        assert_eq!(repo.retry_job_outcome(first, None)?, RunAgain::Queued);
        assert_eq!(repo.get_job(first)?.unwrap().status, JobStatus::Pending);
        Ok(())
    }

    /// P17.63: jobs in a status the duplicate rule ignores do not block a retry,
    /// and the job is never its own twin.
    #[test]
    fn a_retry_is_not_blocked_by_an_ignored_status_or_by_the_job_itself() -> Result<()> {
        let temp_db = NamedTempFile::new()?;
        let repo = Repository::new(temp_db.path())?;
        let url = "https://example.invalid/p1763/b";
        let first = p1763_job(&repo, url, 1, "ANNA", JobStatus::Failed)?;
        for (n, status) in [(2u32, JobStatus::Failed), (3, JobStatus::Cancelled), (4, JobStatus::RequiresReview), (5, JobStatus::ManualDownload)] {
            p1763_job(&repo, url, n, "ANNA", status)?;
        }
        // An approval wait for another journalist is not a twin either (enqueue's rule).
        p1763_job(&repo, url, 6, "BETA", JobStatus::AwaitingApproval)?;
        assert_eq!(repo.retry_job_outcome(first, None)?, RunAgain::Queued);
        assert_eq!(repo.get_job(first)?.unwrap().status, JobStatus::Pending);
        // Retried again while PENDING itself: not its own twin.
        assert_eq!(repo.retry_job_outcome(first, None)?, RunAgain::Queued);
        // A running job is refused as before, twin or not.
        p1763_job(&repo, "https://example.invalid/p1763/c", 8, "ANNA", JobStatus::Completed)?;
        let running = p1763_job(&repo, "https://example.invalid/p1763/c", 7, "ANNA", JobStatus::Running)?;
        assert_eq!(repo.retry_job_outcome(running, None)?, RunAgain::NotAllowed);
        Ok(())
    }

    /// P17.63: «Χρήση αυτού του συνδέσμου» with a link another job already has is
    /// refused and the job keeps its own link; another link works as before.
    #[test]
    fn using_a_link_another_job_has_is_refused_and_the_old_link_is_kept() -> Result<()> {
        let temp_db = NamedTempFile::new()?;
        let repo = Repository::new(temp_db.path())?;
        let first = p1763_job(&repo, "https://example.invalid/p1763/old", 1, "ANNA", JobStatus::RequiresReview)?;
        let twin = p1763_job(&repo, "https://example.invalid/p1763/new", 2, "ANNA", JobStatus::Completed)?;
        let before = p1763_row(&repo, first)?;
        assert_eq!(repo.retry_job_outcome(first, Some("https://example.invalid/p1763/new"))?, RunAgain::Twin(twin));
        assert_eq!(p1763_row(&repo, first)?, before, "a refused override changed job 1");
        assert_eq!(repo.retry_job_outcome(first, Some("https://example.invalid/p1763/other"))?, RunAgain::Queued);
        let job = repo.get_job(first)?.unwrap();
        assert_eq!((job.status, job.url.as_str()), (JobStatus::Pending, "https://example.invalid/p1763/other"));
        Ok(())
    }

    /// P17.63: «Νέα λήψη» of a delivered job whose link another job has queued,
    /// running or delivered is refused; without a twin it works, and the delivered
    /// job is never its own twin.
    #[test]
    fn a_new_download_of_a_link_with_a_twin_is_refused_with_the_twins_id() -> Result<()> {
        let temp_db = NamedTempFile::new()?;
        let repo = Repository::new(temp_db.path())?;
        let url = "https://example.invalid/p1763/d";
        let first = p1763_job(&repo, url, 1, "ANNA", JobStatus::Completed)?;
        for (n, status) in [(2u32, JobStatus::Pending), (3, JobStatus::Running), (4, JobStatus::Completed)] {
            let twin = p1763_job(&repo, url, n, "BETA", status)?;
            let before = p1763_row(&repo, first)?;
            assert_eq!(repo.redownload_job_outcome(first)?, RunAgain::Twin(twin), "twin {}", status.as_str());
            assert_eq!(p1763_row(&repo, first)?, before, "a refused new download changed job 1");
            assert!(!repo.redownload_job(first)?);
            repo.update_job_status(twin, JobStatus::Cancelled, None, None, None)?;
        }
        assert_eq!(repo.redownload_job_outcome(first)?, RunAgain::Queued);
        assert_eq!(repo.get_job(first)?.unwrap().status, JobStatus::Pending);
        assert_eq!(repo.redownload_job_outcome(first)?, RunAgain::NotAllowed, "not a delivered job any more");
        Ok(())
    }

    /// P17.63 fold-in: job 2 was cut at DELIVER and Dalet took the file; recovery sent
    /// it to "check Dalet". MCR retries job 1 (same link, in review for another reason):
    /// refused with job 2's id. An ordinary review row is not a twin.
    #[test]
    fn a_retry_is_refused_while_a_twin_may_already_be_in_dalet() -> Result<()> {
        let temp_db = NamedTempFile::new()?;
        let repo = Repository::new(temp_db.path())?;
        let url = "https://example.invalid/p1763/dalet";
        let first = p1763_job(&repo, url, 1, "ANNA", JobStatus::RequiresReview)?;
        // An ordinary review row with the same link (no delivery attempted) does not block.
        let plain = repo.enqueue(&NewJob::new(url, "3_ANNA_TEST", "ANNA"), 0)?.job_id();
        assert_eq!(repo.lease_job(P176_OWNER, 3600)?.map(|j| j.id), Some(plain));
        assert!(repo.finish(plain, P176_OWNER, JobStatus::RequiresReview, Some("NO_VIDEO_FOUND"), Some("none"), None)?);
        assert_eq!(repo.retry_job_outcome(first, None)?, RunAgain::Queued, "an ordinary review row blocked");
        repo.update_job_status(first, JobStatus::RequiresReview, None, None, None)?;

        let cut = repo.enqueue(&NewJob::new(url, "2_ANNA_TEST", "ANNA"), 0)?.job_id();
        assert_eq!(repo.lease_job(P176_OWNER, 3600)?.map(|j| j.id), Some(cut));
        assert!(repo.set_stage(cut, P176_OWNER, JobStage::Deliver)?);
        assert!(repo.mark_delivering(cut, P176_OWNER, "X:/share/2_ANNA_TEST.mxf", 100)?);
        repo.recover_on_startup_with("host", P176_LOOK, |_, _| MarkerCheck::Missing)?;
        assert_eq!(repo.get_job(cut)?.unwrap().error_code.as_deref(), Some("DELIVERY_UNCONFIRMED"));

        let before_refusal = p1763_row(&repo, first)?;
        assert_eq!(repo.retry_job_outcome(first, None)?, RunAgain::Twin(cut));
        assert_eq!(p1763_row(&repo, first)?, before_refusal, "a refused retry changed job 1");
        // A review row with a delivered file recorded by an earlier attempt blocks too.
        let delivered = p1763_job(&repo, "https://example.invalid/p1763/file", 4, "ANNA", JobStatus::Completed)?;
        let earlier = p1763_job(&repo, "https://example.invalid/p1763/file", 5, "ANNA", JobStatus::RequiresReview)?;
        repo.update_job_status(earlier, JobStatus::RequiresReview, None, Some("X:/share/5_ANNA_TEST.mxf"), None)?;
        assert_eq!(repo.redownload_job_outcome(delivered)?, RunAgain::Twin(earlier));
        Ok(())
    }

    /// P17.68: start-up recovery of a row that does not wait, whose marker file the
    /// watchfolder answers it does not have: review to check Dalet, never PENDING.
    #[test]
    fn start_up_recovery_sends_a_missing_marker_file_to_review_to_check_dalet() -> Result<()> {
        let temp_db = NamedTempFile::new()?;
        let repo = Repository::new(temp_db.path())?;
        let path = "X:/share/75_ANNA_TEST.mxf";
        let id = p176_job(&repo, 75, Some(path), false, 1, 3)?;
        let attempts = repo.get_job(id)?.unwrap().attempts;
        let report = repo.recover_on_startup_with("host", P176_LOOK, |_, _| MarkerCheck::Missing)?;
        assert_eq!((report.found, report.requeued, report.reviewed, report.finished), (1, 0, 1, 0), "{report:?}");
        let job = repo.get_job(id)?.unwrap();
        assert_eq!((job.status, job.error_code.as_deref()), (JobStatus::RequiresReview, Some("DELIVERY_UNCONFIRMED")));
        assert_eq!((job.lease_owner, job.attempts, job.delivery_wait), (None, attempts, false));
        assert_eq!(repo.delivery_marker(id)?, Some((path.to_string(), 100, false)));
        assert!(repo.lease_job("host:1:1", 60)?.is_none(), "requeued after the restart");
        Ok(())
    }

    /// What the test's marker look does while the reaper waits on it (P17.6 test 5).
    static P176_HOOK: std::sync::Mutex<Option<Box<dyn Fn() + Send>>> = std::sync::Mutex::new(None);

    fn p176_look_with_hook(path: String, _: u64) -> MarkerCheck {
        if let Some(hook) = P176_HOOK.lock().unwrap().as_ref() {
            hook();
        }
        if path.ends_with("_DELIVERED.mxf") {
            MarkerCheck::Delivered { path }
        } else {
            MarkerCheck::Missing
        }
    }

    /// P17.6 test 5: the reaper no longer holds one transaction from its SELECT to
    /// its UPDATEs; a run that renewed its lease, finished or wrote another marker
    /// while the share was asked is left exactly as that run left it.
    #[test]
    fn a_row_that_changed_while_the_share_was_asked_is_not_reaped() -> Result<()> {
        let temp_db = NamedTempFile::new()?;
        let repo = Repository::new(temp_db.path())?;
        let reaper_wrote = |id: i64| {
            p176_events(&repo, id).iter().any(|m| m.contains("Lease expired") || m.contains("expired lease"))
        };

        // The run's heartbeat renews the lease.
        let renewed = p176_job(&repo, 81, Some("X:/share/81_ANNA_TEST.mxf"), true, 1, 3)?;
        let r = repo.clone();
        *P176_HOOK.lock().unwrap() = Some(Box::new(move || assert!(r.heartbeat(renewed, P176_OWNER, 3600).unwrap())));
        let reaped = repo.reap_expired_leases_with(&BusyJobs::new(), P176_LOOK, p176_look_with_hook);
        *P176_HOOK.lock().unwrap() = None;
        assert_eq!(reaped?, (0, 0));
        let job = repo.get_job(renewed)?.unwrap();
        assert_eq!((job.status, job.lease_owner.as_deref()), (JobStatus::Running, Some(P176_OWNER)), "a renewed lease was reaped");
        assert!(job.lease_expires_at.is_some_and(|t| t > Utc::now()));
        assert!(!reaper_wrote(renewed));
        repo.pool.get()?.execute("UPDATE queue SET status = 'CANCELLED' WHERE id = ?", params![renewed])?;

        // The run finishes on its own.
        let finished = p176_job(&repo, 82, Some("X:/share/82_DELIVERED.mxf"), true, 1, 3)?;
        let r = repo.clone();
        *P176_HOOK.lock().unwrap() = Some(Box::new(move || {
            assert!(r.finish(finished, P176_OWNER, JobStatus::Completed, None, None, Some("X:/share/82_DELIVERED.mxf")).unwrap())
        }));
        let reaped = repo.reap_expired_leases_with(&BusyJobs::new(), P176_LOOK, p176_look_with_hook);
        *P176_HOOK.lock().unwrap() = None;
        assert_eq!(reaped?, (0, 0));
        let job = repo.get_job(finished)?.unwrap();
        assert_eq!((job.status, job.lease_owner), (JobStatus::Completed, None), "the run's own finish was overwritten");
        assert!(!reaper_wrote(finished), "{:?}", p176_events(&repo, finished));

        // The run writes another marker (its lease still expired).
        let remarked = p176_job(&repo, 83, Some("X:/share/83_ANNA_TEST.mxf"), true, 1, 3)?;
        let r = repo.clone();
        *P176_HOOK.lock().unwrap() =
            Some(Box::new(move || assert!(r.mark_delivering(remarked, P176_OWNER, "X:/share/83_ANNA_TEST_1.mxf", 100).unwrap())));
        let reaped = repo.reap_expired_leases_with(&BusyJobs::new(), P176_LOOK, p176_look_with_hook);
        *P176_HOOK.lock().unwrap() = None;
        assert_eq!(reaped?, (0, 0));
        let job = repo.get_job(remarked)?.unwrap();
        assert_eq!(job.status, JobStatus::Running, "a row judged on a stale marker");
        assert_eq!(repo.delivery_marker(remarked)?, Some(("X:/share/83_ANNA_TEST_1.mxf".to_string(), 100, false)));
        assert!(!reaper_wrote(remarked));
        Ok(())
    }

    /// What the test's marker look does while start-up recovery waits on it (its own
    /// hook, so this test and the reaper's never share one when run in parallel).
    static P176_RECOVERY_HOOK: std::sync::Mutex<Option<Box<dyn Fn() + Send>>> = std::sync::Mutex::new(None);

    fn p176_recovery_look(_: String, _: u64) -> MarkerCheck {
        if let Some(hook) = P176_RECOVERY_HOOK.lock().unwrap().as_ref() {
            hook();
        }
        MarkerCheck::Missing
    }

    /// P17.6 round 2: the panels are up during start-up recovery, and a marker look
    /// can take 15 s. A job MCR cancelled meanwhile was turned back into PENDING by
    /// recovery's plain UPDATE; a row whose marker changed was judged on the old one.
    #[test]
    fn a_row_that_changed_while_recovery_asked_the_share_is_left_alone() -> Result<()> {
        let temp_db = NamedTempFile::new()?;
        let repo = Repository::new(temp_db.path())?;

        // (a) MCR cancels the job (it is before DELIVER) while the share is asked.
        let cancelled = p176_job(&repo, 101, Some("X:/share/101_ANNA_TEST.mxf"), false, 1, 3)?;
        assert!(repo.set_stage(cancelled, P176_OWNER, JobStage::Transcode)?);
        let r = repo.clone();
        *P176_RECOVERY_HOOK.lock().unwrap() =
            Some(Box::new(move || assert_eq!(r.cancel_job(cancelled).unwrap(), CancelOutcome::Cancelled)));
        let report = repo.recover_on_startup_with("host", P176_LOOK, p176_recovery_look);
        *P176_RECOVERY_HOOK.lock().unwrap() = None;
        let report = report?;
        assert_eq!((report.found, report.skipped, report.requeued, report.finished), (1, 1, 0, 0), "{report:?}");
        assert!(report.failed.is_empty(), "{report:?}");
        assert_eq!(repo.get_job(cancelled)?.unwrap().status, JobStatus::Cancelled, "recovery undid MCR's cancel");
        assert!(
            p176_events(&repo, cancelled).iter().all(|m| !m.starts_with("Recovered after")),
            "{:?}",
            p176_events(&repo, cancelled)
        );

        // (b) The run's marker changes while the share is asked.
        let remarked = p176_job(&repo, 102, Some("X:/share/102_ANNA_TEST.mxf"), false, 1, 3)?;
        let r = repo.clone();
        *P176_RECOVERY_HOOK.lock().unwrap() =
            Some(Box::new(move || assert!(r.mark_delivering(remarked, P176_OWNER, "X:/share/102_ANNA_TEST_1.mxf", 100).unwrap())));
        let report = repo.recover_on_startup_with("host", P176_LOOK, p176_recovery_look);
        *P176_RECOVERY_HOOK.lock().unwrap() = None;
        let report = report?;
        assert_eq!((report.found, report.skipped, report.requeued, report.failed.len()), (1, 1, 0, 0), "{report:?}");
        assert_eq!(repo.get_job(remarked)?.unwrap().status, JobStatus::Running, "judged on a stale marker");
        assert_eq!(repo.delivery_marker(remarked)?, Some(("X:/share/102_ANNA_TEST_1.mxf".to_string(), 100, false)));
        Ok(())
    }

    /// P17.6 test 6: one expired row that cannot be written ended the whole reaper
    /// tick; the others are still reaped.
    #[test]
    fn one_row_that_cannot_be_reaped_does_not_stop_the_others() -> Result<()> {
        let temp_db = NamedTempFile::new()?;
        let repo = Repository::new(temp_db.path())?;
        let first = p176_job(&repo, 91, None, true, 1, 3)?;
        let second = p176_job(&repo, 92, None, true, 1, 3)?;
        repo.pool.get()?.execute_batch(
            "CREATE TRIGGER p176_stuck BEFORE UPDATE ON queue WHEN OLD.url = 'https://example.invalid/v/91'
             BEGIN SELECT RAISE(ABORT, 'row 91 is stuck'); END;",
        )?;
        assert_eq!(repo.reap_expired_leases_with(&BusyJobs::new(), P176_LOOK, |_, _| MarkerCheck::Missing)?, (1, 0));
        assert_eq!(repo.get_job(second)?.unwrap().status, JobStatus::Pending, "a later row was not reaped");
        assert_eq!(repo.get_job(first)?.unwrap().status, JobStatus::Running);
        assert!(p176_events(&repo, first).iter().all(|m| !m.contains("Lease expired")), "the failed row was half written");
        Ok(())
    }

    /// Every column of job `id` and its events, to prove nothing at all was written.
    fn p258_all(repo: &Repository, id: i64) -> Result<(Vec<rusqlite::types::Value>, Vec<String>)> {
        let row = repo.pool.get()?.query_row("SELECT * FROM queue WHERE id = ?", params![id], |r| {
            (0..r.as_ref().column_count()).map(|i| r.get(i)).collect()
        })?;
        Ok((row, p176_events(repo, id)))
    }

    /// How often [`p258_delivered`] was asked (that test's alone).
    static P258_LOOKS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

    fn p258_delivered(path: String, _: u64) -> MarkerCheck {
        P258_LOOKS.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        MarkerCheck::Delivered { path }
    }

    /// P25.8: after the computer slept, the reaper gave a job away whose run still
    /// worked on it. A busy job is not looked at nor written; any other is reaped,
    /// and the busy one too once its run is over.
    #[test]
    fn the_reaper_leaves_a_job_whose_run_still_works_here() -> Result<()> {
        let looks = || P258_LOOKS.load(std::sync::atomic::Ordering::SeqCst);
        let temp_db = NamedTempFile::new()?;
        let repo = Repository::new(temp_db.path())?;
        let working = p176_job(&repo, 111, Some("X:/share/111_ANNA_TEST.mxf"), true, 1, 3)?;
        let left = p176_job(&repo, 112, None, true, 1, 3)?;
        let busy = BusyJobs::new();
        let guard = busy.guard(working, P176_OWNER);
        let before = p258_all(&repo, working)?;

        assert_eq!(repo.reap_expired_leases_with(&busy, P176_LOOK, p258_delivered)?, (1, 0));
        assert_eq!(p258_all(&repo, working)?, before, "a job its run still works on was written");
        assert_eq!(looks(), 0, "the watchfolder was asked about a job its run still works on");
        assert_eq!(repo.get_job(left)?.unwrap().status, JobStatus::Pending, "a job no run works on was not requeued");

        drop(guard);
        assert_eq!(repo.reap_expired_leases_with(&busy, P176_LOOK, p258_delivered)?, (0, 0));
        assert_eq!(looks(), 1);
        assert_eq!(repo.get_job(working)?.unwrap().status, JobStatus::Completed, "not reaped after its run was over");
        Ok(())
    }

    /// P25.8: neither spent attempts nor the age limit (P25.7) sends a busy job to
    /// review; nor is one given away that is busy only under an earlier owner, whose
    /// run lost the lease and still uses the workspace.
    #[test]
    fn the_reaper_leaves_a_busy_job_whatever_its_attempts_age_and_owner() -> Result<()> {
        let temp_db = NamedTempFile::new()?;
        let repo = Repository::new(temp_db.path())?;
        let spent = p176_job(&repo, 121, None, true, 3, 3)?;
        let old = p176_job(&repo, 122, None, true, 1, 3)?;
        repo.pool.get()?.execute("UPDATE queue SET created_at = '2000-01-01T00:00:00.000Z' WHERE id = ?", params![old])?;
        let stopping = p176_job(&repo, 123, None, true, 1, 3)?;
        let busy = BusyJobs::new();
        let guards = [busy.guard(spent, P176_OWNER), busy.guard(old, P176_OWNER), busy.guard(stopping, "host:1:earlier")];
        let all = || [spent, old, stopping].iter().map(|id| p258_all(&repo, *id)).collect::<Result<Vec<_>>>();
        let before = all()?;

        assert_eq!(repo.reap_expired_leases_except(&busy)?, (0, 0));
        assert_eq!(all()?, before, "a busy job was written");

        // Their runs over, the usual limits judge them.
        drop(guards);
        assert_eq!(repo.reap_expired_leases_except(&busy)?, (1, 2));
        for (id, status) in [(spent, JobStatus::RequiresReview), (old, JobStatus::RequiresReview), (stopping, JobStatus::Pending)] {
            assert_eq!(repo.get_job(id)?.unwrap().status, status, "job {id}");
        }
        Ok(())
    }

    /// P11.8: settling a delivery cut short by a panic is the lease holder's
    /// alone, and a file of another size is not taken as this job's video.
    #[test]
    fn a_delivery_cut_short_by_a_panic_is_settled_only_by_its_lease_holder() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let temp_db = NamedTempFile::new()?;
        let repo = Repository::new(temp_db.path())?;
        let id = repo
            .enqueue(&NewJob::new("https://example.invalid/v/11", "11_ANNA_TEST", "ANNA"), DEFAULT_DEDUP_WINDOW_HOURS)?
            .job_id();
        assert!(repo.lease_job("host:1:0", 3600)?.is_some());
        assert!(repo.set_stage(id, "host:1:0", JobStage::Deliver)?);
        let path = dir.path().join("11_ANNA_TEST.mxf");
        assert!(repo.mark_delivering(id, "host:1:0", &path.to_string_lossy(), 100)?);
        std::fs::write(&path, vec![0u8; 100])?;

        // Another owner: nothing written, although the file proves the delivery.
        assert_eq!(repo.settle_after_delivery_panic(id, "host:1:9")?, DeliverySettled::NotOurs);
        let job = repo.get_job(id)?.unwrap();
        assert_eq!((job.status, job.lease_owner.as_deref()), (JobStatus::Running, Some("host:1:0")));

        // A file of another size at the marker: review, the marker kept, never requeued.
        std::fs::write(&path, vec![0u8; 50])?;
        assert_eq!(repo.settle_after_delivery_panic(id, "host:1:0")?, DeliverySettled::Review);
        let job = repo.get_job(id)?.unwrap();
        assert_eq!(job.status, JobStatus::RequiresReview);
        assert_eq!(job.error_code.as_deref(), Some("DELIVERY_UNCONFIRMED"));
        assert_eq!(job.lease_owner, None);
        let marker: Option<String> = repo.pool.get()?.query_row("SELECT delivering_to FROM queue WHERE id = ?", params![id], |r| r.get(0))?;
        assert_eq!(marker.as_deref(), Some(path.to_string_lossy().as_ref()), "the marker MCR needs was cleared");
        let events = repo.get_job_events(id, 50)?;
        assert!(events.iter().any(|e| e.message.contains("has a file of 50 bytes there, not the 100")), "{events:?}");
        // Settled once: a second call writes nothing.
        assert_eq!(repo.settle_after_delivery_panic(id, "host:1:0")?, DeliverySettled::NotOurs);
        Ok(())
    }

    /// P17.5: a finish or a requeue whose history line cannot be written did
    /// happen all the same; an `Err` sent a delivered job to review.
    #[test]
    fn a_finish_or_requeue_whose_event_cannot_be_written_still_happened() -> Result<()> {
        let temp_db = NamedTempFile::new()?;
        let repo = Repository::new(temp_db.path())?;
        let finished = repo
            .enqueue(&NewJob::new("https://example.invalid/v/31", "31_ANNA_TEST", "ANNA"), DEFAULT_DEDUP_WINDOW_HOURS)?
            .job_id();
        let requeued = repo
            .enqueue(&NewJob::new("https://example.invalid/v/32", "32_ANNA_TEST", "ANNA"), DEFAULT_DEDUP_WINDOW_HOURS)?
            .job_id();
        let waiting = repo
            .enqueue(&NewJob::new("https://example.invalid/v/33", "33_ANNA_TEST", "ANNA"), DEFAULT_DEDUP_WINDOW_HOURS)?
            .job_id();
        let rerun = repo
            .enqueue(&NewJob::new("https://example.invalid/v/34", "34_ANNA_TEST", "ANNA"), DEFAULT_DEDUP_WINDOW_HOURS)?
            .job_id();
        for id in [finished, requeued, waiting, rerun] {
            assert_eq!(repo.lease_job("host:1:0", 3600)?.map(|j| j.id), Some(id));
        }
        assert!(repo.park_for_delivery(waiting, "host:1:0", "C:/temp/jobs/33/out.mxf", 100, "ab", 12.0)?);
        repo.pool.get()?.execute_batch(
            "CREATE TRIGGER p175_no_events BEFORE INSERT ON job_events BEGIN SELECT RAISE(ABORT, 'no events'); END;",
        )?;
        assert!(repo.record_event(finished, "INFO", None, "probe").is_err(), "the trigger does not stop events");

        assert!(repo.finish(finished, "host:1:0", JobStatus::Completed, None, None, None)?);
        let job = repo.get_job(finished)?.unwrap();
        assert_eq!(job.status, JobStatus::Completed);
        assert_eq!((job.lease_owner, job.lease_expires_at), (None, None));

        assert!(repo.requeue_after(requeued, "host:1:0", Duration::seconds(30), "PIPELINE_FAILED", "database is locked")?);
        let job = repo.get_job(requeued)?.unwrap();
        assert_eq!(job.status, JobStatus::Pending);
        assert_eq!(job.lease_owner, None);
        assert_eq!(job.error_code.as_deref(), Some("PIPELINE_FAILED"));

        // The video waits for the watchfolder: back in the queue, still waiting.
        assert!(repo.requeue_waiting_delivery(waiting, "host:1:0", Duration::seconds(30), "Watchfolder not reachable")?);
        let job = repo.get_job(waiting)?.unwrap();
        assert_eq!((job.status, job.lease_owner), (JobStatus::Pending, None));
        assert!(job.delivery_wait);
        assert_eq!(job.error_code.as_deref(), Some("DELIVERY_FAILED"));

        // The waiting video is gone: back in the queue to run again from its link.
        assert!(repo.requeue_for_rerun(rerun, "host:1:0", "The parked video is missing")?);
        let job = repo.get_job(rerun)?.unwrap();
        assert_eq!((job.status, job.lease_owner), (JobStatus::Pending, None));
        assert!(!job.delivery_wait);
        assert_eq!(job.error_message.as_deref(), Some("The parked video is missing"));
        Ok(())
    }

    #[test]
    fn a_watchfolder_that_does_not_answer_in_time_is_unknown_not_absent() {
        use std::time::Duration;
        let slow = run_with_timeout(Duration::from_millis(100), || {
            std::thread::sleep(Duration::from_secs(2));
            MarkerCheck::Missing
        });
        assert!(slow.is_none(), "a hanging look was waited for");
        let quick = run_with_timeout(Duration::from_secs(5), || MarkerCheck::Missing);
        assert!(matches!(quick, Some(MarkerCheck::Missing)));
    }

    #[test]
    fn a_login_attempt_stores_at_most_254_characters_of_the_email() -> Result<()> {
        let temp_db = NamedTempFile::new()?;
        let repo = Repository::new(temp_db.path())?;
        // Multi-byte characters: a byte cut at 254 would split one.
        let huge = "\u{3a9}".repeat(30_000); // 60 KB
        repo.record_login_attempt(Some(&huge), Some("10.0.0.1"), false, Some("unknown_account"))?;
        repo.record_login_attempt(Some("Short@Example.GR"), None, false, None)?;
        let rows = repo.recent_login_attempts(10)?;
        let long = rows.iter().find(|r| r.email.as_deref().is_some_and(|e| e.len() > 20)).unwrap();
        assert_eq!(long.email.as_deref().unwrap().chars().count(), 254);
        assert!(rows.iter().any(|r| r.email.as_deref() == Some("short@example.gr")));
        Ok(())
    }

    #[test]
    fn a_hash_upgrade_never_overwrites_a_hash_changed_since_the_login_read_it() -> Result<()> {
        // A reset between the login's read and its upgrade must win: an
        // unconditional UPDATE here would quietly restore the old password.
        let temp_db = NamedTempFile::new()?;
        let repo = Repository::new(temp_db.path())?;
        let id = repo.create_user("cas@example.test", "first-password-123", UserRole::User, "Cas Test", None)?;
        let read_by_login = repo.get_user_by_email("cas@example.test")?.unwrap().password_hash;
        repo.update_user_password(id, "reset-password-456")?;
        let after_reset = repo.get_user_by_email("cas@example.test")?.unwrap().password_hash;

        assert!(!repo.upgrade_password_hash(id, &read_by_login, "$argon2id$stale")?);
        assert_eq!(repo.get_user_by_email("cas@example.test")?.unwrap().password_hash, after_reset);
        Ok(())
    }

    #[test]
    fn every_pooled_connection_gets_the_per_connection_pragmas() -> Result<()> {
        let temp_db = NamedTempFile::new()?;
        let repo = Repository::new(temp_db.path())?;
        // Hold all 16 at once so the pool must have opened every one of them.
        let conns = (0..16).map(|_| repo.pool.get()).collect::<std::result::Result<Vec<_>, _>>()?;
        for (i, c) in conns.iter().enumerate() {
            let pragma = |name: &str| -> i64 { c.query_row(&format!("PRAGMA {name}"), [], |r| r.get(0)).unwrap() };
            assert_eq!(pragma("foreign_keys"), 1, "connection {i}: foreign_keys");
            assert_eq!(pragma("busy_timeout"), 30000, "connection {i}: busy_timeout");
            assert_eq!(pragma("synchronous"), 2, "connection {i}: synchronous (2 = FULL)");
            assert_eq!(pragma("journal_size_limit"), 67108864, "connection {i}: journal_size_limit (64 MiB)");
        }
        Ok(())
    }

    /// P17.21: a VACUUM rewrites the whole database through the WAL; the
    /// checkpoint after it leaves no WAL of that size behind.
    #[test]
    fn the_wal_is_truncated_after_a_vacuum_while_the_repository_lives() -> Result<()> {
        let temp_db = NamedTempFile::new()?;
        let repo = Repository::new(temp_db.path())?;
        {
            let conn = repo.pool.get()?;
            conn.execute_batch("CREATE TABLE filler (id INTEGER PRIMARY KEY, data BLOB NOT NULL)")?;
            for _ in 0..20 {
                conn.execute_batch(
                    "INSERT INTO filler (data) SELECT randomblob(10000) FROM (WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 100) SELECT i FROM n)",
                )?;
            }
            conn.execute_batch("DELETE FROM filler WHERE id % 2 = 0; PRAGMA wal_checkpoint(TRUNCATE);")?;
        }
        repo.vacuum_database()?;

        let db_len = std::fs::metadata(temp_db.path())?.len();
        assert!(db_len > 8 * 1024 * 1024, "the filler made a database of {db_len} bytes");
        let wal = std::path::PathBuf::from(format!("{}-wal", temp_db.path().display()));
        let wal_len = std::fs::metadata(&wal).map(|m| m.len()).unwrap_or(0);
        assert!(wal_len <= 1024 * 1024, "the WAL is {wal_len} bytes after the VACUUM (database {db_len})");
        Ok(())
    }

    /// P17.21: a claim moved `next_run` a day forward and the service stopped
    /// before the run recorded; it is made due again once the claim is old
    /// enough not to be a run still going on in another daemon (P17.21d).
    #[test]
    fn a_claimed_run_that_never_recorded_is_due_again_after_a_restart() -> Result<()> {
        use chrono::Timelike;
        let temp_db = NamedTempFile::new()?;
        let repo = Repository::new(temp_db.path())?;
        let now = Utc::now();
        // Daily at the local hour:minute `ago` before now (yesterday's if that wraps midnight).
        let daily_since = |ago: Duration| {
            let slot = (now - ago).with_timezone(&chrono::Local);
            crate::scheduler::Cadence::DailyAt { hour: slot.hour(), minute: slot.minute() }
        };
        let spec = |name: &'static str, cadence| crate::scheduler::TaskSpec {
            name,
            description: "test",
            cadence,
            jitter: std::time::Duration::ZERO,
        };
        let specs = vec![
            spec("lost_probe", daily_since(Duration::hours(3))),
            spec("young_probe", daily_since(Duration::minutes(10))),
        ];
        repo.ensure_scheduled_tasks(&specs)?;
        for s in &specs {
            assert!(repo.run_task_now(s.name)?);
            assert!(repo.claim_task(s.name, s.cadence.next_after(now))?);
            repo.pool.get()?.execute(
                "UPDATE scheduled_tasks SET last_run = ? WHERE name = ?",
                params![timestamps::format(now - Duration::days(2)), s.name],
            )?;
        }
        assert!(repo.due_tasks()?.is_empty(), "the claims moved next_run forward");

        // The 3-hour-old claim is lost; the 10-minute-old one may still be running elsewhere.
        assert_eq!(repo.rearm_lost_runs(&specs, now)?, vec!["lost_probe".to_string()]);
        assert_eq!(repo.due_tasks()?, vec!["lost_probe".to_string()]);
        Ok(())
    }

    #[test]
    fn purging_a_job_cascades_to_its_events_whichever_connection_runs_it() -> Result<()> {
        let temp_db = NamedTempFile::new()?;
        let repo = Repository::new(temp_db.path())?;
        // Holding k connections makes the purge run on a different pooled one each
        // round, so one of them is not the connection that ran the migrations.
        for held_count in 0..14 {
            let id = repo.add_job(
                &format!("https://example.org/clip{held_count}"), "1_TESTER_CLIP", "TESTER", "CLIP", "1", 10,
                JobStatus::Pending, None, None, None,
            )?;
            repo.record_event(id, "INFO", None, "one")?;
            repo.record_event(id, "INFO", None, "two")?;
            repo.pool.get()?.execute(
                "UPDATE queue SET status = 'COMPLETED', updated_at = '2000-01-01T00:00:00+00:00' WHERE id = ?",
                params![id],
            )?;
            assert!(!repo.get_job_events(id, 50)?.is_empty());
            let held: Vec<_> = (0..held_count).map(|_| repo.pool.get()).collect::<std::result::Result<_, _>>()?;
            assert!(matches!(repo.purge_completed_jobs(30), (1, None)));
            drop(held);
            let left: i64 = repo
                .pool
                .get()?
                .query_row("SELECT COUNT(*) FROM job_events WHERE job_id = ?", params![id], |r| r.get(0))?;
            assert_eq!(left, 0, "ON DELETE CASCADE did not fire with {held_count} connections held");
        }
        Ok(())
    }

    #[test]
    fn evidence_rows_are_recorded_listed_oldest_first_and_deleted() -> Result<()> {
        let temp_db = NamedTempFile::new()?;
        let repo = Repository::new(temp_db.path())?;
        assert!(repo.list_evidence()?.is_empty());
        repo.record_evidence(7, "temp/evidence/7.json", 1000)?;
        std::thread::sleep(std::time::Duration::from_millis(5));
        repo.record_evidence(3, "temp/evidence/3.json", 2000)?;
        std::thread::sleep(std::time::Duration::from_millis(5));
        repo.record_evidence(7, "temp/evidence/7.json", 1500)?; // replaces, newest now

        let rows = repo.list_evidence()?;
        assert_eq!(rows.iter().map(|r| r.job_id).collect::<Vec<_>>(), vec![3, 7]);
        assert_eq!(rows[1].bytes, 1500);
        assert!(rows.iter().all(|r| r.created_at.is_some()));

        repo.delete_evidence(3)?;
        assert_eq!(repo.list_evidence()?.len(), 1);
        repo.delete_evidence(3)?; // already gone: not an error
        Ok(())
    }

    #[test]
    fn site_stats_record_list_set_and_purge() -> Result<()> {
        let temp_db = NamedTempFile::new()?;
        let repo = Repository::new(temp_db.path())?;
        assert!(repo.get_site("news.example")?.is_none());
        assert!(repo.list_sites_not_healthy()?.is_empty());

        for _ in 0..6 {
            let (b, a) = repo.record_site_outcome("news.example", SiteOutcome::Success)?;
            assert_eq!((b, a), (SiteState::Healthy, SiteState::Healthy));
        }
        let fail = || SiteOutcome::SiteFailure("NO_STREAM_FOUND".into());
        repo.record_site_outcome("news.example", fail())?;
        repo.record_site_outcome("news.example", fail())?;
        let (b, a) = repo.record_site_outcome("news.example", fail())?;
        assert_eq!((b, a), (SiteState::Healthy, SiteState::Degraded));

        let row = repo.get_site("news.example")?.expect("row");
        assert_eq!(row.consecutive_fail, 3);
        assert_eq!(row.recent, "111111000");
        assert_eq!(row.last_code.as_deref(), Some("NO_STREAM_FOUND"));
        assert!(row.last_ok_at.is_some() && row.last_fail_at.is_some() && row.state_since.is_some());
        let bad = repo.list_sites_not_healthy()?;
        assert_eq!(bad.len(), 1);
        assert_eq!(bad[0].domain, "news.example");

        // A canary can call it broken; a failure leaves it broken.
        assert!(repo.set_site_state("news.example", SiteState::Broken)?);
        assert!(!repo.set_site_state("nobody.example", SiteState::Broken)?);
        let (b, a) = repo.record_site_outcome("news.example", fail())?;
        assert_eq!((b, a), (SiteState::Broken, SiteState::Broken));
        let (_, a) = repo.record_site_outcome("news.example", SiteOutcome::Success)?;
        assert_eq!(a, SiteState::Healthy);
        assert!(repo.list_sites_not_healthy()?.is_empty());

        // Purge: a recently active row stays, an idle one goes.
        repo.record_site_outcome("idle.example", SiteOutcome::Success)?;
        {
            let conn = repo.pool.get()?;
            let old = timestamps::format(Utc::now() - Duration::days(120));
            conn.execute(
                "UPDATE site_stats SET last_ok_at = ?, last_fail_at = NULL WHERE domain = 'idle.example'",
                params![old],
            )?;
        }
        assert_eq!(repo.purge_idle_sites(90)?, 1);
        assert!(repo.get_site("idle.example")?.is_none());
        assert!(repo.get_site("news.example")?.is_some());
        Ok(())
    }

    #[test]
    fn canary_pool_sources_and_crud() -> Result<()> {
        let temp_db = NamedTempFile::new()?;
        let repo = Repository::new(temp_db.path())?;
        let mk = |url: &str, slug: &str, status: &str, parent: Option<i64>| -> Result<i64> {
            let id = repo.enqueue(&NewJob::new(url, slug, "ANNA"), 0)?.job_id();
            let conn = repo.pool.get()?;
            conn.execute(
                "UPDATE queue SET status = ?, parent_job_id = ?, completed_at = ? WHERE id = ?",
                params![status, parent, timestamps::now_string(), id],
            )?;
            Ok(id)
        };
        let good = mk("https://news.example/a", "1_A_X", "COMPLETED", None)?;
        mk("https://news.example/b", "2_A_X", "COMPLETED_MANUAL", None)?;
        mk("https://news.example/c", "3_A_X", "COMPLETED", Some(good))?;
        mk("C:\\attachments\\clip.mp4", "4_A_X", "COMPLETED", None)?;
        mk("https://news.example/e", "5_A_X", "REQUIRES_REVIEW", None)?;
        let old = mk("https://news.example/old", "6_A_X", "COMPLETED", None)?;
        {
            let conn = repo.pool.get()?;
            conn.execute(
                "UPDATE queue SET completed_at = ? WHERE id = ?",
                params![timestamps::format(Utc::now() - Duration::days(40)), old],
            )?;
        }
        let pages = repo.completed_pages_since(30)?;
        assert_eq!(pages.len(), 1, "{pages:?}");
        assert_eq!((pages[0].job_id, pages[0].url.as_str()), (good, "https://news.example/a"));

        let t0 = Utc::now() - Duration::hours(5);
        assert!(repo.add_canary("News.Example", "https://news.example/a", Some(good), t0)?);
        assert!(!repo.add_canary("news.example", "https://news.example/a", Some(good), t0)?, "a link is added once");
        repo.add_canary("news.example", "https://news.example/z", None, t0 + Duration::hours(1))?;
        repo.add_canary("other.example", "https://other.example/1", None, t0)?;
        assert_eq!(repo.canary_domains()?, vec!["news.example", "other.example"]);
        let mine = repo.list_canaries_for("news.example")?;
        assert_eq!(mine.iter().map(|c| c.url.as_str()).collect::<Vec<_>>(), vec!["https://news.example/z", "https://news.example/a"]);
        assert!(mine[0].last_ok.is_none() && mine[0].last_checked_at.is_none());

        repo.record_canary_result(mine[0].id, false, "no video")?;
        repo.record_canary_result(mine[0].id, false, "no video")?;
        let c = &repo.list_canaries_for("news.example")?[0];
        assert_eq!((c.last_ok, c.fail_count, c.last_detail.as_deref()), (Some(false), 2, Some("no video")));
        assert!(c.last_checked_at.is_some());
        repo.record_canary_result(mine[0].id, true, "found it")?;
        let c = &repo.list_canaries_for("news.example")?[0];
        assert_eq!((c.last_ok, c.fail_count), (Some(true), 0));

        repo.delete_canary(mine[0].id)?;
        assert_eq!(repo.list_canaries()?.len(), 2);

        // A pass also clears the site's run of failures.
        repo.record_site_outcome("news.example", SiteOutcome::SiteFailure("NO_STREAM_FOUND".into()))?;
        assert_eq!(repo.get_site("news.example")?.unwrap().consecutive_fail, 1);
        repo.reset_site_failures("news.example")?;
        assert_eq!(repo.get_site("news.example")?.unwrap().consecutive_fail, 0);
        Ok(())
    }

    #[test]
    fn owns_lease_is_true_only_for_the_running_owner() -> Result<()> {
        let temp_db = NamedTempFile::new()?;
        let repo = Repository::new(temp_db.path())?;
        let id = repo.enqueue(&NewJob::new("https://example.gr/v", "1_ANNA_TEST", "ANNA"), DEFAULT_DEDUP_WINDOW_HOURS)?.job_id();
        assert!(!repo.owns_lease(id, "A")?, "a pending job is nobody's");
        repo.lease_job("A", 180)?.expect("leasable");
        assert!(repo.owns_lease(id, "A")?);
        assert!(!repo.owns_lease(id, "B")?);
        repo.delete_job(id)?;
        assert!(!repo.owns_lease(id, "A")?, "a deleted row is nobody's");
        Ok(())
    }

    #[test]
    fn pending_positions_follow_lease_order_and_skip_backoff() -> Result<()> {
        let temp_db = NamedTempFile::new()?;
        let repo = Repository::new(temp_db.path())?;
        let mut ids = Vec::new();
        for n in 0..4 {
            let job = NewJob::new(format!("https://example.gr/p{n}"), format!("{n}_ANNA_TEST"), "ANNA");
            ids.push(repo.enqueue(&job, DEFAULT_DEDUP_WINDOW_HOURS)?.job_id());
        }
        {
            let conn = repo.pool.get()?;
            // ids[0] oldest, ids[1] newer, ids[2] high priority but newest, ids[3] in back-off.
            for (i, id) in ids.iter().enumerate() {
                conn.execute(
                    "UPDATE queue SET created_at = ? WHERE id = ?",
                    params![format!("2030-01-01T00:00:0{i}.000Z"), id],
                )?;
            }
            conn.execute("UPDATE queue SET priority = 9 WHERE id = ?", params![ids[2]])?;
            conn.execute(
                "UPDATE queue SET not_before = '2999-01-01T00:00:00.000Z' WHERE id = ?",
                params![ids[3]],
            )?;
        }
        let pos = repo.pending_positions()?;
        assert_eq!(pos.get(&ids[2]), Some(&1), "priority first");
        assert_eq!(pos.get(&ids[0]), Some(&2));
        assert_eq!(pos.get(&ids[1]), Some(&3));
        assert_eq!(pos.get(&ids[3]), None, "back-off has no place");
        Ok(())
    }

    #[test]
    fn renaming_a_waiting_job_does_not_restart_its_wait() -> Result<()> {
        let temp_db = NamedTempFile::new()?;
        let repo = Repository::new(temp_db.path())?;
        let id = repo.enqueue(&NewJob::new("https://example.gr/r", "1_ANNA_TEST", "ANNA"), DEFAULT_DEDUP_WINDOW_HOURS)?.job_id();
        {
            let conn = repo.pool.get()?;
            conn.execute("UPDATE queue SET updated_at = '2030-01-01T00:00:00.000Z' WHERE id = ?", params![id])?;
        }
        assert!(repo.rename_job_keyword(id, "NEWWORD")?.is_some());
        let job = repo.get_job(id)?.unwrap();
        assert_eq!(job.keyword, "NEWWORD");
        assert_eq!(timestamps::format(job.updated_at.unwrap()), "2030-01-01T00:00:00.000Z");
        Ok(())
    }

    #[test]
    fn queue_watch_reports_oldest_wait_and_longest_step() -> Result<()> {
        let temp_db = NamedTempFile::new()?;
        let repo = Repository::new(temp_db.path())?;
        let now = Utc::now();
        assert_eq!(repo.queue_watch(now)?, QueueWatch::default());

        let a = repo.enqueue(&NewJob::new("https://example.gr/a", "1_ANNA_TEST", "ANNA"), DEFAULT_DEDUP_WINDOW_HOURS)?.job_id();
        let b = repo.enqueue(&NewJob::new("https://example.gr/b", "2_ANNA_TEST", "ANNA"), DEFAULT_DEDUP_WINDOW_HOURS)?.job_id();
        let c = repo.enqueue(&NewJob::new("https://example.gr/c", "3_ANNA_TEST", "ANNA"), DEFAULT_DEDUP_WINDOW_HOURS)?.job_id();
        let d = repo.enqueue(&NewJob::new("https://example.gr/d", "4_ANNA_TEST", "ANNA"), DEFAULT_DEDUP_WINDOW_HOURS)?.job_id();
        let leased = repo.lease_job("A", 180)?.expect("leasable");
        {
            let conn = repo.pool.get()?;
            let ago = |m: i64| timestamps::format(now - Duration::minutes(m));
            // Leased job is the one with the highest priority, oldest created_at: a.
            assert_eq!(leased.id, a);
            conn.execute("UPDATE queue SET stage = 'DOWNLOAD', stage_started_at = ? WHERE id = ?", params![ago(35), a])?;
            conn.execute("UPDATE queue SET updated_at = ? WHERE id = ?", params![ago(42), b])?;
            conn.execute("UPDATE queue SET updated_at = ? WHERE id = ?", params![ago(10), c])?;
            // In back-off and very old: must not count as waiting.
            conn.execute(
                "UPDATE queue SET updated_at = ?, not_before = '2999-01-01T00:00:00.000Z' WHERE id = ?",
                params![ago(500), d],
            )?;
        }
        let w = repo.queue_watch(now)?;
        assert_eq!(w.waiting, 2);
        assert_eq!(w.running, 1);
        assert_eq!(w.oldest_ready_wait_secs, Some(42 * 60));
        assert_eq!(w.longest_step, Some((a, "DOWNLOAD".to_string(), 35 * 60)));
        Ok(())
    }

    #[test]
    fn a_retried_job_starts_a_clean_run() -> Result<()> {
        let temp_db = NamedTempFile::new()?;
        let repo = Repository::new(temp_db.path())?;
        let id = repo.enqueue(&NewJob::new("https://example.gr/v", "1_ANNA_TEST", "ANNA"), DEFAULT_DEDUP_WINDOW_HOURS)?.job_id();
        repo.lease_job("A", 180)?.expect("leasable");
        assert!(repo.finish(id, "A", JobStatus::RequiresReview, Some("E_TEST"), Some("boom"), None)?);
        {
            let conn = repo.pool.get()?;
            conn.execute(
                "UPDATE queue SET attempts = max_attempts, not_before = '2999-01-01T00:00:00.000Z' WHERE id = ?",
                params![id],
            )?;
        }
        let before = repo.get_job(id)?.unwrap();
        assert!(before.attempts > 0 && before.error_code.is_some() && before.not_before.is_some());

        assert!(repo.retry_job(id, None)?);
        let job = repo.get_job(id)?.unwrap();
        assert_eq!(job.status, JobStatus::Pending);
        assert_eq!(job.stage, JobStage::Queued);
        assert_eq!(job.attempts, 0);
        assert_eq!(job.error_code, None);
        assert_eq!(job.not_before, None);
        assert_eq!(job.lease_owner, None);
        assert_eq!(job.lease_expires_at, None);
        assert_eq!(job.stage_started_at, None);
        assert_eq!(job.completed_at, None);
        assert!(repo.lease_job("B", 180)?.is_some(), "a cleared not_before lets it lease at once");
        Ok(())
    }

    #[test]
    fn retry_is_allowed_exactly_for_the_waiting_and_stopped_statuses() -> Result<()> {
        let temp_db = NamedTempFile::new()?;
        let repo = Repository::new(temp_db.path())?;
        let cases = [
            (JobStatus::Pending, true),
            (JobStatus::RequiresReview, true),
            (JobStatus::ManualDownload, true),
            (JobStatus::Failed, true),
            (JobStatus::Cancelled, true),
            (JobStatus::Completed, false),
            (JobStatus::CompletedManual, false),
        ];
        for (n, (status, allowed)) in cases.into_iter().enumerate() {
            let url = format!("https://example.gr/v{n}");
            let id = repo.enqueue(&NewJob::new(&url, format!("{n}_ANNA_TEST"), "ANNA"), DEFAULT_DEDUP_WINDOW_HOURS)?.job_id();
            repo.update_job_status(id, status, None, None, None)?;
            assert_eq!(repo.retry_job(id, None)?, allowed, "{}", status.as_str());
            let expected = if allowed { JobStatus::Pending } else { status };
            assert_eq!(repo.get_job(id)?.unwrap().status, expected, "{}", status.as_str());
        }
        Ok(())
    }

    #[test]
    fn the_purge_removes_videos_marked_done_by_hand_too() -> Result<()> {
        let temp_db = NamedTempFile::new()?;
        let repo = Repository::new(temp_db.path())?;
        let id = repo.enqueue(&NewJob::new("https://example.gr/old", "1_ANNA_TEST", "ANNA"), DEFAULT_DEDUP_WINDOW_HOURS)?.job_id();
        repo.update_job_status(id, JobStatus::RequiresReview, None, None, None)?;
        assert!(repo.mark_completed_manually(id)?);
        repo.pool.get()?.execute(
            // When it finished decides (P17.26b), so both go back.
            "UPDATE queue SET completed_at = '2020-01-01T00:00:00.000Z', updated_at = '2020-01-01T00:00:00.000Z' WHERE id = ?",
            params![id],
        )?;
        assert!(matches!(repo.purge_completed_jobs(30), (1, None)));
        assert!(repo.get_job(id)?.is_none());
        Ok(())
    }

    /// A job made by `enqueue`, then set to `status` with the given timestamps.
    fn purge_job(repo: &Repository, n: usize, status: &str, completed_at: Option<String>, updated_at: String) -> Result<i64> {
        let id = repo
            .enqueue(&NewJob::new(format!("https://purge{n}.example/v"), format!("{n}_ANNA_TEST"), "ANNA"), DEFAULT_DEDUP_WINDOW_HOURS)?
            .job_id();
        repo.pool.get()?.execute(
            "UPDATE queue SET status = ?, completed_at = ?, updated_at = ? WHERE id = ?",
            params![status, completed_at, updated_at, id],
        )?;
        Ok(id)
    }

    fn rows_of(repo: &Repository, table: &str, id: i64) -> Result<i64> {
        Ok(repo.pool.get()?.query_row(&format!("SELECT COUNT(*) FROM {table} WHERE job_id = ?"), params![id], |r| r.get(0))?)
    }

    fn hold(repo: &Repository, id: i64, decision: Option<&str>) -> Result<()> {
        repo.pool.get()?.execute(
            "INSERT INTO held_outputs (job_id, path, bytes, sha256, created_at, expires_at, decision)
             VALUES (?, 'h.mxf', 1, 'ab', 'x', 'y', ?)",
            params![id, decision],
        )?;
        Ok(())
    }

    #[test]
    fn the_admin_purge_takes_children_and_decided_held_rows_in_batches() -> Result<()> {
        let temp_db = NamedTempFile::new()?;
        let repo = Repository::new(temp_db.path())?;
        let old = timestamps::format(Utc::now() - Duration::days(40));
        let mut doomed = vec![];
        for n in 0..5 {
            let id = purge_job(&repo, n, "COMPLETED", Some(old.clone()), old.clone())?;
            repo.record_event(id, "INFO", None, "one")?;
            repo.record_event(id, "INFO", None, "two")?;
            repo.record_evidence(id, &format!("e{n}.json"), 1)?;
            doomed.push(id);
        }
        hold(&repo, doomed[0], Some("delivered"))?;
        let waiting = purge_job(&repo, 10, "COMPLETED", Some(old.clone()), old.clone())?;
        hold(&repo, waiting, None)?;
        let review = purge_job(&repo, 11, "REQUIRES_REVIEW", Some(old.clone()), old.clone())?;

        let (c, error) = repo.purge_completed_jobs_with(30, 2);
        assert!(error.is_none(), "{error:?}");
        assert_eq!((c.jobs, c.held, c.evidence), (5, 1, 5));
        assert!(c.job_events >= 10, "{}", c.job_events);
        assert!(repo.get_job(waiting)?.is_some(), "a held video still waiting keeps its job");
        assert_eq!(rows_of(&repo, "held_outputs", waiting)?, 1);
        assert!(repo.get_job(review)?.is_some(), "only completed jobs are purged");
        for id in doomed {
            assert!(repo.get_job(id)?.is_none());
            for t in ["job_events", "job_evidence", "held_outputs"] {
                assert_eq!(rows_of(&repo, t, id)?, 0, "{t} rows of purged job {id}");
            }
        }
        Ok(())
    }

    #[test]
    fn a_failing_later_purge_batch_keeps_the_count_already_committed() -> Result<()> {
        let temp_db = NamedTempFile::new()?;
        let repo = Repository::new(temp_db.path())?;
        let old = timestamps::format(Utc::now() - Duration::days(40));
        for n in 0..5 {
            purge_job(&repo, n, "COMPLETED", Some(old.clone()), old.clone())?;
        }
        // Batch 1 takes two jobs (5 -> 3 left); the first delete of batch 2 fails,
        // whichever jobs the select picks.
        repo.pool.get()?.execute_batch(
            "CREATE TRIGGER fail_second_batch BEFORE DELETE ON queue
             WHEN (SELECT COUNT(*) FROM queue WHERE status = 'COMPLETED') <= 3
             BEGIN SELECT RAISE(ABORT, 'locked'); END;",
        )?;
        let (c, error) = repo.purge_completed_jobs_with(30, 2);
        assert!(error.is_some(), "the second batch failed");
        assert_eq!(c.jobs, 2, "the committed batch is still reported");
        let left: i64 = repo.pool.get()?.query_row("SELECT COUNT(*) FROM queue", [], |r| r.get(0))?;
        assert_eq!(left, 3, "batch 1 committed, batch 2 rolled back");
        Ok(())
    }

    #[test]
    fn the_admin_purge_writes_no_audit_row_of_its_own() -> Result<()> {
        let temp_db = NamedTempFile::new()?;
        let repo = Repository::new(temp_db.path())?;
        let old = timestamps::format(Utc::now() - Duration::days(40));
        purge_job(&repo, 0, "COMPLETED", Some(old.clone()), old)?;
        let audit = |repo: &Repository| -> Result<i64> {
            Ok(repo.pool.get()?.query_row("SELECT COUNT(*) FROM audit_logs", [], |r| r.get(0))?)
        };
        let before = audit(&repo)?;
        assert!(matches!(repo.purge_completed_jobs(30), (1, None)));
        assert_eq!(audit(&repo)?, before, "the route writes the one audit row");
        Ok(())
    }

    #[test]
    fn the_admin_purge_goes_by_when_the_job_finished() -> Result<()> {
        let temp_db = NamedTempFile::new()?;
        let repo = Repository::new(temp_db.path())?;
        let now = Utc::now();
        let at = |d: Duration| timestamps::format(now - d);
        let recent = purge_job(&repo, 0, "COMPLETED", Some(at(Duration::days(29) + Duration::hours(23))), at(Duration::days(29) + Duration::hours(23)))?;
        let old = purge_job(&repo, 1, "COMPLETED", Some(at(Duration::days(30) + Duration::hours(1))), at(Duration::days(30) + Duration::hours(1)))?;
        // Finished 40 days ago, renamed yesterday: when it finished decides.
        let touched = purge_job(&repo, 2, "COMPLETED", Some(at(Duration::days(40))), at(Duration::days(1)))?;
        assert!(matches!(repo.purge_completed_jobs(30), (2, None)));
        assert!(repo.get_job(recent)?.is_some());
        assert!(repo.get_job(old)?.is_none());
        assert!(repo.get_job(touched)?.is_none());
        Ok(())
    }

    /// P23.2: a link's title belongs to that link. Kept over a retry, gone with
    /// an operator's new link, and a lookup that ends late writes nothing over
    /// either. Negative control: `AND url = ?` or `source_title IS NULL` dropped
    /// from `set_source_title`, or the CASE dropped from `retry_job_outcome`.
    #[test]
    fn a_links_title_stays_with_its_link() -> Result<()> {
        let temp_db = NamedTempFile::new()?;
        let repo = Repository::new(temp_db.path())?;
        let (one, two) = ("https://a.example/1", "https://a.example/2");
        let title = |id| -> Result<Option<String>> { Ok(repo.get_job(id)?.unwrap().source_title) };
        let mut new = crate::models::NewJob::new(one, "1_ANNA_X", "ANNA");
        new.source_title = Some(format!("  Σεισμός\n στη Σητεία {}", "ά".repeat(400)));
        let id = repo.enqueue(&new, 24)?.job_id();
        let stored = title(id)?.unwrap();
        assert!(stored.starts_with("Σεισμός στη Σητεία ά") && stored.chars().count() == 200, "{stored}");
        assert!(!repo.set_source_title(id, one, "Άλλος")?, "only while nothing is known");

        repo.pool.get()?.execute("UPDATE queue SET status = 'REQUIRES_REVIEW' WHERE id = ?", params![id])?;
        assert!(repo.retry_job(id, None)?);
        assert_eq!(title(id)?.as_deref(), Some(stored.as_str()), "a retry keeps it");
        assert!(repo.retry_job(id, Some(one))?);
        assert_eq!(title(id)?.as_deref(), Some(stored.as_str()), "the same link again");
        assert!(repo.retry_job(id, Some(two))?);
        assert_eq!((repo.get_job(id)?.unwrap().url.as_str(), title(id)?), (two, None), "a new link");

        assert!(!repo.set_source_title(id, one, "Παλιός")?, "the old link's lookup ended late");
        assert!(!repo.set_source_title(id, two, " \n ")?);
        assert_eq!(title(id)?, None);
        let before = repo.get_job(id)?.unwrap().updated_at;
        assert!(repo.set_source_title(id, two, "Φωτιά στα Χανιά")?);
        let job = repo.get_job(id)?.unwrap();
        assert_eq!((job.source_title.as_deref(), job.updated_at), (Some("Φωτιά στα Χανιά"), before));
        Ok(())
    }

    /// P25.3: the duplicate rules find a video by its link and by the post it was taken from
    /// through the two indexes: every `enqueue` asks them, on the whole history.
    #[test]
    fn the_duplicate_rules_use_both_indexes() -> Result<()> {
        let temp_db = NamedTempFile::new()?;
        let repo = Repository::new(temp_db.path())?;
        let conn = repo.pool.get()?;
        for (sql, n) in [(ACTIVE_TWIN_SQL, 4), (RECENT_TWIN_SQL, 5), (REVIEW_TWIN_SQL, 2)] {
            let mut stmt = conn.prepare(&format!("EXPLAIN QUERY PLAN {sql}"))?;
            let plan: Vec<String> =
                stmt.query_map(rusqlite::params_from_iter(vec!["1"; n]), |r| r.get(3))?.collect::<rusqlite::Result<_>>()?;
            for index in ["idx_queue_url_norm", "idx_queue_own_video"] {
                assert!(plan.iter().any(|l| l.contains(index)), "{index}: {plan:?}");
            }
            assert!(!plan.iter().any(|l| l.starts_with("SCAN")), "{plan:?}");
        }
        Ok(())
    }

    #[test]
    fn an_override_moves_the_dedup_key_with_the_link() -> Result<()> {
        let temp_db = NamedTempFile::new()?;
        let repo = Repository::new(temp_db.path())?;
        let id = repo.enqueue(&NewJob::new("https://example.gr/dead", "1_ANNA_TEST", "ANNA"), DEFAULT_DEDUP_WINDOW_HOURS)?.job_id();
        repo.update_job_status(id, JobStatus::RequiresReview, None, None, None)?;
        assert!(repo.retry_job(id, Some("https://example.gr/works"))?);
        let job = repo.get_job(id)?.unwrap();
        assert_eq!(job.url, "https://example.gr/works");
        assert_eq!(job.url_normalized.as_deref(), Some(crate::urlnorm::normalize("https://example.gr/works").as_str()));
        // A plain retry keeps the link and its key.
        repo.update_job_status(id, JobStatus::Failed, None, None, None)?;
        assert!(repo.retry_job(id, None)?);
        assert_eq!(repo.get_job(id)?.unwrap().url_normalized, job.url_normalized);
        Ok(())
    }

    #[test]
    fn a_running_or_delivered_job_cannot_be_retried() -> Result<()> {
        let temp_db = NamedTempFile::new()?;
        let repo = Repository::new(temp_db.path())?;
        let id = repo.enqueue(&NewJob::new("https://example.gr/v", "1_ANNA_TEST", "ANNA"), DEFAULT_DEDUP_WINDOW_HOURS)?.job_id();
        repo.lease_job("A", 180)?.expect("leasable");
        assert!(!repo.retry_job(id, Some("https://example.gr/other"))?);
        let job = repo.get_job(id)?.unwrap();
        assert_eq!(job.status, JobStatus::Running);
        assert_eq!(job.lease_owner.as_deref(), Some("A"));
        assert_eq!(job.url, "https://example.gr/v");

        assert!(repo.finish(id, "A", JobStatus::Completed, None, None, Some("x.mxf"))?);
        assert!(!repo.retry_job(id, None)?);
        assert_eq!(repo.get_job(id)?.unwrap().status, JobStatus::Completed);
        Ok(())
    }

    #[test]
    fn journalist_aliases_round_trip_and_survive_a_resave() -> Result<()> {
        let temp_db = NamedTempFile::new()?;
        let repo = Repository::new(temp_db.path())?;
        repo.save_journalist("PAPADAKI", "Anna Papadaki", &[], 0)?;
        repo.set_journalist_aliases("papadaki", &["ΠΑΠΑΔΑΚΗ".into(), "  ".into(), " ΑΝΝΑΣ ".into()])?;

        let find = |repo: &Repository| -> Result<Vec<String>> {
            Ok(repo
                .list_journalists()?
                .into_iter()
                .find(|j| j.surname == "PAPADAKI")
                .unwrap()
                .aliases)
        };
        assert_eq!(find(&repo)?, vec!["ΠΑΠΑΔΑΚΗ".to_string(), "ΑΝΝΑΣ".to_string()]);

        // Editing name or addresses in the panel must not wipe the aliases.
        repo.save_journalist("PAPADAKI", "A. Papadaki", &["a@example.gr".into()], 5)?;
        assert_eq!(find(&repo)?.len(), 2);

        assert!(repo.set_journalist_aliases("NOBODY", &["X".into()]).is_err());
        Ok(())
    }

    /// P15.17: an import stores its aliases as the desk does; someone already
    /// listed is skipped and keeps the aliases they had.
    #[test]
    fn an_imported_journalist_keeps_its_aliases_and_a_listed_one_is_untouched() -> Result<()> {
        let temp_db = NamedTempFile::new()?;
        let repo = Repository::new(temp_db.path())?;
        let aliases_of = |repo: &Repository, s: &str| -> Result<Vec<String>> {
            Ok(repo.list_journalists()?.into_iter().find(|j| j.surname == s).unwrap().aliases)
        };
        let r = repo.add_new_journalist_with_aliases("neotaki", "Nefeli Neotaki", &["n.neotaki@example.gr".into()], &[" ΝΕΦΕΛΗ ".into(), "".into(), "ΝΕΟΤΑΚΗ".into()])?;
        assert_eq!(r, NewJournalist::Added);
        assert_eq!(aliases_of(&repo, "NEOTAKI")?, ["ΝΕΦΕΛΗ", "ΝΕΟΤΑΚΗ"]);

        repo.save_journalist("PALIOU", "Petros Paliou", &["p.paliou@example.gr".into()], 0)?;
        repo.set_journalist_aliases("PALIOU", &["ΠΑΛΙΟΥ".into()])?;
        let r = repo.add_new_journalist_with_aliases("PALIOU", "Other", &["other@example.gr".into()], &["ΑΛΛΟ".into()])?;
        assert_eq!(r, NewJournalist::AlreadyListed);
        assert_eq!(aliases_of(&repo, "PALIOU")?, ["ΠΑΛΙΟΥ"]);
        // Without aliases, as before: none stored.
        repo.add_new_journalist("TRITAKIS", "Tritakis", &["t@example.gr".into()])?;
        assert!(aliases_of(&repo, "TRITAKIS")?.is_empty());
        Ok(())
    }

    /// A leased job whose stage clock is set by hand: `(repo, id, owner)`.
    fn leased_at(stage: &str, started: Option<chrono::DateTime<Utc>>) -> Result<(Repository, i64, &'static str, NamedTempFile)> {
        let temp_db = NamedTempFile::new()?;
        let repo = Repository::new(temp_db.path())?;
        let id = repo.add_job(
            "https://example.org/clip", "1_TESTER_CLIP", "TESTER", "CLIP", "1", 10,
            JobStatus::Pending, None, None, None,
        )?;
        let owner = "test-host:1:0";
        repo.lease_job(owner, 120)?.expect("leased");
        repo.pool.get()?.execute(
            "UPDATE queue SET stage = ?, stage_started_at = ? WHERE id = ?",
            params![stage, started.map(timestamps::format), id],
        )?;
        Ok((repo, id, owner, temp_db))
    }

    fn timings_of(repo: &Repository, id: i64) -> Option<serde_json::Value> {
        repo.get_job(id).unwrap().unwrap().stage_timings_json.map(|s| serde_json::from_str(&s).unwrap())
    }

    fn t0() -> chrono::DateTime<Utc> {
        timestamps::parse("2026-01-01T10:00:00.000Z").unwrap()
    }

    #[test]
    fn stage_timings_accumulate_per_stage_with_exact_clock() -> Result<()> {
        let (repo, id, owner, _db) = leased_at("DOWNLOAD", Some(t0()))?;
        // DOWNLOAD ran 1.5 s, then PROBE.
        assert!(repo.set_stage_at(id, owner, JobStage::Probe, t0() + Duration::milliseconds(1500))?);
        assert_eq!(timings_of(&repo, id), Some(serde_json::json!({"DOWNLOAD": 1500})));
        // PROBE 500 ms, back to DOWNLOAD (a retry inside the job), 2 s there.
        assert!(repo.set_stage_at(id, owner, JobStage::Download, t0() + Duration::milliseconds(2000))?);
        assert!(repo.set_stage_at(id, owner, JobStage::Probe, t0() + Duration::milliseconds(4000))?);
        assert_eq!(
            timings_of(&repo, id),
            Some(serde_json::json!({"DOWNLOAD": 3500, "PROBE": 500}))
        );
        Ok(())
    }

    #[test]
    fn refused_set_stage_writes_nothing_and_right_owner_does() -> Result<()> {
        let (repo, id, owner, _db) = leased_at("DOWNLOAD", Some(t0()))?;
        let later = t0() + Duration::seconds(9);
        assert!(!repo.set_stage_at(id, "someone-else", JobStage::Probe, later)?);
        let job = repo.get_job(id)?.unwrap();
        assert_eq!(job.stage, JobStage::Download);
        assert_eq!(job.stage_timings_json, None, "a refused move records no time");
        assert_eq!(job.stage_started_at, Some(t0()), "and does not restart the clock");
        // Negative control: the lease holder does write.
        assert!(repo.set_stage_at(id, owner, JobStage::Probe, later)?);
        assert_eq!(timings_of(&repo, id), Some(serde_json::json!({"DOWNLOAD": 9000})));
        Ok(())
    }

    #[test]
    fn malformed_timings_restart_and_the_stage_change_still_succeeds() -> Result<()> {
        let (repo, id, owner, _db) = leased_at("DOWNLOAD", Some(t0()))?;
        repo.pool.get()?.execute("UPDATE queue SET stage_timings_json = '{not json' WHERE id = ?", params![id])?;
        assert!(repo.set_stage_at(id, owner, JobStage::Probe, t0() + Duration::seconds(2))?);
        assert_eq!(repo.get_job(id)?.unwrap().stage, JobStage::Probe);
        assert_eq!(timings_of(&repo, id), Some(serde_json::json!({"DOWNLOAD": 2000})));
        Ok(())
    }

    #[test]
    fn null_stage_start_adds_no_key_and_negative_elapsed_is_zero() -> Result<()> {
        let (repo, id, owner, _db) = leased_at("DOWNLOAD", None)?;
        assert!(repo.set_stage_at(id, owner, JobStage::Probe, t0())?);
        assert_eq!(repo.get_job(id)?.unwrap().stage, JobStage::Probe);
        assert_eq!(timings_of(&repo, id), None);
        // The clock stepped back: PROBE started at t0, "now" is earlier.
        assert!(repo.set_stage_at(id, owner, JobStage::Transcode, t0() - Duration::seconds(30))?);
        assert_eq!(timings_of(&repo, id), Some(serde_json::json!({"PROBE": 0})));
        Ok(())
    }

    #[test]
    fn finish_adds_the_last_stage_and_a_refused_finish_writes_nothing() -> Result<()> {
        let (repo, id, owner, _db) = leased_at("TRANSCODE", Some(t0()))?;
        let end = t0() + Duration::milliseconds(7250);
        assert!(!repo.finish_at(id, "someone-else", JobStatus::Failed, None, None, None, end)?);
        let job = repo.get_job(id)?.unwrap();
        assert_eq!(job.status, JobStatus::Running);
        assert_eq!(job.stage_timings_json, None);
        assert!(repo.finish_at(id, owner, JobStatus::Completed, None, None, None, end)?);
        assert_eq!(timings_of(&repo, id), Some(serde_json::json!({"TRANSCODE": 7250})));
        Ok(())
    }

    /// Run `f` against a private Prometheus recorder; the rendered text.
    fn rendered_metrics(f: impl FnOnce()) -> String {
        let recorder = metrics_exporter_prometheus::PrometheusBuilder::new().build_recorder();
        let handle = recorder.handle();
        metrics::with_local_recorder(&recorder, f);
        handle.render()
    }

    #[test]
    fn a_closed_stage_records_one_histogram_sample_and_a_refused_move_none() -> Result<()> {
        let (repo, id, owner, _db) = leased_at("DOWNLOAD", Some(t0()))?;
        let text = rendered_metrics(|| {
            assert!(!repo.set_stage_at(id, "someone-else", JobStage::Probe, t0() + Duration::milliseconds(1500)).unwrap());
            assert!(repo.set_stage_at(id, owner, JobStage::Probe, t0() + Duration::milliseconds(1500)).unwrap());
        });
        assert!(text.contains("omni_stage_duration_seconds_count{stage=\"download\"} 1"), "{text}");
        assert!(text.contains("omni_stage_duration_seconds_sum{stage=\"download\"} 1.5"), "{text}");
        assert!(!text.contains("probe"), "the stage entered is not closed yet: {text}");
        Ok(())
    }

    #[test]
    fn finishing_a_job_closes_its_last_stage_and_counts_the_terminal_status_once() -> Result<()> {
        let (repo, id, owner, _db) = leased_at("TRANSCODE", Some(t0()))?;
        let end = t0() + Duration::milliseconds(7250);
        let text = rendered_metrics(|| {
            assert!(!repo.finish_at(id, "someone-else", JobStatus::Failed, None, None, None, end).unwrap());
            assert!(repo.finish_at(id, owner, JobStatus::Completed, None, None, None, end).unwrap());
        });
        assert!(text.contains("omni_jobs_finished_total{status=\"COMPLETED\"} 1"), "{text}");
        assert!(!text.contains("FAILED"), "a refused finish counted: {text}");
        assert!(text.contains("omni_stage_duration_seconds_count{stage=\"transcode\"} 1"), "{text}");
        Ok(())
    }

    #[test]
    fn the_reaper_giving_up_counts_a_review_but_a_requeue_counts_nothing() -> Result<()> {
        let expire = |repo: &Repository, id: i64, attempts: i32, max: i32| {
            repo.pool
                .get()
                .unwrap()
                .execute(
                    "UPDATE queue SET lease_expires_at = '2000-01-01T00:00:00.000Z', attempts = ?, max_attempts = ? WHERE id = ?",
                    params![attempts, max, id],
                )
                .unwrap();
        };
        let (repo, id, _owner, _db) = leased_at("DOWNLOAD", Some(t0()))?;
        expire(&repo, id, 1, 3);
        let text = rendered_metrics(|| assert_eq!(repo.reap_expired_leases().unwrap(), (1, 0)));
        assert!(!text.contains("omni_jobs_finished_total"), "a requeue is not a finish: {text}");

        let (repo, id, _owner, _db) = leased_at("DOWNLOAD", Some(t0()))?;
        expire(&repo, id, 3, 3);
        let text = rendered_metrics(|| assert_eq!(repo.reap_expired_leases().unwrap(), (0, 1)));
        assert!(text.contains("omni_jobs_finished_total{status=\"REQUIRES_REVIEW\"} 1"), "{text}");
        Ok(())
    }

    /// P25.7: start-up recovery counts a job it gives up on, as the reaper does.
    #[test]
    fn start_up_recovery_giving_up_counts_a_review_but_a_requeue_counts_nothing() -> Result<()> {
        for (attempts, reviewed) in [(1, false), (3, true)] {
            let (repo, id, _owner, _db) = leased_at("DOWNLOAD", Some(t0()))?;
            repo.pool.get()?.execute("UPDATE queue SET attempts = ?, max_attempts = 3 WHERE id = ?", params![attempts, id])?;
            let text = rendered_metrics(|| {
                let report = repo.recover_on_startup_report("test-host").unwrap();
                assert_eq!((report.requeued, report.reviewed), (usize::from(!reviewed), usize::from(reviewed)), "{report:?}");
            });
            assert_eq!(text.contains("omni_jobs_finished_total{status=\"REQUIRES_REVIEW\"} 1"), reviewed, "{text}");
            assert_eq!(text.contains("omni_jobs_finished_total"), reviewed, "{text}");
        }
        Ok(())
    }

    #[test]
    fn a_reaper_recovery_of_a_delivered_job_counts_completed() -> Result<()> {
        let (repo, id, _owner, _db) = leased_at("ARCHIVE", Some(t0()))?;
        repo.pool.get()?.execute(
            "UPDATE queue SET lease_expires_at = '2000-01-01T00:00:00.000Z' WHERE id = ?",
            params![id],
        )?;
        let text = rendered_metrics(|| {
            repo.reap_expired_leases().unwrap();
        });
        assert!(text.contains("omni_jobs_finished_total{status=\"COMPLETED\"} 1"), "{text}");
        Ok(())
    }

    #[test]
    fn rejecting_a_held_job_counts_once_and_a_refused_rejection_counts_nothing() -> Result<()> {
        let (repo, id, owner, _db) = leased_at("VERIFY", Some(t0()))?;
        assert!(repo.hold_output(id, owner, "held/x.mxf", 10, "sha", None, Utc::now() + Duration::hours(1))?);
        assert!(repo.finish_at(id, owner, JobStatus::AwaitingApproval, None, None, None, t0())?);
        let text = rendered_metrics(|| {
            assert!(repo.reject_held(id, "other", "no", "desk").unwrap());
            assert!(!repo.reject_held(id, "other", "again", "desk").unwrap());
            assert!(!repo.expire_held(id, Utc::now()).unwrap());
        });
        assert!(text.contains("omni_jobs_finished_total{status=\"REQUIRES_REVIEW\"} 1"), "{text}");
        Ok(())
    }

    #[test]
    fn cancelling_counts_once_and_a_refused_cancel_or_a_pending_requeue_counts_nothing() -> Result<()> {
        let temp_db = NamedTempFile::new()?;
        let repo = Repository::new(temp_db.path())?;
        let id = repo.add_job("https://example.org/c", "1_T_C", "T", "C", "1", 10, JobStatus::Pending, None, None, None)?;
        let text = rendered_metrics(|| {
            assert_eq!(repo.cancel_job(id).unwrap(), CancelOutcome::Cancelled);
            assert_eq!(repo.cancel_job(id).unwrap(), CancelOutcome::NotCancellable);
            assert!(!repo.mark_completed_manually(999).unwrap());
        });
        assert!(text.contains("omni_jobs_finished_total{status=\"CANCELLED\"} 1"), "{text}");
        assert_eq!(text.matches("omni_jobs_finished_total{").count(), 1, "{text}");

        let id2 = repo.add_job("https://example.org/d", "1_T_D", "T", "D", "1", 10, JobStatus::RequiresReview, None, None, None)?;
        let text = rendered_metrics(|| assert!(repo.mark_completed_manually(id2).unwrap()));
        assert!(text.contains("omni_jobs_finished_total{status=\"COMPLETED_MANUAL\"} 1"), "{text}");
        Ok(())
    }

    #[test]
    fn a_held_job_is_not_counted_as_finished() -> Result<()> {
        let (repo, id, owner, _db) = leased_at("VERIFY", Some(t0()))?;
        let text = rendered_metrics(|| {
            assert!(repo.finish_at(id, owner, JobStatus::AwaitingApproval, None, None, None, t0()).unwrap());
        });
        assert!(!text.contains("omni_jobs_finished_total"), "{text}");
        Ok(())
    }

    #[test]
    fn job_counts_by_status_lists_every_status_with_zero_for_absent_ones() -> Result<()> {
        let temp_db = NamedTempFile::new()?;
        let repo = Repository::new(temp_db.path())?;
        for (n, status) in [("a", JobStatus::Pending), ("b", JobStatus::Pending), ("c", JobStatus::Failed)] {
            repo.add_job(
                &format!("https://example.org/{n}"), &format!("1_T_{n}"), "T", n, "1", 10,
                status, None, None, None,
            )?;
        }
        let counts = repo.job_counts_by_status()?;
        assert_eq!(counts.len(), JobStatus::ALL.len());
        let get = |s: JobStatus| counts.iter().find(|(k, _)| *k == s).map(|(_, n)| *n);
        assert_eq!(get(JobStatus::Pending), Some(2));
        assert_eq!(get(JobStatus::Failed), Some(1));
        assert_eq!(get(JobStatus::AwaitingApproval), Some(0));
        assert_eq!(get(JobStatus::Completed), Some(0));
        Ok(())
    }

    #[test]
    fn repository_announces_stage_finish_and_throttled_progress() -> Result<()> {
        let (repo, id, owner, _db) = leased_at("DOWNLOAD", Some(t0()))?;
        let bus = crate::events::EventBus::new();
        let mut rx = bus.subscribe();
        let repo = repo.with_events(bus);
        let next = |rx: &mut tokio::sync::broadcast::Receiver<String>| -> serde_json::Value {
            serde_json::from_str(&rx.try_recv().expect("an event")).unwrap()
        };
        repo.set_stage(id, owner, JobStage::Probe)?;
        let v = next(&mut rx);
        assert_eq!((v["type"].as_str(), v["id"].as_i64(), v["stage"].as_str()), (Some("job"), Some(id), Some("PROBE")));
        assert_eq!(v["status"], "RUNNING");
        assert!(repo.update_job_progress(id, owner, 10.0, "x", "--")?);
        assert!(repo.update_job_progress(id, owner, 11.0, "x", "--")?);
        let v = next(&mut rx);
        assert_eq!(v["progress"], 10.0);
        assert_eq!(v["speed"], "x");
        assert_eq!(v["eta"], "--");
        assert_eq!(v["stage"], "PROBE");
        assert!(rx.try_recv().is_err(), "second tick inside a second is dropped");
        // A refused move announces nothing.
        assert!(!repo.set_stage(id, "someone-else", JobStage::Transcode)?);
        assert!(rx.try_recv().is_err());
        repo.finish(id, owner, JobStatus::Completed, None, None, None)?;
        let v = next(&mut rx);
        assert_eq!((v["status"].as_str(), v["stage"].as_str(), v["progress"].as_f64()), (Some("COMPLETED"), Some("DONE"), Some(100.0)));
        Ok(())
    }

    #[test]
    fn progress_and_the_report_need_the_lease() -> Result<()> {
        let temp_db = NamedTempFile::new()?;
        let repo = Repository::new(temp_db.path())?;
        let id = repo.enqueue(&NewJob::new("https://example.gr/lease/1", "1_ARGYRI_LEASE", "ARGYRI"), DEFAULT_DEDUP_WINDOW_HOURS)?.job_id();
        assert_eq!(repo.lease_job("w1", 60)?.map(|j| j.id), Some(id));
        let row = |repo: &Repository| -> Result<(f64, String, Option<String>)> {
            Ok(repo.pool.get()?.query_row(
                "SELECT progress, updated_at, compliance_json FROM queue WHERE id = ?",
                params![id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )?)
        };
        assert!(repo.update_job_progress(id, "w1", 40.0, "1x", "00:10")?);
        assert_eq!(row(&repo)?.0, 40.0);
        assert!(repo.set_compliance_report(id, "w1", r#"{"pass":true}"#)?);
        assert!(!repo.update_job_progress(id, "w2", 60.0, "1x", "00:05")?, "another run's write");
        assert_eq!(row(&repo)?.0, 40.0);

        assert_eq!(repo.cancel_job(id)?, CancelOutcome::Cancelled);
        let after_cancel = row(&repo)?;
        assert!(!repo.update_job_progress(id, "w1", 70.0, "1x", "00:01")?, "a cancelled run's write");
        assert!(!repo.set_compliance_report(id, "w1", r#"{"pass":false}"#)?);
        let now = row(&repo)?;
        assert_eq!(now.0, 40.0);
        assert_eq!(now.1, after_cancel.1, "updated_at must not move");
        assert_eq!(now.2.as_deref(), Some(r#"{"pass":true}"#));
        Ok(())
    }

    #[test]
    fn a_progress_write_without_the_lease_sends_no_event() -> Result<()> {
        let temp_db = NamedTempFile::new()?;
        let repo = Repository::new(temp_db.path())?;
        let id = repo.enqueue(&NewJob::new("https://example.gr/lease/2", "1_ARGYRI_EVENT", "ARGYRI"), DEFAULT_DEDUP_WINDOW_HOURS)?.job_id();
        assert_eq!(repo.lease_job("w1", 60)?.map(|j| j.id), Some(id));
        let bus = crate::events::EventBus::new();
        let mut rx = bus.subscribe();
        let repo = repo.with_events(bus);
        assert!(!repo.update_job_progress(id, "w2", 60.0, "1x", "00:05")?);
        assert!(
            matches!(rx.try_recv(), Err(tokio::sync::broadcast::error::TryRecvError::Empty)),
            "a run without the lease must not move the desk's bar"
        );
        Ok(())
    }

    /// P15.5: a photo link closed by its worker leaves an INFO line in the
    /// history; any other CANCELLED or failed ending keeps its ERROR line.
    #[test]
    fn a_photo_finish_is_logged_as_info_and_other_endings_keep_their_level() -> Result<()> {
        let temp_db = NamedTempFile::new()?;
        let repo = Repository::new(temp_db.path())?;
        let finished = |n: u32, status: JobStatus, code: Option<&str>| -> Result<(String, String)> {
            let job = crate::models::NewJob::new(format!("https://example.gr/p155/{n}"), format!("{n}_ARGYRI_P155"), "ARGYRI");
            let id = repo.enqueue(&job, DEFAULT_DEDUP_WINDOW_HOURS)?.job_id();
            assert_eq!(repo.lease_job("w1", 120)?.map(|j| j.id), Some(id));
            assert!(repo.finish(id, "w1", status, code, Some("x"), None)?);
            let events = repo.get_job_events(id, 50)?;
            let e = events.into_iter().find(|e| e.message.starts_with("Finished as")).expect("the finish line");
            Ok((e.level, e.message))
        };
        assert_eq!(
            finished(1, JobStatus::Cancelled, Some("IS_PHOTO"))?,
            ("INFO".to_string(), "Finished as CANCELLED (IS_PHOTO)".to_string())
        );
        assert_eq!(finished(2, JobStatus::Cancelled, Some("NO_STREAM_FOUND"))?.0, "ERROR");
        assert_eq!(finished(3, JobStatus::Cancelled, None)?.0, "ERROR");
        assert_eq!(finished(4, JobStatus::RequiresReview, Some("IS_PHOTO"))?.0, "ERROR");
        assert_eq!(finished(5, JobStatus::RequiresReview, Some("NO_STREAM_FOUND"))?.0, "ERROR");
        assert_eq!(finished(6, JobStatus::Completed, None)?.0, "INFO");
        Ok(())
    }

    #[test]
    fn test_repository_lifecycle() -> Result<()> {
        let temp_db = NamedTempFile::new()?;
        let repo = Repository::new(temp_db.path())?;

        // 1. User CRUD
        let user_id = repo.create_user("journalist@example.gr", "hash123", UserRole::User, "Maria Papadaki", Some("PAPADAKI"))?;
        let user = repo.get_user_by_id(user_id)?.expect("User must exist");
        assert_eq!(user.email, "journalist@example.gr");
        assert_eq!(user.journalist_surname.as_deref(), Some("PAPADAKI"));

        // 2. Journalist Mapping
        repo.save_journalist("PAPADAKI", "Maria Papadaki", &["m.papadaki@example.gr".to_string()], 10)?;
        let mapped_surname = repo.find_journalist_by_email("m.papadaki@example.gr")?;
        assert_eq!(mapped_surname.as_deref(), Some("PAPADAKI"));

        // 3. Queue Job Insertion & Atomic Leasing
        let job_id = repo.add_job(
            "https://www.youtube.com/watch?v=12345",
            "1_PAPADAKI_PARADE",
            "PAPADAKI",
            "PARADE",
            "1",
            10,
            JobStatus::Pending,
            Some(user_id),
            Some("ΓΙΑ ΠΛΑΝΑ"),
            Some("newsroom@example.gr"),
        )?;
        assert!(job_id > 0);

        let owner = "test-host:1:0";
        let leased = repo.lease_job(owner, 120)?.expect("Job must be leased");
        assert_eq!(leased.id, job_id);
        assert_eq!(leased.status, JobStatus::Running);
        assert_eq!(leased.stage, JobStage::Extract);

        // 4. Progress and Stage Updates
        assert!(repo.update_job_progress(job_id, owner, 45.5, "12.4MB/s", "00:15")?);
        repo.set_stage(job_id, owner, JobStage::Transcode)?;

        let current_job = repo.get_job(job_id)?.expect("Job must exist");
        assert_eq!(current_job.status, JobStatus::Running);
        assert_eq!(current_job.stage, JobStage::Transcode);
        assert_eq!(current_job.progress, 45.5);

        // 5. Completion
        repo.finish(job_id, owner, JobStatus::Completed, None, None, Some("C:/Watchfolder/1_PAPADAKI_PARADE.mxf"))?;
        repo.update_job_status(job_id, JobStatus::Completed, None, None, Some(120.5))?;
        let completed_job = repo.get_job(job_id)?.expect("Job must exist");
        assert_eq!(completed_job.status, JobStatus::Completed);
        assert_eq!(completed_job.duration_secs, 120.5);

        // 6. Audit Logging
        repo.log_audit("INFO", "INGEST", "Job ingested cleanly")?;
        let audits = repo.get_recent_audit_logs(5)?;
        assert!(!audits.is_empty());
        assert_eq!(audits[0].category, "INGEST");

        Ok(())
    }
}



/// How many taxonomy backups are kept (plan P4.27).
pub const TAXONOMY_BACKUPS_KEPT: usize = 30;

/// One file in `data/backups/taxonomy/`.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
pub struct TaxonomyBackup {
    pub name: String,
    pub bytes: u64,
    pub groups: usize,
    pub people: usize,
}

/// The `held_url` of each of the job's attempts MCR rejected, oldest first.
fn rejected_urls_in(conn: &rusqlite::Connection, job_id: i64) -> Result<Vec<String>> {
    let mut stmt = conn.prepare(
        "SELECT held_url FROM repair_attempts
         WHERE job_id = ? AND mcr_decision = 'rejected' AND held_url IS NOT NULL ORDER BY id",
    )?;
    let rows = stmt.query_map(params![job_id], |r| r.get::<_, String>(0))?;
    Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
}

/// [`Repository::recipe_record_on`]'s answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RecipeRecord {
    /// The language model wrote it.
    pub by_model: bool,
    /// MCR rejected a video of it on that site.
    pub rejected: bool,
}

/// What «Λάθος βίντεο» on an auto-delivered video did (P10.16a).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WrongVideoOutcome {
    Recorded,
    /// Pressed before: nothing changed.
    AlreadyDone,
    /// The job's latest repair attempt did not deliver without approval, or its file was
    /// replaced by a new download.
    NotAutoDelivered,
}

/// What a decision teaches the recipe store (P10.13).
#[derive(Clone, Copy, PartialEq, Eq)]
enum Learn {
    Nothing,
    /// MCR approved the held video: the recipe behind it gains an approval.
    Approved,
    /// MCR said it is the wrong video: the recipe is rejected on that site and
    /// the address is skipped for 30 days.
    WrongVideo,
}

/// How long «Λάθος βίντεο» keeps an address out of the ladder, and how many a domain keeps.
const SKIP_DAYS: i64 = 30;
const SKIPS_PER_DOMAIN: i64 = 50;

/// The repair attempt a decision is about.
struct OpenHold {
    id: i64,
    recipe_id: Option<i64>,
    recipe_hash: Option<String>,
    domain: Option<String>,
    held_url: Option<String>,
    candidates_json: Option<String>,
    next_index: i64,
}

/// The job's latest repair attempt that held a video nobody decided on yet.
fn open_hold(tx: &rusqlite::Transaction<'_>, job_id: i64) -> Result<Option<OpenHold>> {
    Ok(tx
        .query_row(
            "SELECT id, recipe_id, recipe_hash, domain, held_url, candidates_json, next_index FROM repair_attempts
             WHERE job_id = ? AND outcome = 'held' AND mcr_decision IS NULL ORDER BY id DESC LIMIT 1",
            params![job_id],
            |r| {
                Ok(OpenHold {
                    id: r.get(0)?,
                    recipe_id: r.get(1)?,
                    recipe_hash: r.get(2)?,
                    domain: r.get(3)?,
                    held_url: r.get(4)?,
                    candidates_json: r.get(5)?,
                    next_index: r.get(6)?,
                })
            },
        )
        .optional()?)
}

/// MCR decided about a held video: note it on the job's latest repair attempt
/// that held one and has no decision yet, and teach the recipe store what the
/// decision says (P10.13), in the same transaction as the decision itself, so
/// a failure of either rolls both back. Nothing to note for a hold the ladder
/// did not make. Returns that attempt.
fn note_mcr_decision(
    tx: &rusqlite::Transaction<'_>,
    job_id: i64,
    decision: &str,
    reason: Option<&str>,
    learn: Learn,
    now: chrono::DateTime<Utc>,
) -> Result<Option<OpenHold>> {
    let Some(hold) = open_hold(tx, job_id)? else { return Ok(None) };
    tx.execute(
        "UPDATE repair_attempts SET mcr_decision = ?, mcr_reason = ? WHERE id = ?",
        params![decision, reason, hold.id],
    )?;
    // A rejection, for any reason, ends the recipe's trust on that site for good (P10.16b).
    if decision == "rejected" {
        if let Some(domain) = hold.domain.as_deref() {
            recipe_sql::record_rejection(tx, hold.recipe_hash.as_deref(), domain, now)?;
        }
    }
    if learn == Learn::Nothing {
        return Ok(Some(hold));
    }
    if let (Some(recipe_id), Some(domain)) = (hold.recipe_id, hold.domain.as_deref()) {
        recipe_sql::learn_from_mcr(tx, recipe_id, hold.recipe_hash.as_deref(), domain, learn == Learn::Approved, now)?;
    }
    if learn == Learn::WrongVideo {
        if let (Some(domain), Some(pattern)) = (hold.domain.as_deref(), hold.held_url.as_deref().and_then(crate::urlnorm::skip_pattern)) {
            write_skip(tx, domain, &pattern, now)?;
        }
    }
    Ok(Some(hold))
}

/// Remember `pattern` as a wrong video on `domain` for 30 days (a second
/// rejection extends it); the domain keeps at most 50, the soonest to expire out.
fn write_skip(tx: &rusqlite::Transaction<'_>, domain: &str, pattern: &str, now: chrono::DateTime<Utc>) -> Result<()> {
    let until = timestamps::format(now + Duration::days(SKIP_DAYS));
    tx.execute(
        "INSERT INTO repair_skips (domain, pattern, until) VALUES (?, ?, ?)
         ON CONFLICT(domain, pattern) DO UPDATE SET until = MAX(until, excluded.until)",
        params![domain, pattern, until],
    )?;
    tx.execute(
        "DELETE FROM repair_skips WHERE domain = ?1 AND pattern NOT IN
           (SELECT pattern FROM repair_skips WHERE domain = ?1 ORDER BY until DESC, rowid DESC LIMIT ?2)",
        params![domain, SKIPS_PER_DOMAIN],
    )?;
    Ok(())
}

/// The still-valid skip patterns of `domain`, each in the form
/// [`crate::urlnorm::skip_pattern`] gives today (P14.3c: one saved before the
/// `url` 2.5.9 upgrade still matches the same video).
fn skips_of(tx: &rusqlite::Connection, domain: &str, now: chrono::DateTime<Utc>) -> Result<Vec<String>> {
    let mut stmt = tx.prepare("SELECT pattern FROM repair_skips WHERE domain = ? AND until > ? ORDER BY pattern")?;
    let rows = stmt.query_map(params![domain, timestamps::format(now)], |r| r.get::<_, String>(0))?;
    let mut skips: Vec<String> = rows.collect::<rusqlite::Result<Vec<_>>>()?.iter().map(|p| crate::urlnorm::canonical_skip_pattern(p)).collect();
    skips.sort();
    skips.dedup();
    Ok(skips)
}

/// The places in `candidates_json` after `next_index` that may still be
/// offered: not an address MCR rejected or the one held, and not skipped.
fn next_options(candidates_json: Option<&str>, next_index: i64, excluded: &[String], skips: &[String]) -> Vec<usize> {
    let list: Vec<serde_json::Value> = candidates_json.and_then(|t| serde_json::from_str(t).ok()).unwrap_or_default();
    let barred: std::collections::HashSet<String> = excluded.iter().map(|u| crate::urlnorm::normalize(u)).collect();
    // The held and the rejected addresses are skipped by pattern too: a copy that differs
    // only in its query is the same video, and the decision's own skip would bar it.
    let barred_patterns: std::collections::HashSet<String> = excluded.iter().filter_map(|u| crate::urlnorm::skip_pattern(u)).collect();
    let first = usize::try_from(next_index).map_or(0, |i| i + 1);
    list.iter()
        .enumerate()
        .skip(first)
        .filter(|(_, c)| {
            let Some(url) = c.get("url").and_then(serde_json::Value::as_str) else { return false };
            !barred.contains(&crate::urlnorm::normalize(url))
                && !crate::urlnorm::skip_pattern(url).is_some_and(|p| skips.contains(&p) || barred_patterns.contains(&p))
        })
        .map(|(i, _)| i)
        .collect()
}

/// `taxonomy-20260930T134501123Z-before-import.json`, and nothing else: no
/// separators, so a name from a request can never leave the directory.
fn valid_backup_name(name: &str) -> bool {
    let Some(rest) = name.strip_prefix("taxonomy-").and_then(|r| r.strip_suffix(".json")) else {
        return false;
    };
    rest.len() <= 60 && rest.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
}

fn upsert_group(conn: &rusqlite::Connection, g: &Group) -> Result<()> {
    conn.execute(
        r#"
        INSERT INTO groups (code, name, kind, keywords, description, created_at)
        VALUES (?, ?, ?, ?, ?, ?)
        ON CONFLICT(code) DO UPDATE SET
            name = excluded.name,
            kind = excluded.kind,
            keywords = excluded.keywords,
            description = excluded.description
        "#,
        params![g.code, g.name, g.kind, serde_json::to_string(&g.keywords)?, g.description, timestamps::now_string()],
    )?;
    Ok(())
}

fn site_from_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<SiteRow> {
    let ts = |i: usize| -> rusqlite::Result<Option<chrono::DateTime<Utc>>> {
        Ok(timestamps::parse_opt(r.get::<_, Option<String>>(i)?))
    };
    Ok(SiteRow {
        domain: r.get(0)?,
        recent: r.get(1)?,
        consecutive_fail: r.get(2)?,
        last_ok_at: ts(3)?,
        last_fail_at: ts(4)?,
        last_code: r.get(5)?,
        state: SiteState::parse(&r.get::<_, String>(6)?),
        state_since: ts(7)?,
        llm_breaker_until: ts(8)?,
    })
}

fn read_canaries(conn: &rusqlite::Connection, domain: Option<&str>) -> Result<Vec<crate::models::SiteCanary>> {
    let mut stmt = conn.prepare(
        "SELECT id, domain, url, job_id, added_at, last_checked_at, last_ok, last_detail, fail_count
         FROM site_canaries WHERE (?1 IS NULL OR domain = ?1) ORDER BY added_at DESC, id DESC",
    )?;
    let rows = stmt
        .query_map(params![domain], |r| {
            Ok(crate::models::SiteCanary {
                id: r.get(0)?,
                domain: r.get(1)?,
                url: r.get(2)?,
                job_id: r.get(3)?,
                added_at: timestamps::parse_opt(r.get(4)?),
                last_checked_at: timestamps::parse_opt(r.get(5)?),
                last_ok: r.get::<_, Option<i64>>(6)?.map(|v| v != 0),
                last_detail: r.get(7)?,
                fail_count: r.get(8)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

fn read_site(conn: &rusqlite::Connection, domain: &str) -> Result<Option<SiteRow>> {
    Ok(conn
        .query_row(
            "SELECT domain, recent, consecutive_fail, last_ok_at, last_fail_at, last_code,
                    state, state_since, llm_breaker_until
             FROM site_stats WHERE domain = ?",
            params![domain],
            site_from_row,
        )
        .optional()?)
}

/// Replace one journalist's memberships with `codes`, in order.
fn replace_memberships(conn: &rusqlite::Connection, surname: &str, codes: &[String]) -> Result<()> {
    let jid: i64 = conn
        .query_row("SELECT id FROM journalists WHERE surname = ?", params![surname], |r| r.get(0))
        .optional()?
        .ok_or_else(|| anyhow::anyhow!("no journalist named {surname}"))?;
    conn.execute("DELETE FROM journalist_groups WHERE journalist_id = ?", params![jid])?;
    for (pos, code) in codes.iter().enumerate() {
        let code = code.trim().to_uppercase();
        let gid: i64 = conn
            .query_row("SELECT id FROM groups WHERE code = ?", params![code], |r| r.get(0))
            .optional()?
            .ok_or_else(|| anyhow::anyhow!("no group {code}"))?;
        conn.execute(
            "INSERT OR IGNORE INTO journalist_groups (journalist_id, group_id, position) VALUES (?, ?, ?)",
            params![jid, gid, pos as i64],
        )?;
    }
    Ok(())
}

#[cfg(test)]
mod own_job_tests {
    use super::*;
    use tempfile::NamedTempFile;

    fn job_for(repo: &Repository, user: i64, tag: &str) -> Result<i64> {
        repo.add_job(
            &format!("https://example.test/video/{tag}"),
            &format!("1_TESTER_{tag}"),
            "TESTER",
            tag,
            "1",
            0,
            JobStatus::Pending,
            Some(user),
            None,
            None,
        )
    }

    fn status_of(repo: &Repository, id: i64) -> String {
        let conn = repo.pool.get().unwrap();
        conn.query_row("SELECT status FROM queue WHERE id = ?", params![id], |r| r.get(0)).unwrap()
    }

    #[test]
    fn cancel_own_pending_refuses_another_users_job_and_leaves_it_pending() -> Result<()> {
        let db = NamedTempFile::new()?;
        let repo = Repository::new(db.path())?;
        let a = repo.create_user("a@example.test", "pw", UserRole::User, "A Tester", Some("TESTERA"))?;
        let b = repo.create_user("b@example.test", "pw", UserRole::User, "B Tester", Some("TESTERB"))?;
        let job = job_for(&repo, a, "ONE")?;

        assert_eq!(repo.cancel_own_pending(job, b)?, OwnCancelOutcome::NotFound);
        assert_eq!(status_of(&repo, job), "PENDING");
        assert_eq!(repo.cancel_own_pending(9999, a)?, OwnCancelOutcome::NotFound);
        assert_eq!(repo.cancel_own_pending(job, a)?, OwnCancelOutcome::Cancelled);
        assert_eq!(status_of(&repo, job), "CANCELLED");
        // Already cancelled: own job, no longer waiting.
        assert_eq!(repo.cancel_own_pending(job, a)?, OwnCancelOutcome::NotCancellable);
        Ok(())
    }

    #[test]
    fn cancel_own_pending_refuses_running_and_completed() -> Result<()> {
        let db = NamedTempFile::new()?;
        let repo = Repository::new(db.path())?;
        let a = repo.create_user("a@example.test", "pw", UserRole::User, "A Tester", Some("TESTERA"))?;
        for (tag, status) in [("RUN", "RUNNING"), ("DONE", "COMPLETED")] {
            let job = job_for(&repo, a, tag)?;
            repo.pool.get()?.execute("UPDATE queue SET status = ? WHERE id = ?", params![status, job])?;
            assert_eq!(repo.cancel_own_pending(job, a)?, OwnCancelOutcome::NotCancellable);
            assert_eq!(status_of(&repo, job), status);
        }
        Ok(())
    }

    #[test]
    fn notify_preference_is_per_user_and_defaults_off() -> Result<()> {
        let db = NamedTempFile::new()?;
        let repo = Repository::new(db.path())?;
        let a = repo.create_user("a@example.test", "pw", UserRole::User, "A Tester", None)?;
        let b = repo.create_user("b@example.test", "pw", UserRole::User, "B Tester", None)?;
        assert_eq!(repo.get_notify_on_completion(a)?, Some(false));
        assert!(repo.set_notify_on_completion(a, true)?);
        assert_eq!(repo.get_notify_on_completion(a)?, Some(true));
        assert_eq!(repo.get_notify_on_completion(b)?, Some(false));
        assert_eq!(repo.get_notify_on_completion(424242)?, None);
        Ok(())
    }

    #[test]
    fn notify_column_is_added_with_default_zero_to_existing_users() -> Result<()> {
        // A database that stopped just before the notify migration, with a user already in it.
        let mut conn = rusqlite::Connection::open_in_memory()?;
        migrations::current_version(&conn)?;
        let notify_v = migrations::MIGRATIONS.iter().find(|(_, sql)| sql.contains("notify_on_completion")).map(|(v, _)| *v).expect("the notify migration exists");
        for (v, sql) in migrations::MIGRATIONS.iter().filter(|(v, _)| *v < notify_v) {
            conn.execute_batch(sql)?;
            conn.execute(
                "INSERT OR IGNORE INTO schema_version (version, applied_at) VALUES (?, 'x')",
                params![v],
            )?;
        }
        conn.execute(
            "INSERT INTO users (email, password_hash, role, full_name, is_active) VALUES ('old@example.test','h','user','Old',1)",
            [],
        )?;
        migrations::apply(&mut conn, None)?;
        let n: i64 = conn.query_row(
            "SELECT notify_on_completion FROM users WHERE email='old@example.test'", [], |r| r.get(0))?;
        assert_eq!(n, 0);
        assert_eq!(migrations::current_version(&conn)?, migrations::target_version());
        Ok(())
    }
}

#[cfg(test)]
mod mail_job_tests {
    use super::*;
    use tempfile::NamedTempFile;

    const MAIL: &str = "<p177@news.example>";

    /// A job of mail `key` for `url` under `journalist`, then put in `status`.
    fn job_of(repo: &Repository, key: &str, url: &str, journalist: &str, status: JobStatus) -> Result<i64> {
        let mut new = NewJob::new(url, "1_TEST_P177", journalist);
        new.email_message_id = Some(key.to_string());
        let id = repo.enqueue(&new, DEFAULT_DEDUP_WINDOW_HOURS)?.job_id();
        repo.pool.get()?.execute("UPDATE queue SET status = ? WHERE id = ?", params![status.as_str(), id])?;
        Ok(id)
    }

    /// P17.7: a mail's job is found in every status and under any journalist,
    /// the oldest first; the same link in another mail is not this mail's job.
    #[test]
    fn job_of_mail_finds_the_mails_own_job_in_any_status() -> Result<()> {
        let db = NamedTempFile::new()?;
        let repo = Repository::new(db.path())?;
        let statuses = [
            JobStatus::Pending,
            JobStatus::ManualDownload,
            JobStatus::RequiresReview,
            JobStatus::Completed,
            JobStatus::Cancelled,
        ];
        for (i, status) in statuses.into_iter().enumerate() {
            let url = format!("https://www.youtube.com/watch?v=p177mail{i:03}");
            let id = job_of(&repo, MAIL, &url, "KOSTAKI", status)?;
            assert_eq!(repo.job_of_mail(MAIL, &url)?, Some((id, status)), "{status:?}");
        }

        // The link as written another way is the same link.
        let first = repo.job_of_mail(MAIL, "https://www.youtube.com/watch?v=p177mail000")?;
        assert_eq!(repo.job_of_mail(MAIL, "https://youtu.be/p177mail000?si=abc")?, first);

        // Another mail's job with the same link: not found.
        let url = "https://www.youtube.com/watch?v=p177other";
        job_of(&repo, "<other@news.example>", url, "KOSTAKI", JobStatus::ManualDownload)?;
        assert_eq!(repo.job_of_mail(MAIL, url)?, None);

        // Under another journalist (a second reading named someone else): the same job.
        let theirs = job_of(&repo, MAIL, "https://we.tl/t-p177", "MAVRAKI", JobStatus::ManualDownload)?;
        assert_eq!(repo.job_of_mail(MAIL, "https://we.tl/t-p177")?, Some((theirs, JobStatus::ManualDownload)));

        // Two jobs of the mail for one link: the oldest.
        job_of(&repo, MAIL, "https://we.tl/t-p177", "KOSTAKI", JobStatus::ManualDownload)?;
        assert_eq!(repo.job_of_mail(MAIL, "https://we.tl/t-p177")?, Some((theirs, JobStatus::ManualDownload)));
        Ok(())
    }

    /// P17.7: an attachment id may differ only in letter case; those are two
    /// attachments, and each link finds only its own job.
    #[test]
    fn job_of_mail_compares_attachment_links_exactly() -> Result<()> {
        let db = NamedTempFile::new()?;
        let repo = Repository::new(db.path())?;
        let upper = "attachment://p177@news.example/AAMkAtt+Q=";
        let lower = "attachment://p177@news.example/aamkatt+q=";
        let a = job_of(&repo, MAIL, upper, "KOSTAKI", JobStatus::ManualDownload)?;
        assert_eq!(repo.job_of_mail(MAIL, lower)?, None, "another attachment found this one's job");
        let b = job_of(&repo, MAIL, lower, "KOSTAKI", JobStatus::ManualDownload)?;
        assert_ne!(a, b);
        assert_eq!(repo.job_of_mail(MAIL, upper)?.map(|f| f.0), Some(a));
        assert_eq!(repo.job_of_mail(MAIL, lower)?.map(|f| f.0), Some(b));
        Ok(())
    }

    /// P17.7: a status this build does not know reads as REQUIRES_REVIEW, as
    /// `map_job_row` reads it; one odd row must not fail the mail.
    #[test]
    fn job_of_mail_reads_an_unknown_status_as_requires_review() -> Result<()> {
        let db = NamedTempFile::new()?;
        let repo = Repository::new(db.path())?;
        let url = "https://www.youtube.com/watch?v=p177bad";
        let id = job_of(&repo, MAIL, url, "KOSTAKI", JobStatus::Pending)?;
        repo.pool.get()?.execute("UPDATE queue SET status = 'FROM_THE_FUTURE' WHERE id = ?", params![id])?;
        assert_eq!(repo.job_of_mail(MAIL, url)?, Some((id, JobStatus::RequiresReview)));
        Ok(())
    }

    /// P17.7: what a mail made itself, oldest first; not another mail's jobs,
    /// not the videos found in its article.
    #[test]
    fn jobs_of_mail_lists_the_mails_own_jobs_oldest_first() -> Result<()> {
        let db = NamedTempFile::new()?;
        let repo = Repository::new(db.path())?;
        let a = job_of(&repo, MAIL, "https://www.youtube.com/watch?v=p177list1", "KOSTAKI", JobStatus::Pending)?;
        let b = job_of(&repo, MAIL, "https://we.tl/t-p177list2", "KOSTAKI", JobStatus::ManualDownload)?;
        job_of(&repo, "<other@news.example>", "https://www.youtube.com/watch?v=p177list3", "KOSTAKI", JobStatus::Pending)?;
        let child = job_of(&repo, MAIL, "https://www.youtube.com/watch?v=p177list4", "KOSTAKI", JobStatus::Pending)?;
        repo.pool.get()?.execute("UPDATE queue SET parent_job_id = ? WHERE id = ?", params![a, child])?;

        let ids: Vec<i64> = repo.jobs_of_mail(MAIL)?.iter().map(|j| j.id).collect();
        assert_eq!(ids, vec![a, b]);
        assert!(repo.jobs_of_mail("<nobody@news.example>")?.is_empty());
        Ok(())
    }
}
