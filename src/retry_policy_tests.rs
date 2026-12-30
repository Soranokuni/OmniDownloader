//! The retry policy at the worker's decision sites (P11.3a), with a real
//! Repository. A failure is made, not waited for: an engine that is stopping
//! fails a delivery at once with DELIVERY_FAILED (the same four waits as
//! NETWORK), and a row that does not wait for the watchfolder sends that
//! failure to the policy instead of to the wait. The run_job site itself is
//! driven with a real attachment whose length no disk can hold (LOW_DISK);
//! that test needs ffmpeg and ffprobe in `bin/` and is skipped without them.

use super::*;
use std::path::{Path, PathBuf};

use omni_core::models::{Job, NewJob};

const OWNER: &str = "host:1:1";

fn tool(name: &str) -> Option<PathBuf> {
    let p = Path::new(env!("CARGO_MANIFEST_DIR")).join("bin").join(format!("{name}.exe"));
    p.exists().then_some(p)
}

struct Rig {
    _dir: tempfile::TempDir,
    root: PathBuf,
    repo: Repository,
    engine: Arc<BroadcastEngine>,
}

/// The source limit of these rigs' engines: above the three-year clip the
/// LOW_DISK tests build, so the 3-hour limit (P17.66, SOURCE_TOO_LONG) does
/// not stop it before the free space check those tests are about.
const LONG_SOURCE_LIMIT_SECS: f64 = 1e10;

/// A rig whose engine uses `ffmpeg`/`ffprobe` (made-up paths when `None`).
fn rig_with(tools: Option<(PathBuf, PathBuf)>, stopping: bool) -> Rig {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().to_path_buf();
    let repo = Repository::new(root.join("omni.db")).unwrap();
    let (ffmpeg, ffprobe) = tools.unwrap_or_else(|| (root.join("no-ffmpeg.exe"), root.join("no-ffprobe.exe")));
    let engine = BroadcastEngine::new(
        repo.clone(),
        root.join("no-yt-dlp.exe"),
        ffmpeg,
        ffprobe,
        root.join("no-bmx.exe"),
        root.join("temp"),
        root.join("watch"),
    )
    .with_max_source_secs(LONG_SOURCE_LIMIT_SECS);
    if stopping {
        engine.stop_new_deliveries();
    }
    Rig { _dir: dir, root, repo, engine: Arc::new(engine) }
}

/// A rig whose every delivery fails at once with DELIVERY_FAILED.
fn rig() -> Rig {
    rig_with(None, true)
}

impl Rig {
    fn queue(&self, n: u32) -> i64 {
        self.repo
            .enqueue(&NewJob::new(format!("https://news.example/story-{n}"), format!("{n}_ANNA_TEST"), "ANNA"), omni_core::repository::DEFAULT_DEDUP_WINDOW_HOURS)
            .unwrap()
            .job_id()
    }

    fn sql(&self, sql: &str, p: impl rusqlite::Params) {
        rusqlite::Connection::open(self.root.join("omni.db")).unwrap().execute(sql, p).unwrap();
    }

    /// Lease job `id` as the worker loop would, its back-off over.
    fn lease(&self, id: i64) -> Job {
        self.sql("UPDATE queue SET not_before = NULL WHERE id = ?1", rusqlite::params![id]);
        let job = self.repo.lease_job(OWNER, 600).unwrap().expect("a job to lease");
        assert_eq!(job.id, id);
        job
    }

    fn row(&self, id: i64) -> Job {
        self.repo.get_job(id).unwrap().unwrap()
    }

    /// Job `id` was queued `minutes` ago.
    fn queued_ago(&self, id: i64, minutes: i64) {
        let at = omni_core::timestamps::format(chrono::Utc::now() - chrono::Duration::minutes(minutes));
        self.sql("UPDATE queue SET created_at = ?1 WHERE id = ?2", rusqlite::params![at, id]);
    }

    fn ctx(&self) -> repair::RepairCtx {
        repair::RepairCtx {
            repo: self.repo.clone(),
            cfg: repair::RepairCfg {
                mode: RepairMode::Off,
                live: None,
                budget: Duration::from_secs(5),
                hold_hours: 24,
                held_max_bytes: 20 << 30,
                auto_deliver_after_approvals: 5,
                auto_approve: true,
                llm: repair::LlmCfg::default(),
                egress_allow: Default::default(),
            },
            env: Arc::new(repair::RealEnv::new(
                self.engine.clone(),
                self.root.join("no-ffprobe.exe"),
                self.root.join("no-yt-dlp.exe"),
                self.root.join("no-ffmpeg.exe"),
            )),
        }
    }

    /// `run_job` as the worker loop runs it, repair off.
    async fn run_job(&self, job: Job) {
        let health = HealthState::new();
        let canary = Arc::new(canary::CanaryEnv::new(self.repo.clone(), health.clone(), self.root.join("bin"), "stable".into()));
        run_job(&self.repo, &self.engine, OWNER, job, CancellationToken::new(), &self.root.join("evidence"), &self.ctx(), &health, &canary)
            .await
            .unwrap();
    }

    /// One failed delivery through `run_job` and its waiting-delivery site.
    async fn fail_waiting(&self, id: i64) {
        let job = self.lease(id);
        assert!(!job.delivery_wait, "the row must not wait, or the failure would park it");
        self.run_job(Job { delivery_wait: true, ..job }).await;
    }

    /// The policy's own call, for a code no stopping engine produces.
    fn decide(&self, id: i64, code: ErrorCode) -> bool {
        retry_by_policy(&self.repo, &self.engine, id, OWNER, code, "test failure").unwrap()
    }

    /// Job `id`, leased, fails with `e` the way `run_job`'s failure site
    /// handles it (P11.7): the DEBUG chain, the policy, and on review the
    /// hint and the end. `run_job` cannot reach a live stream without the
    /// network; `every_failure_site_uses_the_retry_policy` and
    /// `every_review_site_writes_the_review_hint` keep the sites on these calls.
    fn fail_like_run_job(&self, id: i64, e: &anyhow::Error) {
        let code = classify_pipeline_error(e);
        let message = readable_cause(e);
        self.repo.record_event(id, "DEBUG", None, &diagnostic_chain(e)).unwrap();
        if !retry_by_policy(&self.repo, &self.engine, id, OWNER, code, &message).unwrap() {
            let url = self.row(id).url;
            self.repo.record_event(id, "ERROR", None, &review_hint(&self.repo, id, code, &url)).unwrap();
            assert!(self.repo.finish(id, OWNER, JobStatus::RequiresReview, Some(code.as_str()), Some(&message), None).unwrap());
        }
    }

    /// The job's events at `level`.
    fn events(&self, id: i64, level: &str) -> Vec<String> {
        self.repo.get_job_events(id, 500).unwrap().into_iter().filter(|e| e.level == level).map(|e| e.message).collect()
    }
}

/// A yt-dlp failure as the pipeline returns it: the classified `DownloadError`
/// under the pipeline's code layer.
fn download_failure(stderr_line: &str) -> anyhow::Error {
    let code = omni_broadcast::errors::classify_download_error(stderr_line);
    anyhow::Error::from(omni_broadcast::downloader::DownloadError { code, message: stderr_line.to_string() }).context(code.as_str())
}

/// The waits of a live stream, in seconds: checks 10, 30, 60 and 120 minutes after the first run.
const LIVE_WAITS: [i64; 4] = [600, 1200, 1800, 3600];

/// P11.7: a stream still live on its first run goes back to the queue for
/// 10 minutes as LIVE_STREAM, not to review, untouched by anyone; it is late
/// at once. Still live at every check, it goes to review after the fourth
/// with the live text. The page's own line is INFO: a checked-again failure
/// writes no ERROR (its requeue writes one WARN), and the last one writes one
/// about the failure, the review hint (plus the repository's «Finished as»
/// status line every reviewed job gets).
#[test]
fn a_page_whose_videos_are_all_live_is_checked_four_times_then_reviewed() {
    let r = rig();
    let id = r.queue(1);
    for (n, secs) in LIVE_WAITS.into_iter().enumerate() {
        r.lease(id);
        r.queued_ago(id, [0, 10, 30, 60][n]);
        let e = every_video_is_live(&r.repo, id).unwrap();
        r.fail_like_run_job(id, &e);
        let job = r.row(id);
        assert_eq!(job.status, JobStatus::Pending, "failure {} went to review: {:?}", n + 1, job.error_message);
        assert_eq!((job.attempts, job.max_attempts), (n as i32 + 1, 5), "failure {}", n + 1);
        assert_eq!((job.error_code.as_deref(), job.first_error_code.as_deref()), (Some("LIVE_STREAM"), Some("LIVE_STREAM")));
        assert_eq!(job.error_message.as_deref(), Some("every video on the page is live"));
        assert!(!job.human_touched && job.touch_reason.is_none(), "failure {}: the requeue counts as a person", n + 1);
        let left = waits_secs(&job);
        assert!(left > secs - 10 && left <= secs, "failure {}: {left} s, expected {secs}", n + 1);
        assert!(job.is_late(chrono::Utc::now(), omni_core::models::LateAfter::default()), "failure {}: not late", n + 1);
        assert!(r.events(id, "ERROR").is_empty(), "failure {}: {:?}", n + 1, r.events(id, "ERROR"));
        assert_eq!(r.events(id, "WARN").len(), n + 1, "one requeue line per failure");
    }
    r.lease(id);
    r.queued_ago(id, 120);
    let e = every_video_is_live(&r.repo, id).unwrap();
    r.fail_like_run_job(id, &e);
    let job = r.row(id);
    assert_eq!((job.status, job.attempts, job.error_code.as_deref()), (JobStatus::RequiresReview, 5, Some("LIVE_STREAM")));
    assert!(!job.is_late(chrono::Utc::now(), omni_core::models::LateAfter::default()), "a reviewed job is late");
    assert_eq!(failure_errors(&r, id), vec![omni_broadcast::errors::LIVE_STREAM_EXHAUSTED_EL.to_string()]);
    assert_eq!(r.events(id, "ERROR").len(), 2, "the hint and the repository's «Finished as» line: {:?}", r.events(id, "ERROR"));
    assert_eq!(r.events(id, "INFO").iter().filter(|m| m.contains("live stream")).count(), 5, "the page's line, once per run");
    for ev in r.repo.get_job_events(id, 500).unwrap() {
        assert!(ev.message.matches("LIVE_STREAM").count() <= 1, "{}: {}", ev.level, ev.message);
    }
}

/// P11.7: the recording exists at the second check: the job completes, and
/// nobody touched it. A premiere ("will begin in 3 hours") takes the same way
/// as a stream still live, and so does yt-dlp's live filter.
#[test]
fn a_live_download_that_has_its_recording_at_the_second_check_completes_untouched() {
    for line in [
        "ERROR: [youtube] abcdefghijk: This live event will begin in 3 hours",
        "the video is live or not yet started; yt-dlp skipped it",
    ] {
        let r = rig();
        let id = r.queue(1);
        let e = if line.starts_with("ERROR:") {
            download_failure(line)
        } else {
            anyhow::Error::from(omni_broadcast::downloader::DownloadError { code: ErrorCode::LiveStream, message: line.into() })
                .context(ErrorCode::LiveStream.as_str())
        };
        assert_eq!(classify_pipeline_error(&e), ErrorCode::LiveStream, "{line}");
        for (n, secs) in LIVE_WAITS[..2].iter().enumerate() {
            r.lease(id);
            r.fail_like_run_job(id, &e);
            let job = r.row(id);
            assert_eq!((job.status, job.error_code.as_deref()), (JobStatus::Pending, Some("LIVE_STREAM")), "{line}: failure {}", n + 1);
            let left = waits_secs(&job);
            assert!(left > secs - 10 && left <= *secs, "{line}: failure {}: {left} s", n + 1);
            assert!(job.error_message.as_deref().is_some_and(|m| !m.contains("LIVE_STREAM")), "{:?}", job.error_message);
        }
        // The second check: the recording is there, and the lease holder completes the job.
        r.lease(id);
        assert!(r.repo.finish(id, OWNER, JobStatus::Completed, None, None, Some("watch/1_ANNA_TEST.mxf")).unwrap());
        let job = r.row(id);
        assert_eq!(job.status, JobStatus::Completed);
        assert!(!job.human_touched && job.touch_reason.is_none(), "{line}: counted as touched");
        assert_eq!(job.first_error_code.as_deref(), Some("LIVE_STREAM"));
        assert!(!job.is_late(chrono::Utc::now(), omni_core::models::LateAfter::default()));
    }
}

/// P11.7: a live stream queued more than two hours ago is not checked again:
/// its first failure goes to review with the plain text (it never waited).
#[test]
fn a_live_stream_past_the_age_limit_goes_to_review_at_once() {
    let r = rig();
    let id = r.queue(1);
    r.lease(id);
    r.queued_ago(id, 121);
    r.fail_like_run_job(id, &every_video_is_live(&r.repo, id).unwrap());
    let job = r.row(id);
    assert_eq!((job.status, job.error_code.as_deref()), (JobStatus::RequiresReview, Some("LIVE_STREAM")));
    // Never checked again as live: the exhausted text, never the «wait» hint (P11.7b2).
    assert_eq!(failure_errors(&r, id), vec![omni_broadcast::errors::exhausted_hint_el(1)]);
}

/// The job's ERROR lines about its failure: every one but the repository's
/// own status line («Finished as …»), which every job sent to review gets.
fn failure_errors(r: &Rig, id: i64) -> Vec<String> {
    r.events(id, "ERROR").into_iter().filter(|m| !m.starts_with("Finished as ")).collect()
}

/// P11.7: the page's live line is written once per failure, as INFO, by both
/// sites through one helper; neither writes it as ERROR or names the code in its text.
#[test]
fn both_live_page_sites_use_the_one_helper() {
    let src = include_str!("worker.rs");
    assert_eq!(src.matches("every_video_is_live(repo, job_id)?").count(), 2, "the two page sites");
    assert!(!src.contains("\"ERROR\", Some(JobStage::Extract), \"Every video found on the page is a live stream\""));
    assert!(!src.contains("\"{}: every video on the page is live\""), "the page's text names the code again");
}

/// How long job `id` waits now, in whole seconds (rounded up).
fn waits_secs(job: &Job) -> i64 {
    let left = job.not_before.expect("a back-off") - chrono::Utc::now();
    (left.num_milliseconds() + 999) / 1000
}

/// A NETWORK failure on a fresh job: back in the queue for 30 s, and the desk's
/// «έγιναν 1 από 5». The next three wait 2, 5 and 10 minutes; the fifth does
/// not retry.
#[test]
fn a_network_failure_on_a_fresh_job_waits_30_s_and_counts_five_attempts() {
    let r = rig();
    let id = r.queue(1);
    for (n, secs) in [30, 120, 300, 600].into_iter().enumerate() {
        r.lease(id);
        assert!(r.decide(id, ErrorCode::Network), "failure {} was not retried", n + 1);
        let job = r.row(id);
        assert_eq!((job.status, job.attempts, job.max_attempts), (JobStatus::Pending, n as i32 + 1, 5));
        assert_eq!(job.error_code.as_deref(), Some("NETWORK"));
        let left = waits_secs(&job);
        assert!(left > secs - 10 && left <= secs, "failure {}: {left} s, expected {secs}", n + 1);
    }
    r.lease(id);
    assert!(!r.decide(id, ErrorCode::Network), "a fifth try");
    assert_eq!(r.row(id).status, JobStatus::Running, "the policy alone never ends a job");
}

/// HTTP_403 keeps its old budget: two retries (30 s, 2 min) showing three
/// attempts, and the third failure is not retried, so the evidence and repair
/// route starts after about 2.5 minutes rather than 17.
#[test]
fn an_http_403_is_retried_twice_then_left_to_the_review_route() {
    let r = rig();
    let id = r.queue(1);
    for (n, secs) in [30, 120].into_iter().enumerate() {
        r.lease(id);
        assert!(r.decide(id, ErrorCode::Http403), "failure {} was not retried", n + 1);
        let job = r.row(id);
        assert_eq!((job.status, job.attempts, job.max_attempts), (JobStatus::Pending, n as i32 + 1, 3));
        assert_eq!(job.error_code.as_deref(), Some("HTTP_403"));
        let left = waits_secs(&job);
        assert!(left > secs - 10 && left <= secs, "failure {}: {left} s, expected {secs}", n + 1);
    }
    r.lease(id);
    assert!(!r.decide(id, ErrorCode::Http403), "a third try of a 403");
    let job = r.row(id);
    assert_eq!((job.status, job.attempts, job.max_attempts), (JobStatus::Running, 3, 3), "the policy alone never ends a job");
}

