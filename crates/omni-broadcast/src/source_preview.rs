//! What the desk watches while it chooses a piece of a long video (P23.3): the
//! source itself where a browser plays it, else a copy in another container,
//! else a small H.264, and a strip of frames for the timeline.
//!
//! The source is only ever read. Nothing here decides anything or holds a job
//! back: a preparation that fails, or is stopped by the desk's choice, leaves
//! the job as it is.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use omni_core::process::{self, RunOpts};
use serde::{Deserialize, Serialize};
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};

use crate::preview::{self, PreviewEncoder};
use crate::probe::{self, SourceProbe, SOURCE_DEMUXERS};
use crate::transcoder::{KEY_FRAME_LEAD_MS, SEEKS_PAST_KEY_FRAMES};

/// The strip: one row of [`STRIP_FRAMES`] frames, 160x90 each.
pub const STRIP_FILE: &str = "strip.jpg";
pub const STRIP_FRAMES: usize = 24;
/// What the last preparation found and made.
const INFO_FILE: &str = "info.json";

/// How the desk's browser gets the video.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Play {
    /// The source as it is.
    Direct,
    /// The same picture in a container browsers read.
    Remux,
    /// A small H.264 made from it.
    Proxy,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum State {
    Ready,
    Making,
    /// The source is there; nobody asked for its preview yet.
    Idle,
    Failed,
}

/// Why there is no video to watch, as the desk's page reads it. The detail,
/// with the server's paths in it, is only in the log.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ErrorKind {
    /// ffprobe could not read the file.
    Unreadable,
    /// The file has no picture.
    NoVideo,
    LowDisk,
    Timeout,
    /// This ffmpeg cannot make an H.264.
    NoEncoder,
    /// Anything else.
    Failed,
}

impl ErrorKind {
    /// Stable: the page's texts are kept under these names.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Unreadable => "UNREADABLE",
            Self::NoVideo => "NO_VIDEO",
            Self::LowDisk => "LOW_DISK",
            Self::Timeout => "TIMEOUT",
            Self::NoEncoder => "NO_ENCODER",
            Self::Failed => "FAILED",
        }
    }
}

/// A step that did not work: what the desk is told, and what the log is.
#[derive(Debug)]
struct Failure {
    kind: ErrorKind,
    why: String,
}

impl<T: Into<String>> From<T> for Failure {
    fn from(why: T) -> Self {
        Self { kind: ErrorKind::Failed, why: why.into() }
    }
}

/// Where the preview of one source stands.
#[derive(Debug, Clone, PartialEq)]
pub struct Status {
    pub state: State,
    pub play: Option<Play>,
    pub percent: u8,
    pub strip: bool,
    /// Work still runs (the strip of a video that already plays, say).
    pub busy: bool,
    pub duration_secs: Option<f64>,
    pub error: Option<ErrorKind>,
}

/// Whether browsers show this H.264, VP9 or AV1 picture. VP8 is [`plays_in_webm`]'s only.
fn plays_in_mp4(p: &SourceProbe) -> bool {
    let pix = p.video.pix_fmt.as_deref().unwrap_or("");
    match p.video.codec.as_str() {
        "h264" => matches!(pix, "yuv420p" | "yuvj420p"),
        "vp9" | "av1" => matches!(pix, "yuv420p" | "yuv420p10le"),
        _ => false,
    }
}

fn plays_in_webm(p: &SourceProbe) -> bool {
    p.video.codec == "vp8" || (p.video.codec != "h264" && plays_in_mp4(p))
}

fn audio_is(p: &SourceProbe, codecs: &[&str]) -> bool {
    p.audio.as_ref().is_none_or(|a| codecs.contains(&a.codec.as_str()))
}

const MP4_AUDIO: &[&str] = &["aac", "mp3", "opus"];
const WEBM_AUDIO: &[&str] = &["opus", "vorbis"];

/// How a browser can play `file`. Matroska and WebM are one demuxer to
/// ffprobe, so a WebM is told by its name.
pub fn playability(p: &SourceProbe, file: &Path) -> Play {
    let is = |name: &str| p.container.split(',').any(|c| c == name);
    let webm_name = file.extension().is_some_and(|e| e.eq_ignore_ascii_case("webm"));
    let direct_mp4 = is("mp4") && plays_in_mp4(p) && audio_is(p, MP4_AUDIO);
    let direct_webm = is("webm") && webm_name && plays_in_webm(p) && audio_is(p, WEBM_AUDIO);
    if direct_mp4 || direct_webm {
        Play::Direct
    } else if plays_in_mp4(p) || (p.video.codec == "vp8" && audio_is(p, WEBM_AUDIO)) {
        Play::Remux
    } else {
        Play::Proxy
    }
}

