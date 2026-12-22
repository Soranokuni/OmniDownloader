//! End-to-end checks against real ffmpeg/ffprobe/bmxtranswrap (plan P1.5, P1.6).
//!
//! The unit tests assert the argument vectors and the gate's logic. These prove
//! the two actually agree with the tools: that the decision matrix produces a
//! file the compliance gate passes, and that the gate's expectations match what
//! ffprobe really reports for an MXF this pipeline made.
//!
//! A gate written only against hand-authored JSON is a gate that can be subtly
//! wrong about the real world in both directions — passing bad files, or
//! rejecting good ones until an operator learns to ignore it.
//!
//! Skipped with a visible warning when `bin/` has no toolchain, rather than
//! silently passing.

use std::path::{Path, PathBuf};

use omni_broadcast::probe;
use omni_broadcast::probe::ScanType;
use omni_broadcast::transcoder::{build_plan, LoudnessTarget, Measured, Transcoder};
use omni_broadcast::verify::verify_mxf;

fn bin_dir() -> PathBuf {
    // tests run from the crate directory; bin/ lives at the workspace root.
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .join("bin")
}

fn tool(name: &str) -> Option<PathBuf> {
    let p = bin_dir().join(format!("{name}.exe"));
    p.exists().then_some(p)
}

/// Returns (ffmpeg, ffprobe) or `None` after printing why the test is skipped.
fn toolchain() -> Option<(PathBuf, PathBuf)> {
    match (tool("ffmpeg"), tool("ffprobe")) {
        (Some(a), Some(b)) => Some((a, b)),
        _ => {
            eprintln!(
                "WARNING: skipping end-to-end pipeline test -- ffmpeg/ffprobe not found in {:?}. \
                 This test proves the transcoder and the compliance gate agree with the real \
                 tools; without it, only the argument vectors are covered.",
                bin_dir()
            );
            None
        }
    }
}

/// Build a synthetic source at a given rate and scan.
async fn make_source(
    ffmpeg: &Path,
    dest: &Path,
    fps: &str,
    duration: u32,
    with_audio: bool,
) -> bool {
    let mut args: Vec<String> = vec![
        "-y".into(),
        "-v".into(),
        "error".into(),
        "-f".into(),
        "lavfi".into(),
        "-i".into(),
        format!("testsrc2=size=1280x720:rate={fps}:duration={duration}"),
    ];
    if with_audio {
        args.extend([
            "-f".into(),
            "lavfi".into(),
            "-i".into(),
            format!("sine=frequency=1000:sample_rate=48000:duration={duration}"),
            "-c:a".into(),
            "aac".into(),
        ]);
    }
    args.extend([
        "-c:v".into(),
        "libx264".into(),
        "-pix_fmt".into(),
        "yuv420p".into(),
        "-shortest".into(),
        dest.to_string_lossy().into_owned(),
    ]);

    omni_core::process::run(ffmpeg, &args, omni_core::process::RunOpts::new(std::time::Duration::from_secs(120)))
        .await
        .map(|o| o.success)
        .unwrap_or(false)
}

/// The core claim of P1.5 + P1.6: sources at the rates a newsroom actually
/// receives are transcoded into files that pass the compliance gate.
#[tokio::test]
async fn sources_at_every_common_rate_produce_a_compliant_mxf() {
    let Some((ffmpeg, ffprobe)) = toolchain() else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let transcoder = Transcoder::new(&ffmpeg, &ffprobe);

    // 25p is the rate that exposed D-08; 30p and 50p exercise the other
    // progressive paths. The in-house suite only ever generated 50p, which is
    // the one rate that hid the bug (defect T-03).
    for (label, fps) in [("25p", "25"), ("30p", "30"), ("50p", "50")] {
        let src = dir.path().join(format!("src_{label}.mp4"));
        assert!(
            make_source(&ffmpeg, &src, fps, 6, true).await,
            "could not build the {label} synthetic source"
        );

        let probed = probe::probe(&ffprobe, &src)
            .await
            .unwrap_or_else(|e| panic!("{label}: probe failed: {e:?}"));

        let (mxf, duration) = transcoder
            .transcode_with_target(
                1,
                &src,
                &dir.path().join(label),
                // Loudness off: the two-pass measurement triples the runtime of
                // this test and is covered by its own unit tests.
                &LoudnessTarget {
                    enabled: false,
                    ..LoudnessTarget::default()
                },
                |_| {},
            )
            .await
            .unwrap_or_else(|e| panic!("{label}: transcode failed: {e:?}"));

        let report = verify_mxf(&ffprobe, &mxf, duration)
            .await
            .unwrap_or_else(|e| panic!("{label}: could not verify: {e:?}"));

        assert!(
            report.pass,
            "{label} source produced a non-compliant file: {}",
            report.summary()
        );
        assert!(
            (probed.duration_secs - duration).abs() < 0.1,
            "{label}: probe and transcode disagree about duration"
        );
    }
}

/// D-08 in the terms that matter on air: motion cadence, not frame count.
///
/// Both the old and the new chain emit 25 fps and `field_order=tt` for a 25p
/// source, because `-r 25` duplicates the halved output back up. The difference
/// only shows in how many frames are *distinct* — which is what an editor sees
/// as judder on a pan.
#[tokio::test]
async fn a_25p_source_keeps_its_full_motion_cadence() {
    let Some((ffmpeg, ffprobe)) = toolchain() else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("src25p.mp4");
    assert!(make_source(&ffmpeg, &src, "25", 10, false).await);

    let transcoder = Transcoder::new(&ffmpeg, &ffprobe);
    let (mxf, _) = transcoder
        .transcode_with_target(
            1,
            &src,
            &dir.path().join("work"),
            &LoudnessTarget {
                enabled: false,
                ..LoudnessTarget::default()
            },
            |_| {},
        )
        .await
        .expect("transcode");

    // mpdecimate drops frames identical to their predecessor. A correct 25p ->
    // 25i conversion keeps all 250; the pre-P1.5 chain kept 125.
    let out = omni_core::process::run(
        &ffmpeg,
        [
            "-v".to_string(),
            "error".to_string(),
            "-i".to_string(),
            mxf.to_string_lossy().into_owned(),
            "-vf".to_string(),
            "mpdecimate=hi=64*12:lo=64*5:frac=0.33".to_string(),
            "-f".to_string(),
            "null".to_string(),
            "-".to_string(),
            "-stats".to_string(),
        ],
        omni_core::process::RunOpts::new(std::time::Duration::from_secs(180)),
    )
    .await
    .expect("mpdecimate run");

    let unique: u32 = out
        .stderr_tail
        .rsplit("frame=")
        .next()
        .and_then(|s| s.split_whitespace().next())
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);

    assert!(
        unique >= 240,
        "only {unique} of 250 frames are distinct: the source rate is being \
         halved and duplicated back up, which is judder on every pan (defect \
         D-08). Check that fps=50 precedes tinterlace."
    );
}

