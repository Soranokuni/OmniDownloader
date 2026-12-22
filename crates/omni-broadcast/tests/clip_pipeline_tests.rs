//! A long video through the real engine (P23.3): it waits instead of being
//! made, and the piece the desk chose is what goes on air. The engine's
//! longest source is set to 5 s, so a 10 s clip is "long". Needs the tools in
//! `bin/`; skipped with a visible warning without them.

use std::path::{Path, PathBuf};
use std::time::Duration;

use omni_broadcast::clip_gate::Why;
use omni_broadcast::errors::{code_in_text, ErrorCode};
use omni_broadcast::pipeline::{BroadcastEngine, DeliveryMode, RunOutcome};
use omni_broadcast::transcoder::{
    build_loudness_measure_args, build_plan_with_length, with_cut, with_gpu_decode, with_loudness_cut, LoudnessTarget, Transcoder,
};
use omni_core::clip::{clip_dir, kept_source, ClipDecision, Cut};
use omni_core::config::{ClipConfig, LiveClip};
use omni_core::models::{Job, JobStatus, NewJob};
use omni_core::process::{run, RunOpts};
use omni_core::repository::Repository;

const OWNER: &str = "host:1:0";

fn bin(name: &str) -> Option<PathBuf> {
    let p = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../bin").join(format!("{name}.exe"));
    p.exists().then_some(p)
}

struct Tools {
    ffmpeg: PathBuf,
    ffprobe: PathBuf,
    bmx: PathBuf,
}

fn tools() -> Option<Tools> {
    let found = (|| Some(Tools { ffmpeg: bin("ffmpeg")?, ffprobe: bin("ffprobe")?, bmx: bin("bmxtranswrap")? }))();
    if found.is_none() {
        eprintln!("WARNING: skipping the long-video pipeline tests -- ffmpeg/ffprobe/bmxtranswrap not in bin/");
    }
    found
}

struct Rig {
    _dir: tempfile::TempDir,
    root: PathBuf,
    repo: Repository,
    engine: BroadcastEngine,
}

fn rig(t: &Tools, ask_over_mins: Option<u32>) -> Rig {
    rig_up_to(t, ask_over_mins, 5.0)
}

fn rig_up_to(t: &Tools, ask_over_mins: Option<u32>, max_secs: f64) -> Rig {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().to_path_buf();
    let repo = Repository::new(root.join("omni.db")).unwrap();
    std::fs::create_dir_all(root.join("watchfolder")).unwrap();
    let mut engine = BroadcastEngine::new(
        repo.clone(),
        root.join("no-such-yt-dlp.exe"),
        t.ffmpeg.clone(),
        t.ffprobe.clone(),
        t.bmx.clone(),
        root.join("temp"),
        root.join("watchfolder"),
    )
    .with_archive(Some(omni_core::archive::ArchiveSettings::new(root.join("archive"), 14)))
    .with_second_route(true)
    .with_max_source_secs(max_secs);
    if let Some(mins) = ask_over_mins {
        engine = engine.with_clip_gate(LiveClip::new(ClipConfig { ask_over_mins: mins }));
    }
    Rig { _dir: dir, root, repo, engine }
}

/// 10 s at 25 fps. The picture's halves say the frame's number: 30 + 10 per 20
/// frames on the left, 30 + 10 per frame on the right. The sound is a tone,
/// loud up to 4.5 s and 20 dB lower after, silent from 6.0 to 6.2 s. One key
/// frame, so a seek has to decode up to its place.
async fn make_long(ffmpeg: &Path, path: &Path) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let args: Vec<String> = [
        "-y", "-v", "error", "-f", "lavfi", "-i",
        "color=c=gray:size=320x180:rate=25:duration=10,format=yuv420p,geq=lum='if(lt(X,W/2),30+10*floor(N/20),30+10*mod(N,20))':cb=128:cr=128",
        "-f", "lavfi", "-i",
        "aevalsrc='if(lt(t,4.5),0.5,0.05)*(1-between(t,6,6.2))*sin(2*PI*1000*t)':s=48000:d=10",
        "-c:v", "libx264", "-preset", "veryfast", "-crf", "12", "-g", "500", "-keyint_min", "500", "-sc_threshold", "0",
        "-pix_fmt", "yuv420p", "-c:a", "aac", "-b:a", "192k",
    ]
    .iter()
    .map(|s| s.to_string())
    .chain([path.to_string_lossy().into_owned()])
    .collect();
    assert!(run(ffmpeg, &args, RunOpts::new(Duration::from_secs(120))).await.unwrap().success, "could not build the clip");
}