/// The fifth failure goes to review, through `run_job` and its delivery site:
/// four requeues of 30 s, 2, 5 and 10 min first, each showing 5 attempts.
#[tokio::test]
async fn the_fifth_failure_goes_to_review() {
    let r = rig();
    let id = r.queue(1);
    for (n, secs) in [30, 120, 300, 600].into_iter().enumerate() {
        r.fail_waiting(id).await;
        let job = r.row(id);
        assert_eq!(job.status, JobStatus::Pending, "failure {} went to review: {:?}", n + 1, job.error_message);
        assert_eq!((job.attempts, job.max_attempts, job.error_code.as_deref()), (n as i32 + 1, 5, Some("DELIVERY_FAILED")));
        let left = waits_secs(&job);
        assert!(left > secs - 10 && left <= secs, "failure {}: {left} s, expected {secs}", n + 1);
    }
    r.fail_waiting(id).await;
    let job = r.row(id);
    assert_eq!((job.status, job.attempts, job.error_code.as_deref()), (JobStatus::RequiresReview, 5, Some("DELIVERY_FAILED")));
    assert_eq!(job.lease_owner, None);
}

/// An approved held video whose delivery fails: the same rule at the approved
/// delivery's site (reached through `run_job`), the approval kept on every retry.
#[tokio::test]
async fn the_approved_delivery_site_applies_the_same_rule() {
    let r = rig();
    let id = r.queue(1);
    r.lease(id);
    let sha = "ab".repeat(32);
    assert!(r.repo.hold_output(id, OWNER, "temp/held/1/1_ANNA_TEST.mxf", 10, &sha, Some(9.0), chrono::Utc::now() + chrono::Duration::hours(24)).unwrap());
    assert!(finish_held(&r.repo, id, OWNER).unwrap());
    assert!(r.repo.approve_held(id, &sha, "desk").unwrap());
    for n in 1..=5 {
        let job = r.lease(id);
        assert!(r.repo.approved_held(id).unwrap().is_some(), "try {n}: the approval was lost");
        r.run_job(Job { delivery_wait: true, ..job }).await;
        let job = r.row(id);
        if n < 5 {
            assert_eq!((job.status, job.attempts, job.max_attempts), (JobStatus::Pending, n, 5), "try {n}");
        } else {
            assert_eq!((job.status, job.attempts, job.error_code.as_deref()), (JobStatus::RequiresReview, 5, Some("DELIVERY_FAILED")));
        }
    }
}

/// A job queued 121 minutes ago is not retried: its first failure goes to
/// review. MCR's «Δοκιμή ξανά» starts the two hours again, and the next
/// failure is retried. 119 minutes still retries.
#[tokio::test]
async fn an_old_job_goes_to_review_and_a_retry_gives_it_the_full_budget() {
    let r = rig();
    let old = r.queue(1);
    r.queued_ago(old, 121);
    r.lease(old);
    assert!(!r.decide(old, ErrorCode::Network), "a NETWORK failure of a 2-hour-old job was retried");
    assert!(r.repo.requeue_after(old, OWNER, chrono::Duration::zero(), "PIPELINE_FAILED", "x").unwrap());
    r.fail_waiting(old).await;
    let job = r.row(old);
    assert_eq!((job.status, job.error_code.as_deref()), (JobStatus::RequiresReview, Some("DELIVERY_FAILED")));

    assert!(r.repo.retry_job(old, None).unwrap());
    assert!(r.row(old).retry_from.is_some());
    r.lease(old);
    assert!(r.decide(old, ErrorCode::Network), "the retry did not give the job its budget back");
    let job = r.row(old);
    assert_eq!((job.status, job.attempts, job.max_attempts), (JobStatus::Pending, 1, 5));
    assert!(waits_secs(&job) <= 30);

    let young = r.queue(2);
    r.queued_ago(young, 119);
    r.fail_waiting(young).await;
    assert_eq!(r.row(young).status, JobStatus::Pending, "119 minutes is inside the limit");
}

/// LOW_DISK is an ordinary retried code (review round 1): three waits of
/// 10 minutes, each spending its attempt, `max_attempts` 4, and the fourth
/// failure is not retried. A LOW_DISK job past the age limit is not retried.
#[test]
fn a_full_disk_retries_three_times_then_stops() {
    let r = rig();
    let id = r.queue(1);
    for n in 1..=3 {
        r.lease(id);
        assert!(r.decide(id, ErrorCode::LowDisk), "failure {n} was not retried");
        let job = r.row(id);
        assert_eq!((job.status, job.attempts, job.max_attempts), (JobStatus::Pending, n, 4), "failure {n}");
        let left = waits_secs(&job);
        assert!(left > 590 && left <= 600, "{left} s");
    }
    r.lease(id);
    assert!(!r.decide(id, ErrorCode::LowDisk), "a fourth LOW_DISK try");
    assert_eq!(r.row(id).attempts, 4);

    let old = r.queue(2);
    r.queued_ago(old, 121);
    r.lease(old);
    assert!(!r.decide(old, ErrorCode::LowDisk), "a LOW_DISK job past the age limit was retried");
}

/// P17.15: a download that filled the disk is LOW_DISK through the worker's own
/// path, so it waits 10 minutes like any full disk instead of going to review.
#[test]
fn a_download_that_filled_the_disk_waits_like_any_full_disk() {
    let r = rig();
    let id = r.queue(1);
    r.lease(id);
    r.fail_like_run_job(id, &download_failure("ERROR: unable to write data: [Errno 28] No space left on device"));
    let job = r.row(id);
    assert_eq!(job.status, JobStatus::Pending, "{:?} {:?}", job.error_code, job.error_message);
    assert_eq!(job.error_code.as_deref(), Some("LOW_DISK"));
    assert_eq!((job.attempts, job.max_attempts), (1, 4));
    let left = waits_secs(&job);
    assert!((591..=600).contains(&left), "{left} s");
}

/// The run_job site itself: an emailed video whose length no disk can hold
/// fails with LOW_DISK before the encode on every run. It is retried three
/// times, `attempts` counting up, and the fourth failure sends it to review
/// as LOW_DISK: it no longer loops for ever.
#[tokio::test]
async fn low_disk_through_run_job_reaches_review_after_its_budget() {
    let (Some(ffmpeg), Some(ffprobe)) = (tool("ffmpeg"), tool("ffprobe")) else {
        eprintln!("WARNING: skipping the run_job LOW_DISK test -- ffmpeg/ffprobe not in bin/");
        return;
    };
    let r = rig_with(Some((ffmpeg.clone(), ffprobe)), false);
    // Two frames 100,000,000 s apart: the probe reads a clip of about three years.
    let source = r.root.join("attachments").join("1").join("source.mkv");
    std::fs::create_dir_all(source.parent().unwrap()).unwrap();
    let args: Vec<String> = [
        "-y", "-v", "error", "-f", "lavfi", "-i", "testsrc2=size=320x240:rate=25:duration=0.08", "-vf",
        "setpts=N*100000000/TB", "-fps_mode", "passthrough", "-c:v", "mjpeg",
    ]
    .iter()
    .map(|s| s.to_string())
    .chain([source.to_string_lossy().into_owned()])
    .collect();
    let made = omni_core::process::run(&ffmpeg, &args, omni_core::process::RunOpts::new(Duration::from_secs(60))).await.unwrap();
    assert!(made.success, "could not build the long attachment");
    let mut new = NewJob::new("attachment://m1@example.test/1", "1_ANNA_TEST", "ANNA");
    new.status = JobStatus::ManualDownload;
    new.extraction_method = Some("attachment".into());
    let id = r.repo.enqueue(&new, omni_core::repository::DEFAULT_DEDUP_WINDOW_HOURS).unwrap().job_id();
    assert!(r.repo.attach_source(id, &source.to_string_lossy()).unwrap());

    for n in 1..=3 {
        let job = r.lease(id);
        r.run_job(job).await;
        let job = r.row(id);
        assert_eq!(job.status, JobStatus::Pending, "failure {n}: {:?} {:?}", job.error_code, job.error_message);
        assert_eq!(job.error_code.as_deref(), Some("LOW_DISK"), "failure {n}: {:?}", job.error_message);
        assert_eq!((job.attempts, job.max_attempts), (n, 4), "failure {n}");
        let left = waits_secs(&job);
        assert!(left > 590 && left <= 600, "{left} s");
    }
    let job = r.lease(id);
    r.run_job(job).await;
    let job = r.row(id);
    assert_eq!((job.status, job.error_code.as_deref(), job.attempts), (JobStatus::RequiresReview, Some("LOW_DISK"), 4));
    assert_eq!(job.lease_owner, None);
}

/// `run_job`'s own site cannot be driven to every code without the network,
/// so the decision is `retry_by_policy`; this keeps all four sites on it.
#[test]
fn every_failure_site_uses_the_retry_policy() {
    let src = include_str!("worker.rs");
    let call = "retry_by_policy(repo, engine, job_id, owner, code, &message)?";
    assert_eq!(src.matches(call).count(), 4, "`{call}` must be the decision at the four failure sites");
    assert_eq!(src.matches("attempts < max_attempts").count(), 0, "an old attempts rule is back");
}

/// P11.4: a platform's rate limit or bot check goes back to the queue for 2,
/// 5, 10 and 15 minutes, showing five attempts; the fifth failure is not
/// retried, and neither is a job past the age limit.
#[test]
fn a_rate_limited_failure_waits_two_minutes_and_counts_five_attempts() {
    let r = rig();
    let id = r.queue(1);
    for (n, secs) in [120, 300, 600, 900].into_iter().enumerate() {
        r.lease(id);
        assert!(r.decide(id, ErrorCode::RateLimited), "failure {} was not retried", n + 1);
        let job = r.row(id);
        assert_eq!((job.status, job.attempts, job.max_attempts), (JobStatus::Pending, n as i32 + 1, 5));
        assert_eq!(job.error_code.as_deref(), Some("RATE_LIMITED"));
        let left = waits_secs(&job);
        assert!(left > secs - 10 && left <= secs, "failure {}: {left} s, expected {secs}", n + 1);
    }
    r.lease(id);
    assert!(!r.decide(id, ErrorCode::RateLimited), "a fifth try");

    let old = r.queue(2);
    r.queued_ago(old, 121);
    r.lease(old);
    assert!(!r.decide(old, ErrorCode::RateLimited), "a RATE_LIMITED job past the age limit was retried");
}

/// P11.4 follow-up: a job that stopped retrying a passing condition gets the
/// exhausted hint in its history, as on its card, never «Γίνεται αυτόματη
/// επανάληψη»; any other code keeps its own hint.
#[test]
fn the_review_hint_of_an_exhausted_retry_is_the_exhausted_text() {
    let r = rig();
    let id = r.queue(1);
    for _ in 0..4 {
        r.lease(id);
        assert!(r.decide(id, ErrorCode::Network));
    }
    r.lease(id);
    assert!(!r.decide(id, ErrorCode::Network));
    assert_eq!(r.row(id).attempts, 5);
    let url = "https://news.example/story-1";
    let hint = review_hint(&r.repo, id, ErrorCode::Network, url);
    assert_eq!(hint, omni_broadcast::errors::exhausted_hint_el(5));
    assert!(!hint.contains("Γίνεται αυτόματη επανάληψη"), "{hint}");
    assert_eq!(review_hint(&r.repo, id, ErrorCode::RateLimited, url), omni_broadcast::errors::exhausted_hint_el(5));
    // A rate limit that outlasted its retries on a platform: the site's cookie advice follows.
    assert_eq!(
        review_hint(&r.repo, id, ErrorCode::RateLimited, "https://x.com/a/status/1"),
        format!("{} {}", omni_broadcast::errors::exhausted_hint_el(5), omni_broadcast::errors::login_hint_el("x.com", false))
    );
    // Its own advice stays: the share, a 403, a full disk, a login wall.
    for code in [ErrorCode::DeliveryFailed, ErrorCode::Http403, ErrorCode::LowDisk, ErrorCode::PrivateOrRemoved] {
        assert_eq!(review_hint(&r.repo, id, code, url), code.hint_el(), "{code}");
    }
    assert_eq!(
        review_hint(&r.repo, id, ErrorCode::LoginRequired, "https://x.com/a/status/1"),
        omni_broadcast::errors::hint_for_job(ErrorCode::LoginRequired, "https://x.com/a/status/1", &r.repo)
    );
    // An old job that ran once: the age limit stopped it.
    let old = r.queue(2);
    r.queued_ago(old, 121);
    r.lease(old);
    assert!(!r.decide(old, ErrorCode::Network));
    assert_eq!(review_hint(&r.repo, old, ErrorCode::Network, url), omni_broadcast::errors::exhausted_hint_el(1));
}

/// The five sites that send a job to review write its hint through `review_hint`.
#[test]
fn every_review_site_writes_the_review_hint() {
    let src = include_str!("worker.rs");
    assert_eq!(src.matches("&review_hint(repo, job_id, code, ").count(), 5, "the five review sites");
    assert_eq!(src.matches("None, &omni_broadcast::errors::hint_for_job(").count(), 0, "a site writes the plain hint again");
}

/// P11.15a: a locker link a person must fetch (WeTransfer, a shared folder)
/// goes to the MCR desk before anything is requested, with the vendor named;
/// a share of one file fetched directly does not.
#[tokio::test]
async fn a_locker_a_person_must_fetch_goes_to_the_desk_and_a_direct_share_does_not() {
    use omni_core::locker::{classify, Locker};
    // A broken guard here would reach the egress lookup: refused, so nothing leaves the machine (P11.15a2).
    omni_core::net::refuse_lookups_for_tests();
    let r = rig();
    for (n, url, vendor) in [(1, "https://we.tl/t-abc123", "WeTransfer"), (2, "https://www.dropbox.com/sh/folder1/AAB?dl=0", "Dropbox")] {
        let id = r.repo.enqueue(&NewJob::new(url, format!("{n}_ANNA_TEST"), "ANNA"), omni_core::repository::DEFAULT_DEDUP_WINDOW_HOURS).unwrap().job_id();
        let job = r.lease(id);
        r.run_job(job).await;
        let row = r.row(id);
        assert_eq!((row.status, row.error_code.as_deref()), (JobStatus::ManualDownload, Some("MANUAL_DOWNLOAD")), "{url}");
        assert!(row.error_message.as_deref().unwrap_or("").contains(vendor), "{url}: {:?}", row.error_message);
    }
    assert!(locker_manual_message(&classify("https://www.dropbox.com/s/abc/clip.mp4"), &Default::default()).is_none(), "a direct share is not sent to the desk");
    assert!(matches!(classify("https://www.dropbox.com/s/abc/clip.mp4"), Locker::Direct { .. }));
    assert!(locker_manual_message(&classify("https://news.example/story"), &Default::default()).is_none());
}

/// P11.15a: run_job fetches a direct share from its direct address, judged by
/// the egress rule, before yt-dlp or the browser see the link.
#[test]
fn run_job_turns_a_direct_share_into_its_address_after_the_egress_check() {
    let src = include_str!("worker.rs");
    let run = &src[src.find("pub(crate) async fn run_job(").unwrap()..];
    let at = |s: &str| run.find(s).unwrap_or_else(|| panic!("{s} missing"));
    let vet = at("\n        match egress::vet_url(&orig_url, egress_allow).await {");
    let direct = at("\n    let orig_url = match omni_core::locker::direct_download_if(engine.locker().direct_shares, &orig_url) {");
    let direct_vet = direct + run[direct..].find("egress::vet_url(&direct, egress_allow)").expect("the direct address is vetted");
    let page_scan = at("\n    let is_web = (orig_url.starts_with(\"http://\") || orig_url.starts_with(\"https://\")) && !locker_direct;");
    assert!(vet < direct && direct < direct_vet && direct_vet < page_scan);
    // P11.15b: the capture, only for a locker page, after the egress check and before the page scan.
    let capture = at("\n        (omni_core::locker::Locker::Manual { vendor }, Some(capturer)) if orig_url.starts_with(\"http\") => {");
    assert!(vet < capture && direct < capture && capture < page_scan);
    // P11.15a2: a direct share is a download only. Its address is never opened as a
    // page, no sniffer, no repair ladder, no site health, and its error is scrubbed.
    for gate in [
        "\n    let route = if locker_direct {\n        omni_broadcast::downloader::FirstAttempt::YtDlp",
        "\n            Err(e) => !locker_direct && !post_item && !has_post_items && classify_pipeline_error(e).should_sniff(&orig_url),",
        "\n                let ladder = if siblings_hold_the_rest || locker_direct || post_item || has_post_items || left_to_ytdlp {",
        "\n        process_result = process_result.map_err(|e| scrub_locker_error(e, &locker_label));",
        "\n                let done_for_site = done && !locker_direct;",
        "\n            _size_guard = Some(engine.set_max_filesize(job_id, engine.locker_max_file_bytes()));",
        "\n            _redaction = repo.redact_in_logs(omni_core::locker::secret_parts(&direct));",
        "\n            _link_guard = Some(engine.set_locker_link(job_id, &locker_label));",
        "\n    let locker_label = omni_core::urlnorm::site_for_log(&sent_link);",
    ] {
        at(gate);
    }
}

