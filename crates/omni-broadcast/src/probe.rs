//! Source inspection via ffprobe (plan P1.5).
//!
//! Everything the transcoder needs to decide how to reach Sony XDCAM HD422
//! 1080i50 comes from here. Two rules matter more than the parsing:
//!
//! * **A failed probe is not "no audio"** (defect D-07). The old code mapped an
//!   ffprobe error to `(0.0, 0)` channels, so an unreadable source was
//!   transcoded to eight silent tracks and delivered — a silent clip on air
//!   with nothing in the log. [`probe`] returns an error; the pipeline sends the
//!   job to review.
//! * **Scan type decides the filter chain.** Feeding a 25p source through
//!   `tinterlace` without first doubling to 50 fps halves the frame rate
//!   (defect D-08), so [`ScanType`] is what the decision matrix keys on.

use std::path::Path;
use std::time::Duration;

use anyhow::{anyhow, Context, Result};
use omni_core::process::run_capture;
use serde::{Deserialize, Serialize};

/// ffprobe should answer in seconds; a minute means something is very wrong
/// (an unreadable network path, a source that is actually a live stream).
pub const PROBE_TIMEOUT: Duration = Duration::from_secs(60);

/// How the source is scanned. Drives the whole video filter chain.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ScanType {
    Progressive,
    /// Interlaced, top field first.
    InterlacedTff,
    /// Interlaced, bottom field first — needs field-order conversion.
    InterlacedBff,
    /// ffprobe reported `unknown`. Treated as progressive, which is the safe
    /// assumption for web sources: almost all of them are, and treating a
    /// progressive source as interlaced tears every frame.
    Unknown,
}

impl ScanType {
    fn from_field_order(raw: Option<&str>) -> Self {
        match raw.unwrap_or("").trim() {
            "tt" | "tb" => Self::InterlacedTff,
            "bb" | "bt" => Self::InterlacedBff,
            "progressive" => Self::Progressive,
            _ => Self::Unknown,
        }
    }

    pub fn is_interlaced(&self) -> bool {
        matches!(self, Self::InterlacedTff | Self::InterlacedBff)
    }
}

/// The selected video stream.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VideoStream {
    pub index: usize,
    pub codec: String,
    pub width: u32,
    pub height: u32,
    /// Frames per second, from `r_frame_rate` (falling back to `avg_frame_rate`).
    pub fps: f64,
    pub scan: ScanType,
    pub pix_fmt: Option<String>,
    /// The stream's own length (ffprobe's stream `duration`), when it reports
    /// a finite one above zero. Sets the output length (P18.21); `None` for
    /// containers that only give a format duration (Matroska, WebM).
    #[serde(default)]
    pub duration_secs: Option<f64>,
}

/// The selected audio stream, if the source has one.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AudioStream {
    pub index: usize,
    pub codec: String,
    pub channels: u32,
    pub channel_layout: Option<String>,
    pub sample_rate: u32,
    pub language: Option<String>,
    pub is_default: bool,
}

/// Everything the transcoder needs to know about a source file.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SourceProbe {
    pub duration_secs: f64,
    pub size_bytes: u64,
    pub video: VideoStream,
    /// `None` means the source genuinely has no audio stream. It never means
    /// "we could not tell" — that case is an `Err` from [`probe`].
    pub audio: Option<AudioStream>,
    /// How many audio streams the source has, for the job event when we pick one.
    pub audio_stream_count: usize,
    /// ffprobe's `format.format_name` (comma-separated demuxer names). Empty
    /// for values stored before this field existed.
    #[serde(default)]
    pub container: String,
    /// ffprobe's `format.start_time`: where the file's timeline starts, the
    /// earliest start of any stream (P18.21).
    #[serde(default)]
    pub start_secs: Option<f64>,
    /// The index of the file's first video stream, cover art included: the
    /// one the transcode's `[0:v:0]` takes (P18.21).
    #[serde(default)]
    pub first_video_index: Option<usize>,
}

impl SourceProbe {
    /// Frames the output should contain: duration at exactly 25 fps.
    ///
    /// The in-house suite compares this against the delivered MXF's frame count
    /// to catch rate errors that a codec/pixel-format check cannot see.
    pub fn expected_output_frames(&self) -> u64 {
        (self.duration_secs * 25.0).round().max(0.0) as u64
    }

    /// Where the picture ends, in seconds from the start: the end a piece can
    /// have. The file itself can be longer (sound after the last picture).
    pub fn picture_secs(&self) -> f64 {
        self.video.duration_secs.map_or(self.duration_secs, |v| v.min(self.duration_secs))
    }

    /// This source as if it held only `cut` (P23.3): everything that follows
    /// the length (limits, free space, progress, the checks) follows the piece.
    pub fn of_piece(mut self, cut: &omni_core::clip::Cut) -> Self {
        self.duration_secs = cut.len_secs();
        self.video.duration_secs = Some(cut.len_secs());
        self
    }
}

