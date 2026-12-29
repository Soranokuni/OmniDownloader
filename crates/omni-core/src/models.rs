use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

/// Coarse job state (plan P1.1).
///
/// The fine-grained position in the pipeline lives in [`JobStage`]. Splitting
/// them means the queue can ask "is this job running?" with one predicate, and
/// adding a stage never requires touching status handling or the UI's status
/// filters.
///
/// `as_str` values are a stable API: they appear in the REST responses, the SSE
/// stream and the panels' filters. Keep the existing spellings working.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum JobStatus {
    /// Waiting for a worker. Also where retries land.
    Pending,
    /// A worker holds a live lease on it. The stage says where it is.
    Running,
    Completed,
    /// Terminal failure; the error_code says why and whether a retry would help.
    Failed,
    /// Needs a human in MCR. Never delivered.
    RequiresReview,
    /// A file-locker link a human must fetch (WeTransfer and friends).
    ManualDownload,
    /// Cancelled by an operator.
    Cancelled,
    /// The operator dropped the file into Dalet themselves.
    CompletedManual,
    /// The video is made and checked but held back; MCR approves or rejects
    /// it (P10.5). Never leased, never delivered until approved.
    AwaitingApproval,
}

impl JobStatus {
    /// Every status, for the metrics' per-status counts (a status with no job still gets a line).
    pub const ALL: [JobStatus; 9] = [
        Self::Pending,
        Self::Running,
        Self::Completed,
        Self::Failed,
        Self::RequiresReview,
        Self::ManualDownload,
        Self::Cancelled,
        Self::CompletedManual,
        Self::AwaitingApproval,
    ];

    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Pending => "PENDING",
            Self::Running => "RUNNING",
            Self::Completed => "COMPLETED",
            Self::Failed => "FAILED",
            Self::RequiresReview => "REQUIRES_REVIEW",
            Self::ManualDownload => "MANUAL_DOWNLOAD",
            Self::Cancelled => "CANCELLED",
            Self::CompletedManual => "COMPLETED_MANUAL",
            Self::AwaitingApproval => "AWAITING_APPROVAL",
        }
    }

    /// Parse a stored status.
    ///
    /// Returns `None` for anything unrecognised rather than silently mapping it
    /// to RequiresReview, which hid database corruption behind a plausible
    /// state (defect D-21). Callers decide what to do with an unknown value;
    /// the repository logs it.
    pub fn parse(s: &str) -> Option<Self> {
        Some(match s.trim().to_uppercase().as_str() {
            "PENDING" => Self::Pending,
            "RUNNING" => Self::Running,
            "COMPLETED" => Self::Completed,
            "FAILED" => Self::Failed,
            "REQUIRES_REVIEW" => Self::RequiresReview,
            "MANUAL_DOWNLOAD" => Self::ManualDownload,
            "CANCELLED" => Self::Cancelled,
            "COMPLETED_MANUAL" => Self::CompletedManual,
            "AWAITING_APPROVAL" => Self::AwaitingApproval,
            // Legacy states from before the state machine; migration 2 rewrites
            // the rows, but a downgrade or an external tool could still write one.
            "EXTRACTING" | "DOWNLOADING" | "TRANSCODING" | "REWRAPPING" => Self::Running,
            _ => return None,
        })
    }

    /// Nothing further will happen to this job without an operator acting.
    /// A held job is not terminal: its file is still in `temp/held` and the
    /// approval, rejection or expiry sweep decides what becomes of it.
    pub fn is_terminal(&self) -> bool {
        matches!(
            self,
            Self::Completed
                | Self::Failed
                | Self::Cancelled
                | Self::CompletedManual
                | Self::RequiresReview
                | Self::ManualDownload
        )
    }

    /// The job still occupies the queue: dedup must consider it.
    pub fn is_active(&self) -> bool {
        matches!(self, Self::Pending | Self::Running)
    }
}

/// Position within the pipeline for a RUNNING job (plan P1.10).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum JobStage {
    Queued,
    Extract,
    Download,
    Probe,
    Transcode,
    Rewrap,
    Verify,
    Deliver,
    Archive,
    Done,
}

