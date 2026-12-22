//! `dev-seed-load` (P17.30, debug builds only): a throwaway database at
//! production volume, and the time of each query the desk polls.
//!
//! HANDOFF §7: "Debug-only seed commands (refuse the live config)": the
//! dispatch arm runs `dev_hold_guard` before it opens the database.
//! HANDOFF §4.1: "Jobs are created only via `Repository::enqueue`": every job
//! here comes from a mail fed through `EmailWatcher::ingest`;
//! `dev_settle_seeded` only ages and settles rows that exist.
//! CLAUDE.md: "The repo is public. Never commit a real journalist name, a
//! `@cretetv.gr` address or a real email body; invent names." Everything below
//! is invented (`seed.example`).
//! CLAUDE.md: "DB access only through `Repository` methods; SQL lives in
//! `repository.rs` … Use `params![]`": the two statements this file holds
//! are constants handed to `dev_explain` / `dev_time_ids`, never input.

use anyhow::{Context, Result};
use chrono::{DateTime, Duration, Utc};
use omni_broadcast::errors::ErrorCode;
use omni_core::config::{AppConfig, LlmMode};
use omni_core::models::{Enqueued, JobStage, JobStatus, JobsFilter, JobsView, LateAfter, UserRole};
use omni_core::repository::{Repository, SeedHeld, SeedRow};
use omni_core::timestamps;
use omni_email::mail::InboundMail;
use omni_email::watcher::{EmailWatcher, QueuedFromMail};
use std::path::Path;
use std::sync::Arc;

/// Mails a day at `--scale 1`: the 2026-11-24 replay's rate (about 43), rounded up.
pub const MAILS_PER_DAY: u32 = 45;
const JOURNALISTS: u8 = 20;
const ACCOUNTS: usize = 5;
const HELD_DECIDED: usize = 195;
const HELD_WAITING: usize = 5;
/// The nightly task's default `mail_text_retention_days`.
const MAIL_TEXT_DAYS: i64 = 30;
/// No daemon owns this lease, and it runs for 7 days: the reaper leaves it alone.
const SEED_LEASE_OWNER: &str = "seed:0:0";
const COMPLIANCE_BYTES: usize = 2500;

/// The P17.33 comparison: the Completed view's ids alone.
const COMPLETED_IDS_SQL: &str = "SELECT id FROM queue WHERE status IN ('COMPLETED','COMPLETED_MANUAL') \
     ORDER BY COALESCE(completed_at, updated_at) DESC, id DESC LIMIT 25";

/// What one seeding made.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Seeded {
    pub mails: usize,
    pub jobs: usize,
}

/// The command: seed (unless `report_only`), then print the report.
pub async fn run(config: AppConfig, repo: &Repository, db_path: &Path, per_day: u32, days: u32, report_only: bool) -> Result<()> {
    if !report_only {
        let started = std::time::Instant::now();
        let seeded = seed(config, repo, per_day, days).await?;
        println!(
            "Seeded {} mail(s) and {} job(s) over {days} day(s) in {:.0} s. Run this on a fresh database: a second run adds a second set.\n",
            seeded.mails,
            seeded.jobs,
            started.elapsed().as_secs_f64()
        );
    }
    report(repo, db_path)
}

/// The journalist `i` of the invented roster: (surname, address).
fn journalist(i: u8) -> (String, String) {
    let letter = (b'A' + i % JOURNALISTS) as char;
    (format!("SEED{letter}"), format!("seed-{}@seed.example", letter.to_ascii_lowercase()))
}

