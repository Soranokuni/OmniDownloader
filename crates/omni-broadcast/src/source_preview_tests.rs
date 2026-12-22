use super::*;

fn probe_of(container: &str, video: &str, pix: &str, audio: Option<&str>) -> SourceProbe {
    let audio = audio.map(|a| format!(r#",{{"index":1,"codec_type":"audio","codec_name":"{a}","channels":2,"sample_rate":"48000"}}"#)).unwrap_or_default();
    probe::parse(&format!(
        r#"{{"streams":[{{"index":0,"codec_type":"video","codec_name":"{video}","width":1280,"height":720,"pix_fmt":"{pix}","r_frame_rate":"50/1","field_order":"progressive"}}{audio}],
            "format":{{"format_name":"{container}","duration":"60.0","size":"1000000"}}}}"#
    ))
    .unwrap()
}

const MP4: &str = "mov,mp4,m4a,3gp,3g2,mj2";
const MKV: &str = "matroska,webm";

#[test]
fn what_a_browser_plays_is_given_as_it_is_and_the_rest_is_copied_or_made_small() {
    use Play::*;
    for (file, container, video, pix, audio, want) in [
        ("a.mp4", MP4, "h264", "yuv420p", Some("aac"), Direct),
        ("a.mov", MP4, "h264", "yuvj420p", None, Direct),
        ("a.mp4", MP4, "h264", "yuv420p", Some("mp3"), Direct),
        ("a.mp4", MP4, "vp9", "yuv420p", Some("opus"), Direct),
        ("a.mp4", MP4, "av1", "yuv420p", Some("aac"), Direct),
        ("a.webm", MKV, "vp8", "yuv420p", Some("vorbis"), Direct),
        ("a.webm", MKV, "vp9", "yuv420p", Some("opus"), Direct),
        // The right picture, but sound or container a browser does not take.
        ("a.mov", MP4, "h264", "yuv420p", Some("pcm_s16le"), Remux),
        ("a.mkv", MKV, "h264", "yuv420p", Some("aac"), Remux),
        ("a.mkv", MKV, "vp9", "yuv420p", Some("opus"), Remux),
        ("a.webm", MKV, "h264", "yuv420p", Some("opus"), Remux),
        ("a.ts", "mpegts", "h264", "yuv420p", Some("aac"), Remux),
        ("a.flv", "flv", "h264", "yuv420p", Some("mp3"), Remux),
        ("a.mkv", MKV, "vp8", "yuv420p", Some("vorbis"), Remux),
        // No browser shows these.
        ("a.mp4", MP4, "h264", "yuv422p", Some("aac"), Proxy),
        ("a.mp4", MP4, "h264", "yuv420p10le", Some("aac"), Proxy),
        ("a.mp4", MP4, "hevc", "yuv420p", Some("aac"), Proxy),
        ("a.mov", MP4, "prores", "yuv422p10le", None, Proxy),
        ("a.mpg", "mpeg", "mpeg2video", "yuv420p", Some("mp2"), Proxy),
        ("a.mkv", MKV, "vp8", "yuv420p", Some("aac"), Proxy),
    ] {
        assert_eq!(playability(&probe_of(container, video, pix, audio), Path::new(file)), want, "{file} {video} {pix} {audio:?}");
    }
}

#[test]
fn the_copy_keeps_the_picture_and_the_proxy_is_small() {
    let (src, out) = (Path::new("s.ts"), Path::new("o.mp4"));
    let j = |a: Vec<String>| a.join(" ");
    let copy = j(remux_args(src, out, &probe_of("mpegts", "h264", "yuv420p", Some("ac3"))));
    assert!(copy.contains("-map 0:0 -map 0:1") && copy.contains("-c:v copy -c:a aac") && copy.contains("+faststart"), "{copy}");
    assert!(j(remux_args(src, out, &probe_of("mpegts", "h264", "yuv420p", Some("aac")))).contains("-c:v copy -c:a copy"));
    let webm = probe_of(MKV, "vp8", "yuv420p", Some("vorbis"));
    assert!(!j(remux_args(src, out, &webm)).contains("faststart") && made_name(Play::Remux, &webm) == "copy.webm");
    let small = j(proxy_args(src, out, &probe_of(MP4, "hevc", "yuv420p", Some("aac")), PreviewEncoder::X264));
    assert!(small.contains("fps=25,scale=640:") && small.contains("-c:v libx264") && small.contains("-b:a 96k -ac 2"), "{small}");
}

#[test]
fn a_preview_never_takes_the_room_a_job_needs() {
    let gb = 1u64 << 30;
    assert!(room(3 * gb, gb).is_ok());
    assert!(room(3 * gb - 1, gb).unwrap_err().kind == ErrorKind::LowDisk);
    assert_eq!(bytes_needed(Play::Remux, &probe_of(MKV, "h264", "yuv420p", None)), 1_000_000);
}

