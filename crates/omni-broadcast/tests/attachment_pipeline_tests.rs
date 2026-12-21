//! A video attached to an email goes to air without yt-dlp (plan P4.6).
//!
//! The mail watcher saves the file and records `source_path`; the engine must
//! build from that file and never try to "download" an `attachment://` URL.
//! yt-dlp is pointed at a path that does not exist, so any attempt to use it
//! fails the test.

use std::path::{Path, PathBuf};

use omni_broadcast::pipeline::BroadcastEngine;
use omni_core::models::{JobStatus, NewJob};
use omni_core::repository::{Repository, DEFAULT_DEDUP_WINDOW_HOURS};

fn bin(name: &str) -> Option<PathBuf> {
    let p = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../bin").join(format!("{name}.exe"));
    p.exists().then_some(p)
}

struct Rig {
    _dir: tempfile::TempDir,
    root: PathBuf,
    repo: Repository,
    engine: BroadcastEngine,
}

fn rig(ffmpeg: PathBuf, ffprobe: PathBuf, bmx: PathBuf) -> Rig {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().to_path_buf();
    let repo = Repository::new(root.join("omni.db")).unwrap();
    std::fs::create_dir_all(root.join("watchfolder")).unwrap();
    let engine = BroadcastEngine::new(
        repo.clone(),
        root.join("no-such-yt-dlp.exe"),
        ffmpeg,
        ffprobe,
        bmx,
        root.join("temp"),
        root.join("watchfolder"),
    )
    .with_archive(Some(omni_core::archive::ArchiveSettings::new(root.join("archive"), 14)));
    Rig { _dir: dir, root, repo, engine }
}

/// Queue an attachment job the way the watcher does: parked, then released
/// with its source.
fn queue_attachment(r: &Rig, source: Option<&Path>) -> i64 {
    queue_attachment_as(r, source, "attachment://m1@example.gr/2", "1_DIMITRIOU_LIMANI")
}

fn queue_attachment_as(r: &Rig, source: Option<&Path>, url: &str, slug: &str) -> i64 {
    let mut job = NewJob::new(url, slug, "DIMITRIOU");
    job.keyword = "LIMANI".into();
    job.status = JobStatus::ManualDownload;
    job.extraction_method = Some("attachment".into());
    let id = r.repo.enqueue(&job, DEFAULT_DEDUP_WINDOW_HOURS).unwrap().job_id();
    let path = source.map(|p| p.to_string_lossy().into_owned()).unwrap_or_else(|| {
        r.root.join("attachments").join(id.to_string()).join("gone.mp4").to_string_lossy().into_owned()
    });
    assert!(r.repo.attach_source(id, &path).unwrap());
    id
}