impl JobStage {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Queued => "QUEUED",
            Self::Extract => "EXTRACT",
            Self::Download => "DOWNLOAD",
            Self::Probe => "PROBE",
            Self::Transcode => "TRANSCODE",
            Self::Rewrap => "REWRAP",
            Self::Verify => "VERIFY",
            Self::Deliver => "DELIVER",
            Self::Archive => "ARCHIVE",
            Self::Done => "DONE",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Some(match s.trim().to_uppercase().as_str() {
            "QUEUED" => Self::Queued,
            "EXTRACT" => Self::Extract,
            "DOWNLOAD" => Self::Download,
            "PROBE" => Self::Probe,
            "TRANSCODE" => Self::Transcode,
            "REWRAP" => Self::Rewrap,
            "VERIFY" => Self::Verify,
            "DELIVER" => Self::Deliver,
            "ARCHIVE" => Self::Archive,
            "DONE" => Self::Done,
            _ => return None,
        })
    }

    /// Greek label for the MCR panel's stage chip.
    pub fn label_el(&self) -> &'static str {
        match self {
            Self::Queued => "Σε αναμονή",
            Self::Extract => "Εντοπισμός",
            Self::Download => "Λήψη",
            Self::Probe => "Έλεγχος πηγής",
            Self::Transcode => "Μετατροπή",
            Self::Rewrap => "Ενθυλάκωση",
            Self::Verify => "Επαλήθευση",
            Self::Deliver => "Παράδοση",
            Self::Archive => "Αρχειοθέτηση",
            Self::Done => "Ολοκληρώθηκε",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Job {
    pub id: i64,
    pub url: String,
    pub slug: String,
    pub journalist: String,
    pub keyword: String,
    pub index_str: String,
    pub status: JobStatus,
    /// Where in the pipeline a RUNNING job is; `Queued` otherwise.
    pub stage: JobStage,
    pub progress: f64,
    pub speed: String,
    pub eta: String,
    pub priority: i32,
    pub error_message: Option<String>,
    pub media_format: String,
    pub file_path: Option<String>,
    pub duration_secs: f64,
    pub submitted_by_user_id: Option<i64>,
    pub email_source: Option<String>,
    pub notes: Option<String>,

    /// Dedup key (`omni_core::urlnorm`), not what gets downloaded.
    pub url_normalized: Option<String>,
    /// Times this job has been leased. Compared against `max_attempts`.
    pub attempts: i32,
    pub max_attempts: i32,
    /// `"{hostname}:{pid}:{worker_n}"` while leased, else `None`.
    pub lease_owner: Option<String>,
    pub lease_expires_at: Option<DateTime<Utc>>,
    pub stage_started_at: Option<DateTime<Utc>>,
    /// Retry backoff: `lease_job` will not pick the job up before this.
    pub not_before: Option<DateTime<Utc>>,
    /// Stable machine-readable failure reason; drives retries and MCR hints.
    pub error_code: Option<String>,
    /// The saved file of an emailed or uploaded video, kept for re-runs. A
    /// downloaded source lives in `temp/jobs/{id}/` and is moved to the archive
    /// after delivery (plan P1.7) or deleted with the workspace; attachments are
    /// copied there and stay with their store.
    pub source_path: Option<String>,
    /// Compliance report from the pre-delivery gate (plan P1.6).
    pub compliance_json: Option<String>,
    /// Alternative streams the sniffer found, for the MCR candidate picker.
    pub candidates_json: Option<String>,
    /// `direct` | `adapter:<name>` | `sniffer` | `attachment` | `locker`.
    pub extraction_method: Option<String>,
    /// `{"download_ms": .., "transcode_ms": ..}` for the benchmarks.
    pub stage_timings_json: Option<String>,
    pub email_message_id: Option<String>,
    /// The group the job was queued for (plan P4.18); a label only.
    #[serde(default)]
    pub group_code: Option<String>,
    /// Only the first N videos of the article (plan P4.33); `None` is all.
    #[serde(default)]
    pub max_videos: Option<i64>,
    /// The job whose article this video was found in: set on article
    /// siblings (1B, 1C) and on offers MCR queued (plan P7.6).
    #[serde(default)]
    pub parent_job_id: Option<i64>,
    pub delivered_at: Option<DateTime<Utc>>,
    pub completed_at: Option<DateTime<Utc>>,
    /// When the desk took the job off a list (plan P7.1 live queue, P7.21
    /// review tab). `None`: shown.
    #[serde(default)]
    pub cleared_at: Option<DateTime<Utc>>,
    /// MCR's «Αφαίρεση» (P18.12): cancelled if it still ran, and hidden;
    /// `cleared_at` is set with it. `None`: not removed.
    #[serde(default)]
    pub removed_at: Option<DateTime<Utc>>,
    /// MCR's «Ολοκληρώθηκε» (P18.17): the job was closed as CANCELLED and
    /// the system sends no file. `None`: not marked.
    #[serde(default)]
    pub done_at: Option<DateTime<Utc>>,
    /// Who marked it (`Principal::audit_label`).
    #[serde(default)]
    pub done_by: Option<String>,
    /// Why `removed_at` is set: `None` = «Αφαίρεση», `archive` = «Αρχειοθέτηση» (P18.17).
    #[serde(default)]
    pub removed_kind: Option<String>,
    /// MCR's «Έγινε ingest» (P18.28): MCR took the delivered file into Dalet,
    /// and it was moved into `Ingested\` beside it. `None`: not marked.
    #[serde(default)]
    pub ingested_at: Option<DateTime<Utc>>,
    /// Who marked it (`Principal::audit_label`).
    #[serde(default)]
    pub ingested_by: Option<String>,
    /// The delivered path before the move; `None` when nothing was moved.
    #[serde(default)]
    pub ingest_from: Option<String>,
    /// «Ingest στο Dalet» (P27.1): `running`, `failed`, `done` or `undone`
    /// ([`crate::repository::ingest_copy`]); `None`: no copy was asked.
    #[serde(default)]
    pub ingest_copy_state: Option<String>,
    /// Why the copy failed, or why the move after a `done` copy did not happen.
    #[serde(default)]
    pub ingest_copy_code: Option<String>,
    /// When the copy landed, once it did; before that, the last change of `ingest_copy_state`.
    #[serde(default)]
    pub ingest_copy_at: Option<DateTime<Utc>>,
    /// The move under way (written right before the rename, cleared after it).
    #[serde(default)]
    pub ingest_to: Option<String>,
    /// The finished, verified video waits for an unreachable watchfolder
    /// (P11.2a): the next lease delivers `ready_path` and nothing else.
    #[serde(default)]
    pub delivery_wait: bool,
    /// The file that waits, its size and its SHA-256 (checked before it is delivered).
    #[serde(default)]
    pub ready_path: Option<String>,
    #[serde(default)]
    pub ready_bytes: Option<i64>,
    #[serde(default)]
    pub ready_sha256: Option<String>,
    /// When the video first parked (P11.2b): the limit on waiting for a file
    /// that cannot be read counts from it. `None` for a row recovered at
    /// start-up without a trusted file, or parked before the column existed.
    #[serde(default)]
    pub ready_at: Option<DateTime<Utc>>,
    /// When MCR last started the job afresh (P11.3a): the 2-hour limit on
    /// automatic retries counts from it, or from `created_at` when `None`.
    #[serde(default)]
    pub retry_from: Option<DateTime<Utc>>,
    /// A person acted on the job (P11.0): «Δοκιμή ξανά», a rename, an
    /// approval, a cancel… Set by the repository's operator methods only.
    #[serde(default)]
    pub human_touched: bool,
    /// The first thing a person did (`retry`, `override`, `rename`, …); `None` while untouched.
    #[serde(default)]
    pub touch_reason: Option<String>,
    /// The first `error_code` the job ever had; kept when a retry clears `error_code`.
    #[serde(default)]
    pub first_error_code: Option<String>,
    /// The same video queued earlier for another journalist (P18.18): the
    /// earliest such job inside the dedup window. Only a mark; this job runs
    /// and is delivered under its own name as any other.
    #[serde(default)]
    pub same_video_as: Option<i64>,
    /// The folder of the job's mail inside the journalist's day folder
    /// (P21.1): `NN_SUBJECT`, given at enqueue. `None`: no mail, or queued
    /// before P21.1. Used only with `watchfolder_per_journalist_day` on.
    #[serde(default)]
    pub mail_folder: Option<String>,
    /// The day folder's date for `mail_folder`: the mail's local received date.
    #[serde(default)]
    pub mail_day: Option<chrono::NaiveDate>,
    /// Where a mail job's keyword came from (P21.4b): a `KeywordSource` of the
    /// parser in snake_case, or `page_title` once the worker named it from its
    /// page. `None`: typed by a person, or queued before the column existed.
    #[serde(default)]
    pub keyword_source: Option<String>,
    /// A long video and the desk's choice (P23.3): `wait`, `cut` or `whole`
    /// ([`crate::clip`]). `None`: never asked about.
    #[serde(default)]
    pub clip_state: Option<String>,
    /// The chosen piece, with `clip_state` `cut`.
    #[serde(default)]
    pub clip_in_ms: Option<i64>,
    #[serde(default)]
    pub clip_out_ms: Option<i64>,
    /// The plain name of the source kept in `temp/clip/{id}`. Server only.
    #[serde(default)]
    pub clip_source: Option<String>,
    /// How long the video is that the desk was asked about.
    #[serde(default)]
    pub source_secs: Option<f64>,
    /// What the job's own link calls the video (P23.2): its title, tidied, at most
    /// 200 characters. For the desk to recognise it; never a name, never logged.
    #[serde(default)]
    pub source_title: Option<String>,

    /// Stored timestamp, `None` when the row predates real timestamps or the
    /// value is unreadable. Never substituted with "now" (defect D-11): the MCR
    /// archive exists to answer *when* something went to Dalet, and a fabricated
    /// value is worse than an honest blank.
    pub created_at: Option<DateTime<Utc>>,
    pub updated_at: Option<DateTime<Utc>>,
}

/// Priority added to jobs from a mail whose subject is urgent (plan P4.5).
/// `omni_email::watcher` re-exports it.
pub const URGENT_PRIORITY_BOOST: i32 = 10;

/// After how many minutes a job not yet delivered counts as late on the MCR
/// desk (P11.3b): one limit for a normal job, a shorter one for an urgent one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LateAfter {
    normal_mins: i64,
    urgent_mins: i64,
}

