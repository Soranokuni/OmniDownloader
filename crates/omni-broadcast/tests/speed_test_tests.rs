//! P22.6: the speed test's order, limits and record, on a bench that encodes
//! nothing; the encoder slots it takes; and GPU decoding with its software
//! rerun, on clips of about a second.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{anyhow, Result};
use async_trait::async_trait;
use omni_broadcast::pipeline::EncoderSlots;
use omni_broadcast::speed_bench::ToolBench;
use omni_broadcast::speed_test::{
    decide, startup_sweep, Bench, Clip, Encoded, Ended, Refusal, SpeedTest, StepKind, StepResult, Ticket, Tuning,
};
use omni_broadcast::transcoder::{gpu_decodes, gpu_run_error, with_gpu_decode, EncodeNote, LoudnessTarget, Transcoder};
use omni_core::config::{GpuDecode, LivePerformance, PerformanceConfig};
use omni_core::process::{run, RunOpts};
use tokio_util::sync::CancellationToken;

fn tuning(at_once: usize) -> Tuning {
    Tuning { max_concurrent_transcodes: at_once }
}

fn step(kind: StepKind, gpu: bool, speed: Option<f64>) -> StepResult {
    StepResult { kind, gpu, speed, minutes_for_ten: None, gpu_failed: false }
}

fn results(one: f64, gpu: Option<f64>, two: f64) -> Vec<StepResult> {
    vec![
        step(StepKind::Present, false, Some(one)),
        step(StepKind::OtherGpu, true, gpu),
        step(StepKind::Two, false, Some(two)),
        step(StepKind::HalfCpu, false, Some(one * 0.6)),
    ]
}

/// The threshold just below and at it, and results that are not whole.
#[test]
fn the_results_decide_the_encodes_at_once() {
    let now = tuning(2);
    assert_eq!(decide(&results(4.0, Some(4.4), 4.59), now), tuning(1), "just below 15 %");
    assert_eq!(decide(&results(4.0, Some(4.4), 4.60), now), tuning(2), "15 % more work");
    assert_eq!(decide(&results(4.0, Some(9.0), 40.0), now), tuning(2), "never more than two");
    assert_eq!(decide(&results(4.0, None, 5.0), tuning(1)), tuning(2), "the GPU step may be missing its number");

    for missing in 0..4 {
        let mut part = results(4.0, Some(3.0), 4.0);
        part.remove(missing);
        assert_eq!(decide(&part, now), now, "step {missing} missing");
    }
    assert_eq!(decide(&results(0.0, Some(3.0), 4.0), now), now);
    assert_eq!(decide(&results(4.0, Some(3.0), f64::NAN), now), now);
}

/// Encodes nothing: says how long each step "took", and can wait or fail.
struct Fake {
    /// What was asked for, in order: (GPU, CPU share, at once).
    asked: Mutex<Vec<(bool, i64, usize)>>,
    gpu_testable: bool,
    /// From this step on, wait until stopped.
    hang_at: Option<usize>,
    fail_at: Option<usize>,
    slots: EncoderSlots,
    /// Encodes that found a free encoder slot beside them.
    free_slot_seen: AtomicUsize,
}

impl Fake {
    fn new(slots: &EncoderSlots) -> Self {
        Self { asked: Mutex::default(), gpu_testable: true, hang_at: None, fail_at: None, slots: slots.clone(), free_slot_seen: AtomicUsize::new(0) }
    }
}

#[async_trait]
impl Bench for Fake {
    async fn pc(&self) -> String {
        "PC-A".into()
    }
    async fn make_clip(&self, dir: &Path, _stop: &CancellationToken) -> Result<Clip> {
        let path = dir.join("clip.mp4");
        tokio::fs::write(&path, b"clip").await?;
        Ok(Clip { path, secs: 12.0, gpu_testable: self.gpu_testable })
    }
    async fn encode(&self, _dir: &Path, clip: &Clip, settings: PerformanceConfig, count: usize, stop: &CancellationToken) -> Result<Encoded> {
        assert!(clip.path.is_file(), "the folder went away under the test");
        let gpu = settings.gpu_decode == GpuDecode::Auto;
        let nth = {
            let mut asked = self.asked.lock().unwrap();
            asked.push((gpu, settings.cpu_percent, count));
            asked.len()
        };
        if self.slots.try_take_all().is_some() {
            self.free_slot_seen.fetch_add(1, Ordering::SeqCst);
        }
        if self.fail_at == Some(nth) {
            return Err(anyhow!("the encoder broke"));
        }
        if self.hang_at.is_some_and(|n| nth >= n) {
            stop.cancelled().await;
            return Err(anyhow!("killed"));
        }
        let secs = match (gpu, count, settings.cpu_percent) {
            (true, 1, _) => 2.0, // 6 x
            (_, 2, _) => 5.0,    // 4.8 x together
            (_, _, 50) => 4.0,
            _ => 3.0, // 4 x
        };
        Ok(Encoded { wall: Duration::from_secs_f64(secs), gpu_failed: false, frames: (count == 1).then(|| "same".into()) })
    }
}

