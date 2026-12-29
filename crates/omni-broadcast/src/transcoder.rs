use anyhow::{anyhow, Context, Result};
use std::time::Duration as StdDuration;

use omni_core::clip::Cut;
use omni_core::config::{GpuDecode, LivePerformance, PerformanceConfig};
use omni_core::process::RunOpts;

use crate::errors::{disk_full_text, ErrorCode};
use crate::probe::{LengthProof, SourceHole, SourceProbe};
use std::path::{Path, PathBuf};
use tracing::{info, warn};

pub struct TranscodeProgress {
    pub percent: f64,
    pub speed: String,
    pub eta: String,
}

pub struct Transcoder {
    ffmpeg_path: PathBuf,
    ffprobe_path: PathBuf,
    /// Kills the running ffmpeg and its children when cancelled (plan P1.15).
    cancel: Option<tokio_util::sync::CancellationToken>,
    /// CPU share, priority and GPU decoding, read as each tool starts (P22.6).
    performance: LivePerformance,
    /// Told how each encode ran (P22.6).
    notes: Option<EncodeNotes>,
    gpu_stall_limit: StdDuration,
    /// Only this piece of the source is measured and made (P23.3). The caller gives
    /// a probe whose length is the piece's ([`SourceProbe::of_piece`]).
    cut: Option<Cut>,
}


/// Measured loudness of the programme audio, from the first `loudnorm` pass.
///
/// EBU R128 normalisation is two-pass: pass one measures, pass two corrects
/// with `linear=true`. Dynamic mode is never used: it pumps on speech, and its
/// 3 s lookahead holds audio back until after the video has ended, so with the
/// `-shortest` the pad channels require the output is cut short — or, for a
/// clip under 3 s, has no audio at all and ffmpeg fails writing the MXF
/// trailer.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LoudnessMeasurement {
    pub input_i: f64,
    pub input_lra: f64,
    pub input_tp: f64,
    pub input_thresh: f64,
    pub target_offset: f64,
}

/// Smallest `measured_LRA` handed to loudnorm (see `build_plan`).
pub const MIN_MEASURED_LRA: f64 = 0.01;

/// Headroom kept below the true-peak ceiling when deciding whether loudnorm's
/// linear mode will hold. loudnorm makes the same test on the values we pass,
/// rounded to two decimals; erring on its side of the line would let it
/// switch to dynamic mode, which truncates the output.
pub const PEAK_DECISION_MARGIN_DB: f64 = 0.1;

/// `Some(reason)` when the transcode is shorter than its source by more than
/// 0.5 % (at least 1 s — sources often carry audio a few frames longer than
/// the video, and `-shortest` trims to the shorter one).
///
/// Deliberately tighter than the compliance gate's 2 %: 2 % of a 163 s clip
/// is 3.3 s, and the 2.8 s cut that dynamic loudnorm made fitted inside it.
pub fn truncation(source_secs: f64, output_secs: f64) -> Option<String> {
    if source_secs <= 1.0 {
        return None;
    }
    let tolerance = (source_secs * 0.005).max(1.0);
    (output_secs < source_secs - tolerance).then(|| {
        format!(
            "transcode is {output_secs:.2} s but the source is {source_secs:.2} s: the output was \
             cut short (check the audio chain in the plan note)"
        )
    })
}

/// The error for a transcode that `truncation` found cut short.
fn cut_short(msg: &str) -> anyhow::Error {
    anyhow!("{msg}").context(ErrorCode::TranscodeFailed.as_str())
}

/// loudnorm's upper bound for its `LRA` option.
pub const MAX_LRA_OPTION: f64 = 50.0;

/// The `LRA=` value for the linear pass: the target, or the clip's measured
/// range plus a margin when that is wider (see `build_plan`). loudnorm
/// compares against the values as printed to two decimals, so the margin
/// keeps rounding from landing on the refusing side.
pub fn linear_lra_ceiling(m: &LoudnessMeasurement, target: &LoudnessTarget) -> f64 {
    let needed = ((m.input_lra + 0.1) * 10.0).ceil() / 10.0;
    target.lra.max(needed).min(MAX_LRA_OPTION)
}

/// When a linear gain to the loudness target would lift true peak above the
/// ceiling, the gain that puts the peaks exactly at the ceiling instead, and
/// the loudness the programme then lands at.
///
/// Station policy (product owner, 2026-09-24): **the -1 dBTP ceiling wins**.
/// Such a clip is delivered under -23 LUFS by a plain linear gain; no
/// limiter, no dynamic processing. `None` when the normal two-pass linear
/// correction fits under the ceiling.
///
/// A linear gain moves true peak and integrated loudness by the same amount,
/// so both results are exact, not estimates.
pub fn peak_limited_gain(m: &LoudnessMeasurement, target: &LoudnessTarget) -> Option<(f64, f64)> {
    let gain_to_target = target.lufs - m.input_i;
    let peak_after = m.input_tp + gain_to_target;
    if peak_after <= target.true_peak - PEAK_DECISION_MARGIN_DB {
        return None;
    }
    // Within the decision margin the target itself still fits: take it.
    let gain = (target.true_peak - m.input_tp).min(gain_to_target);
    Some((gain, m.input_i + gain))
}

/// Loudness policy. Not configurable: the pipeline always uses `Default`
/// (EBU R128, -23 LUFS, -1 dBTP, LRA 7).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LoudnessTarget {
    pub enabled: bool,
    /// EBU R128 programme loudness, -23 LUFS for broadcast.
    pub lufs: f64,
    /// True-peak ceiling in dBTP.
    pub true_peak: f64,
    pub lra: f64,
}

impl Default for LoudnessTarget {
    fn default() -> Self {
        Self {
            enabled: true,
            lufs: -23.0,
            true_peak: -1.0,
            lra: 7.0,
        }
    }
}

/// The ffmpeg argument vector plus the branches that produced it.
#[derive(Debug, Clone, PartialEq)]
pub struct TranscodePlan {
    pub args: Vec<String>,
    /// Which video branch of the decision matrix was taken.
    pub video_branch: &'static str,
    /// Which audio branch was taken.
    pub branch: &'static str,
    /// Human-readable note recorded on the job, so an operator can see why a
    /// given source was handled the way it was.
    pub note: String,
}

/// Silence source for the six EBU R48 pad channels.
pub const SILENCE_SOURCE: &str = "anullsrc=r=48000:cl=mono";

/// Labels every output frame with Rec.709 primaries and transfer (P14.9).
///
/// The encoder writes its colour description from the frames it receives,
/// and the `-color_primaries` / `-color_trc` options below do not reach it:
/// without this the sequence display extension said 2/2/1 (unspecified,
/// unspecified, BT.709). The matrix and range are deliberately NOT set here:
/// `-colorspace bt709 -color_range tv` already make FFmpeg convert the
/// pixels from the source's own matrix, and labelling the frames bt709 first
/// would skip that conversion and change the picture (framemd5 checked:
/// with only these two keys the decoded video is identical to before).
pub const COLOUR_LABELS: &str = "setparams=color_primaries=bt709:color_trc=bt709";

/// Holds the last picture for at most two frames (P18.21): enough to cover
/// rounding up to the output's `-t`, never a frozen tail. A picture that
/// really ends earlier still ends the output early, through `-shortest`.
pub const VIDEO_HOLD: &str = "tpad=stop_mode=clone:stop_duration=0.08";

/// Whether the last output frame of a picture `secs` long has only its top
/// field in the source (P22.8): the picture ends in the first half of the last
/// of its `frames` frames, as 110 frames of 30p (91.67 frames of 25i) do.
///
/// The weave (`tinterlace`) then drops that single field, and a hold placed
/// after it starts one frame late, past `-t`: the output had one frame less
/// than its audio, `-shortest` cut the MPEG-2 stream after encoding, and
/// bmxtranswrap refused it ("Read fewer samples (90) than expected (91)") or
/// two frames were lost without a word. Held before the weave, the field gets
/// its partner. The exact limit is a quarter of a frame; a little under it, so
/// that no rounding of the source's times falls between the two.
fn ends_on_a_single_field(secs: f64, frames: u64) -> bool {
    frames as f64 - secs * 25.0 > 0.24
}

/// How many 25 fps frames the output of a source with a proven picture
/// length of `secs` has (P18.21): the nearest frame, at least one. Audio
/// that runs past the picture is cut at the picture's end, as before.
pub fn output_frames(secs: f64) -> u64 {
    ((secs * 25.0).round() as u64).max(1)
}

/// The `-t` value that ends the output after exactly `frames` frames. N/25 s
/// is a multiple of 0.04 s, so two decimals state it exactly.
pub fn output_length_arg(frames: u64) -> String {
    format!("{:.2}", frames as f64 / 25.0)
}

/// Scale and pad to the full 1920x1080 raster.
///
/// `force_original_aspect_ratio=decrease` plus `pad` is what pillarboxes a
/// vertical phone clip instead of stretching a face across the frame.
/// `interl=1` is set only on the interlaced pass-through branch, where the
/// scaler must treat the two fields separately or it blends them together.
fn scale_pad(interlaced_scaling: bool) -> String {
    format!(
        "scale=1920:1080:force_original_aspect_ratio=decrease:interl={}:flags=bicubic,\
         pad=1920:1080:(ow-iw)/2:(oh-ih)/2:black,format=yuv422p",
        if interlaced_scaling { 1 } else { 0 }
    )
}