fn queue(r: &Rig, url: &str) -> Job {
    let id = r.repo.enqueue(&NewJob::new(url, "1_SEED_LONG", "SEED"), 0).unwrap().job_id();
    lease(r, id)
}

fn lease(r: &Rig, id: i64) -> Job {
    assert!(r.repo.lease_job_by_id(id, OWNER, 180).unwrap());
    r.repo.get_job(id).unwrap().unwrap()
}

/// A run whose source is in the job's workspace, as a download's is.
async fn run_from_archive(r: &Rig, t: &Tools, job: &Job) -> anyhow::Result<Option<RunOutcome>> {
    let archived = r.root.join("archive").join("2026").join("first.mp4");
    if !archived.exists() {
        make_long(&t.ffmpeg, &archived).await;
    }
    r.engine.process_reused(job, OWNER, 1, &archived, None).await
}

/// `f` output of one ffmpeg run, written to a file in `dir`.
async fn raw(ffmpeg: &Path, src: &Path, dir: &Path, options: &[&str]) -> Vec<u8> {
    let out = dir.join("raw.bin");
    let src = src.to_string_lossy();
    let args: Vec<String> = ["-y", "-v", "error", "-i", src.as_ref()]
        .iter()
        .chain(options)
        .map(|s| s.to_string())
        .chain([out.to_string_lossy().into_owned()])
        .collect();
    assert!(run(ffmpeg, &args, RunOpts::new(Duration::from_secs(120))).await.unwrap().success);
    std::fs::read(&out).unwrap()
}

/// The source frame each frame of `video` shows.
async fn frame_numbers(ffmpeg: &Path, video: &Path, dir: &Path) -> Vec<i64> {
    let luma = raw(ffmpeg, video, dir, &["-map", "0:v:0", "-vf", "scale=4:2:flags=area,format=yuv422p,extractplanes=y", "-f", "rawvideo"]).await;
    let step = |v: u8| ((f64::from(v) - 30.0) / 10.0).round() as i64;
    luma.chunks(8).map(|f| step(f[0]) * 20 + step(f[3])).collect()
}

/// The first audio track's loudness per 10 ms (mean of the absolute samples).
async fn levels(ffmpeg: &Path, video: &Path, dir: &Path) -> Vec<f64> {
    let pcm = raw(ffmpeg, video, dir, &["-map", "0:a:0", "-ar", "48000", "-ac", "1", "-f", "s16le"]).await;
    let samples: Vec<f64> = pcm.as_chunks::<2>().0.iter().map(|b| f64::from(i16::from_le_bytes(*b)).abs()).collect();
    samples.chunks(480).map(|c| c.iter().sum::<f64>() / c.len() as f64).collect()
}