/// P11.15a2: a share of one file is a download only. After a run whose download
/// fails, the row keeps the link that was sent, and neither its error nor any
/// line of its history holds the direct address or the share's token. Nothing
/// leaves the machine: lookups are refused and the rig has no yt-dlp.
#[tokio::test]
async fn a_direct_share_run_keeps_the_sent_link_and_never_shows_the_direct_address() {
    omni_core::net::refuse_lookups_for_tests();
    let r = rig();
    let sent = "https://1drv.ms/v/s!AkExampleShare123";
    let direct = omni_core::locker::direct_download(sent).unwrap();
    let token = direct.split("shares/").nth(1).unwrap().split('/').next().unwrap().to_string();
    let id = r.repo.enqueue(&NewJob::new(sent, "1_ANNA_TEST", "ANNA"), omni_core::repository::DEFAULT_DEDUP_WINDOW_HOURS).unwrap().job_id();
    let job = r.lease(id);
    r.run_job(job).await;
    let row = r.row(id);
    assert_eq!(row.url, sent, "the row keeps the sent link");
    assert_ne!(row.status, JobStatus::ManualDownload, "a direct share is downloaded, not sent to the desk");
    let mut texts: Vec<String> = r.repo.get_job_events(id, 500).unwrap().into_iter().map(|e| e.message).collect();
    texts.extend(row.error_message.clone());
    assert!(texts.iter().any(|t| t.contains("OneDrive share: the file is downloaded directly")), "{texts:?}");
    for t in &texts {
        assert!(!t.contains(&direct) && !t.contains(&token) && !t.contains("api.onedrive.com"), "the direct address leaked: {t}");
    }
    // No page scan, no browser: nothing of the web path ran.
    assert!(!texts.iter().any(|t| t.contains("Sniffing") || t.contains("sniff")), "{texts:?}");
}

/// P11.15a2: a tool's error about a share's direct address names the sent link,
/// keeps its code, and a lost lease is passed on untouched.
#[test]
fn a_direct_shares_error_is_scrubbed_and_keeps_its_code() {
    let sent = "https://www.dropbox.com/scl/fi/x1y2/clip.mov?rlkey=k9k9&dl=0";
    let direct = omni_core::locker::direct_download(sent).unwrap();
    let raw = anyhow::anyhow!("ERROR: [generic] Unable to download {direct}: HTTP Error 403: Forbidden")
        .context(format!("yt-dlp failed for {direct}"))
        .context(ErrorCode::Http403.as_str());
    let code = classify_pipeline_error(&raw);
    let clean = scrub_locker_error(raw, sent);
    assert_eq!(classify_pipeline_error(&clean), code);
    let all = format!("{clean:#}");
    assert!(!all.contains("dl=1") && all.contains(sent), "{all}");
    assert!(!readable_cause(&clean).contains("dl=1"), "{}", readable_cause(&clean));
    let lost = scrub_locker_error(anyhow::Error::new(omni_broadcast::pipeline::LeaseLost { job_id: 1, stage: JobStage::Download }), sent);
    assert!(lost.downcast_ref::<omni_broadcast::pipeline::LeaseLost>().is_some());
}

/// P11.15a3: a fake yt-dlp whose error names the share's direct address and the
/// signed address it was sent on to. After the run, no line of the job's history,
/// no audit row and not its `error_message` holds either: the engine scrubs its
/// own lines, run_job the rest. Lookups are refused; nothing leaves the machine.
#[tokio::test]
async fn a_tools_error_about_a_direct_share_never_shows_its_addresses() {
    omni_core::net::refuse_lookups_for_tests();
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().to_path_buf();
    let repo = Repository::new(root.join("omni.db")).unwrap();
    let sent = "https://www.dropbox.com/scl/fi/x1y2z3w4v5/clip.mov?rlkey=abcdef123456&dl=0";
    let direct = omni_core::locker::direct_download(sent).unwrap();
    let signed = "https://uc12.dl.dropboxusercontent.com/cd/0/get/SIGNEDTOKEN123/file?dl=1";
    let err = root.join("stderr.txt");
    std::fs::write(&err, format!("ERROR: [generic] Unsupported URL: {direct}\r\nERROR: unable to download video data: HTTP Error 403: Forbidden (redirected to {signed})\r\n")).unwrap();
    let shim = root.join("fake-yt-dlp.cmd");
    std::fs::write(&shim, format!("@echo off\r\ntype \"{}\" 1>&2\r\nexit /b 1\r\n", err.display())).unwrap();
    let engine = BroadcastEngine::new(
        repo.clone(),
        shim,
        root.join("no-ffmpeg.exe"),
        root.join("no-ffprobe.exe"),
        root.join("no-bmx.exe"),
        root.join("temp"),
        root.join("watch"),
    );
    let r = Rig { _dir: dir, root, repo, engine: Arc::new(engine) };
    let id = r.repo.enqueue(&NewJob::new(sent, "1_ANNA_TEST", "ANNA"), omni_core::repository::DEFAULT_DEDUP_WINDOW_HOURS).unwrap().job_id();
    let job = r.lease(id);
    r.run_job(job).await;

    // The engine logs exactly the text it writes as the job's ERROR event and its
    // audit row (P11.15a4), so these cover its log lines too.
    let row = r.row(id);
    let mut texts: Vec<String> = r.repo.get_job_events(id, 500).unwrap().into_iter().map(|e| e.message).collect();
    assert!(texts.iter().any(|t| t.contains("Unsupported URL: dropbox.com")), "the fake's error, its address named by the site: {texts:?}");
    texts.extend(r.repo.get_recent_audit_logs(200).unwrap().into_iter().map(|a| a.message));
    texts.extend(row.error_message.clone());
    for t in &texts {
        assert!(!t.contains(direct.as_str()) && !t.contains("SIGNEDTOKEN123") && !t.contains("dropboxusercontent"), "an address leaked: {t}");
        // P11.15a4: not the sent link's key either: a share is named by its site.
        assert!(!t.contains("rlkey") && !t.contains("abcdef123456") && !t.contains("x1y2z3w4v5"), "the share's key leaked: {t}");
    }
    assert_eq!(row.url, sent);
}

/// P11.15a4: two runs of one job overlap (a reaped lease and its new run): the
/// first run's guards ending do not take the second run's values away.
#[test]
fn an_earlier_runs_guard_does_not_remove_a_later_runs_values() {
    let r = rig();
    let first_size = r.engine.set_max_filesize(7, 1 << 30);
    let first_link = r.engine.set_locker_link(7, "first.example");
    let second_size = r.engine.set_max_filesize(7, 2 << 30);
    let second_link = r.engine.set_locker_link(7, "second.example");
    drop((first_size, first_link));
    assert_eq!(r.engine.job_locker_state(7), (Some(2 << 30), Some("second.example".to_string())), "the later run's values stay");
    drop((second_size, second_link));
    assert_eq!(r.engine.job_locker_state(7), (None, None));
}

/// A capturer for the tests (P11.15b): records each call; then fails with
/// `fail`, hangs until it is dropped (`hang`, which sets `dropped`), or puts
/// `file` (else a small one) where the browser's would go.
#[derive(Default)]
struct FakeCapture {
    fail: Option<String>,
    hang: bool,
    file: Option<PathBuf>,
    dropped: Arc<std::sync::atomic::AtomicBool>,
    calls: std::sync::Mutex<Vec<(String, PathBuf, omni_core::locker::CaptureLimits)>>,
}

/// Sets its flag when dropped: the capture's future was dropped mid-way.
struct SetOnDrop(Arc<std::sync::atomic::AtomicBool>);

impl Drop for SetOnDrop {
    fn drop(&mut self) {
        self.0.store(true, std::sync::atomic::Ordering::SeqCst);
    }
}

impl omni_core::locker::LockerCapture for FakeCapture {
    fn capture<'a>(&'a self, url: &'a str, dir: &'a Path, limits: omni_core::locker::CaptureLimits) -> omni_core::locker::CaptureFuture<'a> {
        Box::pin(async move {
            self.calls.lock().unwrap().push((url.to_string(), dir.to_path_buf(), limits));
            if self.hang {
                let _armed = SetOnDrop(self.dropped.clone());
                std::future::pending::<()>().await;
            }
            if let Some(why) = &self.fail {
                return Err(why.clone());
            }
            let files = dir.join("files");
            std::fs::create_dir_all(&files).unwrap();
            match &self.file {
                Some(src) => {
                    let ext = src.extension().and_then(|e| e.to_str()).unwrap_or("bin");
                    let to = files.join(format!("capture.{ext}"));
                    std::fs::copy(src, &to).unwrap();
                    Ok(to)
                }
                None => {
                    let to = files.join("capture.mp4");
                    std::fs::write(&to, b"not really a video").unwrap();
                    Ok(to)
                }
            }
        })
    }
}

/// [`rig`] whose engine uses `tools` (made-up paths when `None`) and handles
/// locker links as `settings` says. Deliveries fail at once, as in [`rig`].
fn rig_locker_with(tools: Option<(PathBuf, PathBuf)>, settings: omni_core::locker::LockerSettings) -> Rig {
    let r = rig();
    let (ffmpeg, ffprobe) = tools.unwrap_or_else(|| (r.root.join("no-ffmpeg.exe"), r.root.join("no-ffprobe.exe")));
    let engine = BroadcastEngine::new(
        r.repo.clone(),
        r.root.join("no-yt-dlp.exe"),
        ffmpeg,
        ffprobe,
        r.root.join("no-bmx.exe"),
        r.root.join("temp"),
        r.root.join("watch"),
    )
    .with_locker(settings)
    .with_max_source_secs(LONG_SOURCE_LIMIT_SECS);
    engine.stop_new_deliveries();
    Rig { engine: Arc::new(engine), ..r }
}

fn rig_locker(settings: omni_core::locker::LockerSettings) -> Rig {
    rig_locker_with(None, settings)
}

fn capturing(fake: &Arc<FakeCapture>) -> omni_core::locker::LockerSettings {
    omni_core::locker::LockerSettings { direct_shares: true, capture: Some(fake.clone()) }
}

impl Rig {
    /// [`Rig::run_job`] with the worker's cancel token.
    async fn run_job_with(&self, job: Job, cancel: CancellationToken) {
        let health = HealthState::new();
        let canary = Arc::new(canary::CanaryEnv::new(self.repo.clone(), health.clone(), self.root.join("bin"), "stable".into()));
        run_job(&self.repo, &self.engine, OWNER, job, cancel, &self.root.join("evidence"), &self.ctx(), &health, &canary).await.unwrap();
    }

    fn all_events(&self, id: i64) -> Vec<String> {
        self.repo.get_job_events(id, 500).unwrap().into_iter().map(|e| e.message).collect()
    }
}

const WE_TL: &str = "https://we.tl/t-abc123";

fn queue_locker(r: &Rig, url: &str) -> i64 {
    r.repo.enqueue(&NewJob::new(url, "1_ANNA_TEST", "ANNA"), omni_core::repository::DEFAULT_DEDUP_WINDOW_HOURS).unwrap().job_id()
}

/// P11.15b: with `locker.direct_shares` off a share of one file waits for MCR, as before P11.15a.
#[tokio::test]
async fn with_direct_shares_off_a_share_waits_for_mcr() {
    omni_core::net::refuse_lookups_for_tests();
    let r = rig_locker(omni_core::locker::LockerSettings { direct_shares: false, capture: None });
    let id = queue_locker(&r, "https://www.dropbox.com/s/abc123/clip.mp4?dl=0");
    let job = r.lease(id);
    r.run_job(job).await;
    let row = r.row(id);
    assert_eq!(row.status, JobStatus::ManualDownload);
    let said = row.error_message.unwrap_or_default();
    assert!(said.contains("Dropbox") && said.contains("locker.direct_shares"), "{said}");
}

/// P11.15b2: a switch turned off does not move a job whose video is already
/// made and waits for the watchfolder: that delivery goes ahead.
#[tokio::test]
async fn a_switch_turned_off_does_not_move_a_job_waiting_for_the_watchfolder() {
    omni_core::net::refuse_lookups_for_tests();
    let r = rig_locker(omni_core::locker::LockerSettings { direct_shares: false, capture: None });
    let id = queue_locker(&r, "https://www.dropbox.com/s/abc123/clip.mp4?dl=0");
    assert_eq!(r.repo.lease_job(OWNER, 600).unwrap().unwrap().id, id);
    let ws = r.root.join("temp").join("jobs").join(id.to_string());
    std::fs::create_dir_all(&ws).unwrap();
    let ready = ws.join(format!("{id}_output.mxf"));
    std::fs::write(&ready, b"verified").unwrap();
    assert!(r.repo.park_for_delivery(id, OWNER, &ready.to_string_lossy(), 8, "00", 1.0).unwrap());
    assert!(r.repo.requeue_waiting_delivery(id, OWNER, chrono::Duration::zero(), "waits").unwrap());
    let job = r.lease(id);
    assert!(job.delivery_wait);
    r.run_job(job).await;
    let row = r.row(id);
    assert_ne!(row.status, JobStatus::ManualDownload, "{:?}", row.error_message);
    assert!(!r.all_events(id).iter().any(|t| t.contains("locker.direct_shares")), "{:?}", r.all_events(id));
}

/// P11.15b: with the capture on, a locker page the browser cannot get ends at
/// the desk at once, the service named, the reason as the capture gives it
/// (sites only), and the capture asked once only (no retry loop).
#[tokio::test]
async fn a_failed_capture_ends_at_the_desk_once_with_the_service_named() {
    omni_core::net::refuse_lookups_for_tests();
    let why = "no download started; the page asked for an address that is not allowed (cdn.example)";
    let fake = Arc::new(FakeCapture { fail: Some(why.into()), ..Default::default() });
    let r = rig_locker(capturing(&fake));
    let id = queue_locker(&r, WE_TL);
    let job = r.lease(id);
    r.run_job(job).await;
    let row = r.row(id);
    assert_eq!((row.status, row.error_code.as_deref()), (JobStatus::ManualDownload, Some("MANUAL_DOWNLOAD")));
    let said = row.error_message.unwrap_or_default();
    assert!(said.contains("WeTransfer") && said.contains(&format!("({why})")), "{said}");
    assert_eq!(fake.calls.lock().unwrap().len(), 1, "asked once");
    assert!(r.repo.lease_job("w2", 600).unwrap().is_none(), "nothing is queued again");
    assert!(!r.engine.capture_dir(id).exists(), "nothing is left of the capture");
}

/// P11.15b2: an address that slipped into a capture's reason is cut to its
/// own site, not to the sent link's.
#[tokio::test]
async fn an_address_in_a_capture_failure_is_cut_to_its_own_site() {
    omni_core::net::refuse_lookups_for_tests();
    let fake = Arc::new(FakeCapture { fail: Some("the download stopped (https://cdn.files.example/x?token=SECRET9)".into()), ..Default::default() });
    let r = rig_locker(capturing(&fake));
    let id = queue_locker(&r, WE_TL);
    let job = r.lease(id);
    r.run_job(job).await;
    let said = r.row(id).error_message.unwrap_or_default();
    assert!(said.contains("(the download stopped (files.example))"), "{said}");
    assert!(!said.contains("SECRET9") && !said.contains("cdn."), "{said}");
}

/// P11.15b: a file the capture got goes through the pipeline as an attachment
/// does, bounded by `locker.max_file_gb`; the job keeps the link that was sent.
/// P11.15b2: it is kept in `temp/captures/{id}`, not in the job's workspace,
/// and removed when the job ends (here: in review, the source unreadable).
#[tokio::test]
async fn a_captured_file_goes_through_the_pipeline_from_its_capture_folder() {
    omni_core::net::refuse_lookups_for_tests();
    let fake = Arc::new(FakeCapture::default());
    let r = rig_locker(capturing(&fake));
    let id = queue_locker(&r, WE_TL);
    let job = r.lease(id);
    r.run_job(job).await;
    let calls = fake.calls.lock().unwrap().clone();
    assert_eq!(calls.len(), 1);
    let (url, dir, limits) = &calls[0];
    assert_eq!(url, WE_TL);
    assert_eq!(dir, &r.engine.capture_dir(id));
    assert_eq!(dir, &r.root.join("temp").join("captures").join(id.to_string()), "outside the job's workspace");
    assert_eq!(limits.max_bytes, r.engine.locker_max_file_bytes());
    assert_eq!(limits.budget, omni_core::locker::CAPTURE_BUDGET);
    let texts = r.all_events(id);
    assert!(texts.iter().any(|t| t.contains("WeTransfer page: the browser downloaded the file")), "{texts:?}");
    assert!(texts.iter().any(|t| t.contains("Source is the file the browser downloaded from the file-locker page")), "the pipeline took it as its source: {texts:?}");
    let row = r.row(id);
    assert_eq!(row.url, WE_TL);
    assert_ne!(row.status, JobStatus::ManualDownload, "a captured file is not sent to the desk: {:?}", row.error_message);
    assert!(row.status.is_terminal(), "{:?} {:?}", row.status, row.error_code);
    assert!(!dir.exists(), "the job ended: its captured file goes");
}