/// Build the video filter chain for a source (plan P1.5, defect D-08).
///
/// `tinterlace=interleave_top` weaves **two input frames into one output
/// frame**, so it halves the frame rate. It is correct only when fed 50
/// progressive frames per second. The old chain applied it at the source rate,
/// so:
///
/// * a 25p source became 12.5 fps, which `-r 25` then duplicated back up --
///   visible judder on every pan, and the one rate most web video arrives in;
/// * an already-interlaced source was interlaced *again*, tearing the fields.
///
/// Only a 50p source -- which is what the in-house suite generated -- came out
/// correct, which is precisely why the defect survived (T-03).
///
/// Returns `(chain, branch_label)`.
pub fn build_video_chain(video: &crate::probe::VideoStream) -> (String, &'static str) {
    use crate::probe::ScanType;

    let near = |a: f64, b: f64| (a - b).abs() < 0.05;

    match video.scan {
        // Interlaced, top field first, already at 25 fps: this is the target
        // format's own scan. Pass the fields through untouched. Deinterlacing
        // and re-interlacing here would cost a generation of vertical detail
        // for no reason.
        ScanType::InterlacedTff if near(video.fps, 25.0) => (
            format!("setfield=tff,{}", scale_pad(true)),
            "interlaced_tff_25_passthrough",
        ),

        // Bottom field first at 25: the field order must be flipped, and the
        // only reliable way is to separate the fields (yadif at field rate
        // yields 50 progressive frames) and weave them back top-first.
        ScanType::InterlacedBff if near(video.fps, 25.0) => (
            format!(
                "yadif=mode=send_field:parity=bff,fps=50,{},tinterlace=mode=interleave_top:flags=vlpf",
                scale_pad(false)
            ),
            "interlaced_bff_25_reorder",
        ),

        // Interlaced at any other rate (29.97i and 30i agency feeds). Rate
        // conversion needs a progressive intermediate, so deinterlace to field
        // rate, resample to 50, then weave.
        ScanType::InterlacedTff | ScanType::InterlacedBff => (
            format!(
                "yadif=mode=send_field,fps=50,{},tinterlace=mode=interleave_top:flags=vlpf",
                scale_pad(false)
            ),
            "interlaced_rate_convert",
        ),

        // Progressive (and unknown, which is overwhelmingly progressive for web
        // sources). Take the source to exactly 50 progressive frames per second
        // first -- drop/duplicate for 30p and 60p, doubling for 25p -- then weave
        // pairs into 25 interlaced frames. A 25p source becomes PsF: both fields
        // of each output frame come from one source frame, so there is no
        // interline twitter and the motion cadence is the source's own.
        //
        // Up to 50 fps the frames are scaled at the source rate, before `fps`
        // duplicates them (P1.12): scale, pad and format are per-frame and
        // `fps` only picks frames, so the output is bit-identical (framemd5
        // checked) and a 25p source is scaled 25 times a second, not 50.
        // Above 50 the rate comes down first, for the same reason.
        ScanType::Progressive | ScanType::Unknown if video.fps > 0.0 && video.fps <= 50.05 => (
            format!(
                "{},fps=50,tinterlace=mode=interleave_top:flags=vlpf",
                scale_pad(false)
            ),
            "progressive_to_25i",
        ),
        ScanType::Progressive | ScanType::Unknown => (
            format!(
                "fps=50,{},tinterlace=mode=interleave_top:flags=vlpf",
                scale_pad(false)
            ),
            "progressive_to_25i",
        ),
    }
}

/// Stereo downmix for the selected audio stream.
///
/// The old code took `[0:a:0]` and split channels 0 and 1 blindly: a 5.1 source
/// lost the centre channel, which on a news package is the dialogue.
fn downmix(channels: u32, layout: Option<&str>) -> (String, &'static str) {
    match channels {
        1 => ("pan=stereo|c0=c0|c1=c0".to_string(), "mono"),
        2 => ("pan=stereo|c0=c0|c1=c1".to_string(), "stereo"),
        // 5.1 and above: ITU-R BS.775 style fold-down. Centre is what carries
        // dialogue, so it must reach both programme channels.
        6..=8 => (
            "pan=stereo|FL=FC+0.30FL+0.30BL|FR=FC+0.30FR+0.30BR".to_string(),
            "multichannel_bs775",
        ),
        _ => {
            let _ = layout;
            ("pan=stereo|c0=c0|c1=c1".to_string(), "unknown_layout")
        }
    }
}

/// ffmpeg arguments for the loudness *measurement* pass (plan P1.5).
///
/// Decodes audio only and writes nothing; the measurement comes back as JSON on
/// stderr.
pub fn build_loudness_measure_args(
    probe: &crate::probe::SourceProbe,
    target: &LoudnessTarget,
    source: &Path,
) -> Option<Vec<String>> {
    let audio = probe.audio.as_ref()?;
    if !target.enabled {
        return None;
    }
    let (down, _) = downmix(audio.channels, audio.channel_layout.as_deref());
    Some(vec![
        "-nostdin".into(),
        "-hide_banner".into(),
        "-format_whitelist".into(),
        crate::probe::SOURCE_DEMUXERS.into(),
        "-protocol_whitelist".into(),
        "file".into(),
        "-i".into(),
        source.to_string_lossy().into_owned(),
        "-map".into(),
        format!("0:{}", audio.index),
        "-vn".into(),
        "-af".into(),
        format!(
            "{down},aresample=48000,loudnorm=I={}:LRA={}:TP={}:print_format=json",
            target.lufs, target.lra, target.true_peak
        ),
        "-f".into(),
        "null".into(),
        "-".into(),
    ])
}

/// What a measuring pass that ran to the end reported (P17.61).
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum LoudnessReading {
    Measured(LoudnessMeasurement),
    /// The pass worked, but the audio has no loudness to correct: digital
    /// silence, near-silence at the -70 LUFS gate floor, or audio too short
    /// to gate. The clip is delivered without R128 correction.
    Unmeasurable,
}

/// Read the JSON object `loudnorm` prints to stderr on the measurement pass.
///
/// ffmpeg writes it after the usual banner and progress lines, so the object is
/// located rather than parsed from the start of the stream. An error means the
/// output is not a loudnorm report at all (no object, bad JSON, a missing key,
/// a value that is not a number): the pass failed, it did not find silence.
pub fn read_loudness_measurement(stderr: &str) -> Result<LoudnessReading> {
    let start = stderr.rfind('{').ok_or_else(|| anyhow!("no loudnorm report in ffmpeg's output"))?;
    let end = stderr[start..]
        .rfind('}')
        .ok_or_else(|| anyhow!("the loudnorm report in ffmpeg's output is cut off"))?
        + start
        + 1;
    let v: serde_json::Value =
        serde_json::from_str(&stderr[start..end]).context("the loudnorm report is not valid JSON")?;

    let num = |k: &str| -> Result<f64> {
        let raw = v
            .get(k)
            .and_then(|x| x.as_str())
            .ok_or_else(|| anyhow!("the loudnorm report has no {k}"))?;
        // "-inf" and "nan" parse, as non-finite values: see below.
        raw.trim()
            .parse::<f64>()
            .map_err(|_| anyhow!("the loudnorm report's {k} is not a number: {raw:?}"))
    };

    let m = LoudnessMeasurement {
        input_i: num("input_i")?,
        input_lra: num("input_lra")?,
        input_tp: num("input_tp")?,
        input_thresh: num("input_thresh")?,
        target_offset: num("target_offset").ok().filter(|f| f.is_finite()).unwrap_or(0.0),
    };
    // loudnorm reports "-inf" for digital silence and for audio too short to
    // gate (under ~0.4 s); treat that as unusable rather than feeding -inf to
    // pass two. A gating threshold at the -70 LUFS floor means nothing was
    // above it: silence. loudnorm refuses linear mode for it and would go
    // dynamic.
    let finite = [m.input_i, m.input_lra, m.input_tp, m.input_thresh].iter().all(|f| f.is_finite());
    if !finite || m.input_thresh <= -70.0 {
        return Ok(LoudnessReading::Unmeasurable);
    }
    Ok(LoudnessReading::Measured(m))
}

/// The measurement in `stderr`, or `None` when there is none to use (silence,
/// too short, or output that is not a loudnorm report).
pub fn parse_loudness_measurement(stderr: &str) -> Option<LoudnessMeasurement> {
    match read_loudness_measurement(stderr) {
        Ok(LoudnessReading::Measured(m)) => Some(m),
        _ => None,
    }
}

/// The shortest limit the measuring pass gets.
const LOUDNESS_MEASURE_MIN_SECS: f64 = 60.0;
/// The measuring pass may take this many times the clip's length.
const LOUDNESS_MEASURE_REALTIME_FACTOR: f64 = 2.0;
/// The longest limit: twice the longest source taken (P17.61, P17.66), so a
/// 3-hour clip can be measured.
const LOUDNESS_MEASURE_MAX_SECS: f64 = LOUDNESS_MEASURE_REALTIME_FACTOR * crate::probe::MAX_SOURCE_SECONDS;

/// How long the loudness measuring pass may run (P17.61): twice the clip's
/// length, at least 60 s and at most 6 hours. The size stands in for the
/// length when the length is unknown, as for [`transcode_timeout`].
pub fn loudness_measure_timeout(duration_secs: f64, size_bytes: u64) -> StdDuration {
    let secs = if duration_secs.is_finite() && duration_secs > 0.0 {
        duration_secs
    } else {
        size_bytes as f64 / UNKNOWN_LENGTH_BYTES_PER_SEC
    };
    StdDuration::from_secs_f64(
        (secs * LOUDNESS_MEASURE_REALTIME_FACTOR).clamp(LOUDNESS_MEASURE_MIN_SECS, LOUDNESS_MEASURE_MAX_SECS),
    )
}