/// Short clips with the production loudness policy (R128 on).
///
/// Every other case here runs with loudness off, which is how a 2 s social
/// clip failing in the real pipeline went unnoticed: below loudnorm's 3 s
/// measurement window the chain fell back to single-pass dynamic loudnorm,
/// and ffmpeg failed writing the MXF trailer, delivering nothing.
#[tokio::test]
async fn short_clips_transcode_with_the_default_loudness_policy() {
    let Some((ffmpeg, ffprobe)) = toolchain() else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let transcoder = Transcoder::new(&ffmpeg, &ffprobe);

    for secs in [1u32, 2, 4] {
        let src = dir.path().join(format!("short_{secs}s.mp4"));
        assert!(make_source(&ffmpeg, &src, "25", secs, true).await, "could not build the {secs}s source");

        let (mxf, duration) = transcoder
            .transcode(1, &src, &dir.path().join(format!("work_{secs}")), |_| {})
            .await
            .unwrap_or_else(|e| panic!("{secs}s clip with default loudness failed to transcode: {e:#}"));

        let report = verify_mxf(&ffprobe, &mxf, duration)
            .await
            .unwrap_or_else(|e| panic!("{secs}s: could not verify: {e:?}"));
        assert!(report.pass, "{secs}s clip produced a non-compliant file: {}", report.summary());

        // And it was actually normalised: a pass that silently skipped R128
        // would also produce a compliant file. Programme = tracks 1+2.
        let out = omni_core::process::run(
            &ffmpeg,
            [
                "-nostdin", "-hide_banner", "-i", &mxf.to_string_lossy(), "-filter_complex",
                "[0:a:0][0:a:1]amerge=inputs=2,loudnorm=I=-23:TP=-1:LRA=7:print_format=json", "-f", "null", "-",
            ]
            .iter()
            .map(|s| s.to_string())
            .collect::<Vec<_>>(),
            omni_core::process::RunOpts::new(std::time::Duration::from_secs(120)),
        )
        .await
        .expect("loudness check run");
        let m = omni_broadcast::transcoder::parse_loudness_measurement(&out.stderr_tail)
            .unwrap_or_else(|| panic!("{secs}s: output loudness unmeasurable"));
        assert!(
            (m.input_i - -23.0).abs() <= 1.0,
            "{secs}s clip delivered at {:.2} LUFS, not -23 (was normalisation skipped?)",
            m.input_i
        );
    }
}

