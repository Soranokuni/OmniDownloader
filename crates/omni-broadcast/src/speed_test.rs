//! The speed test (P22.6): how fast this PC encodes, with the settings in use
//! and with the ones that may be quicker, and what follows from it.
//!
//! It runs the job's own encode on a clip it makes itself, in
//! `temp/speed_test`, and delivers nothing. It holds every encoder slot while
//! it runs, so it and a job never encode at the same time; a job that arrives
//! ends it at once. A test that did not end well changes nothing.
//!
//! [`SpeedTest`] is the order, the limits and the record; [`Bench`] is the work
//! on the PC, which the tests stand in for.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result};
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use omni_core::config::{GpuDecode, PerformanceConfig};
use serde::{Deserialize, Serialize};
use tokio::sync::OwnedSemaphorePermit;
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};

use crate::pipeline::EncoderSlots;

/// The whole test ends within this.
pub const TEST_LIMIT: Duration = Duration::from_secs(120);
/// How often a running test looks for a job.
const JOB_WATCH_EVERY: Duration = Duration::from_millis(500);
/// Two encodes at once are worth it from this much more work done together.
pub const TWO_GAIN: f64 = 1.15;
/// Nights the scheduled test is tried on one PC before it waits for the button.
pub const MAX_TRIES: u32 = 3;

// ------------------------------------------------------------ results

/// What a step measures.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StepKind {
    /// The settings in use.
    Present,
    /// The same with GPU decoding the other way round.
    OtherGpu,
    /// Two at once with the settings in use.
    Two,
    /// Half of the processors.
    HalfCpu,
}

const STEPS: [StepKind; 4] = [StepKind::Present, StepKind::OtherGpu, StepKind::Two, StepKind::HalfCpu];

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StepResult {
    pub kind: StepKind,
    /// With GPU decoding asked for.
    pub gpu: bool,
    /// Seconds of video made per second, all encodes of the step together.
    /// `None`: not measured (the GPU part without an H.264 clip, or the GPU failed).
    #[serde(default)]
    pub speed: Option<f64>,
    /// Minutes a 10-minute video takes at that speed (two of them for `Two`).
    #[serde(default)]
    pub minutes_for_ten: Option<f64>,
    #[serde(default)]
    pub gpu_failed: bool,
}

/// What the test chooses.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Tuning {
    pub max_concurrent_transcodes: usize,
}

/// A finished test.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SpeedReport {
    pub at: DateTime<Utc>,
    /// The PC it was measured on ([`hardware_key`]).
    pub hardware: String,
    pub settings: PerformanceConfig,
    pub steps: Vec<StepResult>,
    /// Whether GPU decoding gave the same frames; `None` when not compared.
    #[serde(default)]
    pub frames_identical: Option<bool>,
    /// No H.264 clip could be made, so the GPU part was left out.
    #[serde(default)]
    pub gpu_skipped: bool,
    pub was: Tuning,
    pub recommended: Tuning,
}

/// What the results call for: two at once only when they do at least
/// [`TWO_GAIN`] the work of one, else one, and never more than two. Results
/// that are not whole leave `current` as it is. The CPU share, the priority and
/// GPU decoding are the owner's choice: a GPU can decode a damaged video
/// wrongly and report nothing, so no measurement switches it on.
pub fn decide(steps: &[StepResult], current: Tuning) -> Tuning {
    if !STEPS.iter().all(|kind| steps.iter().any(|s| s.kind == *kind)) {
        return current;
    }
    let speed = |kind| steps.iter().find(|s| s.kind == kind).and_then(|s| s.speed).filter(|v| v.is_finite() && *v > 0.0);
    let (Some(one), Some(both)) = (speed(StepKind::Present), speed(StepKind::Two)) else {
        return current;
    };
    // The margin is for 1.15 not being a binary fraction.
    Tuning { max_concurrent_transcodes: if both >= one * TWO_GAIN - 1e-9 { 2 } else { 1 } }
}

/// One result belongs to this: the PC, its ffmpeg and the CPU share the test
/// ran under. Another share is another test.
pub fn hardware_key(pc: &str, cpu_percent: i64) -> String {
    format!("{pc}; share {cpu_percent} %")
}

// ------------------------------------------------------------ the record

