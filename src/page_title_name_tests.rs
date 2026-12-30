//! P21.4b: a mail video that only its link (or nothing) named takes its page's
//! title when a worker starts it, once, before extraction. Driven through
//! `run_job` with a real Repository; the titles and yt-dlp are fakes, and a
//! trigger refuses the move to DOWNLOAD (as a lease lost there would), so no
//! run reaches the network. Every name and address is invented.

use super::*;
use std::collections::HashMap;
use std::path::PathBuf;

use async_trait::async_trait;
use omni_broadcast::downloader::LinkInfo;
use omni_broadcast::pipeline::{DeliveryMode, RunOutcome};
use omni_broadcast::repair_gate::{Prober, Resolver};
use omni_browser::recipe::Fetcher;
use omni_browser::PageSnapshot;
use omni_core::models::{Job, NewJob};

const OWNER: &str = "host:1:1";
const ARTICLE: &str = "https://www.protothema.gr/world/article/1/fortigo-30-tonon-epese-pano-se-estiatorio-sto-pouket/";
/// The page's own title, clutter and all (P21.4's fixture).
const HEADLINE: &str = "Φορτηγό 30 τόνων έπεσε πάνω σε εστιατόριο στο Πουκέτ - Οκτώ τραυματίες - Δείτε βίντεο | protothema.gr";
const URL_SLUG: &str = "01_PAPADAKI_FORTIGOTONON";
const TITLE_SLUG: &str = "01_PAPADAKI_FORTIGOPOUKET";

/// Page titles from a table, yt-dlp's title scripted; every other call fails the test.
struct TitleEnv {
    titles: HashMap<String, omni_email::link_titles::LinkInfo>,
    probe_title: Option<String>,
    probes: Mutex<Vec<String>>,
    /// Where [`remember_source_title`] asks (P23.2).
    beside: omni_email::link_titles::TitleSource,
}

#[async_trait]
impl repair::Env for TitleEnv {
    async fn diagnose(&self, _: &str, _: u64) -> Option<PageSnapshot> {
        panic!("the naming opened a browser")
    }
    fn fetcher(&self) -> &dyn Fetcher {
        panic!("the naming asked for the fetcher")
    }
    fn prober(&self) -> &dyn Prober {
        panic!("the naming asked for the prober")
    }
    fn resolver(&self) -> &dyn Resolver {
        panic!("the naming asked for the resolver")
    }
    fn is_ad(&self, _: &str) -> bool {
        panic!("the naming checked an ad")
    }
    async fn host_is_public(&self, _: &str, _: u16) -> bool {
        true
    }
    async fn ytdl_probe(&self, url: &str, _: Duration) -> std::result::Result<LinkInfo, String> {
        self.probes.lock().unwrap().push(url.to_string());
        match &self.probe_title {
            Some(t) => Ok(LinkInfo { extractor: "generic".into(), title: Some(t.clone()), duration_secs: None, formats: 1, ..Default::default() }),
            None => Err("yt-dlp found no video".into()),
        }
    }
    fn titles(&self) -> omni_email::link_titles::TitleSource {
        omni_email::link_titles::TitleSource::Fixed(self.titles.clone())
    }
    fn source_titles(&self) -> Option<omni_email::link_titles::TitleSource> {
        (!matches!(self.beside, omni_email::link_titles::TitleSource::Web)).then(|| self.beside.clone())
    }
    async fn download(&self, _: Job, _: &str, _: Option<String>, _: &CancellationToken, _: DeliveryMode) -> Result<RunOutcome> {
        panic!("the naming downloaded")
    }
}

struct Rig {
    _dir: tempfile::TempDir,
    root: PathBuf,
    repo: Repository,
    engine: Arc<BroadcastEngine>,
    env: Arc<TitleEnv>,
}