/// Clipped audio: reaching -23 LUFS would break -1 dBTP. loudnorm's linear
/// mode refuses that and silently runs dynamic mode, which cut this 6 s clip
/// to 3.12 s. Policy: the peak ceiling wins, the clip lands under -23.
#[tokio::test]
async fn clipped_audio_is_delivered_whole_with_peaks_at_the_ceiling() {
    let Some((ffmpeg, ffprobe)) = toolchain() else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("clipped.mp4");
    // A quiet tone with a near-full-scale click every second.
    let made = omni_core::process::run(
        &ffmpeg,
        [
            "-y", "-v", "error", "-f", "lavfi", "-i", "testsrc2=size=1280x720:rate=25:duration=6", "-f", "lavfi",
            "-i", "aevalsrc='0.01*sin(2*PI*440*t)+if(lt(mod(t\\,1)\\,0.002)\\,0.9\\,0)':s=48000:d=6",
            "-c:v", "libx264", "-pix_fmt", "yuv420p", "-c:a", "aac", "-b:a", "256k", "-shortest",
            &src.to_string_lossy(),
        ]
        .iter()
        .map(|s| s.to_string())
        .collect::<Vec<_>>(),
        omni_core::process::RunOpts::new(std::time::Duration::from_secs(120)),
    )
    .await
    .unwrap();
    assert!(made.success, "could not build the clipped source: {}", made.stderr_tail);

    let (mxf, duration) = Transcoder::new(&ffmpeg, &ffprobe)
        .transcode(1, &src, &dir.path().join("work"), |_| {})
        .await
        .expect("clipped clip should transcode");
    let report = verify_mxf(&ffprobe, &mxf, duration).await.expect("verify");
    assert!(report.pass, "clipped clip: {}", report.summary());

    let out = omni_core::process::run(
        &ffmpeg,
        [
            "-nostdin", "-hide_banner", "-i", &mxf.to_string_lossy(), "-filter_complex",
            "[0:a:0][0:a:1]amerge=inputs=2,loudnorm=I=-23:TP=-1:LRA=7:print_format=json", "-f", "null", "-",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect::<Vec<_>>(),
        omni_core::process::RunOpts::new(std::time::Duration::from_secs(120)),
    )
    .await
    .unwrap();
    let m = omni_broadcast::transcoder::parse_loudness_measurement(&out.stderr_tail).expect("measurable");
    assert!(m.input_tp <= -0.9, "true peak {:.2} dBTP is over the -1 dBTP ceiling", m.input_tp);
    assert!(m.input_i < -23.0, "loudness {:.2} LUFS: expected under -23 when peak-limited", m.input_i);
}

/// Wide loudness range (loud, then quiet): loudnorm refuses linear mode when
/// the measured LRA exceeds the 7 LU target, goes dynamic, and the programme
/// came out ~3 s short whenever the source's audio outlasts its video (the
/// lookahead is lost to -shortest), which bmxtranswrap then rejected ("Read fewer
/// samples than expected"). It must come out whole and survive the RDD9 rewrap.
#[tokio::test]
async fn a_wide_loudness_range_is_delivered_whole_through_the_rdd9_rewrap() {
    let Some((ffmpeg, ffprobe)) = toolchain() else {
        return;
    };
    let Some(bmx) = tool("bmxtranswrap") else {
        eprintln!("WARNING: skipping wide-LRA test -- bmxtranswrap not in bin/");
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("wide.mp4");
    let made = omni_core::process::run(
        &ffmpeg,
        [
            "-y", "-v", "error", "-f", "lavfi", "-i", "testsrc2=size=1280x720:rate=25:duration=12", "-f", "lavfi",
            "-i", "aevalsrc='if(lt(t\\,6)\\,0.3\\,0.02)*sin(2*PI*440*t)':s=48000:d=12.4",
            // Audio 0.4 s longer than the video, as web video often has: that is
            // what lets dynamic loudnorm lose its 3 s lookahead to -shortest.
            "-c:v", "libx264", "-pix_fmt", "yuv420p", "-c:a", "aac", "-b:a", "192k",
            &src.to_string_lossy(),
        ]
        .iter()
        .map(|s| s.to_string())
        .collect::<Vec<_>>(),
        omni_core::process::RunOpts::new(std::time::Duration::from_secs(120)),
    )
    .await
    .unwrap();
    assert!(made.success, "could not build the wide-range source: {}", made.stderr_tail);

    let (mxf, duration) = Transcoder::new(&ffmpeg, &ffprobe)
        .transcode(1, &src, &dir.path().join("work"), |_| {})
        .await
        .unwrap_or_else(|e| panic!("wide-LRA clip failed to transcode: {e:#}"));
    let out = omni_broadcast::rewrapper::Rewrapper::new(&bmx)
        .rewrap_with_clip(1, &mxf, &dir.path().join("work"), Some("1_MCR_WIDE"), None)
        .await
        .unwrap_or_else(|e| panic!("RDD9 rewrap failed: {e:#}"));
    let report = omni_broadcast::verify::verify_mxf_with_clip(&ffprobe, &out, duration, Some("1_MCR_WIDE"))
        .await
        .expect("verify");
    assert!(report.pass, "wide-LRA clip: {}", report.summary());
}

/// Build a source from lavfi inputs with libx264 (+ AAC when there is audio).
/// No `-shortest`: the streams keep their own lengths.
async fn make_lavfi_source(ffmpeg: &Path, dest: &Path, video: &str, audio: Option<(&str, u32)>) {
    let mut args: Vec<String> = ["-y", "-v", "error", "-f", "lavfi", "-i", video].iter().map(|s| s.to_string()).collect();
    if let Some((src, channels)) = audio {
        args.extend(["-f", "lavfi", "-i", src, "-ac", &channels.to_string(), "-c:a", "aac"].map(String::from));
    }
    args.extend(["-c:v", "libx264", "-pix_fmt", "yuv420p"].map(String::from));
    if video.contains("setfield=tff") {
        // Coded interlaced, top field first, so the probe reads it as 25i TFF.
        args.extend(["-flags", "+ildct+ilme", "-x264-params", "tff=1"].map(String::from));
    }
    args.push(dest.to_string_lossy().into_owned());
    let made = omni_core::process::run(ffmpeg, &args, omni_core::process::RunOpts::new(std::time::Duration::from_secs(120)))
        .await
        .expect("ffmpeg ran");
    assert!(made.success, "could not build {dest:?}: {}", made.stderr_tail);
}

/// ffprobe's JSON for `file`, with `extra` arguments.
async fn ffprobe_json(ffprobe: &Path, file: &Path, extra: &[&str]) -> serde_json::Value {
    let mut args: Vec<String> = ["-v", "error", "-of", "json"].iter().map(|s| s.to_string()).collect();
    args.extend(extra.iter().map(|s| s.to_string()));
    args.push(file.to_string_lossy().into_owned());
    let out = omni_core::process::run(
        ffprobe,
        &args,
        omni_core::process::RunOpts {
            stdout: omni_core::process::StdoutMode::Capture,
            ..omni_core::process::RunOpts::new(std::time::Duration::from_secs(120))
        },
    )
    .await
    .expect("ffprobe ran");
    assert!(out.success, "ffprobe {file:?}: {}", out.stderr_tail);
    serde_json::from_str(&out.stdout).expect("ffprobe JSON")
}

/// P18.21: transcode `src` with the production policy (R128 on), rewrap it to
/// RDD9 and run the unchanged gate, then check the delivered file holds
/// exactly `frames` pictures and `frames` x 1920 samples on each of the eight
/// tracks, in the fixed on-air format.
async fn assert_delivered_whole(ffmpeg: &Path, ffprobe: &Path, bmx: &Path, src: &Path, work: &Path, frames: u64) {
    const CLIP: &str = "1_MCR_LENGTH";
    let label = src.file_name().unwrap().to_string_lossy().into_owned();
    let probed = probe::probe(ffprobe, src).await.expect("probe");
    let t = Transcoder::new(ffmpeg, ffprobe);
    match t.prove_length(&probed, src).await {
        probe::LengthProof::Proven(s) => {
            assert_eq!(omni_broadcast::transcoder::output_frames(s), frames, "{label}: proven {s} s")
        }
        other => panic!("{label}: the length must be proven: {other:?} ({probed:?})"),
    }
    // The exact-length plan is the one the transcode runs.
    let plan = t
        .plan_for_source(&probed, &LoudnessTarget::default(), None, src, &work.join("plan.mxf"))
        .await;
    let t_at = plan.args.iter().position(|a| a == "-t").unwrap_or_else(|| panic!("{label}: no -t: {:?}", plan.args));
    assert_eq!(plan.args[t_at + 1], omni_broadcast::transcoder::output_length_arg(frames), "{label}");
    assert!(plan.note.contains(&format!("length {frames} frames")), "{label}: {}", plan.note);
    if label.starts_with("interlaced") {
        assert_eq!(plan.video_branch, "interlaced_tff_25_passthrough", "{label}: {}", plan.note);
    }
    let (mxf, duration) = t
        .transcode(1, src, work, |_| {})
        .await
        .unwrap_or_else(|e| panic!("{label}: transcode failed: {e:#}"));
    let out = omni_broadcast::rewrapper::Rewrapper::new(bmx)
        .rewrap_with_clip(1, &mxf, work, Some(CLIP), None)
        .await
        .unwrap_or_else(|e| panic!("{label}: RDD9 rewrap failed: {e:#}"));
    let report = omni_broadcast::verify::verify_mxf_with_clip(ffprobe, &out, duration, Some(CLIP))
        .await
        .expect("verify");
    if frames >= 25 {
        assert!(report.pass, "{label}: {}", report.summary());
    } else {
        // The unchanged gate refuses anything under 0.5 s and 1 MB; nothing else.
        let failed: Vec<&str> = report.failures().iter().map(|c| c.name.as_str()).collect();
        assert_eq!(failed, ["duration_present", "file_size"], "{label}: {}", report.summary());
    }

    let v = ffprobe_json(ffprobe, &out, &["-count_packets", "-show_streams", "-show_format"]).await;
    assert!(v["format"]["format_name"].as_str().unwrap_or("").contains("mxf"), "{label}: {v}");
    let streams = v["streams"].as_array().expect("streams");
    let video: Vec<_> = streams.iter().filter(|s| s["codec_type"] == "video").collect();
    let audio: Vec<_> = streams.iter().filter(|s| s["codec_type"] == "audio").collect();
    assert_eq!(video.len(), 1, "{label}: {v}");
    assert_eq!(audio.len(), 8, "{label}: {v}");
    let s = video[0];
    for (key, want) in [
        ("codec_name", "mpeg2video"),
        ("profile", "4:2:2"),
        ("pix_fmt", "yuv422p"),
        ("field_order", "tt"),
        ("r_frame_rate", "25/1"),
        ("color_primaries", "bt709"),
        ("color_transfer", "bt709"),
        ("color_space", "bt709"),
    ] {
        assert_eq!(s[key].as_str(), Some(want), "{label}: video {key}: {s}");
    }
    assert_eq!((s["width"].as_u64(), s["height"].as_u64()), (Some(1920), Some(1080)), "{label}: {s}");
    assert_eq!(s["nb_read_packets"].as_str(), Some(frames.to_string().as_str()), "{label}: video frames: {s}");
    for (i, a) in audio.iter().enumerate() {
        assert_eq!(a["codec_name"].as_str(), Some("pcm_s24le"), "{label}: track {i}: {a}");
        assert_eq!(a["sample_rate"].as_str(), Some("48000"), "{label}: track {i}: {a}");
        assert_eq!(a["channels"].as_u64(), Some(1), "{label}: track {i}: {a}");
        assert_eq!(a["bits_per_sample"].as_u64(), Some(24), "{label}: track {i}: {a}");
        assert_eq!(a["duration_ts"].as_u64(), Some(frames * 1920), "{label}: track {i} samples: {a}");
    }
}

fn length_toolchain() -> Option<(PathBuf, PathBuf, PathBuf)> {
    let (ffmpeg, ffprobe) = toolchain()?;
    let Some(bmx) = tool("bmxtranswrap") else {
        eprintln!("WARNING: skipping output-length test -- bmxtranswrap not in bin/");
        return None;
    };
    Some((ffmpeg, ffprobe, bmx))
}

/// P18.21, job #186: a vertical 29.97p phone clip whose audio ends 0.54 s
/// before its picture. With `-shortest` the output ended where the audio ran
/// out (172 frames, the picture cut short); ending there can also cut the
/// MPEG-2 stream after encoding and leave an incomplete last frame, which
/// bmxtranswrap refuses: "Read fewer samples (N-1) than expected (N)". Now the
/// whole picture is delivered (186 frames) and the audio tail is silence.
#[tokio::test]
async fn audio_shorter_than_picture_is_padded_and_survives_the_rdd9_rewrap() {
    let Some((ffmpeg, ffprobe, bmx)) = length_toolchain() else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("vertical_short_audio.mp4");
    make_lavfi_source(
        &ffmpeg,
        &src,
        "testsrc2=size=720x1280:rate=30000/1001:duration=7.433",
        Some(("sine=f=300:r=44100:d=6.9", 2)),
    )
    .await;
    assert_delivered_whole(&ffmpeg, &ffprobe, &bmx, &src, &dir.path().join("work"), 186).await;
}

/// P18.21: the other shapes of source end on one frame too. Audio longer than
/// the picture is cut at the picture's end, as before (a); mono and 5.1 are
/// padded after their downmix; no audio gets the held picture and eight
/// silent tracks; a one-frame source gives one frame and a clean rewrap (the
/// gate still refuses it as under 0.5 s, as before).
#[tokio::test]
async fn every_source_shape_ends_on_one_frame_through_the_rdd9_rewrap() {
    let Some((ffmpeg, ffprobe, bmx)) = length_toolchain() else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    // (file name, video filter, audio filter and channels, expected frames)
    type Case<'a> = (&'a str, &'a str, Option<(&'a str, u32)>, u64);
    let cases: [Case<'_>; 7] = [
        // 25i TFF: the interlaced pass-through branch, audio ending 0.3 s early.
        ("interlaced_tff.mp4", "testsrc2=size=1920x1080:rate=50:duration=4,tinterlace=mode=interleave_top,setfield=tff", Some(("sine=f=300:r=48000:d=3.7", 2)), 100),
        // (a) audio 0.46 s longer than the picture: the picture's length.
        ("audio_longer.mp4", "testsrc2=size=720x1280:rate=30000/1001:duration=7.433", Some(("sine=f=300:r=44100:d=7.9", 2)), 186),
        // Job #186's shape: 30 fps, audio about 50 ms longer. A guard: H.264/AAC
        // clips of this shape pass at HEAD too.
        ("audio_longer_50ms.mp4", "testsrc2=size=720x1280:rate=30:duration=6", Some(("sine=f=300:r=44100:d=6.05", 2)), 150),
        // Mono AAC 44.1 kHz ending just before the picture (10.0 s of 30p).
        ("mono_short.mp4", "testsrc2=size=540x960:rate=30:duration=9.967", Some(("sine=f=300:r=44100:d=9.95", 1)), 250),
        // 5.1 ending 0.5 s early.
        ("surround_short.mp4", "testsrc2=size=1280x720:rate=25:duration=4", Some(("sine=f=300:r=48000:d=3.5", 6)), 100),
        ("no_audio.mp4", "testsrc2=size=1280x720:rate=25:duration=3", None, 75),
        ("one_frame.mp4", "testsrc2=size=1280x720:rate=25:duration=0.04", None, 1),
    ];
    for (name, video, audio, frames) in cases {
        let src = dir.path().join(name);
        make_lavfi_source(&ffmpeg, &src, video, audio).await;
        assert_delivered_whole(&ffmpeg, &ffprobe, &bmx, &src, &dir.path().join(format!("work_{name}")), frames).await;
    }
}

