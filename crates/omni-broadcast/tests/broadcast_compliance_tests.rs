//! Broadcast compliance contract tests (plan P0.4 / P1.5, defects T-01, D-08).
//!
//! The original version of this file asserted constants against themselves
//! (`let codec = "mpeg2video"; assert_eq!(codec, "mpeg2video");`) — three tests
//! that could not fail, guarding the one part of the system where a mistake
//! goes to air.
//!
//! These drive the real argument builders, `transcoder::build_plan` and
//! `rewrapper::build_args`, across every branch of the P1.5 decision matrix,
//! and assert the output against AGENTS.md section 2.

use std::path::Path;

use omni_broadcast::probe::{length_claim, prove_length, AudioStream, LengthProof, ScanType, SourceProbe, VideoStream};
use omni_broadcast::transcoder::{
    build_plan, build_plan_with_length, build_video_chain, output_frames, parse_loudness_measurement,
    LoudnessMeasurement, LoudnessTarget, TranscodePlan,
};

// ------------------------------------------------------------- test helpers --

fn video(width: u32, height: u32, fps: f64, scan: ScanType) -> VideoStream {
    VideoStream {
        index: 0,
        codec: "h264".into(),
        width,
        height,
        fps,
        scan,
        pix_fmt: Some("yuv420p".into()),
        duration_secs: None,
    }
}

fn audio(channels: u32) -> AudioStream {
    AudioStream {
        index: 1,
        codec: "aac".into(),
        channels,
        channel_layout: None,
        sample_rate: 48_000,
        language: Some("ell".into()),
        is_default: true,
    }
}

fn probe_of(v: VideoStream, a: Option<AudioStream>) -> SourceProbe {
    SourceProbe {
        duration_secs: 92.0,
        size_bytes: 40_000_000,
        video: v,
        audio_stream_count: a.is_some() as usize,
        audio: a,
        container: "mov,mp4,m4a,3gp,3g2,mj2".into(),
        start_secs: Some(0.0),
        first_video_index: Some(0),
    }
}

/// A plan with loudness disabled, so the filter graph stays readable in the
/// assertions that are not about loudness.
fn plan_for(p: &SourceProbe) -> TranscodePlan {
    build_plan(
        p,
        &LoudnessTarget {
            enabled: false,
            ..LoudnessTarget::default()
        },
        None,
        Path::new("C:/temp/jobs/7/source.mp4"),
        Path::new("C:/temp/jobs/7/7_transcode.mxf"),
    )
}

/// Assert `flag` is present and immediately followed by `value`.
///
/// Position matters: `-b:v 50M` and `-b:v` followed by something else produce
/// very different files, and a substring check on the joined command would pass
/// for both.
#[track_caller]
fn assert_flag(args: &[String], flag: &str, value: &str) {
    let idx = args
        .iter()
        .position(|a| a == flag)
        .unwrap_or_else(|| panic!("flag {flag} missing from ffmpeg args: {args:?}"));
    let actual = args
        .get(idx + 1)
        .unwrap_or_else(|| panic!("flag {flag} has no value; args: {args:?}"));
    assert_eq!(
        actual, value,
        "{flag} must be {value} (AGENTS.md section 2), got {actual}"
    );
}

fn filter_graph(args: &[String]) -> &str {
    let i = args
        .iter()
        .position(|a| a == "-filter_complex")
        .expect("-filter_complex present");
    &args[i + 1]
}

fn map_targets(args: &[String]) -> Vec<&str> {
    args.iter()
        .enumerate()
        .filter(|(_, a)| a.as_str() == "-map")
        .filter_map(|(i, _)| args.get(i + 1).map(|s| s.as_str()))
        .collect()
}

// ------------------------------------------------------- video output format --

#[test]
fn video_matches_sony_xdcam_hd422_pal_1080i50() {
    let args = plan_for(&probe_of(video(1920, 1080, 25.0, ScanType::Progressive), Some(audio(2)))).args;

    assert_flag(&args, "-c:v", "mpeg2video");
    // Constant 50 Mbps needs all three, or playout sees a VBR file.
    assert_flag(&args, "-b:v", "50M");
    assert_flag(&args, "-minrate", "50M");
    assert_flag(&args, "-maxrate", "50M");
    assert_flag(&args, "-bufsize", "17825792");
    // 4:2:2 Profile @ Main Level.
    assert_flag(&args, "-profile:v", "0");
    assert_flag(&args, "-level:v", "2");
    assert_flag(&args, "-pix_fmt", "yuv422p");
    // Long GOP 12 with 2 B-frames.
    assert_flag(&args, "-g", "12");
    assert_flag(&args, "-bf", "2");
    // Interlaced, top field first. -top 1 without +ildct+ilme yields a
    // progressive file that merely claims to be TFF.
    assert_flag(&args, "-flags", "+ildct+ilme");
    assert_flag(&args, "-field_order", "tt");
    // FFmpeg 9 rejects the whole command if the removed `-top` is present.
    assert!(!args.iter().any(|a| a == "-top"), "-top is gone in FFmpeg 9: {args:?}");
    assert_flag(&args, "-intra_dc_precision", "2");
    assert!(!args.iter().any(|a| a == "-dc"), "-dc is deprecated; use -intra_dc_precision: {args:?}");
    assert_flag(&args, "-r", "25");
    assert_flag(&args, "-aspect", "16:9");
    // Rec.709, legal range.
    assert_flag(&args, "-color_primaries", "bt709");
    assert_flag(&args, "-color_trc", "bt709");
    assert_flag(&args, "-colorspace", "bt709");
    assert_flag(&args, "-color_range", "tv");
}

/// P14.9: the flags above do not label the frames, so the encoder wrote
/// primaries and transfer as unspecified. Every branch must end with the
/// label, after all pixel work, and the label must not set the matrix or
/// range: that would skip FFmpeg's conversion to BT.709 and change the picture.
#[test]
fn every_branch_labels_its_frames_rec709_after_the_pixel_work() {
    for scan in [ScanType::Progressive, ScanType::InterlacedTff, ScanType::InterlacedBff, ScanType::Unknown] {
        for fps in [25.0, 29.97, 50.0, 59.94] {
            let p = plan_for(&probe_of(video(1280, 720, fps, scan), Some(audio(2))));
            let graph = filter_graph(&p.args);
            let video_part = graph.split(';').next().unwrap();
            assert!(
                video_part.ends_with(",setparams=color_primaries=bt709:color_trc=bt709[v]"),
                "branch {} does not end labelled Rec.709: {video_part}",
                p.video_branch
            );
            assert_eq!(video_part.matches("setparams").count(), 1, "{video_part}");
            assert!(!video_part.contains("colorspace="), "the matrix must stay FFmpeg's conversion: {video_part}");
            assert!(!video_part.contains("range="), "the range must stay FFmpeg's conversion: {video_part}");
        }
    }
}