impl LateAfter {
    /// Both limits are read as 1..=120 minutes, so a config typo cannot make every job late or none.
    pub fn new(normal_mins: i64, urgent_mins: i64) -> Self {
        Self { normal_mins: normal_mins.clamp(1, 120), urgent_mins: urgent_mins.clamp(1, 120) }
    }

    /// The limit for a job of this priority.
    pub fn mins_for(&self, priority: i32) -> i64 {
        if priority >= URGENT_PRIORITY_BOOST {
            self.urgent_mins
        } else {
            self.normal_mins
        }
    }
}

impl Default for LateAfter {
    fn default() -> Self {
        Self::new(10, 5)
    }
}

/// `omni_broadcast::errors::ErrorCode::LiveStream`'s code (P11.7), which the
/// late rule names: omni-core cannot depend on omni-broadcast, and a test
/// there keeps the two equal.
pub const LIVE_STREAM_CODE: &str = "LIVE_STREAM";

/// The `keyword_source` values the worker may still replace with the page's title
/// (P21.4b): the link's own slug, or nothing (`ASSET`).
pub const KEYWORD_SOURCES_FROM_LINK: &[&str] = &["url", "fallback"];

/// `keyword_source` once the worker has named the job from its page's title (P21.4b).
pub const KEYWORD_SOURCE_PAGE_TITLE: &str = "page_title";

/// `keyword_source` once the worker has asked and found no new name (P21.4b):
/// tried once, the link's name stays and is never asked about again.
pub const KEYWORD_SOURCE_PAGE_TITLE_NONE: &str = "page_title_none";

impl Job {
    /// Nobody has anything left to do with this job (P25.10): removed, delivered,
    /// done by hand, cancelled, or failed and cleared from the list. A job in
    /// review, held or in manual download waits for a person, cleared or not.
    /// The same rule as the `open` SQL of `Repository::finished_mail_in`.
    pub fn is_finished(&self) -> bool {
        self.removed_at.is_some()
            || match self.status {
                JobStatus::Completed | JobStatus::CompletedManual | JobStatus::Cancelled => true,
                JobStatus::Failed => self.cleared_at.is_some(),
                JobStatus::Pending
                | JobStatus::Running
                | JobStatus::RequiresReview
                | JobStatus::ManualDownload
                | JobStatus::AwaitingApproval => false,
            }
    }

    /// How long the video behind the link is: the delivered file's length, or
    /// the source's when only a piece of it was made (P23.3).
    pub fn video_secs(&self) -> f64 {
        match self.clip_state.as_deref() {
            Some(crate::clip::CUT) => self.source_secs.unwrap_or(self.duration_secs),
            _ => self.duration_secs,
        }
    }

    /// Whether only the link (or nothing) named this mail job (P21.4b).
    pub fn named_by_link_only(&self) -> bool {
        self.keyword_source.as_deref().is_some_and(|s| KEYWORD_SOURCES_FROM_LINK.contains(&s))
    }