/// What was set by itself, last.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Applied {
    pub at: DateTime<Utc>,
    pub from: Tuning,
    pub to: Tuning,
}

/// `data/performance.json`: a cache of measurements, not a setting; without it
/// the test simply runs again.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Record {
    pub last: Option<SpeedReport>,
    /// The hardware whose result was applied: not tested again at night.
    pub tuned_for: Option<String>,
    /// Scheduled tries started on `tries_for`.
    pub tries_for: Option<String>,
    pub tries: u32,
    pub applied: Option<Applied>,
    /// The `max_concurrent_transcodes` a test set. Another number that is not
    /// the default was set by hand, and no test changes it.
    pub tuned_encodes: Option<usize>,
}

// ------------------------------------------------------------ the work

/// The clip a test encodes.
#[derive(Debug, Clone)]
pub struct Clip {
    pub path: PathBuf,
    pub secs: f64,
    /// It is H.264, so GPU decoding can be measured on it.
    pub gpu_testable: bool,
}

/// One step's encodes.
#[derive(Debug, Clone, Default)]
pub struct Encoded {
    /// From the start to the end of the last one.
    pub wall: Duration,
    pub gpu_failed: bool,
    /// The frames' checksums, when one encode ran alone.
    pub frames: Option<String>,
}

/// The work of the test on the PC. Every method ends soon after `stop`.
#[async_trait]
pub trait Bench: Send + Sync {
    /// CPU and ffmpeg, in names.
    async fn pc(&self) -> String;
    async fn make_clip(&self, dir: &Path, stop: &CancellationToken) -> Result<Clip>;
    /// `count` encodes of `clip` at once.
    async fn encode(&self, dir: &Path, clip: &Clip, settings: PerformanceConfig, count: usize, stop: &CancellationToken) -> Result<Encoded>;
}

// ------------------------------------------------------------ the test

/// Why a test did not start.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refusal {
    AlreadyRunning,
    /// A job waits, downloads or encodes.
    Jobs,
}

/// Why a test that started has no result.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Ended {
    Cancelled,
    JobArrived,
    TimedOut,
    Failed(String),
}

impl Ended {
    pub fn as_str(&self) -> &'static str {
        match self {
            Ended::Cancelled => "cancelled",
            Ended::JobArrived => "job_arrived",
            Ended::TimedOut => "timed_out",
            Ended::Failed(_) => "failed",
        }
    }
}

/// Whether a job waits or runs.
pub type JobsWaiting = Arc<dyn Fn() -> bool + Send + Sync>;

struct Running {
    stop: CancellationToken,
    /// The step now, `None` while the clip is made.
    step: Option<StepKind>,
}

/// What the panel shows of the test now.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Progress {
    pub running: bool,
    /// 0 while the clip is made, then the step's number.
    pub step: usize,
    pub steps: usize,
    /// How the last test ended without a result, until the next starts.
    pub ended: Option<&'static str>,
}

pub struct SpeedTest {
    bench: Arc<dyn Bench>,
    dir: PathBuf,
    record_file: PathBuf,
    slots: EncoderSlots,
    limit: Duration,
    running: Mutex<Option<Running>>,
    ended: Mutex<Option<Ended>>,
    /// One writer of the record at a time.
    record_lock: Mutex<()>,
}

/// The test's folder under `temp`.
fn test_dir(temp: &Path) -> PathBuf {
    temp.join("speed_test")
}

/// At start-up: the folder of a test the last run of the daemon did not end.
pub fn startup_sweep(temp: &Path) {
    let dir = test_dir(temp);
    match std::fs::remove_dir_all(&dir) {
        Ok(()) => info!("Removed the folder of a speed test that a stop cut short"),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => warn!("The folder of an old speed test was not removed: {e}"),
    }
}

/// Remove the test's folder; a tool just killed may hold a file a moment more.
async fn remove_test_dir(dir: &Path) {
    for _ in 0..20 {
        match tokio::fs::remove_dir_all(dir).await {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => tokio::time::sleep(Duration::from_millis(250)).await,
            _ => return,
        }
    }
    warn!("The speed test's folder could not be removed; the next start removes it");
}