/// P22.8, a phone clip of a news site: 110 frames of 30p (one of them missing)
/// are 91.67 frames of 25i, so the last output frame has only its top field.
/// The weave dropped it, the picture had one frame less than the sound, and
/// bmxtranswrap refused the file ("Read fewer samples (90) than expected
/// (91)"); 111 frames lost two without a word. Every length from 3.4 to 3.8 s,
/// its sound 0.1 to 0.4 s shorter, arrives whole.
#[tokio::test]
async fn a_picture_that_ends_on_a_single_field_is_delivered_whole() {
    let Some((ffmpeg, ffprobe, bmx)) = length_toolchain() else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    for (i, n) in std::iter::once(110u32).chain((102..=114).filter(|n| *n != 110)).enumerate() {
        let secs = f64::from(n) / 30.0;
        let mut video = format!("testsrc2=size=320x180:rate=30:duration={:.4}", secs - 0.01);
        if n == 110 {
            video.push_str(",select=not(eq(n\\,72))");
        }
        let audio = format!("sine=f=300:r=44100:d={:.3}", secs - 0.1 * f64::from(i as u32 % 4 + 1));
        let src = dir.path().join(format!("phone_{n}.mp4"));
        make_lavfi_source(&ffmpeg, &src, &video, Some((&audio, 2))).await;
        // The nearest frame, in whole numbers: n * 25 / 30.
        let frames = u64::from((n * 5 + 3) / 6);
        assert_delivered_whole(&ffmpeg, &ffprobe, &bmx, &src, &dir.path().join(format!("work_{n}")), frames).await;
    }
}