/// What to do with a finished measuring pass (P17.61).
///
/// - It measured: `Some`, and the encode corrects to R128.
/// - It ran to the end and found silence or audio too short to gate: `None`,
///   and the clip is delivered without correction, as before.
/// - It was cancelled: an error with no code, so the pipeline reports the
///   cancel (or the lost lease) and not a failure.
/// - It could not start, failed, timed out, or printed no readable report:
///   TRANSCODE_FAILED. Before, these were delivered uncorrected too, so a
///   clip that may be far too loud went to air with a note that said silence.
pub fn judge_loudness_pass(run: Result<omni_core::process::RunOutcome>) -> Result<Option<LoudnessMeasurement>> {
    let failed = || ErrorCode::TranscodeFailed.as_str();
    let out = run.context("loudness measurement: ffmpeg could not start").context(failed())?;
    if out.cancelled {
        return Err(anyhow!("loudness measurement: ffmpeg was cancelled"));
    }
    let out = out
        .ok_or_err("ffmpeg")
        .context("loudness measurement failed")
        .context(failed())?;
    match read_loudness_measurement(&out.stderr_tail) {
        Ok(LoudnessReading::Measured(m)) => Ok(Some(m)),
        Ok(LoudnessReading::Unmeasurable) => Ok(None),
        Err(e) => Err(e.context("loudness measurement output unreadable").context(failed())),
    }
}

/// Build the full ffmpeg argument vector for a transcode (plan P1.5).
///
/// Pure: no I/O, no clock, no filesystem, so every branch is unit-testable
/// without ffmpeg or a media file. Every broadcast-critical flag in AGENTS.md
/// section 2 is asserted against this function's output in
/// `broadcast_compliance_tests`.
///
/// `measurement` is the result of the loudness measurement pass; `None` means
/// either loudness is disabled or the measurement was unusable (silence, a
/// clip too short to gate). A failed pass never gets here: it fails the job
/// (P17.61, [`judge_loudness_pass`]). Then normalisation is **skipped**
/// and the plan note says so: dynamic `loudnorm` is not a safe fallback in
/// this graph (see [`LoudnessMeasurement`]).
///
/// The output's end is `-shortest`, as before P18.21: this is the plan for a
/// source whose length was not checked. [`build_plan_with_length`] is the
/// one the transcode uses.
pub fn build_plan(
    probe: &crate::probe::SourceProbe,
    target: &LoudnessTarget,
    measurement: Option<&LoudnessMeasurement>,
    source: &Path,
    output: &Path,
) -> TranscodePlan {
    let unchecked = LengthProof::NotProven("not checked".into());
    build_plan_with_length(probe, target, measurement, &unchecked, source, output)
}

/// [`build_plan`] for a source whose picture length was checked (P18.21).
///
/// Proven: every output stream runs past the end (the picture holds its last
/// frame for up to two frames, the programme audio pads with silence after
/// the loudness filter, the pad channels are endless) and `-t` ends all of
/// them on the same frame, so the encoder gets exactly N whole frames.
/// `-shortest` alone ended the output where the first stream ran out, which
/// could cut the MPEG-2 stream after encoding and leave a B frame without its
/// reference: bmxtranswrap then refused the file ("Read fewer samples (N-1)
/// than expected (N)", job #186). `-shortest` stays as the backstop: a picture
/// that really ends before N still ends the output there.
///
/// Not proven: exactly the plan before P18.21, so the truncation check, the
/// gate and the second route see what they always saw.
pub fn build_plan_with_length(
    probe: &crate::probe::SourceProbe,
    target: &LoudnessTarget,
    measurement: Option<&LoudnessMeasurement>,
    length: &LengthProof,
    source: &Path,
    output: &Path,
) -> TranscodePlan {
    let (mut video_chain, video_branch) = build_video_chain(&probe.video);

    let mut args: Vec<String> = vec![
        "-y".into(),
        "-nostdin".into(),
        "-hide_banner".into(),
        "-threads".into(),
        "0".into(),
        // Local file only, plain media demuxers only: a playlist source must not
        // open URLs or other files (P2.11).
        "-format_whitelist".into(),
        crate::probe::SOURCE_DEMUXERS.into(),
        "-protocol_whitelist".into(),
        "file".into(),
        "-i".into(),
        source.to_string_lossy().into_owned(),
        // Silence source for the pad channels.
        "-f".into(),
        "lavfi".into(),
        "-i".into(),
        SILENCE_SOURCE.into(),
    ];

    // ---- output length (P18.21, see build_plan_with_length) ----------------
    let frames = match length {
        LengthProof::Proven(secs) => Some(output_frames(*secs)),
        LengthProof::NotProven(_) => None,
    };
    let (mut video_hold, audio_pad) = match frames {
        Some(_) => (format!(",{VIDEO_HOLD}"), ",apad"),
        None => (String::new(), ""),
    };
    if let (LengthProof::Proven(secs), Some(n), Some(weave)) = (length, frames, video_chain.find(",tinterlace=")) {
        if ends_on_a_single_field(*secs, n) {
            video_chain.insert_str(weave, &video_hold);
            video_hold.clear();
        }
    }
    let length_note = match length {
        LengthProof::Proven(secs) => format!("; length {} frames ({secs:.3} s, proven)", output_frames(*secs)),
        LengthProof::NotProven(why) => format!("; length not proven ({why}), end set by -shortest"),
    };

    // ---- filter graph -----------------------------------------------------
    // Every branch ends labelled Rec.709 (COLOUR_LABELS), after all pixel work.
    let mut graph = format!("[0:v:0]{video_chain},{COLOUR_LABELS}{video_hold}[v]");
    let mut audio_branch = "no_audio";
    let note;
    let has_audio = probe.audio.is_some();

    if let Some(audio) = &probe.audio {
        let (down, down_branch) = downmix(audio.channels, audio.channel_layout.as_deref());
        audio_branch = down_branch;

        let (loudness, loudness_note) = if !target.enabled {
            (String::new(), "; loudness off".to_string())
        } else if let Some((gain, landed)) = measurement.and_then(|m| peak_limited_gain(m, target)) {
            // Reaching the target would push true peak past the ceiling.
            // Station policy: the peak ceiling wins and the programme lands
            // under target -- a plain linear gain, no limiter, and never
            // loudnorm, which would switch itself to dynamic mode here and
            // truncate the output (see `LoudnessMeasurement`).
            (
                format!(",volume={gain:.2}dB"),
                format!(
                    "; R128 peak-limited: {gain:+.2} dB puts true peak at {:.1} dBTP, \
                     programme at about {landed:.1} LUFS (under {:.1})",
                    target.true_peak, target.lufs
                ),
            )
        } else if let Some(m) = measurement.filter(|m| linear_lra_ceiling(m, target) < m.input_lra + 0.05) {
            // Loudness range beyond anything loudnorm's LRA option accepts:
            // it would go dynamic whatever we pass. Same correction as linear
            // mode, as a plain gain (still never above the peak ceiling).
            let gain = (target.lufs - m.input_i).min(target.true_peak - m.input_tp);
            (
                format!(",volume={gain:.2}dB"),
                format!(
                    "; R128 as a plain {gain:+.2} dB gain (loudness range {:.1} LU is beyond loudnorm's limit)",
                    m.input_lra
                ),
            )
        } else if let Some(m) = measurement {
            // Two-pass: correct by the measured values, linearly.
            //
            // measured_LRA is floored at 0.01 LU. loudnorm takes a value equal
            // to its option default (0) as "not supplied", refuses linear mode
            // and silently runs dynamic mode instead -- and every clip under
            // about 3 s measures LRA 0.00, because loudness range needs several
            // gating blocks. Dynamic mode then truncated the programme or, for
            // a 1-2 s clip, left no audio and no file. In linear mode the gain
            // depends only on I and the offset, so the floor changes nothing
            // audible.
            //
            // The LRA ceiling is raised to the clip's own range when that is
            // wider than the target: loudnorm refuses linear mode whenever
            // measured_LRA > LRA and, again, silently goes dynamic -- a 163 s X
            // clip at LRA 7.10 came out 2.8 s short and bmxtranswrap then
            // rejected the truncated file. LRA only steers dynamic
            // compression; the linear gain is the same either way.
            let lra = linear_lra_ceiling(m, target);
            (
                format!(
                    ",loudnorm=I={}:LRA={}:TP={}:measured_I={:.2}:measured_LRA={:.2}:\
                     measured_TP={:.2}:measured_thresh={:.2}:offset={:.2}:linear=true",
                    target.lufs,
                    lra,
                    target.true_peak,
                    m.input_i,
                    m.input_lra.max(MIN_MEASURED_LRA),
                    m.input_tp,
                    m.input_thresh,
                    m.target_offset
                ),
                if lra > target.lra {
                    format!(
                        "; R128 two-pass (LRA {:.1} LU kept; wider than the {:.0} LU target, not compressed)",
                        m.input_lra, target.lra
                    )
                } else {
                    "; R128 two-pass".to_string()
                },
            )
        } else {
            // No usable measurement: leave the level alone. Dynamic loudnorm
            // was the old fallback and it cut the programme short (or, under
            // 3 s, produced no audio and no file at all).
            (
                String::new(),
                "; R128 skipped: loudness measurement unusable (silence or too short to gate), \
                 level left as received"
                    .to_string(),
            )
        };

        // Downmix, resample, normalise, then split into two discrete mono
        // streams -- the MXF carries eight mono tracks, never a stereo pair.
        // `apad` comes after the loudness filter, so the linear pass sees
        // exactly the source audio it measured (P18.21).
        graph.push_str(&format!(
            ";[0:{}]{down},aresample=48000:async=1:first_pts=0{loudness}{audio_pad},asplit=2[a1][a2];\
             [a1]pan=mono|c0=c0[al];[a2]pan=mono|c0=c1[ar]",
            audio.index
        ));

        note = format!(
            "video: {video_branch} ({}x{} {:.3} fps {:?}); audio: {down_branch} ({} ch, stream {}){}{}",
            probe.video.width,
            probe.video.height,
            probe.video.fps,
            probe.video.scan,
            audio.channels,
            audio.index,
            loudness_note,
            length_note
        );
    } else {
        note = format!(
            "video: {video_branch} ({}x{} {:.3} fps {:?}); audio: source has no audio stream, \
             delivering eight silent channels{}",
            probe.video.width, probe.video.height, probe.video.fps, probe.video.scan, length_note
        );
    }

    args.push("-filter_complex".into());
    args.push(graph);

    // ---- stream mapping ---------------------------------------------------
    args.push("-map".into());
    args.push("[v]".into());
    if has_audio {
        for label in ["[al]", "[ar]"] {
            args.push("-map".into());
            args.push(label.into());
        }
    }
    // Pad to exactly eight discrete mono streams. Dalet rejects anything else.
    let pads = if has_audio { 6 } else { 8 };
    for _ in 0..pads {
        args.push("-map".into());
        args.push("1:a".into());
    }

    // ---- output format (AGENTS.md section 2; do not change casually) ------
    for a in [
        "-c:v",
        "mpeg2video",
        "-b:v",
        "50M",
        "-minrate",
        "50M",
        "-maxrate",
        "50M",
        "-bufsize",
        "17825792",
        "-profile:v",
        "0",
        "-level:v",
        "2",
        "-pix_fmt",
        "yuv422p",
        "-g",
        "12",
        "-bf",
        "2",
        "-flags",
        "+ildct+ilme",
        "-trellis",
        "0",
        // Higher DC precision: better detail at the same bitrate, and XDCAM
        // decoders handle it. Verified by the compliance gate. The value is the
        // coded field (0 = 8 bit ... 2 = 10 bit): `-intra_dc_precision 2` writes
        // a bitstream byte-identical to the old `-dc 10`, which FFmpeg 9
        // deprecates.
        "-intra_dc_precision",
        "2",
        // Top field first. FFmpeg 9 removed the old `-top 1` encoder option
        // (it now rejects the whole command); `-field_order tt` is the
        // generic replacement, accepted by 8.x as well. Same file on air:
        // TFF interlaced, checked by the compliance gate and e2e tests.
        "-field_order",
        "tt",
        "-r",
        "25",
        "-aspect",
        "16:9",
        "-color_primaries",
        "bt709",
        "-color_trc",
        "bt709",
        "-colorspace",
        "bt709",
        "-color_range",
        "tv",
        "-c:a",
        "pcm_s24le",
        "-ar",
        "48000",
    ] {
        args.push(a.into());
    }
    // Where the output ends (P18.21): at frame N when the length is proven,
    // and in every case no later than the first stream to run out.
    if let Some(n) = frames {
        args.push("-t".into());
        args.push(output_length_arg(n));
    }
    args.push("-shortest".into());
    // Machine-readable progress on stdout instead of scraping stderr.
    for a in ["-progress", "pipe:1", "-nostats"] {
        args.push(a.into());
    }
    args.push(output.to_string_lossy().into_owned());

    TranscodePlan {
        args,
        video_branch,
        branch: audio_branch,
        note,
    }
}

