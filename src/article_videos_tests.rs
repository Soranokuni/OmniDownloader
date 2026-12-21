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

fn loopback() -> omni_core::net::CidrSet {
    omni_core::net::CidrSet::parse(&["127.0.0.0/8".to_string(), "::1/128".to_string()]).unwrap()
}

/// A site answering `GET` from `files` (path without its query); `/hang` never answers.
async fn site(files: Vec<(&'static str, Vec<u8>)>) -> u16 {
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
fn tools(browser: bool) -> Option<PathBuf> {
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

async fn clip(bin: &Path, dir: &Path, secs: u32) -> Vec<u8> {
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
/// 01A, 01B, 01C by itself; the sidebar's and the other story's give no job.
#[tokio::test]
async fn an_article_with_three_own_videos_queues_exactly_its_three() {
    let Some(bin) = tools(true) else { return };
    let dir = tempfile::tempdir().unwrap();
    omni_browser::adblock::UnifiedAdBlocker::init(dir.path().join("adblock"));
    let mut files = Vec::new();
    for (path, secs) in [("/media/one.mp4", 4), ("/media/two.mp4", 7), ("/media/three.mp4", 10), ("/media/side.mp4", 13), ("/media/card.mp4", 16)] {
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
        place_script_fed_players(&ArticlePlayers { bare, streams: streams.to_vec() }, &mut facts);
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
    assert!(src.contains("let (trust, frame_host) = frame_trust(repo, job_id, primary_is_frame, &player_page);"));
    assert!(src.contains("let (trust, host) = frame_trust(repo, job_id, true, &page);"));
}

/// A sibling whose signed address expired finds its own video in the article again, under the
/// new signature; when the article no longer shows it, never another one.
#[tokio::test]
async fn an_expired_stream_is_found_again_in_its_article_and_never_another_video() {
    let Some(_) = tools(true) else { return };
    let dir = tempfile::tempdir().unwrap();
    omni_browser::adblock::UnifiedAdBlocker::init(dir.path().join("adblock"));
    let signed = |n: &str| format!("<video width=\"640\" height=\"360\" src=\"{{{{BASE}}}}/media/{n}.mp4?token=new22222\"></video>");
    let port = site(vec![
        ("/a/story", page(&format!("{}{}", signed("clip1"), signed("clip2")), "")),
        ("/a/changed", page(&signed("clip1"), "")),
        ("/media/clip1.mp4", vec![0; 32]),
        ("/media/clip2.mp4", vec![0; 32]),
    ])
    .await;
    let repo = Repository::new(dir.path().join("omni.db")).unwrap();
    let job = leased(&repo, "https://www.example-news.gr/a/1");
    let at = |p: &str| format!("http://127.0.0.1:{port}{p}");
    let (lost, cancel) = (at("/media/clip2.mp4?token=old11111"), CancellationToken::new());
    match found_in_article_again(&repo, job.id, OWNER, &at("/a/story"), &lost, &loopback(), &cancel).await {
        Again::Found(b) => assert_eq!(b.primary_stream, at("/media/clip2.mp4?token=new22222")),
        _ => panic!("not found"),
    }
    assert!(matches!(found_in_article_again(&repo, job.id, OWNER, &at("/a/changed"), &lost, &loopback(), &cancel).await, Again::No));
    // An article on an internal address is not opened; a job that is gone stops.
    let none = omni_core::net::CidrSet::default();
    assert!(matches!(found_in_article_again(&repo, job.id, OWNER, &at("/a/story"), &lost, &none, &cancel).await, Again::No));
    repo.cancel_job(job.id).unwrap();
    cancel.cancel();
    assert!(matches!(found_in_article_again(&repo, job.id, OWNER, &at("/a/story"), &lost, &loopback(), &cancel).await, Again::Stop));
}
