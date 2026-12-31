//! P22.3: an article's own videos are queued by themselves, the others never,
//! with the real browser and tools against a site on the loopback.
//! Skipped with a visible warning where the browser or `bin\` is missing.

use super::*;
use omni_broadcast::article::{queue_article_siblings, Offered};
use omni_browser::sniffer::ArticlePlayers;
use omni_core::models::NewJob;
use omni_core::repository::DEFAULT_DEDUP_WINDOW_HOURS;
use std::path::{Path, PathBuf};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const OWNER: &str = "w1";

pub(super) fn loopback() -> omni_core::net::CidrSet {
    omni_core::net::CidrSet::parse(&["127.0.0.0/8".to_string(), "::1/128".to_string()]).unwrap()
}

/// A site answering `GET` from `files` (path without its query); `/hang` never answers.
pub(super) async fn site(files: Vec<(&'static str, Vec<u8>)>) -> u16 {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let files = Arc::new(files);
    tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else { return };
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
                if path.starts_with("/hang") {
                    std::future::pending::<()>().await;
                }
                let kind = if path.ends_with(".mp4") { "video/mp4" } else { "text/html; charset=utf-8" };
                let (status, body) = match files.iter().find(|(p, _)| *p == path) {
                    None => ("404 Not Found", Vec::new()),
                    Some((_, b)) if path.ends_with(".mp4") => ("200 OK", b.clone()),
                    Some((_, b)) => ("200 OK", String::from_utf8_lossy(b).replace("{{BASE}}", &format!("http://127.0.0.1:{port}")).into_bytes()),
                };
                let reply = format!("HTTP/1.1 {status}\r\nContent-Type: {kind}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len());
                let _ = sock.write_all(reply.as_bytes()).await;
                let _ = sock.write_all(&body).await;
                let _ = sock.shutdown().await;
            });
        }
    });
    port
}

/// The tools of `bin\`, or `None` with a warning.
pub(super) fn tools(browser: bool) -> Option<PathBuf> {
    let bin = Path::new(env!("CARGO_MANIFEST_DIR")).join("bin");
    let there = bin.join("ffmpeg.exe").is_file()
        && bin.join("ffprobe.exe").is_file()
        && (!browser || !omni_browser::browser::HeadlessBrowserManager::find_system_browsers().is_empty());
    if !there {
        eprintln!("WARNING: skipping article video test -- no browser or no bin tools");
        return None;
    }
    omni_core::egress_proxy::set_allow(loopback());
    Some(bin)
}

pub(super) async fn clip(bin: &Path, dir: &Path, secs: impl Into<f64>) -> Vec<u8> {
    let secs: f64 = secs.into();
    let out = dir.join(format!("{secs}.mp4"));
    let input = format!("testsrc=duration={secs}:size=160x120:rate=10");
    let args = ["-loglevel", "error", "-f", "lavfi", "-i", &input, "-c:v", "libx264", "-pix_fmt", "yuv420p", "-movflags", "+faststart", &out.to_string_lossy()].map(str::to_string);
    let made = omni_core::process::run_capture(&bin.join("ffmpeg.exe"), args, Duration::from_secs(60)).await.unwrap();
    assert!(made.success, "{}", made.stderr_tail);
    std::fs::read(out).unwrap()
}

fn engine(repo: &Repository, bin: &Path, dir: &Path) -> BroadcastEngine {
    let ytdl = omni_core::dependencies::ytdl_exe_in(bin);
    BroadcastEngine::new(repo.clone(), ytdl, bin.join("ffmpeg.exe"), bin.join("ffprobe.exe"), bin.join("bmxtranswrap.exe"), dir.join("temp"), dir.join("watch"))
}

fn leased(repo: &Repository, url: &str) -> omni_core::models::Job {
    let mut j = NewJob::new(url, "01_ANNA_GIORTI", "ANNA");
    j.keyword = "GIORTI".into();
    repo.enqueue(&j, DEFAULT_DEDUP_WINDOW_HOURS).unwrap();
    repo.lease_job(OWNER, 180).unwrap().unwrap()
}

fn page(body: &str, after: &str) -> Vec<u8> {
    let text = "Εφευρεμένο κείμενο για μια εφευρεμένη γιορτή σε ένα εφευρεμένο χωριό, χωρίς ονόματα. ".repeat(4);
    format!("<!doctype html><html lang=\"el\"><head><meta charset=\"utf-8\"><title>Δοκιμή</title></head><body><main><article><h1>Τίτλος</h1><p>{text}</p>{body}<p>{text}</p></article>{after}</main></body></html>").into_bytes()
}