fn strings(a: &[&str]) -> Vec<String> {
    a.iter().map(|s| s.to_string()).collect()
}

fn input_args(src: &Path, p: &SourceProbe) -> Vec<String> {
    let mut a = strings(&["-hide_banner", "-nostdin", "-y", "-threads", "2", "-format_whitelist", SOURCE_DEMUXERS, "-protocol_whitelist", "file", "-i"]);
    a.push(src.to_string_lossy().into_owned());
    a.extend(["-map".into(), format!("0:{}", p.video.index)]);
    if let Some(audio) = &p.audio {
        a.extend(["-map".into(), format!("0:{}", audio.index)]);
    }
    a.extend(strings(&["-sn", "-dn", "-map_metadata", "-1"]));
    a
}

const PROGRESS: &[&str] = &["-progress", "pipe:1", "-nostats"];

/// The name of the copy or the proxy.
fn made_name(play: Play, p: &SourceProbe) -> &'static str {
    match play {
        Play::Direct => "",
        Play::Remux if p.video.codec == "vp8" => "copy.webm",
        Play::Remux => "copy.mp4",
        Play::Proxy => "proxy.mp4",
    }
}

/// The same picture in an mp4 (VP8: a webm); the sound too, where the container takes it.
pub fn remux_args(src: &Path, out: &Path, p: &SourceProbe) -> Vec<String> {
    let mut a = input_args(src, p);
    a.extend(strings(&["-c:v", "copy"]));
    if p.video.codec == "vp8" || audio_is(p, MP4_AUDIO) {
        a.extend(strings(&["-c:a", "copy"]));
    } else {
        a.extend(strings(&["-c:a", "aac", "-b:a", "128k", "-ac", "2"]));
    }
    if p.video.codec != "vp8" {
        a.extend(strings(&["-movflags", "+faststart", "-write_tmcd", "0"]));
    }
    a.extend(strings(PROGRESS));
    a.push(out.to_string_lossy().into_owned());
    a
}

/// A 640-wide progressive H.264 of at most 25 frames a second.
pub fn proxy_args(src: &Path, out: &Path, p: &SourceProbe, encoder: PreviewEncoder) -> Vec<String> {
    let mut a = input_args(src, p);
    let mut graph = String::new();
    if p.video.scan.is_interlaced() {
        graph.push_str("yadif=0:-1:0,");
    }
    if !(p.video.fps > 0.0 && p.video.fps <= 25.0) {
        graph.push_str("fps=25,");
    }
    graph.push_str("scale=640:trunc(ow/dar/2)*2,setsar=1,format=yuv420p");
    a.extend(["-vf".into(), graph]);
    a.extend(match encoder {
        PreviewEncoder::MediaFoundation => strings(&["-c:v", "h264_mf", "-b:v", "800k", "-g", "50"]),
        _ => strings(&["-c:v", "libx264", "-preset", "veryfast", "-crf", "28", "-g", "50"]),
    });
    let channels = if p.audio.as_ref().is_some_and(|a| a.channels == 1) { "1" } else { "2" };
    a.extend(strings(&["-c:a", "aac", "-b:a", "96k", "-ac", channels, "-movflags", "+faststart", "-write_tmcd", "0", "-threads", "2"]));
    a.extend(strings(PROGRESS));
    a.push(out.to_string_lossy().into_owned());
    a
}

/// One frame at `at` seconds, 160x90 with bars where the shape differs.
fn frame_args(src: &Path, p: &SourceProbe, at: f64, out: &str) -> Vec<String> {
    // A transport stream is opened earlier, as the cut does it: a seek lands past the key frame.
    let lead = if SEEKS_PAST_KEY_FRAMES.contains(&p.container.as_str()) { at.min(KEY_FRAME_LEAD_MS as f64 / 1000.0) } else { 0.0 };
    let mut a = strings(&["-hide_banner", "-nostdin", "-y", "-threads", "2", "-format_whitelist", SOURCE_DEMUXERS, "-protocol_whitelist", "file", "-ss"]);
    a.extend([format!("{:.3}", at - lead), "-i".into(), src.to_string_lossy().into_owned(), "-map".into(), format!("0:{}", p.video.index)]);
    if lead > 0.0 {
        a.extend(["-ss".into(), format!("{lead:.3}")]);
    }
    a.extend(strings(&[
        "-an",
        "-frames:v",
        "1",
        "-vf",
        "scale=160:90:force_original_aspect_ratio=decrease:force_divisible_by=2,pad=160:90:(ow-iw)/2:(oh-ih)/2,setsar=1",
        "-q:v",
        "4",
        "-update",
        "1",
        out,
    ]));
    a
}