/// A 2 s 720p25 clip with a tone at `path`.
async fn make_source(ffmpeg: &Path, path: &Path) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let args: Vec<String> = [
        "-y", "-v", "error", "-f", "lavfi", "-i", "testsrc2=size=1280x720:rate=25:duration=2", "-f", "lavfi",
        "-i", "sine=frequency=1000:sample_rate=48000:duration=2", "-c:v", "libx264", "-pix_fmt", "yuv420p",
        "-c:a", "aac", "-shortest",
    ]
    .iter()
    .map(|s| s.to_string())
    .chain([path.to_string_lossy().into_owned()])
    .collect();
    let made = omni_core::process::run(ffmpeg, &args, omni_core::process::RunOpts::new(std::time::Duration::from_secs(120)))
        .await
        .unwrap();
    assert!(made.success, "could not build the synthetic attachment");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_downloaded_job_frees_its_download_slot_and_queues_for_the_encoder() {
    // P1.13: one slot covered download *and* encode, so a job encoding held
    // a download slot and the next link waited for someone's transcode.
    // Two jobs, one encoder: one must wait for it, both must deliver, and
    // neither may keep its download slot once its source is on disk.
    let (Some(ffmpeg), Some(ffprobe), Some(bmx)) = (bin("ffmpeg"), bin("ffprobe"), bin("bmxtranswrap")) else {
        eprintln!("WARNING: skipping encoder slot test -- ffmpeg/ffprobe/bmxtranswrap not in bin/");
        return;
    };
    let mut r = rig(ffmpeg.clone(), ffprobe, bmx);
    r.engine = r.engine.clone().with_encoder_slots(1);

    let downloads = std::sync::Arc::new(tokio::sync::Semaphore::new(2));
    let mut leased = Vec::new();
    for (n, slug) in [(1, "1_DIMITRIOU_LIMANI"), (2, "2_DIMITRIOU_LIMANI")] {
        let source = r.root.join("attachments").join(n.to_string()).join("source.mp4");
        make_source(&ffmpeg, &source).await;
        queue_attachment_as(&r, Some(&source), &format!("attachment://m1@example.gr/{n}"), slug);
        let owner = format!("test:1:{n}");
        let job = r.repo.lease_job(&owner, 180).unwrap().expect("released job is leasable");
        r.engine.hold_download_slot(job.id, &owner, downloads.clone().acquire_owned().await.unwrap());
        leased.push((job, owner));
    }
    // Both sources are on disk before either starts, so they reach the
    // encoder together.
    let runs: Vec<_> = leased
        .into_iter()
        .map(|(job, owner)| {
            let engine = r.engine.clone();
            tokio::spawn(async move {
                let id = job.id;
                engine.process_job(job, &owner).await.map(|_| id)
            })
        })
        .collect();
    let mut ids = Vec::new();
    for run in runs {
        ids.push(run.await.unwrap().expect("both jobs deliver"));
    }

    assert_eq!(downloads.available_permits(), 2, "a finished job kept its download slot");
    assert!(ids.iter().enumerate().all(|(i, id)| !r.engine.holds_download_slot(*id, &format!("test:1:{}", i + 1))));
    let waited = ids
        .iter()
        .filter(|id| {
            r.repo.get_job_events(**id, 100).unwrap().iter().any(|e| e.message.contains("waiting for a free encoder"))
        })
        .count();
    assert_eq!(waited, 1, "with one encoder exactly one of two simultaneous jobs waits for it");
    for slug in ["1_DIMITRIOU_LIMANI", "2_DIMITRIOU_LIMANI"] {
        assert!(r.root.join("watchfolder").join(format!("{slug}.mxf")).exists(), "{slug} not delivered");
    }
}

#[tokio::test]
async fn an_attached_video_is_built_from_its_saved_file() {
    let (Some(ffmpeg), Some(ffprobe), Some(bmx)) = (bin("ffmpeg"), bin("ffprobe"), bin("bmxtranswrap")) else {
        eprintln!("WARNING: skipping attachment pipeline test -- ffmpeg/ffprobe/bmxtranswrap not in bin/");
        return;
    };
    let r = rig(ffmpeg.clone(), ffprobe, bmx);

    let source = r.root.join("attachments").join("saved").join("source.mp4");
    // 2 s, as short social clips are: this is also the original reproduction
    // of the short-clip loudness failure, through the whole engine.
    make_source(&ffmpeg, &source).await;

    let id = queue_attachment(&r, Some(&source));
    let job = r.repo.lease_job("test:1:1", 180).unwrap().expect("released job is leasable");
    assert_eq!(job.id, id);

    r.engine.process_job(job, "test:1:1").await.expect("attachment job should deliver");

    let delivered = r.root.join("watchfolder").join("1_DIMITRIOU_LIMANI.mxf");
    assert!(delivered.exists(), "no MXF in the watchfolder");
    // The saved attachment survives the workspace cleanup: a re-run (or the
    // archive) still has its source.
    assert!(source.exists(), "the pipeline deleted the email attachment");
    // Archived (copied, not moved), and the job's workspace is gone (P1.7).
    assert!(!r.root.join("temp").join("jobs").join(id.to_string()).exists(), "the job workspace was left behind");
    let day = omni_core::archive::day_dir(&r.root.join("archive"), chrono::Local::now().date_naive());
    assert!(day.join(format!("{id}_1_DIMITRIOU_LIMANI.mp4")).is_file(), "no archived copy of the attachment");
    assert!(day.join(format!("{id}_1_DIMITRIOU_LIMANI.json")).is_file(), "no sidecar");
}