#[test]
fn output_frame_rate_is_exactly_25_for_every_source_rate() {
    // 1080i50 PAL playout fed 29.97 or 50p is the most damaging mistake this
    // pipeline could make, so check every source rate, not just the easy one.
    for (fps, scan) in [
        (25.0, ScanType::Progressive),
        (30.0, ScanType::Progressive),
        (50.0, ScanType::Progressive),
        (59.94, ScanType::Progressive),
        (25.0, ScanType::InterlacedTff),
        (25.0, ScanType::InterlacedBff),
        (29.97, ScanType::InterlacedTff),
        (23.976, ScanType::Progressive),
    ] {
        let args = plan_for(&probe_of(video(1920, 1080, fps, scan), Some(audio(2)))).args;
        assert_flag(&args, "-r", "25");
        for forbidden in ["29.97", "30000/1001", "30", "50", "59.94", "60", "23.976"] {
            let i = args.iter().position(|a| a == "-r").unwrap();
            assert_ne!(
                args[i + 1], forbidden,
                "source {fps} fps {scan:?} produced output rate {forbidden}"
            );
        }
    }
}

#[test]
fn scaling_pillarboxes_to_1920x1080_without_stretching() {
    // A vertical phone clip must be pillarboxed, not stretched across the frame.
    let args = plan_for(&probe_of(video(1080, 1920, 30.0, ScanType::Progressive), Some(audio(2)))).args;
    let chain = filter_graph(&args);

    assert!(
        chain.contains("scale=1920:1080:force_original_aspect_ratio=decrease"),
        "scale must preserve aspect ratio: {chain}"
    );
    assert!(
        chain.contains("pad=1920:1080:(ow-iw)/2:(oh-ih)/2:black"),
        "output must be padded to the full raster with black: {chain}"
    );
    assert!(chain.contains("format=yuv422p"), "chain must reach 4:2:2: {chain}");
}

// ----------------------------------------- the D-08 decision matrix itself --

#[test]
fn a_progressive_source_is_doubled_to_50_before_it_is_interlaced() {
    // Defect D-08, and the case that matters most: almost all web video is 25p
    // or 30p. `tinterlace=interleave_top` weaves two input frames into one, so
    // fed at the source rate it *halves* the frame rate -- a 25p source became
    // 12.5 fps that `-r 25` then duplicated back up, visible as judder on every
    // pan. It is only correct fed 50 progressive frames per second.
    for fps in [23.976, 25.0, 30.0, 50.0, 60.0] {
        let plan = plan_for(&probe_of(
            video(1920, 1080, fps, ScanType::Progressive),
            Some(audio(2)),
        ));
        let chain = filter_graph(&plan.args);

        assert_eq!(plan.video_branch, "progressive_to_25i", "source {fps} fps");
        assert!(
            chain.contains("fps=50"),
            "a {fps} fps progressive source must be taken to 50 fps before \
             tinterlace, or the output rate is halved (D-08): {chain}"
        );

        let fps_at = chain.find("fps=50").expect("fps=50 present");
        let weave_at = chain.find("tinterlace").expect("tinterlace present");
        assert!(
            fps_at < weave_at,
            "fps=50 must come *before* tinterlace, otherwise the rate is halved \
             first and doubled after: {chain}"
        );
    }
}

#[test]
fn frames_are_scaled_at_the_lower_of_the_source_rate_and_50() {
    // P1.12: scaling after `fps=50` scaled every 25p frame twice. Scale,
    // pad and format are per-frame and `fps` only picks frames, so moving
    // the scaler is invisible in the output (framemd5-identical) and halves
    // its work for the commonest web source.
    for fps in [23.976, 25.0, 30.0, 50.0] {
        let (chain, _) = build_video_chain(&video(1280, 720, fps, ScanType::Progressive));
        assert!(
            chain.find("scale=") < chain.find("fps=50"),
            "a {fps} fps source must be scaled before it is doubled to 50: {chain}"
        );
    }
    let (chain, _) = build_video_chain(&video(1920, 1080, 60.0, ScanType::Progressive));
    assert!(chain.find("fps=50") < chain.find("scale="), "a 60p source comes down to 50 first: {chain}");
}

#[test]
fn an_interlaced_25_tff_source_passes_its_fields_through_untouched() {
    // This is already the target scan. Deinterlacing and re-interlacing costs a
    // generation of vertical detail, and re-weaving already-woven fields tears
    // them -- which is what the old unconditional tinterlace did.
    let plan = plan_for(&probe_of(
        video(1920, 1080, 25.0, ScanType::InterlacedTff),
        Some(audio(2)),
    ));
    let chain = filter_graph(&plan.args);

    assert_eq!(plan.video_branch, "interlaced_tff_25_passthrough");
    assert!(
        !chain.contains("tinterlace"),
        "an interlaced 25 TFF source must not be interlaced again: {chain}"
    );
    assert!(
        !chain.contains("yadif"),
        "an interlaced 25 TFF source must not be deinterlaced: {chain}"
    );
    assert!(chain.contains("setfield=tff"), "field order must be asserted: {chain}");
    assert!(
        chain.contains("interl=1"),
        "the scaler must treat fields separately or it blends them: {chain}"
    );
}

#[test]
fn a_bottom_field_first_source_has_its_field_order_corrected() {
    // BFF delivered as TFF plays with the fields swapped: motion judders
    // backwards and forwards every frame. Very visible, easy to miss on a
    // progressive monitor.
    let plan = plan_for(&probe_of(
        video(1920, 1080, 25.0, ScanType::InterlacedBff),
        Some(audio(2)),
    ));
    let chain = filter_graph(&plan.args);

    assert_eq!(plan.video_branch, "interlaced_bff_25_reorder");
    assert!(
        chain.contains("yadif=mode=send_field:parity=bff"),
        "BFF must be separated at field rate to reorder: {chain}"
    );
    assert!(chain.contains("fps=50"), "{chain}");
    assert!(
        chain.contains("tinterlace=mode=interleave_top"),
        "fields must be rewoven top-first: {chain}"
    );
}

#[test]
fn interlaced_ntsc_rates_are_rate_converted_through_a_progressive_intermediate() {
    for fps in [29.97, 30.0] {
        let plan = plan_for(&probe_of(
            video(1920, 1080, fps, ScanType::InterlacedTff),
            Some(audio(2)),
        ));
        let chain = filter_graph(&plan.args);
        assert_eq!(plan.video_branch, "interlaced_rate_convert", "{fps} fps");
        assert!(chain.contains("yadif=mode=send_field"), "{chain}");
        assert!(chain.contains("fps=50"), "{chain}");
        assert!(chain.contains("tinterlace=mode=interleave_top"), "{chain}");
    }
}

