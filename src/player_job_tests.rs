//! P28.2: the video of an unnamed player goes to the watchfolder by itself when its
//! address names one video and the file has sound; else it waits for MCR, with the reason.
//! The real `run_job`, browser and tools: an article on 127.0.0.1, its player on [::1].
//! Skipped with a visible warning where the browser or `bin\` is missing.

use super::article_videos_tests::loopback;
use super::*;
use omni_broadcast::pipeline::RunOutcome;
use omni_broadcast::repair_gate::{Prober, Resolver};
use omni_browser::recipe::Fetcher;
use omni_browser::PageSnapshot;
use omni_core::models::NewJob;
use std::path::{Path, PathBuf};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const OWNER: &str = "w1";

/// The repair ladder fails the test: no case here needs it.
struct NoLadder;

#[async_trait::async_trait]
impl repair::Env for NoLadder {
    async fn diagnose(&self, _: &str, _: u64) -> Option<PageSnapshot> {
        panic!("a page look")
    }
    fn fetcher(&self) -> &dyn Fetcher {
        panic!("a fetch")
    }
    fn prober(&self) -> &dyn Prober {
        panic!("a probe")
    }
    fn resolver(&self) -> &dyn Resolver {
        panic!("a resolve")
    }
    fn is_ad(&self, _: &str) -> bool {
        false
    }
    async fn host_is_public(&self, _: &str, _: u16) -> bool {
        true
    }
    async fn download(&self, _: omni_core::models::Job, _: &str, _: Option<String>, _: &CancellationToken, _: omni_broadcast::pipeline::DeliveryMode) -> Result<RunOutcome> {
        panic!("a repair download")
    }
}