/// P11.15b2: a run that fails after the capture (here LOW_DISK, before the
/// encode) and is retried keeps the captured file; the retry takes it again
/// instead of opening the page again.
#[tokio::test]
async fn a_captured_file_survives_a_failed_run_and_the_retry_uses_it_again() {
    let (Some(ffmpeg), Some(ffprobe)) = (tool("ffmpeg"), tool("ffprobe")) else {
        eprintln!("WARNING: skipping the capture retry test -- ffmpeg/ffprobe not in bin/");
        return;
    };
    omni_core::net::refuse_lookups_for_tests();
    // Two frames 100,000,000 s apart: the probe reads a clip of about three years.
    let scratch = tempfile::tempdir().unwrap();
    let long = scratch.path().join("long.mkv");
    let args: Vec<String> = [
        "-y", "-v", "error", "-f", "lavfi", "-i", "testsrc2=size=320x240:rate=25:duration=0.08", "-vf",
        "setpts=N*100000000/TB", "-fps_mode", "passthrough", "-c:v", "mjpeg",
    ]
    .iter()
    .map(|s| s.to_string())
    .chain([long.to_string_lossy().into_owned()])
    .collect();
    let made = omni_core::process::run(&ffmpeg, &args, omni_core::process::RunOpts::new(Duration::from_secs(60))).await.unwrap();
    assert!(made.success, "could not build the long clip");
    let fake = Arc::new(FakeCapture { file: Some(long), ..Default::default() });
    let r = rig_locker_with(Some((ffmpeg, ffprobe)), capturing(&fake));
    let id = queue_locker(&r, WE_TL);

    let job = r.lease(id);
    r.run_job(job).await;
    let row = r.row(id);
    assert_eq!((row.status, row.error_code.as_deref()), (JobStatus::Pending, Some("LOW_DISK")), "{:?}", row.error_message);
    let kept = r.engine.capture_dir(id).join("files").join("capture.mkv");
    assert!(kept.is_file(), "the failed run's clean-up left the captured file");

    let job = r.lease(id);
    r.run_job(job).await;
    assert_eq!(fake.calls.lock().unwrap().len(), 1, "the page was not opened again");
    assert!(r.all_events(id).iter().any(|t| t.contains("WeTransfer page: the file the browser downloaded before is used again")), "{:?}", r.all_events(id));
    assert_eq!(r.row(id).error_code.as_deref(), Some("LOW_DISK"), "the retry ran on the same file");
}

