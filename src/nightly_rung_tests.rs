//! P18.8: a link yt-dlp could not read gets one try with its nightly build.

use super::*;
use std::sync::atomic::{AtomicUsize, Ordering};

use omni_broadcast::downloader::DownloadError;
use omni_broadcast::pipeline::{BroadcastEngine, RunOutcome};
use omni_core::health::HealthState;
use omni_core::models::{JobStatus, NewJob};
use tokio_util::sync::CancellationToken;

const OWNER: &str = "host:1:1";

/// A `bin\` whose nightly build a download puts in place (or fails to).
struct FakeStore {
    bin: PathBuf,
    stages: AtomicUsize,
    works: bool,
}

impl FakeStore {
    fn new(bin: &Path, works: bool) -> Self {
        std::fs::create_dir_all(bin).unwrap();
        Self { bin: bin.to_path_buf(), stages: AtomicUsize::new(0), works }
    }

    fn nightly(&self) -> PathBuf {
        self.bin.join("yt-dlp.nightly").join("yt-dlp.exe")
    }
}

impl NightlyStore for FakeStore {
    fn bin_dir(&self) -> &Path {
        &self.bin
    }

    fn exe(&self) -> Option<PathBuf> {
        Some(self.nightly()).filter(|p| p.is_file())
    }

    fn stage(&self) -> BoxFut<'_, Result<PathBuf>> {
        Box::pin(async move {
            self.stages.fetch_add(1, Ordering::SeqCst);
            if !self.works {
                anyhow::bail!("the nightly release could not be downloaded");
            }
            std::fs::create_dir_all(self.nightly().parent().unwrap()).unwrap();
            std::fs::write(self.nightly(), b"nightly").unwrap();
            Ok(self.nightly())
        })
    }
}

/// yt-dlp's own extractor error, as the downloader reports it.
fn download_error(code: ErrorCode, line: &str) -> anyhow::Error {
    anyhow::Error::from(DownloadError { code, message: line.into() }).context(code.as_str())
}

fn own_of(job: &Job, code: ErrorCode, extractor: bool) -> OwnAttempt {
    OwnAttempt { job: job.clone(), referer: None, code, extractor }
}

fn queue(repo: &Repository, url: &str) -> i64 {
    repo.enqueue(&NewJob::new(url, "1_ANNA_TEST", "ANNA"), omni_core::repository::DEFAULT_DEDUP_WINDOW_HOURS).unwrap().job_id()
}

fn tried_events(repo: &Repository, id: i64) -> usize {
    repo.get_job_events(id, 1000).unwrap().iter().filter(|e| e.message == TRIED_EVENT).count()
}

/// The failure the worker sees: stable yt-dlp's extractor could not read the link.
fn stable_failure() -> Result<RunOutcome> {
    Err(download_error(ErrorCode::PipelineFailed, "ERROR: [youtube] abcdefghijk: Unable to extract initial player response"))
}

