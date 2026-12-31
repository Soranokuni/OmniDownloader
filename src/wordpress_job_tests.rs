//! P23.5: a job whose page gives the browser no video of the story asks the
//! site's public WordPress interface once; a robot check in the page's place
//! is told as such. The real `run_job` and browser against invented pages on
//! the loopback; the interface's answer is a fake.
//! Skipped with a visible warning where the browser or `bin\` is missing.

use super::wordpress_try::{asks_wordpress, confirm, found_no_video, leave_siblings_alone, same_video, says_little};
use super::*;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

use async_trait::async_trait;
use omni_broadcast::pipeline::{DeliveryMode, RunOutcome};
use omni_broadcast::repair_gate::{Prober, Resolver};
use omni_browser::recipe::Fetcher;
use omni_browser::sniffer::{DiscoveredMedia, StreamMeta};
use omni_browser::wordpress::{Article, ArticleVideo};
use omni_browser::PageSnapshot;
use omni_core::models::{Job, NewJob};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const OWNER: &str = "w1";
pub(super) const CHECK: &str = "<!doctype html><html><head><meta name=\"robots\" content=\"noindex\"><title>Browser verification</title></head><body><h1>One moment</h1><p>Checking the visitor.</p></body></html>";
/// A page that is this answers with it.
const ERROR_500: &str = "500 Internal Server Error";
const ERROR_403: &str = "403 Forbidden";
const NAMED: &str = "(the site's public WordPress interface)";

/// What the interface answers.
enum Answer {
    Videos(Vec<String>),
    Nothing,
    Refused,
    Hangs,
}

/// The interface as a fake; anything the repair ladder would ask fails the test.
struct Wp {
    answer: Answer,
    asked: Mutex<Vec<String>>,
}

#[async_trait]
impl repair::Env for Wp {
    async fn article_videos(&self, url: &str) -> Result<Option<Article>> {
        self.asked.lock().unwrap().push(url.to_string());
        match &self.answer {
            Answer::Videos(v) => Ok(Some(Article {
                title: "Η &#8220;γιορτή&#8221; <em>του</em> χωριού".into(),
                videos: v.iter().map(|u| ArticleVideo { url: u.clone() }).collect(),
            })),
            Answer::Nothing => Ok(None),
            Answer::Refused => Err(anyhow::anyhow!("refused (HTTP 403)")),
            Answer::Hangs => std::future::pending().await,
        }
    }
    async fn diagnose(&self, _: &str, _: u64) -> Option<PageSnapshot> {
        panic!("the ladder opened the page")
    }
    fn fetcher(&self) -> &dyn Fetcher {
        panic!("the ladder asked for the fetcher")
    }
    fn prober(&self) -> &dyn Prober {
        panic!("the ladder asked for the prober")
    }
    fn resolver(&self) -> &dyn Resolver {
        panic!("the ladder asked for the resolver")
    }
    fn is_ad(&self, _: &str) -> bool {
        panic!("the ladder checked an ad")
    }
    async fn host_is_public(&self, _: &str, _: u16) -> bool {
        true
    }
    async fn download(&self, _: Job, _: &str, _: Option<String>, _: &CancellationToken, _: DeliveryMode) -> Result<RunOutcome> {
        panic!("the ladder downloaded")
    }
}

/// `page` at `/nea/mia-giorti/`, the files at their paths; how often the page was asked.
async fn site(page: String, files: Vec<(&'static str, Vec<u8>)>) -> (u16, Arc<AtomicUsize>) {
    site_with(page, Vec::new(), files).await
}

/// As [`site`], with the pages yt-dlp is given, one per request and then the last again.
async fn site_with(page: String, ytdl: Vec<String>, files: Vec<(&'static str, Vec<u8>)>) -> (u16, Arc<AtomicUsize>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let base = format!("http://127.0.0.1:{port}");
    let page = page.replace("{{BASE}}", &base);
    let ytdl: Vec<String> = ytdl.into_iter().map(|p| p.replace("{{BASE}}", &base)).collect();
    let (opened, shared) = (Arc::new(AtomicUsize::new(0)), Arc::new((page, files, ytdl, AtomicUsize::new(0))));
    let count = opened.clone();
    tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else { return };
            let (shared, count) = (shared.clone(), count.clone());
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
                let (status, kind, body) = if path == "/nea/mia-giorti/" {
                    count.fetch_add(1, Ordering::SeqCst);
                    // Only a browser says that it opens a document.
                    let page = if shared.2.is_empty() || head.to_ascii_lowercase().contains("sec-fetch-dest: document") {
                        &shared.0
                    } else {
                        let n = shared.3.fetch_add(1, Ordering::SeqCst);
                        &shared.2[n.min(shared.2.len() - 1)]
                    };
                    let status = [ERROR_500, ERROR_403].into_iter().find(|e| page == e).unwrap_or("200 OK");
                    (status, "text/html; charset=utf-8", page.clone().into_bytes())
                } else {
                    match shared.1.iter().find(|(p, _)| *p == path) {
                        Some((_, b)) => ("200 OK", if b.starts_with(b"<!doctype") { "text/html" } else { "video/mp4" }, b.clone()),
                        None => ("404 Not Found", "text/plain", Vec::new()),
                    }
                };
                let reply = format!("HTTP/1.1 {status}\r\nContent-Type: {kind}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len());
                let _ = sock.write_all(reply.as_bytes()).await;
                let _ = sock.write_all(&body).await;
                let _ = sock.shutdown().await;
            });
        }
    });
    (port, opened)
}