/// The whole way: the long video waits with its source kept, the desk takes
/// 5.0 to 8.0 s, and exactly that is delivered from the kept file.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_chosen_piece_is_what_goes_on_air() {
    let Some(t) = tools() else { return };
    let r = rig(&t, Some(180));
    let temp = r.root.join("temp");
    let job = queue(&r, "https://site.example/long");
    let id = job.id;

    let Some(RunOutcome::ClipWait(wait)) = run_from_archive(&r, &t, &job).await.unwrap() else {
        panic!("a video over the limit was not held back");
    };
    assert_eq!((wait.source.as_deref(), wait.source_ms, wait.why), (Some("source.mp4"), 10_000, Why::Long));
    assert!(std::fs::read_dir(r.root.join("watchfolder")).unwrap().next().is_none(), "delivered without a choice");
    assert!(!temp.join("jobs").join(id.to_string()).exists(), "the workspace is left behind");
    assert!(!r.repo.get_job(id).unwrap().unwrap().status.is_terminal(), "the pipeline set a terminal status");
    assert!(r.repo.wait_for_clip(id, OWNER, wait.source.as_deref(), wait.source_secs(), &wait.message()).unwrap());

    assert!(r.repo.decide_clip(id, ClipDecision::Piece(Cut::new(5000, 8000, 5000).unwrap()), "anna").unwrap());
    let job = lease(&r, id);
    let kept = kept_source(&temp, &job).expect("the kept source");
    let size = std::fs::metadata(&kept).unwrap().len();
    assert_eq!(r.engine.process_kept(job, OWNER, kept, None).await.unwrap(), RunOutcome::Delivered);

    let mxf = r.root.join("watchfolder").join("1_SEED_LONG.mxf");
    let frames = frame_numbers(&t.ffmpeg, &mxf, &r.root).await;
    assert_eq!(frames, (125..200).collect::<Vec<i64>>(), "not the chosen frames");
    let levels = levels(&t.ffmpeg, &mxf, &r.root).await;
    let tone = levels[10..90].iter().sum::<f64>() / 80.0;
    assert!(levels[..10].iter().all(|l| *l > tone * 0.7), "the sound does not start with the picture: {:?}", &levels[..10]);
    let gap: Vec<usize> = (0..levels.len()).filter(|i| levels[*i] < tone * 0.2).collect();
    assert!((98..=102).contains(gap.first().unwrap()) && (118..=122).contains(gap.last().unwrap()), "out of sync: {gap:?}");

    let row = r.repo.get_job(id).unwrap().unwrap();
    assert!((row.duration_secs - 3.0).abs() < 0.001, "{:?}", row.duration_secs);
    assert!(row.compliance_json.is_some_and(|c| c.contains("\"pass\":true")));
    assert!(!clip_dir(&temp, id).exists(), "the kept source is left behind");
    let archived = PathBuf::from(r.repo.archived_source(id).unwrap().expect("archived"));
    assert_eq!(std::fs::metadata(archived).unwrap().len(), size, "the archive must keep the whole video");

    // R128 of the piece alone: a tone of peak A in both channels reads 20 log A
    // LUFS. Measured with the source's loud start it would be 15 dB lower.
    let lufs = 20.0 * (tone * std::f64::consts::FRAC_PI_2 / 32768.0).log10();
    assert!((lufs - LoudnessTarget::default().lufs).abs() < 1.0, "the piece is at {lufs:.1} LUFS");
}

/// Off, and in engines nobody turned it on in, a source over the maximum is
/// refused as it was; a held one is not asked about.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn only_the_daemons_gate_asks() {
    let Some(t) = tools() else { return };
    for limit in [None, Some(0)] {
        let r = rig(&t, limit);
        let job = queue(&r, "https://site.example/long");
        let e = run_from_archive(&r, &t, &job).await.expect_err("refused");
        assert_eq!(code_in_text(&format!("{e:#}")), Some(ErrorCode::SourceTooLong));
        assert!(!clip_dir(&r.root.join("temp"), job.id).exists());
    }
}

/// An attachment is not moved; it waits, and the whole over the maximum is refused.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_attachment_waits_where_it_is_and_a_held_run_is_not_asked() {
    let Some(t) = tools() else { return };
    let r = rig(&t, Some(180));
    let source = r.root.join("attachments").join("source.mp4");
    make_long(&t.ffmpeg, &source).await;
    let mut new = NewJob::new("attachment://m1@site.example/1", "1_SEED_LONG", "SEED");
    new.status = JobStatus::ManualDownload;
    let id = r.repo.enqueue(&new, 0).unwrap().job_id();
    assert!(r.repo.attach_source(id, &source.to_string_lossy()).unwrap());

    let hold = DeliveryMode::Hold { hold_hours: 24, held_max_bytes: 1 << 30 };
    let e = r.engine.process_job_mode(lease(&r, id), OWNER, None, None, None, None, hold).await.expect_err("5 s is the most");
    assert_eq!(code_in_text(&format!("{e:#}")), Some(ErrorCode::SourceTooLong), "a held run is as before");

    let job = r.repo.get_job(id).unwrap().unwrap();
    let got = r.engine.process_job_mode(job, OWNER, None, None, None, None, DeliveryMode::Deliver).await.unwrap();
    let RunOutcome::ClipWait(wait) = got else { panic!("{got:?}") };
    assert_eq!(wait.source, None);
    assert!(source.is_file(), "the only copy of an attachment was moved");
    assert!(r.repo.wait_for_clip(id, OWNER, None, wait.source_secs(), "long").unwrap());

    // A piece past the end of the file that is there now: asked again, nothing made.
    assert!(r.repo.decide_clip(id, ClipDecision::Piece(Cut::new(9000, 13_000, 5000).unwrap()), "anna").unwrap());
    let got = r.engine.process_job_mode(lease(&r, id), OWNER, None, None, None, None, DeliveryMode::Deliver).await.unwrap();
    assert!(matches!(&got, RunOutcome::ClipWait(w) if w.why == Why::Shorter), "{got:?}");
    assert!(r.repo.wait_for_clip(id, OWNER, None, 10.0, "shorter").unwrap());

    // The new choice is cut from the attachment, half a second over its end.
    assert!(r.repo.decide_clip(id, ClipDecision::Piece(Cut::new(8000, 10_520, 5000).unwrap()), "anna").unwrap());
    let got = r.engine.process_job_mode(lease(&r, id), OWNER, None, None, None, None, DeliveryMode::Deliver).await.unwrap();
    assert_eq!(got, RunOutcome::Delivered);
    let mxf = r.root.join("watchfolder").join("1_SEED_LONG.mxf");
    assert_eq!(frame_numbers(&t.ffmpeg, &mxf, &r.root).await, (200..250).collect::<Vec<i64>>());
    assert!(source.is_file());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_run_that_lost_its_lease_keeps_nothing() {
    let Some(t) = tools() else { return };
    let r = rig(&t, Some(180));
    let job = queue(&r, "https://site.example/long");
    let token = tokio_util::sync::CancellationToken::new();
    // Taken away between the download and the gate: the stage change is refused.
    r.repo.cancel_job(job.id).unwrap();
    token.cancel();
    assert!(run_from_archive(&r, &t, &job).await.is_err());
    assert!(!clip_dir(&r.root.join("temp"), job.id).exists());
}