/// The key test: a download that fails with the stable build and works with
/// the nightly one ends the job here, completed, with the audit line; a second
/// failure of the same job never tries again.
#[tokio::test]
async fn a_link_only_the_nightly_build_reads_completes_the_job_once() {
    let (db, repo) = crate::site_memory::tests::repo();
    let engine = BroadcastEngine::new(repo.clone(), db.0.join("y"), db.0.join("f"), db.0.join("p"), db.0.join("b"), db.0.join("temp"), db.0.join("watch")).with_nightly_ytdl_try(true);
    let url = "https://www.youtube.com/watch?v=abcdefghijk";
    let id = queue(&repo, url);
    let job = repo.lease_job(OWNER, 600).unwrap().expect("a job to lease");
    assert_eq!(job.id, id);
    let store = FakeStore::new(&db.0.join("bin"), true);

    let own = OwnAttempt::of(Some(job.clone()), None, &stable_failure()).expect("the attempt's failure");
    assert!(own.extractor && own.code == ErrorCode::PipelineFailed);
    let ran = AtomicUsize::new(0);
    let nightly = store.nightly();
    let rerun = |own: OwnAttempt, exe: PathBuf| {
        ran.fetch_add(1, Ordering::SeqCst);
        let nightly = nightly.clone();
        async move {
            assert_eq!(own.job.url, url, "the try is the job's own link");
            // Only the nightly build reads it.
            if exe == nightly {
                Ok(RunOutcome::Delivered)
            } else {
                stable_failure()
            }
        }
    };
    let health = HealthState::new();
    let cancel = CancellationToken::new();
    let settled =
        crate::worker::nightly_try(&repo, &engine, &health, OWNER, id, &cancel, ErrorCode::PipelineFailed, Some(own.clone()), &Rung::new(), Some(&store), Some(url), rerun)
            .await
            .unwrap();
    assert!(settled, "the job did not end with the nightly build's video");
    assert_eq!(ran.load(Ordering::SeqCst), 1);
    assert_eq!(store.stages.load(Ordering::SeqCst), 1, "the nightly build was not downloaded on demand");
    assert_eq!(repo.get_job(id).unwrap().unwrap().status, JobStatus::Completed);
    let audit = repo.get_recent_audit_logs(20).unwrap();
    assert!(audit.iter().any(|a| a.message == format!("Job #{id}: nightly yt-dlp used for youtube")), "{:?}", audit.iter().map(|a| &a.message).collect::<Vec<_>>());
    assert_eq!(tried_events(&repo, id), 1);

    // One try per job, from its history (a restart or a retry keeps it).
    let never = |_: OwnAttempt, _: PathBuf| async { panic!("a second nightly try") };
    let again = crate::worker::nightly_try(&repo, &engine, &health, OWNER, id, &cancel, ErrorCode::PipelineFailed, Some(own), &Rung::new(), Some(&store), Some(url), never)
        .await
        .unwrap();
    assert!(!again);
    assert_eq!(tried_events(&repo, id), 1);
}

/// P23.3: the try found a long video: the job waits for the desk, nothing more
/// is tried, and its site gave its video.
#[tokio::test]
async fn a_long_video_of_the_nightly_try_waits_and_counts_for_its_site() {
    let (db, repo) = crate::site_memory::tests::repo();
    let engine = BroadcastEngine::new(repo.clone(), db.0.join("y"), db.0.join("f"), db.0.join("p"), db.0.join("b"), db.0.join("temp"), db.0.join("watch")).with_nightly_ytdl_try(true);
    let url = "https://www.youtube.com/watch?v=abcdefghijk";
    let id = queue(&repo, url);
    let job = repo.lease_job(OWNER, 600).unwrap().unwrap();
    let store = FakeStore::new(&db.0.join("bin"), true);
    let own = OwnAttempt::of(Some(job), None, &stable_failure()).unwrap();
    let wait = omni_broadcast::clip_gate::ClipWait { source: None, source_ms: 2_820_000, why: omni_broadcast::clip_gate::Why::Long };
    assert!(OwnAttempt::of(Some(own.job.clone()), None, &Ok(RunOutcome::ClipWait(wait.clone()))).is_none(), "a waiting video is no failure to try again");
    let rerun = |_: OwnAttempt, _: PathBuf| async move { Ok(RunOutcome::ClipWait(wait)) };
    let settled = crate::worker::nightly_try(
        &repo, &engine, &HealthState::new(), OWNER, id, &CancellationToken::new(), ErrorCode::PipelineFailed, Some(own), &Rung::new(), Some(&store), Some("https://www.portal.example/story"), rerun,
    )
    .await
    .unwrap();
    assert!(settled, "the job would have gone on to other tries");
    let job = repo.get_job(id).unwrap().unwrap();
    assert_eq!((job.status, job.clip_state.as_deref()), (JobStatus::RequiresReview, Some("wait")));
    let site = repo.get_site("portal.example").unwrap().expect("the site's success");
    assert_eq!((site.recent.as_str(), site.consecutive_fail), ("1", 0));
}

