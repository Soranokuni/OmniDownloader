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
use omni_broadcast::transcoder::{build_plan, LoudnessTarget, Transcoder};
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