/// `titles`: the page titles by link; `probe_title`: what yt-dlp says.
fn rig(titles: &[(&str, &str)], probe_title: Option<&str>) -> Rig {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().to_path_buf();
    let repo = Repository::new(root.join("omni.db")).unwrap();
    let engine = BroadcastEngine::new(
        repo.clone(),
        root.join("no-yt-dlp.exe"),
        root.join("no-ffmpeg.exe"),
        root.join("no-ffprobe.exe"),
        root.join("no-bmx.exe"),
        root.join("temp"),
        root.join("watch"),
    );
    // A waiting delivery fails at once (DELIVERY_FAILED), never touching a watchfolder.
    engine.stop_new_deliveries();
    // The run stops where the download would start; each attempt is counted.
    let conn = rusqlite::Connection::open(root.join("omni.db")).unwrap();
    conn.execute_batch(
        "CREATE TABLE download_reached (job_id INTEGER);
         CREATE TRIGGER no_download BEFORE UPDATE OF stage ON queue WHEN NEW.stage = 'DOWNLOAD'
         BEGIN INSERT INTO download_reached VALUES (NEW.id); SELECT RAISE(IGNORE); END;",
    )
    .unwrap();
    let env = Arc::new(TitleEnv {
        titles: titles.iter().map(|(u, t)| (u.to_string(), (*t).into())).collect(),
        probe_title: probe_title.map(String::from),
        probes: Mutex::new(Vec::new()),
        beside: Default::default(),
    });
    Rig { _dir: dir, root, repo, engine: Arc::new(engine), env }
}

impl Rig {
    fn ctx(&self) -> repair::RepairCtx {
        repair::RepairCtx {
            repo: self.repo.clone(),
            cfg: repair::RepairCfg {
                mode: RepairMode::Off,
                live: None,
                budget: Duration::from_secs(5),
                hold_hours: 24,
                held_max_bytes: 20 << 30,
                auto_deliver_after_approvals: 5,
                auto_approve: true,
                llm: repair::LlmCfg::default(),
                egress_allow: Default::default(),
            },
            env: self.env.clone(),
        }
    }

    /// A mail job for PAPADAKI named FORTIGOTONON, its keyword from `source`.
    fn queue(&self, url: &str, source: Option<&str>) -> i64 {
        let mut new = NewJob::new(url, URL_SLUG, "PAPADAKI");
        new.keyword = "FORTIGOTONON".into();
        new.keyword_source = source.map(String::from);
        new.email_source = Some("a.papadaki@example.gr".into());
        self.repo.enqueue(&new, omni_core::repository::DEFAULT_DEDUP_WINDOW_HOURS).unwrap().job_id()
    }

    fn sql(&self, sql: &str, p: impl rusqlite::Params) {
        rusqlite::Connection::open(self.root.join("omni.db")).unwrap().execute(sql, p).unwrap();
    }

    fn lease(&self, id: i64) -> Job {
        let job = self.repo.lease_job(OWNER, 600).unwrap().expect("a job to lease");
        assert_eq!(job.id, id);
        job
    }

    async fn run(&self, job: Job) {
        let health = HealthState::new();
        let canary = Arc::new(canary::CanaryEnv::new(self.repo.clone(), health.clone(), self.root.join("bin"), "stable".into()));
        run_job(&self.repo, &self.engine, OWNER, job, CancellationToken::new(), &self.root.join("evidence"), &self.ctx(), &health, &canary)
            .await
            .unwrap();
    }

    fn row(&self, id: i64) -> Job {
        self.repo.get_job(id).unwrap().unwrap()
    }

    fn events(&self, id: i64) -> Vec<String> {
        self.repo.get_job_events(id, 500).unwrap().into_iter().map(|e| e.message).collect()
    }

    fn reached_download(&self, id: i64) -> bool {
        rusqlite::Connection::open(self.root.join("omni.db"))
            .unwrap()
            .query_row("SELECT COUNT(*) FROM download_reached WHERE job_id = ?1", [id], |r| r.get::<_, i64>(0))
            .unwrap()
            > 0
    }

    fn probes(&self) -> Vec<String> {
        self.env.probes.lock().unwrap().clone()
    }
}