    /// The one rule for "late" (P11.3b): waiting or running, and at least the
    /// limit old, counted from MCR's last restart (`retry_from`) or else from
    /// `created_at`. A job with neither timestamp is never late: no "now" is
    /// invented for it. A stream that was still live and waits for its next
    /// check (P11.7: PENDING, [`LIVE_STREAM_CODE`], `not_before` ahead) is late
    /// whatever its age. `Repository::late_clause` is the same rule in SQL.
    pub fn is_late(&self, now: DateTime<Utc>, after: LateAfter) -> bool {
        if self.waits_for_live_check(now) {
            return true;
        }
        if !matches!(self.status, JobStatus::Pending | JobStatus::Running) {
            return false;
        }
        match self.retry_from.or(self.created_at) {
            Some(since) => now - since >= chrono::Duration::minutes(after.mins_for(self.priority)),
            None => false,
        }
    }

    /// A stream that was still live (or a premiere not yet started) waits for
    /// its next check (P11.7): PENDING, [`LIVE_STREAM_CODE`], and a
    /// `not_before` after `now`.
    pub fn waits_for_live_check(&self, now: DateTime<Utc>) -> bool {
        self.status == JobStatus::Pending
            && self.error_code.as_deref() == Some(LIVE_STREAM_CODE)
            && self.not_before.is_some_and(|t| t > now)
    }
}

/// How the jobs that ended in a period ended (P11.0), from their outcome rows.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct OutcomeTotals {
    /// Every ending in the period.
    pub ended: i64,
    /// Reached the watchfolder (COMPLETED)...
    pub delivered: i64,
    /// ...of which with nobody acting on the job.
    pub delivered_untouched: i64,
    /// MCR put it into Dalet by hand («Το έβαλα στο Dalet»).
    pub delivered_manual: i64,
    pub cancelled: i64,
    pub discarded: i64,
}

impl OutcomeTotals {
    pub(crate) fn add(&mut self, outcome: &str, touched: bool) {
        self.ended += 1;
        match outcome {
            "delivered" => {
                self.delivered += 1;
                if !touched {
                    self.delivered_untouched += 1;
                }
            }
            "delivered_manual" => self.delivered_manual += 1,
            "cancelled" => self.cancelled += 1,
            "discarded" => self.discarded += 1,
            _ => {}
        }
    }

    /// Delivered untouched out of every video that reached air (delivered
    /// and delivered by hand): the soak test's gate figure. `None` when no
    /// video reached air, never a made-up 0 %.
    pub fn untouched_rate(&self) -> Option<f64> {
        let aired = self.delivered + self.delivered_manual;
        (aired > 0).then(|| self.delivered_untouched as f64 / aired as f64)
    }

    /// Delivered untouched out of every ending (cancelled and discarded too).
    pub fn strict_rate(&self) -> Option<f64> {
        (self.ended > 0).then(|| self.delivered_untouched as f64 / self.ended as f64)
    }
}

/// One `key → count` line of the autonomy report.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct AutonomyCount {
    pub key: String,
    pub count: i64,
}

/// One site of the autonomy report: its registrable domain only.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct AutonomySite {
    pub site: String,
    /// Endings that needed a person (touched, or not delivered).
    pub needed_person: i64,
    pub delivered_untouched: i64,
    pub total: i64,
}

/// The autonomy report (P11.0): how often a video reached air with nobody
/// touching it, and why somebody had to. Holds no address, slug, journalist
/// or file name: only outcome counts, error codes, actions and sites.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct AutonomyReport {
    pub totals: OutcomeTotals,
    /// The same counts for the jobs that came by mail, and for the rest.
    pub from_mail: OutcomeTotals,
    pub manual: OutcomeTotals,
    /// [`OutcomeTotals::untouched_rate`] of `totals`, 0.0..=1.0.
    pub untouched_rate: Option<f64>,
    /// [`OutcomeTotals::strict_rate`] of `totals`, 0.0..=1.0.
    pub strict_rate: Option<f64>,
    /// First error code of the endings that needed a person, most first;
    /// `(none)` when the job never had one.
    pub by_first_error: Vec<AutonomyCount>,
    /// The first thing a person did, most first.
    pub by_touch_reason: Vec<AutonomyCount>,
    /// At most 15 sites, the most endings needing a person first.
    pub by_site: Vec<AutonomySite>,
    /// Jobs waiting for a person right now (review, manual download, approval).
    pub waiting_now: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum UserRole {
    Admin,
    #[serde(rename = "open_mcr")]
    OpenMcr,
    User,
}

impl UserRole {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Admin => "admin",
            Self::OpenMcr => "open_mcr",
            Self::User => "user",
        }
    }

    pub fn from_str_lossy(s: &str) -> Self {
        match s.trim().to_lowercase().as_str() {
            "admin" => Self::Admin,
            "open_mcr" | "mcr" => Self::OpenMcr,
            _ => Self::User,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct User {
    pub id: i64,
    pub email: String,
    #[serde(skip_serializing)]
    pub password_hash: String,
    pub role: UserRole,
    pub full_name: String,
    pub journalist_surname: Option<String>,
    pub is_active: bool,
    pub created_at: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Journalist {
    pub id: i64,
    pub surname: String,
    pub full_name: String,
    pub emails: Vec<String>,
    pub default_priority: i32,
    /// Other spellings the email parser accepts for this journalist (plan
    /// P4.3): Greek surname, genitive, first name — `["ΠΑΠΑΔΑΚΗ", "ΑΝΝΑΣ"]`.
    /// Compared accent- and case-insensitively, in ELOT 743 Latin.
    #[serde(default)]
    pub aliases: Vec<String>,
    /// Group codes this person belongs to (plan P4.17); the first is their
    /// default group.
    #[serde(default)]
    pub groups: Vec<String>,
    pub created_at: Option<DateTime<Utc>>,
}

/// Which list of the MCR desk (plan P7.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum JobsView {
    /// Waiting and working, then delivered ones nobody has cleared yet.
    Live,
    /// Needs a person: review, file-locker downloads, failures.
    Review,
    /// Videos held for MCR approval, oldest first (P10.7).
    Approval,
    /// Every delivered job, cleared or not, newest first.
    Completed,
    /// Waiting or working for longer than the late limit, oldest first (P11.3b).
    Late,
}

/// Filters for a page of jobs; empty strings mean "any".
#[derive(Debug, Clone, Default)]
pub struct JobsFilter {
    /// Matched against slug, link, keyword and journalist.
    pub search: String,
    pub journalist: String,
    /// A group code, or "-" for jobs without a group.
    pub group: String,
    /// Review view only: also list the jobs the desk tidied away (P7.21).
    pub include_hidden: bool,
    /// Late view only: the limits (default: 10 and 5 minutes).
    pub late_after: LateAfter,
}

/// One page of a job list.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JobPage {
    pub jobs: Vec<Job>,
    pub total: i64,
    pub page: i64,
    pub per_page: i64,
}

/// How many jobs each MCR tab holds, for the tab badges.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct JobCounts {
    /// Waiting or being worked on.
    pub active: i64,
    /// Delivered and still shown on the live queue.
    pub finished: i64,
    /// Waiting for a person and not tidied away.
    pub review: i64,
    /// Every delivery ever.
    pub completed: i64,
    /// Review-status jobs the desk hid (P7.21); not in `review`.
    pub review_hidden: i64,
    /// Delivered since local midnight on the server (P7.21).
    pub completed_today: i64,
    /// Videos waiting for MCR approval (P10.7).
    pub approval: i64,
    /// Waiting or working for longer than the late limit right now (P11.3b).
    #[serde(default)]
    pub late: i64,
    /// `review` + `approval` made or retried by MCR since the desk's today began (P19.7a); hidden and removed jobs never.
    #[serde(default)]
    pub review_today: i64,
    /// The same jobs from before the desk's today began (P19.7a).
    #[serde(default)]
    pub review_older: i64,
}