/// A try that does not help leaves the job to end as it would have.
#[tokio::test]
async fn a_nightly_build_that_does_not_help_changes_nothing() {
    let (db, repo) = crate::site_memory::tests::repo();
    let engine = BroadcastEngine::new(repo.clone(), db.0.join("y"), db.0.join("f"), db.0.join("p"), db.0.join("b"), db.0.join("temp"), db.0.join("watch")).with_nightly_ytdl_try(true);
    let id = queue(&repo, "https://news.example/story-1");
    let job = repo.lease_job(OWNER, 600).unwrap().unwrap();
    let store = FakeStore::new(&db.0.join("bin"), true);
    let own = OwnAttempt { job, referer: None, code: ErrorCode::NoStreamFound, extractor: false };
    let rerun = |_: OwnAttempt, _: PathBuf| async { stable_failure() };
    let settled = crate::worker::nightly_try(&repo, &engine, &HealthState::new(), OWNER, id, &CancellationToken::new(), ErrorCode::NoStreamFound, Some(own), &Rung::new(), Some(&store), None, rerun)
        .await
        .unwrap();
    assert!(!settled);
    let row = repo.get_job(id).unwrap().unwrap();
    assert!(!row.status.is_terminal(), "the try set a status: {:?}", row.status);
    assert!(repo.get_recent_audit_logs(20).unwrap().iter().all(|a| !a.message.contains("nightly yt-dlp used")));
}

/// GEO_BLOCKED, SOURCE_TOO_LONG, RATE_LIMITED and HTTP_403 never use the
/// rung, as yt-dlp's failure or as the job's end; a PIPELINE_FAILED only when
/// it is the extractor's own error.
#[tokio::test]
async fn only_a_link_yt_dlp_could_not_read_gets_the_try() {
    let (db, repo) = crate::site_memory::tests::repo();
    let engine = BroadcastEngine::new(repo.clone(), db.0.join("y"), db.0.join("f"), db.0.join("p"), db.0.join("b"), db.0.join("temp"), db.0.join("watch")).with_nightly_ytdl_try(true);
    let id = queue(&repo, "https://www.youtube.com/watch?v=abcdefghijk");
    let job = repo.lease_job(OWNER, 600).unwrap().unwrap();
    let own = |code, extractor| own_of(&job, code, extractor);

    for c in [ErrorCode::NoStreamFound, ErrorCode::UnsupportedUrl, ErrorCode::VideoUnresolved] {
        assert!(eligible(c, &own(c, false)), "{c}");
    }
    assert!(eligible(ErrorCode::PipelineFailed, &own(ErrorCode::PipelineFailed, true)));
    assert!(!eligible(ErrorCode::PipelineFailed, &own(ErrorCode::PipelineFailed, false)), "not the extractor's error");
    for never in [ErrorCode::GeoBlocked, ErrorCode::SourceTooLong, ErrorCode::RateLimited, ErrorCode::Http403, ErrorCode::Network, ErrorCode::LiveStream] {
        assert!(!eligible(never, &own(never, true)), "{never} used the rung");
        assert!(!eligible(never, &own(ErrorCode::NoStreamFound, false)), "a job ending {never} used the rung");
        assert!(!eligible(ErrorCode::NoStreamFound, &own(never, true)), "yt-dlp's {never} used the rung");
    }

    assert!(extractor_failure(&download_error(ErrorCode::PipelineFailed, "ERROR: [vimeo] 123: Unable to download JSON metadata")));
    assert!(!extractor_failure(&download_error(ErrorCode::PipelineFailed, "could not clear a leftover source file")));
    assert!(!extractor_failure(&download_error(ErrorCode::GeoBlocked, "ERROR: [youtube] x: not available in your country")));
    assert!(!extractor_failure(&anyhow::anyhow!("ERROR: [youtube] not from the downloader")));
    assert!(OwnAttempt::of(None, None, &stable_failure()).is_none(), "nothing was downloaded");
    assert!(OwnAttempt::of(Some(job.clone()), None, &Ok(RunOutcome::Delivered)).is_none());

    // Through the worker's step: no try, no download, no history line.
    let store = FakeStore::new(&db.0.join("bin"), true);
    for never in [ErrorCode::GeoBlocked, ErrorCode::SourceTooLong, ErrorCode::RateLimited] {
        // yt-dlp's own failure, and a job that ends with it after yt-dlp found no stream.
        for attempt in [own(never, true), own(ErrorCode::NoStreamFound, false)] {
            let rerun = |_: OwnAttempt, _: PathBuf| async { panic!("{never} used the rung") };
            let settled =
                crate::worker::nightly_try(&repo, &engine, &HealthState::new(), OWNER, id, &CancellationToken::new(), never, Some(attempt), &Rung::new(), Some(&store), None, rerun)
                    .await
                    .unwrap();
            assert!(!settled);
        }
    }
    assert_eq!(store.stages.load(Ordering::SeqCst), 0);
    assert_eq!(tried_events(&repo, id), 0);
}