#[tokio::test]
async fn a_url_named_mail_video_takes_its_page_title_before_extraction() {
    let r = rig(&[(ARTICLE, HEADLINE)], Some("unused"));
    let id = r.queue(ARTICLE, Some("url"));
    r.run(r.lease(id)).await;

    let row = r.row(id);
    assert_eq!(row.slug, TITLE_SLUG, "the headline names the video");
    assert_eq!(row.keyword, "FORTIGOPOUKET");
    assert_eq!(row.source_title.as_deref(), Some("Φορτηγό 30 τόνων έπεσε πάνω σε εστιατόριο στο Πουκέτ - Οκτώ τραυματίες"), "kept for the desk");
    assert_eq!(row.keyword_source.as_deref(), Some("page_title"), "once: a retry does not ask again");
    assert_eq!(row.index_str, "1", "the number stays");
    assert!(!row.human_touched, "the worker's naming is not a person's");
    let line = format!("Named from the page title: {URL_SLUG} -> {TITLE_SLUG}");
    assert!(r.events(id).contains(&line), "{:?}", r.events(id));
    assert!(r.events(id).iter().all(|e| !e.contains("Φορτηγό") && !e.contains("protothema")), "slugs only: {:?}", r.events(id));
    assert!(r.probes().is_empty(), "the page's title answered; yt-dlp is not asked");
    assert!(r.reached_download(id), "the job went on to its download");
}

/// With no page title, yt-dlp's title names the video.
#[tokio::test]
async fn without_a_page_title_yt_dlps_title_names_the_video() {
    let r = rig(&[], Some(HEADLINE));
    let id = r.queue(ARTICLE, Some("fallback"));
    r.run(r.lease(id)).await;
    assert_eq!(r.row(id).slug, TITLE_SLUG);
    assert_eq!(r.probes(), vec![ARTICLE.to_string()]);
}

#[tokio::test]
async fn a_renamed_or_typed_name_is_never_replaced() {
    let other = |n: u32| format!("https://www.protothema.gr/world/article/{n}/x/");
    let r = rig(&[(ARTICLE, HEADLINE), (&other(2), HEADLINE), (&other(3), HEADLINE), (&other(4), HEADLINE)], Some(HEADLINE));
    // A person renamed it before the worker started it.
    let renamed = r.queue(ARTICLE, Some("url"));
    r.sql("UPDATE queue SET human_touched = 1, touch_reason = 'rename' WHERE id = ?1", [renamed]);
    r.run(r.lease(renamed)).await;
    // A person typed it (the add panel), and a name the mail's own title gave.
    let typed = r.queue(&other(2), None);
    r.run(r.lease(typed)).await;
    let titled = r.queue(&other(3), Some("title"));
    r.run(r.lease(titled)).await;

    // The model named it (an ASSET section the LLM filled, stored as `llm`).
    let by_model = r.queue(&other(4), Some("llm"));
    r.run(r.lease(by_model)).await;

    for id in [renamed, typed, titled, by_model] {
        let row = r.row(id);
        assert_eq!(row.slug, URL_SLUG, "job {id}");
        assert!(r.events(id).iter().all(|e| !e.starts_with("Named from the page title") && e != NO_PAGE_TITLE_EVENT), "job {id}: {:?}", r.events(id));
        assert!(r.reached_download(id), "job {id} runs as before");
    }
    assert!(r.probes().is_empty(), "nothing asked");
}