/// `[::1]` too: the allowance is the whole process's, and `player_job_tests` needs it beside these.
fn loopback() -> omni_core::net::CidrSet {
    omni_core::net::CidrSet::parse(&["127.0.0.0/8".to_string(), "::1/128".to_string()]).unwrap()
}

/// `bin\`, or `None` with a warning when it or the browser is missing.
fn tools() -> Option<PathBuf> {
    let bin = Path::new(env!("CARGO_MANIFEST_DIR")).join("bin");
    let there = ["ffmpeg.exe", "ffprobe.exe", "bmxtranswrap.exe", "yt-dlp.exe"].iter().all(|t| bin.join(t).is_file())
        && !omni_browser::browser::HeadlessBrowserManager::find_system_browsers().is_empty();
    if !there {
        eprintln!("WARNING: skipping the WordPress job test -- no browser or no bin tools");
        return None;
    }
    omni_core::egress_proxy::set_allow(loopback());
    Some(bin)
}

fn engine_of(repo: &Repository, root: &Path, bin: &Path, ytdl: PathBuf) -> BroadcastEngine {
    let tool = |t: &str| bin.join(t);
    BroadcastEngine::new(repo.clone(), ytdl, tool("ffmpeg.exe"), tool("ffprobe.exe"), tool("bmxtranswrap.exe"), root.join("temp"), root.join("watch"))
}

struct Rig {
    dir: tempfile::TempDir,
    repo: Repository,
    engine: Arc<BroadcastEngine>,
    env: Arc<Wp>,
    mode: RepairMode,
    id: i64,
}

impl Rig {
    /// `ytdl`: the yt-dlp of the engine (one that is missing makes every download fail).
    fn new(bin: &Path, ytdl: PathBuf, port: u16, answer: Answer) -> Rig {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        omni_browser::adblock::UnifiedAdBlocker::init(root.join("adblock"));
        std::fs::create_dir_all(root.join("watch")).unwrap();
        let repo = Repository::new(root.join("omni.db")).unwrap();
        let engine = Arc::new(engine_of(&repo, root, bin, ytdl));
        let mut j = NewJob::new(format!("http://127.0.0.1:{port}/nea/mia-giorti/"), "01_ANNA_GIORTI", "ANNA");
        j.keyword = "GIORTI".into();
        let id = repo.enqueue(&j, omni_core::repository::DEFAULT_DEDUP_WINDOW_HOURS).unwrap().job_id();
        Rig { dir, repo, engine, env: Arc::new(Wp { answer, asked: Mutex::default() }), mode: RepairMode::Hold, id }
    }

    async fn run(&self, cancel: CancellationToken) {
        let job = self.repo.lease_job(OWNER, 600).unwrap().expect("a job to lease");
        let ctx = repair::RepairCtx {
            repo: self.repo.clone(),
            cfg: repair::RepairCfg {
                mode: self.mode,
                live: None,
                budget: Duration::from_secs(5),
                hold_hours: 24,
                held_max_bytes: 20 << 30,
                auto_deliver_after_approvals: 5,
                auto_approve: true,
                llm: repair::LlmCfg::default(),
                egress_allow: loopback(),
            },
            env: self.env.clone(),
        };
        let root = self.dir.path();
        let health = HealthState::new();
        let canary = Arc::new(canary::CanaryEnv::new(self.repo.clone(), health.clone(), root.join("bin"), "stable".into()));
        run_job(&self.repo, &self.engine, OWNER, job, cancel, &root.join("evidence"), &ctx, &health, &canary).await.unwrap();
    }

    fn job(&self) -> Job {
        self.repo.get_job(self.id).unwrap().unwrap()
    }

    fn events(&self) -> Vec<String> {
        self.repo.get_job_events(self.id, 500).unwrap().into_iter().map(|e| e.message).collect()
    }

    /// A `bin\` of its own: the live yt-dlp, and a nightly build that was fetched just now and is none.
    fn with_a_nightly(&mut self, bin: &Path) {
        let own_bin = self.dir.path().join("bin");
        std::fs::create_dir_all(own_bin.join("yt-dlp.nightly")).unwrap();
        std::fs::copy(bin.join("yt-dlp.exe"), own_bin.join("yt-dlp.exe")).unwrap();
        std::fs::write(own_bin.join("yt-dlp.nightly").join("yt-dlp.exe"), b"not a program").unwrap();
        std::fs::write(own_bin.join(nightly_rung::STAGED_AT_MARKER), omni_core::timestamps::format(chrono::Utc::now())).unwrap();
        let engine = engine_of(&self.repo, self.dir.path(), bin, own_bin.join("yt-dlp.exe"));
        self.engine = Arc::new(engine.with_live_ytdl(Some(own_bin)).with_nightly_ytdl_try(true));
    }

    /// The files in the watchfolder.
    fn aired(&self) -> Vec<String> {
        std::fs::read_dir(self.dir.path().join("watch")).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect()
    }

    fn asked(&self) -> usize {
        self.env.asked.lock().unwrap().len()
    }
}

async fn clip(bin: &Path, dir: &Path, secs: u32) -> Vec<u8> {
    let out = dir.join(format!("{secs}.mp4"));
    let input = format!("testsrc=duration={secs}:size=160x120:rate=10");
    let args = ["-loglevel", "error", "-f", "lavfi", "-i", &input, "-c:v", "libx264", "-pix_fmt", "yuv420p", "-movflags", "+faststart", &out.to_string_lossy()].map(str::to_string);
    let made = omni_core::process::run_capture(&bin.join("ffmpeg.exe"), args, Duration::from_secs(60)).await.unwrap();
    assert!(made.success, "{}", made.stderr_tail);
    std::fs::read(out).unwrap()
}