/// P11.15b2: a cancel stops the capture at once (its future, and with it the
/// browser, is dropped) and nothing more is written to the job.
#[tokio::test]
async fn a_cancel_stops_the_capture_at_once_and_writes_nothing_more() {
    omni_core::net::refuse_lookups_for_tests();
    let fake = Arc::new(FakeCapture { hang: true, ..Default::default() });
    let r = Arc::new(rig_locker(capturing(&fake)));
    let id = queue_locker(&r, WE_TL);
    let job = r.lease(id);
    let cancel = CancellationToken::new();
    let run = {
        let (r, cancel) = (r.clone(), cancel.clone());
        tokio::spawn(async move { r.run_job_with(job, cancel).await })
    };
    for _ in 0..100 {
        if !fake.calls.lock().unwrap().is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(fake.calls.lock().unwrap().len(), 1, "the capture started");
    let before = r.all_events(id);
    cancel.cancel();
    tokio::time::timeout(Duration::from_secs(5), run).await.expect("the run stopped at once").unwrap();
    assert!(fake.dropped.load(std::sync::atomic::Ordering::SeqCst), "the capture was dropped");
    assert_eq!(r.all_events(id), before, "nothing more was written");
    let row = r.row(id);
    assert_eq!(row.status, JobStatus::Running, "no status was set by the stopped run");
}

/// P11.15b2: the capture folder goes when the job ends, whatever the end,
/// and stays while the job may run again.
#[test]
fn the_capture_folder_goes_when_the_job_ends_and_stays_while_it_may_run_again() {
    let r = rig();
    let id = r.queue(1);
    let dir = r.engine.capture_dir(id);
    for (status, kept) in [
        ("PENDING", true),
        ("RUNNING", true),
        ("COMPLETED", false),
        ("MANUAL_DOWNLOAD", false),
        ("REQUIRES_REVIEW", false),
        ("CANCELLED", false),
    ] {
        std::fs::create_dir_all(dir.join("files")).unwrap();
        std::fs::write(dir.join("files").join("capture.mp4"), b"x").unwrap();
        r.sql("UPDATE queue SET status = ?1 WHERE id = ?2", rusqlite::params![status, id]);
        discard_finished_capture(&r.repo, &r.engine, id);
        assert_eq!(dir.exists(), kept, "{status}");
    }
    // A job that is gone.
    std::fs::create_dir_all(dir.join("files")).unwrap();
    let gone = r.engine.capture_dir(9_999);
    std::fs::create_dir_all(&gone).unwrap();
    discard_finished_capture(&r.repo, &r.engine, 9_999);
    assert!(!gone.exists());
    assert!(dir.exists(), "another job's folder is not touched");
}

/// A rig whose yt-dlp is a shim (P18.29): a merged probe (`--simulate`) prints
/// `probe_line`, a download writes `download_error` to stderr and fails. The
/// shim reads the arguments only up to the first flag after the hardening
/// ones, which are plain words. Each run adds a line to `runs.txt`.
fn rig_x_shim(probe_line: &str, download_error: &str) -> Rig {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().to_path_buf();
    let repo = Repository::new(root.join("omni.db")).unwrap();
    let runs = root.join("runs.txt");
    let err = root.join("stderr.txt");
    std::fs::write(&err, format!("{download_error}\r\n")).unwrap();
    let out = root.join("stdout.txt");
    std::fs::write(&out, format!("{probe_line}\r\n")).unwrap();
    let shim = root.join("fake-yt-dlp.cmd");
    std::fs::write(
        &shim,
        format!(
            "@echo off\r\n:next\r\nif \"%~1\"==\"--simulate\" goto probe\r\nif \"%~1\"==\"-f\" goto download\r\nif \"%~1\"==\"\" goto download\r\nshift\r\ngoto next\r\n\
             :probe\r\necho probe>>\"{runs}\"\r\ntype \"{out}\"\r\nexit /b 0\r\n\
             :download\r\necho download>>\"{runs}\"\r\ntype \"{err}\" 1>&2\r\nexit /b 1\r\n",
            runs = runs.display(),
            out = out.display(),
            err = err.display()
        ),
    )
    .unwrap();
    let engine = BroadcastEngine::new(
        repo.clone(),
        shim,
        root.join("no-ffmpeg.exe"),
        root.join("no-ffprobe.exe"),
        root.join("no-bmx.exe"),
        root.join("temp"),
        root.join("watch"),
    )
    .with_pacing(1, 0);
    Rig { _dir: dir, root, repo, engine: Arc::new(engine) }
}

fn shim_runs(r: &Rig) -> Vec<String> {
    std::fs::read_to_string(r.root.join("runs.txt")).unwrap_or_default().lines().map(|l| l.trim().to_string()).collect()
}

/// P18.29 KEY (T15): a post the journalist sent that holds three videos is three
/// jobs after one run of job 1, whatever job 1's own download does; job 1 run
/// again (MCR's retry) queues nothing more. Lookups are refused; the shim is the
/// only yt-dlp.
#[tokio::test]
async fn a_post_with_three_videos_queues_the_other_two_once() {
    omni_core::net::refuse_lookups_for_tests();
    let r = rig_x_shim("4.2|720|NA|NA|3|twitter|1900000000000000001", "ERROR: [twitter] 1900000000000000001: No video could be found in this tweet");
    let mut new = NewJob::new("https://x.com/someone/status/1900000000000000001", "1_ANNA_TEST", "ANNA");
    new.keyword = "TEST".into();
    let id = r.repo.enqueue(&new, omni_core::repository::DEFAULT_DEDUP_WINDOW_HOURS).unwrap().job_id();
    r.run_job(r.lease(id)).await;
    assert_eq!(shim_runs(&r), ["probe", "download"], "one count probe, then job 1's own download");

    let all = r.repo.get_all_jobs().unwrap();
    assert_eq!(all.len(), 3, "{all:?}");
    let row = r.row(id);
    assert_eq!((row.index_str.as_str(), row.slug.as_str()), ("1A", "01A_ANNA_TEST"));
    let mut kids: Vec<(String, String)> = all.iter().filter(|j| j.parent_job_id == Some(id)).map(|j| (j.url.clone(), j.slug.clone())).collect();
    kids.sort();
    assert_eq!(
        kids,
        [
            ("https://x.com/i/status/1900000000000000001#omni-item=2".to_string(), "01B_ANNA_TEST".to_string()),
            ("https://x.com/i/status/1900000000000000001#omni-item=3".to_string(), "01C_ANNA_TEST".to_string()),
        ]
    );
    assert_ne!(row.status, JobStatus::Pending, "job 1 ended its run");

    // MCR runs job 1 again.
    assert!(r.repo.retry_job(id, None).unwrap());
    r.run_job(r.lease(id)).await;
    assert_eq!(r.repo.get_all_jobs().unwrap().len(), 3, "a retry of job 1 queued an item again");
    assert_eq!(r.row(id).index_str, "1A");
}

/// P18.29 (T16): an item job whose download fails as UNSUPPORTED_URL (which
/// sends an article's job to the browser) neither opens the post in the
/// browser nor reaches the repair ladder: either could deliver video 1 under
/// item K's name. Lookups are refused, so even a broken guard reaches no host.
#[tokio::test]
async fn an_item_job_is_a_download_only() {
    omni_core::net::refuse_lookups_for_tests();
    let r = rig_x_shim("4.2|720|NA|NA|3|twitter|1", "ERROR: Unsupported URL: https://x.com/i/status/1900000000000000001");
    assert!(!ErrorCode::UnsupportedUrl.should_sniff("https://x.com/i/status/1900000000000000001"));
    let mut new = NewJob::new("https://x.com/i/status/1900000000000000001#omni-item=2", "1B_ANNA_TEST", "ANNA");
    new.index_str = "1B".into();
    let id = r.repo.enqueue(&new, omni_core::repository::DEFAULT_DEDUP_WINDOW_HOURS).unwrap().job_id();
    r.run_job(r.lease(id)).await;

    assert_eq!(shim_runs(&r), ["download"], "no count probe for an item");
    let texts: Vec<String> = r.repo.get_job_events(id, 500).unwrap().into_iter().map(|e| e.message).collect();
    assert!(!texts.iter().any(|t| t.contains("sniffing the page")), "{texts:?}");
    assert!(!texts.iter().any(|t| t.contains("Link corrected")), "{texts:?}");
    let attempts: i64 = rusqlite::Connection::open(r.root.join("omni.db"))
        .unwrap()
        .query_row("SELECT COUNT(*) FROM repair_attempts WHERE job_id = ?1", rusqlite::params![id], |row| row.get(0))
        .unwrap();
    assert_eq!(attempts, 0);
    let row = r.row(id);
    assert_eq!(row.url, "https://x.com/i/status/1900000000000000001#omni-item=2", "the row keeps the item");
    assert_eq!(row.error_code.as_deref(), Some("UNSUPPORTED_URL"), "{row:?}");
    assert_eq!(r.repo.get_all_jobs().unwrap().len(), 1, "an item queues nothing");
}

/// P18.29: the three gates of an item job in `run_job`, as written.
#[test]
fn run_job_keeps_an_item_job_a_download_only() {
    let src = include_str!("worker.rs");
    let run = &src[src.find("async fn run_job_steps(").unwrap()..];
    for gate in [
        "\n    let post_item = omni_core::urlnorm::post_item(&orig_url).is_some();",
        "\n    let orig_url = if (orig_url.starts_with(\"http://\") || orig_url.starts_with(\"https://\")) && !post_item {",
        "\n            Err(e) => !locker_direct && !post_item && !has_post_items && classify_pipeline_error(e).should_sniff(&orig_url),",
        "\n                let ladder = if siblings_hold_the_rest || locker_direct || post_item || has_post_items || left_to_ytdlp {",
    ] {
        assert!(run.contains(gate), "{gate} missing");
    }
}

/// Runs job `id` through `run_job` on a task of its own, so a sniffer that starts
/// (it panics on the uninitialised adblocker before any browser runs) ends the
/// task, not the test. The job's history after the run.
async fn run_catching_a_sniff(r: &Rig, id: i64) -> Vec<String> {
    let job = r.lease(id);
    let (repo, engine, ctx, root) = (r.repo.clone(), r.engine.clone(), r.ctx(), r.root.clone());
    let run = tokio::spawn(async move {
        let health = HealthState::new();
        let canary = Arc::new(canary::CanaryEnv::new(repo.clone(), health.clone(), root.join("bin"), "stable".into()));
        let _ = run_job(&repo, &engine, OWNER, job, CancellationToken::new(), &root.join("evidence"), &ctx, &health, &canary).await;
    });
    let _ = run.await;
    r.repo.get_job_events(id, 500).unwrap().into_iter().map(|e| e.message).collect()
}

const FORBIDDEN: &str = "ERROR: unable to download video data: HTTP Error 403: Forbidden";

fn queue_post(r: &Rig) -> i64 {
    let mut new = NewJob::new("https://x.com/someone/status/1900000000000000001", "1_ANNA_TEST", "ANNA");
    new.keyword = "TEST".into();
    r.repo.enqueue(&new, omni_core::repository::DEFAULT_DEDUP_WINDOW_HOURS).unwrap().job_id()
}

/// Job `id` leasable again: MCR's retry when it ended, as it is when the policy requeued it.
fn run_again(r: &Rig, id: i64) {
    if r.row(id).status != JobStatus::Pending {
        assert!(r.repo.retry_job(id, None).unwrap());
    }
}

/// P18.29 review: the parent of a post's items whose own download fails with
/// HTTP 403 does not open the post in the
/// browser, which could take video 2 as video 1, on its first attempt nor on a
/// retry whose count probe says nothing (the children alone tell).
#[tokio::test]
async fn the_parent_of_post_items_never_sniffs_the_post() {
    omni_core::net::refuse_lookups_for_tests();
    assert!(!ErrorCode::Http403.should_sniff("https://x.com/i/status/1900000000000000001"));
    let r = rig_x_shim("4.2|720|NA|NA|3|twitter|1900000000000000001", FORBIDDEN);
    let id = queue_post(&r);
    let texts = run_catching_a_sniff(&r, id).await;
    assert!(!texts.iter().any(|t| t.contains("sniffing the page")), "{texts:?}");
    assert_eq!(r.repo.get_all_jobs().unwrap().len(), 3);
    assert_eq!(r.row(id).error_code.as_deref(), Some("HTTP_403"));

    // The retry: the probe now names no count; the children exist.
    std::fs::write(r.root.join("stdout.txt"), "x\r\n").unwrap();
    run_again(&r, id);
    let texts = run_catching_a_sniff(&r, id).await;
    assert!(!texts.iter().any(|t| t.contains("sniffing the page")), "{texts:?}");
    assert_eq!(r.repo.get_all_jobs().unwrap().len(), 3, "children queued once");
    assert_eq!(shim_runs(&r), ["probe", "download", "probe", "download"]);
}

/// P25.5: a post with one video, refused with HTTP 403, waits for its retry; the browser
/// never opens it.
#[tokio::test]
async fn a_single_video_post_never_sniffs_after_a_403() {
    omni_core::net::refuse_lookups_for_tests();
    let r = rig_x_shim("4.2|720|NA|NA|NA|twitter|1900000000000000001", FORBIDDEN);
    let id = queue_post(&r);
    let texts = run_catching_a_sniff(&r, id).await;
    assert!(!texts.iter().any(|t| t.contains("sniffing the page")), "{texts:?}");
    assert_eq!((r.row(id).status, r.row(id).error_code.as_deref()), (JobStatus::Pending, Some("HTTP_403")));
    assert_eq!(r.repo.get_all_jobs().unwrap().len(), 1);
}

/// P25.1 KEY: an X post with a link and no video of its own (yt-dlp follows the
/// link and cannot read it) ends as a post without a video. The browser never
/// opens the post, whose replies hold other people's videos (job 569).
#[tokio::test]
async fn a_link_only_x_post_ends_without_a_video_and_never_sniffs() {
    omni_core::net::refuse_lookups_for_tests();
    let r = rig_x_shim("4.2|720|NA|NA|NA|twitter|1900000000000000001", "ERROR: Unsupported URL: https://www.example.org/story");
    let id = queue_post(&r);
    let texts = run_catching_a_sniff(&r, id).await;
    assert!(!texts.iter().any(|t| t.contains("sniffing the page")), "{texts:?}");
    let row = r.row(id);
    assert_eq!((row.status, row.error_code.as_deref()), (JobStatus::RequiresReview, Some("NO_STREAM_FOUND")), "{:?}", row.error_message);
    assert!(row.error_message.as_deref().unwrap_or_default().contains("Unsupported URL: https://www.example.org/story"), "yt-dlp's own line: {:?}", row.error_message);
    assert_eq!(r.repo.get_all_jobs().unwrap().len(), 1);
}

/// A rig whose yt-dlp is a shim for Instagram albums (P25.2): the album probe
/// prints `album` (`stdout.txt`), a merged probe says the first item is a photo,
/// and a download fails with `download_error`. `runs.txt` gets `album`, `facts`,
/// or `download K` with the K of its `--playlist-items`. With an `album-error.txt`
/// the album probe fails with it; with a `clip.mp4` the download of job 1 succeeds;
/// with a `page.json` the scan of a page prints it.
fn rig_album_shim(album: &str, download_error: &str) -> Rig {
    let r = rig_x_shim(album, download_error);
    let path = |name: &str| r.root.join(name).display().to_string();
    std::fs::write(r.root.join("photo.txt"), "ERROR: [Instagram] AbCdEfGhIj1: No video formats found!\r\n").unwrap();
    std::fs::write(
        r.root.join("fake-yt-dlp.cmd"),
        format!(
            "@echo off\r\n:next\r\nif \"%~1\"==\"--simulate\" goto probe\r\nif \"%~1\"==\"-f\" goto download\r\nif \"%~1\"==\"--flat-playlist\" goto page\r\nif \"%~1\"==\"\" exit /b 3\r\nshift\r\ngoto next\r\n\
             :page\r\nif exist \"{page}\" type \"{page}\"\r\nif exist \"{page}\" exit /b 0\r\necho ERROR: Unsupported URL: the page 1>&2\r\nexit /b 1\r\n\
             :probe\r\nif \"%~2\"==\"--ignore-no-formats-error\" goto album\r\n>>\"{runs}\" echo facts\r\ntype \"{photo}\" 1>&2\r\nexit /b 1\r\n\
             :album\r\n>>\"{runs}\" echo album\r\nif exist \"{fail}\" type \"{fail}\" 1>&2\r\nif exist \"{fail}\" exit /b 1\r\ntype \"{out}\"\r\nexit /b 0\r\n\
             :download\r\nif not \"%~6\"==\"--playlist-items\" exit /b 4\r\n>>\"{runs}\" echo download %~7\r\nif exist \"{clip}\" goto make\r\ntype \"{err}\" 1>&2\r\nexit /b 1\r\n\
             :make\r\ncopy /y \"{clip}\" \"{made}\" >nul\r\necho {made}\r\nexit /b 0\r\n",
            fail = path("album-error.txt"),
            page = path("page.json"),
            clip = path("clip.mp4"),
            made = omni_core::paths::job_temp_in(&r.root.join("temp"), 1).join("source.mp4").display(),
            runs = path("runs.txt"),
            photo = path("photo.txt"),
            out = path("stdout.txt"),
            err = path("stderr.txt"),
        ),
    )
    .unwrap();
    r
}

const ALBUM: &str = "https://www.instagram.com/p/AbCdEfGhIj1";
const ALBUM_SENT: &str = "https://www.instagram.com/newsdesk/p/AbCdEfGhIj1/?igsh=abc";

fn queue_album(r: &Rig) -> i64 {
    let mut new = NewJob::new(ALBUM_SENT, "1_ANNA_TEST", "ANNA");
    new.keyword = "TEST".into();
    r.repo.enqueue(&new, omni_core::repository::DEFAULT_DEDUP_WINDOW_HOURS).unwrap().job_id()
}

/// P25.2 KEY: video, photo, video is two jobs, items 1 and 3; a retry of the
/// first queues nothing twice, and neither ever opens the post in the browser
/// (its download fails with a 403).
#[tokio::test]
async fn an_album_with_a_photo_between_two_videos_is_two_jobs() {
    omni_core::net::refuse_lookups_for_tests();
    let r = rig_album_shim("1|vp09.00.21.08|F\r\n2|NA|-\r\n3|vp09.00.30.08|F", FORBIDDEN);
    let id = queue_album(&r);
    let texts = run_catching_a_sniff(&r, id).await;
    assert_eq!(shim_runs(&r), ["album", "download 1"]);
    assert!(!texts.iter().any(|t| t.contains("sniffing the page")), "{texts:?}");
    assert!(texts.iter().any(|t| t.contains("The post holds 2 videos") && t.contains("1B")), "{texts:?}");
    let row = r.row(id);
    assert_eq!((row.index_str.as_str(), row.error_code.as_deref()), ("1A", Some("HTTP_403")));
    let all = r.repo.get_all_jobs().unwrap();
    assert_eq!(all.len(), 2, "{all:?}");
    let kid = all.iter().find(|j| j.parent_job_id == Some(id)).expect("the other video's job");
    assert_eq!((kid.url.as_str(), kid.slug.as_str()), (format!("{ALBUM}#omni-item=3").as_str(), "01B_ANNA_TEST"));

    // The retry, its album known or not. The other video ended in review, where
    // dedup alone would not stop a second one.
    r.sql("UPDATE queue SET status = 'REQUIRES_REVIEW' WHERE id = ?1", rusqlite::params![kid.id]);
    for (album, said) in [("1|vp09.00.21.08|F\r\n2|NA|-\r\n3|vp09.00.30.08|F\r\n", "The post holds 2 videos"), ("x\r\n", "Could not count the videos of the post")] {
        std::fs::write(r.root.join("stdout.txt"), album).unwrap();
        run_again(&r, id);
        let texts = run_catching_a_sniff(&r, id).await;
        assert!(texts.iter().any(|t| t.contains(said)), "{said}: {texts:?}");
        assert!(!texts.iter().any(|t| t.contains("sniffing the page")), "{texts:?}");
        assert_eq!(r.repo.get_all_jobs().unwrap().len(), 2, "a retry queued an item again");
        assert_eq!(r.row(id).index_str, "1A");
    }

    // The other video's job takes item 3 and asks nothing of the album.
    std::fs::remove_file(r.root.join("runs.txt")).unwrap();
    r.sql("UPDATE queue SET not_before = '2999-01-01T00:00:00Z' WHERE id = ?1", rusqlite::params![id]);
    run_again(&r, kid.id);
    let texts = run_catching_a_sniff(&r, kid.id).await;
    assert_eq!(shim_runs(&r), ["download 3"]);
    assert!(!texts.iter().any(|t| t.contains("sniffing the page")), "{texts:?}");
}

/// P25.2 KEY: photos first: the job downloads the album's first video, item 3,
/// and item 7 is `1B`. The row keeps the link that was sent.
#[tokio::test]
async fn an_album_that_starts_with_photos_downloads_its_first_video() {
    omni_core::net::refuse_lookups_for_tests();
    let r = rig_album_shim("1|NA|-\r\n2|NA|-\r\n3|vp09.00.21.08|F\r\n4|NA|-\r\n5|NA|-\r\n6|NA|-\r\n7|avc1.64001f|F", FORBIDDEN);
    let id = queue_album(&r);
    let texts = run_catching_a_sniff(&r, id).await;
    assert_eq!(shim_runs(&r), ["album", "download 3"]);
    assert!(texts.iter().any(|t| t.contains("The first video of the post is item 3 of 7")), "{texts:?}");
    assert_eq!(r.row(id).url, ALBUM_SENT, "the row keeps what was sent");
    let kids: Vec<(String, String)> =
        r.repo.get_all_jobs().unwrap().into_iter().filter(|j| j.parent_job_id == Some(id)).map(|j| (j.url, j.index_str)).collect();
    assert_eq!(kids, [(format!("{ALBUM}#omni-item=7"), "1B".to_string())]);

    // One video after a photo: one job, its name unchanged.
    let r = rig_album_shim("1|NA|-\r\n2|vp09.00.21.08|F", "ERROR: [Instagram] AbCdEfGhIj1: Requested format is not available");
    let id = queue_album(&r);
    r.run_job(r.lease(id)).await;
    assert_eq!(shim_runs(&r), ["album", "download 2"]);
    assert_eq!((r.row(id).index_str.as_str(), r.repo.get_all_jobs().unwrap().len()), ("1", 1));
}

/// P25.2 review KEY: the video of an album whose download is refused (403)
/// never opens the post in the browser, though nothing
/// else of it was queued: one video after a photo; the journalist asked for one;
/// an article's sibling. Nor does a post that is one video (P25.5).
#[tokio::test]
async fn the_video_of_an_album_never_opens_the_post_in_the_browser() {
    omni_core::net::refuse_lookups_for_tests();
    let two = "1|NA|-\r\n2|vp09.00.21.08|F\r\n3|avc1.64001f|F";
    for (album, max_videos, sibling, sniffs) in [
        ("1|NA|-\r\n2|vp09.00.21.08|F", None, false, false),
        ("1|vp09.00.21.08|F\r\n2|avc1.64001f|F", Some(1), false, false),
        (two, Some(1), false, false),
        (two, None, true, false),
        ("NA|avc1.64001f|F", None, false, false),
    ] {
        let r = rig_album_shim(album, FORBIDDEN);
        let mut new = NewJob::new(ALBUM_SENT, "1_ANNA_TEST", "ANNA");
        new.max_videos = max_videos;
        if sibling {
            let article = r.queue(1);
            r.sql("UPDATE queue SET status = 'COMPLETED' WHERE id = ?1", rusqlite::params![article]);
            new.parent_job_id = Some(article);
        }
        let id = r.repo.enqueue(&new, omni_core::repository::DEFAULT_DEDUP_WINDOW_HOURS).unwrap().job_id();
        let before = r.repo.get_all_jobs().unwrap().len();
        let texts = run_catching_a_sniff(&r, id).await;
        let case = format!("{album:?} {max_videos:?} {sibling}");
        assert_eq!(texts.iter().any(|t| t.contains("sniffing the page")), sniffs, "{case}: {texts:?}");
        assert_eq!(r.repo.get_all_jobs().unwrap().len(), before, "{case}");
        if !sniffs {
            assert_eq!(r.row(id).error_code.as_deref(), Some("HTTP_403"), "{case}");
        }
    }
}

const PHOTO: &str = "ERROR: [Instagram] AbCdEfGhIj1: No video formats found!";

/// P25.2 review KEY: the album could not be read for a passing reason and its
/// first item is a photo: the job is tried again, not ended as a post without a
/// video. Any other reason leaves the download's own verdict.
#[tokio::test]
async fn a_photo_first_after_an_unread_album_is_tried_again() {
    omni_core::net::refuse_lookups_for_tests();
    for (why, code, status, level) in [
        ("ERROR: [Instagram] AbCdEfGhIj1: Unable to download webpage: The read operation timed out", "NETWORK", JobStatus::Pending, "WARN"),
        ("ERROR: [Instagram] AbCdEfGhIj1: HTTP Error 429: Too Many Requests", "RATE_LIMITED", JobStatus::Pending, "WARN"),
        ("ERROR: [Instagram] AbCdEfGhIj1: An extractor error has occurred", "NO_STREAM_FOUND", JobStatus::RequiresReview, "INFO"),
    ] {
        // The rate limit's cool-down would hold the download for two minutes: its probe is the only run then.
        let r = rig_album_shim("", PHOTO);
        std::fs::write(r.root.join("album-error.txt"), format!("{why}\r\n")).unwrap();
        let id = queue_album(&r);
        if code == "RATE_LIMITED" {
            let photo = || Err(download_failure(PHOTO));
            assert_eq!(classify_pipeline_error(&or_albums_failure(photo(), Some(ErrorCode::RateLimited)).unwrap_err()), ErrorCode::RateLimited);
            assert_eq!(classify_pipeline_error(&or_albums_failure(photo(), Some(ErrorCode::ExtractTimeout)).unwrap_err()), ErrorCode::ExtractTimeout);
            assert_eq!(classify_pipeline_error(&or_albums_failure(photo(), None).unwrap_err()), ErrorCode::NoStreamFound);
            let refused = or_albums_failure(Err(download_failure(FORBIDDEN)), Some(ErrorCode::Network)).unwrap_err();
            assert_eq!(classify_pipeline_error(&refused), ErrorCode::Http403, "only \"no video\" is replaced");
            continue;
        }
        r.run_job(r.lease(id)).await;
        assert_eq!(shim_runs(&r), ["album", "download 1"]);
        let row = r.row(id);
        assert_eq!((row.status, row.error_code.as_deref()), (status, Some(code)), "{:?}", row.error_message);
        assert!(r.events(id, level).iter().any(|t| t.contains("Could not count the videos of the post")), "{:?}", r.all_events(id));
        assert_eq!(r.events(id, "WARN").iter().any(|t| t.contains("may be missing")), level == "WARN");
    }
}

/// P25.2 review: the album could not be read, and its first item is a video: it
/// is delivered, and a warning says that others may be missing.
#[tokio::test]
async fn a_video_first_after_an_unread_album_is_delivered_with_a_warning() {
    let Some(bin) = super::article_videos_tests::tools(false).filter(|b| b.join("bmxtranswrap.exe").is_file()) else {
        eprintln!("WARNING: skipping the unread album delivery test -- no tools in bin/");
        return;
    };
    omni_core::net::refuse_lookups_for_tests();
    let mut r = rig_album_shim("", FORBIDDEN);
    std::fs::write(r.root.join("album-error.txt"), "ERROR: [Instagram] AbCdEfGhIj1: Unable to download webpage: The read operation timed out\r\n").unwrap();
    let scratch = tempfile::tempdir().unwrap();
    std::fs::write(r.root.join("clip.mp4"), super::article_videos_tests::clip(&bin, scratch.path(), 2).await).unwrap();
    std::fs::create_dir_all(r.root.join("watch")).unwrap();
    let tool = |t: &str| bin.join(t);
    let engine = BroadcastEngine::new(
        r.repo.clone(),
        r.root.join("fake-yt-dlp.cmd"),
        tool("ffmpeg.exe"),
        tool("ffprobe.exe"),
        tool("bmxtranswrap.exe"),
        r.root.join("temp"),
        r.root.join("watch"),
    );
    r.engine = Arc::new(engine.with_pacing(1, 0));
    let id = queue_album(&r);
    assert_eq!(id, 1, "the shim writes job 1's file");
    r.run_job(r.lease(id)).await;
    assert_eq!(shim_runs(&r), ["album", "download 1"]);
    assert_eq!(r.row(id).status, JobStatus::Completed, "{:?}", r.all_events(id));
    assert_eq!(std::fs::read_dir(r.root.join("watch")).unwrap().count(), 1);
    assert!(r.events(id, "WARN").iter().any(|t| t.contains("(NETWORK)") && t.contains("may be missing")), "{:?}", r.all_events(id));
}

/// P25.2 review: yt-dlp's page scan names an article's album, alone or as the
/// first of several: the job downloads the album's first video and queues none
/// of the album's others.
#[tokio::test]
async fn an_album_the_page_scan_names_gives_its_first_video() {
    omni_core::net::refuse_lookups_for_tests();
    let other = "https://www.instagram.com/reel/ZyXwVuTsRq1/";
    for videos in [vec![ALBUM.to_string()], vec![ALBUM.to_string(), other.to_string()]] {
        let r = rig_album_shim("1|NA|-\r\n2|vp09.00.21.08|F\r\n3|avc1.64001f|F", FORBIDDEN);
        let id = r.queue(1);
        let mut job = r.lease(id);
        let page = job.url.clone();
        let scan = omni_broadcast::downloader::PageScan { videos: videos.clone(), ..Default::default() };
        let cancel = CancellationToken::new();
        let a = ytdlp_attempt(&r.repo, &r.engine, OWNER, &mut job, &cancel, &page, &[], scan, None, None, &[], &Default::default()).await.unwrap().unwrap();
        assert_eq!(shim_runs(&r).last().map(String::as_str), Some("download 2"), "{videos:?}");
        assert!(a.album_read);
        assert_eq!((job.url.as_str(), a.page_referer.as_deref()), (format!("{ALBUM}#omni-item=2").as_str(), Some(page.as_str())));
        assert!(!r.repo.get_all_jobs().unwrap().iter().any(|j| j.url.contains("omni-item")), "an item of the album was queued");
        assert!(r.events(id, "INFO").iter().any(|t| t.contains("the other 1 are not queued")), "{:?}", r.all_events(id));
    }
}

/// Queues an article whose page scan names one video, the post `ALBUM`.
fn queue_article_of_album(r: &Rig) -> i64 {
    let id = r.queue(1);
    let page = r.row(id).url;
    let scan = serde_json::json!({ "_type": "playlist", "extractor": "example", "webpage_url": page, "entries": [{ "url": ALBUM }] });
    std::fs::write(r.root.join("page.json"), scan.to_string()).unwrap();
    id
}

/// P25.2 review KEY: an article that only embeds an album is no post: when the
/// album gives no video (photos only, or its download is refused), the article
/// is still opened in the browser, whose own player may be there.
#[tokio::test]
async fn an_article_whose_album_gives_no_video_is_still_opened_in_the_browser() {
    omni_core::net::refuse_lookups_for_tests();
    let mut wrong = Vec::new();
    for (album, error, said) in [
        ("1|NA|-\r\n2|NA|-", PHOTO, "The post holds 2 items and no video"),
        ("1|NA|-\r\n2|vp09.00.21.08|F\r\n3|avc1.64001f|F", FORBIDDEN, "The first video of the post is item 2 of 3"),
    ] {
        let r = rig_album_shim(album, error);
        let id = queue_article_of_album(&r);
        let texts = run_catching_a_sniff(&r, id).await;
        assert!(texts.iter().any(|t| t.contains(said)), "the album was not read: {texts:?}");
        assert_eq!(shim_runs(&r).len(), 2, "the album, then one download: {:?}", shim_runs(&r));
        if !texts.iter().any(|t| t.contains("sniffing the page")) {
            wrong.push(said);
        }
        assert_eq!(r.repo.get_all_jobs().unwrap().len(), 1);
    }
    assert!(wrong.is_empty(), "never opened in the browser: {wrong:?}");
}

/// P25.2 review KEY: an article's album that is rate limited, its first item a
/// photo: the article is opened in the browser now, not left waiting for the post.
#[tokio::test]
async fn an_article_whose_album_is_rate_limited_is_still_opened_in_the_browser() {
    omni_core::net::refuse_lookups_for_tests();
    let r = rig_album_shim("", PHOTO);
    std::fs::write(r.root.join("album-error.txt"), "ERROR: [Instagram] AbCdEfGhIj1: HTTP Error 429: Too Many Requests\r\n").unwrap();
    let id = queue_article_of_album(&r);
    let texts = run_catching_a_sniff(&r, id).await;
    assert!(texts.iter().any(|t| t.contains("Could not count the videos of the post (RATE_LIMITED)")), "{texts:?}");
    assert_eq!(shim_runs(&r), ["album", "download 1"]);
    assert_ne!(r.row(id).error_code.as_deref(), Some("RATE_LIMITED"), "{texts:?}");
    assert!(texts.iter().any(|t| t.contains("sniffing the page")), "{texts:?}");
}

/// An article on a local site whose main video is the post `ALBUM`, photo first,
/// then two videos; a download fails with `download_error`.
async fn rig_article_with_album(download_error: &str) -> (Rig, i64) {
    let text = "Εφευρεμένο κείμενο για μια εφευρεμένη γιορτή σε ένα εφευρεμένο χωριό. ".repeat(5);
    let page = format!("<!doctype html><html><head><meta charset=\"utf-8\"><title>Δοκιμή</title></head><body><main><article><h1>Τίτλος</h1><p>{text}</p><blockquote class=\"instagram-media\" data-instgrm-permalink=\"{ALBUM}/\"><p>Post</p></blockquote></article></main></body></html>");
    let port = super::article_videos_tests::site(vec![("/nea/giorti/", page.into_bytes())]).await;
    let r = rig_album_shim("1|NA|-\r\n2|vp09.00.21.08|F\r\n3|avc1.64001f|F", download_error);
    omni_browser::adblock::UnifiedAdBlocker::init(r.root.join("adblock"));
    let id = r
        .repo
        .enqueue(&NewJob::new(format!("http://127.0.0.1:{port}/nea/giorti/"), "1_ANNA_TEST", "ANNA"), omni_core::repository::DEFAULT_DEDUP_WINDOW_HOURS)
        .unwrap()
        .job_id();
    (r, id)
}

/// `run_job` on such an article, with the local site allowed.
async fn run_article(r: &Rig, id: i64, mode: RepairMode) {
    let mut ctx = r.ctx();
    ctx.cfg.egress_allow = super::article_videos_tests::loopback();
    ctx.cfg.mode = mode;
    let health = HealthState::new();
    let canary = Arc::new(canary::CanaryEnv::new(r.repo.clone(), health.clone(), r.root.join("bin"), "stable".into()));
    run_job(&r.repo, &r.engine, OWNER, r.lease(id), CancellationToken::new(), &r.root.join("evidence"), &ctx, &health, &canary).await.unwrap();
}

/// P25.2 review KEY: an article whose main video, found by the browser, is an
/// album that starts with a photo: the job downloads the album's first video.
#[tokio::test]
async fn an_articles_main_album_gives_its_first_video() {
    if super::article_videos_tests::tools(true).is_none() {
        return;
    }
    omni_core::net::refuse_lookups_for_tests();
    let (r, id) = rig_article_with_album(FORBIDDEN).await;
    run_article(&r, id, RepairMode::Off).await;
    assert_eq!(shim_runs(&r), ["album", "download 2"], "{:?}", r.all_events(id));
    assert_eq!(r.repo.get_all_jobs().unwrap().len(), 1);
    assert!(r.events(id, "INFO").iter().any(|t| t.contains("the other 1 are not queued")), "{:?}", r.all_events(id));
}

/// P25.2 review KEY: the browser found the article's album and its download gave
/// no video: the article still reaches the repair ladder.
#[tokio::test]
async fn an_article_whose_album_failed_still_reaches_the_repair_ladder() {
    if super::article_videos_tests::tools(true).is_none() {
        return;
    }
    omni_core::net::refuse_lookups_for_tests();
    let (r, id) = rig_article_with_album(PHOTO).await;
    run_article(&r, id, RepairMode::Hold).await;
    assert_eq!(shim_runs(&r)[..2], ["album", "download 2"], "{:?}", r.all_events(id));
    assert!(r.repo.latest_attempt(id).unwrap().is_some(), "no repair was tried: {:?}", r.all_events(id));
}

/// P25.2 review: the title of a photo-first album goes to the row's own link; a
/// row that holds another link keeps none.
#[test]
fn an_albums_title_is_kept_though_its_first_video_has_a_place() {
    for (row, kept) in [(ALBUM_SENT, true), ("https://news.example/story-1", false)] {
        let r = rig();
        let id = r.repo.enqueue(&NewJob::new(row, "1_ANNA_TEST", "ANNA"), 24).unwrap().job_id();
        let said = omni_broadcast::downloader::LinkInfo { uploader: Some("Example Desk".into()), description: Some("Μια εφευρεμένη γιορτή".into()), ..Default::default() };
        source_words_note(r.repo.clone())(id, &format!("{ALBUM}#omni-item=3"), said);
        assert_eq!(r.row(id).source_title.is_some(), kept, "{row}");
    }
}

/// P25.2: photos only: one job, which ends as a post without a video and never
/// opens the post in the browser.
#[tokio::test]
async fn an_album_of_photos_ends_without_a_video() {
    omni_core::net::refuse_lookups_for_tests();
    let r = rig_album_shim("1|NA|-\r\n2|NA|-\r\n3|NA|-", "ERROR: [Instagram] AbCdEfGhIj1: No video formats found!; please report this issue on  https://github.com/yt-dlp/yt-dlp/issues?q=");
    let id = queue_album(&r);
    let texts = run_catching_a_sniff(&r, id).await;
    assert_eq!(shim_runs(&r), ["album", "download 1"]);
    assert!(texts.iter().any(|t| t == "The post holds 3 items and no video"), "{texts:?}");
    assert!(!texts.iter().any(|t| t.contains("sniffing the page")), "{texts:?}");
    let row = r.row(id);
    assert_eq!((row.status, row.error_code.as_deref()), (JobStatus::RequiresReview, Some("NO_STREAM_FOUND")));
    assert_eq!(r.repo.get_all_jobs().unwrap().len(), 1);
}

/// P25.2: a link sent as a reel is one video: no extra request for it.
#[tokio::test]
async fn a_reel_is_not_asked_for_an_album() {
    omni_core::net::refuse_lookups_for_tests();
    let r = rig_album_shim("1|NA|-\r\n2|vp09.00.21.08|F", "ERROR: [Instagram] AbCdEfGhIj1: Requested format is not available");
    let id = r
        .repo
        .enqueue(&NewJob::new("https://www.instagram.com/reel/AbCdEfGhIj1/", "1_ANNA_TEST", "ANNA"), omni_core::repository::DEFAULT_DEDUP_WINDOW_HOURS)
        .unwrap()
        .job_id();
    r.run_job(r.lease(id)).await;
    assert_eq!(shim_runs(&r), ["download 1"]);
}

/// P25.2: an article's album as a sibling job downloads the album's first video,
/// queues nothing more and says how many it left.
#[tokio::test]
async fn an_articles_album_takes_its_first_video_and_queues_nothing() {
    omni_core::net::refuse_lookups_for_tests();
    let r = rig_album_shim("1|NA|-\r\n2|vp09.00.21.08|F\r\n3|NA|-\r\n4|avc1.64001f|F\r\n5|avc1.64001f|F", "ERROR: [Instagram] AbCdEfGhIj1: Requested format is not available");
    let article = r.queue(1);
    r.sql("UPDATE queue SET status = 'COMPLETED' WHERE id = ?1", rusqlite::params![article]);
    let mut new = NewJob::new(ALBUM, "1B_ANNA_TEST", "ANNA");
    new.index_str = "1B".into();
    new.parent_job_id = Some(article);
    let id = r.repo.enqueue(&new, omni_core::repository::DEFAULT_DEDUP_WINDOW_HOURS).unwrap().job_id();
    r.run_job(r.lease(id)).await;
    assert_eq!(shim_runs(&r), ["album", "download 2"]);
    assert_eq!((r.repo.get_all_jobs().unwrap().len(), r.row(id).index_str.as_str()), (2, "1B"));
    let texts = r.events(id, "INFO");
    assert!(texts.iter().any(|t| t.contains("The post holds 3 videos") && t.contains("the other 2 are not queued")), "{texts:?}");
}

/// P25.2: an album in an article is a candidate when any of its items is a
/// video, though its first is a photo; one of photos only is not. Its answer is
/// asked for once in an attempt.
#[tokio::test]
async fn an_embedded_album_counts_when_any_item_is_a_video() {
    omni_core::net::refuse_lookups_for_tests();
    use omni_broadcast::downloader::{Probe, ProbeCache};
    for (album, kept, state) in [
        ("1|NA|-\r\n2|vp09.00.21.08|F", true, Probe::Unknown),
        ("1|NA|-\r\n2|NA|-", false, Probe::Dead(ErrorCode::NoStreamFound)),
        // Not known: nothing is proven.
        ("x", true, Probe::Unknown),
        // yt-dlp says it itself of a post that is one photo.
        ("no video", false, Probe::Dead(ErrorCode::NoStreamFound)),
    ] {
        let r = rig_album_shim(album, FORBIDDEN);
        if album == "no video" {
            std::fs::write(r.root.join("album-error.txt"), "ERROR: [Instagram] AbCdEfGhIj1: There is no video in this post\r\n").unwrap();
        }
        let id = r.queue(1);
        let probes = ProbeCache::new();
        let left = without_videoless_posts(&r.repo, &r.engine, &probes, id, &[ALBUM.to_string()], &CancellationToken::new()).await;
        assert_eq!(!left.is_empty(), kept, "{album:?}");
        assert_eq!(r.engine.probe_candidate(&probes, id, ALBUM, None, None, None).await, state, "{album:?}");
        let albums = shim_runs(&r).iter().filter(|l| *l == "album").count();
        assert_eq!(albums, if matches!(album, "x" | "no video") { 2 } else { 1 }, "{album:?}");
    }
}

/// P25.2: a cancel while the album is asked about stops there; a job that is no
/// longer ours queues nothing. Neither writes to the job.
#[tokio::test]
async fn an_album_of_a_cancelled_or_lost_job_queues_nothing() {
    omni_core::net::refuse_lookups_for_tests();
    for (owner, cancelled) in [(OWNER, true), ("host:9:9", false)] {
        let r = rig_album_shim("1|NA|-\r\n2|vp09.00.21.08|F\r\n3|vp09.00.21.08|F", FORBIDDEN);
        let id = queue_album(&r);
        let mut job = r.lease(id);
        let before = r.events(id, "INFO");
        let cancel = CancellationToken::new();
        if cancelled {
            cancel.cancel();
        }
        let probes = omni_broadcast::downloader::ProbeCache::new();
        let got = take_album_videos(&r.repo, &r.engine, &probes, owner, &mut job, ALBUM, Some(&[]), &cancel).await;
        assert_eq!((got, job.url.as_str()), (None, ALBUM_SENT), "{owner}");
        assert_eq!(r.repo.get_all_jobs().unwrap().len(), 1, "{owner}");
        assert_eq!((r.row(id).index_str.as_str(), r.events(id, "INFO")), ("1", before), "{owner}");
        assert!(r.events(id, "WARN").is_empty(), "{owner}");
    }
}

/// The world of a Facebook post's job (P25.3): what its page says, one answer per
/// read (the last again); anything else the repair ladder would ask for panics.
struct FacebookEnv {
    says: Vec<omni_browser::facebook::PostRead>,
    reads: std::sync::atomic::AtomicUsize,
    /// Runs while the page is read.
    meanwhile: Box<dyn Fn() + Send + Sync>,
}

#[async_trait::async_trait]
impl repair::Env for FacebookEnv {
    async fn facebook_post(&self, _: &str) -> omni_browser::facebook::PostRead {
        let n = self.reads.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        (self.meanwhile)();
        self.says[n.min(self.says.len() - 1)].clone()
    }
    async fn diagnose(&self, _: &str, _: u64) -> Option<omni_browser::PageSnapshot> {
        panic!("the page was opened again")
    }
    fn fetcher(&self) -> &dyn omni_browser::recipe::Fetcher {
        panic!("the ladder asked for the fetcher")
    }
    fn prober(&self) -> &dyn omni_broadcast::repair_gate::Prober {
        panic!("the ladder asked for the prober")
    }
    fn resolver(&self) -> &dyn omni_broadcast::repair_gate::Resolver {
        panic!("the ladder asked for the resolver")
    }
    fn is_ad(&self, _: &str) -> bool {
        panic!("the ladder checked an ad")
    }
    async fn host_is_public(&self, _: &str, _: u16) -> bool {
        true
    }
    async fn download(
        &self,
        _: Job,
        _: &str,
        _: Option<String>,
        _: &CancellationToken,
        _: omni_broadcast::pipeline::DeliveryMode,
    ) -> Result<omni_broadcast::pipeline::RunOutcome> {
        panic!("the ladder downloaded")
    }
}

const FB_POST: &str = "https://www.facebook.com/groups/100200300/permalink/400500600/";

fn fb_watch(n: u32) -> String {
    format!("https://www.facebook.com/watch?v={n}")
}

fn fb_album(videos: &[u32], items: u32, unseen: u32) -> omni_browser::facebook::PostRead {
    omni_browser::facebook::PostRead::Album { videos: videos.iter().map(|n| fb_watch(*n)).collect(), items, unseen }
}

/// A rig whose yt-dlp fails every download with `error` and writes what it was asked for.
fn rig_facebook(error: &str) -> Rig {
    let r = rig_x_shim("", error);
    let path = |name: &str| r.root.join(name).display().to_string();
    let shim = format!(
        "@echo off\r\nset \"kind=download\"\r\n:next\r\nif \"%~1\"==\"\" goto go\r\nif \"%~1\"==\"--simulate\" set \"kind=probe\"\r\n\
         if \"%~1\"==\"--flat-playlist\" set \"kind=page\"\r\nset \"last=%~1\"\r\nshift\r\ngoto next\r\n\
         :go\r\n>>\"{runs}\" echo %kind% %last%\r\ntype \"{err}\" 1>&2\r\nexit /b 1\r\n",
        runs = path("runs.txt"),
        err = path("stderr.txt"),
    );
    std::fs::write(r.root.join("fake-yt-dlp.cmd"), shim).unwrap();
    r
}

fn queue_link(r: &Rig, url: &str, parent: Option<i64>) -> i64 {
    let mut new = NewJob::new(url, "1_ANNA_TEST", "ANNA");
    new.keyword = "TEST".into();
    new.parent_job_id = parent;
    r.repo.enqueue(&new, omni_core::repository::DEFAULT_DEDUP_WINDOW_HOURS).unwrap().job_id()
}

/// Runs job `id` with repair on, on a task of its own ([`run_catching_a_sniff`]);
/// how often the post was read, and the job's history.
async fn run_facebook_with(
    r: &Rig,
    id: i64,
    says: &[omni_browser::facebook::PostRead],
    cancel: CancellationToken,
    meanwhile: Box<dyn Fn() + Send + Sync>,
) -> (usize, Vec<String>) {
    let env = Arc::new(FacebookEnv { says: says.to_vec(), reads: Default::default(), meanwhile });
    let mut ctx = r.ctx();
    ctx.cfg.mode = RepairMode::Hold;
    ctx.env = env.clone();
    let (job, repo, engine, root) = (r.lease(id), r.repo.clone(), r.engine.clone(), r.root.clone());
    let run = tokio::spawn(async move {
        let health = HealthState::new();
        let canary = Arc::new(canary::CanaryEnv::new(repo.clone(), health.clone(), root.join("bin"), "stable".into()));
        let _ = run_job(&repo, &engine, OWNER, job, cancel, &root.join("evidence"), &ctx, &health, &canary).await;
    });
    let _ = run.await;
    (env.reads.load(std::sync::atomic::Ordering::SeqCst), r.all_events(id))
}

async fn run_facebook(r: &Rig, id: i64, says: &[omni_browser::facebook::PostRead]) -> (usize, Vec<String>) {
    run_facebook_with(r, id, says, CancellationToken::new(), Box::new(|| ())).await
}

/// The jobs that are not `id`: index and link.
fn other_jobs(r: &Rig, id: i64) -> Vec<(String, String)> {
    let mut jobs: Vec<Job> = r.repo.get_all_jobs().unwrap().into_iter().filter(|j| j.id != id).collect();
    jobs.sort_by_key(|j| j.id);
    jobs.into_iter().map(|j| (j.index_str, j.url)).collect()
}

/// P25.3 KEY: photo, video, photo, video is two jobs; the first downloads the first
/// video from its watch address, though its row keeps the sent link. A retry makes
/// no second copy of the other, whatever became of it, and takes none of the
/// children as its own video. Its refused download (403) opens no browser and no ladder.
#[tokio::test]
async fn a_facebook_album_is_one_job_for_each_video() {
    omni_core::net::refuse_lookups_for_tests();
    assert!(!ErrorCode::Http403.should_sniff(FB_POST));
    let r = rig_facebook(FORBIDDEN);
    let id = queue_link(&r, FB_POST, None);
    let quiet = |texts: &[String]| {
        assert!(!texts.iter().any(|t| t.contains("sniffing the page")), "{texts:?}");
        assert!(r.repo.latest_attempt(id).unwrap().is_none(), "a repair was opened");
    };
    let (reads, texts) = run_facebook(&r, id, &[fb_album(&[11, 22], 4, 0)]).await;
    assert_eq!(reads, 1);
    assert!(texts.iter().any(|t| t == "The post holds 2 photos and 2 videos; this job downloads the first video"), "{texts:?}");
    assert_eq!(shim_runs(&r), [format!("download {}", fb_watch(11))]);
    let row = r.row(id);
    assert_eq!((row.url.as_str(), row.index_str.as_str(), row.error_code.as_deref()), (FB_POST, "1A", Some("HTTP_403")), "{texts:?}");
    assert_eq!(other_jobs(&r, id), [("1B".to_string(), fb_watch(22))]);
    quiet(&texts);

    let child = r.repo.get_all_jobs().unwrap().into_iter().find(|j| j.id != id).unwrap();
    assert_eq!(child.parent_job_id, Some(id));
    // In review and older than the dedup window: only the job's own children tell.
    for (state, queued_at) in [("PENDING", None), ("REQUIRES_REVIEW", Some("2020-01-01T00:00:00Z"))] {
        r.sql("UPDATE queue SET status = ?1, created_at = COALESCE(?2, created_at) WHERE id = ?3", rusqlite::params![state, queued_at, child.id]);
        run_again(&r, id);
        let (_, texts) = run_facebook(&r, id, &[fb_album(&[11, 22], 4, 0)]).await;
        assert_eq!(shim_runs(&r).last(), Some(&format!("download {}", fb_watch(11))), "{state}");
        assert_eq!(other_jobs(&r, id).len(), 1, "{state}: a second copy");
        quiet(&texts);
    }
    // The first video is gone from the post: what is left is the child's.
    let runs = shim_runs(&r).len();
    run_again(&r, id);
    let (_, texts) = run_facebook(&r, id, &[fb_album(&[22], 3, 0)]).await;
    assert_eq!((shim_runs(&r).len(), other_jobs(&r, id).len()), (runs, 1), "the child's video was taken: {texts:?}");
    assert_eq!(r.row(id).error_code.as_deref(), Some("NO_STREAM_FOUND"));
    quiet(&texts);
}

/// P25.3 KEY: with a child queued the post is known to be an album: while its page
/// cannot be read the job is tried again, and yt-dlp is never asked for the post. The
/// same when the page shows the child's video and something that could not be looked at.
#[tokio::test]
async fn an_unreadable_facebook_album_with_children_is_tried_again() {
    omni_core::net::refuse_lookups_for_tests();
    use omni_browser::facebook::PostRead;
    for (says, reads) in [(PostRead::Unknown, 2), (fb_album(&[22], 4, 1), 1), (fb_album(&[], 4, 1), 1)] {
        let r = rig_facebook(FORBIDDEN);
        let id = queue_link(&r, FB_POST, None);
        queue_link(&r, &fb_watch(22), Some(id));
        let (n, texts) = run_facebook(&r, id, std::slice::from_ref(&says)).await;
        assert_eq!((n, shim_runs(&r)), (reads, Vec::new()), "{texts:?}");
        let row = r.row(id);
        assert_eq!((row.status, row.error_code.as_deref()), (JobStatus::Pending, Some("NETWORK")), "{texts:?}");
        assert!(!texts.iter().any(|t| t.contains("sniffing the page")), "{texts:?}");
        assert_eq!(r.repo.get_all_jobs().unwrap().len(), 2);
    }
}

/// P25.3 KEY: photos only: the job ends without a video, and neither yt-dlp nor the browser is started.
#[tokio::test]
async fn a_facebook_album_of_photos_ends_without_a_video() {
    omni_core::net::refuse_lookups_for_tests();
    let r = rig_facebook(FORBIDDEN);
    let id = queue_link(&r, FB_POST, None);
    let (_, texts) = run_facebook(&r, id, &[fb_album(&[], 5, 0)]).await;
    assert!(texts.iter().any(|t| t == "The post holds 5 photos and no video"), "{texts:?}");
    assert!(shim_runs(&r).is_empty(), "{:?}", shim_runs(&r));
    assert!(!texts.iter().any(|t| t.contains("sniffing the page")), "{texts:?}");
    let row = r.row(id);
    assert_eq!((row.status, row.error_code.as_deref()), (JobStatus::RequiresReview, Some("NO_STREAM_FOUND")));
}

/// P25.3: a post that is no album, that could not be read twice, or whose album shows
/// no video but an item nobody could look at, is yt-dlp's, as sent. One that could be
/// read the second time is an album.
#[tokio::test]
async fn a_facebook_post_that_is_no_known_album_goes_to_yt_dlp() {
    omni_core::net::refuse_lookups_for_tests();
    use omni_browser::facebook::PostRead::{Other, Unknown};
    for (says, reads, asked, said) in [
        (vec![Other], 1, FB_POST.to_string(), None),
        (vec![Unknown], 2, FB_POST.to_string(), Some("The page of the post could not be read; trying yt-dlp")),
        (vec![fb_album(&[], 6, 2)], 1, FB_POST.to_string(), Some("2 of the 6 items of the post could not be looked at, and may hold a video")),
        (vec![Unknown, fb_album(&[11], 3, 1)], 2, fb_watch(11), Some("1 of the 3 items of the post could not be looked at, and may hold a video")),
    ] {
        let r = rig_facebook("ERROR: [facebook] 400500600: No video formats found!");
        let id = queue_link(&r, FB_POST, None);
        let (n, texts) = run_facebook(&r, id, &says).await;
        assert_eq!((n, shim_runs(&r)), (reads, vec![format!("download {asked}")]), "{says:?}: {texts:?}");
        assert!(said.is_none_or(|s| texts.iter().any(|t| t == s)), "{says:?}: {texts:?}");
        assert!(!texts.iter().any(|t| t.contains("and no video")), "{says:?}: {texts:?}");
        assert_eq!(r.repo.get_all_jobs().unwrap().len(), 1);
    }
}

/// P25.3: cancelled, or no longer ours, while the page is read: nothing is queued,
/// written or downloaded.
#[tokio::test]
async fn a_facebook_album_of_a_cancelled_or_lost_job_queues_nothing() {
    omni_core::net::refuse_lookups_for_tests();
    for lost in [false, true] {
        let r = rig_facebook(FORBIDDEN);
        let id = queue_link(&r, FB_POST, None);
        let cancel = CancellationToken::new();
        let (token, db) = (cancel.clone(), r.root.join("omni.db"));
        let written = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let (count, repo) = (written.clone(), r.repo.clone());
        let meanwhile = Box::new(move || {
            if lost {
                rusqlite::Connection::open(&db).unwrap().execute("UPDATE queue SET lease_owner = 'host:2:2' WHERE id = ?1", [id]).unwrap();
            } else {
                token.cancel();
            }
            count.store(repo.get_job_events(id, 500).unwrap().len(), std::sync::atomic::Ordering::SeqCst);
        });
        let (reads, texts) = run_facebook_with(&r, id, &[fb_album(&[11, 22], 4, 0)], cancel, meanwhile).await;
        assert_eq!(reads, 1);
        assert_eq!(texts.len(), written.load(std::sync::atomic::Ordering::SeqCst), "written after the job was gone: {texts:?}");
        assert_eq!((r.repo.get_all_jobs().unwrap().len(), shim_runs(&r).len()), (1, 0));
        assert_eq!((r.row(id).index_str.as_str(), r.row(id).error_code), ("1", None));
    }
}

/// P25.3 KEY: a link to one video, and an article's child (a post, or a video of an
/// album), are never read as a post.
#[tokio::test]
async fn only_a_facebook_post_that_was_sent_is_read_for_its_album() {
    omni_core::net::refuse_lookups_for_tests();
    for (url, child) in [
        ("https://www.facebook.com/watch?v=11", false),
        ("https://www.facebook.com/reel/11", false),
        ("https://www.facebook.com/share/v/AbC12/", false),
        ("https://www.facebook.com/watch?v=11", true),
        (FB_POST, true),
    ] {
        let r = rig_facebook("ERROR: [facebook] 11: No video formats found!");
        let parent = child.then(|| r.queue(1));
        if parent.is_some() {
            r.sql("UPDATE queue SET status = 'COMPLETED' WHERE id = ?1", rusqlite::params![parent]);
        }
        let id = queue_link(&r, url, parent);
        let (reads, texts) = run_facebook(&r, id, &[fb_album(&[33, 44], 4, 0)]).await;
        assert_eq!((reads, shim_runs(&r)), (0, vec![format!("download {url}")]), "{url} {child}: {texts:?}");
    }
}

/// Only job `id` can be leased now.
fn only(r: &Rig, id: i64) {
    r.sql("UPDATE queue SET not_before = '2099-01-01T00:00:00.000Z' WHERE id <> ?1", [id]);
}

/// Job `id` ended with `status`, now.
fn ended(r: &Rig, id: i64, status: &str) {
    let now = omni_core::timestamps::now_string();
    r.sql("UPDATE queue SET status = ?1, completed_at = ?2, updated_at = ?2, lease_owner = NULL WHERE id = ?3", rusqlite::params![status, now, id]);
}

/// P25.3 KEY: the journalist sent the first video by its own link too. The post's job
/// takes the next one, whether the other job waits, runs or has delivered; and
/// when the post came first, the link gets no job.
#[tokio::test]
async fn a_video_sent_by_its_own_link_is_not_made_again_by_the_post() {
    omni_core::net::refuse_lookups_for_tests();
    for state in ["PENDING", "RUNNING", "COMPLETED"] {
        let r = rig_facebook(FORBIDDEN);
        let direct = queue_link(&r, &fb_watch(11), None);
        ended(&r, direct, state);
        let id = queue_link(&r, FB_POST, None);
        only(&r, id);
        let (_, texts) = run_facebook(&r, id, &[fb_album(&[11, 22], 4, 0)]).await;
        assert_eq!(shim_runs(&r), [format!("download {}", fb_watch(22))], "{state}: {texts:?}");
        assert_eq!(other_jobs(&r, id), [("1".to_string(), fb_watch(11))], "{state}: {texts:?}");
        assert!(texts.contains(&format!("Video 1 of the post is already job #{direct}")), "{state}: {texts:?}");
        assert_eq!(r.row(id).url, FB_POST);
    }

    let r = rig_facebook(FORBIDDEN);
    let id = queue_link(&r, FB_POST, None);
    run_facebook(&r, id, &[fb_album(&[11, 22], 4, 0)]).await;
    assert_eq!(queue_link(&r, &fb_watch(11), None), id, "a second job for the post's own video");
    assert_eq!(r.repo.get_all_jobs().unwrap().len(), 2);
}

/// P25.3 KEY: one post sent in two forms of its link: each video is made once, and the
/// second job says whose they are.
#[tokio::test]
async fn one_post_in_two_link_forms_makes_each_video_once() {
    omni_core::net::refuse_lookups_for_tests();
    let r = rig_facebook(FORBIDDEN);
    let first = queue_link(&r, FB_POST, None);
    let second = queue_link(&r, "https://www.facebook.com/groups/100200300/posts/400500600/", None);
    assert_ne!(first, second);
    run_facebook(&r, first, &[fb_album(&[11, 22], 4, 0)]).await;
    let child = r.repo.get_all_jobs().unwrap().into_iter().find(|j| j.parent_job_id == Some(first)).unwrap().id;
    only(&r, second);
    let (_, texts) = run_facebook(&r, second, &[fb_album(&[11, 22], 4, 0)]).await;
    assert_eq!(shim_runs(&r), [format!("download {}", fb_watch(11))], "{texts:?}");
    assert_eq!(r.repo.get_all_jobs().unwrap().len(), 3);
    let row = r.row(second);
    assert_eq!((row.status, row.error_code.as_deref()), (JobStatus::RequiresReview, Some("NO_STREAM_FOUND")), "{texts:?}");
    let line = format!("No video of the post is left for this job: video 1 is job #{first}, video 2 is job #{child}");
    assert!(texts.contains(&line), "{texts:?}");
}

/// P25.3 KEY: the post's job ended in review, somebody had its video made by hand, and
/// MCR tries the post again: the video is not made a second time.
#[tokio::test]
async fn a_retried_post_does_not_make_the_video_delivered_by_hand() {
    omni_core::net::refuse_lookups_for_tests();
    let r = rig_facebook(FORBIDDEN);
    let id = queue_link(&r, FB_POST, None);
    run_facebook(&r, id, &[fb_album(&[11, 22], 4, 0)]).await;
    ended(&r, id, "REQUIRES_REVIEW");
    let by_hand = queue_link(&r, &fb_watch(11), None);
    assert_ne!(by_hand, id, "a job in review keeps nobody from the video");
    ended(&r, by_hand, "COMPLETED");
    assert!(r.repo.retry_job(id, None).unwrap());
    let runs = shim_runs(&r).len();
    let (_, texts) = run_facebook(&r, id, &[fb_album(&[11, 22], 4, 0)]).await;
    assert_eq!((shim_runs(&r).len(), r.repo.get_all_jobs().unwrap().len()), (runs, 3), "made again: {texts:?}");
    assert_eq!(r.row(id).error_code.as_deref(), Some("NO_STREAM_FOUND"), "{texts:?}");
    assert!(texts.contains(&format!("Video 1 of the post is already job #{by_hand}")), "{texts:?}");
}

/// P25.3: a retry keeps the video it had, though the post now names another first that
/// nobody has any more; that one becomes its child.
#[tokio::test]
async fn a_retried_post_keeps_its_own_video() {
    omni_core::net::refuse_lookups_for_tests();
    let r = rig_facebook(FORBIDDEN);
    let direct = queue_link(&r, &fb_watch(22), None);
    let id = queue_link(&r, FB_POST, None);
    only(&r, id);
    run_facebook(&r, id, &[fb_album(&[11, 22], 4, 0)]).await;
    ended(&r, direct, "REQUIRES_REVIEW");
    run_again(&r, id);
    let (_, texts) = run_facebook(&r, id, &[fb_album(&[22, 11], 4, 0)]).await;
    assert_eq!(shim_runs(&r), vec![format!("download {}", fb_watch(11)); 2], "{texts:?}");
    assert_eq!(other_jobs(&r, id), [("1".to_string(), fb_watch(22)), ("1B".to_string(), fb_watch(22))], "{texts:?}");
}

/// P25.3: a video the first attempt could not see does not get the name of a child.
#[tokio::test]
async fn a_video_seen_later_gets_a_name_of_its_own() {
    omni_core::net::refuse_lookups_for_tests();
    let r = rig_facebook(FORBIDDEN);
    let id = queue_link(&r, FB_POST, None);
    run_facebook(&r, id, &[fb_album(&[11, 33], 4, 1)]).await;
    run_again(&r, id);
    let (_, texts) = run_facebook(&r, id, &[fb_album(&[11, 22, 33, 44], 5, 0)]).await;
    let want = [("1B", 33), ("1C", 22), ("1D", 44)].map(|(i, n)| (i.to_string(), fb_watch(n)));
    assert_eq!(other_jobs(&r, id), want, "{texts:?}");
}

/// P25.3 KEY: the daemon stopped after the job took its video and before the others were
/// queued: the next run takes the same one, not the post's first, and queues the rest.
#[tokio::test]
async fn a_stop_between_the_claim_and_the_queueing_loses_and_doubles_nothing() {
    omni_core::net::refuse_lookups_for_tests();
    let r = rig_facebook(FORBIDDEN);
    let id = queue_link(&r, FB_POST, None);
    r.lease(id);
    let hours = omni_core::repository::DEFAULT_DEDUP_WINDOW_HOURS;
    assert_eq!(r.repo.claim_own_video(id, OWNER, &fb_watch(22), hours).unwrap(), omni_core::repository::Claim::Taken);
    r.sql("UPDATE queue SET lease_expires_at = '2020-01-01T00:00:00.000Z' WHERE id = ?1", [id]);
    r.repo.reap_expired_leases().unwrap();
    assert_eq!(r.row(id).status, JobStatus::Pending);
    let (_, texts) = run_facebook(&r, id, &[fb_album(&[11, 22, 33], 3, 0)]).await;
    assert_eq!(shim_runs(&r), [format!("download {}", fb_watch(22))], "{texts:?}");
    assert_eq!(other_jobs(&r, id), [("1B".to_string(), fb_watch(11)), ("1C".to_string(), fb_watch(33))], "{texts:?}");
    assert_eq!(r.repo.own_video(id).unwrap(), Some(fb_watch(22)));
}

/// P25.3: the journalist asked for the first video only, and another job has it: the
/// second is not made instead.
#[tokio::test]
async fn a_post_asked_for_one_video_gives_no_other() {
    omni_core::net::refuse_lookups_for_tests();
    let r = rig_facebook(FORBIDDEN);
    let direct = queue_link(&r, &fb_watch(11), None);
    let id = queue_link(&r, FB_POST, None);
    r.sql("UPDATE queue SET max_videos = 1 WHERE id = ?1", [id]);
    only(&r, id);
    let (_, texts) = run_facebook(&r, id, &[fb_album(&[11, 22], 4, 0)]).await;
    assert_eq!((shim_runs(&r).len(), r.repo.get_all_jobs().unwrap().len()), (0, 2), "{texts:?}");
    let line = format!("No video of the post is left for this job: video 1 is job #{direct}; its videos after number 1 are not taken");
    assert!(texts.contains(&line), "{texts:?}");
}

/// P25.3 KEY: a post known to be an album is never handed to yt-dlp as sent: not when it
/// no longer reads as one, and not when others have the videos it shows and an item could not be looked at.
#[tokio::test]
async fn a_known_album_is_never_guessed_at() {
    omni_core::net::refuse_lookups_for_tests();
    use omni_browser::facebook::PostRead;
    for (says, child, code) in [
        (PostRead::Other, true, "NO_STREAM_FOUND"),
        (fb_album(&[22], 4, 1), false, "NETWORK"),
    ] {
        let r = rig_facebook(FORBIDDEN);
        let id = queue_link(&r, FB_POST, None);
        queue_link(&r, &fb_watch(22), child.then_some(id));
        let (_, texts) = run_facebook(&r, id, std::slice::from_ref(&says)).await;
        assert!(shim_runs(&r).is_empty(), "{says:?}: {:?}", shim_runs(&r));
        assert_eq!(r.row(id).error_code.as_deref(), Some(code), "{says:?}: {texts:?}");
        assert!(!texts.iter().any(|t| t.contains("sniffing the page")), "{texts:?}");
    }
    // Nobody is its child, but it took a video of the album before.
    for (says, code) in [(PostRead::Other, "NO_STREAM_FOUND"), (PostRead::Unknown, "NETWORK"), (fb_album(&[], 4, 1), "NETWORK")] {
        let r = rig_facebook(FORBIDDEN);
        let id = queue_link(&r, FB_POST, None);
        r.sql("UPDATE queue SET own_video = ?1 WHERE id = ?2", rusqlite::params![fb_watch(11), id]);
        let (_, texts) = run_facebook(&r, id, std::slice::from_ref(&says)).await;
        assert!(shim_runs(&r).is_empty(), "{says:?}: {:?}", shim_runs(&r));
        assert_eq!(r.row(id).error_code.as_deref(), Some(code), "{says:?}: {texts:?}");
    }
}

/// P25.3: a post with more videos than one post may queue says so.
#[tokio::test]
async fn a_facebook_album_over_the_cap_queues_the_first_ten_videos() {
    omni_core::net::refuse_lookups_for_tests();
    let r = rig_facebook(FORBIDDEN);
    let id = queue_link(&r, FB_POST, None);
    let videos: Vec<u32> = (11..=22).collect();
    let (_, texts) = run_facebook(&r, id, &[fb_album(&videos, 12, 0)]).await;
    let queued: Vec<String> = other_jobs(&r, id).into_iter().map(|(_, u)| u).collect();
    assert_eq!(queued, (12..=20).map(fb_watch).collect::<Vec<_>>());
    assert!(texts.iter().any(|t| t == "The post holds 12 videos; only the first 10 are queued"), "{texts:?}");
}

/// P25.3: the post is read in the job's turn on Facebook, which it waits for, and
/// gives back before its own download; a cancel ends the wait.
#[tokio::test]
async fn a_facebook_post_is_read_in_its_turn() {
    omni_core::net::refuse_lookups_for_tests();
    let r = rig_facebook(FORBIDDEN);
    let id = queue_link(&r, FB_POST, None);
    let (pacer, held) = (r.engine.pacer(), Arc::new(std::sync::atomic::AtomicUsize::new(0)));
    let seen = held.clone();
    let meanwhile = Box::new(move || seen.store(pacer.running("facebook"), std::sync::atomic::Ordering::SeqCst));
    run_facebook_with(&r, id, &[fb_album(&[11], 2, 0)], CancellationToken::new(), meanwhile).await;
    assert_eq!((held.load(std::sync::atomic::Ordering::SeqCst), r.engine.pacer().running("facebook")), (1, 0));
    assert_eq!(shim_runs(&r), [format!("download {}", fb_watch(11))]);

    run_again(&r, id);
    let _other = r.engine.pacer().acquire("facebook", &CancellationToken::new()).await.unwrap();
    let cancel = CancellationToken::new();
    let token = cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(500)).await;
        token.cancel();
    });
    let (reads, _) = run_facebook_with(&r, id, &[fb_album(&[11], 2, 0)], cancel, Box::new(|| ())).await;
    assert_eq!((reads, shim_runs(&r).len()), (0, 1), "read out of turn");
}