#[test]
fn an_unknown_scan_type_is_treated_as_progressive() {
    // ffprobe reports `unknown` for most web MP4s. Treating those as interlaced
    // would tear every frame; treating them as progressive is right in the
    // overwhelming majority and harmless in the rest.
    let plan = plan_for(&probe_of(
        video(1280, 720, 25.0, ScanType::Unknown),
        Some(audio(2)),
    ));
    assert_eq!(plan.video_branch, "progressive_to_25i");
    assert!(filter_graph(&plan.args).contains("fps=50"));
}

#[test]
fn every_branch_still_ends_at_the_full_raster_in_4_2_2() {
    // Whatever route a source takes, the output geometry is not negotiable.
    for scan in [
        ScanType::Progressive,
        ScanType::InterlacedTff,
        ScanType::InterlacedBff,
        ScanType::Unknown,
    ] {
        for fps in [25.0, 29.97, 50.0] {
            let (chain, branch) = build_video_chain(&video(640, 360, fps, scan));
            assert!(
                chain.contains("scale=1920:1080:force_original_aspect_ratio=decrease"),
                "branch {branch} does not scale to the full raster: {chain}"
            );
            assert!(
                chain.contains("pad=1920:1080"),
                "branch {branch} does not pad: {chain}"
            );
            let format_at = chain.find("format=yuv422p");
            assert!(format_at.is_some(), "branch {branch} does not reach 4:2:2: {chain}");
            if let Some(weave_at) = chain.find("tinterlace") {
                assert!(format_at < Some(weave_at), "branch {branch} weaves before reaching 4:2:2: {chain}");
            }
        }
    }
}

// ------------------------------------------------------------ EBU R48 audio --

#[test]
fn audio_is_always_exactly_eight_discrete_mono_streams() {
    // Dalet rejects a 2-channel interleaved stream, and 7 or 9 streams put
    // programme audio on the wrong fader. Every branch must produce 8.
    for channels in [None, Some(1), Some(2), Some(6), Some(8)] {
        let plan = plan_for(&probe_of(
            video(1920, 1080, 25.0, ScanType::Progressive),
            channels.map(audio),
        ));

        let maps = map_targets(&plan.args);
        let video_maps = maps.iter().filter(|m| m.starts_with("[v]")).count();
        let audio_maps = maps.len() - video_maps;

        assert_eq!(video_maps, 1, "exactly one video stream, got {maps:?}");
        assert_eq!(
            audio_maps, 8,
            "exactly 8 discrete audio streams required for {channels:?} source channels, \
             got {audio_maps} ({maps:?})"
        );

        assert_flag(&plan.args, "-c:a", "pcm_s24le");
        assert_flag(&plan.args, "-ar", "48000");
    }
}

#[test]
fn programme_audio_lands_on_channels_one_and_two() {
    // Ch1 = programme left, Ch2 = programme right, 3-8 silence. If the order
    // inverts, the pads land on 1/2 and the clip is silent on air.
    for channels in [1, 2, 6] {
        let plan = plan_for(&probe_of(
            video(1920, 1080, 25.0, ScanType::Progressive),
            Some(audio(channels)),
        ));
        let maps = map_targets(&plan.args);
        assert_eq!(
            &maps[..3],
            &["[v]", "[al]", "[ar]"],
            "{channels}-channel source: video then programme L/R must come first, got {maps:?}"
        );
        assert!(
            maps[3..].iter().all(|m| *m == "1:a"),
            "{channels}-channel source: channels 3-8 must be silence, got {maps:?}"
        );
    }
}

#[test]
fn a_source_with_no_audio_gets_eight_silent_channels_and_says_so() {
    let plan = plan_for(&probe_of(
        video(1920, 1080, 25.0, ScanType::Progressive),
        None,
    ));
    let maps = map_targets(&plan.args);
    assert_eq!(maps[0], "[v]");
    assert!(maps[1..].iter().all(|m| *m == "1:a"), "{maps:?}");
    assert_eq!(plan.branch, "no_audio");
    // The operator must be able to see why the clip is silent.
    assert!(
        plan.note.contains("no audio stream"),
        "the plan does not record that the source was silent: {}",
        plan.note
    );
}

#[test]
fn a_five_point_one_source_keeps_its_centre_channel() {
    // Defect D-09. The old chain took channels 0 and 1 of a 5.1 source, which
    // are front left and front right -- the centre channel, where the dialogue
    // of a news package lives, was dropped entirely.
    let plan = plan_for(&probe_of(
        video(1920, 1080, 25.0, ScanType::Progressive),
        Some(audio(6)),
    ));
    let chain = filter_graph(&plan.args);

    assert_eq!(plan.branch, "multichannel_bs775");
    assert!(
        chain.contains("FL=FC+") && chain.contains("FR=FC+"),
        "a 5.1 downmix must fold the centre channel into both programme \
         channels or the dialogue is lost: {chain}"
    );
}

#[test]
fn a_mono_source_is_duplicated_to_both_programme_channels() {
    let plan = plan_for(&probe_of(
        video(1920, 1080, 25.0, ScanType::Progressive),
        Some(audio(1)),
    ));
    let chain = filter_graph(&plan.args);
    assert_eq!(plan.branch, "mono");
    assert!(
        chain.contains("pan=stereo|c0=c0|c1=c0"),
        "a mono source must feed both programme channels, not just the left: {chain}"
    );
}

#[test]
fn the_selected_audio_stream_is_the_one_the_probe_chose() {
    // The probe picks the Greek/default track; the plan must actually map that
    // stream index rather than blindly taking 0:a:0 as the old code did.
    let mut a = audio(2);
    a.index = 3;
    let plan = plan_for(&probe_of(
        video(1920, 1080, 25.0, ScanType::Progressive),
        Some(a),
    ));
    assert!(
        filter_graph(&plan.args).contains("[0:3]"),
        "the plan ignored the probe's audio stream selection: {}",
        filter_graph(&plan.args)
    );
}

// ------------------------------------------------------------ EBU R128 loudness --