fn video(name: &str) -> String {
    format!("<video width=\"640\" height=\"360\" controls src=\"{{{{BASE}}}}/media/{name}.mp4\"></video>")
}

fn names(repo: &Repository, parent: i64) -> Vec<(String, String)> {
    let mut v: Vec<(String, String)> =
        repo.get_all_jobs().unwrap().into_iter().filter(|j| j.id != parent).map(|j| (j.slug, j.url.rsplit('/').next().unwrap().to_string())).collect();
    v.sort();
    v
}

/// The owner's case (2026-12-21): an article with three videos in the site's own player gives
/// 01A, 01B, 01C by itself, two of them of nearly one length (P22.8); the sidebar's and the other
/// story's give no job.
#[tokio::test]
async fn an_article_with_three_own_videos_queues_exactly_its_three() {
    let Some(bin) = tools(true) else { return };
    let dir = tempfile::tempdir().unwrap();
    omni_browser::adblock::UnifiedAdBlocker::init(dir.path().join("adblock"));
    let mut files = Vec::new();
    for (path, secs) in [("/media/one.mp4", 4.0), ("/media/two.mp4", 7.0), ("/media/three.mp4", 7.4), ("/media/side.mp4", 13.0), ("/media/card.mp4", 16.0)] {
        files.push((path, clip(&bin, dir.path(), secs).await));
    }
    let after = format!(
        "<aside class=\"sidebar\">{}</aside><div class=\"related\"><div class=\"card\"><a href=\"{{{{BASE}}}}/topika/alli-mia-efevremeni-istoria/\"><h3>Άλλη ιστορία</h3></a>{}</div></div>",
        video("side"),
        video("card")
    );
    files.push(("/a/story", page(&format!("{}{}{}", video("one"), video("two"), video("three")), &after)));
    let port = site(files).await;

    let repo = Repository::new(dir.path().join("omni.db")).unwrap();
    let engine = engine(&repo, &bin, dir.path());
    let mut job = leased(&repo, &format!("http://127.0.0.1:{port}/a/story"));
    let bundle = StreamSniffer::extract_media_bundle(&job.url, 5).await.unwrap();
    let (streams, cards) = split_other_stories(bundle.all_streams.clone(), &bundle.meta);
    assert_eq!(cards.len(), 1, "{cards:?}");
    assert!(bundle.primary_stream.ends_with("/one.mp4"), "{:?}", bundle.all_streams);

    let cancel = CancellationToken::new();
    let probes = omni_broadcast::downloader::ProbeCache::new();
    let facts = article_facts(&engine, &probes, &job, &bundle.primary_stream, &streams, PageLook::of(&bundle), &cancel).await;
    queue_article_siblings(&repo, OWNER, &mut job, &bundle.primary_stream, &streams, &facts);

    assert_eq!(repo.get_job(job.id).unwrap().unwrap().slug, "01A_ANNA_GIORTI");
    let three = vec![("01B_ANNA_GIORTI".to_string(), "two.mp4".to_string()), ("01C_ANNA_GIORTI".to_string(), "three.mp4".to_string())];
    assert_eq!(names(&repo, job.id), three, "facts: {facts:?}");
    let offers: Vec<Offered> = serde_json::from_str(repo.get_job(job.id).unwrap().unwrap().candidates_json.as_deref().unwrap()).unwrap();
    assert_eq!(offers.len(), 1, "{offers:?}");
    assert!(offers[0].url.ends_with("/side.mp4") && offers[0].why.as_deref() == Some("outside_article"), "{offers:?}");

    // The siblings know their article, for the referer; a job of its own has none.
    let sibling = repo.get_all_jobs().unwrap().into_iter().find(|j| j.parent_job_id == Some(job.id)).unwrap();
    assert_eq!(article_of(&repo, &sibling), Some(job.url.clone()));
    assert_eq!(article_of(&repo, &job), None);

    // A retry of the article plans the same page again: nothing more is queued.
    let mut again = repo.get_job(job.id).unwrap().unwrap();
    queue_article_siblings(&repo, OWNER, &mut again, &bundle.primary_stream, &streams, &facts);
    assert_eq!(names(&repo, job.id), three);
}