/// Answers `GET` from `files` (path without its query).
fn serve(listener: tokio::net::TcpListener, files: Vec<(&'static str, Vec<u8>)>) {
    let files = Arc::new(files);
    tokio::spawn(async move {
        while let Ok((mut sock, _)) = listener.accept().await {
            let files = files.clone();
            tokio::spawn(async move {
                let (mut head, mut buf) = (Vec::new(), [0u8; 4096]);
                while !head.windows(4).any(|w| w == b"\r\n\r\n") {
                    match sock.read(&mut buf).await {
                        Ok(n) if n > 0 => head.extend_from_slice(&buf[..n]),
                        _ => return,
                    }
                }
                let head = String::from_utf8_lossy(&head).into_owned();
                let path = head.split_whitespace().nth(1).unwrap_or("/").split('?').next().unwrap_or("/").to_string();
                let (status, body) = match files.iter().find(|(p, _)| *p == path) {
                    Some((_, b)) => ("200 OK", b.clone()),
                    None => ("404 Not Found", Vec::new()),
                };
                let kind = match path.rsplit('.').next() {
                    Some("m3u8") => "application/vnd.apple.mpegurl",
                    Some("ts") => "video/mp2t",
                    _ => "text/html; charset=utf-8",
                };
                let reply = format!("HTTP/1.1 {status}\r\nContent-Type: {kind}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len());
                let _ = sock.write_all(reply.as_bytes()).await;
                let _ = sock.write_all(&body).await;
                let _ = sock.shutdown().await;
            });
        }
    });
}

fn tools() -> Option<PathBuf> {
    let bin = Path::new(env!("CARGO_MANIFEST_DIR")).join("bin");
    let there = ["ffmpeg.exe", "ffprobe.exe", "bmxtranswrap.exe", "yt-dlp.exe"].iter().all(|t| bin.join(t).is_file())
        && !omni_browser::browser::HeadlessBrowserManager::find_system_browsers().is_empty();
    if !there {
        eprintln!("WARNING: skipping the player job test -- no browser or no bin tools");
        return None;
    }
    omni_core::egress_proxy::set_allow(loopback());
    Some(bin)
}

/// An HLS video of 8 s: its list and its one file.
async fn hls(bin: &Path, dir: &Path, sound: bool) -> (Vec<u8>, Vec<u8>) {
    let to = |name: &str| dir.join(name).to_string_lossy().replace('\\', "/");
    let mut args: Vec<String> = ["-y", "-loglevel", "error", "-f", "lavfi", "-i", "testsrc=duration=8:size=320x180:rate=25"].map(str::to_string).into();
    if sound {
        args.extend(["-f", "lavfi", "-i", "sine=frequency=440:sample_rate=48000:duration=8", "-c:a", "aac"].map(str::to_string));
    }
    args.extend(["-c:v", "libx264", "-pix_fmt", "yuv420p", "-f", "hls", "-hls_time", "60", "-hls_playlist_type", "vod"].map(str::to_string));
    args.extend(["-hls_segment_filename".to_string(), to("part%d.ts"), to("level.m3u8")]);
    let run = omni_core::process::run_capture(&bin.join("ffmpeg.exe"), args, Duration::from_secs(60)).await.unwrap();
    assert!(run.success, "{}", run.stderr_tail);
    (std::fs::read(dir.join("level.m3u8")).unwrap(), std::fs::read(dir.join("part0.ts")).unwrap())
}

struct Ended {
    _dir: tempfile::TempDir,
    status: JobStatus,
    why: Option<String>,
    player: Option<String>,
    /// The files in the watchfolder.
    aired: Vec<String>,
    events: Vec<String>,
}

/// One job for an article whose player's page is `player` on [::1], with or without sound.
async fn ran(bin: &Path, player: &'static str, sound: bool) -> Ended {
    ran_on(bin, player, sound, false).await
}

/// [`ran`]; `elsewhere`: the site showed the player's page on another article before.
async fn ran_on(bin: &Path, player: &'static str, sound: bool, elsewhere: bool) -> Ended {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    omni_browser::adblock::UnifiedAdBlocker::init(root.join("adblock"));
    std::fs::create_dir_all(root.join("watch")).unwrap();
    let (level, part) = hls(bin, root, sound).await;

    let on_player = tokio::net::TcpListener::bind("[::1]:0").await.unwrap();
    let on_article = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let (player_port, article_port) = (on_player.local_addr().unwrap().port(), on_article.local_addr().unwrap().port());
    let master = b"#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=800000,RESOLUTION=320x180\nlevel.m3u8\n".to_vec();
    let page = "<!doctype html><html><head><title>Player</title></head><body><video width=\"640\" height=\"360\" controls></video><script>(async () => { await fetch('/vod/master.m3u8'); await fetch('/vod/level.m3u8'); })();</script></body></html>";
    serve(on_player, vec![(player, page.into()), ("/vod/master.m3u8", master), ("/vod/level.m3u8", level), ("/vod/part0.ts", part)]);
    let text = "Εφευρεμένο κείμενο για μια εφευρεμένη γιορτή σε ένα εφευρεμένο χωριό, χωρίς ονόματα. ".repeat(4);
    let article = format!("<!doctype html><html lang=\"el\"><head><meta charset=\"utf-8\"><title>Δοκιμή</title></head><body><main><article><h1>Τίτλος</h1><p>{text}</p><iframe width=\"640\" height=\"360\" src=\"http://[::1]:{player_port}{player}\"></iframe><p>{text}</p></article></main></body></html>");
    serve(on_article, vec![("/nea/mia-giorti/", article.into_bytes())]);

    let repo = Repository::new(root.join("omni.db")).unwrap();
    if elsewhere {
        let (other, page) = (format!("http://127.0.0.1:{article_port}/nea/alli-giorti/"), format!("http://[::1]:{player_port}{player}"));
        site_memory::remember(&repo, &other, None, &[page]);
    }
    let tool = |t: &str| bin.join(t);
    let ytdl = omni_core::dependencies::ytdl_exe_in(bin);
    let engine = Arc::new(BroadcastEngine::new(repo.clone(), ytdl, tool("ffmpeg.exe"), tool("ffprobe.exe"), tool("bmxtranswrap.exe"), root.join("temp"), root.join("watch")));
    let mut new = NewJob::new(format!("http://127.0.0.1:{article_port}/nea/mia-giorti/"), "01_ANNA_GIORTI", "ANNA");
    new.keyword = "GIORTI".into();
    let id = repo.enqueue(&new, omni_core::repository::DEFAULT_DEDUP_WINDOW_HOURS).unwrap().job_id();
    let job = repo.lease_job(OWNER, 600).unwrap().expect("a job to lease");
    let ctx = repair::RepairCtx {
        repo: repo.clone(),
        cfg: repair::RepairCfg {
            mode: RepairMode::Off,
            live: None,
            budget: Duration::from_secs(5),
            hold_hours: 24,
            held_max_bytes: 20 << 30,
            auto_deliver_after_approvals: 5,
            auto_approve: true,
            llm: repair::LlmCfg::default(),
            egress_allow: loopback(),
        },
        env: Arc::new(NoLadder),
    };
    let health = HealthState::new();
    let canary = Arc::new(canary::CanaryEnv::new(repo.clone(), health.clone(), root.join("bin"), "stable".into()));
    run_job(&repo, &engine, OWNER, job, CancellationToken::new(), &root.join("evidence"), &ctx, &health, &canary).await.unwrap();

    let host = rusqlite::Connection::open(root.join("omni.db")).unwrap().query_row("SELECT auto_player_host FROM queue WHERE id = ?", [id], |r| r.get(0)).unwrap();
    Ended {
        status: repo.get_job(id).unwrap().unwrap().status,
        why: repo.get_held(id).unwrap().and_then(|h| h.why),
        player: host,
        aired: std::fs::read_dir(root.join("watch")).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect(),
        events: repo.get_job_events(id, 500).unwrap().into_iter().map(|e| e.message).collect(),
        _dir: dir,
    }
}

/// KEY: the player's address names one video, and the file has sound: no person is asked.
#[tokio::test]
async fn a_player_that_names_its_video_is_delivered_without_approval() {
    let Some(bin) = tools() else { return };
    let e = ran(&bin, "/embed/48213", true).await;
    assert_eq!((e.status, e.why), (JobStatus::Completed, None), "{:?}", e.events);
    assert_eq!(e.aired, ["01_ANNA_GIORTI.mxf"], "{:?}", e.events);
    assert!(e.player.as_deref().is_some_and(|h| h.contains("::1")), "the desk cannot say where it came from: {:?}", e.player);
}

/// KEY: the same video without its sound waits; the watchfolder stays empty.
#[tokio::test]
async fn a_player_s_video_without_sound_waits() {
    let Some(bin) = tools() else { return };
    let e = ran(&bin, "/embed/48213", false).await;
    assert_eq!((e.status, e.why.as_deref()), (JobStatus::AwaitingApproval, Some("no_sound")), "{:?}", e.events);
    assert!(e.aired.is_empty(), "{:?}", e.aired);
    assert_eq!(e.player, None, "nothing was delivered");
}

/// KEY: a player whose address names no video plays whatever the site puts there: it waits.
#[tokio::test]
async fn a_player_that_names_no_video_waits() {
    let Some(bin) = tools() else { return };
    let e = ran(&bin, "/player", true).await;
    assert_eq!((e.status, e.why.as_deref()), (JobStatus::AwaitingApproval, Some("no_id")), "{:?}", e.events);
    assert!(e.aired.is_empty(), "{:?}", e.aired);
    assert_eq!(e.player, None);
}

/// KEY: the site shows the player's page on another article too («latest videos»): the page leaves
/// the candidates, and what it plays here, never seen before, waits; it is not dropped either.
#[tokio::test]
async fn a_player_of_the_site_s_other_articles_waits() {
    let Some(bin) = tools() else { return };
    let e = ran_on(&bin, "/embed/48213", true, true).await;
    assert_eq!((e.status, e.why.as_deref()), (JobStatus::AwaitingApproval, Some("no_id")), "{:?}", e.events);
    assert!(e.aired.is_empty(), "{:?}", e.aired);
    assert_eq!(e.player, None);
}