/// Bytes the file of `play` can take; the proxy at 1.2 Mbit/s with its sound.
fn bytes_needed(play: Play, p: &SourceProbe) -> u64 {
    match play {
        Play::Direct => 0,
        Play::Remux => p.size_bytes,
        Play::Proxy => (p.duration_secs.max(0.0) * 150_000.0) as u64,
    }
}

/// `Err(why)` when `need` more bytes would leave a job less room than it asks for itself.
fn room(free: u64, need: u64) -> Result<(), Failure> {
    let (reserve, _) = omni_core::selftest::space_needed(0.0);
    if free < need.saturating_add(reserve) {
        let gb = |b: u64| b as f64 / 1_073_741_824.0;
        return Err(Failure { kind: ErrorKind::LowDisk, why: format!("not enough disk space for the preview: {:.1} GB free, needs {:.1} GB", gb(free), gb(need.saturating_add(reserve))) });
    }
    Ok(())
}

/// Which file a preview was made from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct SourceKey {
    name: String,
    len: u64,
    modified_ms: u128,
}

impl SourceKey {
    fn of(src: &Path) -> Option<Self> {
        let m = std::fs::metadata(src).ok()?;
        let modified_ms = m.modified().ok()?.duration_since(std::time::UNIX_EPOCH).ok()?.as_millis();
        Some(Self { name: src.file_name()?.to_string_lossy().into_owned(), len: m.len(), modified_ms })
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Info {
    source: SourceKey,
    probe: SourceProbe,
    play: Play,
    /// The copy or the proxy, once whole.
    file: Option<String>,
}

impl Info {
    /// What `out` holds of the source `key`.
    fn read(out: &Path, key: &SourceKey) -> Option<Self> {
        let info: Info = serde_json::from_slice(&std::fs::read(out.join(INFO_FILE)).ok()?).ok()?;
        (info.source == *key).then_some(info)
    }

    fn write(&self, out: &Path) -> Result<(), Failure> {
        let tmp = out.join("info.tmp.json");
        let text = serde_json::to_vec(self).map_err(|e| e.to_string())?;
        std::fs::write(&tmp, text).and_then(|()| std::fs::rename(&tmp, out.join(INFO_FILE))).map_err(|e| format!("could not note the preview: {e}").into())
    }

    fn ready(&self, out: &Path) -> bool {
        self.play == Play::Direct || self.file.as_ref().is_some_and(|f| out.join(f).is_file())
    }
}

struct Entry {
    source: SourceKey,
    percent: Arc<AtomicU8>,
    cancel: CancellationToken,
    /// The browser could not play what it got.
    want_proxy: bool,
    /// Set when the preparation ended without a video.
    failed: Option<ErrorKind>,
}

struct Inner {
    ffmpeg: PathBuf,
    ffprobe: PathBuf,
    /// One preparation at a time in the whole program.
    one: tokio::sync::Semaphore,
    encoder: tokio::sync::OnceCell<PreviewEncoder>,
    jobs: Mutex<HashMap<i64, Entry>>,
    stop: CancellationToken,
}

/// The previews of kept and archived sources, one set for the whole program.
#[derive(Clone)]
pub struct SourcePreviews(Arc<Inner>);

impl SourcePreviews {
    pub fn new(ffmpeg: &Path, ffprobe: &Path) -> Self {
        Self(Arc::new(Inner {
            ffmpeg: ffmpeg.to_path_buf(),
            ffprobe: ffprobe.to_path_buf(),
            one: tokio::sync::Semaphore::new(1),
            encoder: tokio::sync::OnceCell::new(),
            jobs: Mutex::new(HashMap::new()),
            stop: CancellationToken::new(),
        }))
    }

    fn jobs(&self) -> MutexGuard<'_, HashMap<i64, Entry>> {
        self.0.jobs.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// The program stops: every preparation ends, none starts.
    pub fn stop(&self) {
        self.0.stop.cancel();
    }

    /// Nobody needs job `job_id`'s preview any more (its piece was chosen).
    pub fn cancel(&self, job_id: i64) {
        if let Some(e) = self.jobs().get(&job_id) {
            e.cancel.cancel();
        }
    }

    /// Where the preview of `src`, kept in `out`, stands. Reads the disk.
    pub fn status(&self, job_id: i64, src: &Path, out: &Path) -> Status {
        let key = SourceKey::of(src);
        let info = key.as_ref().and_then(|k| Info::read(out, k));
        let mut s = Status {
            state: State::Idle,
            play: info.as_ref().map(|i| i.play),
            percent: 0,
            strip: info.is_some() && out.join(STRIP_FILE).is_file(),
            busy: false,
            duration_secs: info.as_ref().map(|i| i.probe.duration_secs).filter(|d| *d > 0.0),
            error: None,
        };
        let jobs = self.jobs();
        let entry = jobs.get(&job_id).filter(|e| Some(&e.source) == key.as_ref());
        let proxy_due = entry.is_some_and(|e| e.want_proxy) && s.play != Some(Play::Proxy);
        s.busy = entry.is_some_and(|e| e.failed.is_none());
        if let Some(why) = entry.and_then(|e| e.failed) {
            (s.state, s.error) = (State::Failed, Some(why));
        } else if !proxy_due && info.is_some_and(|i| i.ready(out)) {
            (s.state, s.percent) = (State::Ready, 100);
        } else if let Some(e) = entry {
            (s.state, s.percent) = (State::Making, e.percent.load(Ordering::Relaxed));
        }
        s
    }

    /// The file the desk plays and its content type, once it is ready.
    pub fn video(&self, job_id: i64, src: &Path, out: &Path) -> Option<(PathBuf, &'static str)> {
        if self.status(job_id, src, out).state != State::Ready {
            return None;
        }
        let info = Info::read(out, &SourceKey::of(src)?)?;
        let file = info.file.map_or_else(|| src.to_path_buf(), |f| out.join(f));
        let webm = file.extension().is_some_and(|e| e.eq_ignore_ascii_case("webm"));
        Some((file, if webm { "video/webm" } else { "video/mp4" }))
    }

    /// Start what is still missing for `src` in `out`; `proxy` when the browser
    /// could not play it. `secs` is the length when the file itself does not say
    /// one. A second call while it runs starts nothing.
    pub fn prepare(&self, job_id: i64, src: &Path, out: &Path, secs: Option<f64>, proxy: bool) -> Status {
        let before = self.status(job_id, src, out);
        let done = before.state == State::Ready && before.strip && (!proxy || before.play == Some(Play::Proxy));
        let Some(source) = SourceKey::of(src).filter(|_| !done && !self.0.stop.is_cancelled()) else { return before };
        {
            let mut jobs = self.jobs();
            match jobs.get_mut(&job_id) {
                Some(e) if e.failed.is_none() => {
                    e.want_proxy |= proxy;
                    drop(jobs);
                    return self.status(job_id, src, out);
                }
                _ => {}
            }
            let (percent, cancel) = (Arc::new(AtomicU8::new(0)), self.0.stop.child_token());
            let entry = Entry { source: source.clone(), percent: percent.clone(), cancel: cancel.clone(), want_proxy: proxy, failed: None };
            jobs.insert(job_id, entry);
            let (me, mark, src, out) = (self.clone(), percent.clone(), src.to_path_buf(), out.to_path_buf());
            tokio::spawn(async move {
                let run = {
                    let (me, cancel) = (me.clone(), cancel.clone());
                    tokio::spawn(async move { me.work(job_id, source, &src, &out, secs, &percent, &cancel).await })
                };
                // A panic ends as a failure too, never as a preparation that runs for ever.
                let ended = run.await.unwrap_or_else(|e| Err(format!("the preparation stopped: {e}").into()));
                let mut jobs = me.jobs();
                // `work` took its own entry out when it ended well; one there now may be a newer run's.
                let ours = jobs.get_mut(&job_id).filter(|e| Arc::ptr_eq(&e.percent, &mark));
                match (ours, ended) {
                    (Some(e), Err(why)) if !cancel.is_cancelled() => {
                        warn!("Job #{job_id}: no preview of its source ({}): {}", why.kind.as_str(), why.why);
                        e.failed = Some(why.kind);
                    }
                    (Some(_), _) => drop(jobs.remove(&job_id)),
                    (None, _) => {}
                }
            });
        }
        self.status(job_id, src, out)
    }

    fn wants_proxy(&self, job_id: i64) -> bool {
        self.jobs().get(&job_id).is_some_and(|e| e.want_proxy)
    }

    async fn work(&self, job_id: i64, source: SourceKey, src: &Path, out: &Path, secs: Option<f64>, percent: &Arc<AtomicU8>, cancel: &CancellationToken) -> Result<(), Failure> {
        let mut info = match Info::read(out, &source) {
            Some(i) => i,
            None => {
                // What is there was made from another file.
                let _ = std::fs::remove_dir_all(out);
                let mut probe = probe::probe(&self.0.ffprobe, src).await.map_err(|e| {
                    let why = format!("the video could not be read: {e:#}");
                    let kind = if why.contains(probe::NO_PICTURE) { ErrorKind::NoVideo } else { ErrorKind::Unreadable };
                    Failure { kind, why }
                })?;
                let mut play = playability(&probe, src);
                if !(probe.duration_secs.is_finite() && probe.duration_secs > 0.0) {
                    probe.duration_secs = secs.unwrap_or(0.0);
                    // Nor could a browser seek in it: a copy gets a length and an index.
                    if play == Play::Direct {
                        play = Play::Remux;
                    }
                }
                std::fs::create_dir_all(out).map_err(|e| format!("no folder for the preview: {e}"))?;
                let info = Info { source, play, probe, file: None };
                info.write(out)?;
                info
            }
        };
        omni_core::clip::note_used(out);
        let _one = tokio::select! {
            p = self.0.one.acquire() => p.map_err(|e| e.to_string())?,
            _ = cancel.cancelled() => return Err("stopped".into()),
        };
        if !out.join(STRIP_FILE).is_file() {
            if let Err(why) = self.strip(src, out, &info.probe, cancel).await {
                warn!("Job #{job_id}: no frame strip: {}", why.why);
            }
        }
        loop {
            if cancel.is_cancelled() {
                return Err("stopped".into());
            }
            if info.play != Play::Proxy && self.wants_proxy(job_id) {
                (info.play, info.file) = (Play::Proxy, None);
            }
            if !info.ready(out) {
                percent.store(0, Ordering::Relaxed);
                match self.make(&info, src, out, percent, cancel).await {
                    Ok(name) => info.file = Some(name),
                    Err(why) if info.play == Play::Remux && !cancel.is_cancelled() => {
                        info!("Job #{job_id}: its source could not be copied for the desk ({}); a small copy is made instead", why.why);
                        (info.play, info.file) = (Play::Proxy, None);
                        continue;
                    }
                    Err(why) => return Err(why),
                }
                info.write(out)?;
            }
            // Under the lock: a proxy asked for up to here is made, and one
            // asked for later finds no preparation and starts its own.
            let mut jobs = self.jobs();
            if info.play == Play::Proxy || !jobs.get(&job_id).is_some_and(|e| e.want_proxy) {
                jobs.remove(&job_id);
                return Ok(());
            }
        }
    }

    /// Make the copy or the proxy under a temp name and rename it when whole.
    async fn make(&self, info: &Info, src: &Path, out: &Path, percent: &Arc<AtomicU8>, cancel: &CancellationToken) -> Result<String, Failure> {
        if let Some((free, _)) = omni_core::selftest::disk_space(out) {
            room(free, bytes_needed(info.play, &info.probe))?;
        }
        let name = made_name(info.play, &info.probe);
        let tmp = out.join(format!("tmp_{name}"));
        let duration = info.probe.duration_secs.max(0.0);
        let args = if info.play == Play::Remux {
            remux_args(src, &tmp, &info.probe)
        } else {
            let encoder = self.0.encoder.get_or_try_init(|| async { preview::discover(&self.0.ffmpeg).await.ok_or(()) }).await;
            match encoder {
                Ok(PreviewEncoder::None) => return Err(Failure { kind: ErrorKind::NoEncoder, why: "this ffmpeg has no H.264 encoder".into() }),
                Ok(e) => proxy_args(src, &tmp, &info.probe, *e),
                Err(()) => return Err("ffmpeg did not answer".into()),
            }
        };
        let percent = percent.clone();
        let opts = RunOpts::new(Duration::from_secs_f64(4.0 * duration.min(48.0 * 3600.0) + 300.0))
            .with_idle_timeout(Duration::from_secs(180))
            .below_normal_priority()
            .with_cancel(cancel.clone())
            .on_stdout_line(move |line| {
                let Some(us) = line.strip_prefix("out_time_us=").and_then(|v| v.trim().parse::<f64>().ok()) else { return };
                if duration > 0.0 {
                    percent.store((us / 10_000.0 / duration).clamp(0.0, 99.0) as u8, Ordering::Relaxed);
                }
            });
        let made = run_ffmpeg(&self.0.ffmpeg, args, opts).await.and_then(|()| std::fs::rename(&tmp, out.join(name)).map_err(|e| format!("could not keep the preview: {e}").into()));
        if made.is_err() {
            let _ = std::fs::remove_file(&tmp);
        }
        made.map(|()| name.to_string())
    }

    /// The strip, frame by frame with fast seeks: a 2 h file takes seconds. A
    /// frame that cannot be read shows its neighbour.
    async fn strip(&self, src: &Path, out: &Path, p: &SourceProbe, cancel: &CancellationToken) -> Result<(), Failure> {
        let dir = out.join("frames");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        let made = self.strip_in(&dir, src, out, p, cancel).await;
        let _ = std::fs::remove_dir_all(&dir);
        made
    }

    async fn strip_in(&self, dir: &Path, src: &Path, out: &Path, p: &SourceProbe, cancel: &CancellationToken) -> Result<(), Failure> {
        let opts = || RunOpts::new(Duration::from_secs(30)).below_normal_priority().with_cancel(cancel.clone()).with_current_dir(dir);
        let name = |i: usize| format!("f{i:02}.jpg");
        let until = tokio::time::Instant::now() + Duration::from_secs(240);
        let mut have = Vec::new();
        let mut last = Err(Failure::from("no time for a frame"));
        for i in 0..STRIP_FRAMES {
            if cancel.is_cancelled() {
                return Err("stopped".into());
            }
            if tokio::time::Instant::now() > until {
                break;
            }
            let at = (i as f64 + 0.5) * p.picture_secs().max(0.0) / STRIP_FRAMES as f64;
            last = run_ffmpeg(&self.0.ffmpeg, frame_args(src, p, at, &name(i)), opts()).await;
            // ffmpeg can end well with no frame.
            if last.is_ok() && dir.join(name(i)).is_file() {
                have.push(i);
            }
        }
        for i in (0..STRIP_FRAMES).filter(|i| !have.contains(i)) {
            let Some(near) = have.iter().min_by_key(|h| h.abs_diff(i)) else {
                return Err(last.err().unwrap_or_else(|| "no frame could be read".into()));
            };
            std::fs::copy(dir.join(name(*near)), dir.join(name(i))).map_err(|e| e.to_string())?;
        }
        // Plain names below the working folder: a `%` in the folder's own path is no pattern.
        let tile = format!("tile={STRIP_FRAMES}x1");
        let args = ["-hide_banner", "-nostdin", "-y", "-start_number", "0", "-i", "f%02d.jpg", "-vf", &tile, "-frames:v", "1", "-q:v", "4", "-update", "1", "strip.jpg"];
        run_ffmpeg(&self.0.ffmpeg, strings(&args), opts()).await?;
        std::fs::rename(dir.join("strip.jpg"), out.join(STRIP_FILE)).map_err(|e| e.to_string().into())
    }
}

async fn run_ffmpeg(ffmpeg: &Path, args: Vec<String>, opts: RunOpts) -> Result<(), Failure> {
    match process::run(ffmpeg, args, opts).await {
        Ok(o) if o.success => Ok(()),
        Ok(o) if o.cancelled => Err("stopped".into()),
        Ok(o) if o.timed_out => {
            Err(Failure { kind: ErrorKind::Timeout, why: format!("ffmpeg timed out after {:.0} s", o.elapsed.as_secs_f64()) })
        }
        Ok(o) => Err(format!("ffmpeg ended with {:?}: {}", o.exit_code, o.stderr_tail.trim().lines().last().unwrap_or_default()).into()),
        Err(e) => Err(format!("{e:#}").into()),
    }
}

#[cfg(test)]
#[path = "source_preview_tests.rs"]
mod tests;