/// splitmix64's finaliser: a bijection, so distinct inputs give distinct links.
fn mix64(mut x: u64) -> u64 {
    x = (x ^ (x >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    x ^ (x >> 31)
}

/// 11 base-62 characters of `x` (62^11 > 2^64, so the encoding is unique).
fn base62_11(mut x: u64) -> String {
    const ALPHABET: &[u8] = b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz";
    let mut out = [b'0'; 11];
    for slot in out.iter_mut().rev() {
        *slot = ALPHABET[(x % 62) as usize];
        x /= 62;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Link `k` of this run: YouTube and Vimeo in turn, both queued for a roster
/// sender without the unknown-site rule (Tier 1 and Tier 2 in `parser.rs`).
fn link(nonce: u64, k: u64) -> String {
    if k.is_multiple_of(2) {
        format!("https://www.youtube.com/watch?v={}", base62_11(mix64(nonce ^ k.wrapping_mul(0x9e37_79b9_7f4a_7c15))))
    } else {
        format!("https://vimeo.com/{}{:08}", 100 + nonce % 900, k)
    }
}

const FILLER: [&str; 8] = [
    "Η συνεδρίαση του δημοτικού συμβουλίου ολοκληρώθηκε χωρίς απρόοπτα και με πλήρη απαρτία.",
    "Lorem ipsum dolor sit amet, consectetur adipiscing elit, sed do eiusmod tempor incididunt.",
    "Οι εργασίες στον παραλιακό δρόμο συνεχίζονται κανονικά σύμφωνα με το χρονοδιάγραμμα.",
    "Ut enim ad minim veniam, quis nostrud exercitation ullamco laboris nisi ut aliquip.",
    "Στην εκδήλωση παρευρέθηκαν εκπρόσωποι των τοπικών φορέων και πολλοί κάτοικοι της περιοχής.",
    "Duis aute irure dolor in reprehenderit in voluptate velit esse cillum dolore eu fugiat.",
    "Η ανακοίνωση αναφέρει ότι το πρόγραμμα θα επεκταθεί και στους γειτονικούς οικισμούς.",
    "Excepteur sint occaecat cupidatat non proident, sunt in culpa qui officia deserunt.",
];

/// A ~4 KB plain-text body with `links` on lines of their own, spread through it.
fn body(links: &[String], seed: usize) -> String {
    let mut text = String::new();
    let mut next_link = 0;
    let mut i = 0;
    while text.len() < 4096 {
        text.push_str(FILLER[(seed + i) % FILLER.len()]);
        text.push('\n');
        i += 1;
        if next_link < links.len() && text.len() >= (next_link + 1) * 900 {
            text.push_str(&links[next_link]);
            text.push_str("\n\n");
            next_link += 1;
        }
    }
    for l in &links[next_link..] {
        text.push_str(l);
        text.push('\n');
    }
    text
}

/// 100 statuses for rows older than a day: 70 % COMPLETED, 2 % COMPLETED_MANUAL,
/// 10 % REQUIRES_REVIEW, 5 % MANUAL_DOWNLOAD, 5 % FAILED, 8 % CANCELLED. One of
/// each comes first, so a small seed holds every status; the rest are spread
/// by smooth weighted round-robin.
fn status_mix() -> Vec<JobStatus> {
    use JobStatus::*;
    let weights = [(Completed, 70i64), (CompletedManual, 2), (RequiresReview, 10), (ManualDownload, 5), (Failed, 5), (Cancelled, 8)];
    let mut out: Vec<JobStatus> = weights.iter().map(|(s, _)| *s).collect();
    let left: Vec<i64> = weights.iter().map(|(_, w)| w - 1).collect();
    let total: i64 = left.iter().sum();
    let mut current = vec![0i64; left.len()];
    for _ in 0..total {
        for (c, w) in current.iter_mut().zip(&left) {
            *c += w;
        }
        let best = (0..left.len()).max_by_key(|&i| (current[i], -(i as i64))).unwrap_or(0);
        current[best] -= total;
        out.push(weights[best].0);
    }
    out
}

/// The failure codes a FAILED or REQUIRES_REVIEW row cycles through: every
/// code but the two that change how a row is shown (a live stream, a photo).
fn failure_codes() -> Vec<&'static str> {
    ErrorCode::ALL
        .iter()
        .filter(|c| !matches!(c, ErrorCode::LiveStream | ErrorCode::IsPhoto | ErrorCode::ManualDownload))
        .map(|c| c.as_str())
        .collect()
}

fn compliance_json() -> String {
    let head = r#"{"seed":true,"pad":""}"#;
    format!(r#"{{"seed":true,"pad":"{}"}}"#, "x".repeat(COMPLIANCE_BYTES - head.len()))
}

fn stage_timings_json(k: usize) -> String {
    let j = (k % 997) as i64;
    format!(
        r#"{{"EXTRACT":{},"DOWNLOAD":{},"PROBE":{},"TRANSCODE":{},"REWRAP":{},"VERIFY":{},"DELIVER":{},"ARCHIVE":{}}}"#,
        4210 + j,
        61234 + j * 7,
        812 + j,
        143221 + j * 11,
        9120 + j,
        3011 + j,
        1502 + j,
        402 + j
    )
}

/// Three offers, as `job_for_desk` reads them (`Vec<article::Offered>`).
fn candidates_json(id: i64) -> Result<String> {
    let offers: Vec<omni_broadcast::article::Offered> = ["B", "C", "D"]
        .iter()
        .map(|s| omni_broadcast::article::Offered {
            url: format!("https://news.seed.example/video/{id}-{}", s.to_lowercase()),
            index_str: format!("1{s}"),
            queued_job_id: None,
            confidence: None,
            why: None,
        })
        .collect();
    Ok(serde_json::to_string(&offers)?)
}

/// A job the seed's mail made.
struct Made {
    id: i64,
    slug: String,
    received: DateTime<Utc>,
    day: u32,
}

/// Fill `repo` with `days` days of `per_day` mails (4 links each), through
/// the real mail path, then age and settle the jobs. Opens no connection: the
/// model is off and the mail source holds nothing.
pub async fn seed(mut config: AppConfig, repo: &Repository, per_day: u32, days: u32) -> Result<Seeded> {
    let now = Utc::now();
    let nonce = now.timestamp_nanos_opt().unwrap_or_else(|| now.timestamp_millis()) as u64;

    // 1. Roster and accounts. A second run finds them listed.
    for i in 0..JOURNALISTS {
        let (surname, address) = journalist(i);
        repo.add_new_journalist(&surname, &format!("Seed {}", &surname[4..]), &[address])?;
    }
    let mut accounts = Vec::new();
    for i in 0..ACCOUNTS {
        let email = format!("seed-user-{}@seed.example", i + 1);
        let id = match repo.get_user_by_email(&email)? {
            Some(u) => u.id,
            // A random password nobody sees: the accounts only own jobs.
            None => repo.create_user(
                &email,
                &omni_core::auth::generate_session_token(),
                UserRole::User,
                &format!("Seed user {}", i + 1),
                Some(&journalist(i as u8).0),
            )?,
        };
        accounts.push(id);
    }

    // 2. Mail, through the watcher's own path (no model, no mailbox).
    config.llm.mode = LlmMode::Off;
    let source = Arc::new(omni_email::eml::EmlSource::from_files(&[])?);
    let watcher = EmailWatcher::with_source(config, repo.clone(), source);
    let spread = 86_000 / i64::from(per_day.max(1));
    let mut made: Vec<Made> = Vec::new();
    let mut mails = 0usize;
    let mut k: u64 = 0;
    for d in 0..days {
        for n in 0..per_day {
            let sender = journalist(((d * per_day + n) % u32::from(JOURNALISTS)) as u8);
            let links: Vec<String> = (0..4)
                .map(|_| {
                    k += 1;
                    link(nonce, k)
                })
                .collect();
            // Ten minutes back at least, so a finished row's times are all in the past.
            let received = now - Duration::days(i64::from(d)) - Duration::seconds(i64::from(n) * spread) - Duration::minutes(10);
            let mail = InboundMail {
                id: format!("seed-{nonce}-{d}-{n}"),
                internet_message_id: format!("<seed-{nonce}-{d}-{n}@seed.example>"),
                from_address: sender.1.clone(),
                from_name: format!("Seed {}", &sender.0[4..]),
                to: vec!["desk@seed.example".into()],
                cc: Vec::new(),
                subject: format!("ΣΥΝΕΔΡΙΑΣΗ ΣΥΜΒΟΥΛΙΟΥ {d}-{n}"),
                received_at: Some(received),
                body_text: body(&links, (d + n) as usize),
                body_html: None,
                attachments: Vec::new(),
                ..Default::default()
            };
            watcher.ingest(&mail).await.with_context(|| format!("seeding mail {d}-{n}"))?;
            mails += 1;
            let key = omni_email::watcher::mail_key(&mail);
            let queued: Vec<QueuedFromMail> = repo
                .get_processed_mail(&key)?
                .map(|r| serde_json::from_str(&r.jobs_json))
                .transpose()?
                .unwrap_or_default();
            for q in queued {
                if let Enqueued::Created { id } = q.result {
                    made.push(Made { id, slug: q.slug, received, day: d });
                }
            }
        }
        if d % 10 == 9 {
            println!("  {} day(s) of mail in…", d + 1);
        }
    }

    // 3. Age and settle.
    let rows = settle_rows(&made, &accounts, now)?;
    repo.dev_settle_seeded(&rows)?;

    // 4. Held videos: 195 decided, 5 waiting.
    repo.dev_seed_held(&held_rows(&rows, now))?;

    // 5. Mail text kept as long as the nightly task keeps it.
    repo.purge_mail_text(MAIL_TEXT_DAYS)?;

    Ok(Seeded { mails, jobs: made.len() })
}

/// How each made job is aged and settled; see the spec's mix (P17.30).
fn settle_rows(made: &[Made], accounts: &[i64], now: DateTime<Utc>) -> Result<Vec<SeedRow>> {
    let mix = status_mix();
    let codes = failure_codes();
    let compliance = compliance_json();
    let week = now + Duration::days(7);
    let (mut today, mut awaiting, mut mixed, mut finished, mut failed) = (0usize, 0usize, 0usize, 0usize, 0usize);
    let mut rows = Vec::with_capacity(made.len());
    for (j, m) in made.iter().enumerate() {
        let created = m.received + Duration::seconds(30);
        let ended = created + Duration::minutes(4);
        let status = if m.day == 0 && today < 12 {
            today += 1;
            if today <= 10 { JobStatus::Pending } else { JobStatus::Running }
        } else if m.day >= 1 && awaiting < HELD_WAITING {
            awaiting += 1;
            JobStatus::AwaitingApproval
        } else {
            mixed += 1;
            mix[(mixed - 1) % mix.len()]
        };
        let mut row = SeedRow {
            id: m.id,
            status,
            stage: JobStage::Queued,
            progress: 0.0,
            error_code: None,
            created_at: created,
            updated_at: ended,
            completed_at: None,
            cleared_at: None,
            file_path: None,
            stage_timings_json: None,
            compliance_json: None,
            candidates_json: (j % 10 == 5).then(|| candidates_json(m.id)).transpose()?,
            submitted_by_user_id: (m.day <= 1 && j % 10 == 0 && !accounts.is_empty()).then(|| accounts[(j / 10) % accounts.len()]),
            not_before: None,
            lease_owner: None,
            lease_expires_at: None,
        };
        match status {
            // No seeded row may run: a scratch daemon on this database must not
            // start downloading invented links while the desk is measured.
            JobStatus::Pending => {
                row.updated_at = created;
                row.not_before = Some(week);
            }
            JobStatus::Running => {
                row.updated_at = created;
                row.stage = JobStage::Download;
                row.progress = 42.0;
                row.lease_owner = Some(SEED_LEASE_OWNER.into());
                row.lease_expires_at = Some(week);
            }
            JobStatus::AwaitingApproval => {
                row.stage = JobStage::Verify;
                row.progress = 100.0;
            }
            JobStatus::Completed | JobStatus::CompletedManual => {
                finished += 1;
                row.stage = JobStage::Done;
                row.progress = 100.0;
                row.completed_at = Some(ended);
                // 90 % cleared from the live view.
                if finished % 10 != 0 {
                    row.cleared_at = Some((ended + Duration::minutes(1)).min(now));
                }
                if status == JobStatus::Completed {
                    row.file_path = Some(format!("\\\\seed\\watch\\{}.mxf", m.slug));
                    row.stage_timings_json = Some(stage_timings_json(j));
                    row.compliance_json = Some(compliance.clone());
                }
            }
            JobStatus::RequiresReview | JobStatus::ManualDownload | JobStatus::Failed => {
                failed += 1;
                if status != JobStatus::ManualDownload {
                    row.stage = if status == JobStatus::Failed { JobStage::Download } else { JobStage::Extract };
                    row.error_code = Some(codes[failed % codes.len()].to_string());
                }
                // Half of the ones older than three days tidied away.
                if m.day > 3 && failed % 2 == 0 {
                    row.cleared_at = Some(ended + Duration::hours(1));
                }
            }
            JobStatus::Cancelled => {}
        }
        rows.push(row);
    }
    Ok(rows)
}

/// 195 decided records on COMPLETED or REQUIRES_REVIEW jobs older than a day,
/// with the words the held code stores, and one waiting record per
/// AWAITING_APPROVAL job.
fn held_rows(rows: &[SeedRow], now: DateTime<Utc>) -> Vec<SeedHeld> {
    let held = |r: &SeedRow| SeedHeld {
        job_id: r.id,
        path: format!("seed/held/{}/seed.mxf", r.id),
        bytes: 300_000_000,
        sha256: format!("{:064x}", r.id),
        duration: Some(95.0),
        created_at: r.updated_at,
        expires_at: r.updated_at + Duration::hours(24),
        decision: None,
        decided_by: None,
        decided_at: None,
        reason: None,
        delivered_path: None,
    };
    let mut out: Vec<SeedHeld> = rows
        .iter()
        .filter(|r| r.status == JobStatus::AwaitingApproval)
        .map(|r| SeedHeld { created_at: now - Duration::hours(1), expires_at: now + Duration::days(7), ..held(r) })
        .collect();
    let yesterday = now - Duration::days(1);
    let decided = rows
        .iter()
        .filter(|r| r.created_at < yesterday && matches!(r.status, JobStatus::Completed | JobStatus::RequiresReview))
        .take(HELD_DECIDED)
        .enumerate()
        .map(|(i, r)| {
            let at = Some(r.updated_at);
            match (r.status, i % 2) {
                (JobStatus::Completed, _) => SeedHeld {
                    decision: Some("delivered".into()),
                    decided_by: Some("seed-mcr".into()),
                    decided_at: at,
                    delivered_path: r.file_path.clone(),
                    ..held(r)
                },
                (_, 0) => SeedHeld {
                    decision: Some("rejected".into()),
                    decided_by: Some("seed-mcr".into()),
                    decided_at: at,
                    reason: Some("wrong_video".into()),
                    ..held(r)
                },
                _ => SeedHeld { decision: Some("expired".into()), decided_at: at, ..held(r) },
            }
        });
    out.extend(decided);
    out
}

/// min / median / max in ms of 10 runs of `f`.
fn time10<T>(mut f: impl FnMut() -> Result<T>) -> Result<[f64; 3]> {
    let mut ms = Vec::with_capacity(10);
    for _ in 0..10 {
        let t = std::time::Instant::now();
        f()?;
        ms.push(t.elapsed().as_secs_f64() * 1000.0);
    }
    ms.sort_by(|a, b| a.total_cmp(b));
    Ok([ms[0], (ms[4] + ms[5]) / 2.0, ms[9]])
}

fn line(name: &str, t: [f64; 3]) {
    println!("  {name:<44} {:>9.2} {:>9.2} {:>9.2}", t[0], t[1], t[2]);
}

/// The counts, the reader timings and the query plans (also `--report-only`).
pub fn report(repo: &Repository, db_path: &Path) -> Result<()> {
    let epoch = DateTime::<Utc>::from_timestamp(0, 0).unwrap_or_else(Utc::now);
    println!("Jobs per status:");
    for (status, n) in repo.job_counts_by_status()? {
        println!("  {:<20} {n:>8}", status.as_str());
    }
    let all_mail = repo.inbox_mail_rows(epoch)?;
    let with_text = all_mail.iter().filter(|m| m.body_head.is_some()).count();
    println!("Mail rows: {} with text, {} without", with_text, all_mail.len() - with_text);
    let mut largest: Option<(i64, usize)> = None;
    for u in repo.list_users()?.into_iter().filter(|u| u.email.starts_with("seed-user-")) {
        let n = repo.get_user_jobs(u.id)?.len();
        if largest.is_none_or(|(_, m)| n > m) {
            largest = Some((u.id, n));
        }
    }
    match largest {
        Some((id, n)) => println!("Largest seed account: user #{id}, {n} job(s)"),
        None => println!("Largest seed account: none"),
    }
    let size = |p: &Path| std::fs::metadata(p).map(|m| m.len()).unwrap_or(0);
    let mut wal = db_path.as_os_str().to_owned();
    wal.push("-wal");
    println!(
        "Database file: {:.1} MB (+ {:.1} MB WAL)\n",
        size(db_path) as f64 / 1e6,
        size(Path::new(&wal)) as f64 / 1e6
    );

    println!("  {:<44} {:>9} {:>9} {:>9}", "reader (10 runs, ms)", "min", "median", "max");
    let late = LateAfter::default();
    line("job_counts", time10(|| repo.job_counts(late))?);
    line("queue_summary", time10(|| repo.queue_summary(late))?);
    let filter = JobsFilter::default();
    let completed_page1 = time10(|| repo.list_jobs_page(JobsView::Completed, &filter, 1, 25))?;
    for (name, view, page, per_page) in [
        ("list_jobs_page live p1 (15)", JobsView::Live, 1, 15),
        ("list_jobs_page review (100)", JobsView::Review, 1, 100),
        ("list_jobs_page approval (100)", JobsView::Approval, 1, 100),
        ("list_jobs_page completed p40 (25)", JobsView::Completed, 40, 25),
        ("list_jobs_page late (50)", JobsView::Late, 1, 50),
    ] {
        line(name, time10(|| repo.list_jobs_page(view, &filter, page, per_page))?);
    }
    line("list_jobs_page completed p1 (25)", completed_page1);
    let mail_since = Utc::now() - Duration::days(30);
    line("inbox_mail_rows (30 d)", time10(|| repo.inbox_mail_rows(mail_since))?);
    let mails = repo.inbox_mail_rows(mail_since)?;
    let extra = omni_email::inbox::referenced_job_ids(&mails);
    let job_since = mail_since - Duration::days(1);
    line("inbox_job_rows (31 d + referenced)", time10(|| repo.inbox_job_rows(job_since, &extra))?);
    if let Some((id, _)) = largest {
        line("get_user_jobs (largest account)", time10(|| repo.get_user_jobs(id))?);
    }

    // P17.33: the Completed view's ids alone against the whole page.
    let ids = time10(|| repo.dev_time_ids(COMPLETED_IDS_SQL))?;
    line("completed ids only (P17.33)", ids);
    println!(
        "  ids-only median is {:.0} % of list_jobs_page completed p1\n",
        if completed_page1[1] > 0.0 { ids[1] / completed_page1[1] * 100.0 } else { 0.0 }
    );

    let user = largest.map(|(id, _)| id).unwrap_or(0).to_string();
    let ids_json = serde_json::to_string(&extra)?;
    for (name, sql, params) in [
        ("USER_JOBS_SQL", omni_core::repository::USER_JOBS_SQL, vec![user]),
        ("INBOX_MAIL_SQL", omni_core::repository::INBOX_MAIL_SQL, vec![timestamps::format(mail_since)]),
        ("INBOX_JOB_SQL", omni_core::repository::INBOX_JOB_SQL, vec![timestamps::format(job_since), ids_json]),
    ] {
        println!("EXPLAIN QUERY PLAN {name}:");
        for step in repo.dev_explain(sql, &params)? {
            println!("  {step}");
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch() -> (tempfile::TempDir, Repository) {
        let dir = tempfile::tempdir().unwrap();
        let repo = Repository::new(dir.path().join("seed.db")).unwrap();
        (dir, repo)
    }

    /// P17.30: a small seed has every status and nothing a worker could take.
    #[tokio::test]
    async fn a_small_seed_has_the_mix_and_nothing_can_run() {
        let (_dir, repo) = scratch();
        let seeded = seed(AppConfig::default(), &repo, 4, 3).await.unwrap();
        assert_eq!(seeded, Seeded { mails: 12, jobs: 48 });

        let mails = repo.inbox_mail_rows(DateTime::<Utc>::from_timestamp(0, 0).unwrap()).unwrap();
        assert_eq!(mails.len(), 12);
        assert!(mails.iter().all(|m| m.body_head.is_some()), "a mail lost its text");

        let counts = repo.job_counts_by_status().unwrap();
        assert_eq!(counts.iter().map(|(_, n)| n).sum::<i64>(), 48);
        for (status, n) in &counts {
            assert!(*n > 0, "no {} row in the seed: {counts:?}", status.as_str());
        }
        let waiting = repo.list_jobs_page(JobsView::Approval, &JobsFilter::default(), 1, 100).unwrap();
        assert_eq!(waiting.total, 5);
        for j in &waiting.jobs {
            assert!(repo.waiting_held(j.id).unwrap().is_some(), "job #{} has no waiting held row", j.id);
        }

        assert!(repo.lease_job("test:1:1", 60).unwrap().is_none(), "a seeded row can be leased");
    }

    /// P17.30: only the last 30 days keep their text, as the nightly task leaves it.
    #[tokio::test]
    async fn the_seed_keeps_text_only_inside_the_window() {
        let (_dir, repo) = scratch();
        seed(AppConfig::default(), &repo, 1, 40).await.unwrap();
        let cutoff = Utc::now() - Duration::days(30);
        let mails = repo.inbox_mail_rows(DateTime::<Utc>::from_timestamp(0, 0).unwrap()).unwrap();
        assert_eq!(mails.len(), 40);
        let (old, new): (Vec<_>, Vec<_>) = mails.iter().partition(|m| m.received_at.expect("received") < cutoff);
        assert_eq!((old.len(), new.len()), (10, 30));
        assert!(old.iter().all(|m| m.body_head.is_none()), "a mail older than 30 days kept its text");
        assert!(new.iter().all(|m| m.body_head.is_some()), "a mail inside 30 days lost its text");
    }

    /// P17.30: the `DevSeedLoad` arm checks `dev_hold_guard` before it opens a database.
    #[test]
    fn the_seed_refuses_the_live_install() {
        let main: String = include_str!("main.rs").lines().filter(|l| !l.trim_start().starts_with("//")).collect::<Vec<_>>().join("\n");
        let start = main.find("Some(Commands::DevSeedLoad").expect("the DevSeedLoad arm");
        let rest = &main[start + 1..];
        let arm = &main[start..start + 1 + rest.find("Some(Commands::").unwrap_or(rest.len())];
        let guard = arm.find("dev_hold_guard(&paths, config_given, &db_path)?;").expect("the arm calls dev_hold_guard");
        let open = arm.find("Repository::new(").expect("the arm opens the database");
        assert!(guard < open, "the arm opens the database before dev_hold_guard refuses it");
        assert!(arm.contains("dev_seed_load::run("));
    }
}
