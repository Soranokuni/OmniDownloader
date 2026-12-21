//! The speed test's work with the real tools (P22.6): a clip made by ffmpeg
//! and the job's own [`Transcoder`] on it.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{anyhow, Result};
use async_trait::async_trait;
use omni_core::config::{LivePerformance, PerformanceConfig};
use omni_core::process::{self, RunOpts};
use tokio_util::sync::CancellationToken;

use crate::speed_test::{Bench, Clip, Encoded};
use crate::transcoder::{EncodeNote, LoudnessTarget, Transcoder};

/// The clip: 12 s of 1080p25, the usual web video.
const CLIP_SECS: u32 = 12;
const CLIP_SIZE: &str = "1920x1080";
/// A tool other than the encoder may run this long; the whole test has its own limit.
const TOOL_LIMIT: Duration = Duration::from_secs(60);

pub struct ToolBench {
    ffmpeg: PathBuf,
    ffprobe: PathBuf,
    secs: u32,
    size: &'static str,
}

impl ToolBench {
    pub fn new(ffmpeg: &Path, ffprobe: &Path) -> Self {
        Self { ffmpeg: ffmpeg.to_path_buf(), ffprobe: ffprobe.to_path_buf(), secs: CLIP_SECS, size: CLIP_SIZE }
    }

    /// A shorter, smaller clip, for tests: they prove the steps, not the speed.
    #[cfg(any(test, feature = "test-support"))]
    pub fn with_clip(mut self, secs: u32, size: &'static str) -> Self {
        self.secs = secs;
        self.size = size;
        self
    }

    /// ffmpeg's arguments for the clip: movement and grain, so the decoder has
    /// real work, and a tone for the loudness pass.
    fn clip_args(&self, encoder: &[&str], out: &Path) -> Vec<String> {
        let (size, secs) = (self.size, self.secs);
        let video = format!("testsrc2=size={size}:rate=25:duration={secs},noise=alls=12:allf=t,format=yuv420p");
        let audio = format!("sine=frequency=440:sample_rate=48000:duration={secs}");
        ["-y", "-nostdin", "-v", "error", "-f", "lavfi", "-i", &video, "-f", "lavfi", "-i", &audio]
            .into_iter()
            .chain(encoder.iter().copied())
            .chain(["-b:v", "8M", "-c:a", "aac", "-shortest"])
            .map(String::from)
            .chain([out.to_string_lossy().into_owned()])
            .collect()
    }
}

#[async_trait]
impl Bench for ToolBench {
    async fn pc(&self) -> String {
        let version = process::run_capture(&self.ffmpeg, ["-version"], TOOL_LIMIT)
            .await
            .ok()
            .and_then(|o| o.stdout.lines().next().map(|l| l.split(" Copyright").next().unwrap_or(l).to_string()))
            .unwrap_or_default();
        format!(
            "{}; {} threads; {version}",
            omni_core::hardware::cpu_name(),
            process::logical_processors(),
        )
    }

    async fn make_clip(&self, dir: &Path, stop: &CancellationToken) -> Result<Clip> {
        // A build without x264 still measures the rest, on an MPEG-4 clip.
        let encoders: [(&[&str], bool); 2] = [(&["-c:v", "libx264", "-preset", "veryfast"], true), (&["-c:v", "mpeg4"], false)];
        let path = dir.join("clip.mp4");
        let mut why = String::new();
        for (encoder, gpu_testable) in encoders {
            let opts = RunOpts::new(TOOL_LIMIT).below_normal_priority().with_cancel(stop.clone());
            let made = process::run(&self.ffmpeg, self.clip_args(encoder, &path), opts).await?;
            if made.success && path.is_file() {
                return Ok(Clip { path, secs: f64::from(self.secs), gpu_testable });
            }
            if made.cancelled {
                break;
            }
            why = made.stderr_tail.lines().next().unwrap_or_default().to_string();
        }
        Err(anyhow!("ffmpeg could not make the test clip: {why}"))
    }

    async fn encode(&self, dir: &Path, clip: &Clip, settings: PerformanceConfig, count: usize, stop: &CancellationToken) -> Result<Encoded> {
        let seen: Arc<Mutex<Encoded>> = Arc::default();
        let sink = seen.clone();
        // Settings of its own: a GPU that fails here is the test's result, not
        // one of the three that switch it off for the jobs.
        let transcoder = Transcoder::new(&self.ffmpeg, &self.ffprobe)
            .with_performance(LivePerformance::new(settings))
            .with_cancel(stop.clone())
            .with_notes(Arc::new(move |note| {
                let mut seen = sink.lock().unwrap_or_else(|p| p.into_inner());
                match note {
                    EncodeNote::GpuRetry { .. } => seen.gpu_failed = true,
                    EncodeNote::Finished { elapsed, .. } => seen.wall = seen.wall.max(elapsed),
                    EncodeNote::Started { .. } => {}
                }
            }));
        let target = LoudnessTarget::default();
        let probe = transcoder.probe_for_transcode(0, &clip.path).await?;
        let measured = transcoder.measure_for_transcode(&probe, &clip.path, &target).await?;
        let folder = |i: usize| dir.join(format!("encode{i}"));
        let one = |i: usize| {
            let (transcoder, probe, measured, target) = (&transcoder, &probe, &measured, &target);
            async move { transcoder.transcode_measured(i as i64, probe, measured, &clip.path, &folder(i), target, |_| {}).await }
        };
        let mut frames = None;
        if count == 1 {
            let (mxf, _) = one(0).await?;
            let args = ["-nostdin", "-v", "error", "-i", &mxf.to_string_lossy(), "-map", "0", "-f", "framemd5", "-"].map(String::from);
            let opts = RunOpts::new(TOOL_LIMIT).capture_stdout().below_normal_priority().with_cancel(stop.clone());
            frames = Some(process::run(&self.ffmpeg, args, opts).await?.ok_or_err("ffmpeg")?.stdout);
        } else {
            // Both end before an error is returned: nothing may still write
            // into the folder that is removed next.
            let (a, b) = tokio::join!(one(0), one(1));
            a?;
            b?;
        }
        for i in 0..count {
            let _ = tokio::fs::remove_dir_all(folder(i)).await;
        }
        let mut done = std::mem::take(&mut *seen.lock().unwrap_or_else(|p| p.into_inner()));
        done.frames = frames;
        Ok(done)
    }
}