/// What [`Transcoder::with_notes`] is told about an encode (P22.6).
#[derive(Debug, Clone, PartialEq)]
pub enum EncodeNote {
    /// The encode starts with these settings; they hold until it ends.
    Started { settings: PerformanceConfig, gpu: bool },
    /// It failed with GPU decoding and runs once again without it.
    GpuRetry { why: String },
    /// ffmpeg made the file in this time; `gpu`: with GPU decoding asked for.
    Finished { gpu: bool, elapsed: StdDuration },
}

/// A caller's progress callback, shared by an encode and its rerun.
type SharedProgress = std::sync::Arc<std::sync::Mutex<dyn FnMut(TranscodeProgress) + Send>>;

pub type EncodeNotes = std::sync::Arc<dyn Fn(EncodeNote) + Send + Sync>;

/// Whether GPU decoding is asked for (P22.6): only for what the speed test
/// proves on this PC, progressive H.264 in 8-bit 4:2:0, however the setting
/// came about. Everything else is decoded in software.
pub fn gpu_decodes(video: &crate::probe::VideoStream) -> bool {
    video.codec == "h264" && video.pix_fmt.as_deref() == Some("yuv420p") && video.scan == crate::probe::ScanType::Progressive
}

/// The plan's arguments with the source decoded on the GPU (P22.6): directly
/// before the source's `-i`, the plan's first. The decoded frames come back
/// to ordinary memory and are the ones software decoding gives, so nothing
/// after the input changes. `-xerror` and the marked log lines are for
/// [`gpu_run_error`].
pub fn with_gpu_decode(args: &[String]) -> Vec<String> {
    let mut args = args.to_vec();
    if let Some(i) = args.iter().position(|a| a == "-i") {
        args.splice(i..i, ["-xerror", "-v", "level+warning", "-hwaccel", "d3d11va"].map(String::from));
    }
    args
}

/// The loudness pass's arguments for a piece of the source (P23.3): both are
/// options of the source's input, the pass's first `-i`. As an output option
/// `-t` would stop only what comes after `loudnorm`, which would go on
/// measuring a few seconds past the piece.
pub fn with_loudness_cut(args: &[String], cut: &Cut) -> Vec<String> {
    before_the_source(args, &["-ss", &cut.in_arg(), "-t", &cut.len_arg()])
}

/// Containers ffmpeg seeks in by time alone, not to a key frame: a picture
/// decoded from there starts at the next one, up to a few seconds late.
pub(crate) const SEEKS_PAST_KEY_FRAMES: [&str; 2] = ["mpegts", "mpeg"];
/// How much earlier such a source is opened; what comes before the piece is
/// decoded and dropped. Longer than any broadcast or web key frame distance.
pub(crate) const KEY_FRAME_LEAD_MS: i64 = 12_000;

/// The plan's arguments for a piece of the source (P23.3): the seek is an
/// option of the source's input, the plan's first `-i`, so decoding starts at
/// the piece and its first frame is the output's. Its end is the plan's own
/// `-t`, which a proven length always has. A transport or program stream
/// (`container`, ffprobe's name) is opened earlier and the lead dropped by an
/// output `-ss`. [`with_gpu_decode`] comes after it.
pub fn with_cut(args: &[String], cut: &Cut, container: &str) -> Vec<String> {
    let lead = match SEEKS_PAST_KEY_FRAMES.contains(&container) {
        true => cut.in_ms().min(KEY_FRAME_LEAD_MS),
        false => 0,
    };
    let secs = |ms: i64| format!("{:.2}", ms as f64 / 1000.0);
    let mut args = before_the_source(args, &["-ss", &secs(cut.in_ms() - lead)]);
    if lead > 0 {
        if let Some(t) = args.iter().rposition(|a| a == "-t") {
            args.splice(t..t, ["-ss".to_string(), secs(lead)]);
        }
    }
    args
}

fn before_the_source(args: &[String], options: &[&str]) -> Vec<String> {
    let mut args = args.to_vec();
    if let Some(i) = args.iter().position(|a| a == "-i") {
        args.splice(i..i, options.iter().map(|o| o.to_string()));
    }
    args
}

/// The first line of a GPU run's log that says a picture was not decoded well.
/// ffmpeg exits 0 with such lines, and `fps` fills the gap with repeats, so
/// neither the exit code nor the length shows it.
///
/// This sees what ffmpeg reports. Damage inside a slice is found only by a
/// software decoder: the GPU driver returns a bad picture and no error.
pub fn gpu_run_error(stderr: &str) -> Option<&str> {
    stderr.lines().find(|l| ["[error]", "[fatal]", "[panic]", "corrupt decoded frame"].iter().any(|m| l.contains(m)))
}

/// A GPU run that makes no picture for this long has hung (P22.6). ffmpeg goes
/// on printing progress lines meanwhile, so the picture's time is watched.
pub const GPU_STALL_LIMIT: StdDuration = StdDuration::from_secs(60);

/// The loudness measurement for a transcode, taken before an encoder slot
/// (P18.24), and the source's length check, made beside it (P22.6). `size_bytes`
/// is the source size both pass limits are read from.
#[derive(Debug, Clone)]
pub struct Measured {
    pub size_bytes: u64,
    pub loudness: Option<LoudnessMeasurement>,
    pub length: LengthProof,
    /// Where the source itself has neither picture nor sound (P25.9).
    pub holes: Vec<SourceHole>,
}

impl Transcoder {
    pub fn new<P: AsRef<Path>, Q: AsRef<Path>>(ffmpeg_path: P, ffprobe_path: Q) -> Self {
        Self {
            ffmpeg_path: ffmpeg_path.as_ref().to_path_buf(),
            ffprobe_path: ffprobe_path.as_ref().to_path_buf(),
            cancel: None,
            performance: LivePerformance::default(),
            notes: None,
            gpu_stall_limit: GPU_STALL_LIMIT,
            cut: None,
        }
    }

    /// Stop every ffmpeg run of this transcoder when `token` is cancelled.
    pub fn with_cancel(mut self, token: tokio_util::sync::CancellationToken) -> Self {
        self.cancel = Some(token);
        self
    }

    /// Run under these live settings (P22.6). Without them: the defaults,
    /// every processor and no GPU.
    pub fn with_performance(mut self, performance: LivePerformance) -> Self {
        self.performance = performance;
        self
    }

    pub fn with_notes(mut self, notes: EncodeNotes) -> Self {
        self.notes = Some(notes);
        self
    }