/// The longest source the station takes, in seconds: 3 hours (P17.66, owner
/// question 7). Longer, it would only end TRANSCODE_TIMEOUT after 3 hours of work.
pub const MAX_SOURCE_SECONDS: f64 = 10_800.0;

/// Slack over the limit before a source is refused: a nominal 3:00:00 file
/// probes a few hundredths of a second long (container rounding).
const SOURCE_LENGTH_SLACK_SECS: f64 = 1.0;

/// Refuse a source longer than [`MAX_SOURCE_SECONDS`] (plus one second of
/// slack) as SOURCE_TOO_LONG, which is never retried. An unknown length (0,
/// or not a number) passes: the transcode limit then follows the file's
/// size, as before.
pub fn check_source_length(duration_secs: f64) -> Result<()> {
    check_source_length_against(duration_secs, MAX_SOURCE_SECONDS)
}

/// [`check_source_length`] with the limit given: the engine's, which only a
/// test sets to anything but [`MAX_SOURCE_SECONDS`].
pub fn check_source_length_against(duration_secs: f64, max_secs: f64) -> Result<()> {
    if duration_secs.is_finite() && duration_secs > max_secs + SOURCE_LENGTH_SLACK_SECS {
        return Err(anyhow!(
            "the source is {:.1} s long; the limit is {:.0} s",
            duration_secs,
            max_secs
        )
        .context(crate::errors::ErrorCode::SourceTooLong.as_str()));
    }
    Ok(())
}

/// Containers that are really lists of other inputs (P2.11). A source file
/// naming one is refused: following it could reach the network or other files.
const PLAYLIST_CONTAINERS: [&str; 7] = ["hls", "applehttp", "dash", "concat", "lavfi", "avisynth", "vapoursynth"];

/// The only demuxers ffmpeg may pick for a job source (`-format_whitelist`,
/// P2.11). Names are the individual tokens of ffmpeg's demuxer names (the mov
/// demuxer is `mov,mp4,m4a,3gp,3g2,mj2`). Anything that references other inputs
/// (hls, dash, concat, sdp, avisynth, vapoursynth, ...) is absent, so ffmpeg
/// refuses it before reading a single segment. Audio-only demuxers are absent
/// because `parse` needs a video stream. Verified against ffmpeg n9.0.2.
pub const SOURCE_DEMUXERS: &str = "mov,mp4,m4a,3gp,3g2,mj2,matroska,webm,mpegts,mpeg,avi,asf,flv,mxf,dv,gxf,ogg,h264,hevc,m4v,mpegvideo,image2,jpeg_pipe,png_pipe,bmp_pipe,webp_pipe,gif";

/// ffprobe arguments for a source file. The source is local-file-only: a
/// playlist inside it must not make ffprobe open a URL, a UNC path or another
/// job's file (P2.11).
pub fn probe_args(media: &Path) -> Vec<String> {
    [
        "-v",
        "error",
        "-print_format",
        "json",
        "-show_streams",
        "-show_format",
        "-format_whitelist",
        SOURCE_DEMUXERS,
        "-protocol_whitelist",
        "file",
    ]
    .iter()
    .map(|s| s.to_string())
    .chain(std::iter::once(media.to_string_lossy().into_owned()))
    .collect()
}

/// Which playlist kind the start of a file is, if any. Pure; see
/// [`refuse_playlist_text`].
fn sniff_playlist(head: &[u8]) -> Option<&'static str> {
    let body = head.strip_prefix(&[0xEF, 0xBB, 0xBF][..]).unwrap_or(head);
    let start = body.iter().position(|b| !b.is_ascii_whitespace()).unwrap_or(body.len());
    let body = &body[start..];
    let starts = |p: &[u8]| body.len() >= p.len() && body[..p.len()].eq_ignore_ascii_case(p);
    if starts(b"#EXTM3U") {
        Some("hls")
    } else if starts(b"ffconcat") {
        Some("concat")
    } else if head.windows(4).any(|w| w == b"<MPD") {
        Some("dash")
    } else {
        None
    }
}

/// Refuse a text playlist before ffprobe opens it: ffprobe reads the first
/// segment while working out the container, which would already touch a UNC
/// path (NTLM leak) or another job's file (P2.11). A read failure is not an
/// error here; ffprobe reports it as it always did.
fn refuse_playlist_text(media: &Path) -> Result<()> {
    use std::io::Read;
    let mut head = Vec::with_capacity(4096);
    let read = std::fs::File::open(media).and_then(|f| f.take(4096).read_to_end(&mut head));
    if read.is_err() {
        return Ok(());
    }
    match sniff_playlist(&head) {
        Some(kind) => Err(anyhow!("source is a playlist ({kind}), not a media file")),
        None => Ok(()),
    }
}