/// What the `queue` health check looks at (plan P7.19).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct QueueWatch {
    /// PENDING jobs `lease_job` could take now (not in back-off).
    pub waiting: i64,
    pub running: i64,
    /// How long the oldest ready PENDING job has waited.
    pub oldest_ready_wait_secs: Option<i64>,
    /// The RUNNING job with the oldest `stage_started_at`: (job id, stage, secs).
    pub longest_step: Option<(i64, String, i64)>,
}

/// Queue depth, for the status panel (plan P6.2).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct QueueSummary {
    pub pending: i64,
    /// Jobs a worker holds, whatever stage they are in.
    pub running: i64,
    /// Cancelled by MCR; neither waiting nor working.
    pub cancelled: i64,
    pub review: i64,
    pub manual: i64,
    /// Made and checked, held for MCR's approval (P10.5).
    pub approval: i64,
    pub completed: i64,
    pub failed: i64,
    pub total: i64,
    /// How long the oldest waiting job has been waiting. `None` when nothing is
    /// pending. This, not the pending count, is what says "the pipeline has
    /// stalled": twenty pending jobs are normal right after a rundown arrives
    /// and alarming an hour later.
    pub oldest_pending_age_secs: Option<i64>,
    /// Waiting or working for longer than the late limit (P11.3b); the desk chimes when it rises.
    #[serde(default)]
    pub late: i64,
    /// Review, manual and failed jobs, not hidden or removed, made or retried
    /// by MCR since `today_since` (P19.7a): what the desk's sound counts.
    #[serde(default)]
    pub waiting_today: i64,
    /// The same jobs from before `today_since` (P19.7a); silent.
    #[serde(default)]
    pub waiting_older: i64,
    /// The earliest `updated_at` among `waiting_today`; `None` when nothing waits today.
    #[serde(default)]
    pub oldest_today_at: Option<DateTime<Utc>>,
    /// The start of the desk's today these counts used; always set by `queue_summary`.
    #[serde(default)]
    pub today_since: Option<DateTime<Utc>>,
}

/// One row of `login_attempts` (plan P2.2).
///
/// Records the *attempt*, never the credential: the password is not a field
/// here and must never become one.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LoginAttempt {
    pub id: i64,
    pub at: Option<DateTime<Utc>>,
    pub email: Option<String>,
    pub ip: Option<String>,
    pub successful: bool,
    pub reason: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AuditLog {
    pub id: i64,
    pub level: String,
    pub category: String,
    pub message: String,
    pub timestamp: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MezzanineSpecs {
    pub video_codec: String,
    pub container: String,
    pub resolution: String,
    pub frame_rate: String,
    pub scan_type: String,
    pub video_bitrate: String,
    pub chroma_subsampling: String,
    pub gop_structure: String,
    pub audio_codec: String,
    pub audio_channels: String,
    pub audio_sample_rate: String,
    pub audio_bit_depth: String,
    pub audio_matrix: String,
}

impl Default for MezzanineSpecs {
    fn default() -> Self {
        Self {
            video_codec: "MPEG-2 (Sony XDCAM HD422)".into(),
            container: "SMPTE RDD9 OP1a MXF".into(),
            resolution: "1920x1080".into(),
            frame_rate: "25 fps (PAL)".into(),
            scan_type: "Interlaced (Top Field First)".into(),
            video_bitrate: "50 Mbps (CBR)".into(),
            chroma_subsampling: "4:2:2 (8-bit)".into(),
            gop_structure: "M=3, N=12 (Long GOP)".into(),
            audio_codec: "Uncompressed PCM (pcm_s24le)".into(),
            audio_channels: "8 Discrete Mono Channels (EBU R48)".into(),
            audio_sample_rate: "48,000 Hz".into(),
            audio_bit_depth: "24-bit".into(),
            audio_matrix: "Ch1: Left, Ch2: Right, Ch3-8: Silence".into(),
        }
    }
}

/// One line of a job's timeline (plan P1.1).
///
/// The MCR job drawer renders these so an operator can see what the pipeline
/// did and where it stopped, without reading the daemon log.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JobEvent {
    pub id: i64,
    pub job_id: i64,
    pub at: Option<DateTime<Utc>>,
    /// Pipeline stage this happened in, if it belonged to one.
    pub stage: Option<String>,
    /// INFO | WARN | ERROR.
    pub level: String,
    pub message: String,
}