struct Rig {
    dir: tempfile::TempDir,
    ffmpeg: PathBuf,
    previews: SourcePreviews,
}

fn rig() -> Option<Rig> {
    let bin = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../bin");
    let (ffmpeg, ffprobe) = (bin.join("ffmpeg.exe"), bin.join("ffprobe.exe"));
    if !ffmpeg.is_file() || !ffprobe.is_file() {
        eprintln!("WARNING: skipping source preview test -- ffmpeg/ffprobe not in bin/");
        return None;
    }
    Some(Rig { dir: tempfile::tempdir().unwrap(), previews: SourcePreviews::new(&ffmpeg, &ffprobe), ffmpeg })
}

impl Rig {
    async fn film(&self, name: &str, codec: &[&str]) -> PathBuf {
        let out = self.dir.path().join(name);
        let mut args = strings(&["-v", "error", "-f", "lavfi", "-i", "testsrc=s=320x240:r=25:d=4", "-f", "lavfi", "-i", "sine=d=4", "-pix_fmt", "yuv420p"]);
        args.extend(strings(codec));
        args.push(out.to_string_lossy().into_owned());
        run_ffmpeg(&self.ffmpeg, args, RunOpts::new(Duration::from_secs(60))).await.unwrap();
        out
    }

    fn out(&self) -> PathBuf {
        // A `%` in the path must not be read as a pattern.
        self.dir.path().join("100%02d").join("preview")
    }