/// Probe a media file.
///
/// Returns `Err` when ffprobe fails, returns unparseable JSON, or reports no
/// video stream. Callers must send the job to REQUIRES_REVIEW with
/// `error_code=PROBE_FAILED` rather than guessing (defect D-07).
pub async fn probe(ffprobe: &Path, media: &Path) -> Result<SourceProbe> {
    let sniff_path = media.to_path_buf();
    tokio::task::spawn_blocking(move || refuse_playlist_text(&sniff_path))
        .await
        .map_err(|e| anyhow!("playlist check did not finish: {e}"))??;

    let args = probe_args(media);

    let out = run_capture(ffprobe, args, PROBE_TIMEOUT)
        .await
        .with_context(|| format!("Could not run ffprobe at {ffprobe:?}"))?;

    if !out.success {
        return Err(anyhow!(
            "ffprobe failed for {media:?}{}: {}",
            if out.timed_out { " (timed out)" } else { "" },
            if out.stderr_tail.trim().is_empty() {
                "no diagnostic output".to_string()
            } else {
                out.stderr_tail.trim().to_string()
            }
        ));
    }

    parse(&out.stdout).with_context(|| format!("Could not interpret ffprobe output for {media:?}"))
}

/// The error of a file without a picture.
pub(crate) const NO_PICTURE: &str = "Source has no usable video stream";

/// Parse ffprobe's JSON. Split out so the decision matrix can be tested against
/// recorded output without running ffprobe.
pub fn parse(json: &str) -> Result<SourceProbe> {
    let v: serde_json::Value =
        serde_json::from_str(json).context("ffprobe did not return valid JSON")?;

    let container = v
        .pointer("/format/format_name")
        .and_then(|n| n.as_str())
        .unwrap_or("")
        .to_string();
    if let Some(bad) = container
        .split(',')
        .map(str::trim)
        .find(|n| PLAYLIST_CONTAINERS.contains(n))
    {
        return Err(anyhow!("source is a playlist container ({bad}), not a media file"));
    }

    let streams = v
        .get("streams")
        .and_then(|s| s.as_array())
        .ok_or_else(|| anyhow!("ffprobe output has no streams array"))?;

    let first_video_index = streams
        .iter()
        .find(|s| s.get("codec_type").and_then(|t| t.as_str()) == Some("video"))
        .and_then(|s| s.get("index").and_then(|x| x.as_u64()))
        .map(|i| i as usize);

    // Video: the largest raster that is not cover art. Some news-site MP4s carry
    // a poster image as a video stream; picking it would transcode a still.
    let video = streams
        .iter()
        .filter(|s| s.get("codec_type").and_then(|t| t.as_str()) == Some("video"))
        .filter(|s| {
            s.pointer("/disposition/attached_pic")
                .and_then(|d| d.as_i64())
                .unwrap_or(0)
                == 0
        })
        .max_by_key(|s| {
            let w = s.get("width").and_then(|x| x.as_u64()).unwrap_or(0);
            let h = s.get("height").and_then(|x| x.as_u64()).unwrap_or(0);
            w * h
        })
        .ok_or_else(|| anyhow!(NO_PICTURE))?;

    let width = video.get("width").and_then(|x| x.as_u64()).unwrap_or(0) as u32;
    let height = video.get("height").and_then(|x| x.as_u64()).unwrap_or(0) as u32;
    if width == 0 || height == 0 {
        return Err(anyhow!("Video stream reports a zero dimension"));
    }

    let fps = parse_rational(video.get("r_frame_rate").and_then(|x| x.as_str()))
        .or_else(|| parse_rational(video.get("avg_frame_rate").and_then(|x| x.as_str())))
        .unwrap_or(0.0);
    if !(fps.is_finite() && fps > 0.0) {
        return Err(anyhow!("Video stream reports no usable frame rate"));
    }

    let video = VideoStream {
        index: video.get("index").and_then(|x| x.as_u64()).unwrap_or(0) as usize,
        codec: video
            .get("codec_name")
            .and_then(|x| x.as_str())
            .unwrap_or("unknown")
            .to_string(),
        width,
        height,
        fps,
        scan: ScanType::from_field_order(video.get("field_order").and_then(|x| x.as_str())),
        pix_fmt: video
            .get("pix_fmt")
            .and_then(|x| x.as_str())
            .map(str::to_string),
        duration_secs: video
            .get("duration")
            .and_then(|d| d.as_str())
            .and_then(|d| d.trim().parse::<f64>().ok())
            .filter(|d| d.is_finite() && *d > 0.0),
    };

    let audio_streams: Vec<&serde_json::Value> = streams
        .iter()
        .filter(|s| s.get("codec_type").and_then(|t| t.as_str()) == Some("audio"))
        .collect();

    // Preference order: the stream flagged default, then Greek, then English,
    // then whichever has the most channels. A foreign-language second track on
    // an agency feed is a real thing to get wrong on air.
    let chosen = audio_streams
        .iter()
        .copied()
        .max_by_key(|s| {
            let is_default = s
                .pointer("/disposition/default")
                .and_then(|d| d.as_i64())
                .unwrap_or(0);
            let lang = s
                .pointer("/tags/language")
                .and_then(|l| l.as_str())
                .unwrap_or("")
                .to_ascii_lowercase();
            let lang_rank = match lang.as_str() {
                "el" | "ell" | "gre" => 3,
                "en" | "eng" => 2,
                "" => 1,
                _ => 0,
            };
            let channels = s.get("channels").and_then(|c| c.as_u64()).unwrap_or(0);
            (is_default, lang_rank, channels)
        })
        .map(|s| AudioStream {
            index: s.get("index").and_then(|x| x.as_u64()).unwrap_or(0) as usize,
            codec: s
                .get("codec_name")
                .and_then(|x| x.as_str())
                .unwrap_or("unknown")
                .to_string(),
            channels: s.get("channels").and_then(|c| c.as_u64()).unwrap_or(0) as u32,
            channel_layout: s
                .get("channel_layout")
                .and_then(|x| x.as_str())
                .map(str::to_string),
            sample_rate: s
                .get("sample_rate")
                .and_then(|x| x.as_str())
                .and_then(|x| x.parse().ok())
                .unwrap_or(0),
            language: s
                .pointer("/tags/language")
                .and_then(|l| l.as_str())
                .map(str::to_string),
            is_default: s
                .pointer("/disposition/default")
                .and_then(|d| d.as_i64())
                .unwrap_or(0)
                == 1,
        })
        // A stream that reports zero channels is not usable audio.
        .filter(|a| a.channels > 0);

    let duration_secs = v
        .pointer("/format/duration")
        .and_then(|d| d.as_str())
        .and_then(|d| d.parse::<f64>().ok())
        .or_else(|| {
            streams
                .iter()
                .filter_map(|s| s.get("duration").and_then(|d| d.as_str()))
                .filter_map(|d| d.parse::<f64>().ok())
                .fold(None, |acc: Option<f64>, d| Some(acc.map_or(d, |a| a.max(d))))
        })
        .unwrap_or(0.0);

    Ok(SourceProbe {
        duration_secs,
        size_bytes: v
            .pointer("/format/size")
            .and_then(|s| s.as_str())
            .and_then(|s| s.parse().ok())
            .unwrap_or(0),
        video,
        audio: chosen,
        audio_stream_count: audio_streams.len(),
        container,
        start_secs: v
            .pointer("/format/start_time")
            .and_then(|d| d.as_str())
            .and_then(|d| d.trim().parse::<f64>().ok())
            .filter(|d| d.is_finite()),
        first_video_index,
    })
}