/// The nightly build is downloaded at most once in 6 h, a failed download
/// included; after that, again on demand.
#[tokio::test]
async fn the_nightly_build_is_not_downloaded_again_within_six_hours() {
    let (db, repo) = crate::site_memory::tests::repo();
    let store = FakeStore::new(&db.0.join("bin"), true);
    let rung = Rung::new();
    let t0 = Utc::now();
    let ok = |_: PathBuf| async { Ok(RunOutcome::Delivered) };

    let a = queue(&repo, "https://www.youtube.com/watch?v=aaaaaaaaaaa");
    assert!(matches!(second_try(&repo, &rung, &store, a, "https://www.youtube.com/watch?v=aaaaaaaaaaa", t0, ok).await, Some(Ok(_))));
    assert_eq!(store.stages.load(Ordering::SeqCst), 1);
    assert!(store.bin.join(STAGED_AT_MARKER).is_file(), "no marker: a restart would download again");

    // 5 h 59 min later, another job: the same build, no download.
    let b = queue(&repo, "https://vimeo.com/123456");
    let at = t0 + chrono::Duration::minutes(359);
    assert!(matches!(second_try(&repo, &rung, &store, b, "https://vimeo.com/123456", at, ok).await, Some(Ok(_))));
    assert_eq!(store.stages.load(Ordering::SeqCst), 1, "downloaded again within 6 h");

    // Past 6 h: downloaded again.
    let c = queue(&repo, "https://vimeo.com/654321");
    assert!(second_try(&repo, &rung, &store, c, "https://vimeo.com/654321", t0 + chrono::Duration::hours(7), ok).await.is_some());
    assert_eq!(store.stages.load(Ordering::SeqCst), 2);

    // A download that failed is not tried again within 6 h either, and no build means no try.
    let failing = FakeStore::new(&db.0.join("bin2"), false);
    let d = queue(&repo, "https://www.dailymotion.com/video/x1");
    assert!(second_try(&repo, &rung, &failing, d, "https://www.dailymotion.com/video/x1", t0, ok).await.is_none());
    let e = queue(&repo, "https://www.dailymotion.com/video/x2");
    assert!(second_try(&repo, &rung, &failing, e, "https://www.dailymotion.com/video/x2", t0 + chrono::Duration::hours(1), ok).await.is_none());
    assert_eq!(failing.stages.load(Ordering::SeqCst), 1, "a failed download was repeated within 6 h");
}

/// A run of the nightly build in flight is never pulled from under it: a
/// download that is due waits for another time and the build there is used.
#[tokio::test]
async fn the_nightly_build_is_not_replaced_while_a_job_runs_it() {
    let (db, repo) = crate::site_memory::tests::repo();
    let store = FakeStore::new(&db.0.join("bin"), true);
    let rung = Rung::new();
    let t0 = Utc::now();
    std::fs::create_dir_all(store.nightly().parent().unwrap()).unwrap();
    std::fs::write(store.nightly(), b"older nightly").unwrap();
    std::fs::write(store.bin.join(STAGED_AT_MARKER), omni_core::timestamps::format(t0 - chrono::Duration::hours(7))).unwrap();

    let running = rung.lock.read().await;
    let id = queue(&repo, "https://www.youtube.com/watch?v=bbbbbbbbbbb");
    let ok = |_: PathBuf| async { Ok(RunOutcome::Delivered) };
    assert!(second_try(&repo, &rung, &store, id, "https://www.youtube.com/watch?v=bbbbbbbbbbb", t0, ok).await.is_some());
    assert_eq!(store.stages.load(Ordering::SeqCst), 0, "replaced while a job ran it");
    assert_eq!(std::fs::read(store.nightly()).unwrap(), b"older nightly");
    drop(running);
}