/// Outcome of [`crate::repository::Repository::enqueue`] (plan P1.1).
///
/// Deduplication is a policy decision, not a database error. The old schema had
/// `UNIQUE(url)`, so re-queuing a link failed with a constraint violation that
/// the email watcher could only report as "something went wrong" (defect D-10).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum Enqueued {
    /// A new job was created.
    Created { id: i64 },
    /// The same normalized URL is already queued or running. Adding it again
    /// would put two identical files in the watchfolder.
    DuplicateActive { existing_id: i64 },
    /// The same normalized URL completed recently for the same journalist.
    /// Usually a re-sent email; the reply tells the journalist it is already
    /// delivered rather than silently doing nothing.
    DuplicateRecent { existing_id: i64 },
}

impl Enqueued {
    /// The job id involved, whether newly created or the existing duplicate.
    pub fn job_id(&self) -> i64 {
        match self {
            Self::Created { id } => *id,
            Self::DuplicateActive { existing_id } | Self::DuplicateRecent { existing_id } => {
                *existing_id
            }
        }
    }

    pub fn is_new(&self) -> bool {
        matches!(self, Self::Created { .. })
    }
}

/// A recent known-good article link of a news site, re-checked as a canary
/// (plan P10.4).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SiteCanary {
    pub id: i64,
    pub domain: String,
    pub url: String,
    pub job_id: Option<i64>,
    /// When the job that proved the link finished.
    pub added_at: Option<DateTime<Utc>>,
    pub last_checked_at: Option<DateTime<Utc>>,
    /// `None` until first checked.
    pub last_ok: Option<bool>,
    pub last_detail: Option<String>,
    pub fail_count: i64,
}

impl SiteCanary {
    /// The page answered 404/410: kept as a marker so the link is not added
    /// again, never checked.
    pub fn is_gone(&self) -> bool {
        self.last_ok == Some(false) && self.last_detail.as_deref() == Some(CANARY_GONE)
    }
}

/// `last_detail` of a canary whose page is gone.
pub const CANARY_GONE: &str = "gone";

/// A completed job's page link: what the canary pool is drawn from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompletedPage {
    pub job_id: i64,
    pub url: String,
    pub finished_at: DateTime<Utc>,
}

/// A link the nightly self-check tries (plan P6.7).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SelfcheckLink {
    pub id: i64,
    /// What it stands for, for a person: "Instagram reel".
    pub label: String,
    pub url: String,
    pub last_checked_at: Option<DateTime<Utc>>,
    /// `None` until first checked.
    pub last_ok: Option<bool>,
    /// The video found, or why none was.
    pub last_detail: Option<String>,
    pub last_ok_at: Option<DateTime<Utc>>,
    /// Set when it started failing; cleared when it works again.
    pub failing_since: Option<DateTime<Utc>>,
}

/// One row of `processed_mail` (plan P4.2, defect E-07).
///
/// The fields after `jobs_json` are what the MCR mail view shows (plan
/// P7.6). They are empty for mail handled before that, and `body_text` is
/// cleared again after `mail_text_retention_days`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProcessedMail {
    /// RFC 5322 Message-ID, or `source:{provider id}` when a message has none.
    pub internet_message_id: String,
    /// Provider id at the time (Graph message id, IMAP UID).
    pub source_id: Option<String>,
    pub processed_at: Option<DateTime<Utc>>,
    /// Parser outcome (`JOBS`, `PHOTOS_ONLY`, `NO_LINKS`) or `FAILED`.
    pub outcome: String,
    pub from_address: Option<String>,
    pub subject: Option<String>,
    /// What the message produced, as the email crate records it.
    pub jobs_json: String,
    #[serde(default)]
    pub received_at: Option<DateTime<Utc>>,
    /// The sender's display name.
    #[serde(default)]
    pub from_name: Option<String>,
    #[serde(default)]
    pub to: Vec<String>,
    #[serde(default)]
    pub cc: Vec<String>,
    /// The readable text the parser read (the text part, or the HTML reduced
    /// to text), before any cleanup. Never the HTML itself.
    #[serde(default)]
    pub body_text: Option<String>,
    /// The attachments' metadata, as the email crate records it.
    #[serde(default)]
    pub attachments_json: Option<String>,
    /// What the parser decided (journalist, group, warnings, sections), as
    /// the email crate records it.
    #[serde(default)]
    pub parse_json: Option<String>,
    /// The mail ignore rule that matched it (P18.13; outcome `IGNORED`), and
    /// the rule's name then: the rule may be renamed or deleted later.
    #[serde(default)]
    pub ignored_rule_id: Option<i64>,
    #[serde(default)]
    pub ignored_rule_name: Option<String>,
}

impl Default for ProcessedMail {
    fn default() -> Self {
        Self {
            internet_message_id: String::new(),
            source_id: None,
            processed_at: None,
            outcome: String::new(),
            from_address: None,
            subject: None,
            jobs_json: "[]".into(),
            received_at: None,
            from_name: None,
            to: Vec::new(),
            cc: Vec::new(),
            body_text: None,
            attachments_json: None,
            parse_json: None,
            ignored_rule_id: None,
            ignored_rule_name: None,
        }
    }
}

/// A mail ignore rule (P18.13). A built-in rule has `builtin` (its code) and
/// no sender; a rule a person made has a sender (an address, or with
/// `sender_is_domain` a domain) and optional phrases. A rule never changes a
/// job that exists.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MailIgnoreRule {
    pub id: i64,
    pub builtin: Option<String>,
    pub name: String,
    pub sender: Option<String>,
    pub sender_is_domain: bool,
    pub subject_phrase: Option<String>,
    pub body_phrase: Option<String>,
    pub enabled: bool,
    pub created_at: Option<DateTime<Utc>>,
    pub created_by: String,
    pub updated_at: Option<DateTime<Utc>>,
    pub match_count: i64,
    pub last_matched_at: Option<DateTime<Utc>>,
}