/// KEY: the browser sees only the robot check; the article's text names two videos. The first is
/// delivered, the second becomes the job's sibling, as when the browser finds them.
#[tokio::test]
async fn the_articles_videos_behind_a_robot_check_come_from_its_public_text() {
    let Some(bin) = tools() else { return };
    let made = tempfile::tempdir().unwrap();
    let files = vec![("/media/one.mp4", clip(&bin, made.path(), 4).await), ("/media/two.mp4", clip(&bin, made.path(), 7).await)];
    let (port, opened) = site(CHECK.into(), files).await;
    let at = |f: &str| format!("http://127.0.0.1:{port}/media/{f}.mp4");
    let r = Rig::new(&bin, omni_core::dependencies::ytdl_exe_in(&bin), port, Answer::Videos(vec![at("one"), at("two")]));
    r.run(CancellationToken::new()).await;

    let (job, events) = (r.job(), r.events());
    assert_eq!((job.status, job.extraction_method.as_deref()), (JobStatus::Completed, Some("wordpress")), "{events:?}");
    assert!(events.contains(&format!("The article's text names 2 video(s) {NAMED}")), "{events:?}");
    let aired: Vec<String> =
        std::fs::read_dir(r.dir.path().join("watch")).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
    assert_eq!(aired, ["01A_ANNA_GIORTI.mxf"]);
    let others: Vec<(String, String, Option<i64>)> =
        r.repo.get_all_jobs().unwrap().into_iter().filter(|j| j.id != r.id).map(|j| (j.slug, j.url, j.parent_job_id)).collect();
    assert_eq!(others, [("01B_ANNA_GIORTI".to_string(), at("two"), Some(r.id))]);
    assert_eq!(r.asked(), 1);
    assert!(opened.load(Ordering::SeqCst) >= 1);
    assert_eq!(job.source_title.as_deref(), Some("Η “γιορτή” του χωριού"), "the desk does not see what the article is called");
}

/// A story video the browser found is never replaced: the interface is not asked.
#[tokio::test]
async fn a_story_video_the_browser_found_is_not_asked_about() {
    let Some(bin) = tools() else { return };
    let text = "Εφευρεμένο κείμενο για μια εφευρεμένη γιορτή σε ένα εφευρεμένο χωριό. ".repeat(5);
    let page = format!("<!doctype html><html><head><meta charset=\"utf-8\"><title>Δοκιμή</title></head><body><main><article><h1>Τίτλος</h1><p>{text}</p><video width=\"640\" height=\"360\" controls src=\"{{{{BASE}}}}/media/one.mp4\"></video></article></main></body></html>");
    let (port, _) = site(page, vec![("/media/one.mp4", vec![0; 32])]).await;
    let r = Rig::new(&bin, bin.join("no-yt-dlp.exe"), port, Answer::Videos(vec!["http://127.0.0.1:1/other.mp4".into()]));
    r.run(CancellationToken::new()).await;
    let events = r.events();
    assert!(events.contains(&format!("Sniffed stream: http://127.0.0.1:{port}/media/one.mp4")), "{events:?}");
    assert_eq!(r.asked(), 0);
    assert_eq!(r.job().extraction_method, None);
}

/// KEY: the robot check and nothing from the interface: SITE_CHECK, once. The page is not opened
/// again, the ladder (which panics here) is not started, nothing is remembered of the site.
#[tokio::test]
async fn a_robot_check_with_no_public_text_ends_as_site_check() {
    let Some(bin) = tools() else { return };
    for answer in [Answer::Nothing, Answer::Refused] {
        let (port, opened) = site(CHECK.into(), Vec::new()).await;
        let r = Rig::new(&bin, bin.join("no-yt-dlp.exe"), port, answer);
        r.run(CancellationToken::new()).await;
        let (job, events) = (r.job(), r.events());
        assert_eq!((job.status, job.error_code.as_deref()), (JobStatus::RequiresReview, Some("SITE_CHECK")), "{events:?}");
        assert!(events.contains(&ErrorCode::SiteCheck.hint_el().to_string()), "{events:?}");
        assert!(!events.iter().any(|e| e.starts_with("Evidence:")), "{events:?}");
        assert_eq!((r.asked(), opened.load(Ordering::SeqCst)), (1, 1), "asked once, the page opened once");
        assert_eq!(job.extraction_method, None);
        assert!(r.repo.get_site("127.0.0.1").unwrap().is_none(), "the site's health was touched");
        assert!(r.repo.latest_attempt(r.id).unwrap().is_none(), "a repair was opened");
        assert!(r.repo.lease_job(OWNER, 60).unwrap().is_none(), "it waits for a person, not for a retry");
    }
}

/// KEY: a robot check, and the video the interface names is no video: the job fails with the
/// download's own code. The checked page is not opened again and the ladder (a panic) not started.
#[tokio::test]
async fn a_failed_public_video_behind_a_robot_check_does_not_open_the_page_again() {
    let Some(bin) = tools() else { return };
    let player = b"<!doctype html><html><head><title>Player</title></head><body><p>Nothing.</p></body></html>".to_vec();
    let (port, _) = site(CHECK.into(), vec![("/media/player.html", player)]).await;
    let named = format!("http://127.0.0.1:{port}/media/player.html");
    let r = Rig::new(&bin, omni_core::dependencies::ytdl_exe_in(&bin), port, Answer::Videos(vec![named]));
    r.run(CancellationToken::new()).await;
    let (job, events) = (r.job(), r.events());
    assert_eq!((job.status, job.error_code.as_deref()), (JobStatus::RequiresReview, Some("UNSUPPORTED_URL")), "{events:?}");
    assert_eq!(job.extraction_method, None, "a failed way is not how the video was found");
    assert!(r.repo.latest_attempt(r.id).unwrap().is_none(), "a repair was opened");
}