#[tokio::test]
async fn no_title_leaves_the_name_and_the_job_runs() {
    let r = rig(&[], None);
    let id = r.queue(ARTICLE, Some("url"));
    r.run(r.lease(id)).await;
    let row = r.row(id);
    assert_eq!(row.slug, URL_SLUG);
    assert_eq!(row.keyword_source.as_deref(), Some("page_title_none"), "tried once");
    assert!(r.events(id).iter().any(|e| e == NO_PAGE_TITLE_EVENT), "{:?}", r.events(id));
    assert_eq!(r.probes().len(), 1, "yt-dlp was asked once");
    assert!(r.reached_download(id), "the job is not failed by a missing title");

    // A retry of the job asks nothing and writes no second line.
    r.sql("UPDATE queue SET status = 'PENDING', stage = 'QUEUED', lease_owner = NULL, not_before = NULL WHERE id = ?1", [id]);
    r.run(r.lease(id)).await;
    assert_eq!(r.probes().len(), 1, "no second lookup");
    assert_eq!(r.events(id).iter().filter(|e| *e == NO_PAGE_TITLE_EVENT).count(), 1, "{:?}", r.events(id));
    assert_eq!(r.row(id).slug, URL_SLUG);
}

/// A title that gives the name the job already has is tried once too.
#[tokio::test]
async fn a_title_with_the_same_name_is_tried_once() {
    let r = rig(&[(ARTICLE, "Φορτηγό τόνων")], None);
    let id = r.queue(ARTICLE, Some("url"));
    r.run(r.lease(id)).await;
    let row = r.row(id);
    assert_eq!((row.slug.as_str(), row.keyword_source.as_deref()), (URL_SLUG, Some("page_title_none")));
    assert!(r.events(id).iter().all(|e| !e.starts_with("Named from the page title") && e != NO_PAGE_TITLE_EVENT), "{:?}", r.events(id));
}

/// A video already made and waiting for the watchfolder keeps the name its file carries.
#[tokio::test]
async fn a_waiting_or_held_delivery_is_never_renamed() {
    let r = rig(&[(ARTICLE, HEADLINE)], Some(HEADLINE));
    let id = r.queue(ARTICLE, Some("url"));
    let job = r.lease(id);
    r.run(Job { delivery_wait: true, ..job }).await;
    assert_eq!(r.row(id).slug, URL_SLUG);
    assert!(r.events(id).iter().all(|e| !e.starts_with("Named from the page title")), "{:?}", r.events(id));
    assert!(r.probes().is_empty());
}

/// The siblings an article queues after the naming carry the new name.
#[tokio::test]
async fn an_articles_siblings_take_the_name_from_the_page_title() {
    let r = rig(&[(ARTICLE, HEADLINE)], None);
    let id = r.queue(ARTICLE, Some("url"));
    let mut job = r.lease(id);
    name_from_page_title(&r.repo, &r.ctx(), OWNER, &mut job, &CancellationToken::new()).await;
    assert_eq!(job.slug, TITLE_SLUG, "the run goes on under the new name");

    let x1 = "https://x.com/i/status/1900000000000000001";
    let x2 = "https://x.com/i/status/1900000000000000002";
    omni_broadcast::article::queue_article_siblings(&r.repo, OWNER, &mut job, x1, &[x1.to_string(), x2.to_string()], &Default::default());
    assert_eq!(job.slug, "01A_PAPADAKI_FORTIGOPOUKET");
    let sibling = r.repo.get_all_jobs().unwrap().into_iter().find(|j| j.url == x2).expect("a sibling");
    assert_eq!((sibling.slug.as_str(), sibling.keyword.as_str()), ("01B_PAPADAKI_FORTIGOPOUKET", "FORTIGOPOUKET"));
    assert_eq!(sibling.keyword_source, None, "named already: never renamed again");
    assert!(job.id != sibling.id && r.row(job.id).source_title.is_some());
    assert_eq!(sibling.source_title, None, "the article's title is not its own link's");
}

