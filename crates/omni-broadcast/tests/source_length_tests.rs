//! A source over 3 hours, through the real engine (P17.66).
//!
//! It must end SOURCE_TOO_LONG right after the probe: no loudness pass, no
//! encode, the job's workspace gone, the reason in the job's history, and the
//! status left to the worker. Needs ffmpeg and ffprobe in `bin/` to build and
//! probe the source; skipped with a visible warning without them.

use std::path::{Path, PathBuf};

use omni_broadcast::errors::{code_in_text, ErrorCode};
use omni_broadcast::pipeline::BroadcastEngine;
use omni_core::models::{JobStatus, NewJob};
use omni_core::repository::{Repository, DEFAULT_DEDUP_WINDOW_HOURS};

fn bin(name: &str) -> Option<PathBuf> {
    let p = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../bin").join(format!("{name}.exe"));
    p.exists().then_some(p)
}

#[tokio::test]
async fn a_source_over_three_hours_ends_source_too_long_before_any_encode() {
    let (Some(ffmpeg), Some(ffprobe)) = (bin("ffmpeg"), bin("ffprobe")) else {
        eprintln!("WARNING: skipping the source length pipeline test -- ffmpeg/ffprobe not in bin/");
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().to_path_buf();
    let repo = Repository::new(root.join("omni.db")).unwrap();

    // Two frames 100,000,000 s apart: the probe reads a clip of about three
    // years, more than any disk holds, so the free space check, had it run
    // first, would have failed LOW_DISK.
    let source = root.join("attachments").join("1").join("source.mkv");
    std::fs::create_dir_all(source.parent().unwrap()).unwrap();
    let args: Vec<String> = [
        "-y", "-v", "error", "-f", "lavfi", "-i", "testsrc2=size=320x240:rate=25:duration=0.08", "-vf",
        "setpts=N*100000000/TB", "-fps_mode", "passthrough", "-c:v", "mjpeg",
    ]
    .iter()
    .map(|s| s.to_string())
    .chain([source.to_string_lossy().into_owned()])
    .collect();
    let made = omni_core::process::run(&ffmpeg, &args, omni_core::process::RunOpts::new(std::time::Duration::from_secs(60)))
        .await
        .unwrap();
    assert!(made.success, "could not build the long source");

    // The engine's ffmpeg does not exist: the loudness pass or the encode, had
    // either run, would have failed TRANSCODE_FAILED, not SOURCE_TOO_LONG.
    // The second route is on, and must not be taken.
    let engine = BroadcastEngine::new(
        repo.clone(),
        root.join("no-yt-dlp.exe"),
        root.join("no-ffmpeg.exe"),
        ffprobe,
        root.join("no-bmx.exe"),
        root.join("temp"),
        root.join("watchfolder"),
    )
    .with_second_route(true);

    let mut new = NewJob::new("attachment://m1@example.test/1", "1_ANNA_TEST", "ANNA");
    new.status = JobStatus::ManualDownload;
    new.extraction_method = Some("attachment".into());
    let id = repo.enqueue(&new, DEFAULT_DEDUP_WINDOW_HOURS).unwrap().job_id();
    assert!(repo.attach_source(id, &source.to_string_lossy()).unwrap());
    let job = repo.lease_job("w1", 180).unwrap().expect("leasable");
    assert_eq!(job.id, id);

    let e = engine
        .process_job_cancellable(job, "w1", None, None, None, None)
        .await
        .expect_err("a three-year source must fail");
    let text = format!("{e:#}");
    assert_eq!(code_in_text(&text), Some(ErrorCode::SourceTooLong), "{text}");
    assert!(text.contains("limit is 10800 s"), "{text}");
    assert_eq!(omni_broadcast::second_route::applies(&e), None, "{text}");
    assert!(!ErrorCode::SourceTooLong.is_retryable());

    let job_temp = root.join("temp").join("jobs").join(id.to_string());
    assert!(!job_temp.exists(), "the job's workspace is left behind: {job_temp:?}");

    let events = repo.get_job_events(id, 500).unwrap();
    assert!(
        events.iter().any(|ev| ev.level == "ERROR" && ev.message.contains(ErrorCode::SourceTooLong.as_str())),
        "{:?}",
        events.iter().map(|ev| (&ev.level, &ev.message)).collect::<Vec<_>>()
    );
    assert!(
        !events.iter().any(|ev| ev.message.contains("TRANSCODE_FAILED") || ev.message.contains("Not enough disk space")),
        "an encode or the free space check ran: {:?}",
        events.iter().map(|ev| &ev.message).collect::<Vec<_>>()
    );

    let row = repo.get_job(id).unwrap().expect("row");
    assert!(!row.status.is_terminal(), "the pipeline set a terminal status: {:?}", row.status);
    assert_eq!(row.lease_owner.as_deref(), Some("w1"), "the worker still holds it");
}