#[tokio::test]
async fn a_missing_attachment_is_a_manual_download_not_a_yt_dlp_call() {
    let r = rig(PathBuf::from("ffmpeg.exe"), PathBuf::from("ffprobe.exe"), PathBuf::from("bmx.exe"));
    queue_attachment(&r, None);
    let job = r.repo.lease_job("test:1:1", 180).unwrap().unwrap();

    let err = r.engine.process_job(job, "test:1:1").await.unwrap_err();
    let chain = format!("{err:#}");
    assert!(chain.contains("MANUAL_DOWNLOAD"), "{chain}");
    assert!(chain.contains("attachment is not on disk"), "{chain}");
}

#[test]
fn a_clip_too_big_for_the_disk_is_refused_before_it_is_made() {
    // P1.4: LOW_DISK was a code nothing raised. A clip whose two temp
    // copies cannot fit is refused before the encoder spends minutes on it.
    let d = tempfile::tempdir().unwrap();
    let ten_years = 10.0 * 365.0 * 24.0 * 3600.0;
    let why = omni_broadcast::pipeline::room_for(ten_years, d.path(), d.path()).unwrap_err();
    assert!(why.contains("temp has") && why.contains("needs"), "{why}");
    assert!(omni_broadcast::pipeline::room_for(60.0, d.path(), d.path()).is_ok(), "a minute fits on the test disk");
}

#[tokio::test]
async fn a_video_renamed_while_it_downloads_is_delivered_under_the_new_name() {
    // P7.12: the worker leased the job as 1_DIMITRIOU_LIMANI; MCR renamed
    // it before the rewrap. The clip and the file carry the new name.
    let (Some(ffmpeg), Some(ffprobe), Some(bmx)) = (bin("ffmpeg"), bin("ffprobe"), bin("bmxtranswrap")) else {
        eprintln!("WARNING: skipping rename pipeline test -- ffmpeg/ffprobe/bmxtranswrap not in bin/");
        return;
    };
    let r = rig(ffmpeg.clone(), ffprobe, bmx);
    let source = r.root.join("attachments").join("ren").join("source.mp4");
    make_source(&ffmpeg, &source).await;
    let id = queue_attachment(&r, Some(&source));
    let job = r.repo.lease_job("test:1:1", 180).unwrap().expect("leasable");
    assert_eq!(job.slug, "1_DIMITRIOU_LIMANI");

    r.repo.rename_job_keyword(id, "LIMANICHANION").unwrap().expect("renamable while running");
    r.engine.process_job(job, "test:1:1").await.expect("delivers");

    // A renamed job gets the house name, its index with two digits (P21.2).
    assert!(r.root.join("watchfolder").join("01_DIMITRIOU_LIMANICHANION.mxf").exists(), "delivered under the new name");
    assert!(!r.root.join("watchfolder").join("1_DIMITRIOU_LIMANI.mxf").exists());
    assert!(!r.root.join("watchfolder").join("01_DIMITRIOU_LIMANI.mxf").exists());
}

/// What a worker that lost its lease must leave behind: nothing on air, no
/// half-built files, no workspace.
fn assert_nothing_delivered(r: &Rig) {
    let left: Vec<_> = std::fs::read_dir(r.root.join("watchfolder"))
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert!(left.is_empty(), "the watchfolder holds {left:?}");
}

fn job_dir(r: &Rig, id: i64) -> PathBuf {
    r.root.join("temp").join("jobs").join(id.to_string())
}