    async fn settled(&self, src: &Path) -> Status {
        for _ in 0..1200 {
            let s = self.previews.status(1, src, &self.out());
            if !s.busy {
                return s;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!("still busy: {:?}", self.previews.status(1, src, &self.out()));
    }

    async fn probed(&self, file: &Path) -> SourceProbe {
        probe::probe(&self.previews.0.ffprobe, file).await.unwrap()
    }
}

const H264: &[&str] = &["-c:v", "libx264", "-preset", "ultrafast", "-c:a", "aac"];

#[tokio::test]
async fn an_mp4_plays_as_it_is_and_on_request_becomes_a_proxy() {
    let Some(r) = rig() else { return };
    let src = r.film("a.mp4", H264).await;
    let before = std::fs::read(&src).unwrap();
    assert_eq!(r.previews.status(1, &src, &r.out()).state, State::Idle);
    assert!(r.previews.video(1, &src, &r.out()).is_none(), "nothing is served before it was asked for");

    assert_eq!(r.previews.prepare(1, &src, &r.out(), None, false).state, State::Making);
    let s = r.settled(&src).await;
    assert_eq!((s.state, s.play, s.percent, s.strip), (State::Ready, Some(Play::Direct), 100, true), "{s:?}");
    assert!((s.duration_secs.unwrap() - 4.0).abs() < 0.2);
    assert_eq!(r.previews.video(1, &src, &r.out()).unwrap(), (src.clone(), "video/mp4"));
    let strip = r.probed(&r.out().join(STRIP_FILE)).await;
    assert_eq!((strip.video.width, strip.video.height), (160 * 24, 90));
    // Ready: asking again starts nothing. A new daemon reads it from the disk.
    assert!(!r.previews.prepare(1, &src, &r.out(), None, false).busy);
    let again = SourcePreviews::new(&r.ffmpeg, &r.previews.0.ffprobe);
    assert_eq!(again.status(1, &src, &r.out()).state, State::Ready);

    let s = r.previews.prepare(1, &src, &r.out(), None, true);
    assert_eq!((s.state, s.busy), (State::Making, true), "the video that did not play is not offered again");
    let s = r.settled(&src).await;
    assert_eq!((s.state, s.play), (State::Ready, Some(Play::Proxy)), "{s:?}");
    let (file, mime) = r.previews.video(1, &src, &r.out()).unwrap();
    let made = r.probed(&file).await;
    assert_eq!((mime, made.video.codec.as_str(), made.video.width, made.video.height), ("video/mp4", "h264", 640, 480));
    assert_eq!(std::fs::read(&src).unwrap(), before, "the source changed");

    // Another file under the same job: what was made is not its.
    let other = r.film("b.mp4", H264).await;
    assert_eq!(r.previews.status(1, &other, &r.out()).state, State::Idle);
}

#[tokio::test]
async fn a_transport_stream_is_copied_and_an_old_codec_becomes_a_proxy() {
    let Some(r) = rig() else { return };
    for (name, codec, play, video) in [
        ("a.ts", H264, Play::Remux, "h264"),
        ("a.mpg", &["-c:v", "mpeg2video", "-c:a", "mp2"][..], Play::Proxy, "h264"),
    ] {
        let src = r.film(name, codec).await;
        r.previews.prepare(1, &src, &r.out(), None, false);
        let s = r.settled(&src).await;
        assert_eq!((s.state, s.play, s.strip), (State::Ready, Some(play), true), "{name}: {s:?}");
        let made = r.probed(&r.previews.video(1, &src, &r.out()).unwrap().0).await;
        assert!(made.video.codec == video && made.container.contains("mp4") && (made.duration_secs - 4.0).abs() < 0.3, "{name}: {made:?}");
        let left: Vec<_> = std::fs::read_dir(r.out()).unwrap().flatten().map(|e| e.file_name()).filter(|n| n.to_string_lossy().contains("tmp") || *n == *"frames").collect();
        assert!(left.is_empty(), "{left:?}");
    }
}

/// One at a time: a second job waits as `making`, and one that is stopped (its
/// piece was chosen) or refused by the shutdown leaves no work behind.
#[tokio::test]
async fn preparations_run_one_at_a_time_and_stop_when_told() {
    let Some(r) = rig() else { return };
    let src = r.film("a.mp4", H264).await;
    let held = r.previews.0.one.acquire().await.unwrap();
    assert_eq!(r.previews.prepare(1, &src, &r.out(), None, true).state, State::Making);
    tokio::time::sleep(Duration::from_millis(1500)).await;
    let s = r.previews.status(1, &src, &r.out());
    assert_eq!((s.state, s.strip), (State::Making, false), "it ran beside another: {s:?}");
    r.previews.cancel(1);
    let s = r.settled(&src).await;
    // The mp4 itself still plays; the proxy and the strip were not made.
    assert_eq!((s.state, s.play, s.strip, s.error), (State::Ready, Some(Play::Direct), false, None));
    drop(held);
    r.previews.stop();
    assert!(!r.previews.prepare(1, &src, &r.out(), None, false).busy, "work started during the shutdown");
}

#[tokio::test]
async fn a_file_that_is_no_video_fails_readably_and_can_be_tried_again() {
    let Some(r) = rig() else { return };
    let src = r.dir.path().join("a.mp4");
    std::fs::write(&src, b"not a video").unwrap();
    r.previews.prepare(1, &src, &r.out(), None, false);
    let s = r.settled(&src).await;
    assert!(s.state == State::Failed && s.error == Some(ErrorKind::Unreadable), "{s:?}");
    assert_eq!(r.previews.prepare(1, &src, &r.out(), None, false).state, State::Making);
}

/// A job's file is never read through a playlist demuxer: one could name a
/// share, and the service would sign in to it.
#[test]
fn every_reader_of_a_source_is_held_to_the_source_demuxers() {
    let (src, out) = (Path::new("s.mp4"), Path::new("o.mp4"));
    let p = probe_of(MP4, "h264", "yuv420p", Some("aac"));
    for args in [
        remux_args(src, out, &p),
        proxy_args(src, out, &p, PreviewEncoder::X264),
        proxy_args(src, out, &p, PreviewEncoder::MediaFoundation),
        frame_args(src, &p, 2.0, "f.jpg"),
        probe::probe_args(src),
    ] {
        let at = |name: &str| args.iter().position(|a| a == name).unwrap_or_else(|| panic!("no {name}: {args:?}"));
        let input = args.iter().position(|a| a == "s.mp4").unwrap();
        assert_eq!(args[at("-format_whitelist") + 1], SOURCE_DEMUXERS);
        assert_eq!(args[at("-protocol_whitelist") + 1], "file");
        assert!(at("-format_whitelist") < input && at("-protocol_whitelist") < input, "{args:?}");
    }
}

/// A file that does not say its length gets one, and an index to seek by, in a copy.
#[tokio::test]
async fn a_webm_without_a_length_is_copied_and_its_strip_covers_it() {
    let Some(r) = rig() else { return };
    let src = r.film("a.webm", &["-c:v", "libsvtav1", "-preset", "12", "-c:a", "libopus", "-live", "1"]).await;
    assert_eq!(r.probed(&src).await.duration_secs, 0.0, "the test file says its length");
    r.previews.prepare(1, &src, &r.out(), Some(4.0), false);
    let s = r.settled(&src).await;
    assert_eq!((s.state, s.play, s.strip, s.duration_secs), (State::Ready, Some(Play::Remux), true, Some(4.0)), "{s:?}");
    let (file, mime) = r.previews.video(1, &src, &r.out()).unwrap();
    assert_eq!(mime, "video/mp4");
    assert!((r.probed(&file).await.duration_secs - 4.0).abs() < 0.3);
}
