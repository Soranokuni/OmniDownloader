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
    titles: HashMap<String, String>,
    probe_title: Option<String>,
    probes: Mutex<Vec<String>>,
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
            Some(t) => Ok(LinkInfo { extractor: "generic".into(), title: Some(t.clone()), duration_secs: None, formats: 1 }),
            None => Err("yt-dlp found no video".into()),
        }
    }
    fn titles(&self) -> omni_email::link_titles::TitleSource {
        omni_email::link_titles::TitleSource::Fixed(self.titles.clone())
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
        titles: titles.iter().map(|(u, t)| (u.to_string(), t.to_string())).collect(),
        probe_title: probe_title.map(String::from),
        probes: Mutex::new(Vec::new()),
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
}