impl SpeedTest {
    pub fn new(bench: Arc<dyn Bench>, temp: &Path, record_file: PathBuf, slots: EncoderSlots) -> Self {
        Self {
            bench,
            dir: test_dir(temp),
            record_file,
            slots,
            limit: TEST_LIMIT,
            running: Mutex::new(None),
            ended: Mutex::new(None),
            record_lock: Mutex::new(()),
        }
    }

    /// Another limit than [`TEST_LIMIT`], for tests.
    #[cfg(any(test, feature = "test-support"))]
    pub fn with_limit(mut self, limit: Duration) -> Self {
        self.limit = limit;
        self
    }

    pub fn slots(&self) -> &EncoderSlots {
        &self.slots
    }

    /// [`hardware_key`] of this PC under `settings`.
    pub async fn hardware(&self, settings: &PerformanceConfig) -> String {
        hardware_key(&self.bench.pc().await, settings.cpu_percent_used())
    }

    pub fn record(&self) -> Record {
        let Ok(text) = std::fs::read_to_string(&self.record_file) else { return Record::default() };
        serde_json::from_str(&text).unwrap_or_else(|e| {
            warn!("The speed test's record is not readable and starts again: {e}");
            Record::default()
        })
    }

    /// Change the record on disk, whole or not at all.
    pub fn update_record(&self, change: impl FnOnce(&mut Record)) -> Result<()> {
        let _one = self.record_lock.lock().unwrap_or_else(|p| p.into_inner());
        let mut record = self.record();
        change(&mut record);
        if let Some(dir) = self.record_file.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let tmp = self.record_file.with_extension("json.tmp");
        std::fs::write(&tmp, serde_json::to_vec_pretty(&record)?).context("writing the speed test's record")?;
        std::fs::rename(&tmp, &self.record_file).context("storing the speed test's record")
    }

    pub fn progress(&self) -> Progress {
        let running = self.running.lock().unwrap_or_else(|p| p.into_inner());
        let step = running.as_ref().and_then(|r| r.step).and_then(|s| STEPS.iter().position(|k| *k == s));
        Progress {
            running: running.is_some(),
            step: step.map_or(0, |i| i + 1),
            steps: STEPS.len(),
            ended: self.ended.lock().unwrap_or_else(|p| p.into_inner()).as_ref().map(Ended::as_str),
        }
    }

    /// End a running test; its tools are killed. False when none runs.
    pub fn cancel(&self) -> bool {
        let running = self.running.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(r) = running.as_ref() {
            r.stop.cancel();
        }
        running.is_some()
    }

    /// Reserve the test: every encoder slot, and no job waiting or running.
    /// The slots come first, so a job leased a moment later finds none free.
    pub fn begin(self: &Arc<Self>, jobs: JobsWaiting) -> std::result::Result<Ticket, Refusal> {
        let mut running = self.running.lock().unwrap_or_else(|p| p.into_inner());
        if running.is_some() {
            return Err(Refusal::AlreadyRunning);
        }
        let slots = self.slots.try_take_all().ok_or(Refusal::Jobs)?;
        if jobs() {
            return Err(Refusal::Jobs);
        }
        let stop = CancellationToken::new();
        *running = Some(Running { stop: stop.clone(), step: None });
        *self.ended.lock().unwrap_or_else(|p| p.into_inner()) = None;
        Ok(Ticket { test: self.clone(), jobs, stop, _slots: slots })
    }

    fn at_step(&self, step: StepKind) {
        if let Some(r) = self.running.lock().unwrap_or_else(|p| p.into_inner()).as_mut() {
            r.step = Some(step);
        }
    }