/// P11.15b2: the nightly retention pass also sweeps `temp/captures`.
#[test]
fn the_retention_pass_sweeps_the_capture_folders() {
    let src = include_str!("main.rs");
    let retention = &src[src.find("\"retention\" => {").unwrap()..];
    let retention = &retention[..retention.find("\n        \"").unwrap_or(retention.len())];
    assert!(
        retention.contains("sweep_orphan_job_dirs(&repo, &temp_path.join(omni_core::locker::CAPTURES_DIR), retention_days)"),
        "the retention pass sweeps temp/captures"
    );
}

/// Runs job `id`, a link to a page on the local site, whose browser then says it ended on
/// `landed`. The repair ladder is on, and panics if it is asked for anything.
async fn run_landing(r: &Rig, id: i64, landed: &str) -> Vec<String> {
    omni_browser::adblock::UnifiedAdBlocker::init(r.root.join("adblock"));
    let mut ctx = r.ctx();
    ctx.cfg.egress_allow = super::article_videos_tests::loopback();
    ctx.cfg.mode = RepairMode::Hold;
    ctx.env = Arc::new(FacebookEnv { says: vec![omni_browser::facebook::PostRead::Other], reads: Default::default(), meanwhile: Box::new(|| ()) });
    let health = HealthState::new();
    let canary = Arc::new(canary::CanaryEnv::new(r.repo.clone(), health.clone(), r.root.join("bin"), "stable".into()));
    let evidence = r.root.join("evidence");
    let run = run_job(&r.repo, &r.engine, OWNER, r.lease(id), CancellationToken::new(), &evidence, &ctx, &health, &canary);
    LANDED_ON.scope(landed.to_string(), run).await.unwrap();
    r.all_events(id)
}