    /// Measure and make only this piece of the source (P23.3); `None`: all of it.
    pub fn with_piece(mut self, cut: Option<Cut>) -> Self {
        self.cut = cut;
        self
    }

    /// Another limit than [`GPU_STALL_LIMIT`], for tests.
    #[cfg(any(test, feature = "test-support"))]
    pub fn with_gpu_stall_limit(mut self, limit: StdDuration) -> Self {
        self.gpu_stall_limit = limit;
        self
    }

    /// The live settings this transcoder reads.
    pub fn performance(&self) -> &LivePerformance {
        &self.performance
    }

    fn note(&self, note: EncodeNote) {
        if let Some(notes) = &self.notes {
            notes(note);
        }
    }

    /// The cancel, and the priority the settings ask for.
    fn tool_opts(&self, opts: RunOpts, settings: &PerformanceConfig) -> RunOpts {
        let opts = match &self.cancel {
            Some(t) => opts.with_cancel(t.clone()),
            None => opts,
        };
        if settings.low_priority {
            opts.below_normal_priority()
        } else {
            opts
        }
    }

    /// [`Self::tool_opts`] on the encoder's share of the processors: the same
    /// ones for every encode and loudness pass, so together they stay in it.
    fn encoder_opts(&self, opts: RunOpts, settings: &PerformanceConfig) -> RunOpts {
        self.tool_opts(opts, settings)
            .with_cpu_affinity(omni_core::process::cpu_affinity_for(settings.cpu_percent_used()))
    }

    /// Probe the source. An unreadable source is an error, never "no audio".
    ///
    /// The old `get_media_info` returned `(0.0, 0)` when ffprobe failed, which
    /// the transcoder read as "this source has no audio" and rendered as eight
    /// silent tracks. A corrupt download therefore produced a silent clip that
    /// went to air with nothing in the log (defect D-07).
    pub async fn probe_source(&self, media_path: &Path) -> Result<SourceProbe> {
        crate::probe::probe(&self.ffprobe_path, media_path).await
    }

    /// Measure programme loudness (pass one of EBU R128 normalisation).
    ///
    /// Returns `Ok(None)` when loudness is disabled, the source has no audio,
    /// or a pass that worked found the audio unmeasurable (digital silence, or
    /// audio too short to gate, for which loudnorm reports `-inf`). The plan
    /// then skips normalisation and records why. A pass that failed, timed out
    /// or printed no report is TRANSCODE_FAILED; a cancelled one is an error
    /// with no code (P17.61, [`judge_loudness_pass`]).
    ///
    /// Short clips are measured like any other: a 1 s clip gates fine, and
    /// skipping the measurement below 3 s is what used to send them down the
    /// dynamic path that produced no file.
    pub async fn measure_loudness(
        &self,
        probe: &SourceProbe,
        target: &LoudnessTarget,
        source: &Path,
        size_bytes: u64,
    ) -> Result<Option<LoudnessMeasurement>> {
        let Some(args) = build_loudness_measure_args(probe, target, source) else {
            return Ok(None);
        };
        let args = match &self.cut {
            Some(cut) => with_loudness_cut(&args, cut),
            None => args,
        };

        // Generous but bounded: the measurement pass decodes audio only, so it
        // is fast, but a pathological source must not stall the stage.
        let timeout = loudness_measure_timeout(probe.duration_secs, size_bytes);
        let run = omni_core::process::run(
            &self.ffmpeg_path,
            &args,
            self.encoder_opts(RunOpts::new(timeout), &self.performance.get()),
        )
        .await;

        let measured = judge_loudness_pass(run)?;
        if measured.is_none() {
            warn!("Loudness measurement unusable (silence or too short); normalisation skipped for this clip");
        }
        Ok(measured)
    }

    /// Check the picture's length against the file's real contents (P18.21):
    /// one ffprobe packet scan, demux only. Never fails the job: a scan that
    /// cannot run, fails, times out or is cancelled leaves the length not
    /// proven, and the plan is the one before P18.21.
    pub async fn prove_length(&self, probe: &SourceProbe, source: &Path) -> LengthProof {
        self.prove_length_by_scan(probe, source).await.0
    }

    /// [`Self::prove_length`] and the holes in the source (P25.9). The scan
    /// behind the proof shows them; only one with a gap asks for the sound's too.
    async fn prove_length_and_find_holes(&self, probe: &SourceProbe, source: &Path) -> (LengthProof, Vec<SourceHole>) {
        let (length, scan) = self.prove_length_by_scan(probe, source).await;
        let holes = self.holes_in(probe, source, &scan).await;
        (length, holes)
    }

    /// Where picture and sound are both missing, given the picture's packet scan.
    /// One more scan, of the sound, and only when the picture has a gap: a normal
    /// source costs nothing. A source without sound is not judged, and a scan
    /// that fails, times out or is cancelled finds no hole and never fails the job.
    async fn holes_in(&self, probe: &SourceProbe, source: &Path, video_scan: &str) -> Vec<SourceHole> {
        let Some(audio) = &probe.audio else { return Vec::new() };
        if crate::probe::packet_gaps(video_scan).is_empty() {
            return Vec::new();
        }
        match self.packet_scan(source, audio.index).await {
            Ok(out) if out.success => crate::probe::source_holes(video_scan, &out.stdout),
            _ => Vec::new(),
        }
    }

    async fn packet_scan(&self, source: &Path, stream_index: usize) -> Result<omni_core::process::RunOutcome> {
        let args = crate::probe::packet_scan_args(source, stream_index);
        let opts = self.tool_opts(RunOpts::new(crate::probe::PROBE_TIMEOUT).capture_stdout(), &self.performance.get());
        omni_core::process::run(&self.ffprobe_path, &args, opts).await
    }

    /// [`Self::prove_length`] and the scan it read: empty when none ran or it failed.
    async fn prove_length_by_scan(&self, probe: &SourceProbe, source: &Path) -> (LengthProof, String) {
        // A piece lies inside the source (checked before): its length is the choice itself (P23.3).
        if let Some(cut) = &self.cut {
            return (LengthProof::Proven(cut.len_secs()), String::new());
        }
        if let Err(why) = crate::probe::length_claim(probe) {
            return (LengthProof::NotProven(why), String::new());
        }
        let failed = match self.packet_scan(source, probe.video.index).await {
            Ok(out) if out.success => return (crate::probe::prove_length(probe, &out.stdout), out.stdout),
            Ok(out) if out.timed_out => "the packet scan timed out".into(),
            Ok(out) if out.cancelled => "the packet scan was cancelled".into(),
            Ok(out) => format!("the packet scan failed with {:?}", out.exit_code),
            Err(e) => format!("the packet scan did not run: {e}"),
        };
        (LengthProof::NotProven(failed), String::new())
    }

    /// The ffmpeg plan the transcode builds for this source: its length checked
    /// by [`Self::prove_length`], then [`build_plan_with_length`].
    pub async fn plan_for_source(
        &self,
        probe: &SourceProbe,
        loudness: &LoudnessTarget,
        measurement: Option<&LoudnessMeasurement>,
        source: &Path,
        output: &Path,
    ) -> TranscodePlan {
        let length = self.prove_length(probe, source).await;
        build_plan_with_length(probe, loudness, measurement, &length, source, output)
    }

    /// Transcode to the intermediate Sony XDCAM HD422 MXF.
    ///
    /// Returns the intermediate file and the source duration.
    pub async fn transcode<F>(
        &self,
        job_id: i64,
        input_path: &Path,
        temp_dir: &Path,
        on_progress: F,
    ) -> Result<(PathBuf, f64)>
    where
        F: FnMut(TranscodeProgress) + Send + 'static,
    {
        self.transcode_with_target(job_id, input_path, temp_dir, &LoudnessTarget::default(), on_progress)
            .await
    }

    /// Transcode with an explicit loudness policy.
    pub async fn transcode_with_target<F>(
        &self,
        job_id: i64,
        input_path: &Path,
        temp_dir: &Path,
        loudness: &LoudnessTarget,
        on_progress: F,
    ) -> Result<(PathBuf, f64)>
    where
        F: FnMut(TranscodeProgress) + Send + 'static,
    {
        tokio::fs::create_dir_all(temp_dir).await?;
        let probe = self.probe_for_transcode(job_id, input_path).await?;
        self.transcode_with_probe(job_id, &probe, input_path, temp_dir, loudness, on_progress)
            .await
    }

    /// Probe the source for a transcode, and fail the job if we cannot.
    /// Guessing here is what put silent clips on air (defect D-07): an
    /// unreadable source is PROBE_FAILED, never "no audio".
    pub async fn probe_for_transcode(&self, job_id: i64, input_path: &Path) -> Result<SourceProbe> {
        self.probe_source(input_path)
            .await
            .with_context(|| format!("PROBE_FAILED for job #{job_id}"))
    }

    /// Transcode a source already probed by [`Self::probe_for_transcode`], so
    /// the stage probes each source once (P17.38). Same encode as
    /// [`Self::transcode_with_target`] for the same probe.
    pub async fn transcode_with_probe<F>(
        &self,
        job_id: i64,
        probe: &SourceProbe,
        input_path: &Path,
        temp_dir: &Path,
        loudness: &LoudnessTarget,
        on_progress: F,
    ) -> Result<(PathBuf, f64)>
    where
        F: FnMut(TranscodeProgress) + Send + 'static,
    {
        tokio::fs::create_dir_all(temp_dir).await?;
        let measured = self.measure_for_transcode(probe, input_path, loudness).await?;
        self.transcode_measured(job_id, probe, &measured, input_path, temp_dir, loudness, on_progress)
            .await
    }