/// A piece of a transport stream (no index, a start time that is not zero)
/// starts on its frame too, picture and sound.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_piece_of_a_transport_stream_starts_on_its_frame() {
    let Some(t) = tools() else { return };
    let dir = tempfile::tempdir().unwrap();
    for name in ["long.ts", "long.mkv"] {
        let source = dir.path().join(name);
        make_long(&t.ffmpeg, &source).await;
        let cut = Cut::new(5000, 7000, 10_000).unwrap();
        let tr = Transcoder::new(&t.ffmpeg, &t.ffprobe).with_piece(Some(cut));
        let probe = tr.probe_source(&source).await.unwrap().of_piece(&cut);
        let (mxf, secs) =
            tr.transcode_with_probe(1, &probe, &source, &dir.path().join("w"), &LoudnessTarget::default(), |_| {}).await.unwrap();
        assert_eq!(secs, 2.0);
        // A stream file's time starts with its sound, some 20 ms before the first picture.
        let frames = frame_numbers(&t.ffmpeg, &mxf, dir.path()).await;
        assert!((124..=125).contains(&frames[0]), "{name}: {frames:?}");
        assert_eq!(frames, (frames[0]..frames[0] + 50).collect::<Vec<i64>>(), "{name}");
        let levels = levels(&t.ffmpeg, &mxf, dir.path()).await;
        let gap: Vec<usize> = (0..levels.len()).filter(|i| levels[*i] < levels[50] * 0.2).collect();
        assert!((97..=103).contains(gap.first().unwrap()) && (117..=123).contains(gap.last().unwrap()), "{name} out of sync: {gap:?}");
    }
}

/// A piece after the end of the sound is delivered silent, not failed.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_piece_after_the_sound_ends_is_made_silent() {
    let Some(t) = tools() else { return };
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("short_sound.mp4");
    let args: Vec<String> = [
        "-y", "-v", "error", "-f", "lavfi", "-i", "testsrc2=size=320x180:rate=25:duration=8", "-f", "lavfi", "-i",
        "sine=frequency=1000:sample_rate=48000:duration=2", "-c:v", "libx264", "-pix_fmt", "yuv420p", "-c:a", "aac",
    ]
    .iter()
    .map(|s| s.to_string())
    .chain([source.to_string_lossy().into_owned()])
    .collect();
    assert!(run(&t.ffmpeg, &args, RunOpts::new(Duration::from_secs(60))).await.unwrap().success);
    let cut = Cut::new(4000, 6000, 10_000).unwrap();
    let tr = Transcoder::new(&t.ffmpeg, &t.ffprobe).with_piece(Some(cut));
    let probe = tr.probe_source(&source).await.unwrap().of_piece(&cut);
    let (mxf, _) = tr.transcode_with_probe(1, &probe, &source, &dir.path().join("w"), &LoudnessTarget::default(), |_| {}).await.unwrap();
    let levels = levels(&t.ffmpeg, &mxf, dir.path()).await;
    assert!(levels.len() >= 199 && levels.iter().all(|l| *l < 2.0));
}