    async fn measure(&self, was: Tuning, settings: PerformanceConfig, stop: &CancellationToken) -> Result<SpeedReport> {
        let hardware = self.hardware(&settings).await;
        let clip = self.bench.make_clip(&self.dir, stop).await?;
        let mut steps = Vec::new();
        let mut frames: [Option<String>; 2] = [None, None];
        for kind in STEPS {
            anyhow::ensure!(!stop.is_cancelled(), "stopped");
            self.at_step(kind);
            let (mut with, mut count) = (settings, 1);
            match kind {
                StepKind::Present => {}
                StepKind::OtherGpu => {
                    with.gpu_decode = if settings.gpu_decode == GpuDecode::Auto { GpuDecode::Off } else { GpuDecode::Auto };
                }
                StepKind::Two => count = 2,
                StepKind::HalfCpu => with.cpu_percent = 50,
            }
            let gpu = with.gpu_decode == GpuDecode::Auto;
            if kind == StepKind::OtherGpu && !clip.gpu_testable {
                steps.push(StepResult { kind, gpu, speed: None, minutes_for_ten: None, gpu_failed: false });
                continue;
            }
            let done = self.bench.encode(&self.dir, &clip, with, count, stop).await?;
            // A GPU run that failed was finished by the software rerun, whose
            // time says nothing about the GPU.
            let wall = done.wall.as_secs_f64();
            let speed = (wall > 0.0 && !(kind == StepKind::OtherGpu && done.gpu_failed)).then(|| clip.secs * count as f64 / wall);
            steps.push(StepResult {
                kind,
                gpu,
                speed,
                minutes_for_ten: speed.map(|s| 10.0 * count as f64 / s),
                gpu_failed: done.gpu_failed,
            });
            match kind {
                StepKind::Present => frames[0] = done.frames,
                StepKind::OtherGpu => frames[1] = done.frames,
                _ => {}
            }
        }
        let frames_identical = match &frames {
            [Some(a), Some(b)] => Some(a == b),
            _ => None,
        };
        let recommended = decide(&steps, was);
        Ok(SpeedReport { at: Utc::now(), hardware, settings, steps, frames_identical, gpu_skipped: !clip.gpu_testable, was, recommended })
    }
}

/// The right to run the test: holds every encoder slot, and gives them back,
/// with the "running" mark, however it ends.
pub struct Ticket {
    test: Arc<SpeedTest>,
    jobs: JobsWaiting,
    stop: CancellationToken,
    _slots: OwnedSemaphorePermit,
}

impl Drop for Ticket {
    fn drop(&mut self) {
        self.stop.cancel();
        *self.test.running.lock().unwrap_or_else(|p| p.into_inner()) = None;
    }
}

impl Ticket {
    /// Run the test. The folder is gone, and every tool ended, when this
    /// returns. `then` sees the report while the slots are still held.
    pub async fn run<T, Fut>(
        self,
        settings: PerformanceConfig,
        then: impl FnOnce(SpeedReport) -> Fut,
    ) -> std::result::Result<T, Ended>
    where
        Fut: std::future::Future<Output = T>,
    {
        let test = self.test.clone();
        let was = Tuning { max_concurrent_transcodes: test.slots.total() };
        let result = self.measured(&test, was, settings).await;
        remove_test_dir(&test.dir).await;
        match result {
            Ok(report) => Ok(then(report).await),
            Err(ended) => {
                info!("The speed test ended without a result ({}); nothing was changed", match &ended {
                    Ended::Failed(why) => why.as_str(),
                    other => other.as_str(),
                });
                *test.ended.lock().unwrap_or_else(|p| p.into_inner()) = Some(ended.clone());
                Err(ended)
            }
        }
    }

    async fn measured(&self, test: &SpeedTest, was: Tuning, settings: PerformanceConfig) -> std::result::Result<SpeedReport, Ended> {
        remove_test_dir(&test.dir).await;
        tokio::fs::create_dir_all(&test.dir).await.map_err(|e| Ended::Failed(format!("the test folder: {e}")))?;
        let work = test.measure(was, settings, &self.stop);
        tokio::pin!(work);
        let limit = tokio::time::sleep(test.limit);
        tokio::pin!(limit);
        let mut watch = tokio::time::interval(JOB_WATCH_EVERY);
        let mut ended: Option<Ended> = None;
        // After a stop the work is still awaited: it ends once its tools have.
        let result = loop {
            tokio::select! {
                biased;
                _ = self.stop.cancelled(), if ended.is_none() => ended = Some(Ended::Cancelled),
                _ = &mut limit, if ended.is_none() => {
                    ended = Some(Ended::TimedOut);
                    self.stop.cancel();
                }
                _ = watch.tick(), if ended.is_none() => {
                    if (self.jobs)() {
                        ended = Some(Ended::JobArrived);
                        self.stop.cancel();
                    }
                }
                r = &mut work => break r,
            }
        };
        match (ended, result) {
            (Some(ended), _) => Err(ended),
            (None, Ok(report)) => Ok(report),
            (None, Err(e)) => Err(Ended::Failed(format!("{e:#}"))),
        }
    }
}