#[tokio::test]
async fn a_discarded_job_is_never_delivered() {
    // P1.14: MCR removed the job while it was running; set_stage said so
    // and the engine ignored it, so the file still went to air.
    let (Some(ffmpeg), Some(ffprobe), Some(bmx)) = (bin("ffmpeg"), bin("ffprobe"), bin("bmxtranswrap")) else {
        eprintln!("WARNING: skipping lost-lease test -- ffmpeg/ffprobe/bmxtranswrap not in bin/");
        return;
    };
    let r = rig(ffmpeg.clone(), ffprobe, bmx);
    let source = r.root.join("attachments").join("gone").join("source.mp4");
    make_source(&ffmpeg, &source).await;
    let id = queue_attachment(&r, Some(&source));
    let job = r.repo.lease_job("test:1:A", 180).unwrap().expect("leasable");
    r.repo.delete_job(id).unwrap();

    let err = r.engine.process_job(job, "test:1:A").await.expect_err("a discarded job must not complete");
    let chain = format!("{err:#}");
    assert!(chain.contains("LEASE_EXPIRED"), "{chain}");
    assert_nothing_delivered(&r);
    assert!(!job_dir(&r, id).exists(), "the discarded job's workspace was left behind");
}

#[tokio::test]
async fn a_job_another_worker_took_is_not_delivered_by_the_first() {
    // P1.14: the reaper requeued the job and worker B leased it; A, still
    // encoding, must not deliver a second copy of B's job.
    let (Some(ffmpeg), Some(ffprobe), Some(bmx)) = (bin("ffmpeg"), bin("ffprobe"), bin("bmxtranswrap")) else {
        eprintln!("WARNING: skipping lost-lease test -- ffmpeg/ffprobe/bmxtranswrap not in bin/");
        return;
    };
    let r = rig(ffmpeg.clone(), ffprobe, bmx);
    let source = r.root.join("attachments").join("taken").join("source.mp4");
    make_source(&ffmpeg, &source).await;
    let id = queue_attachment(&r, Some(&source));
    // A's lease is already expired when it is taken.
    let job = r.repo.lease_job("test:1:A", -60).unwrap().expect("leasable");
    assert_eq!(r.repo.reap_expired_leases().unwrap(), (1, 0));
    let b = r.repo.lease_job("test:1:B", 180).unwrap().expect("requeued job is leasable");
    assert_eq!(b.id, id);
    // B is working in the shared workspace.
    std::fs::create_dir_all(job_dir(&r, id)).unwrap();
    std::fs::write(job_dir(&r, id).join("marker"), b"B").unwrap();

    let err = r.engine.process_job(job, "test:1:A").await.expect_err("the first worker no longer owns the job");
    let chain = format!("{err:#}");
    assert!(chain.contains("LEASE_EXPIRED"), "{chain}");
    assert_nothing_delivered(&r);
    assert!(job_dir(&r, id).join("marker").exists(), "A removed the workspace B is using");
    let row = r.repo.get_job(id).unwrap().unwrap();
    assert_eq!(row.status, JobStatus::Running);
    assert_eq!(row.lease_owner.as_deref(), Some("test:1:B"));
}