#[test]
fn two_pass_loudness_uses_the_measured_values() {
    let p = probe_of(video(1920, 1080, 25.0, ScanType::Progressive), Some(audio(2)));
    let measured = LoudnessMeasurement {
        input_i: -18.42,
        input_lra: 9.10,
        input_tp: -0.55,
        input_thresh: -28.90,
        target_offset: -0.30,
    };
    let plan = build_plan(
        &p,
        &LoudnessTarget::default(),
        Some(&measured),
        Path::new("src.mp4"),
        Path::new("out.mxf"),
    );
    let chain = filter_graph(&plan.args);

    assert!(chain.contains("loudnorm=I=-23"), "{chain}");
    assert!(chain.contains("TP=-1"), "{chain}");
    assert!(chain.contains("measured_I=-18.42"), "{chain}");
    assert!(chain.contains("measured_TP=-0.55"), "{chain}");
    assert!(
        chain.contains("linear=true"),
        "two-pass must correct linearly; dynamic mode pumps on speech: {chain}"
    );
}

/// No usable measurement → no normalisation, said plainly in the note.
///
/// The old fallback was single-pass dynamic loudnorm. Its 3 s lookahead holds
/// audio back past the end of the video, and `-shortest` (required by the pad
/// channels) then cut the programme short — or, for a clip under 3 s, left no
/// audio at all and ffmpeg failed writing the MXF. Dynamic mode must never
/// appear in the graph.
#[test]
fn an_unusable_measurement_skips_normalisation_instead_of_going_dynamic() {
    let p = probe_of(video(1920, 1080, 25.0, ScanType::Progressive), Some(audio(2)));
    let plan = build_plan(
        &p,
        &LoudnessTarget::default(),
        None,
        Path::new("src.mp4"),
        Path::new("out.mxf"),
    );
    let chain = filter_graph(&plan.args);
    assert!(
        !chain.contains("loudnorm"),
        "without a measurement there must be no loudnorm (dynamic mode truncates): {chain}"
    );
    assert!(plan.note.contains("R128 skipped"), "{}", plan.note);
    // The programme audio is still there, still eight mono tracks.
    assert!(chain.contains("[al]") && chain.contains("[ar]"), "{chain}");
}

/// A short clip measures LRA 0.00. Passed through as-is, loudnorm reads it as
/// "not supplied" and silently switches the linear pass to dynamic mode,
/// which truncated the programme (and produced no file under 3 s).
#[test]
fn a_zero_loudness_range_is_never_passed_to_the_linear_pass() {
    let p = probe_of(video(1920, 1080, 25.0, ScanType::Progressive), Some(audio(2)));
    let short_clip = LoudnessMeasurement {
        input_i: -21.05,
        input_lra: 0.0,
        input_tp: -16.60,
        input_thresh: -31.05,
        target_offset: 0.05,
    };
    let plan = build_plan(&p, &LoudnessTarget::default(), Some(&short_clip), Path::new("src.mp4"), Path::new("out.mxf"));
    let chain = filter_graph(&plan.args);
    assert!(chain.contains("measured_LRA=0.01"), "{chain}");
    assert!(!chain.contains("measured_LRA=0.00"), "{chain}");
    assert!(chain.contains("measured_I=-21.05") && chain.contains("linear=true"), "{chain}");
}

/// Station policy: when reaching -23 LUFS would lift true peak over -1 dBTP,
/// the ceiling wins. A plain linear gain, no limiter -- and no loudnorm, which
/// would switch itself to dynamic mode here and truncate the programme.
#[test]
fn clipped_audio_is_gained_to_the_peak_ceiling_and_lands_under_target() {
    let p = probe_of(video(1920, 1080, 25.0, ScanType::Progressive), Some(audio(2)));
    // Quiet programme, peaks near full scale: +7 dB to target would put
    // peaks at +4 dBTP.
    let clipped = LoudnessMeasurement {
        input_i: -30.0,
        input_lra: 4.0,
        input_tp: -3.0,
        input_thresh: -40.0,
        target_offset: 0.0,
    };
    let plan = build_plan(&p, &LoudnessTarget::default(), Some(&clipped), Path::new("src.mp4"), Path::new("out.mxf"));
    let chain = filter_graph(&plan.args);
    assert!(chain.contains("volume=2.00dB"), "{chain}");
    assert!(!chain.contains("loudnorm"), "loudnorm would go dynamic and truncate: {chain}");
    assert!(plan.note.contains("peak-limited"), "{}", plan.note);
    assert!(plan.note.contains("-28.0 LUFS"), "{}", plan.note);

    // A hot clip needing *less* level is never limited: cutting gain lowers
    // the peaks too.
    let hot = LoudnessMeasurement { input_i: -12.0, input_tp: 0.5, ..clipped };
    let plan = build_plan(&p, &LoudnessTarget::default(), Some(&hot), Path::new("src.mp4"), Path::new("out.mxf"));
    assert!(filter_graph(&plan.args).contains("linear=true"), "{}", filter_graph(&plan.args));
}

#[test]
fn the_peak_decision_errs_on_the_safe_side_of_the_ceiling() {
    use omni_broadcast::transcoder::peak_limited_gain;
    let t = LoudnessTarget::default();
    let m = |i: f64, tp: f64| LoudnessMeasurement {
        input_i: i,
        input_lra: 3.0,
        input_tp: tp,
        input_thresh: i - 10.0,
        target_offset: 0.0,
    };
    // Comfortably under: two-pass loudnorm as before.
    assert_eq!(peak_limited_gain(&m(-20.0, -10.0), &t), None);
    // 0.05 dB under the ceiling: too close to trust loudnorm's own rounding,
    // but the target still fits, so the gain is the full correction.
    let (g, landed) = peak_limited_gain(&m(-20.0, 1.95), &t).unwrap();
    assert!((g - -3.0).abs() < 1e-9 && (landed - -23.0).abs() < 1e-9, "{g} {landed}");
    // Over: peaks go exactly to the ceiling and loudness lands under target.
    let (g, landed) = peak_limited_gain(&m(-22.75, 0.18), &t).unwrap();
    assert!((g - -1.18).abs() < 1e-9, "{g}");
    assert!(landed < -23.0, "{landed}");
}