/// A yt-dlp title that only names the account gives way to the caption (P23.2).
#[tokio::test]
async fn a_posts_caption_names_the_video_not_its_account() {
    let reel = "https://www.instagram.com/reel/EXAMPLE1/";
    let info = LinkInfo {
        title: Some("Video by examplekriti".into()),
        description: Some("Φωτιά στα Χανιά 🔥\n#kriti".into()),
        uploader: Some("Example Kriti".into()),
        ..Default::default()
    };
    let post = omni_email::link_titles::RawPost { title: info.title, description: info.description, author: info.uploader };
    let title = omni_email::link_titles::info_from_post(&post, reel).unwrap().title.unwrap();
    assert_eq!(omni_email::parser::keyword_from_title(&title).as_deref(), Some("FOTIACHANIA"));
    // The worker's own way to it: no such title is taken for a name.
    let r = rig(&[], Some("Video by examplekriti"));
    let id = r.queue(reel, Some("fallback"));
    r.run(r.lease(id)).await;
    assert_eq!((r.row(id).slug.as_str(), r.row(id).source_title), (URL_SLUG, None));
}

fn fixed(url: &str, title: &str) -> omni_email::link_titles::TitleSource {
    omni_email::link_titles::TitleSource::Fixed([(url.to_string(), title.into())].into())
}