/// Run the engine as A on a task, delete the job the moment it reaches
/// `stage`, and expect it to stop without delivering.
async fn discard_at(stage: omni_core::models::JobStage, tag: &str) {
    let (Some(ffmpeg), Some(ffprobe), Some(bmx)) = (bin("ffmpeg"), bin("ffprobe"), bin("bmxtranswrap")) else {
        eprintln!("WARNING: skipping lost-lease test -- ffmpeg/ffprobe/bmxtranswrap not in bin/");
        return;
    };
    let r = rig(ffmpeg.clone(), ffprobe, bmx);
    let source = r.root.join("attachments").join(tag).join("source.mp4");
    make_source(&ffmpeg, &source).await;
    let id = queue_attachment(&r, Some(&source));
    let job = r.repo.lease_job("test:1:A", 180).unwrap().expect("leasable");

    let engine = r.engine.clone();
    let run = tokio::spawn(async move { engine.process_job(job, "test:1:A").await });
    let started = std::time::Instant::now();
    loop {
        let seen = r.repo.get_job(id).unwrap().map(|j| j.stage);
        if seen == Some(stage) {
            break;
        }
        assert!(started.elapsed().as_secs() < 60, "the job never reached {stage:?}");
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    r.repo.delete_job(id).unwrap();

    let err = run.await.unwrap().expect_err("a job discarded mid-run must not complete");
    let chain = format!("{err:#}");
    assert!(chain.contains("LEASE_EXPIRED"), "{chain}");
    assert_nothing_delivered(&r);
    assert!(!job_dir(&r, id).exists(), "the discarded job's workspace was left behind");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_job_discarded_during_transcode_is_not_delivered() {
    discard_at(omni_core::models::JobStage::Transcode, "during-transcode").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_job_discarded_during_verify_is_not_delivered() {
    discard_at(omni_core::models::JobStage::Verify, "during-verify").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_job_cancelled_during_transcode_is_not_delivered() {
    // P7.20: MCR cancels instead of deleting. The worker stops as for a
    // discard; the row and its history stay. The workspace goes (P1.15): a
    // retry or override must not meet a half-written source.
    let (Some(ffmpeg), Some(ffprobe), Some(bmx)) = (bin("ffmpeg"), bin("ffprobe"), bin("bmxtranswrap")) else {
        eprintln!("WARNING: skipping lost-lease test -- ffmpeg/ffprobe/bmxtranswrap not in bin/");
        return;
    };
    let r = rig(ffmpeg.clone(), ffprobe, bmx);
    let source = r.root.join("attachments").join("cancel").join("source.mp4");
    make_source(&ffmpeg, &source).await;
    let id = queue_attachment(&r, Some(&source));
    let job = r.repo.lease_job("test:1:A", 180).unwrap().expect("leasable");

    let engine = r.engine.clone();
    let run = tokio::spawn(async move { engine.process_job(job, "test:1:A").await });
    let started = std::time::Instant::now();
    loop {
        let seen = r.repo.get_job(id).unwrap().map(|j| j.stage);
        if seen == Some(omni_core::models::JobStage::Transcode) {
            break;
        }
        assert!(started.elapsed().as_secs() < 60, "the job never reached TRANSCODE");
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    assert_eq!(r.repo.cancel_job(id).unwrap(), omni_core::repository::CancelOutcome::Cancelled);

    let err = run.await.unwrap().expect_err("a job cancelled mid-run must not complete");
    let chain = format!("{err:#}");
    assert!(chain.contains("LEASE_EXPIRED"), "{chain}");
    assert_nothing_delivered(&r);
    let row = r.repo.get_job(id).unwrap().expect("the cancelled row is kept");
    assert_eq!(row.status, JobStatus::Cancelled);
    assert!(!r.repo.get_job_events(id, 100).unwrap().is_empty(), "the history was lost");
    assert!(!job_dir(&r, id).exists(), "a cancelled job's workspace was left for its retry to find");
}

/// P18.12: MCR's «Αφαίρεση» on a running job is a cancel too: the encode is
/// stopped, nothing reaches the watchfolder, the row stays CANCELLED and
/// removed, and the workspace goes.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_job_removed_during_transcode_is_not_delivered() {
    let (Some(ffmpeg), Some(ffprobe), Some(bmx)) = (bin("ffmpeg"), bin("ffprobe"), bin("bmxtranswrap")) else {
        eprintln!("WARNING: skipping removed-job test -- ffmpeg/ffprobe/bmxtranswrap not in bin/");
        return;
    };
    let r = rig(ffmpeg.clone(), ffprobe, bmx);
    let source = r.root.join("attachments").join("remove").join("source.mp4");
    make_source(&ffmpeg, &source).await;
    let id = queue_attachment(&r, Some(&source));
    let owner = "test:1:A";
    let job = r.repo.lease_job(owner, 180).unwrap().expect("leasable");

    let busy = omni_core::busy::BusyJobs::new();
    let guard = busy.guard(id, owner);
    let token = guard.token();
    let engine = r.engine.clone();
    let run = tokio::spawn(async move { engine.process_job_cancellable(job, owner, None, None, None, Some(token)).await });
    let started = std::time::Instant::now();
    loop {
        if r.repo.get_job(id).unwrap().map(|j| j.stage) == Some(omni_core::models::JobStage::Transcode) {
            break;
        }
        assert!(started.elapsed().as_secs() < 60, "the job never reached TRANSCODE");
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    // What the remove route does.
    assert_eq!(
        r.repo.remove_job(id).unwrap(),
        omni_core::repository::RemoveOutcome::Removed { was: JobStatus::Running }
    );
    busy.cancel(id);

    let err = run.await.unwrap().expect_err("a job removed mid-run must not complete");
    assert!(err.downcast_ref::<omni_broadcast::pipeline::LeaseLost>().is_some(), "{err:#}");
    drop(guard);
    assert_nothing_delivered(&r);
    let row = r.repo.get_job(id).unwrap().expect("the removed row is kept");
    assert_eq!(row.status, JobStatus::Cancelled);
    assert!(row.removed_at.is_some() && row.cleared_at.is_some());
    assert!(row.file_path.is_none() && row.delivered_at.is_none());
    assert!(!job_dir(&r, id).exists(), "a removed job's workspace was left behind");
    assert!(source.exists(), "the mail attachment, the job's only source, was removed");
}

/// A `secs`-long 1080p25 clip with a tone at `path`: an encode of it to
/// XDCAM HD422 takes many seconds.
async fn make_long_source(ffmpeg: &Path, path: &Path, secs: u32) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let video = format!("testsrc2=size=1920x1080:rate=25:duration={secs}");
    let audio = format!("sine=frequency=1000:sample_rate=48000:duration={secs}");
    let args: Vec<String> = [
        "-y", "-v", "error", "-f", "lavfi", "-i", &video, "-f", "lavfi", "-i", &audio, "-c:v", "libx264", "-preset",
        "ultrafast", "-pix_fmt", "yuv420p", "-c:a", "aac", "-shortest",
    ]
    .iter()
    .map(|s| s.to_string())
    .chain([path.to_string_lossy().into_owned()])
    .collect();
    let made = omni_core::process::run(ffmpeg, &args, omni_core::process::RunOpts::new(std::time::Duration::from_secs(300)))
        .await
        .unwrap();
    assert!(made.success, "could not build the long synthetic source");
}

/// P1.15: a cancel kills the running encode at once. Before, the encode ran
/// to its end and the worker noticed only at the next stage boundary.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_cancel_kills_the_running_encode() {
    let (Some(ffmpeg), Some(ffprobe), Some(bmx)) = (bin("ffmpeg"), bin("ffprobe"), bin("bmxtranswrap")) else {
        eprintln!("WARNING: skipping cancel-kills-encode test -- ffmpeg/ffprobe/bmxtranswrap not in bin/");
        return;
    };
    for round in 1..=3 {
        let r = rig(ffmpeg.clone(), ffprobe.clone(), bmx.clone());
        let source = r.root.join("attachments").join("long").join("source.mp4");
        make_long_source(&ffmpeg, &source, 60).await;
        let id = queue_attachment(&r, Some(&source));
        let owner = "test:1:A";
        let job = r.repo.lease_job(owner, 180).unwrap().expect("leasable");

        let busy = omni_core::busy::BusyJobs::new();
        let guard = busy.guard(id, owner);
        let token = guard.token();
        let engine = r.engine.clone();
        let run = tokio::spawn(async move { engine.process_job_cancellable(job, owner, None, None, None, Some(token)).await });

        let started = std::time::Instant::now();
        loop {
            if r.repo.get_job(id).unwrap().map(|j| j.stage) == Some(omni_core::models::JobStage::Transcode) {
                break;
            }
            assert!(started.elapsed().as_secs() < 60, "the job never reached TRANSCODE");
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        // Let ffmpeg really start encoding.
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;

        // What the cancel route does.
        assert_eq!(r.repo.cancel_job(id).unwrap(), omni_core::repository::CancelOutcome::Cancelled);
        let cancelled_at = std::time::Instant::now();
        assert_eq!(busy.cancel(id), 1);

        let result = tokio::time::timeout(std::time::Duration::from_secs(CANCEL_BOUND_SECS), run)
            .await
            .unwrap_or_else(|_| panic!("round {round}: the encode was still running {CANCEL_BOUND_SECS} s after the cancel"))
            .unwrap();
        let err = result.expect_err("a job cancelled mid-encode must not complete");
        eprintln!("round {round}: engine stopped {:?} after the cancel", cancelled_at.elapsed());
        assert!(err.downcast_ref::<omni_broadcast::pipeline::LeaseLost>().is_some(), "{err:#}");
        assert_nothing_delivered(&r);
        assert_eq!(r.repo.get_job(id).unwrap().unwrap().status, JobStatus::Cancelled);
        assert!(
            !r.repo.get_job_events(id, 100).unwrap().iter().any(|e| e.message.contains("FFmpeg Transcode failed")),
            "a cancel was written up as a failed transcode"
        );
    }
}

/// Well under a full encode of the 60 s source (about 11 s on the dev machine).
const CANCEL_BOUND_SECS: u64 = 5;

/// P1.15: a job waiting for a free encoder stops at the cancel, and the job
/// holding the encoder is not touched.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_cancel_ends_the_wait_for_an_encoder() {
    let (Some(ffmpeg), Some(ffprobe), Some(bmx)) = (bin("ffmpeg"), bin("ffprobe"), bin("bmxtranswrap")) else {
        eprintln!("WARNING: skipping encoder-wait cancel test -- ffmpeg/ffprobe/bmxtranswrap not in bin/");
        return;
    };
    let mut r = rig(ffmpeg.clone(), ffprobe, bmx);
    r.engine = r.engine.clone().with_encoder_slots(1);
    let busy = omni_core::busy::BusyJobs::new();

    let long = r.root.join("attachments").join("1").join("source.mp4");
    make_long_source(&ffmpeg, &long, 60).await;
    let short = r.root.join("attachments").join("2").join("source.mp4");
    make_source(&ffmpeg, &short).await;

    let mut runs = Vec::new();
    for (n, source, slug) in [(1, &long, "1_DIMITRIOU_LIMANI"), (2, &short, "2_DIMITRIOU_LIMANI")] {
        let id = queue_attachment_as(&r, Some(source), &format!("attachment://m1@example.gr/{n}"), slug);
        let owner = format!("test:1:{n}");
        let job = r.repo.lease_job(&owner, 180).unwrap().expect("leasable");
        assert_eq!(job.id, id);
        let guard = busy.guard(id, &owner);
        let token = guard.token();
        let engine = r.engine.clone();
        runs.push((id, guard, tokio::spawn(async move {
            engine.process_job_cancellable(job, &owner, None, None, None, Some(token)).await
        })));
        if n == 1 {
            // Job 1 must hold the only encoder before job 2 starts.
            let started = std::time::Instant::now();
            while r.repo.get_job(id).unwrap().map(|j| j.stage) != Some(omni_core::models::JobStage::Transcode) {
                assert!(started.elapsed().as_secs() < 60, "job 1 never reached TRANSCODE");
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
            // It measures its loudness first and only then takes the
            // encoder (P18.24).
            while r.engine.encoder_slots().available_permits() != 0 {
                assert!(started.elapsed().as_secs() < 60, "job 1 never took the encoder");
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
            tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        }
    }
    let (id1, _g1, run1) = runs.remove(0);
    let (id2, _g2, run2) = runs.remove(0);

    let started = std::time::Instant::now();
    while !r.repo.get_job_events(id2, 100).unwrap().iter().any(|e| e.message.contains("waiting for a free encoder")) {
        assert!(started.elapsed().as_secs() < 60, "job 2 never reached the encoder wait");
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }

    assert_eq!(r.repo.cancel_job(id2).unwrap(), omni_core::repository::CancelOutcome::Cancelled);
    assert_eq!(busy.cancel(id2), 1);
    let err = tokio::time::timeout(std::time::Duration::from_secs(3), run2)
        .await
        .expect("the cancelled job kept waiting for an encoder")
        .unwrap()
        .expect_err("a cancelled job must not complete");
    assert!(err.downcast_ref::<omni_broadcast::pipeline::LeaseLost>().is_some(), "{err:#}");
    assert_eq!(r.repo.get_job(id2).unwrap().unwrap().status, JobStatus::Cancelled);

    // Job 1 is untouched: still encoding.
    assert!(!run1.is_finished(), "cancelling job 2 stopped job 1");
    assert_eq!(r.repo.get_job(id1).unwrap().unwrap().status, JobStatus::Running);
    assert_eq!(busy.cancel(id1), 1);
    let _ = r.repo.cancel_job(id1);
    let _ = tokio::time::timeout(std::time::Duration::from_secs(10), run1).await;
}

/// P18.24: a job measures before it takes an encoder, then waits for one. A
/// cancel during that wait ends the job with no slot taken and its workspace
/// gone.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_job_cancelled_while_waiting_for_the_encoder_leaves_no_slot_taken() {
    let (Some(ffmpeg), Some(ffprobe), Some(bmx)) = (bin("ffmpeg"), bin("ffprobe"), bin("bmxtranswrap")) else {
        eprintln!("WARNING: skipping measured-wait cancel test -- ffmpeg/ffprobe/bmxtranswrap not in bin/");
        return;
    };
    let mut r = rig(ffmpeg.clone(), ffprobe, bmx);
    r.engine = r.engine.clone().with_encoder_slots(1);
    let slots = r.engine.encoder_slots();
    let held = slots.clone().acquire_owned().await.unwrap();

    let source = r.root.join("attachments").join("wait").join("source.mp4");
    make_source(&ffmpeg, &source).await;
    let id = queue_attachment(&r, Some(&source));
    let owner = "test:1:A";
    let job = r.repo.lease_job(owner, 180).unwrap().expect("leasable");
    let busy = omni_core::busy::BusyJobs::new();
    let guard = busy.guard(id, owner);
    let token = guard.token();
    let engine = r.engine.clone();
    let run = tokio::spawn(async move { engine.process_job_cancellable(job, owner, None, None, None, Some(token)).await });

    let started = std::time::Instant::now();
    while !r.repo.get_job_events(id, 100).unwrap().iter().any(|e| e.message.contains("waiting for a free encoder")) {
        assert!(started.elapsed().as_secs() < 60, "the job never reached the encoder wait");
        assert!(!run.is_finished(), "the job ended before it waited for the encoder");
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    assert_eq!(slots.available_permits(), 0, "the test's permit is the only one");

    assert_eq!(r.repo.cancel_job(id).unwrap(), omni_core::repository::CancelOutcome::Cancelled);
    assert_eq!(busy.cancel(id), 1);
    let err = tokio::time::timeout(std::time::Duration::from_secs(10), run)
        .await
        .expect("the cancelled job kept waiting for an encoder")
        .unwrap()
        .expect_err("a cancelled job must not complete");
    assert!(err.downcast_ref::<omni_broadcast::pipeline::LeaseLost>().is_some(), "{err:#}");
    drop(guard);
    drop(held);
    assert_eq!(slots.available_permits(), 1, "the cancelled job left an encoder slot taken");
    assert_nothing_delivered(&r);
    assert_eq!(r.repo.get_job(id).unwrap().unwrap().status, JobStatus::Cancelled);
    assert!(
        !r.repo.get_job_events(id, 100).unwrap().iter().any(|e| e.message.contains("FFmpeg Transcode failed")),
        "a cancel was written up as a failed transcode"
    );
    assert!(!job_dir(&r, id).exists(), "a cancelled job's workspace was left behind");
}