    /// Pass one of the transcode: the source's size and its loudness,
    /// measured before an encoder slot is taken (P18.24). A failed
    /// measurement is an error, never "no measurement".
    pub async fn measure_for_transcode(
        &self,
        probe: &SourceProbe,
        input_path: &Path,
        loudness: &LoudnessTarget,
    ) -> Result<Measured> {
        let size = tokio::fs::metadata(input_path)
            .await
            .map(|m| m.len())
            .unwrap_or(0);
        // The packet scan runs beside the loudness pass (P22.6), so the encoder
        // slot is held for the encode alone. Both end before this returns: a
        // tool still reading would keep the job's folder from being removed.
        let loudness_pass = async {
            let measurement = self.measure_loudness(probe, loudness, input_path, size).await?;
            Ok::<_, anyhow::Error>(measurement)
        };
        let (measurement, (length, holes)) = tokio::join!(loudness_pass, self.prove_length_and_find_holes(probe, input_path));
        Ok(Measured { size_bytes: size, loudness: measurement?, length, holes })
    }

    /// Pass two: the encode, with the values [`Self::measure_for_transcode`]
    /// took for this source. Same encode as [`Self::transcode_with_probe`].
    pub async fn transcode_measured<F>(
        &self,
        job_id: i64,
        probe: &SourceProbe,
        measured: &Measured,
        input_path: &Path,
        temp_dir: &Path,
        loudness: &LoudnessTarget,
        on_progress: F,
    ) -> Result<(PathBuf, f64)>
    where
        F: FnMut(TranscodeProgress) + Send + 'static,
    {
        tokio::fs::create_dir_all(temp_dir).await?;
        let duration = probe.duration_secs;
        let intermediate_mxf = temp_dir.join(format!("{job_id}_transcode.mxf"));
        let mut plan = build_plan_with_length(probe, loudness, measured.loudness.as_ref(), &measured.length, input_path, &intermediate_mxf);
        if let Some(cut) = &self.cut {
            plan.args = with_cut(&plan.args, cut, &probe.container);
            plan.note.push_str(&format!("; the piece from {} s", cut.in_arg()));
        }
        info!("Job #{job_id}: {}", plan.note);

        // Read once: a change made while this encode runs is for the next one.
        let settings = self.performance.get();
        let on_progress: SharedProgress = std::sync::Arc::new(std::sync::Mutex::new(on_progress));
        let size = measured.size_bytes;
        if settings.gpu_decode == GpuDecode::Auto && gpu_decodes(&probe.video) {
            self.note(EncodeNote::Started { settings, gpu: true });
            let args = with_gpu_decode(&plan.args);
            match self.encode_once(job_id, &args, true, &settings, duration, size, &intermediate_mxf, &on_progress).await {
                Ok(()) => {
                    self.performance.note_gpu(true);
                    return Ok((intermediate_mxf, duration));
                }
                Err(e) if self.cancel.as_ref().is_some_and(|c| c.is_cancelled()) => return Err(e),
                Err(e) => {
                    let why = format!("{e:#}");
                    warn!("Job #{job_id}: the encode failed with GPU decoding; it runs again without it: {why}");
                    self.note(EncodeNote::GpuRetry { why });
                }
            }
            self.note(EncodeNote::Started { settings, gpu: false });
            self.encode_once(job_id, &plan.args, false, &settings, duration, size, &intermediate_mxf, &on_progress).await?;
            // The source is good and the GPU was not. When both fail, it is the source.
            self.performance.note_gpu(false);
        } else {
            self.note(EncodeNote::Started { settings, gpu: false });
            self.encode_once(job_id, &plan.args, false, &settings, duration, size, &intermediate_mxf, &on_progress).await?;
        }
        Ok((intermediate_mxf, duration))
    }

    /// One ffmpeg run of the plan, and the check that its output is whole.
    async fn encode_once(
        &self,
        job_id: i64,
        args: &[String],
        gpu: bool,
        settings: &PerformanceConfig,
        duration: f64,
        size: u64,
        intermediate_mxf: &Path,
        on_progress: &SharedProgress,
    ) -> Result<()> {
        if intermediate_mxf.exists() {
            let _ = tokio::fs::remove_file(intermediate_mxf).await;
        }
        // `-progress pipe:1` emits key=value lines; out_time_us against the
        // probed duration is an honest percentage, unlike scraping "time=" out
        // of the human-readable stderr.
        let total_us = (duration * 1_000_000.0).max(1.0);
        let timeout = transcode_timeout(duration, size);
        if !(duration.is_finite() && duration > 0.0) {
            info!(
                "Job #{job_id}: source length unknown; transcode limit {} s estimated from {} MB",
                timeout.as_secs(),
                size / 1_000_000
            );
        }
        let on_progress = on_progress.clone();
        // When the picture's time last moved, for the GPU run's stall limit.
        let moved = std::sync::Arc::new(std::sync::Mutex::new((0.0f64, std::time::Instant::now())));
        let sink = moved.clone();
        let mut opts = self.encoder_opts(RunOpts::new(timeout), settings)
        .on_stdout_line(move |line| {
            if let Some(v) = line.strip_prefix("out_time_us=") {
                if let Ok(us) = v.trim().parse::<f64>() {
                    let mut at = sink.lock().unwrap_or_else(|p| p.into_inner());
                    if us > at.0 {
                        *at = (us, std::time::Instant::now());
                    }
                    drop(at);
                    let mut on_progress = on_progress.lock().unwrap_or_else(|p| p.into_inner());
                    (*on_progress)(TranscodeProgress {
                        percent: ((us / total_us) * 100.0).clamp(0.0, 99.9),
                        speed: "Transcoding".into(),
                        eta: "--:--".into(),
                    });
                }
            }
        });

        let stop = self.cancel.as_ref().map(|c| c.child_token()).unwrap_or_default();
        if gpu {
            opts.cancel = Some(stop.clone());
            opts.stderr_tail_bytes = 64 * 1024;
        }
        let run = omni_core::process::run(&self.ffmpeg_path, args, opts);
        tokio::pin!(run);
        let mut stalled = false;
        let outcome = loop {
            tokio::select! {
                biased;
                r = &mut run => break r,
                _ = tokio::time::sleep((self.gpu_stall_limit / 10).min(StdDuration::from_secs(1))), if gpu && !stalled => {
                    if moved.lock().unwrap_or_else(|p| p.into_inner()).1.elapsed() >= self.gpu_stall_limit {
                        stalled = true;
                        stop.cancel();
                    }
                }
            }
        }
        .with_context(|| format!("Failed running ffmpeg at {:?}", self.ffmpeg_path))?;
        let (timed_out, cancelled, elapsed) = (outcome.timed_out, outcome.cancelled, outcome.elapsed);
        if stalled {
            let limit = self.gpu_stall_limit.as_secs();
            return Err(anyhow!("ffmpeg made no picture for {limit} s").context(ErrorCode::TranscodeFailed.as_str()));
        }
        if let Some(line) = gpu_run_error(&outcome.stderr_tail).filter(|_| gpu && outcome.success) {
            return Err(anyhow!("decoding on the GPU: {line}").context(ErrorCode::TranscodeFailed.as_str()));
        }
        if let Err(e) = outcome.ok_or_err("ffmpeg") {
            // A cancelled run is the pipeline's to report (a lost lease), not a failure.
            if cancelled {
                return Err(e);
            }
            return Err(match transcode_failure_code(timed_out, &format!("{e:#}")) {
                ErrorCode::TranscodeTimeout => e.context(format!(
                    "{}: ffmpeg exceeded {} s for job #{job_id}",
                    ErrorCode::TranscodeTimeout.as_str(),
                    timeout.as_secs()
                )),
                code => e.context(code.as_str()),
            });
        }

        if !intermediate_mxf.exists() {
            return Err(anyhow!(
                "ffmpeg reported success but produced no output at {intermediate_mxf:?}"
            )
            .context(ErrorCode::TranscodeFailed.as_str()));
        }

        // ffmpeg exits 0 for a cut-short programme (loudnorm going dynamic
        // did exactly that). Catch it here, by name, rather than as a
        // baffling bmxtranswrap error or a compliance failure two stages on.
        let produced = crate::probe::probe(&self.ffprobe_path, intermediate_mxf)
            .await
            .map(|p| p.duration_secs)
            .unwrap_or(0.0);
        if let Some(msg) = truncation(duration, produced) {
            return Err(cut_short(&msg));
        }

        self.note(EncodeNote::Finished { gpu, elapsed });
        Ok(())
    }
}

/// The shortest limit an encode gets.
const TRANSCODE_MIN_SECS: f64 = 600.0;
/// The longest limit an encode gets: owner question 7: unchanged.
const TRANSCODE_MAX_SECS: f64 = 10_800.0;
/// An encode may take this many times the clip's length.
const TRANSCODE_REALTIME_FACTOR: f64 = 6.0;
/// For a source whose length ffprobe cannot read (raw elementary streams,
/// browser or phone WebM without a duration header), its length is estimated
/// from its size at this rate (8 Mbps).
const UNKNOWN_LENGTH_BYTES_PER_SEC: f64 = 1_000_000.0;

/// How long ffmpeg may run on a source (P17.14): six times its length, at
/// least 10 minutes and at most 3 hours. The size is used only when the
/// length is unknown; before, such a source always got the 10-minute floor
/// and a long one failed there every time.
pub fn transcode_timeout(duration_secs: f64, size_bytes: u64) -> StdDuration {
    let secs = if duration_secs.is_finite() && duration_secs > 0.0 {
        duration_secs
    } else {
        size_bytes as f64 / UNKNOWN_LENGTH_BYTES_PER_SEC
    };
    StdDuration::from_secs_f64(
        (secs * TRANSCODE_REALTIME_FACTOR).clamp(TRANSCODE_MIN_SECS, TRANSCODE_MAX_SECS),
    )
}