/// A mail ignore rule a person makes or edits (P18.13), before
/// `ignore_rules::validate` normalises it.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct NewMailIgnoreRule {
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub sender: String,
    #[serde(default)]
    pub sender_is_domain: bool,
    #[serde(default)]
    pub subject_phrase: Option<String>,
    #[serde(default)]
    pub body_phrase: Option<String>,
}

/// A stored mail as the ignore-rule preview reads it (P18.13).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct RuleCandidate {
    pub key: String,
    pub from_address: Option<String>,
    pub subject: Option<String>,
    pub body_text: Option<String>,
    pub received_at: Option<DateTime<Utc>>,
    pub outcome: String,
    /// The mail's record lists at least one job.
    pub has_jobs: bool,
}

/// One handled mail as the MCR mail view's list needs it (plan P7.7).
#[derive(Debug, Clone, Default)]
pub struct InboxMailRow {
    pub internet_message_id: String,
    pub received_at: Option<DateTime<Utc>>,
    pub processed_at: Option<DateTime<Utc>>,
    pub outcome: String,
    pub from_address: Option<String>,
    pub from_name: Option<String>,
    pub subject: Option<String>,
    /// The start of the stored text, for the one-line preview.
    pub body_head: Option<String>,
    pub attachments_json: Option<String>,
    pub parse_json: Option<String>,
    pub jobs_json: String,
    /// The ignore rule that matched it (P18.13), and its name then.
    pub ignored_rule_id: Option<i64>,
    pub ignored_rule_name: Option<String>,
    /// MCR's «Απόρριψη» (P18.14): listed only under «Αρχειοθετημένα».
    pub archived_at: Option<DateTime<Utc>>,
}

/// How MCR dismissed a mail (P22.1): `mail_dismissals.how`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DismissHow {
    /// «Απόρριψη» by the operator's own judgement.
    Manual,
    /// The recommended button of the mail's row.
    Advised,
    /// All the recommended ones at once.
    AdvisedAll,
}

impl DismissHow {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Manual => "manual",
            Self::Advised => "advised",
            Self::AdvisedAll => "advised_all",
        }
    }
}

/// One dismissal of a mail that still stands (P22.1): `mail_dismissals`.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct MailDismissal {
    pub key: String,
    /// Lowercase; `None` when the mail named no sender.
    pub sender: Option<String>,
    pub subject: Option<String>,
    /// The subject phrase an ignore rule would use; `None` when it has none.
    pub phrase: Option<String>,
    /// [`DismissHow::as_str`].
    pub how: String,
    /// The desk's advice for the mail when it was dismissed.
    pub advice: Option<String>,
    pub actor: String,
    pub dismissed_at: Option<DateTime<Utc>>,
}

/// What is known of a sender MCR dismissed before (P22.1).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SenderHistory {
    /// Different mails of exactly this address MCR dismissed and did not restore.
    pub dismissed: usize,
    /// A stored mail of this address made a job at some time.
    pub made_jobs: bool,
}

/// A stored mail of a sender, as the rule suggestions read it (P22.1).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct SenderMail {
    pub key: String,
    /// Lowercase.
    pub sender: String,
    pub from_name: Option<String>,
    pub subject: Option<String>,
    pub at: Option<DateTime<Utc>>,
    pub has_jobs: bool,
}

/// A rule suggestion MCR said no to (P22.1); an empty `phrase` is the rule for the sender alone.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct SuggestionDecline {
    pub sender: String,
    pub phrase: String,
    pub declined_at: Option<DateTime<Utc>>,
}

/// A handled mail near another in time (P18.18): what the watcher needs to
/// tell whether a new mail is the same mail again.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct NearbyMail {
    pub internet_message_id: String,
    pub received_at: Option<DateTime<Utc>>,
    pub processed_at: Option<DateTime<Utc>>,
    pub from_address: Option<String>,
    pub from_name: Option<String>,
    pub parse_json: Option<String>,
    pub attachments_json: Option<String>,
}

/// One job as the MCR mail view's list needs it (plan P7.7).
#[derive(Debug, Clone, Default)]
pub struct InboxJobRow {
    pub id: i64,
    pub url: String,
    pub slug: String,
    pub journalist: String,
    pub index_str: String,
    pub status: String,
    pub stage: String,
    pub progress: f64,
    pub email_message_id: Option<String>,
    pub parent_job_id: Option<i64>,
    pub submitted_by_user_id: Option<i64>,
    pub group_code: Option<String>,
    pub created_at: Option<DateTime<Utc>>,
    /// Only the colour of a photo (CANCELLED with IS_PHOTO, P15.5) reads it.
    pub error_code: Option<String>,
    /// MCR removed it (P18.12): the Email tab leaves it out of the mail's entry.
    pub removed: bool,
    /// MCR's «Ολοκληρώθηκε» (P18.17).
    pub done_at: Option<DateTime<Utc>>,
    /// Hidden by «Αρχειοθέτηση» (P18.17); `removed` is true too.
    pub archived: bool,
    /// MCR's «Έγινε ingest» (P18.28).
    pub ingested_at: Option<DateTime<Utc>>,
    /// «Ingest στο Dalet» (P27.1): the state of the copy and its code.
    pub ingest_copy_state: Option<String>,
    pub ingest_copy_code: Option<String>,
    /// The job records a delivered file (`file_path` set and not empty).
    pub has_file: bool,
    /// When MCR last restarted it; with `created_at`, decides the desk's "today" (P19.7a).
    pub retry_from: Option<DateTime<Utc>>,
}