/// P18.21 I2, I5: a cut source (an MP4 whose index lists 10 s, cut to its
/// first half) is not proven, so the transcode runs the plan before P18.21
/// byte for byte, and the encode is still refused as cut short. Its plan note
/// says why.
#[tokio::test]
async fn a_cut_source_takes_the_old_plan_and_is_still_refused() {
    use omni_broadcast::errors::{code_in_text, ErrorCode};
    let Some((ffmpeg, ffprobe)) = toolchain() else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let whole = dir.path().join("whole.mp4");
    let made = omni_core::process::run(
        &ffmpeg,
        [
            "-y", "-v", "error", "-f", "lavfi", "-i", "testsrc2=size=1280x720:rate=25:duration=10", "-f", "lavfi",
            "-i", "sine=frequency=1000:sample_rate=48000:duration=10", "-c:v", "libx264", "-preset", "ultrafast",
            "-pix_fmt", "yuv420p", "-c:a", "aac", "-shortest", "-movflags", "+faststart", &whole.to_string_lossy(),
        ]
        .iter()
        .map(|s| s.to_string())
        .collect::<Vec<_>>(),
        omni_core::process::RunOpts::new(std::time::Duration::from_secs(120)),
    )
    .await
    .unwrap();
    assert!(made.success, "{}", made.stderr_tail);
    let cut = dir.path().join("cut.mp4");
    let bytes = std::fs::read(&whole).unwrap();
    std::fs::write(&cut, &bytes[..bytes.len() / 2]).unwrap();

    let t = Transcoder::new(&ffmpeg, &ffprobe);
    let probed = t.probe_source(&cut).await.expect("the cut file still probes");
    assert!((probed.duration_secs - 10.0).abs() < 0.1, "{probed:?}");
    let out = dir.path().join("1_transcode.mxf");
    let plan = t.plan_for_source(&probed, &LoudnessTarget::default(), None, &cut, &out).await;
    assert_eq!(plan.args, build_plan(&probed, &LoudnessTarget::default(), None, &cut, &out).args, "the old plan, byte for byte");
    assert!(plan.args.iter().any(|a| a == "-shortest") && !plan.args.iter().any(|a| a == "-t"), "{:?}", plan.args);
    assert!(!plan.args.iter().any(|a| a.contains("tpad") || a.contains("apad")), "{:?}", plan.args);
    assert!(plan.note.contains("length not proven (the picture lasts"), "{}", plan.note);

    let err = t.transcode(1, &cut, &dir.path().join("work"), |_| {}).await.expect_err("half a video is never made whole");
    assert_eq!(code_in_text(&format!("{err:#}")), Some(ErrorCode::TranscodeFailed), "{err:#}");

    // I6: a packet scan that cannot run or fails is "not proven", never an error.
    let whole_probe = t.probe_source(&whole).await.expect("probe");
    let missing = Transcoder::new(&ffmpeg, dir.path().join("no-such-ffprobe.exe"));
    assert!(matches!(missing.prove_length(&whole_probe, &whole).await, probe::LengthProof::NotProven(_)));
    // ffmpeg in ffprobe's place exits non-zero on ffprobe's options.
    let wrong = Transcoder::new(&ffmpeg, &ffmpeg);
    match wrong.prove_length(&whole_probe, &whole).await {
        probe::LengthProof::NotProven(why) => assert!(why.contains("packet scan"), "{why}"),
        other => panic!("{other:?}"),
    }
    // The control: the whole file is proven.
    match t.prove_length(&whole_probe, &whole).await {
        probe::LengthProof::Proven(s) => assert_eq!(omni_broadcast::transcoder::output_frames(s), 250, "{s}"),
        other => panic!("the whole file must be proven: {other:?}"),
    }
}