struct Rig {
    dir: tempfile::TempDir,
    slots: EncoderSlots,
    fake: Arc<Fake>,
    test: Arc<SpeedTest>,
    jobs: Arc<AtomicBool>,
}

fn rig(change: impl FnOnce(&mut Fake)) -> Rig {
    let dir = tempfile::tempdir().unwrap();
    let slots = EncoderSlots::new(2);
    let mut fake = Fake::new(&slots);
    change(&mut fake);
    let fake = Arc::new(fake);
    let test = SpeedTest::new(fake.clone(), dir.path(), dir.path().join("data").join("performance.json"), slots.clone())
        .with_limit(Duration::from_secs(30));
    Rig { dir, slots, fake, test: Arc::new(test), jobs: Arc::default() }
}

impl Rig {
    fn begin(&self) -> std::result::Result<Ticket, Refusal> {
        let jobs = self.jobs.clone();
        self.test.begin(Arc::new(move || jobs.load(Ordering::SeqCst)))
    }
    fn folder(&self) -> PathBuf {
        self.dir.path().join("speed_test")
    }
    fn assert_over(&self) {
        assert!(!self.folder().exists(), "the folder was left");
        assert!(!self.test.progress().running);
        assert!(self.slots.try_take_all().is_some(), "an encoder slot was kept");
    }
    async fn until_step(&self, n: usize) {
        for _ in 0..500 {
            if self.fake.asked.lock().unwrap().len() >= n {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("step {n} never came");
    }
}

#[tokio::test]
async fn the_four_steps_run_in_order_with_no_encoder_free_for_a_job() {
    let r = rig(|_| {});
    let settings = PerformanceConfig { cpu_percent: 75, ..PerformanceConfig::default() };
    let (folder, slots) = (r.folder(), r.slots.clone());
    let report = r.begin().unwrap().run(settings, |report| async move {
        assert!(!folder.exists(), "the folder is gone before the result is used");
        assert!(slots.try_take_all().is_none(), "the slots are held until the result is applied");
        report
    });
    let report = report.await.unwrap();
    assert_eq!(*r.fake.asked.lock().unwrap(), [(false, 75, 1), (true, 75, 1), (false, 75, 2), (false, 50, 1)]);
    assert_eq!(r.fake.free_slot_seen.load(Ordering::SeqCst), 0, "a job could have encoded beside the test");
    let speeds: Vec<_> = report.steps.iter().map(|s| s.speed.unwrap()).collect();
    assert_eq!(speeds, [4.0, 6.0, 4.8, 3.0]);
    assert_eq!(report.steps[0].minutes_for_ten, Some(2.5));
    assert_eq!(report.frames_identical, Some(true));
    assert_eq!((report.was, report.recommended), (tuning(2), tuning(2)));
    assert_eq!(report.hardware, "PC-A; share 75 %");
    r.assert_over();
    assert_eq!(r.test.progress().ended, None);
}

/// Without an H.264 clip the GPU step is left out.
#[tokio::test]
async fn without_an_h264_clip_the_gpu_part_is_skipped() {
    let r = rig(|f| f.gpu_testable = false);
    let report = r.begin().unwrap().run(PerformanceConfig::default(), |x| async { x }).await.unwrap();
    assert!(report.gpu_skipped && report.steps[1].speed.is_none(), "{report:?}");
    assert_eq!(r.fake.asked.lock().unwrap().len(), 3);
    assert_eq!(report.recommended, tuning(2));
}

/// The test and a job never encode at once: refused while a slot is in use,
/// while a job waits or runs, and while another test runs.
#[tokio::test]
async fn the_test_is_refused_while_a_job_or_another_test_runs() {
    let r = rig(|f| f.hang_at = Some(1));
    let job = r.slots.clone();
    let encoding = {
        // One of the two slots, as a job takes it.
        job.resize(1);
        job.try_take_all().unwrap()
    };
    job.resize(2);
    assert_eq!(r.begin().err(), Some(Refusal::Jobs), "one of two slots is a job's");
    drop(encoding);
    r.jobs.store(true, Ordering::SeqCst);
    assert_eq!(r.begin().err(), Some(Refusal::Jobs), "a job waits");
    assert!(r.slots.try_take_all().is_some(), "a refusal kept the slots");
    r.jobs.store(false, Ordering::SeqCst);

    let first = r.begin().unwrap();
    assert_eq!(r.begin().err(), Some(Refusal::AlreadyRunning));
    assert!(r.slots.try_take_all().is_none(), "a job can encode beside the test");
    drop(first);
    r.assert_over();
}

/// A job that arrives, the admin's cancel, the limit and a broken encoder: each
/// ends the test, `then` never runs, and folder, slots and mark are gone.
#[tokio::test]
async fn a_test_that_does_not_end_well_has_no_result() {
    for (what, want) in [("job", Ended::JobArrived), ("cancel", Ended::Cancelled), ("limit", Ended::TimedOut), ("broken", Ended::Failed(String::new()))] {
        let mut r = rig(|f| {
            f.hang_at = Some(3);
            f.fail_at = (what == "broken").then_some(2);
        });
        if what == "limit" {
            let slots = r.slots.clone();
            let record = r.dir.path().join("data").join("performance.json");
            r.test = Arc::new(SpeedTest::new(r.fake.clone(), r.dir.path(), record, slots).with_limit(Duration::from_millis(700)));
        }
        let ticket = r.begin().unwrap();
        let running = tokio::spawn(ticket.run(PerformanceConfig::default(), |_| async { panic!("a result was used") }));
        if what == "job" || what == "cancel" {
            r.until_step(3).await;
            assert!(r.folder().exists());
            assert_eq!(r.test.progress().step, 3);
            if what == "job" {
                r.jobs.store(true, Ordering::SeqCst);
            } else {
                assert!(r.test.cancel());
            }
        }
        let ended = tokio::time::timeout(Duration::from_secs(10), running).await.expect(what).unwrap();
        let ended: Ended = match ended {
            Err(e) => e,
            Ok(()) => unreachable!(),
        };
        assert_eq!(ended.as_str(), want.as_str(), "{what}: {ended:?}");
        assert_eq!(r.test.progress().ended, Some(want.as_str()));
        assert!(!r.dir.path().join("data").exists(), "{what}: something was written");
        r.assert_over();
        assert!(!r.test.cancel(), "nothing left to cancel");
    }
}

/// A daemon stopped during the test leaves the folder; the next start removes it.
#[test]
fn the_next_start_removes_the_folder_of_a_test_cut_short() {
    let dir = tempfile::tempdir().unwrap();
    let left = dir.path().join("speed_test").join("encode0");
    std::fs::create_dir_all(&left).unwrap();
    std::fs::write(left.join("0_transcode.mxf"), b"half").unwrap();
    std::fs::create_dir_all(dir.path().join("jobs").join("7")).unwrap();
    startup_sweep(dir.path());
    assert!(!dir.path().join("speed_test").exists());
    assert!(dir.path().join("jobs").join("7").exists(), "only the test's own folder");
    startup_sweep(dir.path()); // nothing there is fine
}

/// The record survives a restart; one that cannot be read starts again.
#[test]
fn the_record_is_kept_and_a_broken_one_starts_again() {
    let r = rig(|_| {});
    r.test.update_record(|rec| rec.tries = 2).unwrap();
    r.test.update_record(|rec| rec.tuned_encodes = Some(1)).unwrap();
    let rec = r.test.record();
    assert_eq!((rec.tries, rec.tuned_encodes), (2, Some(1)));
    let file = r.dir.path().join("data").join("performance.json");
    std::fs::write(&file, r#"{"tries":1,"later_field":5}"#).unwrap();
    assert_eq!(r.test.record().tries, 1, "a field this version does not know");
    std::fs::write(&file, "{ half").unwrap();
    assert_eq!(r.test.record(), Default::default());
}

/// The number of slots changes live: growing is at once, shrinking never
/// stops an encode, and a growth before the shrink took effect adds up.
#[tokio::test]
async fn the_encoder_slots_grow_and_shrink_without_stopping_an_encode() {
    let slots = EncoderSlots::new(1);
    let running = slots.try_take_all().unwrap();
    slots.resize(2);
    let second = tokio::time::timeout(Duration::from_secs(5), async {
        // All of two while one is held is refused; the second alone is free.
        assert!(slots.try_take_all().is_none());
        slots.resize(1); // takes the free one back at once
        slots.resize(2);
        slots.clone()
    })
    .await
    .unwrap();
    drop(running);
    assert!(second.try_take_all().is_some(), "two slots");

    let both = slots.try_take_all().unwrap();
    slots.resize(1);
    assert_eq!(slots.total(), 1);
    drop(both);
    tokio::time::sleep(Duration::from_millis(50)).await;
    let one = slots.try_take_all().expect("one is left");
    slots.resize(2);
    slots.resize(1);
    tokio::task::yield_now().await;
    assert!(slots.try_take_all().is_none(), "the held one is the only one");
    drop(one);
    assert!(slots.try_take_all().is_some());
}

// ------------------------------------------------------------ GPU decoding

fn bin(name: &str) -> Option<PathBuf> {
    let p = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../bin").join(format!("{name}.exe"));
    p.exists().then(|| p.canonicalize().unwrap()).map(|p| PathBuf::from(p.to_string_lossy().trim_start_matches(r"\\?\")))
}

fn tools() -> Option<(PathBuf, PathBuf)> {
    let found = bin("ffmpeg").zip(bin("ffprobe"));
    if found.is_none() {
        eprintln!("WARNING: skipping GPU decoding tests -- ffmpeg/ffprobe not in bin/");
    }
    found
}

async fn clip(ffmpeg: &Path, out: &Path) {
    let args = [
        "-y", "-v", "error", "-f", "lavfi", "-i", "testsrc2=size=640x360:rate=25:duration=1.2", "-f", "lavfi", "-i",
        "sine=f=440:r=48000:d=1.2", "-c:v", "libx264", "-preset", "ultrafast", "-pix_fmt", "yuv420p", "-c:a", "aac", &out.to_string_lossy(),
    ]
    .map(String::from);
    let made = run(ffmpeg, args, RunOpts::new(Duration::from_secs(60))).await.unwrap();
    assert!(made.success, "{}", made.stderr_tail);
}

async fn frames(ffmpeg: &Path, mxf: &Path) -> String {
    let args = ["-v", "error", "-i", &mxf.to_string_lossy(), "-map", "0", "-f", "framemd5", "-"].map(String::from);
    let out = run(ffmpeg, args, RunOpts::new(Duration::from_secs(60)).capture_stdout()).await.unwrap();
    assert!(out.success && out.stdout.contains("0,"), "{out:?}");
    out.stdout
}

type Notes = Arc<Mutex<Vec<EncodeNote>>>;

fn noted(t: Transcoder) -> (Transcoder, Notes) {
    let notes: Notes = Arc::default();
    let sink = notes.clone();
    (t.with_notes(Arc::new(move |n| sink.lock().unwrap().push(n))), notes)
}

fn gpu_on() -> LivePerformance {
    LivePerformance::new(PerformanceConfig { gpu_decode: GpuDecode::Auto, ..PerformanceConfig::default() })
}

#[test]
fn gpu_decoding_is_asked_for_directly_before_the_source() {
    let args: Vec<String> = ["-y", "-protocol_whitelist", "file", "-i", "a.mp4", "-f", "lavfi", "-i", "x", "o.mxf"].map(String::from).to_vec();
    let got = with_gpu_decode(&args);
    assert_eq!(got[..9], ["-y", "-protocol_whitelist", "file", "-xerror", "-v", "level+warning", "-hwaccel", "d3d11va", "-i"]);
    assert_eq!(got[9..], args[4..], "nothing after the source's -i changes");
}

/// The same frames, picture and sound, with the source decoded on the GPU.
#[tokio::test]
async fn gpu_decoding_gives_the_same_frames() {
    let Some((ffmpeg, ffprobe)) = tools() else { return };
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("src.mp4");
    clip(&ffmpeg, &src).await;
    let (soft, _) = Transcoder::new(&ffmpeg, &ffprobe).transcode(1, &src, &dir.path().join("a"), |_| {}).await.unwrap();
    let (t, notes) = noted(Transcoder::new(&ffmpeg, &ffprobe).with_performance(gpu_on()));
    let (hard, _) = t.transcode(1, &src, &dir.path().join("b"), |_| {}).await.unwrap();
    let notes = notes.lock().unwrap().clone();
    assert!(matches!(notes[0], EncodeNote::Started { gpu: true, .. }), "{notes:?}");
    if notes.iter().any(|n| matches!(n, EncodeNote::GpuRetry { .. })) {
        eprintln!("WARNING: skipping the GPU frame comparison -- no GPU answers here");
        return;
    }
    assert_eq!(frames(&ffmpeg, &soft).await, frames(&ffmpeg, &hard).await);
}

/// An ffmpeg that does `on_gpu` when GPU decoding is asked for, and is the
/// real one otherwise.
fn shim(dir: &Path, ffmpeg: &Path, on_gpu: &str) -> PathBuf {
    let path = dir.join("ffmpeg-shim.cmd");
    let text = format!("@echo off\r\necho %* | findstr /C:d3d11va >nul && goto gpu\r\n\"{}\" %*\r\nexit /b %errorlevel%\r\n:gpu\r\n{on_gpu}\r\n", ffmpeg.display());
    std::fs::write(&path, text).unwrap();
    path
}

/// A GPU run that fails, and one that comes out short, are each run again in
/// software once: the file is the software one, the job is told, and after
/// three in a row GPU decoding is off for the next encode.
#[tokio::test]
async fn a_failed_or_short_gpu_encode_runs_again_in_software() {
    let Some((ffmpeg, ffprobe)) = tools() else { return };
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("src.mp4");
    let long = [
        "-y", "-v", "error", "-f", "lavfi", "-i", "testsrc2=size=320x180:rate=25:duration=3", "-c:v", "libx264", "-pix_fmt", "yuv420p", &src.to_string_lossy(),
    ]
    .map(String::from);
    assert!(run(&ffmpeg, long, RunOpts::new(Duration::from_secs(60))).await.unwrap().success);
    // One second of the three, as a decoder that gave up would leave.
    let one_sec = dir.path().join("one.mp4");
    clip(&ffmpeg, &one_sec).await;
    let (short, _) = Transcoder::new(&ffmpeg, &ffprobe).transcode(1, &one_sec, &dir.path().join("short"), |_| {}).await.unwrap();
    let work = dir.path().join("work");
    let out = work.join("1_transcode.mxf");
    let copy_short = format!("copy /y \"{}\" \"{}\" >nul\r\nexit /b 0", short.display(), out.display());

    let live = gpu_on();
    for (i, on_gpu) in ["exit /b 1", copy_short.as_str(), "exit /b 1"].into_iter().enumerate() {
        let (t, notes) = noted(Transcoder::new(shim(dir.path(), &ffmpeg, on_gpu), &ffprobe).with_performance(live.clone()));
        let (mxf, secs) = t.transcode(1, &src, &work, |_| {}).await.unwrap_or_else(|e| panic!("run {i}: {e:#}"));
        assert!((secs - 3.0).abs() < 0.1, "{secs}");
        let made = t.probe_source(&mxf).await.unwrap().duration_secs;
        assert!((made - 3.0).abs() < 0.1, "run {i} delivered {made} s");
        let kinds: Vec<_> = notes.lock().unwrap().iter().map(|n| match n {
            EncodeNote::Started { gpu, .. } => format!("start gpu={gpu}"),
            EncodeNote::GpuRetry { .. } => "retry".into(),
            EncodeNote::Finished { gpu, .. } => format!("done gpu={gpu}"),
        }).collect();
        assert_eq!(kinds, ["start gpu=true", "retry", "start gpu=false", "done gpu=false"], "run {i}");
    }
    assert_eq!(live.get().gpu_decode, GpuDecode::Off, "three in a row");
}

/// A source both ways cannot read is the source's failure: the error is the
/// software run's, and the GPU is not blamed.
#[tokio::test]
async fn a_source_that_fails_both_ways_is_not_the_gpus_fault() {
    let Some((ffmpeg, ffprobe)) = tools() else { return };
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("src.mp4");
    clip(&ffmpeg, &src).await;
    let live = gpu_on();
    let t = Transcoder::new(&ffmpeg, &ffprobe).with_performance(live.clone());
    let probe = t.probe_for_transcode(1, &src).await.unwrap();
    let measured = t.measure_for_transcode(&probe, &src, &LoudnessTarget::default()).await.unwrap();
    std::fs::write(&src, b"not a video any more").unwrap();
    for _ in 0..3 {
        let e = t.transcode_measured(1, &probe, &measured, &src, &dir.path().join("w"), &LoudnessTarget::default(), |_| {}).await.unwrap_err();
        assert!(format!("{e:#}").starts_with("TRANSCODE_FAILED"), "{e:#}");
    }
    assert_eq!(live.get().gpu_decode, GpuDecode::Auto);
}

/// Settings changed while an encode runs are the next one's.
#[tokio::test]
async fn a_change_during_an_encode_is_for_the_next_one() {
    let Some((ffmpeg, ffprobe)) = tools() else { return };
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("src.mp4");
    clip(&ffmpeg, &src).await;
    let before = PerformanceConfig { cpu_percent: 75, ..PerformanceConfig::default() };
    let after = PerformanceConfig { cpu_percent: 25, low_priority: false, ..before };
    let live = LivePerformance::new(before);
    let seen: Notes = Arc::default();
    let (sink, change) = (seen.clone(), live.clone());
    let t = Transcoder::new(shim(dir.path(), &ffmpeg, "exit /b 1"), &ffprobe).with_performance(live.clone()).with_notes(Arc::new(move |n| {
        // The encode has just taken its settings; the GPU run then fails and
        // its rerun is still the same encode.
        change.set(after);
        sink.lock().unwrap().push(n);
    }));
    live.set(PerformanceConfig { gpu_decode: GpuDecode::Auto, ..before });
    for i in 0..2 {
        t.transcode(1, &src, &dir.path().join(format!("w{i}")), |_| {}).await.unwrap();
    }
    let used: Vec<i64> = seen.lock().unwrap().iter().filter_map(|n| match n {
        EncodeNote::Started { settings, .. } => Some(settings.cpu_percent),
        _ => None,
    }).collect();
    assert_eq!(used, [75, 75, 25], "GPU run, its software rerun, the next encode");
}

/// The real bench on a one-second clip: every step makes its file through the
/// job's own encode, and nothing is left. Its numbers mean nothing.
#[tokio::test]
async fn the_real_bench_runs_every_step_and_cleans_up() {
    let Some((ffmpeg, ffprobe)) = tools() else { return };
    let dir = tempfile::tempdir().unwrap();
    let slots = EncoderSlots::new(1);
    let bench = Arc::new(ToolBench::new(&ffmpeg, &ffprobe).with_clip(1, "320x180"));
    assert!(bench.pc().await.contains("ffmpeg version"), "{}", bench.pc().await);
    let test = Arc::new(SpeedTest::new(bench, dir.path(), dir.path().join("performance.json"), slots));
    let report = test.begin(Arc::new(|| false)).unwrap().run(PerformanceConfig::default(), |r| async { r }).await.unwrap();
    assert_eq!(report.steps.len(), 4);
    assert!(!report.gpu_skipped, "bin/ffmpeg has libx264");
    for s in &report.steps {
        assert!(s.speed.is_some_and(|v| v > 0.0) || s.gpu_failed, "{s:?}");
    }
    if !report.steps[1].gpu_failed {
        assert_eq!(report.frames_identical, Some(true));
    }
    assert!(!dir.path().join("speed_test").exists());
}

/// Only what the speed test proves goes to the GPU: progressive 8-bit 4:2:0 H.264.
#[tokio::test]
async fn only_progressive_8_bit_h264_is_decoded_on_the_gpu() {
    use omni_broadcast::probe::ScanType;
    let Some((ffmpeg, ffprobe)) = tools() else { return };
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("src.mp4");
    clip(&ffmpeg, &src).await;
    let proven = Transcoder::new(&ffmpeg, &ffprobe).probe_source(&src).await.unwrap().video;
    assert!(gpu_decodes(&proven), "{proven:?}");
    let with = |change: &dyn Fn(&mut omni_broadcast::probe::VideoStream)| {
        let mut v = proven.clone();
        change(&mut v);
        gpu_decodes(&v)
    };
    for codec in ["hevc", "vp9", "av1", "mpeg4", "mpeg2video"] {
        assert!(!with(&|v| v.codec = codec.into()), "{codec}");
    }
    for pix in [Some("yuv420p10le"), Some("yuv422p"), Some("yuv444p"), Some("yuvj420p"), None] {
        assert!(!with(&|v| v.pix_fmt = pix.map(String::from)), "{pix:?}");
    }
    for scan in [ScanType::InterlacedTff, ScanType::InterlacedBff, ScanType::Unknown] {
        assert!(!with(&|v| v.scan = scan), "{scan:?}");
    }
}

/// A GPU run that ends well, whole, with one decode error in its log is not
/// taken: the software run makes the file. So with a run that hangs, long
/// before the encode's own limit; an admin's cancel is not mistaken for one.
#[tokio::test]
async fn a_gpu_run_with_a_decode_error_or_a_hang_runs_again_in_software() {
    let Some((ffmpeg, ffprobe)) = tools() else { return };
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("src.mp4");
    clip(&ffmpeg, &src).await;
    let good = dir.path().join("good");
    let (whole, _) = Transcoder::new(&ffmpeg, &ffprobe).transcode(1, &src, &good, |_| {}).await.unwrap();
    let work = dir.path().join("work");
    let whole_copy = format!("copy /y \"{}\" \"{}\" >nul", whole.display(), work.join("1_transcode.mxf").display());
    let clean = format!("{whole_copy}\r\necho [mxf @ 1] [warning] a note 1>&2\r\nexit /b 0");
    let damaged = format!("{whole_copy}\r\necho [h264 @ 1] [error] error while decoding MB 6 3 1>&2\r\nexit /b 0");
    // Goes on printing progress, as ffmpeg does while its decoder hangs.
    let hangs = "for /l %%i in (1,1,60) do @(echo out_time_us=40000& ping -n 2 127.0.0.1 >nul)\r\nexit /b 0".to_string();
    for (what, on_gpu, rerun) in [("clean", &clean, false), ("damaged", &damaged, true), ("hangs", &hangs, true)] {
        let (t, notes) = noted(Transcoder::new(shim(dir.path(), &ffmpeg, on_gpu), &ffprobe).with_performance(gpu_on()));
        let started = std::time::Instant::now();
        t.with_gpu_stall_limit(Duration::from_secs(3)).transcode(1, &src, &work, |_| {}).await.unwrap_or_else(|e| panic!("{what}: {e:#}"));
        assert!(started.elapsed() < Duration::from_secs(30), "{what} took {:?}", started.elapsed());
        let retried = notes.lock().unwrap().iter().any(|n| matches!(n, EncodeNote::GpuRetry { .. }));
        assert_eq!(retried, rerun, "{what}");
    }
    let stop = CancellationToken::new();
    let (t, notes) = noted(Transcoder::new(shim(dir.path(), &ffmpeg, &hangs), &ffprobe).with_performance(gpu_on()).with_cancel(stop.clone()));
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_secs(3)).await;
        stop.cancel();
    });
    assert!(t.transcode(1, &src, &work, |_| {}).await.is_err());
    assert!(!notes.lock().unwrap().iter().any(|n| matches!(n, EncodeNote::GpuRetry { .. })), "a cancelled job was encoded again");
}

#[test]
fn a_decode_error_is_found_in_a_gpu_runs_log() {
    assert_eq!(gpu_run_error("[mxf @ 1] [warning] a note\nframe=1"), None);
    for line in ["[h264 @ 1] [error] Reference 5 >= 4", "[dec:h264 @ 1] [warning] corrupt decoded frame", "[x @ 1] [fatal] gone"] {
        assert_eq!(gpu_run_error(&format!("a\n{line}\nb")), Some(line));
    }
}