/// A clip whose loudness range is wider than the 7 LU target: loudnorm
/// refuses linear mode when measured_LRA > LRA and silently goes dynamic,
/// which cut a real 163 s X clip (LRA 7.10) short by 2.8 s.
#[test]
fn a_wide_loudness_range_keeps_the_linear_pass_linear() {
    use omni_broadcast::transcoder::linear_lra_ceiling;
    let p = probe_of(video(1920, 1080, 25.0, ScanType::Progressive), Some(audio(2)));
    let wide = LoudnessMeasurement {
        input_i: -24.97,
        input_lra: 7.10,
        input_tp: -4.09,
        input_thresh: -36.06,
        target_offset: 0.20,
    };
    assert_eq!(linear_lra_ceiling(&wide, &LoudnessTarget::default()), 7.2);
    let plan = build_plan(&p, &LoudnessTarget::default(), Some(&wide), Path::new("src.mp4"), Path::new("out.mxf"));
    let chain = filter_graph(&plan.args);
    assert!(chain.contains("LRA=7.2:") && chain.contains("measured_LRA=7.10"), "{chain}");
    assert!(chain.contains("linear=true") && chain.contains("I=-23"), "{chain}");
    assert!(plan.note.contains("not compressed"), "{}", plan.note);

    // A normal range keeps the house target untouched.
    let normal = LoudnessMeasurement { input_lra: 4.0, ..wide };
    assert_eq!(linear_lra_ceiling(&normal, &LoudnessTarget::default()), 7.0);

    // Beyond loudnorm's LRA limit: a plain gain, never loudnorm.
    let extreme = LoudnessMeasurement { input_lra: 60.0, ..wide };
    let plan = build_plan(&p, &LoudnessTarget::default(), Some(&extreme), Path::new("src.mp4"), Path::new("out.mxf"));
    let chain = filter_graph(&plan.args);
    assert!(!chain.contains("loudnorm") && chain.contains("volume=1.97dB"), "{chain}");
}

#[test]
fn a_cut_short_transcode_is_named_as_such() {
    use omni_broadcast::transcoder::truncation;
    assert!(truncation(163.54, 160.68).unwrap().contains("cut short"));
    assert!(truncation(163.54, 163.48).is_none(), "frame rounding is not truncation");
    assert!(truncation(10.0, 9.2).is_none(), "within 1 s");
    assert!(truncation(10.0, 8.5).is_some());
    // Long programmes scale: 0.5 % of an hour is 18 s.
    assert!(truncation(3600.0, 3590.0).is_none());
    assert!(truncation(3600.0, 3570.0).is_some());
    assert!(truncation(0.3, 0.0).is_none(), "too short to judge");
}

#[test]
fn a_measurement_at_the_silence_floor_is_unusable() {
    // Near-silence gates nothing: loudnorm reports input_thresh -70 and would
    // silently switch a linear pass to dynamic mode.
    let stderr = r#"{ "input_i" : "-68.20", "input_tp" : "-60.00", "input_lra" : "0.00",
                      "input_thresh" : "-70.00", "target_offset" : "0.00" }"#;
    assert!(parse_loudness_measurement(stderr).is_none());
}

#[test]
fn loudness_can_be_switched_off_for_a_station_that_normalises_downstream() {
    let p = probe_of(video(1920, 1080, 25.0, ScanType::Progressive), Some(audio(2)));
    let chain_args = plan_for(&p).args;
    assert!(
        !filter_graph(&chain_args).contains("loudnorm"),
        "audio.loudnorm_enabled=false must not normalise: {}",
        filter_graph(&chain_args)
    );
}

#[test]
fn loudnorm_measurement_json_is_parsed_out_of_ffmpeg_stderr() {
    // ffmpeg prints the object after its usual banner and progress noise.
    let stderr = r#"
frame= 1234 fps=250 q=-1.0 size=N/A time=00:00:49.36 bitrate=N/A speed=9.99x
[Parsed_loudnorm_2 @ 000001]
{
	"input_i" : "-18.42",
	"input_tp" : "-0.55",
	"input_lra" : "9.10",
	"input_thresh" : "-28.90",
	"output_i" : "-23.01",
	"target_offset" : "-0.30"
}
"#;
    let m = parse_loudness_measurement(stderr).expect("measurement must parse");
    assert_eq!(m.input_i, -18.42);
    assert_eq!(m.input_tp, -0.55);
    assert_eq!(m.input_lra, 9.10);
    assert_eq!(m.input_thresh, -28.90);
    assert_eq!(m.target_offset, -0.30);
}

#[test]
fn digital_silence_does_not_produce_an_infinite_measurement() {
    // loudnorm reports "-inf" for a silent track. Feeding that into pass two
    // yields an ffmpeg error mid-transcode; skipping normalisation does not.
    let stderr = r#"{ "input_i" : "-inf", "input_tp" : "-inf", "input_lra" : "0.00",
                      "input_thresh" : "-inf", "target_offset" : "0.00" }"#;
    assert!(
        parse_loudness_measurement(stderr).is_none(),
        "an -inf measurement must be rejected, not passed to the second pass"
    );
}

// ------------------------------------------------- output length (P18.21) --