/// Review F1: a picture that starts 0.6 s after the file (video delayed
/// against audio from 0, an empty edit in the MP4) is not proven, so it gets
/// the plan before P18.21 byte for byte and every picture it holds arrives:
/// 0.6 s + 6 s = 165 frames. Proven, `-t 6.00` would have cut the last 0.6 s.
#[tokio::test]
async fn a_picture_that_starts_late_takes_the_old_plan_and_arrives_whole() {
    let Some((ffmpeg, ffprobe)) = toolchain() else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("late_picture.mp4");
    let made = omni_core::process::run(
        &ffmpeg,
        [
            "-y", "-v", "error", "-itsoffset", "0.6", "-f", "lavfi", "-i", "testsrc2=size=1280x720:rate=25:duration=6",
            "-f", "lavfi", "-i", "sine=f=300:r=48000:d=6.6", "-c:v", "libx264", "-pix_fmt", "yuv420p", "-c:a", "aac",
            &src.to_string_lossy(),
        ]
        .iter()
        .map(|s| s.to_string())
        .collect::<Vec<_>>(),
        omni_core::process::RunOpts::new(std::time::Duration::from_secs(120)),
    )
    .await
    .unwrap();
    assert!(made.success, "{}", made.stderr_tail);

    let t = Transcoder::new(&ffmpeg, &ffprobe);
    let probed = t.probe_source(&src).await.expect("probe");
    let out = dir.path().join("1_transcode.mxf");
    let plan = t.plan_for_source(&probed, &LoudnessTarget::default(), None, &src, &out).await;
    assert_eq!(plan.args, build_plan(&probed, &LoudnessTarget::default(), None, &src, &out).args, "the old plan, byte for byte");
    assert!(plan.note.contains("length not proven (the picture starts 0.6"), "{} ({probed:?})", plan.note);

    let (mxf, _) = t
        .transcode(1, &src, &dir.path().join("work"), |_| {})
        .await
        .unwrap_or_else(|e| panic!("the late picture must transcode as before: {e:#}"));
    let v = ffprobe_json(&ffprobe, &mxf, &["-count_packets", "-select_streams", "v:0", "-show_streams"]).await;
    assert_eq!(v["streams"][0]["nb_read_packets"].as_str(), Some("165"), "every picture the file holds: {v}");
}

/// A source the tools cannot read must fail the job, not silently become a
/// silent clip (defect D-07).
#[tokio::test]
async fn an_unreadable_source_fails_instead_of_producing_silence() {
    let Some((ffmpeg, ffprobe)) = toolchain() else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();

    // A truncated download: the right extension, not actually media.
    let broken = dir.path().join("source.mp4");
    tokio::fs::write(&broken, b"\x00\x00\x00\x18ftypmp42not-really-a-video")
        .await
        .unwrap();

    assert!(
        probe::probe(&ffprobe, &broken).await.is_err(),
        "an unreadable source probed successfully"
    );

    let transcoder = Transcoder::new(&ffmpeg, &ffprobe);
    let err = transcoder
        .transcode_with_target(
            1,
            &broken,
            &dir.path().join("work"),
            &LoudnessTarget::default(),
            |_| {},
        )
        .await
        .expect_err("an unreadable source must fail the transcode, not deliver silence");

    assert!(
        format!("{err:?}").contains("PROBE_FAILED"),
        "the failure should be classifiable as PROBE_FAILED: {err:?}"
    );
}

/// The gate must reject a real file that is wrong, not just hand-authored JSON.
#[tokio::test]
async fn the_compliance_gate_rejects_a_real_but_wrong_file() {
    let Some((ffmpeg, ffprobe)) = toolchain() else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let wrong = dir.path().join("wrong.mxf");

    // 720p, progressive, 4:2:0, one stereo audio stream: plausible output of a
    // filter-chain regression, and exactly what must never reach Dalet.
    let ok = omni_core::process::run(
        &ffmpeg,
        [
            "-y", "-v", "error",
            "-f", "lavfi", "-i", "testsrc2=size=1280x720:rate=25:duration=4",
            "-f", "lavfi", "-i", "sine=frequency=1000:sample_rate=48000:duration=4",
            "-c:v", "mpeg2video", "-b:v", "10M", "-pix_fmt", "yuv420p",
            "-c:a", "pcm_s24le", "-ar", "48000", "-shortest",
            wrong.to_string_lossy().as_ref(),
        ],
        omni_core::process::RunOpts::new(std::time::Duration::from_secs(120)),
    )
    .await
    .map(|o| o.success)
    .unwrap_or(false);
    assert!(ok, "could not build the deliberately wrong file");

    let report = verify_mxf(&ffprobe, &wrong, 4.0).await.expect("verify ran");
    assert!(
        !report.pass,
        "the gate passed a 720p 4:2:0 stereo file: {}",
        report.summary()
    );

    let failed: Vec<&str> = report.failures().iter().map(|c| c.name.as_str()).collect();
    for expected in ["width", "height", "pixel_format", "audio_stream_count"] {
        assert!(
            failed.contains(&expected),
            "the gate did not catch {expected}; it flagged {failed:?}"
        );
    }
}

/// bmxtranswrap's `--clip` must actually reach the MXF, and the gate must read
/// it back. Verified against the real tool: ffprobe exposes it as
/// `format.tags.material_package_name`, which is what Dalet shows as the title.
#[tokio::test]
async fn the_clip_name_reaches_the_mxf_and_the_gate_checks_it() {
    let Some((ffmpeg, ffprobe)) = toolchain() else {
        return;
    };
    let Some(bmx) = tool("bmxtranswrap") else {
        eprintln!("WARNING: skipping clip-name test -- bmxtranswrap not found in bin/");
        return;
    };

    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("src.mp4");
    assert!(make_source(&ffmpeg, &src, "25", 3, true).await);

    let transcoder = Transcoder::new(&ffmpeg, &ffprobe);
    let (intermediate, duration) = transcoder
        .transcode_with_target(
            7,
            &src,
            &dir.path().join("work"),
            &LoudnessTarget {
                enabled: false,
                ..LoudnessTarget::default()
            },
            |_| {},
        )
        .await
        .expect("transcode");

    const SLUG: &str = "3_PAPADAKI_KNICKS";
    let rewrapper = omni_broadcast::Rewrapper::new(&bmx);
    let final_mxf = rewrapper
        .rewrap_with_clip(7, &intermediate, &dir.path().join("work"), Some(SLUG), None)
        .await
        .expect("rewrap");

    let report =
        omni_broadcast::verify::verify_mxf_with_clip(&ffprobe, &final_mxf, duration, Some(SLUG))
            .await
            .expect("verify ran");
    assert!(
        report.pass,
        "a rewrapped file failed the gate: {}",
        report.summary()
    );
    assert!(
        report
            .checks
            .iter()
            .any(|c| c.name == "material_package_name" && c.actual == SLUG),
        "the clip name did not reach the MXF: {}",
        report.summary()
    );

    // ...and a mismatch is caught rather than silently ignored.
    let wrong = omni_broadcast::verify::verify_mxf_with_clip(
        &ffprobe,
        &final_mxf,
        duration,
        Some("9_SOMEONE_ELSE"),
    )
    .await
    .expect("verify ran");
    assert!(!wrong.pass, "a wrong material package name was accepted");
}