/// The code for an ffmpeg run that did not succeed (P11.1): out of time, out
/// of disk (retried later, like a refused hold), or a failed encode. Before,
/// none of these carried a code and the card said "unexpected error".
fn transcode_failure_code(timed_out: bool, text: &str) -> ErrorCode {
    if timed_out {
        ErrorCode::TranscodeTimeout
    } else if disk_full_text(text) {
        ErrorCode::LowDisk
    } else {
        ErrorCode::TranscodeFailed
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_cut_short_transcode_reads_as_transcode_failed() {
        let msg = truncation(163.0, 160.2).expect("cut short");
        let e = cut_short(&msg);
        assert_eq!(format!("{e}"), "TRANSCODE_FAILED");
        let text = format!("{e:#}");
        assert_eq!(text, format!("TRANSCODE_FAILED: {msg}"));
        assert_eq!(crate::errors::code_in_text(&text), Some(ErrorCode::TranscodeFailed));
        let src = include_str!("transcoder.rs");
        assert_eq!(src.matches(concat!("return Err(", "cut_short(&msg));")).count(), 1);
        assert!(!src.contains(concat!(".context(\"", "TRANSCODE_FAILED\")")));
    }

    fn measure_run(success: bool, timed_out: bool, cancelled: bool, stderr: &str) -> omni_core::process::RunOutcome {
        omni_core::process::RunOutcome {
            exit_code: if success { Some(0) } else if timed_out || cancelled { None } else { Some(1) },
            success,
            elapsed: StdDuration::from_secs(3),
            stdout: String::new(),
            stderr_tail: stderr.to_string(),
            timed_out,
            cancelled,
            stalled: false,
        }
    }

    const MEASURED: &str = r#"[Parsed_loudnorm_2 @ 000001]
{
	"input_i" : "-18.42",
	"input_tp" : "-0.55",
	"input_lra" : "9.10",
	"input_thresh" : "-28.90",
	"output_i" : "-23.01",
	"target_offset" : "-0.30"
}
"#;
    const SILENCE: &str = r#"{ "input_i" : "-inf", "input_tp" : "-inf", "input_lra" : "0.00",
                      "input_thresh" : "-inf", "target_offset" : "inf" }"#;

    fn code_of(e: &anyhow::Error) -> Option<ErrorCode> {
        crate::errors::code_in_text(&format!("{e:#}"))
    }

    /// P17.61 (owner question 1): a measuring pass that failed, timed out,
    /// could not start or printed no report fails the job TRANSCODE_FAILED;
    /// before, the clip was encoded and delivered without R128 correction.
    #[test]
    fn a_failed_or_timed_out_loudness_pass_fails_the_job_as_transcode_failed() {
        let failed = judge_loudness_pass(Ok(measure_run(false, false, false, "Invalid data found when processing input")))
            .expect_err("a failed pass must not deliver uncorrected");
        assert_eq!(code_of(&failed), Some(ErrorCode::TranscodeFailed), "{failed:#}");
        assert!(format!("{failed:#}").contains("loudness measurement"), "{failed:#}");

        let timed_out = judge_loudness_pass(Ok(measure_run(false, true, false, "size=N/A time=01:02:03")))
            .expect_err("a timed-out pass must not deliver uncorrected");
        assert_eq!(code_of(&timed_out), Some(ErrorCode::TranscodeFailed), "{timed_out:#}");

        let no_start = judge_loudness_pass(Err(anyhow!("program not found"))).expect_err("could not start");
        assert_eq!(code_of(&no_start), Some(ErrorCode::TranscodeFailed), "{no_start:#}");

        // Exit 0 but no loudnorm report, or a broken one: not silence.
        for stderr in ["", "frame=10 fps=0.0", "{ \"input_i\" : \"-18.0\" ", "{ \"input_i\" : \"loud\", \"input_tp\" : \"-1\", \"input_lra\" : \"3\", \"input_thresh\" : \"-30\" }", "{ \"input_tp\" : \"-1\", \"input_lra\" : \"3\", \"input_thresh\" : \"-30\" }"] {
            let e = judge_loudness_pass(Ok(measure_run(true, false, false, stderr))).expect_err(stderr);
            assert_eq!(code_of(&e), Some(ErrorCode::TranscodeFailed), "{stderr}: {e:#}");
        }
    }

    /// A pass cancelled by MCR (or a lost lease) is a cancel: no code, so
    /// the pipeline reports the cancel and never TRANSCODE_FAILED.
    #[test]
    fn a_cancelled_loudness_pass_is_a_cancel_not_a_failure() {
        let e = judge_loudness_pass(Ok(measure_run(false, false, true, ""))).expect_err("cancelled");
        assert_eq!(code_of(&e), None, "{e:#}");
        // Cancelled and past its limit at once: still the cancel.
        let e = judge_loudness_pass(Ok(measure_run(false, true, true, ""))).expect_err("cancelled");
        assert_eq!(code_of(&e), None, "{e:#}");
    }

    /// Only a pass that worked and found silence or audio too short to gate
    /// keeps the old path: no correction, and the plan's note says so.
    #[test]
    fn a_successful_pass_that_found_silence_delivers_without_correction() {
        assert_eq!(judge_loudness_pass(Ok(measure_run(true, false, false, SILENCE))).unwrap(), None);
        let floor = r#"{ "input_i" : "-68.20", "input_tp" : "-60.00", "input_lra" : "0.00",
                         "input_thresh" : "-70.00", "target_offset" : "0.00" }"#;
        assert_eq!(judge_loudness_pass(Ok(measure_run(true, false, false, floor))).unwrap(), None);
        assert_eq!(read_loudness_measurement(SILENCE).unwrap(), LoudnessReading::Unmeasurable);

        let m = judge_loudness_pass(Ok(measure_run(true, false, false, MEASURED))).unwrap().expect("measured");
        assert_eq!((m.input_i, m.input_thresh, m.target_offset), (-18.42, -28.90, -0.30));

        // The plan for an unmeasurable clip: no loudnorm, and the old note.
        let probe: crate::probe::SourceProbe = crate::probe::parse(
            r#"{"streams":[{"index":0,"codec_type":"video","codec_name":"h264","width":1920,"height":1080,"r_frame_rate":"25/1"},
                {"index":1,"codec_type":"audio","codec_name":"aac","channels":2,"sample_rate":"48000"}],
              "format":{"format_name":"mov,mp4,m4a,3gp,3g2,mj2","duration":"10.0","size":"1000"}}"#,
        )
        .unwrap();
        let plan = build_plan(&probe, &LoudnessTarget::default(), None, Path::new("in.mp4"), Path::new("out.mxf"));
        assert!(plan.note.contains("R128 skipped"), "{}", plan.note);
        assert!(plan.note.contains("silence or too short"), "{}", plan.note);
        assert!(!plan.args.iter().any(|a| a.contains("loudnorm")), "{:?}", plan.args);
    }

    /// P17.61: the measuring limit is twice the clip, at least 60 s, and at
    /// most 6 hours, so a 3-hour clip (the longest taken, P17.66) is measured.
    #[test]
    fn the_loudness_measure_limit_scales_up_to_a_three_hour_clip() {
        let s = StdDuration::from_secs;
        assert_eq!(loudness_measure_timeout(60.0, 0), s(120));
        assert_eq!(loudness_measure_timeout(2.0 * 3600.0, 0), s(14_400));
        assert_eq!(loudness_measure_timeout(3.0 * 3600.0, 0), s(21_600));
        assert_eq!(loudness_measure_timeout(5.0 * 3600.0, 0), s(21_600));
        // The floor stays at 60 s.
        assert_eq!(loudness_measure_timeout(5.0, 0), s(60));
        // Unknown length: from the size, as the transcode limit does.
        assert_eq!(loudness_measure_timeout(0.0, 0), s(60));
        assert_eq!(loudness_measure_timeout(f64::NAN, 1_800_000_000), s(3_600));
        // Source pin: the stage asks this function, not an inline clamp.
        let src = include_str!("transcoder.rs");
        let start = src.find(concat!("pub async fn ", "measure_loudness")).expect("fn");
        let body = &src[start..start + src[start..].find("\n    }").expect("end")];
        assert!(body.contains("loudness_measure_timeout(probe.duration_secs, size_bytes)"), "{body}");
        assert!(body.contains("judge_loudness_pass(run)?"), "{body}");
        // And its caller passes a failure on: nothing may turn it back into
        // "no measurement" (an uncorrected delivery). Since P18.24 the call
        // sits in measure_for_transcode, ahead of the encoder slot.
        fn body_of(src: &'static str, name: &str) -> &'static str {
            let start = src.find(&format!("pub async fn {name}")).expect("fn");
            &src[start..start + src[start..].find("\n    }").expect("end")]
        }
        let fn_body = |name: &str| body_of(src, name);
        let body = fn_body("measure_for_transcode");
        let calls: Vec<_> = body.match_indices(concat!("self.", "measure_loudness(")).collect();
        assert_eq!(calls.len(), 1, "{body}");
        let call = &body[calls[0].0..];
        let call = &call[..call.find(';').expect("statement")];
        assert_eq!(call, concat!("self.", "measure_loudness(probe, loudness, input_path, size).await?"), "{body}");
        // P22.6: the length check runs beside it, and the failure still goes on.
        assert!(body.contains(concat!("tokio::join!(loudness_pass, self.", "prove_length_and_find_holes(probe, input_path))")), "{body}");
        assert!(body.contains("loudness: measurement?"), "{body}");
        // The one-call path passes the measurement's failure on as well.
        let body = fn_body("transcode_with_probe");
        let call = &body[body.find(concat!("self.", "measure_for_transcode(")).expect("call")..];
        let call = &call[..call.find(';').expect("statement")];
        assert!(call.ends_with(".await?"), "{body}");
        // And the encode never measures again.
        let body = fn_body("transcode_measured");
        assert!(!body.contains(concat!("measure_", "loudness(")), "{body}");
        // Nor scans the packets: the encoder slot is held for the encode only (P22.6).
        for scan in [concat!("prove_", "length"), concat!("holes_", "in("), concat!("packet_", "scan"), "plan_for_source("] {
            assert!(!body.contains(scan), "{scan}: {body}");
        }
    }

    /// P25.9: the sound is scanned only behind a gap in the picture, once, and a
    /// second scan that fails or is cancelled finds no hole and changes nothing
    /// else. The ffprobe is a script that notes its runs.
    #[cfg(windows)]
    #[tokio::test]
    async fn the_sound_is_scanned_only_behind_a_gap_and_that_scan_never_fails_the_job() {
        use crate::probe::{AudioStream, ScanType, VideoStream};
        use tokio_util::sync::CancellationToken;
        let audio = AudioStream { index: 1, codec: "aac".into(), channels: 2, channel_layout: None, sample_rate: 48_000, language: None, is_default: true };
        let gap = [0.0, 8.0];
        // The picture's times, the second run's own lines, sound or not, a piece or not; runs, holes.
        for (name, picture, second, sound, piece, runs, holes) in [
            ("hole", gap, "echo 0.0,0.02\r\necho 8.0,0.02", true, false, 2, 1),
            ("whole", [0.0, 0.5], "echo 0.0,0.02\r\necho 8.0,0.02", true, false, 1, 0),
            ("no sound", gap, "echo 0.0,0.02\r\necho 8.0,0.02", false, false, 1, 0),
            ("a piece", gap, "echo 0.0,0.02\r\necho 8.0,0.02", true, true, 0, 0),
            ("failed", gap, "echo 0.0,0.02\r\necho 8.0,0.02\r\nexit /b 1", true, false, 2, 0),
            ("cancelled", gap, "ping -n 60 127.0.0.1 >nul\r\necho 0.0,0.02\r\necho 8.0,0.02", true, false, 2, 0),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let ffprobe = dir.path().join("ffprobe.cmd");
            let [a, b] = picture;
            std::fs::write(
                &ffprobe,
                format!(
                    "@echo off\r\nif exist \"%~dp0run1\" goto second\r\necho x> \"%~dp0run1\"\r\necho {a:.1},0.04\r\necho {b:.1},0.04\r\nexit /b 0\r\n\
                     :second\r\necho x> \"%~dp0run2\"\r\n{second}\r\n"
                ),
            )
            .unwrap();
            let probe = SourceProbe {
                duration_secs: 8.04,
                size_bytes: 1,
                video: VideoStream { index: 0, codec: "h264".into(), width: 320, height: 180, fps: 25.0, scan: ScanType::Progressive, pix_fmt: None, duration_secs: None },
                audio: sound.then(|| audio.clone()),
                audio_stream_count: 1,
                container: "mp4".into(),
                start_secs: None,
                first_video_index: Some(0),
            };
            let token = CancellationToken::new();
            let t = Transcoder::new("no-ffmpeg.exe", &ffprobe)
                .with_cancel(token.clone())
                .with_piece(piece.then(|| Cut::new(0, 4000, 8000).unwrap()));
            let started = std::time::Instant::now();
            let second_run = dir.path().join("run2");
            let cancel_it = async {
                while name == "cancelled" && !second_run.exists() {
                    assert!(started.elapsed() < StdDuration::from_secs(30), "the second scan never started");
                    tokio::time::sleep(StdDuration::from_millis(20)).await;
                }
                if name == "cancelled" {
                    token.cancel();
                }
            };
            let ((length, found), ()) = tokio::join!(t.prove_length_and_find_holes(&probe, Path::new("a.mp4")), cancel_it);
            assert!(started.elapsed() < StdDuration::from_secs(40), "{name}: the cancel did not end the scan");
            let made = ["run1", "run2"].iter().filter(|r| dir.path().join(r).exists()).count();
            assert_eq!((made, found.len()), (runs, holes), "{name}: {found:?}");
            match name {
                "a piece" => assert_eq!(length, LengthProof::Proven(4.0)),
                "whole" => assert!(matches!(&length, LengthProof::NotProven(why) if why.contains("the header says")), "{length:?}"),
                // The proof is the one before P25.9, whatever the second scan did.
                _ => assert_eq!(length, LengthProof::NotProven("a 8.000 s gap in the picture".into()), "{name}"),
            }
        }
    }

    #[test]
    fn a_failed_encode_names_why_it_failed() {
        let full = "ffmpeg exited with code Some(1). stderr tail: [out#0/mxf @ 000001] av_interleaved_write_frame(): No space left on device\nConversion failed!";
        assert_eq!(transcode_failure_code(false, full), ErrorCode::LowDisk);
        assert_eq!(
            transcode_failure_code(false, "ffmpeg exited with code Some(1). stderr tail: VBV buffer too small for bitrate"),
            ErrorCode::TranscodeFailed
        );
        // A run killed at its timeout is a timeout, whatever its tail said last.
        assert_eq!(transcode_failure_code(true, full), ErrorCode::TranscodeTimeout);
        assert_eq!(transcode_failure_code(true, "ffmpeg timed out after 600s; process tree killed. stderr tail: frame=10"), ErrorCode::TranscodeTimeout);
    }

    #[test]
    fn the_transcode_limit_follows_the_length_or_else_the_size() {
        let s = StdDuration::from_secs;
        // Unknown length, 20 GiB: estimated 21,475 s × 6, capped at 3 h.
        let unknown_big = transcode_timeout(0.0, 20 << 30);
        assert!(unknown_big > s(600), "a 20 GiB source of unknown length got {unknown_big:?}");
        assert_eq!(unknown_big, s(10_800));
        assert_eq!(transcode_timeout(f64::NAN, 50_000_000), s(600));
        assert_eq!(transcode_timeout(0.0, 300_000_000), s(1_800));
        // A known length ignores the size.
        assert_eq!(transcode_timeout(60.0, 20 << 30), s(600));
        assert_eq!(transcode_timeout(1000.0, 0), s(6_000));
        // The ceiling is unchanged (owner question 7).
        assert_eq!(transcode_timeout(4.0 * 3600.0, 0), s(10_800));
    }

    /// P22.8: the held picture comes before the weave only where the picture
    /// ends on a single field; everywhere else the plan is the one before.
    #[test]
    fn a_single_last_field_is_held_before_the_weave() {
        use crate::probe::{ScanType, VideoStream};
        // 110, 111 and 103 frames of 30p; 210 of 60p; whole frames of 25p.
        for (secs, single) in [(110.0 / 30.0, true), (111.0 / 30.0, true), (103.0 / 30.0, false), (3.5, true), (3.68, false), (3.4, false)] {
            assert_eq!(ends_on_a_single_field(secs, output_frames(secs)), single, "{secs}");
        }
        let graph = |scan: ScanType, fps: f64, length: &LengthProof| {
            let probe = SourceProbe {
                duration_secs: 3.667,
                size_bytes: 1,
                video: VideoStream { index: 0, codec: "h264".into(), width: 320, height: 180, fps, scan, pix_fmt: None, duration_secs: None },
                audio: None,
                audio_stream_count: 0,
                container: "mp4".into(),
                start_secs: None,
                first_video_index: Some(0),
            };
            let plan = build_plan_with_length(&probe, &LoudnessTarget::default(), None, length, Path::new("a.mp4"), Path::new("a.mxf"));
            let at = plan.args.iter().position(|a| a == "-filter_complex").unwrap();
            plan.args[at + 1].clone()
        };
        let (single, whole) = (LengthProof::Proven(110.0 / 30.0), LengthProof::Proven(109.0 / 30.0));
        for (scan, fps) in [(ScanType::Progressive, 30.0), (ScanType::Progressive, 60.0), (ScanType::InterlacedTff, 29.97)] {
            let g = graph(scan, fps, &single);
            assert!(g.contains(&format!(",{VIDEO_HOLD},tinterlace=")) && g.matches("tpad").count() == 1, "{g}");
            assert!(g.ends_with(&format!("{COLOUR_LABELS}[v]")), "{g}");
            let g = graph(scan, fps, &whole);
            assert!(g.ends_with(&format!("{COLOUR_LABELS},{VIDEO_HOLD}[v]")) && g.matches("tpad").count() == 1, "{g}");
        }
        // Nothing is woven: the hold stays where it was.
        assert!(graph(ScanType::InterlacedTff, 25.0, &single).ends_with(&format!(",{VIDEO_HOLD}[v]")));
        let unproven = graph(ScanType::Progressive, 30.0, &LengthProof::NotProven("x".into()));
        assert!(!unproven.contains("tpad"), "{unproven}");
    }

    #[test]
    fn the_transcode_limit_is_taken_from_transcode_timeout() {
        // Source pin: the stage asks transcode_timeout(), not an inline clamp.
        // The body ends at the close of the impl block: the constants that
        // follow it legitimately hold 10_800.0.
        let src = include_str!("transcoder.rs");
        let start = src.find(concat!("pub async fn ", "transcode_with_probe")).expect("fn");
        let rest = &src[start..];
        let end = rest.find("\n}\n").expect("end of impl");
        let body = &rest[..end];
        assert!(body.contains("transcode_timeout(duration, "), "{body}");
        assert!(!body.contains("10_800.0"), "{body}");
    }
}