/// One HLS video of `secs` as a server has it: the list of its levels, one level, and that level's
/// two files (named `init.mp4` and `part0.mp4`, beside it).
async fn hls(bin: &Path, dir: &Path, secs: u32, [master, level, init, part]: [&'static str; 4]) -> Vec<(&'static str, Vec<u8>)> {
    let made = dir.join(format!("hls{secs}"));
    std::fs::create_dir_all(&made).unwrap();
    let input = format!("testsrc=duration={secs}:size=160x120:rate=10");
    // With a backslash in the list's path ffmpeg writes `init.mp4` into the current folder.
    let to = |name: &str| made.join(name).to_string_lossy().replace('\\', "/");
    let args = [
        "-loglevel", "error", "-f", "lavfi", "-i", &input, "-c:v", "libx264", "-pix_fmt", "yuv420p", "-f", "hls", "-hls_time", "60",
        "-hls_playlist_type", "vod", "-hls_segment_type", "fmp4", "-hls_fmp4_init_filename", "init.mp4",
        "-hls_segment_filename", &to("part%d.mp4"), &to("level.m3u8"),
    ]
    .map(str::to_string);
    let run = omni_core::process::run_capture(&bin.join("ffmpeg.exe"), args, Duration::from_secs(60)).await.unwrap();
    assert!(run.success, "{}", run.stderr_tail);
    let file = |name: &str| std::fs::read(made.join(name)).unwrap();
    let list = format!("#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=800000,RESOLUTION=160x120\n{level}\n");
    vec![(master, list.into_bytes()), (level, file("level.m3u8")), (init, file("init.mp4")), (part, file("part0.mp4"))]
}

/// A player that asks for the list of a video's levels and then for a level, as players do.
fn hls_player([master, level, ..]: [&str; 4]) -> String {
    format!("<video width=\"640\" height=\"360\" controls></video><script>(async () => {{ await fetch('{{{{BASE}}}}{master}'); await fetch('{{{{BASE}}}}{level}'); }})();</script>")
}

/// What a journalist's count makes of a page: the streams seen, the videos queued beside the job's
/// own, and those offered. `levels`: what the players ask for beside the master before each, which the
/// sniff leaves out (P28.1); put back here, as when a master cannot be read.
async fn counted(bin: &Path, dir: &Path, count: i64, levels: &[[&str; 4]], body: &str, mut files: Vec<(&'static str, Vec<u8>)>) -> [Vec<String>; 3] {
    omni_browser::adblock::UnifiedAdBlocker::init(dir.join("adblock"));
    files.push(("/a/story", page(body, "")));
    let port = site(files).await;
    let repo = Repository::new(dir.join("omni.db")).unwrap();
    let engine = engine(&repo, bin, dir);
    let mut new = NewJob::new(format!("http://127.0.0.1:{port}/a/story"), "01_ANNA_GIORTI", "ANNA");
    new.keyword = "GIORTI".into();
    new.max_videos = Some(count);
    repo.enqueue(&new, DEFAULT_DEDUP_WINDOW_HOURS).unwrap();
    let mut job = repo.lease_job(OWNER, 180).unwrap().unwrap();
    let bundle = StreamSniffer::extract_media_bundle(&job.url, 5).await.unwrap();
    let (mut streams, _) = split_other_stories(bundle.all_streams.clone(), &bundle.meta);
    for [master, level, ..] in levels {
        let at = |path: &str| streams.iter().position(|u| u.ends_with(path));
        assert!(at(level).is_none(), "a level beside its master: {streams:?}");
        let master = at(master).unwrap_or_else(|| panic!("the player's master was not seen: {streams:?}"));
        streams.insert(master + 1, format!("http://127.0.0.1:{port}{level}"));
    }
    let (cancel, probes) = (CancellationToken::new(), omni_broadcast::downloader::ProbeCache::new());
    let facts = article_facts(&engine, &probes, &job, &bundle.primary_stream, &streams, PageLook::of(&bundle), &cancel).await;
    queue_article_siblings(&repo, OWNER, &mut job, &bundle.primary_stream, &streams, &facts);
    let path = |u: &str| u.replace(&format!("http://127.0.0.1:{port}"), "");
    let offers = repo.get_job(job.id).unwrap().unwrap().candidates_json.map(|c| serde_json::from_str::<Vec<Offered>>(&c).unwrap()).unwrap_or_default();
    let queued = repo.get_all_jobs().unwrap().into_iter().filter(|j| j.id != job.id).map(|j| path(&j.url)).collect();
    [streams.iter().map(|u| path(u)).collect(), queued, offers.iter().map(|o| path(&o.url)).collect()]
}

const POST: &str = "<blockquote class=\"twitter-tweet\"><p>Δοκιμή</p><a href=\"https://twitter.com/someone/status/1900000000000000001\">1 Δεκεμβρίου</a></blockquote>";

/// "The first 2 videos" of an article with the site's own video and a post (P26.2): the post, never
/// a level of the first, which went out twice. The names are a Wowza server's.
#[tokio::test]
async fn a_count_never_takes_a_level_of_the_same_video_for_the_next_one() {
    let Some(bin) = tools(true) else { return };
    let dir = tempfile::tempdir().unwrap();
    let one = ["/mp4:web/one.mp4/playlist.m3u8", "/mp4:web/one.mp4/chunklist_w17.m3u8", "/mp4:web/one.mp4/init.mp4", "/mp4:web/one.mp4/part0.mp4"];
    let files = hls(&bin, dir.path(), 4, one).await;
    let [seen, queued, offered] = counted(&bin, dir.path(), 2, &[one], &format!("{}{POST}", hls_player(one)), files).await;
    assert!(seen.iter().any(|u| u == one[1]), "{seen:?}");
    assert_eq!(queued, ["https://x.com/someone/status/1900000000000000001"]);
    assert_eq!(offered, [one[1]]);
}

/// A player whose file is gone fills no count (P26.2): the next one of the article does. The job's
/// own video is the post.
#[tokio::test]
async fn a_count_passes_over_an_address_that_is_gone() {
    let Some(bin) = tools(true) else { return };
    let dir = tempfile::tempdir().unwrap();
    let files = vec![("/media/one.mp4", clip(&bin, dir.path(), 4).await)];
    let [seen, queued, offered] = counted(&bin, dir.path(), 2, &[], &format!("{}{}{POST}", video("gone"), video("one")), files).await;
    assert!(seen.iter().any(|u| u == "/media/gone.mp4"), "the dead file was not seen, so the test proves nothing: {seen:?}");
    assert_eq!((queued, offered), (vec!["/media/one.mp4".to_string()], vec!["/media/gone.mp4".to_string()]));
}

/// Two videos of the site's own (P26.2): the second one, for a count of 2 and for one of 3.
#[tokio::test]
async fn a_count_takes_the_sites_second_hls_video() {
    let Some(bin) = tools(true) else { return };
    let one = ["/v/clip1/master.m3u8", "/v/clip1/720p/index.m3u8", "/v/clip1/720p/init.mp4", "/v/clip1/720p/part0.mp4"];
    let two = ["/v/clip2/master.m3u8", "/v/clip2/720p/index.m3u8", "/v/clip2/720p/init.mp4", "/v/clip2/720p/part0.mp4"];
    for count in [2, 3] {
        let dir = tempfile::tempdir().unwrap();
        let mut files = hls(&bin, dir.path(), 4, one).await;
        files.extend(hls(&bin, dir.path(), 7, two).await);
        let [seen, queued, _] = counted(&bin, dir.path(), count, &[one, two], &format!("{}{}", hls_player(one), hls_player(two)), files).await;
        assert!(seen.iter().any(|u| u == two[1]), "{seen:?}");
        assert_eq!(queued, [two[0]], "count {count}");
    }
}

/// A cancel while the lengths are asked ends the asking at once and queues nothing.
#[tokio::test]
async fn a_cancel_while_the_lengths_are_asked_queues_nothing() {
    let Some(bin) = tools(false) else { return };
    let dir = tempfile::tempdir().unwrap();
    let port = site(Vec::new()).await;
    let repo = Repository::new(dir.path().join("omni.db")).unwrap();
    let engine = engine(&repo, &bin, dir.path());
    let mut job = leased(&repo, "https://www.example-news.gr/a/1");
    let streams: Vec<String> = (1..=3).map(|i| format!("http://127.0.0.1:{port}/hang/{i}.mp4")).collect();
    let own = omni_browser::sniffer::StreamMeta { in_article: Some(true), embedded: true, ..Default::default() };
    let meta = streams.iter().map(|u| (u.clone(), own)).collect();
    let cancel = CancellationToken::new();
    let probes = omni_broadcast::downloader::ProbeCache::new();
    let started = Instant::now();
    let stop = async {
        tokio::time::sleep(Duration::from_millis(500)).await;
        repo.cancel_job(job.id).unwrap();
        cancel.cancel();
    };
    let (facts, _) = tokio::join!(article_facts(&engine, &probes, &job, &streams[0], &streams, PageLook { meta: &meta, session: None }, &cancel), stop);
    assert!(started.elapsed() < Duration::from_secs(8), "{:?}", started.elapsed());
    assert!(!still_ours(&repo, job.id, OWNER));
    queue_article_siblings(&repo, OWNER, &mut job, &streams[0], &streams, &facts);
    assert_eq!(repo.get_all_jobs().unwrap().len(), 1);
    assert!(repo.get_job(job.id).unwrap().unwrap().candidates_json.is_none());
}

/// The run stops between the lengths and the queuing when it was cancelled meanwhile.
#[test]
fn both_routes_look_at_the_cancel_before_they_queue() {
    let src = include_str!("worker.rs").replace("\r\n", "\n");
    let parts: Vec<&str> = src.split(" = article_facts(engine, ").skip(1).collect();
    assert_eq!(parts.len(), 2);
    for p in parts {
        let gap = &p[..p.find("queue_article_siblings(").expect("the queuing")];
        assert!(gap.contains("if cancel.is_cancelled()"), "{gap}");
    }
}

#[test]
fn script_fed_players_are_placed_only_when_every_stream_has_its_element() {
    let u = |s: &str| format!("https://cdn.portal.example/{s}");
    let placed = |bare: usize, streams: &[String]| {
        let mut facts = omni_broadcast::article::Facts::new();
        place_script_fed_players(&ArticlePlayers { bare, streams: streams.to_vec(), ..Default::default() }, &mut facts);
        facts.values().filter(|f| f.embedded && f.in_article == Some(true)).count()
    };
    let two = [u("clip1/master.m3u8"), u("clip1/720p/index.m3u8"), u("clip2/master.m3u8")];
    assert_eq!(placed(2, &two), 3, "two videos, one of them with its rendition list");
    assert_eq!(placed(1, &two), 0, "one stream more than the players: which is the ad's is not known");
    assert_eq!(placed(0, &two[..1]), 0, "a visible video elsewhere on the page");
}

/// An unnamed player's stream is judged by the player's host, never by the server it is on.
#[test]
fn the_player_page_is_opened_only_when_nothing_of_the_player_was_read() {
    let (page, stream) = ("https://player.example-video.test/e/1".to_string(), "https://shared-cdn.example/x/master.m3u8".to_string());
    let frames = [page.clone(), stream.clone()];
    let of: std::collections::HashMap<String, String> = [(stream.clone(), page.clone())].into();
    let none = Default::default();
    assert_eq!(unread_frame_page(Some(&page), &frames[..1], &none), Some(page.clone()));
    assert_eq!(unread_frame_page(Some(&stream), &frames, &of), None);
    assert_eq!(unread_frame_page(None, &frames[..1], &none), Some(page.clone()), "all unreadable");
    assert_eq!(unread_frame_page(None, &frames, &of), None);
    assert_eq!(unread_frame_page(Some("https://x.com/i/status/1"), &frames[..1], &none), None);

    let src = include_str!("worker.rs");
    assert!(src.contains("primary_is_frame.then_some(PlayerSeen { page: &player_page, stream: &primary,"));
    assert!(src.contains("let player = PlayerSeen { page: &page, stream: &stream,"));
}

/// A child of `parent` at `url`, leased, with the length its video had when it was queued.
fn child(repo: &Repository, parent: i64, url: &str, index: &str, secs: f64) -> omni_core::models::Job {
    let mut j = NewJob::new(url, format!("{index}_ANNA_GIORTI"), "ANNA");
    j.keyword = "GIORTI".into();
    j.parent_job_id = Some(parent);
    let id = repo.enqueue(&j, DEFAULT_DEDUP_WINDOW_HOURS).unwrap().job_id();
    if secs > 0.0 {
        assert!(repo.set_expected_duration(id, secs).unwrap());
    }
    assert!(repo.lease_job_by_id(id, OWNER, 180).unwrap());
    repo.get_job(id).unwrap().unwrap()
}

/// A sibling whose signed address expired finds its own video in the article again, under the
/// new signature or in a new folder when its length agrees; never the article's first video,
/// whose file has the same name (review of P22.3: it aired twice).
#[tokio::test]
async fn an_expired_stream_is_found_again_in_its_article_and_never_another_video() {
    let Some(bin) = tools(true) else { return };
    let dir = tempfile::tempdir().unwrap();
    omni_browser::adblock::UnifiedAdBlocker::init(dir.path().join("adblock"));
    let at_src = |p: &str| format!("<video width=\"640\" height=\"360\" src=\"{{{{BASE}}}}{p}\"></video>");
    let (first, second) = (clip(&bin, dir.path(), 4).await, clip(&bin, dir.path(), 9).await);
    let port = site(vec![
        ("/a/story", page(&format!("{}{}", at_src("/media/clip1.mp4?token=new22222"), at_src("/media/clip2.mp4?token=new22222")), "")),
        ("/a/changed", page(&at_src("/media/111/clip.mp4"), "")),
        ("/a/moved", page(&at_src("/media/333/clip.mp4"), "")),
        ("/media/clip1.mp4", first.clone()),
        ("/media/clip2.mp4", second.clone()),
        ("/media/111/clip.mp4", first),
        ("/media/333/clip.mp4", second),
    ])
    .await;
    let at = |p: &str| format!("http://127.0.0.1:{port}{p}");
    let repo = Repository::new(dir.path().join("omni.db")).unwrap();
    let engine = engine(&repo, &bin, dir.path());
    let parent = leased(&repo, &at("/a/story"));
    let cancel = CancellationToken::new();
    let look = |job: omni_core::models::Job, article: String, allow: omni_core::net::CidrSet| {
        let (repo, engine, cancel) = (&repo, &engine, &cancel);
        async move { found_in_article_again(repo, engine, &job, OWNER, &article, &job.url.clone(), &allow, cancel).await }
    };

    let signed = child(&repo, parent.id, &at("/media/clip2.mp4?token=old11111"), "01B", 6.0);
    match look(signed.clone(), at("/a/story"), loopback()).await {
        Again::Found(b) => assert_eq!(b.primary_stream, at("/media/clip2.mp4?token=new22222")),
        _ => panic!("not found"),
    }
    // The lost file's name in another folder: the length tells its own from the first video's.
    let lost = child(&repo, parent.id, &at("/media/222/clip.mp4"), "01C", 9.0);
    assert!(matches!(look(lost.clone(), at("/a/changed"), loopback()).await, Again::No), "the article's first video was taken");
    match look(lost, at("/a/moved"), loopback()).await {
        Again::Found(b) => assert_eq!(b.primary_stream, at("/media/333/clip.mp4")),
        _ => panic!("not found under its new folder"),
    }
    let unknown = child(&repo, parent.id, &at("/media/444/clip.mp4"), "01D", 0.0);
    assert!(matches!(look(unknown, at("/a/moved"), loopback()).await, Again::No), "no length was recorded: a person decides");

    // An article on an internal address is not opened; a job that is gone stops.
    assert!(matches!(look(signed.clone(), at("/a/story"), omni_core::net::CidrSet::default()).await, Again::No));
    repo.cancel_job(signed.id).unwrap();
    cancel.cancel();
    assert!(matches!(look(signed, at("/a/story"), loopback()).await, Again::Stop));
}

#[test]
fn a_length_is_the_lost_videos_only_when_no_other_is_as_near() {
    assert!(is_its_length(Some(45.4), 45.0, &[20.0, 0.0]));
    assert!(!is_its_length(Some(46.1), 45.0, &[]), "over a second off");
    assert!(!is_its_length(Some(45.6), 45.0, &[46.0]), "nearer to another video");
    assert!(!is_its_length(None, 45.0, &[]));
    assert!(!is_its_length(Some(0.4), 0.0, &[]), "no length was recorded");
}

/// Review of P22.3: a manifest the page asked for while its element still shows a file: the file
/// is as likely the pre-roll, so it is no player of the article.
#[test]
fn a_file_beside_a_manifest_no_element_accounts_for_is_not_a_player() {
    use omni_broadcast::article::{facts_key, Facts, VideoFacts};
    let (spot, manifest) = ("https://cdn.portal.example/spot.mp4", "https://cdn.portal.example/story/master.m3u8");
    let own = VideoFacts { in_article: Some(true), embedded: true, ..Default::default() };
    let after = |bare: usize| {
        let mut facts: Facts = [(facts_key(spot), own)].into();
        place_script_fed_players(&ArticlePlayers { bare, streams: vec![manifest.into()], ..Default::default() }, &mut facts);
        (facts[&facts_key(spot)].embedded, facts.get(&facts_key(manifest)).is_some_and(|f| f.embedded))
    };
    assert_eq!(after(0), (false, false));
    assert_eq!(after(1), (true, true), "a script-fed element beside it accounts for the manifest");
    assert_eq!(after(2), (true, false), "one element more than the manifests: which is whose is not known");
}

/// Review of P22.3, the open point: a known player's frame that gives only a pre-roll file. Its
/// length is read from the downloaded file (P28.2).
#[tokio::test]
async fn a_known_players_short_file_waits_for_mcr_when_its_frame_asks_for_ads() {
    let Some(bin) = tools(false) else { return };
    let dir = tempfile::tempdir().unwrap();
    for (secs, video_ads, waits) in [(15, true, Some(Why::Short)), (40, true, None), (15, false, None)] {
        let file = dir.path().join(format!("sound{secs}.mp4"));
        let (picture, sound) = (format!("testsrc=duration={secs}:size=160x120:rate=10"), format!("sine=duration={secs}"));
        let args = ["-y", "-loglevel", "error", "-f", "lavfi", "-i", &picture, "-f", "lavfi", "-i", &sound, "-c:v", "libx264", "-pix_fmt", "yuv420p", "-c:a", "aac", &file.to_string_lossy()].map(str::to_string);
        let made = omni_core::process::run_capture(&bin.join("ffmpeg.exe"), args, Duration::from_secs(60)).await.unwrap();
        assert!(made.success, "{}", made.stderr_tail);
        let judged = auto_decision::judge_player(&PlayerEvidence {
            auto_approve: true,
            host: HostStanding::Approved,
            page: "https://player.example-video.test/e/1",
            stream: "https://cdn.example-video.test/spot.mp4",
            frame_pages: &[],
            picture_only: &[],
            page_on_other_articles: false,
            video_ads,
        });
        let Decision::Auto { min_secs } = judged else { panic!("{judged:?}") };
        let probe = omni_broadcast::probe::probe(&bin.join("ffprobe.exe"), &file).await.unwrap();
        assert_eq!(auto_decision::judge_source(&probe, min_secs), waits, "{secs} s, ads asked for: {video_ads}");
    }
}

// ------------------------------------------------------------------ the same video for a second journalist (P22.4)

struct Twice {
    _dir: tempfile::TempDir,
    root: PathBuf,
    repo: Repository,
    engine: Arc<BroadcastEngine>,
    /// ANNA's delivered job and its file in the archive.
    first: i64,
    archived: PathBuf,
    url: String,
    bin: PathBuf,
}

/// ANNA's job for a film is delivered and its source archived; the engine has no yt-dlp, so
/// whatever is delivered after this was not downloaded.
async fn delivered_once() -> Option<Twice> {
    let bin = tools(false)?;
    if !bin.join("bmxtranswrap.exe").is_file() {
        eprintln!("WARNING: skipping the reuse test -- no bmxtranswrap");
        return None;
    }
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().to_path_buf();
    omni_browser::adblock::UnifiedAdBlocker::init(root.join("adblock"));
    let film = clip(&bin, &root, 4).await;
    let port = site(vec![("/v/film.mp4", film.clone())]).await;
    let url = format!("http://127.0.0.1:{port}/v/film.mp4");
    let repo = Repository::new(root.join("omni.db")).unwrap();
    let day = root.join("archive").join("2026").join("12").join("21");
    std::fs::create_dir_all(&day).unwrap();
    std::fs::create_dir_all(root.join("watch")).unwrap();
    let archived = day.join("1_01_ANNA_GIORTI.mp4");
    std::fs::write(&archived, film).unwrap();
    let engine = Arc::new(
        BroadcastEngine::new(repo.clone(), root.join("no-yt-dlp.exe"), bin.join("ffmpeg.exe"), bin.join("ffprobe.exe"), bin.join("bmxtranswrap.exe"), root.join("temp"), root.join("watch"))
            .with_archive(Some(omni_core::archive::ArchiveSettings::new(root.join("archive"), 14))),
    );
    let first = leased(&repo, &url).id;
    assert!(repo.set_archived_source(first, OWNER, &archived.to_string_lossy()).unwrap());
    assert!(repo.finish(first, OWNER, JobStatus::Completed, None, None, None).unwrap());
    Some(Twice { _dir: dir, root, repo, engine, first, archived, url, bin })
}

impl Twice {
    /// ELENI's job for the same link, run to its end.
    async fn second(&self) -> (omni_core::models::Job, Vec<String>) {
        let mut j = NewJob::new(&self.url, "01_ELENI_GIORTI", "ELENI");
        j.keyword = "GIORTI".into();
        let id = self.repo.enqueue(&j, DEFAULT_DEDUP_WINDOW_HOURS).unwrap().job_id();
        let job = self.repo.lease_job(OWNER, 180).unwrap().unwrap();
        assert_eq!((job.id, job.same_video_as), (id, Some(self.first)));
        let ctx = repair::RepairCtx {
            repo: self.repo.clone(),
            cfg: repair::RepairCfg {
                mode: omni_core::config::RepairMode::Off,
                live: None,
                budget: Duration::from_secs(5),
                hold_hours: 24,
                held_max_bytes: 20 << 30,
                auto_deliver_after_approvals: 5,
                auto_approve: true,
                llm: repair::LlmCfg::default(),
                egress_allow: loopback(),
            },
            env: Arc::new(repair::RealEnv::new(self.engine.clone(), self.bin.join("ffprobe.exe"), self.root.join("no-yt-dlp.exe"), self.bin.join("ffmpeg.exe"))),
        };
        let health = HealthState::new();
        let canary = Arc::new(canary::CanaryEnv::new(self.repo.clone(), health.clone(), self.root.join("bin"), "stable".into()));
        run_job(&self.repo, &self.engine, OWNER, job, CancellationToken::new(), &self.root.join("evidence"), &ctx, &health, &canary).await.unwrap();
        let events = self.repo.get_job_events(id, 500).unwrap().into_iter().map(|e| e.message).collect();
        (self.repo.get_job(id).unwrap().unwrap(), events)
    }

    fn on_air(&self) -> Vec<String> {
        std::fs::read_dir(self.root.join("watch")).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect()
    }
}

/// Owner 2026-12-11: the second journalist's copy is made from the file already downloaded,
/// under their own name; the archive keeps its file, and the new job's own.
#[tokio::test]
async fn the_second_journalists_video_is_made_from_the_first_ones_file() {
    let Some(t) = delivered_once().await else { return };
    let before = std::fs::read(&t.archived).unwrap();
    let (job, events) = t.second().await;
    assert_eq!((job.status, job.extraction_method.as_deref()), (JobStatus::Completed, Some("reused")), "{events:?}");
    assert_eq!(t.on_air(), ["01_ELENI_GIORTI.mxf"]);
    assert!(events.contains(&format!("Same video as job #{}: using its downloaded file", t.first)), "{events:?}");
    assert_eq!(std::fs::read(&t.archived).unwrap(), before, "the archive's file was touched");
    assert!(!t.root.join("temp").join("jobs").join(job.id.to_string()).exists(), "the workspace was left");
}

/// Whatever is wrong with the file, the job downloads its link as ever: here there is no yt-dlp
/// to do it, so nothing is delivered, and nothing is said of the other job's file unless it was used.
#[tokio::test]
async fn a_file_that_cannot_be_used_again_leaves_the_usual_download() {
    let Some(t) = delivered_once().await else { return };
    std::fs::remove_file(&t.archived).unwrap();
    let (job, events) = t.second().await;
    assert_ne!(job.status, JobStatus::Completed);
    assert_eq!(job.extraction_method, None);
    assert!(!events.iter().any(|e| e.contains("Same video as job")), "{events:?}");
    assert!(t.on_air().is_empty());

    // A file that is no video: tried, then the download.
    let Some(t) = delivered_once().await else { return };
    std::fs::write(&t.archived, b"not a video").unwrap();
    let (job, events) = t.second().await;
    assert_ne!(job.status, JobStatus::Completed);
    assert_eq!(job.extraction_method, None, "the job is not left marked as reused");
    assert_eq!(job.error_code.as_deref().filter(|c| *c == "PROBE_FAILED"), None, "it ended with the download's failure: {events:?}");
    assert!(t.on_air().is_empty());
}

/// The first job was given another file since (outside the archive): never used.
#[tokio::test]
async fn a_path_outside_the_archive_is_never_used() {
    let Some(t) = delivered_once().await else { return };
    let outside = t.root.join("elsewhere.mp4");
    std::fs::rename(&t.archived, &outside).unwrap();
    rusqlite::Connection::open(t.root.join("omni.db"))
        .unwrap()
        .execute("UPDATE queue SET archived_source = ?1 WHERE id = ?2", rusqlite::params![outside.to_string_lossy(), t.first])
        .unwrap();
    let (job, _) = t.second().await;
    assert_ne!(job.status, JobStatus::Completed);
    assert!(t.on_air().is_empty() && outside.is_file());
}