/// The longest length the transcode plan takes from a source (P18.21).
/// Anything longer is a broken header, not a programme.
pub const MAX_PLANNED_SECS: f64 = 86_400.0;

/// A gap between two pictures longer than this means the stream's clock
/// jumps or pictures are missing: its length is not proven (P18.21).
pub const MAX_PACKET_GAP_SECS: f64 = 1.0;

/// Whether the file's real contents prove the length its header claims
/// (P18.21). Only a proven length lets the transcode end the output at an
/// exact frame; otherwise the plan is the one before P18.21 and every safety
/// net (the truncation check, the gate, the second route) sees what it saw.
#[derive(Debug, Clone, PartialEq)]
pub enum LengthProof {
    /// The picture's real length in seconds, from its first packet to the end
    /// of its last.
    Proven(f64),
    /// Why not, for the plan note.
    NotProven(String),
}

/// The length the header claims for the picture: the video stream's own when
/// it has one, else the format's. `Err` when it is missing, zero, negative,
/// not finite or over [`MAX_PLANNED_SECS`].
pub fn length_claim(probe: &SourceProbe) -> Result<f64, String> {
    let claim = probe.video.duration_secs.unwrap_or(probe.duration_secs);
    if claim.is_finite() && claim > 0.0 && claim <= MAX_PLANNED_SECS {
        Ok(claim)
    } else {
        Err(format!("the header gives no usable length ({claim})"))
    }
}