/// The whole argument list of the plan before P18.21, for a 1080 25p stereo
/// source with loudness off. A source whose length is not proven must still
/// get it, byte for byte, so every safety net sees what it always saw.
fn pre_p18_21_plan() -> Vec<String> {
    [
        "-y", "-nostdin", "-hide_banner", "-threads", "0",
        "-format_whitelist", omni_broadcast::probe::SOURCE_DEMUXERS, "-protocol_whitelist", "file",
        "-i", "C:/temp/jobs/7/source.mp4",
        "-f", "lavfi", "-i", "anullsrc=r=48000:cl=mono",
        "-filter_complex",
        "[0:v:0]scale=1920:1080:force_original_aspect_ratio=decrease:interl=0:flags=bicubic,\
         pad=1920:1080:(ow-iw)/2:(oh-ih)/2:black,format=yuv422p,fps=50,tinterlace=mode=interleave_top:flags=vlpf,\
         setparams=color_primaries=bt709:color_trc=bt709[v];\
         [0:1]pan=stereo|c0=c0|c1=c1,aresample=48000:async=1:first_pts=0,asplit=2[a1][a2];\
         [a1]pan=mono|c0=c0[al];[a2]pan=mono|c0=c1[ar]",
        "-map", "[v]", "-map", "[al]", "-map", "[ar]",
        "-map", "1:a", "-map", "1:a", "-map", "1:a", "-map", "1:a", "-map", "1:a", "-map", "1:a",
        "-c:v", "mpeg2video", "-b:v", "50M", "-minrate", "50M", "-maxrate", "50M", "-bufsize", "17825792",
        "-profile:v", "0", "-level:v", "2", "-pix_fmt", "yuv422p", "-g", "12", "-bf", "2",
        "-flags", "+ildct+ilme", "-trellis", "0", "-intra_dc_precision", "2", "-field_order", "tt",
        "-r", "25", "-aspect", "16:9", "-color_primaries", "bt709", "-color_trc", "bt709",
        "-colorspace", "bt709", "-color_range", "tv", "-c:a", "pcm_s24le", "-ar", "48000",
        "-shortest", "-progress", "pipe:1", "-nostats", "C:/temp/jobs/7/7_transcode.mxf",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect()
}

/// The plan with a checked length (P18.21), loudness as given.
fn plan_with(p: &SourceProbe, length: &LengthProof, loudness: Option<&LoudnessMeasurement>) -> TranscodePlan {
    let target = match loudness {
        Some(_) => LoudnessTarget::default(),
        None => LoudnessTarget { enabled: false, ..LoudnessTarget::default() },
    };
    build_plan_with_length(
        p,
        &target,
        loudness,
        length,
        Path::new("C:/temp/jobs/7/source.mp4"),
        Path::new("C:/temp/jobs/7/7_transcode.mxf"),
    )
}

fn not_proven(why: &str) -> LengthProof {
    LengthProof::NotProven(why.into())
}

/// P18.21 I5: a length not checked, or not proven for any reason, builds
/// exactly the old plan: `-shortest`, no `tpad`, no `apad`, no `-t`.
#[test]
fn an_unproven_length_keeps_the_old_plan_byte_for_byte() {
    let expected = pre_p18_21_plan();
    let p = probe_of(video(1920, 1080, 25.0, ScanType::Progressive), Some(audio(2)));
    assert_eq!(plan_for(&p).args, expected, "build_plan: length not checked");
    for why in ["the header gives no usable length (NaN)", "a 196.019 s gap in the picture", "the picture lasts 5.000 s, the header says 10.000 s", "the packet scan timed out", ""] {
        assert_eq!(plan_with(&p, &not_proven(why), None).args, expected, "{why}");
    }
    let note = plan_with(&p, &not_proven("the packet scan timed out"), None).note;
    assert!(note.ends_with("; length not proven (the packet scan timed out), end set by -shortest"), "{note}");
}

/// A two-pass R128 measurement, so the linear loudnorm string is in the graph.
fn two_pass() -> LoudnessMeasurement {
    LoudnessMeasurement { input_i: -18.42, input_lra: 4.0, input_tp: -6.0, input_thresh: -28.9, target_offset: -0.3 }
}

const HOLD: &str = ",setparams=color_primaries=bt709:color_trc=bt709,tpad=stop_mode=clone:stop_duration=0.08[v]";

/// The end of a proven-length output: `-t` once, then `-shortest` as the
/// backstop, both output options before the output path.
#[track_caller]
fn assert_ends_at(args: &[String], t: &str) {
    assert_flag(args, "-t", t);
    assert_flag(args, t, "-shortest");
    assert_eq!(args.iter().filter(|a| *a == "-t").count(), 1, "{args:?}");
    assert_eq!(args.iter().filter(|a| *a == "-shortest").count(), 1, "{args:?}");
    let t_at = args.iter().position(|a| a == "-t").unwrap();
    assert!(t_at > args.iter().rposition(|a| a == "-i").unwrap(), "{args:?}");
    assert_eq!(args.last().map(String::as_str), Some("C:/temp/jobs/7/7_transcode.mxf"));
}

/// P18.21 I3, I4: with a proven length the plan is the old one byte for byte
/// except for three changes: the picture is held for at most two frames
/// after the colour labels, the programme audio is padded after the audio
/// chain, and `-t N/25` comes before the `-shortest` that stays. Job #186's
/// shape: 30 fps picture of 65.633 s (1969 frames), audio 56 ms longer.
#[test]
fn a_proven_length_changes_exactly_three_arguments() {
    let p = probe_of(video(1920, 1080, 25.0, ScanType::Progressive), Some(audio(2)));
    let mut expected = pre_p18_21_plan();
    let g = expected.iter().position(|a| a == "-filter_complex").unwrap() + 1;
    expected[g] = expected[g]
        .replace("color_trc=bt709[v]", "color_trc=bt709,tpad=stop_mode=clone:stop_duration=0.08[v]")
        .replace("first_pts=0,asplit=2", "first_pts=0,apad,asplit=2");
    let s = expected.iter().position(|a| a == "-shortest").unwrap();
    expected.splice(s..s, ["-t".to_string(), "65.64".to_string()]);
    let plan = plan_with(&p, &LengthProof::Proven(1969.0 / 30.0), None);
    assert_eq!(plan.args, expected);
    assert!(plan.note.ends_with("; length 1641 frames (65.633 s, proven)"), "{}", plan.note);
}

/// P18.21: the programme audio is padded AFTER the linear loudnorm, so the
/// measured pass is unchanged (I1), and every output stream ends on one frame.
#[test]
fn every_stream_ends_on_the_same_frame_with_audio() {
    let p = probe_of(video(720, 1280, 29.97, ScanType::Progressive), Some(audio(2)));
    let plan = plan_with(&p, &LengthProof::Proven(223.0 * 1001.0 / 30000.0), Some(&two_pass()));
    let graph = filter_graph(&plan.args);
    assert!(graph.contains(":linear=true,apad,asplit=2[a1][a2]"), "apad must follow loudnorm: {graph}");
    assert_eq!(graph.matches("apad").count(), 1, "{graph}");
    assert!(graph.find("loudnorm") < graph.find("apad"), "{graph}");
    let video_part = graph.split(';').next().unwrap();
    assert!(video_part.ends_with(HOLD), "{video_part}");
    assert_eq!(graph.matches("tpad").count(), 1, "{graph}");
    assert_eq!(map_targets(&plan.args).iter().filter(|m| **m == "1:a").count(), 6);
    assert_ends_at(&plan.args, "7.44");
    // The same with the loudness the old plan had: nothing else moves.
    let old = build_plan(&p, &LoudnessTarget::default(), Some(&two_pass()), Path::new("C:/temp/jobs/7/source.mp4"), Path::new("C:/temp/jobs/7/7_transcode.mxf"));
    assert_eq!(filter_graph(&old.args).replace(",asplit", ",apad,asplit").replace("bt709[v]", "bt709,tpad=stop_mode=clone:stop_duration=0.08[v]"), graph);
}

/// Mono and 5.1 share the chain after the downmix, so both are padded too,
/// with and without loudness.
#[test]
fn mono_and_five_point_one_are_padded_after_their_downmix() {
    for (channels, down) in [(1, "pan=stereo|c0=c0|c1=c0"), (6, "pan=stereo|FL=FC+0.30FL+0.30BL|FR=FC+0.30FR+0.30BR")] {
        let p = probe_of(video(1920, 1080, 25.0, ScanType::Progressive), Some(audio(channels)));
        let six = LengthProof::Proven(6.0);
        for plan in [plan_with(&p, &six, Some(&two_pass())), plan_with(&p, &six, None)] {
            let graph = filter_graph(&plan.args);
            let d = graph.find(down).unwrap_or_else(|| panic!("{channels} ch: {graph}"));
            let pad = graph.find(",apad,asplit=2").unwrap_or_else(|| panic!("{channels} ch: {graph}"));
            assert!(d < pad, "{channels} ch: {graph}");
            if let Some(l) = graph.find("loudnorm") {
                assert!(l < pad, "{channels} ch: {graph}");
            }
            assert!(graph.split(';').next().unwrap().ends_with(HOLD), "{graph}");
            assert_ends_at(&plan.args, "6.00");
        }
    }
}

/// No audio: the picture is held and `-t` ends the eight silent tracks.
#[test]
fn no_audio_is_held_and_ended_by_t() {
    let p = probe_of(video(1920, 1080, 25.0, ScanType::Progressive), None);
    let plan = plan_with(&p, &LengthProof::Proven(9.96), None);
    let graph = filter_graph(&plan.args);
    assert!(graph.ends_with(HOLD), "{graph}");
    assert!(!graph.contains("apad"), "{graph}");
    let maps = map_targets(&plan.args);
    assert_eq!(maps, ["[v]", "1:a", "1:a", "1:a", "1:a", "1:a", "1:a", "1:a", "1:a"]);
    assert_ends_at(&plan.args, "9.96");
    assert!(plan.note.contains("eight silent channels; length 249 frames"), "{}", plan.note);
}

/// (c) N is the nearest 25 fps frame to the proven length, at least one.
#[test]
fn output_frames_round_to_the_nearest_frame() {
    use omni_broadcast::transcoder::{output_frames, output_length_arg};
    assert_eq!(output_frames(1969.0 / 30.0), 1641); // job #186: 1640.83
    assert_eq!(output_length_arg(1641), "65.64");
    assert_eq!(output_frames(9.9667), 249);
    assert_eq!(output_frames(7.433), 186); // 185.825
    assert_eq!(output_frames(223.0 * 1001.0 / 30000.0), 186); // 186.019
    assert_eq!(output_frames(7.4), 185);
    assert_eq!(output_frames((186.5 + 1e-6) / 25.0), 187);
    assert_eq!(output_frames((186.5 - 1e-6) / 25.0), 186);
    assert_eq!(output_frames(0.04), 1);
    assert_eq!(output_frames(0.01), 1, "under one frame is one frame");
    assert_eq!(output_length_arg(1), "0.04");
}

/// (c) `-t` states N/25 exactly with two decimals: N/25 s is a multiple of
/// 0.04 s, checked here against integer arithmetic for N = 1..=2000 and a
/// three-hour programme.
#[test]
fn the_t_value_is_exactly_n_frames() {
    use omni_broadcast::transcoder::output_length_arg;
    for n in (1u64..=2000).chain([269_999, 270_000, 270_001]) {
        let centis = n * 4;
        assert_eq!(output_length_arg(n), format!("{}.{:02}", centis / 100, centis % 100), "N = {n}");
    }
}

// ------------------------------------------- proving the length (P18.21) --

/// A packet scan as ffprobe prints it: `pts,duration` per line, `n` frames
/// at `fps` from `start`.
fn scan(start: f64, n: usize, fps: f64) -> String {
    (0..n).map(|i| format!("{:.6},{:.6}\n", start + i as f64 / fps, 1.0 / fps)).collect()
}

fn claimed(fps: f64, stream: Option<f64>, format: f64) -> SourceProbe {
    let mut p = probe_of(video(720, 1280, fps, ScanType::Progressive), Some(audio(2)));
    p.video.duration_secs = stream;
    p.duration_secs = format;
    p
}

#[track_caller]
fn assert_not_proven(proof: LengthProof, needle: &str) {
    match proof {
        LengthProof::NotProven(why) => assert!(why.contains(needle), "{why:?} does not say {needle:?}"),
        LengthProof::Proven(s) => panic!("proven at {s} s; expected not proven ({needle})"),
    }
}

/// A file whose pictures run, without a gap, to within one frame of what
/// its header says is proven, at its real length. Decode order (B frames)
/// and a stream that does not start at zero change nothing.
#[test]
fn a_whole_file_proves_its_length() {
    // Job #186's shape: 1969 frames at 30 fps, header 65.633333, format longer (audio).
    let p = claimed(30.0, Some(65.633333), 65.689);
    match prove_length(&p, &scan(0.0, 1969, 30.0)) {
        LengthProof::Proven(s) => assert_eq!(output_frames(s), 1641, "{s}"),
        other => panic!("{other:?}"),
    }
    // 29.97 fps, in decode order (I P B B ...), starting at 1.4 s as a TS does.
    let fps = 30000.0 / 1001.0;
    let mut lines: Vec<String> = scan(1.4, 223, fps).lines().map(str::to_string).collect();
    for i in (1..lines.len() - 1).step_by(3) {
        lines.swap(i, i + 1);
    }
    let mut p = claimed(fps, Some(7.440767), 7.5);
    p.start_secs = Some(1.4); // the whole file starts there, as a TS does
    match prove_length(&p, &lines.join("\n")) {
        LengthProof::Proven(s) => assert_eq!(output_frames(s), 186, "{s}"),
        other => panic!("{other:?}"),
    }
    // No stream length (Matroska): the format's claim is used.
    assert!(matches!(prove_length(&claimed(25.0, None, 8.0), &scan(0.0, 200, 25.0)), LengthProof::Proven(_)));
    // A packet with no duration counts as one frame; one frame is proven.
    let p = claimed(25.0, Some(0.04), 0.04);
    assert_eq!(prove_length(&p, "0.000000,N/A\n"), LengthProof::Proven(0.04));
}

/// I2, I4: the three second-route sources are not proven, so they get the
/// old plan and end as before.
#[test]
fn a_cut_a_misstated_or_a_jumping_file_is_not_proven() {
    // An MP4 whose index lists 10 s, cut to its first 5 s of pictures.
    assert_not_proven(prove_length(&claimed(25.0, Some(10.0), 10.0), &scan(0.0, 125, 25.0)), "lasts 5.000 s, the header says 10.000 s");
    // A Matroska header saying 4 s on 8 s of pictures.
    assert_not_proven(prove_length(&claimed(25.0, None, 4.0), &scan(0.0, 200, 25.0)), "lasts 8.000 s, the header says 4.000 s");
    // Two 4 s TS parts, the second's clock 200 s on: end and claim agree, the gap does not.
    let jump = scan(1.421333, 100, 25.0) + &scan(201.421333, 100, 25.0);
    let mut ts = claimed(25.0, Some(203.941333), 203.962666);
    ts.start_secs = Some(1.421333);
    assert_not_proven(prove_length(&ts, &jump), "196.0");
    // A real end beyond the claim by more than one frame.
    assert_not_proven(prove_length(&claimed(25.0, Some(9.9), 9.9), &scan(0.0, 250, 25.0)), "the header says 9.900 s");
}

/// Review F1: `-t` counts from the file's start. A picture that starts later
/// than the file (a delayed video, an empty edit) is not proven: `-t S` would
/// cut its last seconds. A whole file that starts late (a TS) is.
#[test]
fn a_picture_that_starts_after_the_file_is_not_proven() {
    let mut p = claimed(25.0, Some(6.0), 6.6);
    assert_not_proven(prove_length(&p, &scan(0.6, 150, 25.0)), "starts 0.600 s after the file");
    // Unknown file start: the picture must start at 0.
    p.start_secs = None;
    assert_not_proven(prove_length(&p, &scan(0.6, 150, 25.0)), "starts 0.600 s after the file");
    assert!(matches!(prove_length(&p, &scan(0.0, 150, 25.0)), LengthProof::Proven(_)));
    // Within half a frame of the file's start: proven.
    p.start_secs = Some(0.0);
    assert!(matches!(prove_length(&p, &scan(0.019, 150, 25.0)), LengthProof::Proven(_)));
    assert_not_proven(prove_length(&p, &scan(0.021, 150, 25.0)), "after the file");
    // The whole file starts at 1.4 s: proven.
    p.start_secs = Some(1.4);
    assert!(matches!(prove_length(&p, &scan(1.4, 150, 25.0)), LengthProof::Proven(_)));
    // Job #186's shape again (start 0, format start 0, audio longer): 1641 frames.
    let p = claimed(30.0, Some(65.633333), 65.689);
    match prove_length(&p, &scan(0.0, 1969, 30.0)) {
        LengthProof::Proven(s) => assert_eq!(output_frames(s), 1641, "{s}"),
        other => panic!("{other:?}"),
    }
}

/// Review F2: the scan reads the chosen video stream, the graph takes
/// `[0:v:0]`. When those differ (a smaller video stream first, or cover art
/// first) the length is not proven.
#[test]
fn a_picture_that_is_not_the_first_video_stream_is_not_proven() {
    let whole = scan(0.0, 150, 25.0);
    for first in [
        r#"{"index":0,"codec_type":"video","codec_name":"h264","width":320,"height":180,"r_frame_rate":"25/1","duration":"6.0"}"#,
        r#"{"index":0,"codec_type":"video","codec_name":"mjpeg","width":600,"height":600,"r_frame_rate":"90000/1","disposition":{"attached_pic":1}}"#,
    ] {
        let json = format!(
            r#"{{"streams":[{first},
                {{"index":1,"codec_type":"video","codec_name":"h264","width":1280,"height":720,"r_frame_rate":"25/1","duration":"6.0"}},
                {{"index":2,"codec_type":"audio","codec_name":"aac","channels":2,"sample_rate":"48000"}}],
              "format":{{"format_name":"mov,mp4,m4a,3gp,3g2,mj2","start_time":"0.000000","duration":"6.0","size":"1000"}}}}"#
        );
        let p = omni_broadcast::probe::parse(&json).unwrap();
        assert_eq!((p.video.index, p.first_video_index), (1, Some(0)), "{json}");
        assert_not_proven(prove_length(&p, &whole), "not the file's first video stream");
    }
    // The control: the chosen stream first.
    let json = r#"{"streams":[{"index":0,"codec_type":"video","codec_name":"h264","width":1280,"height":720,"r_frame_rate":"25/1","duration":"6.0"}],
        "format":{"format_name":"mov,mp4,m4a,3gp,3g2,mj2","start_time":"0.000000","duration":"6.0","size":"1000"}}"#;
    let p = omni_broadcast::probe::parse(json).unwrap();
    assert_eq!((p.first_video_index, p.start_secs), (Some(0), Some(0.0)));
    assert!(matches!(prove_length(&p, &whole), LengthProof::Proven(_)));
    // A probe stored before these fields existed is never proven.
    let mut old = p.clone();
    old.first_video_index = None;
    assert_not_proven(prove_length(&old, &whole), "first video stream");
}