/// A job to be queued (plan P1.1).
#[derive(Debug, Clone)]
pub struct NewJob {
    pub url: String,
    pub slug: String,
    pub journalist: String,
    pub keyword: String,
    pub index_str: String,
    pub priority: i32,
    pub status: JobStatus,
    pub submitted_by_user_id: Option<i64>,
    pub notes: Option<String>,
    pub email_source: Option<String>,
    pub email_message_id: Option<String>,
    pub extraction_method: Option<String>,
    /// Group label (plan P4.18).
    pub group_code: Option<String>,
    /// The journalist asked for only the first N videos of the article
    /// (plan P4.33); `None` is all of them.
    pub max_videos: Option<i64>,
    /// The job whose article this video was found in (plan P7.6).
    pub parent_job_id: Option<i64>,
    /// MCR queued it by hand from an offered video or a skipped mail link
    /// (P11.0): the job starts touched, reason `queued`. Not for the desk's
    /// add form or the journalist panel, where a person submitting a link is
    /// the normal start of a job.
    pub queued_by_operator: bool,
    /// The mail's subject (P21.1), for the name of its folder; the repository
    /// numbers the folder. Only read for a job with `email_message_id`.
    pub mail_subject: Option<String>,
    /// The mail's local received date (P21.1): the day its folder belongs to.
    /// `None` with a mail key: the job takes the folder its mail already has, if any.
    pub mail_day: Option<chrono::NaiveDate>,
    /// Where the keyword came from (P21.4b): the parser's `KeywordSource` in
    /// snake_case for a mail job. `None` for every job a person made.
    pub keyword_source: Option<String>,
    /// What the link itself calls the video (P23.2), when it was looked up.
    pub source_title: Option<String>,
}

impl NewJob {
    /// A minimal job with newsroom defaults, for the web form and tests.
    pub fn new(url: impl Into<String>, slug: impl Into<String>, journalist: impl Into<String>) -> Self {
        Self {
            url: url.into(),
            slug: slug.into(),
            journalist: journalist.into(),
            keyword: "ASSET".into(),
            index_str: "1".into(),
            priority: 0,
            status: JobStatus::Pending,
            submitted_by_user_id: None,
            notes: None,
            email_source: None,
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
        }
    }
}

/// Why the model was (or would have been) asked about a mail (P18.30).
/// Stable codes: never renamed, only added.
pub const ASSIST_TRIGGERS: &[&str] = &[
    "routed_unresolved", // nobody resolved (or MCR) and the mail says GIA / STO ONOMA
    "open_for",          // a roster sender's «ΓΙΑ X» the rules could not match (P18.27)
    "group",             // groups exist and the rules chose none
    "keyword_missing",   // a section with no keyword (sections_needing_keyword)
    "keyword_uncertain", // a video whose keyword scores low (uncertain_videos)
    "keyword_polish",    // llm.keyword_polish asks about every section
    "desk",              // the row was made by an MCR rename; the model was not asked
    "named_phrase",      // a roster sender's (or forwarded) mail with a routing phrase the rules did not use (P21.3)
    "link_names",        // llm.names_from_links: a sure name whose link says what it shows (P23.2)
];
/// What the call did (P18.30).
pub const ASSIST_CALLS: &[&str] =
    // `capped` (P23.1): the day's calls were used up (`llm.max_calls_per_day`), nothing was asked.
    &["ok", "timeout", "unreachable", "http_error", "malformed", "paused", "disabled", "not_called", "capped"];
/// What became of the model's journalist answer, when the journalist was asked (P18.30).
pub const ASSIST_JOURNALIST_OUTCOMES: &[&str] =
    &["accepted", "not_on_roster", "not_a_candidate", "sender", "empty", "malformed", "named_unrostered"];

/// One mail in the assist journal (P18.30). Stable codes and roster surnames only:
/// never a prompt, an answer as written, a subject, a body or an address.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct AssistJournalEntry {
    /// [`ASSIST_TRIGGERS`] codes, sorted.
    pub triggers: Vec<String>,
    /// The parser's `Resolution` before the model (snake_case).
    pub rules_how: Option<String>,
    /// The roster surname the rules chose; `None` when unresolved.
    pub rules_journalist: Option<String>,
    /// [`ASSIST_CALLS`].
    pub call_outcome: String,
    /// [`ASSIST_JOURNALIST_OUTCOMES`]; `None` when the journalist was not asked.
    pub journalist_outcome: Option<String>,
    /// The roster surname adopted from the model's answer.
    pub llm_journalist: Option<String>,
    pub keywords_set: u32,
    pub rejected: u32,
    pub latency_ms: Option<u64>,
    /// The unmatched «ΓΙΑ X» word, through [`journal_word`].
    pub for_word: Option<String>,
    /// What the call used (P23.1); `None` when none was made. Not a column of
    /// the journal: the watcher adds it to the day's total.
    #[serde(skip)]
    pub usage: Option<AssistUsage>,
}

/// The mail assist's calls and tokens (P23.1): of one call, a day or several days.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub struct AssistUsage {
    /// Failed calls count too.
    pub calls: u64,
    /// Prompt tokens, without the two cache counts.
    pub tokens_in: u64,
    pub tokens_cached: u64,
    pub tokens_cache_write: u64,
    pub tokens_out: u64,
}

/// An assist journal row as read back (P18.30). Never the mail key.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct AssistJournalRow {
    pub id: i64,
    pub recorded_at: Option<DateTime<Utc>>,
    #[serde(flatten)]
    pub entry: AssistJournalEntry,
    pub mcr_renames: u32,
    pub mcr_keyword_from: Option<String>,
    pub mcr_keyword_to: Option<String>,
    pub mcr_at: Option<DateTime<Utc>>,
}

/// The one word of a mail the assist journal keeps (P18.30): upper case,
/// Greek accents removed, letters and digits only, at most 40 characters;
/// `None` with fewer than two letters.
pub fn journal_word(raw: &str) -> Option<String> {
    let word: String = raw
        .to_uppercase()
        .chars()
        .map(|c| match c {
            'Ά' => 'Α',
            'Έ' => 'Ε',
            'Ή' => 'Η',
            'Ί' | 'Ϊ' => 'Ι',
            'Ό' => 'Ο',
            'Ύ' | 'Ϋ' => 'Υ',
            'Ώ' => 'Ω',
            c => c,
        })
        .filter(|c| c.is_alphabetic() || c.is_ascii_digit())
        .take(40)
        .collect();
    (word.chars().filter(|c| c.is_alphabetic()).count() >= 2).then_some(word)
}