/// A clock set back does not hold the next download off for good.
#[test]
fn a_marker_in_the_future_does_not_hold_the_download_off() {
    let now = Utc::now();
    let exe = Some(PathBuf::from("n.exe"));
    assert_eq!(plan(None, exe.clone(), now), Plan::Stage);
    assert_eq!(plan(Some(now - chrono::Duration::hours(1)), exe.clone(), now), Plan::Use(PathBuf::from("n.exe")));
    assert_eq!(plan(Some(now - chrono::Duration::hours(1)), None, now), Plan::Skip);
    assert_eq!(plan(Some(now + chrono::Duration::hours(1)), exe, now), Plan::Stage);
}

/// The rung sits in the worker after the retry policy gave up and before the
/// page's second look and the repair ladder, on the yt-dlp attempt's failure only.
#[test]
fn the_worker_tries_the_nightly_build_before_the_page_assessment() {
    let src = include_str!("worker.rs");
    let policy = src.find("if !retry_by_policy(repo, engine, job_id, owner, code, &message)? {").expect("the policy's site");
    let rung = src.find("if nightly_try(repo, engine, health, owner, job_id, &cancel, code, own, nightly_rung::rung(), store, site, rerun).await? {").expect("the rung's call");
    let assess = src.find("let (exact, line, seen) = assess_failed_page(").expect("the assessment");
    let ladder = src.find("repair::after_failure_with(repair, &job,").expect("the ladder");
    assert!(policy < rung && rung < assess && assess < ladder);
    assert_eq!(src.matches("own_try = nightly_rung::OwnAttempt::of(a.downloaded,").count(), 2, "both yt-dlp attempts");
    assert!(src.contains("let mut own_before_sniff = own_try.take();"), "a sniff's download could be tried again");
}

/// Automatic yt-dlp updates off (`ytdl_auto_update_nightly`): the operator
/// wants a fixed yt-dlp, so an eligible job neither downloads nor runs the
/// nightly build, and its history takes no try. The daemon sets the flag
/// from config.json at start-up.
#[tokio::test]
async fn with_automatic_updates_off_no_nightly_build_is_downloaded_or_run() {
    let (db, repo) = crate::site_memory::tests::repo();
    let engine = BroadcastEngine::new(repo.clone(), db.0.join("y"), db.0.join("f"), db.0.join("p"), db.0.join("b"), db.0.join("temp"), db.0.join("watch"))
        .with_nightly_ytdl_try(false);
    let url = "https://www.youtube.com/watch?v=ccccccccccc";
    let id = queue(&repo, url);
    let job = repo.lease_job(OWNER, 600).unwrap().unwrap();
    let store = FakeStore::new(&db.0.join("bin"), true);
    let own = OwnAttempt::of(Some(job), None, &stable_failure()).unwrap();
    assert!(eligible(ErrorCode::PipelineFailed, &own), "the job must be one the rung would take");
    let rerun = |_: OwnAttempt, _: PathBuf| async { panic!("the nightly build ran with automatic updates off") };
    let settled = crate::worker::nightly_try(&repo, &engine, &HealthState::new(), OWNER, id, &CancellationToken::new(), ErrorCode::PipelineFailed, Some(own), &Rung::new(), Some(&store), Some(url), rerun)
        .await
        .unwrap();
    assert!(!settled);
    assert_eq!(store.stages.load(Ordering::SeqCst), 0, "the nightly build was downloaded");
    assert_eq!(tried_events(&repo, id), 0);
    assert!(!store.bin.join(STAGED_AT_MARKER).exists());

    let main = include_str!("main.rs");
    assert!(main.contains(".with_nightly_ytdl_try(config.ytdl_auto_update_nightly)"), "the daemon does not set the flag from config");
    assert!(!BroadcastEngine::new(repo.clone(), db.0.join("y"), db.0.join("f"), db.0.join("p"), db.0.join("b"), db.0.join("temp"), db.0.join("watch")).nightly_ytdl_try(), "on by default");
}

/// The queue row as one string: whatever the try wrote to it shows.
fn row_text(repo: &Repository, id: i64) -> String {
    format!("{:?}", repo.get_job(id).unwrap().unwrap())
}