/// I5, I6: no usable claim, no pictures, a picture with no time, or no frame
/// rate: not proven.
#[test]
fn nothing_odd_is_proven() {
    let whole = scan(0.0, 150, 25.0);
    for bad in [0.0, -1.0, f64::NAN, f64::INFINITY, 86_400.5] {
        assert_not_proven(prove_length(&claimed(25.0, None, bad), &whole), "no usable length");
        assert_not_proven(prove_length(&claimed(25.0, Some(bad), bad), &whole), "no usable length");
    }
    assert_eq!(length_claim(&claimed(25.0, None, 86_400.0)), Ok(86_400.0));
    assert_eq!(length_claim(&claimed(25.0, Some(6.0), 7.0)), Ok(6.0), "the stream's own claim first");
    // A failed scan gives no output.
    assert_not_proven(prove_length(&claimed(25.0, Some(6.0), 6.0), ""), "no picture");
    assert_not_proven(prove_length(&claimed(25.0, Some(6.0), 6.0), "N/A,0.040000\n"), "no time");
    assert_not_proven(prove_length(&claimed(0.0, Some(6.0), 6.0), &whole), "frame rate");
}

// ------------------------------------------------------------------ rewrap --

#[test]
fn rewrap_targets_rdd9_op1a_at_25_fps() {
    let args = omni_broadcast::rewrapper::build_args(
        Path::new("C:/temp/jobs/7/7_transcode.mxf"),
        Path::new("C:/temp/jobs/7/7_output.mxf"),
    );

    assert_flag(&args, "-t", "rdd9");
    assert_flag(&args, "--tc-rate", "25");
    assert_flag(&args, "-o", "C:/temp/jobs/7/7_output.mxf");
    // P14.9: the descriptor names the Rec.709 primaries (bmx omits them otherwise).
    assert_flag(&args, "--color-prim", "bt709");
    assert_eq!(
        args.last().map(|s| s.as_str()),
        Some("C:/temp/jobs/7/7_transcode.mxf"),
        "the source MXF must be the final argument: {args:?}"
    );
}

#[test]
fn output_is_the_last_argument_and_is_an_mxf() {
    let args = plan_for(&probe_of(
        video(1920, 1080, 25.0, ScanType::Progressive),
        Some(audio(2)),
    ))
    .args;
    let last = args.last().unwrap();
    assert!(
        last.ends_with(".mxf"),
        "ffmpeg output must be the final argument and an MXF, got {last}"
    );
}