fn after<'a>(args: &'a [String], flag: &str) -> Option<&'a str> {
    args.iter().position(|a| a == flag).and_then(|i| args.get(i + 1)).map(String::as_str)
}

/// The seek belongs to the source, the first input, with and without GPU
/// decoding; the plan is otherwise the one of a source as long as the piece.
/// Negative control: without `with_loudness_cut` the loudness is the whole video's.
#[test]
fn a_cut_only_adds_options_of_the_source() {
    let probe: omni_broadcast::probe::SourceProbe = serde_json::from_value(serde_json::json!({
        "duration_secs": 5000.0, "size_bytes": 1, "audio_stream_count": 1,
        "video": { "index": 0, "codec": "h264", "width": 1280, "height": 720, "fps": 25.0, "scan": "Progressive", "pix_fmt": "yuv420p" },
        "audio": { "index": 1, "codec": "aac", "channels": 2, "channel_layout": "stereo", "sample_rate": 48000, "language": null, "is_default": true }
    }))
    .unwrap();
    let cut = Cut::new(750_000, 945_040, 10_800_000).unwrap();
    let (src, out) = (Path::new("C:/t/s.mp4"), Path::new("C:/t/o.mxf"));
    let length = omni_broadcast::probe::LengthProof::Proven(cut.len_secs());
    let plain = build_plan_with_length(&probe, &LoudnessTarget::default(), None, &length, src, out).args;
    let args = with_cut(&plain, &cut, "mov,mp4,m4a,3gp,3g2,mj2");
    let at = args.iter().position(|a| a == "-ss").unwrap();
    assert_eq!(args[at..at + 4], ["-ss", "750.00", "-i", "C:/t/s.mp4"]);
    assert_eq!(after(&args, "-t"), Some("195.04"));
    assert_eq!(args.iter().filter(|a| *a == "-t" || *a == "-ss").count(), 2);
    let mut rest = args.clone();
    rest.drain(at..at + 2);
    assert_eq!(rest, plain);
    // A transport stream is opened earlier, and the lead is dropped at the output.
    let ts = with_cut(&plain, &cut, "mpegts");
    assert_eq!(after(&ts, "-ss"), Some("738.00"));
    let t = ts.iter().position(|a| a == "-t").unwrap();
    assert_eq!(ts[t - 2..t + 2], ["-ss", "12.00", "-t", "195.04"]);

    let gpu = with_gpu_decode(&args);
    let at = gpu.iter().position(|a| a == "-ss").unwrap();
    assert_eq!(gpu[at..at + 9], ["-ss", "750.00", "-xerror", "-v", "level+warning", "-hwaccel", "d3d11va", "-i", "C:/t/s.mp4"]);

    let whole = build_loudness_measure_args(&probe, &LoudnessTarget::default(), src).unwrap();
    let args = with_loudness_cut(&whole, &cut);
    let at = args.iter().position(|a| a == "-ss").unwrap();
    assert_eq!(args[at..at + 6], ["-ss", "750.00", "-t", "195.04", "-i", "C:/t/s.mp4"]);
}

/// Seconds of a tiny picture with few frames.
async fn make_plain(ffmpeg: &Path, path: &Path, secs: u32) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let input = format!("color=c=gray:size=64x48:rate=25:duration={secs}");
    let out = path.to_string_lossy();
    let args = ["-y", "-v", "error", "-f", "lavfi", "-i", &input, "-c:v", "libx264", "-preset", "ultrafast", "-pix_fmt", "yuv420p", out.as_ref()];
    assert!(run(ffmpeg, args, RunOpts::new(Duration::from_secs(60))).await.unwrap().success);
}