/// A leased job yt-dlp's extractor could not read, an engine with the rung on, and a nightly build.
fn leased_rig(url: &str) -> (crate::site_memory::tests::TestDb, Repository, BroadcastEngine, i64, OwnAttempt, FakeStore) {
    let (db, repo) = crate::site_memory::tests::repo();
    let engine = BroadcastEngine::new(repo.clone(), db.0.join("y"), db.0.join("f"), db.0.join("p"), db.0.join("b"), db.0.join("temp"), db.0.join("watch"))
        .with_nightly_ytdl_try(true);
    let id = queue(&repo, url);
    let job = repo.lease_job(OWNER, 600).unwrap().unwrap();
    let own = OwnAttempt::of(Some(job), None, &stable_failure()).unwrap();
    let store = FakeStore::new(&db.0.join("bin"), true);
    (db, repo, engine, id, own, store)
}

/// The nightly run lost the lease: the try stops the job's run, and nothing
/// more is written to the row (it is someone else's now).
#[tokio::test]
async fn a_nightly_run_that_lost_the_lease_stops_and_writes_nothing() {
    let url = "https://www.youtube.com/watch?v=ddddddddddd";
    let (_db, repo, engine, id, own, store) = leased_rig(url);
    let seen = std::sync::Mutex::new(String::new());
    let rerun = |_: OwnAttempt, _: PathBuf| {
        *seen.lock().unwrap() = row_text(&repo, id);
        async move { Err(anyhow::Error::from(omni_broadcast::pipeline::LeaseLost { job_id: id, stage: JobStage::Download })) }
    };
    let settled = crate::worker::nightly_try(&repo, &engine, &HealthState::new(), OWNER, id, &CancellationToken::new(), ErrorCode::PipelineFailed, Some(own), &Rung::new(), Some(&store), Some(url), rerun)
        .await
        .unwrap();
    assert!(settled, "a lost lease went on to the job's end");
    assert_eq!(row_text(&repo, id), *seen.lock().unwrap(), "the row was written after the lease was lost");
}

/// The job was cancelled during the nightly run: the canceller owns the
/// status, so the try stops and nothing is written to the row.
#[tokio::test]
async fn a_nightly_run_cancelled_on_the_way_stops_and_writes_nothing() {
    let url = "https://www.youtube.com/watch?v=eeeeeeeeeee";
    let (_db, repo, engine, id, own, store) = leased_rig(url);
    let cancel = CancellationToken::new();
    let seen = std::sync::Mutex::new(String::new());
    let rerun = |_: OwnAttempt, _: PathBuf| {
        *seen.lock().unwrap() = row_text(&repo, id);
        cancel.cancel();
        async { stable_failure() }
    };
    let settled = crate::worker::nightly_try(&repo, &engine, &HealthState::new(), OWNER, id, &cancel, ErrorCode::PipelineFailed, Some(own), &Rung::new(), Some(&store), Some(url), rerun)
        .await
        .unwrap();
    assert!(settled, "a cancelled job went on to the job's end");
    assert_eq!(row_text(&repo, id), *seen.lock().unwrap(), "the row was written after the cancel");
}

/// The nightly build made the video, but the watchfolder was not there and
/// the row waits for it (`delivery_wait`): the job goes back to the queue to
/// wait (P11.2a), never to a terminal status or review.
#[tokio::test]
async fn a_nightly_video_that_waits_for_the_watchfolder_is_requeued_to_wait() {
    let url = "https://www.youtube.com/watch?v=fffffffffff";
    let (db, repo, engine, id, own, store) = leased_rig(url);
    rusqlite::Connection::open(db.0.join("omni.db"))
        .unwrap()
        .execute("UPDATE queue SET delivery_wait = 1 WHERE id = ?1", rusqlite::params![id])
        .unwrap();
    let rerun = |_: OwnAttempt, _: PathBuf| async {
        Err(anyhow::anyhow!("{}: the watchfolder is not reachable", ErrorCode::DeliveryFailed.as_str()).context(ErrorCode::DeliveryFailed.as_str()))
    };
    let settled = crate::worker::nightly_try(&repo, &engine, &HealthState::new(), OWNER, id, &CancellationToken::new(), ErrorCode::PipelineFailed, Some(own), &Rung::new(), Some(&store), Some(url), rerun)
        .await
        .unwrap();
    assert!(settled, "the waiting video went on to the job's end");
    let row = repo.get_job(id).unwrap().unwrap();
    assert_eq!((row.status, row.delivery_wait, row.lease_owner), (JobStatus::Pending, true, None), "not requeued to wait: {:?}", row.error_message);
    assert!(!row.status.is_terminal());
}