async fn title_soon(r: &Rig, id: i64) -> Option<String> {
    for _ in 0..200 {
        if let Some(t) = r.row(id).source_title {
            return Some(t);
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    None
}

/// P23.2: a link added by hand gets its title beside the run and keeps its
/// name; a title already known is not asked for again. Negative control:
/// without the call in `run_job_steps` the first title never comes.
#[tokio::test]
async fn a_link_added_by_hand_gets_its_title_and_keeps_its_name() {
    let mut r = rig(&[], Some("unused"));
    Arc::get_mut(&mut r.env).unwrap().beside = fixed(ARTICLE, "Φωτιά στα Χανιά");
    let id = r.queue(ARTICLE, None);
    r.run(r.lease(id)).await;
    assert_eq!(title_soon(&r, id).await.as_deref(), Some("Φωτιά στα Χανιά"));
    let row = r.row(id);
    assert_eq!((row.slug.as_str(), row.keyword_source, row.human_touched), (URL_SLUG, None, false));
    assert!(r.events(id).iter().all(|e| !e.contains("Φωτιά")), "{:?}", r.events(id));
    assert!(r.probes().is_empty(), "never yt-dlp: it would take the job's turn at the site");
    assert!(r.reached_download(id));

    // Known already: a retry asks nothing, and nothing is written over it.
    let mut again = rig(&[], None);
    Arc::get_mut(&mut again.env).unwrap().beside = fixed(ARTICLE, "Άλλος τίτλος");
    let id = again.queue(ARTICLE, Some("subject"));
    assert!(again.repo.set_source_title(id, ARTICLE, "Ο πρώτος").unwrap());
    again.run(again.lease(id)).await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(again.row(id).source_title.as_deref(), Some("Ο πρώτος"));
}

/// A lookup that never answers holds nothing up. Negative control: awaiting
/// it in `remember_source_title` → the run does not end in time.
#[tokio::test]
async fn a_hanging_title_lookup_does_not_delay_the_job() {
    #[derive(Debug)]
    struct Never;
    #[async_trait]
    impl omni_email::link_titles::SocialLookup for Never {
        async fn post(&self, _: &str) -> Option<omni_email::link_titles::RawPost> {
            std::future::pending().await
        }
    }
    let mut r = rig(&[], None);
    Arc::get_mut(&mut r.env).unwrap().beside = omni_email::link_titles::TitleSource::WebAndSocial(Arc::new(Never));
    let id = r.queue("https://www.instagram.com/reel/EXAMPLE1/", None);
    tokio::time::timeout(Duration::from_secs(8), r.run(r.lease(id))).await.expect("the job waited for the title");
    assert!(r.reached_download(id));
    assert_eq!(r.row(id).source_title, None);
}

/// A run of yt-dlp whose file is there and which says `words`: the job's own
/// download on an engine as the daemon has it. The probe fails after it (no
/// ffprobe). `before` acts on the row once the job is leased, `url` is what
/// the run downloads.
#[cfg(windows)]
async fn downloaded(words: &str, link: &str, url: Option<&str>, before: impl FnOnce(&Repository, i64, &std::path::Path)) -> Job {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().to_path_buf();
    let repo = Repository::new(root.join("omni.db")).unwrap();
    let id = repo.enqueue(&NewJob::new(link, URL_SLUG, "PAPADAKI"), omni_core::repository::DEFAULT_DEDUP_WINDOW_HOURS).unwrap().job_id();
    let (shim, out) = (root.join("fake-yt-dlp.cmd"), root.join("stdout.txt"));
    let file = omni_core::paths::job_temp_in(&root.join("temp"), id).join("source.mp4");
    std::fs::write(&out, format!("{}\r\nOMNIWORDS {words}\r\n", file.display())).unwrap();
    std::fs::write(&shim, format!("@echo off\r\necho x>\"{}\"\r\ntype \"{}\"\r\nexit /b 0\r\n", file.display(), out.display())).unwrap();
    let engine = BroadcastEngine::new(
        repo.clone(),
        shim,
        root.join("no-ffmpeg.exe"),
        root.join("no-ffprobe.exe"),
        root.join("no-bmx.exe"),
        root.join("temp"),
        root.join("watch"),
    )
    .with_pacing(1, 0)
    .with_source_words(source_words_note(repo.clone()));
    let mut job = repo.lease_job(OWNER, 600).unwrap().expect("a job to lease");
    before(&repo, id, &root.join("omni.db"));
    if let Some(u) = url {
        job.url = u.into();
    }
    let e = engine.process_job(job, OWNER).await.expect_err("there is no ffprobe");
    assert!(!format!("{e:#}").contains("Χαλάζι"), "{e:#}");
    for told in repo.get_job_events(id, 500).unwrap() {
        assert!(!told.message.contains("Χαλάζι") && !told.message.contains("OMNIWORDS"), "{}", told.message);
    }
    let row = repo.get_job(id).unwrap().unwrap();
    assert_eq!(row.slug, URL_SLUG, "the name stays");
    row
}

/// Fix round 2: the download itself gives the desk the title of a post nobody
/// asked about. Negative controls: no `note_words` in `download` → the first
/// is None; `keep_source_title` given the row's own link → the last two are stored.
#[cfg(windows)]
#[tokio::test]
async fn a_finished_download_gives_its_own_link_a_title_once() {
    let reel = "https://www.instagram.com/reel/EXAMPLE2/";
    let words = r#"{"title": "Video by examplekriti", "uploader": "Example Kriti", "description": "\u03a7\u03b1\u03bb\u03ac\u03b6\u03b9 \u03c3\u03c4\u03b7 \u039c\u03b5\u03c3\u03b1\u03c1\u03ac\n#kriti"}"#;
    let title = |job: Job| job.source_title;
    assert_eq!(title(downloaded(words, reel, None, |_, _, _| {}).await).as_deref(), Some("Χαλάζι στη Μεσαρά"));
    assert_eq!(title(downloaded("{\"title\": \"cut", reel, None, |_, _, _| {}).await), None);
    let known = downloaded(words, reel, None, |repo, id, _| assert!(repo.set_source_title(id, reel, "Ο πρώτος").unwrap())).await;
    assert_eq!(known.source_title.as_deref(), Some("Ο πρώτος"));
    let replaced = downloaded(words, reel, None, |_, id, db| {
        let new = "https://www.instagram.com/reel/EXAMPLE3/";
        rusqlite::Connection::open(db).unwrap().execute("UPDATE queue SET url = ?1 WHERE id = ?2", rusqlite::params![new, id]).unwrap();
    });
    assert_eq!(title(replaced.await), None, "a link given meanwhile");
    let stream = downloaded(words, ARTICLE, Some("https://cdn.example-portal.gr/v/1.mp4"), |_, _, _| {}).await;
    assert_eq!(title(stream), None, "a stream found on the page is not the article");
    let file = "https://cdn.example-portal.gr/v/clip.mp4";
    assert_eq!(title(downloaded(r#"{"title": "clip"}"#, file, None, |_, _, _| {}).await), None, "a file's name is no title");
}