/// P25.5 KEY: a short link that leads the browser to a post. The video seen there is somebody
/// else's: it is not taken, yt-dlp's own answer stands with its code and words, whether the
/// browser saw a video or none, the platform's page is not opened again and no repair starts.
#[tokio::test]
async fn a_short_link_that_lands_on_a_post_keeps_yt_dlps_answer() {
    if super::article_videos_tests::tools(true).is_none() {
        return;
    }
    omni_core::net::refuse_lookups_for_tests();
    const UNSUPPORTED: &str = "ERROR: Unsupported URL: https://short.example/abc";
    let player = "<video width=\"640\" height=\"360\" controls src=\"{{BASE}}/media/reply.mp4\"></video>";
    for (post, seen, error, status, code) in [
        ("https://www.instagram.com/p/AbCdEfGhIj1/", player, "ERROR: [Instagram] AbCdEfGhIj1: Requested content is not available, login required", JobStatus::RequiresReview, "LOGIN_REQUIRED"),
        ("https://x.com/someone/status/1900000000000000001", "", UNSUPPORTED, JobStatus::RequiresReview, "UNSUPPORTED_URL"),
        ("https://x.com/someone/status/1900000000000000001", player, FORBIDDEN, JobStatus::Pending, "HTTP_403"),
    ] {
        let page = format!("<!doctype html><html><head><title>Post</title></head><body><main><p>Reply</p>{seen}</main></body></html>");
        let port = super::article_videos_tests::site(vec![("/abc", page.into_bytes()), ("/media/reply.mp4", vec![0; 32])]).await;
        let r = rig_facebook(error);
        let id = queue_link(&r, &format!("http://127.0.0.1:{port}/abc"), None);
        let texts = run_landing(&r, id, post).await;
        let case = format!("{post} {error}: {texts:?}");
        assert!(texts.iter().any(|t| t.contains("sniffing the page")), "{case}");
        assert!(texts.iter().any(|t| t == LANDED_NOT_TAKEN), "{case}");
        assert!(!texts.iter().any(|t| t.starts_with("Sniffed stream:") || t.starts_with("Evidence:")), "{case}");
        let row = r.row(id);
        assert_eq!((row.status, row.error_code.as_deref()), (status, Some(code)), "{case}");
        // The card words an unsupported link in its own way.
        let words = if error == UNSUPPORTED { "yt-dlp has no extractor for the page" } else { error.trim_start_matches("ERROR: ") };
        assert!(row.error_message.as_deref().unwrap_or_default().contains(words), "{:?}", row.error_message);
        assert!(!texts.iter().any(|t| t.contains("trying yt-dlp's own pick")), "yt-dlp was asked twice: {case}");
        assert!(r.repo.latest_attempt(id).unwrap().is_none(), "a repair was opened: {case}");
        assert_eq!(r.repo.get_all_jobs().unwrap().len(), 1, "{case}");
    }
}