/// The whole of a 70 s video was chosen, its kept file went, and the link now
/// gives 90 s: that is another video, and nobody chose it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_choice_is_not_applied_to_another_video_of_the_link() {
    let Some(t) = tools() else { return };
    let r = rig_up_to(&t, Some(1), 10_800.0);
    let archived = r.root.join("archive").join("2026").join("first.mp4");
    make_plain(&t.ffmpeg, &archived, 70).await;
    let job = queue(&r, "https://site.example/long");
    let id = job.id;
    let Some(RunOutcome::ClipWait(wait)) = run_from_archive(&r, &t, &job).await.unwrap() else { panic!("not asked") };
    assert!(r.repo.wait_for_clip(id, OWNER, wait.source.as_deref(), wait.source_secs(), &wait.message()).unwrap());
    assert!(r.repo.decide_clip(id, ClipDecision::Whole, "anna").unwrap());

    std::fs::remove_dir_all(clip_dir(&r.root.join("temp"), id)).unwrap();
    make_plain(&t.ffmpeg, &archived, 90).await;
    let job = lease(&r, id);
    let got = run_from_archive(&r, &t, &job).await.unwrap();
    assert!(matches!(&got, Some(RunOutcome::ClipWait(w)) if w.why == Why::OtherLength && w.source_ms == 90_000), "{got:?}");

    // The same from a locker page, whose file the browser fetched again.
    std::fs::remove_dir_all(clip_dir(&r.root.join("temp"), id)).unwrap();
    let fetched = omni_core::locker::capture_dir(&r.root.join("temp"), id).join("again.mp4");
    make_plain(&t.ffmpeg, &fetched, 90).await;
    let mut captured = job.clone();
    captured.url = omni_core::locker::CAPTURE_URL.to_string();
    captured.source_path = Some(fetched.to_string_lossy().into_owned());
    let got = r.engine.process_job_mode(captured, OWNER, None, None, None, None, DeliveryMode::Deliver).await.unwrap();
    assert!(matches!(&got, RunOutcome::ClipWait(w) if w.why == Why::OtherLength && w.source_ms == 90_000), "{got:?}");
    assert!(std::fs::read_dir(r.root.join("watchfolder")).unwrap().next().is_none(), "delivered a video nobody chose");
}

/// A Matroska written as a live stream says no length: what is made of it
/// does, and it waits as any long video. Its choice is then made from the kept
/// file, and not asked about again.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_video_that_does_not_say_its_length_is_not_delivered_unasked() {
    let Some(t) = tools() else { return };
    let r = rig(&t, Some(180));
    let full = r.root.join("full.mkv");
    make_long(&t.ffmpeg, &full).await;
    let archived = r.root.join("archive").join("2026").join("first.mkv");
    std::fs::create_dir_all(archived.parent().unwrap()).unwrap();
    let (from, to) = (full.to_string_lossy(), archived.to_string_lossy());
    let args = ["-v", "error", "-i", from.as_ref(), "-c", "copy", "-live", "1", to.as_ref()];
    assert!(run(&t.ffmpeg, args, RunOpts::new(Duration::from_secs(60))).await.unwrap().success);
    let probe = omni_broadcast::probe::probe(&t.ffprobe, &archived).await.unwrap();
    assert_eq!(probe.duration_secs, 0.0, "the test file says its length");

    let job = queue(&r, "https://site.example/long");
    let id = job.id;
    let got = r.engine.process_reused(&job, OWNER, 1, &archived, None).await.unwrap();
    let watch = || std::fs::read_dir(r.root.join("watchfolder")).unwrap().count();
    assert_eq!(watch(), 0, "a long video went to Dalet unasked");
    let Some(RunOutcome::ClipWait(wait)) = got else { panic!("{got:?}") };
    assert!((wait.source_ms - 10_000).abs() <= 80 && wait.source.as_deref() == Some("source.mkv"), "{wait:?}");
    assert!(!r.root.join("temp").join("jobs").join(id.to_string()).exists(), "the encode was not dropped");
    assert!(r.repo.wait_for_clip(id, OWNER, wait.source.as_deref(), wait.source_secs(), &wait.message()).unwrap());

    assert!(r.repo.decide_clip(id, ClipDecision::Piece(Cut::new(5000, 8000, 5000).unwrap()), "anna").unwrap());
    let job = lease(&r, id);
    let kept = kept_source(&r.root.join("temp"), &job).unwrap();
    assert_eq!(r.engine.process_kept(job, OWNER, kept, None).await.unwrap(), RunOutcome::Delivered);
    let frames = frame_numbers(&t.ffmpeg, &r.root.join("watchfolder").join("1_SEED_LONG.mxf"), &r.root).await;
    assert_eq!(frames.len(), 75);
    assert!((124..=126).contains(&frames[0]), "{frames:?}");
}