/// P14.9: the delivered file says it is Rec.709, primaries, transfer and
/// matrix, both where ffprobe reads the MXF (stream) and in the MPEG-2
/// bitstream itself (the decoded frames carry the sequence display
/// extension's values). Before the fix the bitstream said 2/2/1. One source
/// per video branch: progressive at 25 and 50, rate-converted 30, and an
/// interlaced 25 TFF source on the pass-through branch.
#[tokio::test]
async fn the_delivered_file_is_labelled_rec709_on_every_branch() {
    let Some((ffmpeg, ffprobe)) = toolchain() else {
        return;
    };
    let Some(bmx) = tool("bmxtranswrap") else {
        eprintln!("WARNING: skipping Rec.709 label test -- bmxtranswrap not found in bin/");
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let mut sources = Vec::new();
    for fps in ["25", "30", "50"] {
        let src = dir.path().join(format!("p{fps}.mp4"));
        assert!(make_source(&ffmpeg, &src, fps, 2, true).await, "source {fps}p");
        sources.push(src);
    }
    let interlaced = dir.path().join("i25.mp4");
    let made = omni_core::process::run(
        &ffmpeg,
        [
            "-y", "-v", "error", "-f", "lavfi", "-i",
            "testsrc2=size=1920x1080:rate=50:duration=2,tinterlace=mode=interleave_top,setfield=tff",
            "-c:v", "libx264", "-flags", "+ildct+ilme", "-x264-params", "tff=1", "-pix_fmt", "yuv420p",
            &interlaced.to_string_lossy(),
        ],
        omni_core::process::RunOpts::new(std::time::Duration::from_secs(120)),
    )
    .await
    .expect("ffmpeg ran");
    assert!(made.success, "interlaced source: {}", made.stderr_tail);
    sources.push(interlaced);

    for (n, src) in sources.iter().enumerate() {
        let work = dir.path().join(format!("work{n}"));
        let (intermediate, _) = Transcoder::new(&ffmpeg, &ffprobe)
            .transcode_with_target(n as i64, src, &work, &LoudnessTarget { enabled: false, ..LoudnessTarget::default() }, |_| {})
            .await
            .expect("transcode");
        let delivered = omni_broadcast::Rewrapper::new(&bmx)
            .rewrap_with_clip(n as i64, &intermediate, &work, Some("1_MCR_LABEL"), None)
            .await
            .expect("rewrap");
        for entries in ["stream=color_primaries,color_transfer,color_space", "frame=color_primaries,color_transfer,color_space"] {
            let out = omni_core::process::run(
                &ffprobe,
                [
                    "-v", "error", "-select_streams", "v:0", "-read_intervals", "%+#1", "-show_entries", entries,
                    "-of", "default=nw=1", &delivered.to_string_lossy(),
                ],
                omni_core::process::RunOpts {
                    stdout: omni_core::process::StdoutMode::Capture,
                    ..omni_core::process::RunOpts::new(std::time::Duration::from_secs(60))
                },
            )
            .await
            .expect("ffprobe ran");
            for key in ["color_primaries", "color_transfer", "color_space"] {
                assert!(
                    out.stdout.lines().any(|l| l.trim() == format!("{key}=bt709")),
                    "{} ({entries}): {key} is not bt709:\n{}",
                    src.display(),
                    out.stdout
                );
            }
        }
    }
}

/// P11.1: a tool that fails in transcode or rewrap leaves its stage's code on
/// the error, which is what the worker classifies. Both used to read as
/// PIPELINE_FAILED, "unexpected error", on the MCR card.
#[tokio::test]
async fn a_failed_encode_or_rewrap_carries_its_stage_code() {
    use omni_broadcast::errors::{code_in_text, ErrorCode};
    let Some((ffmpeg, ffprobe)) = toolchain() else {
        return;
    };
    let Some(bmx) = tool("bmxtranswrap") else {
        eprintln!("WARNING: skipping stage-code test -- bmxtranswrap not found in bin/");
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("src.mp4");
    assert!(make_source(&ffmpeg, &src, "25", 2, true).await);

    // ffprobe in ffmpeg's place: the source probes, the encode exits non-zero.
    let err = Transcoder::new(&ffprobe, &ffprobe)
        .transcode_with_target(
            5,
            &src,
            &dir.path().join("work"),
            &LoudnessTarget { enabled: false, ..LoudnessTarget::default() },
            |_| {},
        )
        .await
        .expect_err("ffprobe cannot encode");
    assert_eq!(code_in_text(&format!("{err:#}")), Some(ErrorCode::TranscodeFailed), "{err:#}");

    // An MP4 is not an MXF bmxtranswrap can read.
    let err = omni_broadcast::Rewrapper::new(&bmx)
        .rewrap_with_clip(5, &src, &dir.path().join("work"), Some("5_INVENTED_CLIP"), None)
        .await
        .expect_err("bmxtranswrap cannot rewrap an MP4");
    assert_eq!(code_in_text(&format!("{err:#}")), Some(ErrorCode::RewrapFailed), "{err:#}");
}

/// The frames of an intermediate, by `ffmpeg -f framemd5`, without the
/// `#` header lines.
async fn framemd5(ffmpeg: &Path, mxf: &Path) -> Vec<String> {
    let txt = mxf.with_extension("framemd5.txt");
    let args: Vec<String> = vec![
        "-v".into(),
        "error".into(),
        "-y".into(),
        "-i".into(),
        mxf.to_string_lossy().into_owned(),
        "-map".into(),
        "0".into(),
        "-f".into(),
        "framemd5".into(),
        txt.to_string_lossy().into_owned(),
    ];
    let out = omni_core::process::run(ffmpeg, &args, omni_core::process::RunOpts::new(std::time::Duration::from_secs(120)))
        .await
        .expect("framemd5 run");
    assert!(out.success, "framemd5 of {mxf:?} failed");
    let text = std::fs::read_to_string(&txt).expect("framemd5 output");
    let lines: Vec<String> = text.lines().filter(|l| !l.starts_with('#')).map(str::to_string).collect();
    assert!(!lines.is_empty(), "framemd5 of {mxf:?} is empty");
    lines
}

/// P17.38a: probing the same source twice gives the same probe, and the same
/// probe gives the same encoder arguments; a different probe does not.
#[tokio::test]
async fn one_probe_gives_the_same_encoder_arguments_as_two() {
    let Some((ffmpeg, ffprobe)) = toolchain() else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("src.mp4");
    assert!(make_source(&ffmpeg, &src, "25", 3, true).await, "could not build the 25p source");
    let out = dir.path().join("1_transcode.mxf");

    let t = Transcoder::new(&ffmpeg, &ffprobe);
    let p1 = t.probe_source(&src).await.expect("probe 1");
    let p2 = t.probe_source(&src).await.expect("probe 2");
    assert_eq!(serde_json::to_value(&p1).unwrap(), serde_json::to_value(&p2).unwrap(), "two probes of one file differ");

    let target = LoudnessTarget::default();
    let a1 = build_plan(&p1, &target, None, &src, &out).args;
    let a2 = build_plan(&p2, &target, None, &src, &out).args;
    assert_eq!(a1, a2, "one probe and two give different encoder arguments");

    // The direction that can break: a different source rate is a different plan
    // (50p and 25p share one chain; 60p is brought down to 50 first).
    let mut p60 = p1.clone();
    p60.video.fps = 60.0;
    assert_ne!(build_plan(&p60,&target, None, &src, &out).args, a1, "the plan ignores the probe");
}

/// P17.38a: the encode with the stage's probe is frame-for-frame the encode
/// that probes for itself; a different probe gives different frames.
#[tokio::test]
async fn transcoding_with_the_stage_probe_is_frame_identical() {
    let Some((ffmpeg, ffprobe)) = toolchain() else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("src.mp4");
    assert!(make_source(&ffmpeg, &src, "25", 3, true).await, "could not build the 25p source");
    let t = Transcoder::new(&ffmpeg, &ffprobe);
    let target = LoudnessTarget::default();

    // (A) the transcoder probes for itself.
    let (mxf_a, _) = t
        .transcode_with_target(1, &src, &dir.path().join("a"), &target, |_| {})
        .await
        .unwrap_or_else(|e| panic!("encode A: {e:#}"));
    // (B) the stage's probe is handed in.
    let p = t.probe_for_transcode(1, &src).await.expect("probe");
    let (mxf_b, _) = t
        .transcode_with_probe(1, &p, &src, &dir.path().join("b"), &target, |_| {})
        .await
        .unwrap_or_else(|e| panic!("encode B: {e:#}"));
    let (fa, fb) = (framemd5(&ffmpeg, &mxf_a).await, framemd5(&ffmpeg, &mxf_b).await);
    assert_eq!(fa, fb, "the encode with the stage's probe differs from the one that probes itself");

    // (C) built-in negative control: the same source read as 25i TFF takes
    // another video branch, and its frames differ.
    let mut interlaced = p.clone();
    interlaced.video.fps = 25.0;
    interlaced.video.scan = ScanType::InterlacedTff;
    let (mxf_c, _) = t
        .transcode_with_probe(1, &interlaced, &src, &dir.path().join("c"), &target, |_| {})
        .await
        .unwrap_or_else(|e| panic!("encode C: {e:#}"));
    assert_ne!(framemd5(&ffmpeg, &mxf_c).await, fa, "framemd5 cannot tell two different encodes apart");
}

/// P18.24: measuring first and encoding later (the stage measures before it
/// takes an encoder) gives frame for frame the encode of the one-call path;
/// the same encode without the measurement does not.
#[tokio::test]
async fn measuring_before_the_encode_gives_the_same_frames() {
    let Some((ffmpeg, ffprobe)) = toolchain() else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("src.mp4");
    assert!(make_source(&ffmpeg, &src, "25", 3, true).await, "could not build the 25p source");
    let t = Transcoder::new(&ffmpeg, &ffprobe);
    let target = LoudnessTarget::default();

    // (A) the one-call path.
    let (mxf_a, _) = t
        .transcode_with_target(1, &src, &dir.path().join("a"), &target, |_| {})
        .await
        .unwrap_or_else(|e| panic!("encode A: {e:#}"));
    // (D) measured first, encoded afterwards.
    let p = t.probe_for_transcode(1, &src).await.expect("probe");
    let measured = t.measure_for_transcode(&p, &src, &target).await.expect("measure");
    assert!(measured.loudness.is_some(), "the sine source was not measured");
    assert!(measured.size_bytes > 0, "the source size was not read");
    let (mxf_d, _) = t
        .transcode_measured(1, &p, &measured, &src, &dir.path().join("d"), &target, |_| {})
        .await
        .unwrap_or_else(|e| panic!("encode D: {e:#}"));
    let fa = framemd5(&ffmpeg, &mxf_a).await;
    assert_eq!(fa, framemd5(&ffmpeg, &mxf_d).await, "measuring before the encode changed the output");

    // (E) built-in negative control: without the measurement the audio is
    // not normalised, and the frames differ.
    let unmeasured = Measured { loudness: None, ..measured };
    let (mxf_e, _) = t
        .transcode_measured(1, &p, &unmeasured, &src, &dir.path().join("e"), &target, |_| {})
        .await
        .unwrap_or_else(|e| panic!("encode E: {e:#}"));
    assert_ne!(framemd5(&ffmpeg, &mxf_e).await, fa, "framemd5 cannot tell a normalised encode from an unnormalised one");
}