/// P25.5 KEY: a full disk or a dropped connection on an article whose page shows no
/// video: the failure that may pass keeps its code and its retry.
#[tokio::test]
async fn a_passing_failure_on_an_article_is_retried_not_called_no_video() {
    let empty = || anyhow::Error::from(omni_browser::BrowserError::NoStreamFound("https://news.example/a".into()));
    for code in ErrorCode::ALL.into_iter().filter(|c| omni_broadcast::errors::CLASSIFIED.contains(c)) {
        let left = after_failed_sniff(anyhow::anyhow!("ERROR: its own words").context(code.as_str()), empty());
        let kept = code.is_retryable() && code != ErrorCode::Http403;
        let want = if kept { code } else { ErrorCode::NoStreamFound };
        assert_eq!(classify_pipeline_error(&left), want, "{code}");
        assert_eq!(format!("{left:#}").contains("its own words"), kept, "{code}");
    }
    // The browser never read the page: a refusal stands, with its retries.
    let unread = anyhow::Error::from(omni_browser::BrowserError::Timeout("https://news.example/a".into()));
    assert_eq!(classify_pipeline_error(&after_failed_sniff(download_failure(FORBIDDEN), unread)), ErrorCode::Http403);
    // A photo is a photo whatever yt-dlp said.
    let photo = anyhow::Error::from(omni_browser::BrowserError::IsPhoto("https://images.example/a".into()));
    assert_eq!(classify_pipeline_error(&after_failed_sniff(anyhow::anyhow!("x").context("NETWORK"), photo)), ErrorCode::IsPhoto);

    omni_core::net::refuse_lookups_for_tests();
    let r = rig_facebook("ERROR: unable to write data: [Errno 28] No space left on device");
    let id = r.queue(1);
    let texts = run_catching_a_sniff(&r, id).await;
    assert!(!texts.iter().any(|t| t.contains("sniffing the page")), "{texts:?}");
    let row = r.row(id);
    assert_eq!((row.status, row.error_code.as_deref()), (JobStatus::Pending, Some("LOW_DISK")), "{texts:?}");
    assert!(row.not_before.is_some(), "no wait before the retry");
}

/// P25.5: one post on each platform, refused with a 403: the browser never opens it. An
/// album that could not be read and a Facebook post whose page could not be read are no
/// different.
#[tokio::test]
async fn a_refused_post_never_opens_the_browser() {
    omni_core::net::refuse_lookups_for_tests();
    use omni_browser::facebook::PostRead;
    let quiet = |r: &Rig, id: i64, texts: &[String]| {
        assert!(!texts.iter().any(|t| t.contains("sniffing the page")), "{texts:?}");
        assert_eq!((r.row(id).status, r.row(id).error_code.as_deref()), (JobStatus::Pending, Some("HTTP_403")), "{texts:?}");
        assert_eq!(r.repo.get_all_jobs().unwrap().len(), 1);
    };
    // A single video, and an album nobody could read.
    for album in ["NA|avc1.64001f|F", "x"] {
        let r = rig_album_shim(album, FORBIDDEN);
        let id = queue_album(&r);
        let texts = run_catching_a_sniff(&r, id).await;
        assert_eq!(texts.iter().any(|t| t.contains("Could not count the videos of the post")), album == "x", "{texts:?}");
        quiet(&r, id, &texts);
    }
    for says in [PostRead::Unknown, PostRead::Other] {
        let r = rig_facebook(FORBIDDEN);
        let id = queue_link(&r, FB_POST, None);
        let (_, texts) = run_facebook(&r, id, std::slice::from_ref(&says)).await;
        quiet(&r, id, &texts);
    }
}

#[test]
fn a_live_video_of_the_text_is_waited_for_though_yt_dlp_cannot_reach_the_page() {
    use ErrorCode::*;
    for (text, page, kept, want) in [
        (LiveStream, NoStreamFound, false, true),
        (LiveStream, Network, true, true),
        (LiveStream, Network, false, false),
        (PrivateOrRemoved, Network, true, false),
    ] {
        assert_eq!(super::waits_for_text(text, page, kept), want, "{text} {page} {kept}");
    }
}

/// P25.5 KEY: the browser reads an article and sees no video. A site that refused yt-dlp
/// (403) has no video, at once. A dropped connection is tried again, and its last attempt
/// ends as a page without a video too. Both with the page's assessment.
#[tokio::test]
async fn an_article_without_a_video_says_so_at_once_or_after_the_retries() {
    if super::article_videos_tests::tools(true).is_none() {
        return;
    }
    omni_core::net::refuse_lookups_for_tests();
    const DROPPED: &str = "ERROR: unable to download video data: <urlopen error [Errno 110] Connection timed out>";
    let text = "Εφευρεμένο κείμενο για μια εφευρεμένη γιορτή σε ένα εφευρεμένο χωριό. ".repeat(5);
    for (error, last, check, status, code) in [
        (FORBIDDEN, false, false, JobStatus::RequiresReview, "NO_STREAM_FOUND"),
        (DROPPED, false, false, JobStatus::Pending, "NETWORK"),
        (DROPPED, true, false, JobStatus::RequiresReview, "NO_STREAM_FOUND"),
        // The site's robot check stood in the page's place: nobody saw the page.
        (DROPPED, false, true, JobStatus::RequiresReview, "SITE_CHECK"),
        (DROPPED, true, true, JobStatus::RequiresReview, "SITE_CHECK"),
    ] {
        let page = format!("<!doctype html><html><head><meta charset=\"utf-8\"><title>Δοκιμή</title></head><body><main><article><h1>Τίτλος</h1><p>{text}</p></article></main></body></html>");
        let page = if check { super::wordpress_job_tests::CHECK.to_string() } else { page };
        let port = super::article_videos_tests::site(vec![("/nea/giorti/", page.into_bytes())]).await;
        let r = rig_facebook(error);
        omni_browser::adblock::UnifiedAdBlocker::init(r.root.join("adblock"));
        let id = queue_link(&r, &format!("http://127.0.0.1:{port}/nea/giorti/"), None);
        if last {
            // As the fifth run of the job.
            r.sql("UPDATE queue SET attempts = 4 WHERE id = ?1", rusqlite::params![id]);
        }
        run_article(&r, id, RepairMode::Off).await;
        let (row, texts) = (r.row(id), r.all_events(id));
        assert_eq!((row.status, row.error_code.as_deref()), (status, Some(code)), "{error} {last} {check}: {texts:?}");
        assert_eq!(texts.iter().any(|t| t.starts_with("Evidence:")), code == "NO_STREAM_FOUND", "the page's assessment: {texts:?}");
    }
}