/// A cancel while the interface is asked ends the run at once; the canceller's status stands.
#[tokio::test]
async fn a_cancel_while_the_interface_is_asked_writes_nothing() {
    let Some(bin) = tools() else { return };
    let (port, _) = site(CHECK.into(), Vec::new()).await;
    let r = Rig::new(&bin, bin.join("no-yt-dlp.exe"), port, Answer::Hangs);
    let cancel = CancellationToken::new();
    let stop = async {
        while r.asked() == 0 {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        r.repo.cancel_job(r.id).unwrap();
        cancel.cancel();
    };
    tokio::time::timeout(Duration::from_secs(120), async { tokio::join!(r.run(cancel.clone()), stop) }).await.expect("the run did not stop");
    assert_eq!((r.job().status, r.job().error_code), (JobStatus::Cancelled, None));
    assert!(!r.events().contains(&ErrorCode::SiteCheck.hint_el().to_string()));
}

/// A job that another worker holds, or that was cancelled, gets no verdict.
#[test]
fn the_site_check_verdict_is_the_lease_holders() {
    let dir = tempfile::tempdir().unwrap();
    let repo = Repository::new(dir.path().join("omni.db")).unwrap();
    let url = "https://www.seed.example/nea/mia-giorti/";
    let id = repo.enqueue(&NewJob::new(url, "01_ANNA_GIORTI", "ANNA"), 24).unwrap().job_id();
    repo.lease_job(OWNER, 600).unwrap().unwrap();
    let cancelled = CancellationToken::new();
    cancelled.cancel();
    finish_site_check(&repo, id, "another", url, &CancellationToken::new()).unwrap();
    finish_site_check(&repo, id, OWNER, url, &cancelled).unwrap();
    assert_eq!(repo.get_job(id).unwrap().unwrap().status, JobStatus::Running);
    finish_site_check(&repo, id, OWNER, url, &CancellationToken::new()).unwrap();
    assert_eq!(repo.get_job(id).unwrap().unwrap().error_code.as_deref(), Some("SITE_CHECK"));
}

const ARTICLE: &str = "https://www.seed.example/nea/mia-giorti/";

fn seen(streams: &[(&str, Option<StreamMeta>)]) -> DiscoveredMedia {
    DiscoveredMedia {
        primary_stream: streams[0].0.into(),
        all_streams: streams.iter().map(|(u, _)| u.to_string()).collect(),
        meta: streams.iter().filter_map(|(u, m)| m.map(|m| (u.to_string(), m))).collect(),
        user_agent: "UA".into(),
        referer: ARTICLE.into(),
        cookies: Some("a=b".into()),
        frame_of: Default::default(),
        players: Default::default(),
    }
}

#[test]
fn the_interface_is_asked_only_when_no_video_of_the_story_was_found() {
    let own = StreamMeta { in_article: Some(true), embedded: true, ..Default::default() };
    let outside = StreamMeta { in_article: Some(false), ..own };
    let link = StreamMeta { link: true, embedded: false, ..own };
    let card = StreamMeta { elsewhere: true, ..own };
    let frame = StreamMeta { frame: true, ..own };
    let ask = |url: &str, streams: &[(&str, Option<StreamMeta>)]| asks_wordpress(url, &Ok(seen(streams)), None);
    let (a, b) = ("https://www.youtube.com/watch?v=aRtIcLeVid1", "https://www.youtube.com/watch?v=aRtIcLeVid2");
    assert!(ask(ARTICLE, &[(a, Some(outside)), (b, Some(link))]) && ask(ARTICLE, &[(a, Some(card))]));
    for found in [Some(own), Some(frame), Some(StreamMeta { in_article: None, ..own }), None] {
        assert!(!ask(ARTICLE, &[(b, Some(outside)), (a, found)]), "{found:?}");
    }

    let nothing = || Err(anyhow::Error::from(omni_browser::BrowserError::NoStreamFound("x".into())));
    assert!(asks_wordpress(ARTICLE, &nothing(), Some(ARTICLE)));
    assert!(asks_wordpress(ARTICLE, &Err(omni_browser::BrowserError::Timeout("x".into()).into()), None));
    assert!(!asks_wordpress(ARTICLE, &Err(omni_browser::BrowserError::IsPhoto("x".into()).into()), None));
    assert!(!asks_wordpress(ARTICLE, &nothing(), Some("https://www.youtube.com/watch?v=aRtIcLeVid1")), "the page led to a platform");
    for url in ["https://x.com/seed/status/1900000000000000077", "https://cdn.seed.example/a.mp4", "https://we.tl/t-abc", "attachment://1/a.mp4"] {
        assert!(!asks_wordpress(url, &nothing(), None), "{url}");
    }
}

const PLAIN: &str = "<!doctype html><html><head><meta charset=\"utf-8\"><title>Δοκιμή</title></head><body><main><article><h1>Τίτλος</h1><p>Εφευρεμένο κείμενο.</p></article></main></body></html>";
/// The page as yt-dlp reads it: a video the browser is not shown.
const SCANNED: &str = "<!doctype html><html><head><meta charset=\"utf-8\"><title>Δοκιμή</title></head><body><video controls src=\"{{BASE}}/media/two.mp4\"></video></body></html>";

/// KEY: yt-dlp's own pick, listed by the page scan, comes first, as before P23.5: delivered, and
/// the interface is not asked.
#[tokio::test]
async fn the_page_scans_pick_comes_before_the_public_text() {
    let Some(bin) = tools() else { return };
    let made = tempfile::tempdir().unwrap();
    let files = vec![("/media/two.mp4", clip(&bin, made.path(), 4).await)];
    let (port, _) = site_with(PLAIN.into(), vec![SCANNED.into()], files).await;
    let r = Rig::new(&bin, omni_core::dependencies::ytdl_exe_in(&bin), port, Answer::Videos(vec!["https://www.youtube.com/watch?v=aRtIcLeVid1".into()]));
    r.run(CancellationToken::new()).await;
    let (job, events) = (r.job(), r.events());
    assert!(events.iter().any(|e| e == "The browser found no video; trying yt-dlp's own pick"), "{events:?}");
    assert_eq!((job.status, r.asked(), job.extraction_method), (JobStatus::Completed, 0, None), "{events:?}");
    assert_eq!(r.aired().len(), 1);
}

/// The scan's pick is gone: then the interface is asked, and its video is delivered.
#[tokio::test]
async fn the_public_text_is_asked_when_the_page_scans_pick_fails() {
    let Some(bin) = tools() else { return };
    let made = tempfile::tempdir().unwrap();
    let files = vec![("/media/one.mp4", clip(&bin, made.path(), 4).await)];
    let (port, _) = site_with(PLAIN.into(), vec![SCANNED.into()], files).await;
    let r = Rig::new(&bin, omni_core::dependencies::ytdl_exe_in(&bin), port, Answer::Videos(vec![format!("http://127.0.0.1:{port}/media/one.mp4")]));
    r.run(CancellationToken::new()).await;
    let (job, events) = (r.job(), r.events());
    let at = |s: &str| events.iter().position(|e| e.contains(s)).unwrap_or_else(|| panic!("{s}: {events:?}"));
    // Whichever way the history is ordered, both happened.
    assert_ne!(at("trying yt-dlp's own pick"), at(NAMED));
    assert_eq!((job.status, r.asked(), job.extraction_method.as_deref()), (JobStatus::Completed, 1, Some("wordpress")), "{events:?}");
    assert_eq!(r.aired().len(), 1);
}

/// KEY: the text's video is no video either: the nightly build's try of yt-dlp's own attempt
/// still happens, as it would have without the interface.
#[tokio::test]
async fn the_nightly_try_still_happens_after_the_public_texts_video_fails() {
    let Some(bin) = tools() else { return };
    let player = b"<!doctype html><html><head><title>Player</title></head><body><p>Nothing.</p></body></html>".to_vec();
    // The scan sees a video; the download that follows finds none.
    let (port, _) = site_with(PLAIN.into(), vec![SCANNED.into(), PLAIN.into()], vec![("/media/player.html", player)]).await;
    let mut r = Rig::new(&bin, bin.join("unused.exe"), port, Answer::Videos(vec![format!("http://127.0.0.1:{port}/media/player.html")]));
    r.with_a_nightly(&bin);
    // The repair ladder is not what this test is about.
    r.mode = RepairMode::Off;
    r.run(CancellationToken::new()).await;
    let events = r.events();
    assert!(events.iter().any(|e| e.contains(NAMED)), "{events:?}");
    assert!(events.iter().any(|e| e.starts_with("The video of the article's text could not be taken")), "{events:?}");
    assert!(events.iter().any(|e| e == nightly_rung::TRIED_EVENT), "{events:?}");
    assert_eq!(r.job().status, JobStatus::RequiresReview);
}

/// KEY: a video that a sibling job holds is taken neither by a second try of yt-dlp's own attempt
/// nor by the repair ladder: it would air twice.
#[test]
fn what_follows_the_texts_failure_never_takes_a_siblings_video() {
    let dir = tempfile::tempdir().unwrap();
    let repo = Repository::new(dir.path().join("omni.db")).unwrap();
    let id = repo.enqueue(&NewJob::new(ARTICLE, "01A_ANNA_GIORTI", "ANNA"), 24).unwrap().job_id();
    let (first, second) = ("https://www.youtube.com/watch?v=aRtIcLeVid1", "https://youtu.be/aRtIcLeVid2");
    let after = |url: &str| {
        let mut job = repo.get_job(id).unwrap().unwrap();
        (job.url, job.slug) = (url.to_string(), "01_ANNA_GIORTI".to_string());
        let own = nightly_rung::OwnAttempt { job, referer: None, code: ErrorCode::UnsupportedUrl, extractor: false };
        let mut not_for_repair = Vec::new();
        let own = leave_siblings_alone(&repo, id, ARTICLE, Some(own), &mut not_for_repair).unwrap();
        (own.map(|o| o.job.slug), not_for_repair)
    };
    let renamed = Some("01A_ANNA_GIORTI".to_string());
    assert_eq!(after(ARTICLE), (renamed.clone(), vec![]), "no sibling: repeated, under the job's name now");

    let mut sibling = NewJob::new(second, "01B_ANNA_GIORTI", "ANNA");
    sibling.parent_job_id = Some(id);
    repo.enqueue(&sibling, 24).unwrap();
    let held = vec![second.to_string()];
    assert_eq!(after(ARTICLE), (None, held.clone()), "the page itself may give the sibling's video");
    assert_eq!(after("https://www.youtube.com/watch?v=aRtIcLeVid2"), (None, held.clone()));
    assert_eq!(after(first), (renamed, held));
}

#[test]
fn a_page_that_failed_for_little_reason_says_the_texts_failure() {
    use ErrorCode::*;
    assert!([NoStreamFound, UnsupportedUrl, PipelineFailed, NoVideoOnPage].into_iter().all(says_little));
    assert!(![LoginRequired, VideoUnresolved, RepairExhausted, Network].into_iter().any(says_little));
    let err = |c: ErrorCode| -> Result<RunOutcome> { Err(anyhow::anyhow!("{}: x", c.as_str()).context(c.as_str())) };
    // A video that was made, waits, is live or too long is not looked for elsewhere.
    for c in [DeliveryFailed, LowDisk, SourceTooLong, LiveStream, IsPhoto, TranscodeFailed, ComplianceFailed] {
        assert!(!found_no_video(&err(c)), "{c}");
    }
    assert!(found_no_video(&err(NoStreamFound)) && found_no_video(&err(PageNotFound)) && !found_no_video(&Ok(RunOutcome::Held)));
}

#[test]
fn one_vimeo_video_has_one_key_whatever_its_address() {
    let all = ["https://vimeo.com/123456", "https://player.vimeo.com/video/123456?h=abc&dnt=1", "https://vimeo.com/123456/abc", "https://www.vimeo.com/123456#t=1"];
    for (a, b) in all.iter().flat_map(|a| all.iter().map(move |b| (a, b))) {
        assert!(same_video(a, b), "{a} {b}");
    }
    assert!(!same_video(all[0], "https://player.vimeo.com/video/1234567") && !same_video(all[0], "https://vimeo.com/channels/123456"));
    assert!(same_video("https://youtu.be/aRtIcLeVid1", "https://www.youtube.com/embed/aRtIcLeVid1?rel=0"));
}

/// The text's word marks a video that was seen, and does nothing else.
#[test]
fn a_confirmation_only_marks_what_the_browser_saw() {
    let outside = StreamMeta { in_article: Some(false), embedded: true, ..Default::default() };
    let card = StreamMeta { elsewhere: true, ..outside };
    let yt = |id: &str| format!("https://www.youtube.com/watch?v={id}");
    let (side, own, other) = (yt("sIdEbAr0001"), yt("aRtIcLeVid1"), yt("oThErStOrY1"));
    let before = seen(&[(&side, Some(outside)), (&own, Some(outside)), (&other, Some(card))]);
    let named = ["https://youtu.be/aRtIcLeVid1", "https://youtu.be/oThErStOrY1", "https://youtu.be/nOtSeEn0001"].map(str::to_string);
    let mut m = before.clone();
    let without_own = [side.clone(), other.clone()];
    assert_eq!(confirm(&mut m, &without_own, &named), 0, "the site's furniture was marked as the story's");
    let pool = m.all_streams.clone();
    assert_eq!(confirm(&mut m, &pool, &named), 1);
    assert_eq!((&m.all_streams, &m.primary_stream), (&before.all_streams, &before.primary_stream));
    assert_eq!(m.meta[&own], StreamMeta { in_article: Some(true), ..outside });
    assert_eq!((m.meta[&side], m.meta[&other], m.meta.len()), (outside, card, 3));
}

const TEXT: &str = "Εφευρεμένο κείμενο για μια εφευρεμένη γιορτή σε ένα εφευρεμένο χωριό. ";

/// A page whose story has text only; `aside` is in a column beside it, `card` in its text.
fn page_with(aside: &str, card: &str) -> String {
    format!("<!doctype html><html><head><meta charset=\"utf-8\"><title>Δοκιμή</title></head><body><main><article><h1>Τίτλος</h1><div class=\"entry-content\"><p>{}</p>{card}</div></article></main><aside>{aside}</aside></body></html>", TEXT.repeat(8))
}

fn player(file: &str) -> String {
    format!("<video width=\"640\" height=\"360\" controls src=\"{{{{BASE}}}}/media/{file}.mp4\"></video>")
}

/// The clip the browser's first find is, and another one.
async fn clips(bin: &Path) -> Vec<(&'static str, Vec<u8>)> {
    let made = tempfile::tempdir().unwrap();
    vec![("/media/one.mp4", clip(bin, made.path(), 4).await), ("/media/two.mp4", clip(bin, made.path(), 7).await)]
}

fn at(port: u16, file: &str) -> String {
    format!("http://127.0.0.1:{port}/media/{file}.mp4")
}

impl Rig {
    /// The video the job's download took, by its history.
    fn took(&self, url: &str) -> bool {
        self.events().contains(&format!("Sniffed stream: {url}"))
    }

    /// Another article of the site showed this video this week, so it is the site's furniture.
    fn seen_in_another_article(&self, port: u16, url: &str) {
        let page = format!("http://127.0.0.1:{port}/nea/triti-istoria/");
        site_memory::screen_sniff(&self.repo, &page, None, &[url.to_string()], false, |_| false);
    }
}

/// KEY: two videos beside the story; the text names the second. It is delivered as the story's.
#[tokio::test]
async fn a_video_seen_outside_the_article_that_the_text_names_is_the_storys() {
    let Some(bin) = tools() else { return };
    let (port, _) = site(page_with(&(player("one") + &player("two")), ""), clips(&bin).await).await;
    let r = Rig::new(&bin, omni_core::dependencies::ytdl_exe_in(&bin), port, Answer::Videos(vec![at(port, "two")]));
    r.run(CancellationToken::new()).await;
    let events = r.events();
    assert_eq!((r.job().status, r.asked(), r.aired().len()), (JobStatus::Completed, 1, 1), "{events:?}");
    assert!(r.took(&at(port, "two")), "{events:?}");
}

/// The text names a video the browser did not see: the job ends exactly as if nobody had asked.
#[tokio::test]
async fn a_text_that_names_another_video_changes_nothing() {
    let Some(bin) = tools() else { return };
    let mut ends = Vec::new();
    for named in [true, false] {
        let (port, _) = site(page_with(&player("one"), ""), clips(&bin).await).await;
        let answer = if named { Answer::Videos(vec![at(port, "two")]) } else { Answer::Nothing };
        let r = Rig::new(&bin, omni_core::dependencies::ytdl_exe_in(&bin), port, answer);
        r.run(CancellationToken::new()).await;
        assert!(r.took(&at(port, "one")), "{:?}", r.events());
        let events: Vec<String> = r.events().into_iter().filter(|e| !e.contains('%')).map(|e| e.replace(&port.to_string(), "PORT")).collect();
        let job = r.job();
        ends.push((job.status, job.error_code, job.extraction_method, job.slug, r.aired(), r.repo.get_all_jobs().unwrap().len(), events.len()));
    }
    assert_eq!(ends[0], ends[1]);
    assert_eq!(ends[0].0, JobStatus::Completed);
}

/// KEY (P21.5): the page's only video is another article's card, and the text holds it too.
#[tokio::test]
async fn another_articles_card_is_not_delivered_through_the_text() {
    let Some(bin) = tools() else { return };
    let card = format!("<div class=\"read-also\"><a href=\"/nea/mia-alli-megali-istoria/\"><img width=\"300\" height=\"200\" alt=\"\"></a>{}</div>", player("one"));
    let (port, _) = site(page_with("", &card), clips(&bin).await).await;
    let mut r = Rig::new(&bin, bin.join("no-yt-dlp.exe"), port, Answer::Videos(vec![at(port, "one")]));
    // The ladder may look into such a page, as before: what it finds waits for MCR.
    r.mode = RepairMode::Off;
    r.run(CancellationToken::new()).await;
    let events = r.events();
    assert_eq!(r.asked(), 1, "{events:?}");
    assert!(events.iter().any(|e| e.starts_with("Video of another article on the page, not taken")), "{events:?}");
    assert!(!events.iter().any(|e| e.contains(NAMED)), "{events:?}");
    assert_eq!((r.aired(), r.repo.get_all_jobs().unwrap().len()), (Vec::<String>::new(), 1), "{events:?}");
    assert_eq!(r.job().status, JobStatus::RequiresReview);
}

/// The site's promo is not the story, though the text names it.
#[tokio::test]
async fn the_sites_furniture_is_not_taken_though_the_text_names_it() {
    let Some(bin) = tools() else { return };
    let (port, _) = site(page_with(&player("one"), ""), clips(&bin).await).await;
    let mut r = Rig::new(&bin, bin.join("no-yt-dlp.exe"), port, Answer::Videos(vec![at(port, "one")]));
    r.mode = RepairMode::Off;
    r.seen_in_another_article(port, &at(port, "one"));
    r.run(CancellationToken::new()).await;
    let events = r.events();
    assert!(events.iter().any(|e| e.contains("other articles")), "{events:?}");
    assert!(!r.took(&at(port, "one")) && !events.iter().any(|e| e.starts_with("Video of the article's text")), "{events:?}");
    assert_eq!((r.job().status, r.aired().len(), r.asked()), (JobStatus::RequiresReview, 0, 1), "{events:?}");
}

/// KEY: a promo and another video beside the story, and the text names the promo: the other video is
/// delivered, as when nobody had asked (a story's video in the page's header is in no text).
#[tokio::test]
async fn a_promo_in_the_text_does_not_push_the_other_video_out() {
    let Some(bin) = tools() else { return };
    let (port, _) = site(page_with(&(player("one") + &player("two")), ""), clips(&bin).await).await;
    let r = Rig::new(&bin, omni_core::dependencies::ytdl_exe_in(&bin), port, Answer::Videos(vec![at(port, "one")]));
    r.seen_in_another_article(port, &at(port, "one"));
    r.run(CancellationToken::new()).await;
    let events = r.events();
    assert_eq!((r.job().status, r.asked(), r.aired().len()), (JobStatus::Completed, 1, 1), "{events:?}");
    assert!(r.took(&at(port, "two")) && !r.took(&at(port, "one")), "{events:?}");
}

/// The browser went first and met a robot check, then the site refused yt-dlp (403): tried again
/// later, as every refusal is.
#[tokio::test]
async fn a_refusal_behind_a_robot_check_keeps_its_retries() {
    let Some(bin) = tools() else { return };
    let (port, _) = site_with(CHECK.into(), vec![SCANNED.into(), ERROR_403.into()], clips(&bin).await).await;
    let r = Rig::new(&bin, omni_core::dependencies::ytdl_exe_in(&bin), port, Answer::Nothing);
    r.run(CancellationToken::new()).await;
    let (job, events) = (r.job(), r.events());
    assert_eq!((job.status, job.error_code.as_deref()), (JobStatus::Pending, Some("HTTP_403")), "{events:?}");
}

/// KEY: the browser saw only the site's promo and yt-dlp's scan had listed a video: that pick is
/// delivered, as before, whatever the text names.
#[tokio::test]
async fn yt_dlps_pick_is_delivered_when_only_furniture_was_seen() {
    let Some(bin) = tools() else { return };
    let (port, _) = site_with(page_with(&player("one"), ""), vec![SCANNED.into()], clips(&bin).await).await;
    let r = Rig::new(&bin, omni_core::dependencies::ytdl_exe_in(&bin), port, Answer::Videos(vec![at(port, "gone")]));
    r.seen_in_another_article(port, &at(port, "one"));
    r.run(CancellationToken::new()).await;
    let (job, events) = (r.job(), r.events());
    assert!(events.iter().any(|e| e == "The browser found no video; trying yt-dlp's own pick"), "{events:?}");
    assert_eq!((job.status, job.extraction_method, r.aired().len()), (JobStatus::Completed, None, 1), "{events:?}");
}

/// KEY: yt-dlp's own attempt failed first, the browser took a video outside the article and that
/// failed too: no nightly try there before P23.5, and none now, also when the text's video fails.
#[tokio::test]
async fn no_nightly_try_after_a_video_outside_the_article_was_taken() {
    let Some(bin) = tools() else { return };
    let no_video = || b"<!doctype html><html><head><title>Player</title></head><body><p>Nothing.</p></body></html>".to_vec();
    let files = vec![("/media/one.mp4", no_video()), ("/media/player.html", no_video())];
    // The scan is refused, so yt-dlp's download of the page comes first, and finds no video.
    let (port, _) = site_with(page_with(&player("one"), ""), vec![ERROR_500.into(), PLAIN.into()], files).await;
    let mut r = Rig::new(&bin, bin.join("unused.exe"), port, Answer::Videos(vec![format!("http://127.0.0.1:{port}/media/player.html")]));
    r.with_a_nightly(&bin);
    r.mode = RepairMode::Off;
    r.run(CancellationToken::new()).await;
    let events = r.events();
    assert!(events.iter().any(|e| e.starts_with("Direct download failed; sniffing")), "yt-dlp went first: {events:?}");
    assert!(r.took(&at(port, "one")), "{events:?}");
    assert!(events.iter().any(|e| e.starts_with("The video of the article's text could not be taken")), "{events:?}");
    assert!(!events.iter().any(|e| e == nightly_rung::TRIED_EVENT), "{events:?}");
    assert_eq!((r.job().status, r.aired().len()), (JobStatus::RequiresReview, 0));
}

/// KEY: the text's video is gone for good. The page's own failure still gets its second look, as
/// without the text; the job then says what the article's video said.
#[tokio::test]
async fn the_texts_final_failure_does_not_stop_the_pages_second_look() {
    let Some(bin) = tools() else { return };
    let (port, _) = site(PLAIN.into(), Vec::new()).await;
    let mut r = Rig::new(&bin, omni_core::dependencies::ytdl_exe_in(&bin), port, Answer::Videos(vec![at(port, "gone")]));
    r.mode = RepairMode::Off;
    r.run(CancellationToken::new()).await;
    let (job, events) = (r.job(), r.events());
    assert!(events.iter().any(|e| e.starts_with("Evidence:")), "{events:?}");
    assert_eq!((job.status, job.error_code.as_deref()), (JobStatus::RequiresReview, Some("PAGE_NOT_FOUND")), "{events:?}");
}

/// KEY (with P23.3): a long video the text names waits for the desk like any other. It is no
/// failed try: the page's failure does not go on, and the chosen piece is made from the kept file.
#[tokio::test]
async fn a_long_video_of_the_public_text_waits_for_the_desk() {
    use omni_core::clip::{ClipDecision, Cut};
    use omni_core::config::{ClipConfig, LiveClip};
    let Some(bin) = tools() else { return };
    let made = tempfile::tempdir().unwrap();
    let (port, opened) = site(CHECK.into(), vec![("/media/one.mp4", clip(&bin, made.path(), 6).await)]).await;
    let named = format!("http://127.0.0.1:{port}/media/one.mp4");
    let mut r = Rig::new(&bin, omni_core::dependencies::ytdl_exe_in(&bin), port, Answer::Videos(vec![named]));
    let engine = engine_of(&r.repo, r.dir.path(), &bin, omni_core::dependencies::ytdl_exe_in(&bin));
    r.engine = Arc::new(engine.with_max_source_secs(3.0).with_clip_gate(LiveClip::new(ClipConfig { ask_over_mins: 180 })));
    r.run(CancellationToken::new()).await;
    let (job, events) = (r.job(), r.events());
    assert_eq!((job.status, job.error_code.as_deref()), (JobStatus::RequiresReview, Some("LONG_VIDEO")), "{events:?}");
    assert!(r.aired().is_empty(), "it went out unasked");
    assert!(!events.iter().any(|e| e.contains("could not be taken")), "{events:?}");

    let seen = opened.load(Ordering::SeqCst);
    assert!(r.repo.decide_clip(r.id, ClipDecision::Piece(Cut::new(1000, 3000, 3000).unwrap()), "anna").unwrap());
    r.run(CancellationToken::new()).await;
    let (job, events) = (r.job(), r.events());
    assert_eq!(job.status, JobStatus::Completed, "{events:?}");
    assert_eq!(r.aired().len(), 1);
    assert_eq!((r.asked(), opened.load(Ordering::SeqCst)), (1, seen), "the kept file was not used");
}