/// ffprobe arguments that list every packet of the chosen video stream, time
/// and duration only. Demux only, nothing is decoded; same local-file limits
/// as [`probe_args`].
pub fn packet_scan_args(media: &Path, video_index: usize) -> Vec<String> {
    let mut args: Vec<String> = [
        "-v",
        "error",
        "-select_streams",
        &video_index.to_string(),
        "-show_entries",
        "packet=pts_time,duration_time",
        "-of",
        "csv=p=0",
        "-format_whitelist",
        SOURCE_DEMUXERS,
        "-protocol_whitelist",
        "file",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect();
    args.push(media.to_string_lossy().into_owned());
    args
}

/// Judge a packet scan (`packet_scan_args` output, one `pts,duration` line per
/// packet) against the header's claim (P18.21). Proven only when every packet
/// has a time, no two pictures are more than [`MAX_PACKET_GAP_SECS`] apart,
/// and the picture's real length is within one source frame of the claim. A
/// cut file falls short of the claim, a header that understates the length
/// falls short of the picture, and a clock jump leaves a gap: none is proven.
pub fn prove_length(probe: &SourceProbe, scan: &str) -> LengthProof {
    let claim = match length_claim(probe) {
        Ok(c) => c,
        Err(why) => return LengthProof::NotProven(why),
    };
    if !(probe.video.fps.is_finite() && probe.video.fps > 0.0) {
        return LengthProof::NotProven("no usable frame rate".into());
    }
    // The scan reads the chosen stream; the graph takes `[0:v:0]`. Only when
    // they are the same stream does one's length end the other's picture.
    if probe.first_video_index != Some(probe.video.index) {
        return LengthProof::NotProven("the chosen picture is not the file's first video stream".into());
    }
    let frame = 1.0 / probe.video.fps;
    let mut pts: Vec<f64> = Vec::new();
    let mut end = f64::NEG_INFINITY;
    for line in scan.lines().map(str::trim).filter(|l| !l.is_empty()) {
        let mut fields = line.split(',');
        let Some(t) = fields.next().and_then(|t| t.trim().parse::<f64>().ok()).filter(|t| t.is_finite()) else {
            return LengthProof::NotProven(format!("a picture has no time ({line:?})"));
        };
        let d = fields
            .next()
            .and_then(|d| d.trim().parse::<f64>().ok())
            .filter(|d| d.is_finite() && *d > 0.0)
            .unwrap_or(frame);
        pts.push(t);
        end = end.max(t + d);
    }
    if pts.is_empty() {
        return LengthProof::NotProven("the file holds no picture".into());
    }
    pts.sort_by(f64::total_cmp);
    // `-t` counts from the start of the file, not of the picture: a picture
    // that starts later (a delayed video, an empty edit) would lose its last
    // seconds to it.
    let late = pts[0] - probe.start_secs.unwrap_or(0.0);
    if late.abs() > frame / 2.0 {
        return LengthProof::NotProven(format!("the picture starts {late:.3} s after the file"));
    }
    if let Some(gap) = pts.windows(2).map(|w| w[1] - w[0]).find(|g| *g > MAX_PACKET_GAP_SECS) {
        return LengthProof::NotProven(format!("a {gap:.3} s gap in the picture"));
    }
    let real = end - pts[0];
    if (real - claim).abs() > frame + 1e-3 {
        return LengthProof::NotProven(format!("the picture lasts {real:.3} s, the header says {claim:.3} s"));
    }
    LengthProof::Proven(real)
}

/// A place where the source itself has neither picture nor sound (P25.9).
#[derive(Debug, Clone, PartialEq)]
pub struct SourceHole {
    /// Seconds from the source's first picture.
    pub at_secs: f64,
    pub len_secs: f64,
}

/// The packet times of a scan ([`packet_scan_args`] output), sorted: packets
/// come in decode order. A line without a time is skipped.
fn packet_times(scan: &str) -> Vec<f64> {
    let mut times: Vec<f64> =
        scan.lines().filter_map(|l| l.split(',').next()?.trim().parse::<f64>().ok()).filter(|t| t.is_finite()).collect();
    times.sort_by(f64::total_cmp);
    times
}

/// Where one stream's packets, pictures or sound, are more than
/// [`MAX_PACKET_GAP_SECS`] apart: the times on both sides of each gap. From the
/// times, never the durations: in MP4 the packet before a hole carries the hole
/// as its duration.
pub fn packet_gaps(scan: &str) -> Vec<(f64, f64)> {
    packet_times(scan).windows(2).filter(|w| w[1] - w[0] > MAX_PACKET_GAP_SECS).map(|w| (w[0], w[1])).collect()
}

/// The holes of a source: a gap in the picture and a gap in the sound over the
/// same time, for longer than [`MAX_PACKET_GAP_SECS`] (P25.9). A slideshow has
/// gaps in its picture only, a silent part none at all, and neither is a hole.
pub fn source_holes(video_scan: &str, audio_scan: &str) -> Vec<SourceHole> {
    let Some(first) = packet_times(video_scan).first().copied() else { return Vec::new() };
    let sound = packet_gaps(audio_scan);
    packet_gaps(video_scan)
        .iter()
        .flat_map(|v| sound.iter().map(move |a| (v.0.max(a.0), v.1.min(a.1))))
        .filter(|(from, to)| to - from > MAX_PACKET_GAP_SECS)
        .map(|(from, to)| SourceHole { at_secs: from - first, len_secs: to - from })
        .collect()
}

/// ffprobe reports rates as `"25/1"` or `"30000/1001"`.
fn parse_rational(raw: Option<&str>) -> Option<f64> {
    let raw = raw?.trim();
    let (num, den) = raw.split_once('/')?;
    let num: f64 = num.trim().parse().ok()?;
    let den: f64 = den.trim().parse().ok()?;
    if den == 0.0 {
        return None;
    }
    Some(num / den)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn json_with(video_extra: &str, audio: &str) -> String {
        format!(
            r#"{{
              "streams": [
                {{ "index": 0, "codec_type": "video", "codec_name": "h264",
                   "width": 1920, "height": 1080 {video_extra} }}
                {audio}
              ],
              "format": {{ "duration": "12.500000", "size": "10485760" }}
            }}"#
        )
    }

    fn json_with_format(name: &str) -> String {
        format!(
            r#"{{"streams":[{{"index":0,"codec_type":"video","codec_name":"h264",
              "width":1280,"height":720,"r_frame_rate":"25/1"}}],
              "format":{{"format_name":"{name}","duration":"2.0","size":"100"}}}}"#
        )
    }

    /// P17.66: a source over 3 hours is SOURCE_TOO_LONG, never retried and
    /// never sent down the second route; 3 hours with up to one second of
    /// slack, and an unknown length, pass.
    #[test]
    fn a_source_over_three_hours_is_refused_as_source_too_long() {
        use crate::errors::{code_in_text, ErrorCode};
        assert_eq!(MAX_SOURCE_SECONDS, 10_800.0);
        for ok in [60.0, 10_800.0, 10_800.04, 10_801.0] {
            assert!(check_source_length(ok).is_ok(), "{ok} s must pass");
        }
        for unknown in [0.0, -1.0, f64::NAN, f64::INFINITY] {
            assert!(check_source_length(unknown).is_ok(), "unknown length {unknown} must pass");
        }
        let e = check_source_length(10_801.5).expect_err("10801.5 s");
        assert!(format!("{e:#}").contains("10801.5 s long"), "{e:#}");
        assert!(check_source_length_against(50.0, 40.0).is_err());
        assert!(check_source_length_against(50.0, 1e9).is_ok());
        for long in [10_801.5, 4.0 * 3600.0] {
            let e = check_source_length(long).expect_err("over 3 hours must fail");
            let text = format!("{e:#}");
            assert_eq!(code_in_text(&text), Some(ErrorCode::SourceTooLong), "{text}");
            assert!(!ErrorCode::SourceTooLong.is_retryable());
            assert_eq!(crate::second_route::applies(&e), None, "{text}");
        }
    }

    #[test]
    fn playlist_containers_are_refused_and_media_containers_are_not() {
        for name in ["hls", "applehttp", "dash", "concat", "lavfi", "mov,mp4,hls"] {
            let e = parse(&json_with_format(name)).unwrap_err();
            assert!(format!("{e:#}").contains("playlist container"), "{name}: {e:#}");
        }
        let e = parse(&json_with_format("hls")).unwrap_err();
        assert!(format!("{e:#}").contains("(hls)"), "{e:#}");
        let p = parse(&json_with_format("mov,mp4,m4a,3gp,3g2,mj2")).unwrap();
        assert_eq!(p.container, "mov,mp4,m4a,3gp,3g2,mj2");
        assert_eq!(parse(&json_with_format("image2")).unwrap().container, "image2");
    }

    #[test]
    fn playlist_text_is_sniffed_from_the_first_bytes() {
        let mut bom = vec![0xEF, 0xBB, 0xBF];
        bom.extend_from_slice(b"\n#extm3u\n#EXTINF:2,\nx.ts");
        assert_eq!(sniff_playlist(&bom), Some("hls"));
        assert_eq!(sniff_playlist(b"ffconcat version 1.0\nfile a.mp4"), Some("concat"));
        assert_eq!(sniff_playlist(b"<?xml version=1?>\n<MPD xmlns=\"x\">"), Some("dash"));
        assert_eq!(sniff_playlist(&[0, 0, 0, 0x18, b'f', b't', b'y', b'p', b'i', b's', b'o', b'm']), None);
        assert_eq!(sniff_playlist(b""), None);
    }

    #[tokio::test]
    async fn a_playlist_is_refused_before_ffprobe_is_started() {
        // The ffprobe path does not exist: reaching it would say "Could not
        // run ffprobe". The playlist message proves it was never started.
        let dir = tempfile::tempdir().unwrap();
        let m3u8 = dir.path().join("source.m3u8");
        let bs = char::from(92u8);
        let unc = format!("{bs}{bs}127.0.0.1{bs}omni-nonexistent{bs}x.ts");
        std::fs::write(&m3u8, format!("#EXTM3U\n#EXTINF:2.0,\n{unc}\n")).unwrap();
        let err = probe(Path::new("Z:/no/such/ffprobe.exe"), &m3u8).await.unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("source is a playlist (hls)"), "{msg}");
        assert!(!msg.contains("Could not run ffprobe"), "{msg}");
    }

    #[test]
    fn probe_args_restrict_the_source_to_local_files() {
        let a = probe_args(Path::new("source.m3u8"));
        let i = a.iter().position(|x| x == "source.m3u8").unwrap();
        assert_eq!(&a[i - 4..i], ["-format_whitelist", SOURCE_DEMUXERS, "-protocol_whitelist", "file"]);
    }

    #[test]
    fn reads_rate_scan_and_geometry() {
        let p = parse(&json_with(
            r#", "r_frame_rate": "25/1", "field_order": "progressive", "pix_fmt": "yuv420p""#,
            "",
        ))
        .unwrap();
        assert_eq!(p.video.width, 1920);
        assert_eq!(p.video.fps, 25.0);
        assert_eq!(p.video.scan, ScanType::Progressive);
        assert_eq!(p.duration_secs, 12.5);
        assert!(p.audio.is_none());
        assert_eq!(p.expected_output_frames(), 313); // 12.5 * 25 = 312.5 -> 313
    }

    /// P18.21: the video stream's own length is read, and only a finite
    /// length above zero counts; the format duration is not copied into it.
    #[test]
    fn reads_the_video_streams_own_duration_when_it_is_usable() {
        let rate = r#", "r_frame_rate": "30000/1001""#;
        let p = parse(&json_with(&format!(r#"{rate}, "duration": "9.966667""#), "")).unwrap();
        assert_eq!(p.video.duration_secs, Some(9.966667));
        assert_eq!(p.duration_secs, 12.5, "the format duration is unchanged");
        for bad in ["0.000000", "-1.0", "N/A", "nan", "inf", ""] {
            let p = parse(&json_with(&format!(r#"{rate}, "duration": "{bad}""#), "")).unwrap();
            assert_eq!(p.video.duration_secs, None, "{bad:?}");
        }
        let p = parse(&json_with(rate, "")).unwrap();
        assert_eq!(p.video.duration_secs, None, "no stream duration (Matroska)");
        // A probe stored before the field existed still reads.
        let mut v = serde_json::to_value(&p).unwrap();
        v["video"].as_object_mut().unwrap().remove("duration_secs");
        let old: SourceProbe = serde_json::from_value(v).unwrap();
        assert_eq!(old.video.duration_secs, None);
    }

    #[test]
    fn ntsc_rational_rates_are_read_exactly() {
        let p = parse(&json_with(r#", "r_frame_rate": "30000/1001""#, "")).unwrap();
        assert!((p.video.fps - 29.97).abs() < 0.001, "got {}", p.video.fps);
    }

    #[test]
    fn field_order_maps_to_scan_type() {
        for (raw, expected) in [
            ("tt", ScanType::InterlacedTff),
            ("tb", ScanType::InterlacedTff),
            ("bb", ScanType::InterlacedBff),
            ("bt", ScanType::InterlacedBff),
            ("progressive", ScanType::Progressive),
            ("unknown", ScanType::Unknown),
        ] {
            let p = parse(&json_with(
                &format!(r#", "r_frame_rate": "25/1", "field_order": "{raw}""#),
                "",
            ))
            .unwrap();
            assert_eq!(p.video.scan, expected, "field_order={raw}");
        }
    }

    #[test]
    fn cover_art_is_never_chosen_as_the_video_stream() {
        // A news-site MP4 with an embedded poster image. Picking it would
        // transcode a still frame and deliver a 12-second photo.
        let json = r#"{
          "streams": [
            { "index": 0, "codec_type": "video", "codec_name": "mjpeg",
              "width": 3840, "height": 2160, "r_frame_rate": "90000/1",
              "disposition": { "attached_pic": 1 } },
            { "index": 1, "codec_type": "video", "codec_name": "h264",
              "width": 1280, "height": 720, "r_frame_rate": "25/1" }
          ],
          "format": { "duration": "8.0", "size": "100" }
        }"#;
        let p = parse(json).unwrap();
        assert_eq!(p.video.codec, "h264");
        assert_eq!(p.video.width, 1280);
    }

    #[test]
    fn the_largest_real_video_stream_wins() {
        let json = r#"{
          "streams": [
            { "index": 0, "codec_type": "video", "codec_name": "h264",
              "width": 640, "height": 360, "r_frame_rate": "25/1" },
            { "index": 1, "codec_type": "video", "codec_name": "h264",
              "width": 1920, "height": 1080, "r_frame_rate": "25/1" }
          ],
          "format": { "duration": "8.0", "size": "100" }
        }"#;
        assert_eq!(parse(json).unwrap().video.width, 1920);
    }

    #[test]
    fn audio_selection_prefers_default_then_greek_then_english() {
        // An agency feed with international sound and a Greek commentary track:
        // picking the wrong one puts the wrong language on air.
        let json = r#"{
          "streams": [
            { "index": 0, "codec_type": "video", "codec_name": "h264",
              "width": 1920, "height": 1080, "r_frame_rate": "25/1" },
            { "index": 1, "codec_type": "audio", "codec_name": "aac", "channels": 2,
              "sample_rate": "48000", "tags": { "language": "eng" } },
            { "index": 2, "codec_type": "audio", "codec_name": "aac", "channels": 2,
              "sample_rate": "48000", "tags": { "language": "ell" } }
          ],
          "format": { "duration": "8.0", "size": "100" }
        }"#;
        let p = parse(json).unwrap();
        assert_eq!(p.audio.as_ref().unwrap().index, 2);
        assert_eq!(p.audio_stream_count, 2);

        // ...but an explicit default disposition beats language.
        let json = json.replace(
            r#"{ "index": 1, "codec_type": "audio", "codec_name": "aac", "channels": 2,
              "sample_rate": "48000", "tags": { "language": "eng" } }"#,
            r#"{ "index": 1, "codec_type": "audio", "codec_name": "aac", "channels": 2,
              "sample_rate": "48000", "disposition": { "default": 1 },
              "tags": { "language": "eng" } }"#,
        );
        assert_eq!(parse(&json).unwrap().audio.unwrap().index, 1);
    }

    #[test]
    fn a_zero_channel_audio_stream_is_not_treated_as_audio() {
        let json = json_with(
            r#", "r_frame_rate": "25/1""#,
            r#", { "index": 1, "codec_type": "audio", "codec_name": "aac", "channels": 0 }"#,
        );
        assert!(parse(&json).unwrap().audio.is_none());
    }

    #[test]
    fn unusable_sources_are_errors_not_silent_defaults() {
        // Every one of these used to collapse into "(0.0, 0)" -- duration zero,
        // no audio -- and get transcoded to a silent clip (defect D-07).
        assert!(parse("").is_err(), "empty output must be an error");
        assert!(parse("not json").is_err());
        assert!(parse(r#"{"format":{}}"#).is_err(), "missing streams array");
        assert!(
            parse(r#"{"streams":[],"format":{"duration":"5"}}"#).is_err(),
            "a source with no video stream must be an error"
        );
        // A video stream with no usable frame rate cannot be rate-converted.
        assert!(parse(&json_with(r#", "r_frame_rate": "0/0""#, "")).is_err());
        // Zero geometry.
        assert!(parse(
            r#"{"streams":[{"index":0,"codec_type":"video","width":0,"height":0,
                "r_frame_rate":"25/1"}],"format":{"duration":"5"}}"#
        )
        .is_err());
    }

    #[test]
    fn duration_falls_back_to_the_stream_when_the_container_omits_it() {
        // Common for fragmented MP4 pulled from an HLS manifest.
        let json = r#"{
          "streams": [
            { "index": 0, "codec_type": "video", "codec_name": "h264",
              "width": 1920, "height": 1080, "r_frame_rate": "25/1", "duration": "42.0" }
          ],
          "format": { "size": "100" }
        }"#;
        assert_eq!(parse(json).unwrap().duration_secs, 42.0);
    }

    /// A scan of packets every `step` seconds over each `(from, to)` part.
    fn scan_of(step: f64, parts: &[(f64, f64)]) -> String {
        let mut out = String::new();
        for (from, to) in parts {
            for i in 0..((to - from) / step).round() as usize {
                out.push_str(&format!("{:.6},{step:.6}\n", from + i as f64 * step));
            }
        }
        out
    }

    #[test]
    fn a_gap_is_two_neighbouring_packets_over_a_second_apart() {
        assert_eq!(packet_gaps(""), []);
        assert_eq!(packet_gaps("0.0,0.04\n"), []);
        // Exactly a second is none; the duration, here the hole's own, says nothing.
        assert_eq!(packet_gaps("0.0,1.0\n1.0,1.0\n2.0,9.0\n"), []);
        assert_eq!(packet_gaps("0.0,0.04\n1.0,6.5\n7.5,0.04\n"), [(1.0, 7.5)]);
        // Decode order, and lines without a time.
        assert_eq!(packet_gaps("0.0,0.04\n0.5,0.04\n0.25,0.04\nN/A,0.04\n\n3.0,N/A\n2.75\n"), [(0.5, 2.75)]);
    }

    #[test]
    fn a_hole_is_a_gap_in_picture_and_sound_at_the_same_place() {
        let whole = |step| scan_of(step, &[(1.4, 60.0)]);
        let holed = |step| scan_of(step, &[(1.4, 25.4), (31.4, 60.0)]);
        let found = source_holes(&holed(0.04), &holed(0.02));
        assert_eq!(found.len(), 1, "{found:?}");
        // From the first picture, not from zero.
        assert!((found[0].at_secs - 24.0).abs() < 0.05 && (found[0].len_secs - 6.0).abs() < 0.05, "{found:?}");
        // A slideshow, a missing sound, nothing at all, and no judgement.
        assert_eq!(source_holes(&scan_of(5.0, &[(0.0, 60.0)]), &scan_of(0.02, &[(0.0, 60.0)])), []);
        assert_eq!(source_holes(&holed(0.04), &whole(0.02)), []);
        assert_eq!(source_holes(&whole(0.04), &holed(0.02)), []);
        assert_eq!(source_holes(&whole(0.04), &whole(0.02)), []);
        assert_eq!(source_holes("", ""), []);
        assert_eq!(source_holes(&holed(0.04), ""), []);
        // At different places, or together for a second only.
        let sound = scan_of(0.02, &[(1.4, 40.0), (46.0, 60.0)]);
        assert_eq!(source_holes(&holed(0.04), &sound), []);
        assert_eq!(source_holes("0,1\n5,1\n", "0,1\n4,1\n9,1\n").len(), 1);
        assert_eq!(source_holes("0,1\n5,1\n", "1,1\n2,1\n3,1\n4,1\n9,1\n"), []);
        // Two holes, in order.
        let two = |step| scan_of(step, &[(0.0, 10.0), (12.0, 20.0), (29.0, 40.0)]);
        let found: Vec<i64> = source_holes(&two(0.04), &two(0.02)).iter().map(|h| h.at_secs.round() as i64).collect();
        assert_eq!(found, [10, 20]);
    }
}
