//! Tests of the repair ladder (plan P10.11a). Everything outside the ladder is
//! scripted; the last test runs the real pipeline (skipped without `bin/` tools).
//! All pages, names and addresses are invented.

use super::*;
use std::collections::VecDeque;
use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Mutex;

use omni_broadcast::repair_gate::{ProbeInfo, ProbeKind};
use omni_browser::sniffer::LiveRun;
use omni_browser::NetworkEntry;
use omni_core::models::{JobStatus, NewJob};
use omni_core::net::EgressError;

const OWNER: &str = "w1";
const PAGE: &str = "https://news.example.gr/story/1";
const DOMAIN: &str = "example.gr";
const A: &str = "https://cdn.news.example.gr/v/a.mp4";
const B: &str = "https://cdn.news.example.gr/v/b.mp4";
const C: &str = "https://cdn.news.example.gr/v/c.mp4";
const D: &str = "https://cdn.news.example.gr/v/d.mp4";

/// A scratch directory that removes itself.
struct Scratch(PathBuf);
static SCRATCH_SEQ: AtomicUsize = AtomicUsize::new(0);

impl Scratch {
    fn new() -> Self {
        let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        let dir = std::env::temp_dir().join(format!("omni-repair-test-{}-{nanos}-{}", std::process::id(), SCRATCH_SEQ.fetch_add(1, Ordering::SeqCst)));
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }
}
impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

struct NoFetch;
#[async_trait]
impl Fetcher for NoFetch {
    async fn get(&self, _url: &str, _deadline: Instant) -> Result<String> {
        Err(anyhow::anyhow!("no network in tests"))
    }
}

/// No network either, but runs its hook at every call first (a moment inside
/// the recipe batch).
#[derive(Default)]
struct HookFetch {
    hook: Mutex<Option<Box<dyn Fn() + Send>>>,
}
#[async_trait]
impl Fetcher for HookFetch {
    async fn get(&self, _url: &str, _deadline: Instant) -> Result<String> {
        if let Some(h) = self.hook.lock().unwrap().as_ref() {
            h();
        }
        Err(anyhow::anyhow!("no network in tests"))
    }
}

/// Everything outside the ladder, scripted.
struct Fake {
    diagnose_snap: Mutex<Option<PageSnapshot>>,
    /// Answers of the next diagnose calls, first; then `diagnose_snap` for every later one.
    diagnose_script: Mutex<VecDeque<Option<PageSnapshot>>>,
    diagnose_calls: AtomicUsize,
    diagnose_hangs: bool,
    probe: Mutex<HashMap<String, std::result::Result<ProbeInfo, String>>>,
    probe_delay: Duration,
    /// Every probe answers only after this, the deadline or not.
    probe_blocks: Mutex<Duration>,
    probe_calls: AtomicUsize,
    resolves_to: Mutex<HashMap<String, IpAddr>>,
    host_public: AtomicBool,
    downloads: Mutex<Vec<(String, Option<String>, DeliveryMode)>>,
    script: Mutex<VecDeque<std::result::Result<RunOutcome, ErrorCode>>>,
    /// Runs at every download call, before it answers (what the repair row says at that moment).
    at_download: Mutex<Option<Box<dyn Fn() + Send>>>,
    fetch: HookFetch,
    /// ffmpeg for the card evidence; `None` = the ladder gets no card tools.
    card_ffmpeg: Option<PathBuf>,
    card_cap: Option<Duration>,
    pics: Pics,
    // The live page load (P10.11c): what it returns, and what it was asked.
    live_result: Mutex<Option<(PageSnapshot, LiveRun, Vec<String>)>>,
    live_calls: AtomicUsize,
    live_seen: Mutex<Vec<Vec<LiveAction>>>,
    live_secs_seen: Mutex<Vec<u64>>,
    live_hangs: bool,
    live_panics: bool,
    live_limits: Option<(u64, Duration)>,
    /// The scripted model of the LLM rung (P10.12); `None`: the ladder has no model.
    model: Option<MockModel>,
    // Test URL (P10.15b): what yt-dlp and the sniffer say, and how often each was asked.
    ytdl: Mutex<Option<std::result::Result<LinkInfo, String>>>,
    ytdl_hangs: bool,
    ytdl_calls: AtomicUsize,
    /// What yt-dlp's page scan says (default: it has an extractor of its own).
    scan: Mutex<omni_broadcast::downloader::PageScan>,
    /// Where the page's address ends up after redirects (default: unknown).
    final_url: Mutex<Option<String>>,
    sniff_seen: Mutex<Option<SniffSeen>>,
    site_api: Mutex<Option<std::result::Result<Option<String>, String>>>,
    site_api_calls: AtomicUsize,
    sniff_delay: Duration,
    sniff_calls: AtomicUsize,
}

/// The model behind [`RepairModel`]: scripted answers, every user text kept.
struct MockModel {
    answers: Mutex<VecDeque<std::result::Result<serde_json::Value, String>>>,
    asked: Mutex<Vec<String>>,
    usage: Usage,
    hang: bool,
    /// Any call fails the test.
    panics: AtomicBool,
}

impl MockModel {
    fn new(answers: Vec<serde_json::Value>) -> Self {
        Self {
            answers: Mutex::new(answers.into_iter().map(Ok).collect()),
            asked: Mutex::new(Vec::new()),
            usage: Usage { prompt_tokens: 1000, completion_tokens: 100, ..Usage::default() },
            hang: false,
            panics: AtomicBool::new(false),
        }
    }
    fn asks(&self) -> usize {
        self.asked.lock().unwrap().len()
    }
}

#[async_trait]
impl RepairModel for MockModel {
    async fn ask(&self, _system: &str, user: &str, _schema: &serde_json::Value) -> Result<(serde_json::Value, Usage)> {
        assert!(!self.panics.load(Ordering::SeqCst), "the ladder asked the model");
        self.asked.lock().unwrap().push(user.to_string());
        if self.hang {
            tokio::time::sleep(Duration::from_secs(3600)).await;
        }
        match self.answers.lock().unwrap().pop_front() {
            Some(Ok(v)) => Ok((v, self.usage)),
            Some(Err(e)) => Err(anyhow::anyhow!(e)),
            None => Ok((serde_json::json!({"assessment": "resolvable", "candidates": []}), self.usage)),
        }
    }
}

/// The article pictures of the card step: one body or a failure, counted; `hook` runs at each request.
#[derive(Default)]
struct Pics {
    calls: AtomicUsize,
    hang: AtomicBool,
    body: Mutex<Option<Vec<u8>>>,
    hook: Mutex<Option<Box<dyn Fn() + Send>>>,
}
#[async_trait]
impl ImageSource for Pics {
    async fn get_image(&self, _url: &str, _deadline: Instant) -> Result<Vec<u8>> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        if let Some(h) = self.hook.lock().unwrap().as_ref() {
            h();
        }
        if self.hang.load(Ordering::SeqCst) {
            tokio::time::sleep(Duration::from_secs(3600)).await;
        }
        self.body.lock().unwrap().clone().ok_or_else(|| anyhow::anyhow!("scripted picture failure"))
    }
}

fn info(secs: f64) -> ProbeInfo {
    ProbeInfo { kind: ProbeKind::Direct, video_streams: 1, height: 720, duration_secs: Some(secs), live: false }
}

impl Fake {
    fn new() -> Self {
        Self {
            diagnose_snap: Mutex::new(None),
            diagnose_script: Mutex::new(VecDeque::new()),
            diagnose_calls: AtomicUsize::new(0),
            diagnose_hangs: false,
            probe: Mutex::new(HashMap::new()),
            probe_delay: Duration::ZERO,
            probe_blocks: Mutex::new(Duration::ZERO),
            probe_calls: AtomicUsize::new(0),
            resolves_to: Mutex::new(HashMap::new()),
            host_public: AtomicBool::new(true),
            downloads: Mutex::new(Vec::new()),
            script: Mutex::new(VecDeque::new()),
            at_download: Mutex::new(None),
            fetch: HookFetch::default(),
            card_ffmpeg: None,
            card_cap: None,
            pics: Pics::default(),
            live_result: Mutex::new(None),
            live_calls: AtomicUsize::new(0),
            live_seen: Mutex::new(Vec::new()),
            live_secs_seen: Mutex::new(Vec::new()),
            live_hangs: false,
            live_panics: false,
            live_limits: None,
            model: None,
            ytdl: Mutex::new(None),
            ytdl_hangs: false,
            ytdl_calls: AtomicUsize::new(0),
            scan: Mutex::new(Default::default()),
            final_url: Mutex::new(None),
            sniff_seen: Mutex::new(None),
            site_api: Mutex::new(None),
            site_api_calls: AtomicUsize::new(0),
            sniff_delay: Duration::ZERO,
            sniff_calls: AtomicUsize::new(0),
        }
    }
    fn probes(&self) -> usize {
        self.probe_calls.load(Ordering::SeqCst)
    }
    fn downloads(&self) -> Vec<(String, Option<String>, DeliveryMode)> {
        self.downloads.lock().unwrap().clone()
    }
}

#[async_trait]
impl Prober for Fake {
    async fn probe(&self, cand: &Candidate) -> std::result::Result<ProbeInfo, String> {
        self.probe_calls.fetch_add(1, Ordering::SeqCst);
        if !self.probe_delay.is_zero() {
            tokio::time::sleep(self.probe_delay).await;
        }
        std::thread::sleep(*self.probe_blocks.lock().unwrap());
        self.probe.lock().unwrap().get(&cand.url).cloned().unwrap_or_else(|| Ok(info(120.0)))
    }
}

#[async_trait]
impl Resolver for Fake {
    async fn resolve(&self, host: &str, _port: u16) -> std::result::Result<Vec<IpAddr>, EgressError> {
        let ip = self.resolves_to.lock().unwrap().get(host).copied().unwrap_or_else(|| "93.184.216.34".parse().unwrap());
        Ok(vec![ip])
    }
}

#[async_trait]
impl Env for Fake {
    async fn diagnose(&self, _url: &str, _secs: u64) -> Option<PageSnapshot> {
        self.diagnose_calls.fetch_add(1, Ordering::SeqCst);
        if self.diagnose_hangs {
            tokio::time::sleep(Duration::from_secs(3600)).await;
        }
        if let Some(next) = self.diagnose_script.lock().unwrap().pop_front() {
            return next;
        }
        self.diagnose_snap.lock().unwrap().clone()
    }
    fn live_limits(&self) -> (u64, Duration) {
        self.live_limits.unwrap_or((LIVE_SECS, LIVE_LAUNCH_ALLOWANCE))
    }
    async fn live_snapshot(&self, _url: &str, actions: &[LiveAction], secs: u64) -> Option<(PageSnapshot, LiveRun, Vec<String>)> {
        assert!(!self.live_panics, "the ladder asked for a live page load");
        self.live_calls.fetch_add(1, Ordering::SeqCst);
        self.live_seen.lock().unwrap().push(actions.to_vec());
        self.live_secs_seen.lock().unwrap().push(secs);
        if self.live_hangs {
            tokio::time::sleep(Duration::from_secs(3600)).await;
        }
        self.live_result.lock().unwrap().clone()
    }
    fn model(&self) -> Option<&dyn RepairModel> {
        self.model.as_ref().map(|m| m as &dyn RepairModel)
    }
    fn fetcher(&self) -> &dyn Fetcher {
        &self.fetch
    }
    fn prober(&self) -> &dyn Prober {
        self
    }
    fn resolver(&self) -> &dyn Resolver {
        self
    }
    fn is_ad(&self, _url: &str) -> bool {
        false
    }
    async fn host_is_public(&self, _host: &str, _port: u16) -> bool {
        self.host_public.load(Ordering::SeqCst)
    }
    fn card_tools(&self) -> Option<(PathBuf, &dyn ImageSource)> {
        self.card_ffmpeg.clone().map(|f| (f, &self.pics as &dyn ImageSource))
    }
    fn card_cap(&self) -> Duration {
        self.card_cap.unwrap_or(card::CARD_CAP)
    }
    async fn ytdl_probe(&self, _url: &str, _timeout: Duration) -> std::result::Result<LinkInfo, String> {
        self.ytdl_calls.fetch_add(1, Ordering::SeqCst);
        if self.ytdl_hangs {
            tokio::time::sleep(Duration::from_secs(3600)).await;
        }
        self.ytdl.lock().unwrap().clone().unwrap_or_else(|| Err("ERROR: Unsupported URL".to_string()))
    }
    async fn final_url(&self, _url: &str) -> Option<String> {
        self.final_url.lock().unwrap().clone()
    }
    async fn page_scan(&self, _url: &str, _timeout: Duration) -> omni_broadcast::downloader::PageScan {
        self.scan.lock().unwrap().clone()
    }
    async fn site_api(&self, _url: &str) -> std::result::Result<Option<String>, String> {
        self.site_api_calls.fetch_add(1, Ordering::SeqCst);
        self.site_api.lock().unwrap().clone().unwrap_or(Ok(None))
    }
    async fn sniff(&self, _url: &str, _secs: u64) -> SniffSeen {
        self.sniff_calls.fetch_add(1, Ordering::SeqCst);
        if !self.sniff_delay.is_zero() {
            tokio::time::sleep(self.sniff_delay).await;
        }
        self.sniff_seen.lock().unwrap().clone().unwrap_or_default()
    }
    async fn download(
        &self,
        job: Job,
        _owner: &str,
        referer: Option<String>,
        _cancel: &CancellationToken,
        mode: DeliveryMode,
    ) -> Result<RunOutcome> {
        self.downloads.lock().unwrap().push((job.url.clone(), referer, mode));
        if let Some(h) = self.at_download.lock().unwrap().as_ref() {
            h();
        }
        match self.script.lock().unwrap().pop_front() {
            Some(Ok(o)) => Ok(o),
            Some(Err(code)) => Err(anyhow::anyhow!("scripted failure").context(code.as_str())),
            None => Err(anyhow::anyhow!("no scripted outcome").context(ErrorCode::PipelineFailed.as_str())),
        }
    }
}

/// Any call is a failure of the test: the ladder must not have been reached.
struct PanicEnv;
#[async_trait]
impl Env for PanicEnv {
    async fn diagnose(&self, _: &str, _: u64) -> Option<PageSnapshot> {
        panic!("the ladder called diagnose")
    }
    async fn live_snapshot(&self, _: &str, _: &[LiveAction], _: u64) -> Option<(PageSnapshot, LiveRun, Vec<String>)> {
        panic!("the ladder asked for a live page load")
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
        panic!("the ladder resolved a host")
    }
    async fn download(&self, _: Job, _: &str, _: Option<String>, _: &CancellationToken, _: DeliveryMode) -> Result<RunOutcome> {
        panic!("the ladder downloaded")
    }
}

struct Rig {
    _dir: Scratch,
    repo: Repository,
    job: Job,
    ctx: RepairCtx,
    fake: Arc<Fake>,
}

fn cfg(mode: RepairMode, budget: Duration) -> RepairCfg {
    RepairCfg { mode, live: None, budget, hold_hours: 24, held_max_bytes: 20 << 30, auto_deliver_after_approvals: 5, auto_approve: true, llm: LlmCfg::default(), egress_allow: Default::default() }
}

fn leased_job(repo: &Repository) -> Job {
    repo.enqueue(&NewJob::new(PAGE, "1_ANNA_TEST", "ANNA"), omni_core::repository::DEFAULT_DEDUP_WINDOW_HOURS).unwrap();
    repo.lease_job(OWNER, 600).unwrap().expect("leased")
}

fn rig_with(mode: RepairMode, budget: Duration, fake: Fake) -> Rig {
    let dir = Scratch::new();
    let repo = Repository::new(dir.0.join("omni.db")).unwrap();
    repo.sync_shipped(&recipe::shipped_for_store(), Utc::now()).unwrap();
    let job = leased_job(&repo);
    let fake = Arc::new(fake);
    let ctx = RepairCtx { repo: repo.clone(), cfg: cfg(mode, budget), env: fake.clone() };
    Rig { _dir: dir, repo, job, ctx, fake }
}

fn rig(mode: RepairMode) -> Rig {
    rig_with(mode, Duration::from_secs(60), Fake::new())
}

fn page(html: &str) -> PageSnapshot {
    let mut s = PageSnapshot::new(PAGE);
    s.html = Some(html.to_string());
    s
}

fn next_data(url: &str) -> String {
    format!(r#"<html><body><script id="__NEXT_DATA__" type="application/json">{{"props":{{"video":"{url}"}}}}</script></body></html>"#)
}

fn og(url: &str) -> String {
    format!(r#"<meta property="og:video" content="{url}">"#)
}

async fn go(r: &Rig, snap: Option<PageSnapshot>, prior: &Prior) -> LadderResult {
    run(&r.ctx, &r.job, OWNER, PAGE, snap, prior, &CancellationToken::new()).await
}

fn events(r: &Rig) -> Vec<String> {
    r.repo.get_job_events(r.job.id, 500).unwrap().into_iter().map(|e| e.message).collect()
}

fn shipped_hash(name: &str) -> String {
    let (n, rec) = recipe::shipped().into_iter().find(|(n, _)| *n == name).unwrap();
    recipe::scope_hash("generic", n, &rec)
}

/// Recipes of the store that have a row on the page's domain: the ones that got an event.
fn with_rows(r: &Rig) -> usize {
    r.repo.recipes_for_site(DOMAIN, None, Utc::now()).unwrap().iter().filter(|x| x.site_state.is_some()).count()
}

#[tokio::test]
async fn shadow_records_what_it_would_use_and_never_downloads() {
    let r = rig(RepairMode::Shadow);
    let LadderResult::ShadowFound { verified } = go(&r, Some(page(&next_data(A))), &Prior::default()).await else {
        panic!("expected a shadow find")
    };
    assert_eq!(verified.len(), 1);
    assert_eq!(verified[0].candidate.url, A);
    assert_eq!(verified[0].candidate.referer.as_deref(), Some(PAGE));
    assert!(r.fake.downloads().is_empty(), "shadow never downloads");
    let hash = shipped_hash("next_data_media");
    let ev = events(&r);
    let want = format!("Η αυτόματη επισκευή θα χρησιμοποιούσε: cdn.news.example.gr (02:00, recipe:{})", &hash[..8]);
    assert!(ev.contains(&want), "{ev:?}");
    let at = r.repo.latest_attempt(r.job.id).unwrap().unwrap();
    assert_eq!((at.mode.as_str(), at.rung.as_deref(), at.outcome.as_deref()), ("shadow", Some("recipes"), Some("shadow_found")));
    assert_eq!(at.recipe_hash.as_deref(), Some(hash.as_str()), "the FULL recipe hash is recorded");
    assert_eq!(at.domain.as_deref(), Some(DOMAIN));
    let list: serde_json::Value = serde_json::from_str(at.candidates_json.as_deref().unwrap()).unwrap();
    assert_eq!(list[0]["url"], A);
    assert!(list[0]["checks"].as_array().unwrap().iter().any(|c| c["name"] == "probe" && c["ok"] == true));
    assert_eq!(r.repo.get_job(r.job.id).unwrap().unwrap().extraction_method, None, "shadow changes nothing on the job");
}

/// P11.9: the panel's switch to hold reaches the next run through the live
/// mode, without a restart; a context with no live mode keeps its own.
#[tokio::test]
async fn the_live_mode_switched_to_hold_is_what_the_next_run_uses() {
    let mut r = rig(RepairMode::Shadow);
    let live = omni_core::config::LiveRepairMode::new(RepairMode::Shadow);
    r.ctx.cfg.live = Some(live.clone());
    assert_eq!(r.ctx.current().cfg.mode, RepairMode::Shadow);
    live.set(RepairMode::Hold);
    let run_ctx = r.ctx.current();
    assert_eq!(run_ctx.cfg.mode, RepairMode::Hold);
    r.fake.script.lock().unwrap().push_back(Ok(RunOutcome::Held));
    let res = run(&run_ctx, &r.job, OWNER, PAGE, Some(page(&next_data(A))), &Prior::default(), &CancellationToken::new()).await;
    assert!(matches!(res, LadderResult::Held { .. }), "{res:?}");
    assert_eq!(r.repo.latest_attempt(r.job.id).unwrap().unwrap().mode, "hold");
    // A run that already started keeps the mode it read.
    live.set(RepairMode::Off);
    assert_eq!(run_ctx.cfg.mode, RepairMode::Hold);
    r.ctx.cfg.live = None;
    assert_eq!(r.ctx.current().cfg.mode, RepairMode::Shadow, "no live mode: the fixed one");
}

#[tokio::test]
async fn hold_downloads_the_best_verified_video_held_and_marks_the_method() {
    let r = rig(RepairMode::Hold);
    r.fake.script.lock().unwrap().push_back(Ok(RunOutcome::Held));
    let res = go(&r, Some(page(&next_data(A))), &Prior::default()).await;
    let hash = shipped_hash("next_data_media");
    let LadderResult::Held { recipe_hash } = res else { panic!("expected Held, got {res:?}") };
    assert_eq!(recipe_hash, hash);
    let d = r.fake.downloads();
    assert_eq!(d.len(), 1);
    assert_eq!(d[0].0, A);
    assert_eq!(d[0].1.as_deref(), Some(PAGE));
    assert_eq!(d[0].2, DeliveryMode::Hold { hold_hours: 24, held_max_bytes: 20 << 30 }, "always held, never delivered");
    let job = r.repo.get_job(r.job.id).unwrap().unwrap();
    assert_eq!(job.extraction_method, Some(format!("repair:recipe:{}", &hash[..8])));
    assert_eq!(r.repo.latest_attempt(r.job.id).unwrap().unwrap().outcome.as_deref(), Some("held"));
    // The ladder never sets a status: the worker does.
    assert_eq!(job.status, JobStatus::Running);
}

/// Three recipes, three different videos, in rank order a, b, c.
fn three() -> PageSnapshot {
    let mut s = page(&format!("{}{}", og(A), next_data(B)));
    s.ld_json.push(format!(r#"{{"@type":"VideoObject","contentUrl":"{C}"}}"#));
    s
}

#[tokio::test]
async fn a_failed_first_download_tries_the_second_candidate_once() {
    let r = rig(RepairMode::Hold);
    {
        let mut s = r.fake.script.lock().unwrap();
        s.push_back(Err(ErrorCode::Http403));
        s.push_back(Ok(RunOutcome::Held));
    }
    let res = go(&r, Some(three()), &Prior::default()).await;
    let LadderResult::Held { recipe_hash } = res else { panic!("expected Held, got {res:?}") };
    assert_eq!(recipe_hash, shipped_hash("next_data_media"), "the hash of the recipe behind the video that was held");
    let urls: Vec<String> = r.fake.downloads().into_iter().map(|d| d.0).collect();
    assert_eq!(urls, vec![A.to_string(), B.to_string()]);
    assert!(
        events(&r).iter().any(|m| m.contains("η λήψη από cdn.news.example.gr απέτυχε (HTTP_403)")),
        "{:?}",
        events(&r)
    );
    // The records name candidate #2 and its recipe, not the one that failed first.
    let second = shipped_hash("next_data_media");
    let first = shipped_hash("og_video");
    let job = r.repo.get_job(r.job.id).unwrap().unwrap();
    assert_eq!(job.extraction_method, Some(format!("repair:recipe:{}", &second[..8])));
    assert_ne!(&first[..8], &second[..8]);
    let at = r.repo.latest_attempt(r.job.id).unwrap().unwrap();
    assert_eq!(at.recipe_hash.as_deref(), Some(second.as_str()), "the recipe behind the held video");
    assert_eq!(at.held_url.as_deref(), Some(B));
    assert_eq!(at.next_index, 1);
    let rows = r.repo.recipes_for_site(DOMAIN, None, Utc::now()).unwrap();
    let id_of = |hash: &str| rows.iter().find(|x| x.hash == hash).unwrap().id;
    assert_eq!(at.recipe_id, Some(id_of(&second)));
    assert_ne!(at.recipe_id, Some(id_of(&first)));
}

#[tokio::test]
async fn two_failed_downloads_end_in_nothing_verified_and_never_a_third() {
    let r = rig(RepairMode::Hold);
    {
        let mut s = r.fake.script.lock().unwrap();
        s.push_back(Err(ErrorCode::Http403));
        s.push_back(Err(ErrorCode::DownloadTimeout));
        s.push_back(Ok(RunOutcome::Held));
    }
    let res = go(&r, Some(three()), &Prior::default()).await;
    assert!(matches!(res, LadderResult::NothingVerified), "{res:?}");
    assert_eq!(r.fake.downloads().len(), 2, "never more than two downloads, with three verified");
    let ev = events(&r);
    assert!(ev.iter().any(|m| m.contains("HTTP_403")) && ev.iter().any(|m| m.contains("DOWNLOAD_TIMEOUT")), "{ev:?}");
    assert_eq!(r.repo.get_job(r.job.id).unwrap().unwrap().extraction_method, None, "the repair mark is taken back");
    assert_eq!(r.repo.latest_attempt(r.job.id).unwrap().unwrap().outcome.as_deref(), Some("download_failed"));
}

#[tokio::test]
async fn no_candidates_is_nothing_verified_and_every_recipe_that_ran_records_a_miss() {
    let r = rig(RepairMode::Hold);
    assert_eq!(with_rows(&r), 0);
    let res = go(&r, Some(page("<html><body><p>no video here</p></body></html>")), &Prior::default()).await;
    assert!(matches!(res, LadderResult::NothingVerified), "{res:?}");
    assert_eq!(r.fake.probes(), 0);
    assert!(r.fake.downloads().is_empty());
    assert_eq!(with_rows(&r), recipe::shipped().len(), "each shipped recipe that found nothing got a NoCandidate event");
    // A page with a video gives the recipe that found it no event.
    let r = rig(RepairMode::Shadow);
    let res = go(&r, Some(page(&next_data(A))), &Prior::default()).await;
    assert!(matches!(res, LadderResult::ShadowFound { .. }));
    assert_eq!(with_rows(&r), recipe::shipped().len() - 1, "the recipe behind a verified candidate records nothing here");
    let rows = r.repo.recipes_for_site(DOMAIN, None, Utc::now()).unwrap();
    let hit = rows.iter().find(|x| x.hash == shipped_hash("next_data_media")).unwrap();
    assert!(hit.site_state.is_none());
}

#[tokio::test]
async fn a_recipe_whose_every_candidate_fails_the_gate_records_a_miss() {
    let fake = Fake::new();
    fake.probe.lock().unwrap().insert(A.to_string(), Err("ffprobe could not read the address".to_string()));
    let r = rig_with(RepairMode::Shadow, Duration::from_secs(60), fake);
    let res = go(&r, Some(page(&format!("{}{}", og(A), next_data(B)))), &Prior::default()).await;
    let LadderResult::ShadowFound { verified } = res else { panic!("expected a find") };
    assert_eq!(verified.len(), 1);
    assert_eq!(verified[0].candidate.url, B);
    let rows = r.repo.recipes_for_site(DOMAIN, None, Utc::now()).unwrap();
    let state = |name: &str| rows.iter().find(|x| x.hash == shipped_hash(name)).unwrap().site_state;
    assert!(state("og_video").is_some(), "its only candidate was rejected by the gate");
    assert!(state("next_data_media").is_none(), "its candidate verified");
}

fn gate_cand(url: &str) -> Candidate {
    Candidate { url: url.into(), referer: None, origin: "recipe:abcd1234".into(), position: None, in_article: None }
}

/// A conclusive verdict: the probe looked at the address and failed it.
fn gate_rejected(url: &str) -> repair_gate::Rejected {
    let failed = repair_gate::Check { name: "probe", ok: false, detail: "Ο έλεγχος του cdn.news.example.gr απέτυχε".into() };
    repair_gate::Rejected { candidate: gate_cand(url), checks: vec![failed] }
}

fn gate_verified(url: &str) -> Verified {
    Verified { candidate: gate_cand(url), duration_secs: 60.0, height: 1080, kind: ProbeKind::Direct, checks: Vec::new(), score: 0 }
}

/// The `NoCandidate` events the recipe has on the domain (one more is recorded to read them).
fn misses_of(r: &Rig, id: i64) -> i64 {
    let row = r.repo.recipe_event(id, DOMAIN, Event::NoCandidate, Utc::now()).unwrap();
    row.consecutive_fail - 1
}

/// The job path decides per recipe, as the canary probe does: a recipe that
/// gave one verified address has not failed, whatever its other address did.
#[test]
fn one_verified_and_one_rejected_address_record_no_miss() {
    let r = rig(RepairMode::Shadow);
    let id = r.repo.recipes_for_site(DOMAIN, None, Utc::now()).unwrap()[0].id;
    let ran = vec![Ran { id, url: A.into() }, Ran { id, url: B.into() }];
    record_misses(&r.ctx, &ran, &[gate_verified(A)], &[gate_rejected(B)], DOMAIN);
    assert_eq!(misses_of(&r, id), 0, "a recipe with a verified address records no miss");
}

/// Two conclusively rejected addresses of one recipe are one miss, not two.
#[test]
fn two_rejected_addresses_record_one_miss() {
    let r = rig(RepairMode::Shadow);
    let id = r.repo.recipes_for_site(DOMAIN, None, Utc::now()).unwrap()[0].id;
    let ran = vec![Ran { id, url: A.into() }, Ran { id, url: B.into() }];
    record_misses(&r.ctx, &ran, &[], &[gate_rejected(A), gate_rejected(B)], DOMAIN);
    assert_eq!(misses_of(&r, id), 1, "one miss per recipe");
}

/// A recipe whose candidate the gate never looked at (a better video was
/// accepted first) has not failed: no miss is recorded for it.
#[tokio::test]
async fn a_candidate_the_gate_never_probed_gives_its_recipe_no_miss() {
    let r = rig(RepairMode::Shadow);
    let mut snap = three();
    snap.html = Some(format!(r#"{}<meta property="og:video:url" content="{D}">"#, snap.html.unwrap()));
    let res = go(&r, Some(snap), &Prior::default()).await;
    let LadderResult::ShadowFound { verified } = res else { panic!("expected a find, got {res:?}") };
    assert_eq!(verified.len(), 3);
    assert_eq!(r.fake.probes(), 3, "the fourth candidate was never probed");
    let rows = r.repo.recipes_for_site(DOMAIN, None, Utc::now()).unwrap();
    let state = |name: &str| rows.iter().find(|x| x.hash == shipped_hash(name)).unwrap().site_state;
    assert!(state("og_video_url").is_none(), "not probed, so not a miss");
    for verified_recipe in ["og_video", "next_data_media", "ldjson_content_url"] {
        assert!(state(verified_recipe).is_none(), "{verified_recipe} verified");
    }
    let at = r.repo.latest_attempt(r.job.id).unwrap().unwrap();
    assert_eq!(at.outcome.as_deref(), Some("shadow_found"));
}

#[tokio::test]
async fn the_budget_bounds_the_search_and_ends_in_exhausted() {
    let mut fake = Fake::new();
    fake.probe_delay = Duration::from_secs(30);
    let r = rig_with(RepairMode::Hold, Duration::from_secs(1), fake);
    let t = Instant::now();
    let res = go(&r, Some(page(&next_data(A))), &Prior::default()).await;
    assert!(matches!(res, LadderResult::Exhausted), "{res:?}");
    assert!(t.elapsed() < Duration::from_secs(6), "budget 1 s + 5 s, took {:?}", t.elapsed());
    assert!(r.fake.downloads().is_empty());
    assert_eq!(r.repo.latest_attempt(r.job.id).unwrap().unwrap().outcome.as_deref(), Some("exhausted"));
    assert_eq!(with_rows(&r), recipe::shipped().len() - 1, "a timeout is not a miss for the recipe that found the video");

    // A look at the page that never ends is bounded the same way.
    let mut fake = Fake::new();
    fake.diagnose_hangs = true;
    let r = rig_with(RepairMode::Hold, Duration::from_secs(1), fake);
    let t = Instant::now();
    let res = go(&r, None, &Prior::default()).await;
    assert!(matches!(res, LadderResult::Exhausted), "{res:?}");
    assert!(t.elapsed() < Duration::from_secs(6), "took {:?}", t.elapsed());
    assert_eq!(r.fake.diagnose_calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn without_page_text_one_diagnostic_look_supplies_it() {
    let r = rig(RepairMode::Shadow);
    *r.fake.diagnose_snap.lock().unwrap() = Some(page(&next_data(A)));
    // The sniff left a snapshot without html (a stream that then 403'd).
    let bare = PageSnapshot::new(PAGE);
    let res = go(&r, Some(bare), &Prior::default()).await;
    assert!(matches!(res, LadderResult::ShadowFound { .. }), "{res:?}");
    assert_eq!(r.fake.diagnose_calls.load(Ordering::SeqCst), 1);
    // A snapshot that has its html is not looked at again.
    let r = rig(RepairMode::Shadow);
    go(&r, Some(page(&next_data(A))), &Prior::default()).await;
    assert_eq!(r.fake.diagnose_calls.load(Ordering::SeqCst), 0);
    // And no page at all is nothing to repair, not a guess.
    let r = rig(RepairMode::Hold);
    let res = go(&r, None, &Prior::default()).await;
    assert!(matches!(res, LadderResult::NothingVerified), "{res:?}");
    assert_eq!(with_rows(&r), 0, "no page, so no recipe was tried");
}

#[tokio::test]
async fn cancel_ends_the_ladder_at_once_and_writes_nothing() {
    let mut fake = Fake::new();
    fake.probe_delay = Duration::from_secs(30);
    let r = rig_with(RepairMode::Hold, Duration::from_secs(60), fake);
    let cancel = CancellationToken::new();
    let c2 = cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(300)).await;
        c2.cancel();
    });
    let t = Instant::now();
    let res = run(&r.ctx, &r.job, OWNER, PAGE, Some(page(&next_data(A))), &Prior::default(), &cancel).await;
    assert!(matches!(res, LadderResult::Lost), "{res:?}");
    assert!(t.elapsed() < Duration::from_secs(3), "took {:?}", t.elapsed());
    assert!(r.fake.downloads().is_empty());
    assert!(events(&r).iter().all(|m| !m.contains("επισκευή")), "{:?}", events(&r));
    assert_eq!(r.repo.get_job(r.job.id).unwrap().unwrap().extraction_method, None);
}

#[tokio::test]
async fn a_lost_lease_ends_the_ladder_before_any_work_or_write() {
    let r = rig(RepairMode::Hold);
    let res = run(&r.ctx, &r.job, "someone-else", PAGE, Some(page(&next_data(A))), &Prior::default(), &CancellationToken::new()).await;
    assert!(matches!(res, LadderResult::Lost), "{res:?}");
    assert_eq!(r.fake.probes(), 0);
    assert!(r.fake.downloads().is_empty());
    assert_eq!(with_rows(&r), 0, "no recipe event for a job that is not ours");
    assert!(events(&r).iter().all(|m| !m.contains("επισκευή")), "{:?}", events(&r));
}

/// P17.36: the passive recipes run as one batch and their misses are recorded
/// after it. A lease lost while the batch ran (here: during a site recipe's
/// fetch) ends the ladder with no recipe event at all.
#[tokio::test]
async fn a_lease_lost_during_the_recipe_batch_writes_no_recipe_event() {
    use omni_core::recipe_score::{InsertOutcome, NewRecipe, Origin, ScopeKind};
    let r = rig(RepairMode::Hold);
    let rec = Recipe::from_json(
        r##"{"dsl_version":1,"steps":[{"op":"attr","css":"div#p","attr":"data-api"},{"op":"fetch","from":0,"ptr":"/u"},{"op":"media","from":1,"referer":"page"}]}"##,
    )
    .unwrap();
    let new = NewRecipe {
        scope_kind: ScopeKind::Site,
        scope_key: DOMAIN.to_string(),
        family: None,
        recipe_json: rec.canonical_json(),
        hash: recipe::scope_hash("site", DOMAIN, &rec),
        steps_hash: recipe::steps_hash(&rec),
        dsl_version: rec.dsl_version,
        origin: Origin::Admin,
    };
    assert!(matches!(r.repo.insert_recipe(&new, Utc::now()).unwrap(), InsertOutcome::Inserted(_)));
    let fetches = Arc::new(AtomicUsize::new(0));
    let (repo, id, n) = (r.repo.clone(), r.job.id, fetches.clone());
    *r.fake.fetch.hook.lock().unwrap() = Some(Box::new(move || {
        n.fetch_add(1, Ordering::SeqCst);
        assert!(repo.finish(id, OWNER, JobStatus::AwaitingApproval, None, None, None).unwrap());
    }));
    let snap = page(r#"<html><body><p>no video yet</p><div id="p" data-api="https://cdn.news.example.gr/api/1"></div></body></html>"#);
    let res = go(&r, Some(snap), &Prior::default()).await;
    assert!(matches!(res, LadderResult::Lost), "{res:?}");
    assert_eq!(fetches.load(Ordering::SeqCst), 1, "the lease was lost inside the batch");
    assert_eq!(with_rows(&r), 0, "no recipe event after the lease was lost");
    assert_eq!(r.fake.probes(), 0);
}

#[tokio::test]
async fn a_video_the_normal_path_already_tried_is_dropped_unless_the_referer_differs() {
    let tried = |referer: Option<&str>| Prior {
        tried: vec![Tried { url: A.to_string(), referer: referer.map(str::to_string) }],
        ..Default::default()
    };
    let r = rig(RepairMode::Shadow);
    let res = go(&r, Some(page(&next_data(A))), &tried(Some(PAGE))).await;
    assert!(matches!(res, LadderResult::NothingVerified), "{res:?}");
    assert_eq!(r.fake.probes(), 0, "the same address with the same referer is not tried again");
    let rows = r.repo.recipes_for_site(DOMAIN, None, Utc::now()).unwrap();
    let hit = rows.iter().find(|x| x.hash == shipped_hash("next_data_media")).unwrap();
    assert!(hit.site_state.is_none(), "a candidate dropped because it was already tried is no miss for its recipe");
    // The same address, tried by the sniffer with another referer, is a different request.
    let r = rig(RepairMode::Shadow);
    let res = go(&r, Some(page(&next_data(A))), &tried(Some("https://other.example/"))).await;
    assert!(matches!(res, LadderResult::ShadowFound { .. }), "{res:?}");
    // The match is on the normalized address.
    let r = rig(RepairMode::Shadow);
    let p = Prior { tried: vec![Tried { url: format!("{A}#t=0"), referer: Some(PAGE.to_string()) }], ..Default::default() };
    let res = go(&r, Some(page(&next_data(A))), &p).await;
    assert!(matches!(res, LadderResult::NothingVerified), "{res:?}");
    // A video MCR rejected is never offered again, whatever the referer.
    let r = rig(RepairMode::Shadow);
    let p = Prior { rejected_by_mcr: vec![A.to_string()], ..Default::default() };
    let res = go(&r, Some(page(&next_data(A))), &p).await;
    assert!(matches!(res, LadderResult::NothingVerified), "{res:?}");
    assert_eq!(r.fake.probes(), 0);
    let rows = r.repo.recipes_for_site(DOMAIN, None, Utc::now()).unwrap();
    let hit = rows.iter().find(|x| x.hash == shipped_hash("next_data_media")).unwrap();
    assert!(hit.site_state.is_none(), "MCR's rejection is recorded by the desk, not as a miss here");
}

#[tokio::test]
async fn an_unobserved_or_private_host_never_reaches_the_prober() {
    for bad in [
        "https://evil.example.org/a.mp4",
        "http://10.0.0.5/a.mp4",
        "http://169.254.169.254/a.mp4",
        "http://localhost/a.mp4",
        "http://[::1]/a.mp4",
        "https://cdn.news.example.gr:8443/a.mp4",
    ] {
        let r = rig(RepairMode::Hold);
        let res = go(&r, Some(page(&next_data(bad))), &Prior::default()).await;
        assert!(matches!(res, LadderResult::NothingVerified), "{bad}: {res:?}");
        assert_eq!(r.fake.probes(), 0, "{bad} reached the prober");
        assert!(r.fake.downloads().is_empty(), "{bad}");
    }
    // The page's own host is fine (control: the prober is reached).
    let r = rig(RepairMode::Hold);
    r.fake.script.lock().unwrap().push_back(Ok(RunOutcome::Held));
    go(&r, Some(page(&next_data(A))), &Prior::default()).await;
    assert_eq!(r.fake.probes(), 1);

    // A host the page used, but whose name now points inside: stopped at the gate.
    let mut snap = page(&next_data("https://cdn.other-cdn.net/a.mp4"));
    snap.network.push(NetworkEntry { url: "https://cdn.other-cdn.net/player.js".into(), ..Default::default() });
    let r = rig(RepairMode::Shadow);
    r.fake.resolves_to.lock().unwrap().insert("cdn.other-cdn.net".into(), "10.1.2.3".parse().unwrap());
    let res = go(&r, Some(snap.clone()), &Prior::default()).await;
    assert!(matches!(res, LadderResult::NothingVerified), "{res:?}");
    assert_eq!(r.fake.probes(), 0, "a name that resolves to a private address is not probed");
    let r = rig(RepairMode::Shadow);
    let res = go(&r, Some(snap), &Prior::default()).await;
    assert!(matches!(res, LadderResult::ShadowFound { .. }), "{res:?}");
}

#[tokio::test]
async fn an_explicit_port_passes_only_when_the_page_itself_used_it() {
    let url = "https://cdn.news.example.gr:8443/a.mp4";
    let mut snap = page(&next_data(url));
    snap.network.push(NetworkEntry { url: "https://cdn.news.example.gr:8443/seg-1.ts".into(), ..Default::default() });
    let r = rig(RepairMode::Shadow);
    let res = go(&r, Some(snap), &Prior::default()).await;
    assert!(matches!(res, LadderResult::ShadowFound { .. }), "the gate gets host:port from the network log: {res:?}");
}

#[tokio::test]
async fn the_host_is_resolved_again_just_before_the_download() {
    let r = rig(RepairMode::Hold);
    r.fake.host_public.store(false, Ordering::SeqCst);
    let res = go(&r, Some(page(&next_data(A))), &Prior::default()).await;
    assert!(matches!(res, LadderResult::NothingVerified), "{res:?}");
    assert!(r.fake.downloads().is_empty(), "a host that turned private is never downloaded from");
    assert!(events(&r).iter().any(|m| m.contains("δεν δείχνει πια σε δημόσια διεύθυνση")));
}

#[tokio::test]
async fn the_pipeline_gets_the_serialized_address_the_gate_verified() {
    let r = rig(RepairMode::Hold);
    r.fake.script.lock().unwrap().push_back(Ok(RunOutcome::Held));
    // Uppercase host and a dot segment: the gate's own form is what is downloaded.
    let raw = "https://CDN.News.Example.gr/v/../v/a.mp4";
    let res = go(&r, Some(page(&next_data(raw))), &Prior::default()).await;
    assert!(matches!(res, LadderResult::Held { .. }), "{res:?}");
    assert_eq!(r.fake.downloads()[0].0, "https://cdn.news.example.gr/v/a.mp4");
}

#[test]
fn jobs_are_classified_for_repair() {
    let dir = Scratch::new();
    let repo = Repository::new(dir.0.join("omni.db")).unwrap();
    let base = leased_job(&repo);
    let mk = |url: &str| {
        let mut j = base.clone();
        j.url = url.to_string();
        j
    };
    assert_eq!(job_kind(&mk(PAGE), PAGE), JobKind::WebPage);
    assert_eq!(job_kind(&mk("attachment://m1@example.gr/1"), "attachment://m1@example.gr/1"), JobKind::Attachment);
    assert_eq!(job_kind(&mk("https://wetransfer.com/downloads/abc"), "https://wetransfer.com/downloads/abc"), JobKind::Locker);
    let mut locker = mk(PAGE);
    locker.extraction_method = Some("locker".into());
    assert_eq!(job_kind(&locker, PAGE), JobKind::Locker);
    assert_eq!(job_kind(&mk("https://www.youtube.com/watch?v=abc"), "https://www.youtube.com/watch?v=abc"), JobKind::Platform);
    let mut sibling = mk(PAGE);
    sibling.parent_job_id = Some(7);
    assert_eq!(job_kind(&sibling, PAGE), JobKind::ArticleSibling);
    assert_eq!(job_kind(&mk("ftp://x/y"), "ftp://x/y"), JobKind::Other);
}

/// The ladder is reached only for an unresolved video on a web page with
/// repair on. The env panics on any call and no attempt may be recorded.
#[tokio::test]
async fn guarantee_no_other_failure_ever_calls_the_ladder() {
    let dir = Scratch::new();
    let repo = Repository::new(dir.0.join("omni.db")).unwrap();
    let job = leased_job(&repo);
    let cancel = CancellationToken::new();
    let snap = Some(page(&next_data(A)));
    let mut asked = 0;
    for mode in [RepairMode::Off, RepairMode::Shadow, RepairMode::Hold] {
        let ctx = RepairCtx { repo: repo.clone(), cfg: cfg(mode, Duration::from_secs(5)), env: Arc::new(PanicEnv) };
        for code in ErrorCode::ALL {
            if mode != RepairMode::Off && code == ErrorCode::VideoUnresolved {
                continue; // the one eligible shape is covered by the tests above
            }
            let tried = Tried::of(&job, PAGE, None, &[], None);
            let got = after_failure(&ctx, &job, OWNER, PAGE, code, &snap, tried, &cancel).await;
            assert!(got.is_none(), "{code:?} in {mode:?} reached the ladder");
            asked += 1;
        }
    }
    assert_eq!(asked, 3 * ErrorCode::ALL.len() - 2);
    assert!(repo.latest_attempt(job.id).unwrap().is_none(), "nothing was recorded");

    // Right code, wrong kind of job.
    let ctx = RepairCtx { repo: repo.clone(), cfg: cfg(RepairMode::Hold, Duration::from_secs(5)), env: Arc::new(PanicEnv) };
    for url in ["attachment://m1@example.gr/1", "https://wetransfer.com/downloads/abc", "https://www.youtube.com/watch?v=abc"] {
        let mut j = job.clone();
        j.url = url.to_string();
        let got = after_failure(&ctx, &j, OWNER, url, ErrorCode::VideoUnresolved, &snap, vec![], &cancel).await;
        assert!(got.is_none(), "{url}");
    }
    let mut sibling = job.clone();
    sibling.parent_job_id = Some(99);
    assert!(after_failure(&ctx, &sibling, OWNER, PAGE, ErrorCode::VideoUnresolved, &snap, vec![], &cancel).await.is_none());
    // A cancelled job, or one that is no longer ours.
    let stop = CancellationToken::new();
    stop.cancel();
    assert!(after_failure(&ctx, &job, OWNER, PAGE, ErrorCode::VideoUnresolved, &snap, vec![], &stop).await.is_none());
    assert!(after_failure(&ctx, &job, "someone-else", PAGE, ErrorCode::VideoUnresolved, &snap, vec![], &cancel).await.is_none());
    assert!(repo.latest_attempt(job.id).unwrap().is_none());
}

#[tokio::test]
async fn guarantee_repair_off_never_calls_the_ladder_even_for_an_unresolved_video() {
    let dir = Scratch::new();
    let repo = Repository::new(dir.0.join("omni.db")).unwrap();
    let job = leased_job(&repo);
    let ctx = RepairCtx { repo: repo.clone(), cfg: cfg(RepairMode::Off, Duration::from_secs(5)), env: Arc::new(PanicEnv) };
    let snap = Some(page(&next_data(A)));
    let got = after_failure(&ctx, &job, OWNER, PAGE, ErrorCode::VideoUnresolved, &snap, vec![], &CancellationToken::new()).await;
    assert!(got.is_none());
    assert!(repo.latest_attempt(job.id).unwrap().is_none());
    // `run` itself refuses too.
    let res = run(&ctx, &job, OWNER, PAGE, None, &Prior::default(), &CancellationToken::new()).await;
    assert!(matches!(res, LadderResult::NothingVerified));
    assert!(repo.latest_attempt(job.id).unwrap().is_none());
}

/// The eligible shape does reach the ladder (control for the guarantees above).
#[tokio::test]
async fn the_eligible_shape_reaches_the_ladder() {
    let r = rig(RepairMode::Shadow);
    let snap = Some(page(&next_data(A)));
    let got = after_failure(&r.ctx, &r.job, OWNER, PAGE, ErrorCode::VideoUnresolved, &snap, vec![], &CancellationToken::new()).await;
    assert!(matches!(got, Some(LadderResult::ShadowFound { .. })), "{got:?}");
    assert!(r.repo.latest_attempt(r.job.id).unwrap().is_some());
}

/// A page where three recipes each name a video (og:video, __NEXT_DATA__, ld+json),
/// so none of them records a miss from one run to the next.
fn triple(o: &str, n: &str, l: &str) -> PageSnapshot {
    let mut s = page(&format!("{}{}", og(o), next_data(n)));
    s.ld_json.push(format!(r#"{{"@type":"VideoObject","contentUrl":"{l}"}}"#));
    s
}

/// Lease the job again after MCR's "try again" and give the ladder a page.
async fn rerun(r: &Rig, snap: PageSnapshot) -> Option<LadderResult> {
    assert!(r.repo.lease_job_by_id(r.job.id, OWNER, 600).unwrap(), "the retried job is leasable");
    let job = r.repo.get_job(r.job.id).unwrap().unwrap();
    assert_eq!(job.error_code, None, "MCR's retry clears the error code; the ladder must not rely on it");
    after_failure(&r.ctx, &job, OWNER, PAGE, ErrorCode::VideoUnresolved, &Some(snap), vec![], &CancellationToken::new()).await
}

/// What the worker and the desk do around a held video, with the real
/// repository functions: the file is held, the job parked, then MCR decides.
fn park(r: &Rig) {
    assert!(r.repo.hold_output(r.job.id, OWNER, "temp/held/x/clip.mxf", 10, &"ab".repeat(32), Some(9.0), Utc::now() + chrono::Duration::hours(24)).unwrap());
    assert!(crate::worker::finish_held(&r.repo, r.job.id, OWNER).unwrap());
}

fn held_urls(r: &Rig) -> Vec<String> {
    r.fake.downloads().into_iter().map(|d| d.0).collect()
}

/// hold -> reject_held -> retry_job -> ladder: the rejected address is not held
/// again, with only that candidate and with a second one; a second rejection
/// drops both. Through the real repository flow, which clears `error_code`.
#[tokio::test]
async fn guarantee_a_video_mcr_rejected_is_not_held_again_after_a_retry() {
    let r = rig(RepairMode::Hold);
    let id = r.job.id;
    r.fake.script.lock().unwrap().push_back(Ok(RunOutcome::Held));
    let got = after_failure(&r.ctx, &r.job, OWNER, PAGE, ErrorCode::VideoUnresolved, &Some(triple(A, A, A)), vec![], &CancellationToken::new()).await;
    assert!(matches!(got, Some(LadderResult::Held { .. })), "{got:?}");
    park(&r);
    assert!(r.repo.reject_held(id, "wrong", "not the story", "desk").unwrap());
    assert!(r.repo.retry_job(id, None).unwrap());

    // Only the rejected video on the page: nothing to hold.
    let got = rerun(&r, triple(A, A, A)).await;
    assert!(matches!(got, Some(LadderResult::NothingVerified)), "{got:?}");
    assert_eq!(held_urls(&r), vec![A.to_string()], "the rejected video was not downloaded again");
    r.repo.finish(id, OWNER, JobStatus::RequiresReview, Some("VIDEO_UNRESOLVED"), None, None).unwrap();
    assert!(r.repo.retry_job(id, None).unwrap());

    // A second video on the page: that one is held.
    r.fake.script.lock().unwrap().push_back(Ok(RunOutcome::Held));
    let got = rerun(&r, triple(A, B, A)).await;
    assert!(matches!(got, Some(LadderResult::Held { .. })), "{got:?}");
    assert_eq!(held_urls(&r), vec![A.to_string(), B.to_string()]);
    park(&r);
    assert!(r.repo.reject_held(id, "wrong", "not the story", "desk").unwrap());
    assert!(r.repo.retry_job(id, None).unwrap());

    // Both rejected: only a third video is offered.
    r.fake.script.lock().unwrap().push_back(Ok(RunOutcome::Held));
    let got = rerun(&r, triple(A, B, C)).await;
    assert!(matches!(got, Some(LadderResult::Held { .. })), "{got:?}");
    assert_eq!(held_urls(&r), vec![A.to_string(), B.to_string(), C.to_string()], "A and B were both dropped");
    assert_eq!(r.repo.rejected_held_urls(id).unwrap(), vec![A.to_string(), B.to_string()]);
}

/// An expired hold is not a rejection: the same video may be held again.
#[tokio::test]
async fn an_expired_hold_is_not_treated_as_a_rejection() {
    let r = rig(RepairMode::Hold);
    let id = r.job.id;
    r.fake.script.lock().unwrap().push_back(Ok(RunOutcome::Held));
    let got = after_failure(&r.ctx, &r.job, OWNER, PAGE, ErrorCode::VideoUnresolved, &Some(page(&next_data(A))), vec![], &CancellationToken::new()).await;
    assert!(matches!(got, Some(LadderResult::Held { .. })), "{got:?}");
    park(&r);
    assert!(r.repo.expire_held(id, Utc::now()).unwrap());
    assert!(r.repo.retry_job(id, None).unwrap());
    r.fake.script.lock().unwrap().push_back(Ok(RunOutcome::Held));
    let got = rerun(&r, page(&next_data(A))).await;
    assert!(matches!(got, Some(LadderResult::Held { .. })), "{got:?}");
    assert_eq!(held_urls(&r), vec![A.to_string(), A.to_string()]);
}

/// A rooted host name ("host.") is refused before the download: the address pin
/// is keyed on the name without the dot.
#[tokio::test]
async fn a_rooted_host_name_is_never_downloaded() {
    let r = rig(RepairMode::Hold);
    r.fake.script.lock().unwrap().push_back(Ok(RunOutcome::Held));
    let res = go(&r, Some(page(&next_data("https://cdn.news.example.gr./v/a.mp4"))), &Prior::default()).await;
    assert!(matches!(res, LadderResult::NothingVerified), "{res:?}");
    assert!(r.fake.downloads().is_empty());
}

#[test]
fn every_ladder_answer_in_every_mode_has_its_disposition() {
    let budget = Duration::from_secs(180);
    let results = || {
        vec![
            LadderResult::Held { recipe_hash: "ab".repeat(32) },
            LadderResult::ShadowFound { verified: vec![] },
            LadderResult::NothingVerified,
            LadderResult::Exhausted,
            LadderResult::Lost,
        ]
    };
    for mode in [RepairMode::Off, RepairMode::Shadow, RepairMode::Hold] {
        for res in results() {
            let got = disposition(&res, mode, budget);
            let want = match (&res, mode) {
                (LadderResult::Held { .. }, _) => Disposition::Held,
                (LadderResult::Lost, _) => Disposition::Lost,
                (LadderResult::Exhausted, RepairMode::Hold) => {
                    Disposition::Finish { code: ErrorCode::RepairExhausted, message: "Η αυτόματη επισκευή δεν ολοκληρώθηκε μέσα σε 180 δευτερόλεπτα".into() }
                }
                _ => Disposition::Unchanged,
            };
            assert_eq!(got, want, "{res:?} in {mode:?}");
        }
    }
    // Shadow never changes how a job ends, not even for a spent budget.
    assert_eq!(disposition(&LadderResult::Exhausted, RepairMode::Shadow, budget), Disposition::Unchanged);
}

#[test]
fn a_repair_that_ran_out_of_time_counts_for_the_site_as_an_unresolved_video() {
    assert_eq!(site_code(ErrorCode::RepairExhausted), ErrorCode::VideoUnresolved);
    for code in ErrorCode::ALL {
        if code != ErrorCode::RepairExhausted {
            assert_eq!(site_code(code), code);
        }
    }
    assert!(omni_core::site_health::counts_against_site(site_code(ErrorCode::RepairExhausted).as_str()));
}

/// The run of the browser is not dropped when the ladder stops waiting.
#[tokio::test]
async fn detached_work_finishes_even_when_the_waiter_gives_up() {
    let done = Arc::new(AtomicBool::new(false));
    let d = done.clone();
    let waited = tokio::time::timeout(
        Duration::from_millis(50),
        detached(async move {
            tokio::time::sleep(Duration::from_millis(300)).await;
            d.store(true, Ordering::SeqCst);
            7
        }),
    )
    .await;
    assert!(waited.is_err(), "the waiter gave up");
    assert!(!done.load(Ordering::SeqCst));
    tokio::time::sleep(Duration::from_millis(800)).await;
    assert!(done.load(Ordering::SeqCst), "the work ran to its own end, closing what it opened");
    assert_eq!(detached(async { 7 }).await, Some(7));
}

/// Recipe evaluation time on a big invented page: all shipped recipes, one at
/// a time under the process-wide permit, inside a budget.
#[tokio::test]
async fn the_whole_recipe_pass_on_a_multi_megabyte_page_stays_inside_the_budget() {
    let filler: String = (0..14000)
        .map(|i| format!("<div class=\"c{i}\" data-x=\"v\"><span>lorem ipsum dolor sit amet {i}</span></div>"))
        .collect();
    let junk = "x".repeat(900 * 1024);
    let html = format!(
        "<html><head><meta property=\"og:title\" content=\"t\"></head><body>{filler}\
         <script>window.__NUXT__={{a:\"{junk}\"}}; var sources: [ {{ nothing: \"{junk}\" }} ];</script>\
         <script id=\"__NEXT_DATA__\" type=\"application/json\">{{\"junk\":\"{junk}\",\"video\":\"{A}\"}}</script>\
         {filler}</body></html>"
    );
    assert!(html.len() > 3 << 20, "{} bytes", html.len());
    let r = rig_with(RepairMode::Shadow, Duration::from_secs(60), Fake::new());
    let t = Instant::now();
    let res = go(&r, Some(page(&html)), &Prior::default()).await;
    let took = t.elapsed();
    eprintln!("recipe pass over {} MiB of html, {} recipes: {took:?}", html.len() >> 20, recipe::shipped().len());
    assert!(matches!(res, LadderResult::ShadowFound { .. } | LadderResult::NothingVerified), "{res:?}");
    assert!(took < Duration::from_secs(20), "the recipe pass took {took:?}");
    let at = r.repo.latest_attempt(r.job.id).unwrap().unwrap();
    assert!(at.duration_ms.unwrap() < 20_000);
}

// ------------------------------------------------ the approval card's evidence (P10.11b)

const PIC: &str = "https://cdn.news.example.gr/img/p.jpg";

/// A held row for the job and its directory, as the pipeline leaves them.
fn held_dir_for(r: &Rig) -> PathBuf {
    let dir = r._dir.0.join("held").join(r.job.id.to_string());
    std::fs::create_dir_all(&dir).unwrap();
    let mxf = dir.join("1_ANNA_TEST.mxf");
    std::fs::write(&mxf, b"not a real mxf").unwrap();
    let expires = Utc::now() + chrono::Duration::hours(24);
    assert!(r.repo.hold_output(r.job.id, OWNER, &mxf.to_string_lossy(), 14, "abc", Some(120.0), expires).unwrap());
    dir
}

/// A page with the shipped recipe's video, the page's stated length (2 min) and one article picture.
fn page_with_picture() -> PageSnapshot {
    let mut s = page(&next_data(A));
    s.ld_json.push(r#"{"@type":"VideoObject","duration":"PT2M"}"#.to_string());
    s.posters = vec![PIC.to_string()];
    s
}

/// The card step's cap in tests that are not about the cap: ffmpeg runs below
/// normal priority, and on a loaded machine the 45 s production cap ran out
/// mid-comparison (P14.7). The cap itself has its own test.
const TEST_CARD_CAP: Duration = Duration::from_secs(600);

fn hold_rig(card_ffmpeg: Option<PathBuf>, body: Option<Vec<u8>>) -> Rig {
    let mut fake = Fake::new();
    fake.card_ffmpeg = card_ffmpeg;
    fake.card_cap = Some(TEST_CARD_CAP);
    *fake.pics.body.lock().unwrap() = body;
    let r = rig_with(RepairMode::Hold, Duration::from_secs(60), fake);
    r.fake.script.lock().unwrap().push_back(Ok(RunOutcome::Held));
    r
}

/// A 4 s `_preview.mp4` of a moving picture and one frame of it as a PNG body.
async fn preview_and_picture(ffmpeg: &Path, dir: &Path) -> Vec<u8> {
    let run = |args: Vec<String>| async move {
        let o = omni_core::process::run(ffmpeg, &args, omni_core::process::RunOpts::new(Duration::from_secs(60))).await.unwrap();
        assert!(o.success, "{}", o.stderr_tail);
    };
    let s = |a: &[&str]| a.iter().map(|x| x.to_string()).collect::<Vec<_>>();
    let preview = dir.join("_preview.mp4").to_string_lossy().into_owned();
    let mut a = s(&["-y", "-v", "error", "-f", "lavfi", "-i", "mandelbrot=size=640x360:rate=25", "-t", "4", "-c:v", "libx264", "-preset", "ultrafast", "-pix_fmt", "yuv420p"]);
    a.push(preview);
    run(a).await;
    let png = dir.join("pic.png");
    let mut a = s(&["-y", "-v", "error", "-f", "lavfi", "-i", "mandelbrot=size=640x360:rate=25", "-ss", "2", "-frames:v", "1"]);
    a.push(png.to_string_lossy().into_owned());
    run(a).await;
    let bytes = std::fs::read(&png).unwrap();
    std::fs::remove_file(png).unwrap();
    bytes
}

#[tokio::test]
async fn a_held_run_records_the_picture_evidence_and_the_pages_stated_length_on_the_attempt() {
    let Some(ffmpeg) = tool("ffmpeg") else {
        eprintln!("WARNING: skipping the card evidence ladder test -- bin/ffmpeg.exe missing");
        return;
    };
    let r = hold_rig(Some(ffmpeg.clone()), None);
    let dir = held_dir_for(&r);
    *r.fake.pics.body.lock().unwrap() = Some(preview_and_picture(&ffmpeg, &dir).await);
    let res = go(&r, Some(page_with_picture()), &Prior::default()).await;
    assert!(matches!(res, LadderResult::Held { .. }), "{res:?}");
    assert_eq!(r.fake.pics.calls.load(Ordering::SeqCst), 1, "card evidence runs once");
    let at = r.repo.latest_held_attempt(r.job.id).unwrap().unwrap();
    assert_eq!(at.image_host.as_deref(), Some("cdn.news.example.gr"));
    assert!(at.image_distance.is_some_and(|d| d <= 10), "{:?}", at.image_distance);
    assert!(at.image_frame_secs.is_some_and(|t| (t - 2.0).abs() <= 1.0), "{:?}", at.image_frame_secs);
    assert_eq!(at.expected_secs, Some(120.0));
    assert!(dir.join("_article.jpg").is_file() && dir.join("_frame.jpg").is_file());
    assert!(!dir.join("_article.src").exists());
}

#[tokio::test]
async fn a_card_evidence_failure_never_changes_the_hold() {
    // ffmpeg cannot even start, and a picture that is only a header: the step fails.
    for body in [Some([&[0xFF, 0xD8, 0xFF][..], &[1u8; 64][..]].concat()), None] {
        let r = hold_rig(Some(PathBuf::from("no-such-ffmpeg.exe")), body.clone());
        let dir = held_dir_for(&r);
        let res = go(&r, Some(page_with_picture()), &Prior::default()).await;
        let hash = shipped_hash("next_data_media");
        let LadderResult::Held { recipe_hash } = res else { panic!("expected Held, got {res:?}") };
        assert_eq!(recipe_hash, hash);
        assert_eq!(r.fake.pics.calls.load(Ordering::SeqCst), 1, "the step ran ({})", body.is_some());
        let at = r.repo.latest_held_attempt(r.job.id).unwrap().unwrap();
        assert_eq!((at.outcome.as_deref(), at.held_url.as_deref(), at.next_index), (Some("held"), Some(A), 0));
        assert_eq!(at.recipe_hash.as_deref(), Some(hash.as_str()));
        assert_eq!((at.image_distance, at.image_frame_secs, at.image_host), (None, None, None), "nothing written");
        assert_eq!(at.expected_secs, Some(120.0), "the page's length is recorded regardless");
        assert!(!dir.join("_article.jpg").exists() && !dir.join("_article.src").exists());
        assert!(r.repo.waiting_held(r.job.id).unwrap().is_some(), "the hold stands");
    }
}

/// The card step has its own cap; a picture that never arrives cannot hold the job.
#[tokio::test]
async fn a_picture_that_never_arrives_ends_at_the_card_cap_and_the_hold_stands() {
    let mut fake = Fake::new();
    fake.card_ffmpeg = Some(PathBuf::from("no-such-ffmpeg.exe"));
    fake.card_cap = Some(Duration::from_millis(800));
    fake.pics.hang.store(true, Ordering::SeqCst);
    let r = rig_with(RepairMode::Hold, Duration::from_secs(60), fake);
    r.fake.script.lock().unwrap().push_back(Ok(RunOutcome::Held));
    let dir = held_dir_for(&r);
    let started = Instant::now();
    let res = go(&r, Some(page_with_picture()), &Prior::default()).await;
    assert!(started.elapsed() < Duration::from_secs(4), "took {:?}", started.elapsed());
    let hash = shipped_hash("next_data_media");
    let LadderResult::Held { recipe_hash } = res else { panic!("expected Held, got {res:?}") };
    assert_eq!(recipe_hash, hash);
    assert_eq!(r.fake.pics.calls.load(Ordering::SeqCst), 1, "the step did start");
    let at = r.repo.latest_held_attempt(r.job.id).unwrap().unwrap();
    assert_eq!((at.outcome.as_deref(), at.held_url.as_deref(), at.next_index), (Some("held"), Some(A), 0));
    assert_eq!((at.image_distance, at.image_frame_secs, at.image_host), (None, None, None));
    assert!(!dir.join("_card_work").exists() && !dir.join("_article.jpg").exists());
    assert!(r.repo.waiting_held(r.job.id).unwrap().is_some());
}

#[tokio::test]
async fn without_card_tools_or_in_shadow_no_picture_is_ever_fetched() {
    let r = hold_rig(None, Some(vec![0xFF, 0xD8, 0xFF, 0]));
    held_dir_for(&r);
    assert!(matches!(go(&r, Some(page_with_picture()), &Prior::default()).await, LadderResult::Held { .. }));
    assert_eq!(r.fake.pics.calls.load(Ordering::SeqCst), 0);
    let mut fake = Fake::new();
    fake.card_ffmpeg = Some(PathBuf::from("no-such-ffmpeg.exe"));
    let r = rig_with(RepairMode::Shadow, Duration::from_secs(60), fake);
    assert!(matches!(go(&r, Some(page_with_picture()), &Prior::default()).await, LadderResult::ShadowFound { .. }));
    assert_eq!(r.fake.pics.calls.load(Ordering::SeqCst), 0, "shadow holds nothing, so there is no card");
}

#[tokio::test]
async fn a_lease_lost_during_the_card_step_writes_no_image_columns() {
    let Some(ffmpeg) = tool("ffmpeg") else {
        eprintln!("WARNING: skipping the lost-lease card test -- bin/ffmpeg.exe missing");
        return;
    };
    let r = hold_rig(Some(ffmpeg.clone()), None);
    let dir = held_dir_for(&r);
    *r.fake.pics.body.lock().unwrap() = Some(preview_and_picture(&ffmpeg, &dir).await);
    // The picture arrives, but the job is no longer this worker's by then.
    let (repo, id) = (r.repo.clone(), r.job.id);
    *r.fake.pics.hook.lock().unwrap() = Some(Box::new(move || {
        assert!(repo.finish(id, OWNER, JobStatus::AwaitingApproval, None, None, None).unwrap());
    }));
    let res = go(&r, Some(page_with_picture()), &Prior::default()).await;
    assert!(matches!(res, LadderResult::Held { .. }), "{res:?}");
    assert_eq!(r.fake.pics.calls.load(Ordering::SeqCst), 1);
    let at = r.repo.latest_held_attempt(r.job.id).unwrap().unwrap();
    assert_eq!((at.image_distance, at.image_frame_secs, at.image_host), (None, None, None));
    assert!(!dir.join("_article.jpg").exists() && !dir.join("_frame.jpg").exists(), "a lost job keeps no picture files");
}

// --------------------------------------------------------- through the real engine

fn tool(name: &str) -> Option<PathBuf> {
    let p = Path::new(env!("CARGO_MANIFEST_DIR")).join("bin").join(format!("{name}.exe"));
    p.exists().then_some(p)
}

/// A tiny HTTP server for one directory: GET and HEAD, whole files only.
async fn serve(dir: PathBuf) -> SocketAddr {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        loop {
            let Ok((mut sock, _)) = listener.accept().await else { return };
            let dir = dir.clone();
            tokio::spawn(async move {
                let mut buf = vec![0u8; 8192];
                let mut got = 0;
                loop {
                    let Ok(n) = sock.read(&mut buf[got..]).await else { return };
                    if n == 0 {
                        return;
                    }
                    got += n;
                    if buf[..got].windows(4).any(|w| w == b"\r\n\r\n") || got == buf.len() {
                        break;
                    }
                }
                let head = String::from_utf8_lossy(&buf[..got]).to_string();
                let mut first = head.lines().next().unwrap_or("").split_whitespace();
                let (method, path) = (first.next().unwrap_or(""), first.next().unwrap_or(""));
                let name = path.trim_start_matches('/').split('?').next().unwrap_or("").to_string();
                let body = if name.contains(['/', '\\']) { None } else { std::fs::read(dir.join(&name)).ok() };
                let reply = match &body {
                    Some(b) => format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: video/mp4\r\nContent-Length: {}\r\nAccept-Ranges: none\r\nConnection: close\r\n\r\n",
                        b.len()
                    ),
                    None => "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_string(),
                };
                let _ = sock.write_all(reply.as_bytes()).await;
                if method == "GET" {
                    if let Some(b) = body {
                        let _ = sock.write_all(&b).await;
                    }
                }
                let _ = sock.shutdown().await;
            });
        }
    });
    addr
}

const FAKE_HOST: &str = "cdn.news.example.test";

/// The real ffprobe, with the made-up name mapped to the local server.
struct Rewriting {
    inner: ToolProber,
    addr: SocketAddr,
}
#[async_trait]
impl Prober for Rewriting {
    async fn probe(&self, cand: &Candidate) -> std::result::Result<ProbeInfo, String> {
        let mut c = cand.clone();
        c.url = cand.url.replace(&format!("{FAKE_HOST}:{}", self.addr.port()), &self.addr.to_string());
        self.inner.probe(&c).await
    }
}

struct ToLoopback;
#[async_trait]
impl Resolver for ToLoopback {
    async fn resolve(&self, _host: &str, _port: u16) -> std::result::Result<Vec<IpAddr>, EgressError> {
        Ok(vec!["127.0.0.1".parse().unwrap()])
    }
}

/// The real prober and the real pipeline; only the name is made up.
struct Local {
    engine: Arc<BroadcastEngine>,
    prober: Rewriting,
    addr: SocketAddr,
    fetch: NoFetch,
}

#[async_trait]
impl Env for Local {
    async fn diagnose(&self, _: &str, _: u64) -> Option<PageSnapshot> {
        None
    }
    fn fetcher(&self) -> &dyn Fetcher {
        &self.fetch
    }
    fn prober(&self) -> &dyn Prober {
        &self.prober
    }
    fn resolver(&self) -> &dyn Resolver {
        &ToLoopback
    }
    fn is_ad(&self, _: &str) -> bool {
        false
    }
    fn allow_loopback(&self) -> bool {
        true
    }
    async fn host_is_public(&self, _: &str, _: u16) -> bool {
        true
    }
    async fn download(
        &self,
        mut job: Job,
        owner: &str,
        referer: Option<String>,
        cancel: &CancellationToken,
        mode: DeliveryMode,
    ) -> Result<RunOutcome> {
        job.url = job.url.replace(&format!("{FAKE_HOST}:{}", self.addr.port()), &self.addr.to_string());
        self.engine.process_job_mode(job, owner, referer.as_deref(), Some(omni_browser::browser::current_user_agent()), None, Some(cancel.clone()), mode).await
    }
}

/// A page whose `__NEXT_DATA__` names a local mp4: found by a shipped recipe,
/// verified by the gate with real ffprobe, downloaded by the real pipeline in
/// Hold mode. The job waits for MCR; nothing reaches the watchfolder.
#[tokio::test]
async fn a_repaired_video_goes_through_the_real_pipeline_and_waits_for_mcr() {
    let (Some(ffmpeg), Some(ffprobe), Some(bmx), Some(ytdlp)) =
        (tool("ffmpeg"), tool("ffprobe"), tool("bmxtranswrap"), tool("yt-dlp"))
    else {
        eprintln!("WARNING: skipping the repair pipeline test -- ffmpeg/ffprobe/bmxtranswrap/yt-dlp not in bin/");
        return;
    };
    // The clip is served on this machine: the probes' and the pipeline's yt-dlp
    // egress proxies (P18.9) admit loopback for it.
    // `[::1]` for `player_job_tests`: the allowance is the whole process's.
    let loopback = omni_core::net::CidrSet::parse(&["127.0.0.1/32".to_string(), "::1/128".to_string()]).unwrap();
    omni_core::egress_proxy::set_allow(loopback.clone());
    let dir = Scratch::new();
    let root = dir.0.clone();
    let www = root.join("www");
    std::fs::create_dir_all(&www).unwrap();
    let args: Vec<String> = [
        "-y", "-v", "error", "-f", "lavfi", "-i", "testsrc2=size=640x360:rate=25:duration=6", "-f", "lavfi", "-i",
        "sine=frequency=440:sample_rate=48000:duration=6", "-c:v", "libx264", "-pix_fmt", "yuv420p", "-c:a", "aac",
        "-shortest", "-movflags", "+faststart",
    ]
    .iter()
    .map(|s| s.to_string())
    .chain([www.join("clip.mp4").to_string_lossy().into_owned()])
    .collect();
    let made = omni_core::process::run(&ffmpeg, &args, omni_core::process::RunOpts::new(Duration::from_secs(120))).await.unwrap();
    assert!(made.success, "could not make the clip");
    let addr = serve(www).await;

    let repo = Repository::new(root.join("omni.db")).unwrap();
    repo.sync_shipped(&recipe::shipped_for_store(), Utc::now()).unwrap();
    std::fs::create_dir_all(root.join("watchfolder")).unwrap();
    let engine = Arc::new(BroadcastEngine::new(
        repo.clone(),
        ytdlp.clone(),
        ffmpeg.clone(),
        ffprobe.clone(),
        bmx,
        root.join("temp"),
        root.join("watchfolder"),
    ));
    let pacer = engine.pacer();
    let env = Local {
        engine,
        prober: Rewriting { inner: ToolProber::new(ffprobe, Some(ytdlp), Some(&ffmpeg), &pacer).with_egress(loopback), addr },
        addr,
        fetch: NoFetch,
    };
    let ctx = RepairCtx { repo: repo.clone(), cfg: cfg(RepairMode::Hold, Duration::from_secs(120)), env: Arc::new(env) };

    let page_url = "https://news.example.test/story/1";
    let id = repo
        .enqueue(&NewJob::new(page_url, "1_ANNA_TEST", "ANNA"), omni_core::repository::DEFAULT_DEDUP_WINDOW_HOURS)
        .unwrap()
        .job_id();
    let job = repo.lease_job(OWNER, 600).unwrap().expect("leased");
    assert_eq!(job.id, id);
    let media = format!("http://{FAKE_HOST}:{}/clip.mp4", addr.port());
    let mut snap = PageSnapshot::new(page_url);
    snap.html = Some(next_data(&media));
    snap.network.push(NetworkEntry { url: format!("http://{FAKE_HOST}:{}/poster.jpg", addr.port()), ..Default::default() });

    let cancel = CancellationToken::new();
    let got = after_failure(&ctx, &job, OWNER, page_url, ErrorCode::VideoUnresolved, &Some(snap), vec![], &cancel).await;
    let Some(LadderResult::Held { recipe_hash }) = got else {
        let ev: Vec<String> = repo.get_job_events(id, 100).unwrap().into_iter().map(|e| e.message).collect();
        panic!("expected Held, got {got:?}; events: {ev:?}")
    };
    assert_eq!(recipe_hash, shipped_hash("next_data_media"));
    // The worker, not the ladder, parks the job.
    assert_eq!(repo.get_job(id).unwrap().unwrap().status, JobStatus::Running);
    assert!(crate::worker::finish_held(&repo, id, OWNER).unwrap());

    let job = repo.get_job(id).unwrap().unwrap();
    assert_eq!(job.status, JobStatus::AwaitingApproval);
    assert_eq!(job.extraction_method, Some(format!("repair:recipe:{}", &recipe_hash[..8])));
    let held = repo.waiting_held(id).unwrap().expect("a waiting held row");
    let held_dir = root.join("temp").join("held").join(id.to_string());
    let names: Vec<String> =
        std::fs::read_dir(&held_dir).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
    assert!(names.iter().any(|n| n.ends_with(".mxf")), "the held MXF: {names:?}");
    assert!(names.iter().any(|n| n.contains("preview")), "the preview: {names:?}");
    assert_eq!(held.sha256, omni_core::held::sha256_file(&held_dir.join("1_ANNA_TEST.mxf")).unwrap());
    assert_eq!(std::fs::read_dir(root.join("watchfolder")).unwrap().count(), 0, "nothing in the watchfolder");
    assert!(!root.join("temp").join("jobs").join(id.to_string()).exists(), "the job's workspace is removed");
    let at = repo.latest_attempt(id).unwrap().unwrap();
    assert_eq!((at.outcome.as_deref(), at.mode.as_str()), (Some("held"), "hold"));
    assert!(at.candidates_json.unwrap().contains("clip.mp4"));
}

// ------------------------------------------- the worker's own path, through run_job

fn engine_in(root: &Path, tools: Option<(PathBuf, PathBuf, PathBuf)>) -> Arc<BroadcastEngine> {
    let (ffmpeg, ffprobe, bmx) = tools.unwrap_or_else(|| (root.join("no-ffmpeg.exe"), root.join("no-ffprobe.exe"), root.join("no-bmx.exe")));
    std::fs::create_dir_all(root.join("watchfolder")).unwrap();
    Arc::new(BroadcastEngine::new(
        Repository::new(root.join("omni.db")).unwrap(),
        root.join("no-yt-dlp.exe"),
        ffmpeg,
        ffprobe,
        bmx,
        root.join("temp"),
        root.join("watchfolder"),
    ))
}

async fn work(repo: &Repository, engine: &Arc<BroadcastEngine>, root: &Path, job: Job, mode: RepairMode) {
    let ctx = RepairCtx { repo: repo.clone(), cfg: cfg(mode, Duration::from_secs(5)), env: Arc::new(PanicEnv) };
    let health = omni_core::health::HealthState::new();
    let canary = Arc::new(crate::canary::CanaryEnv::new(repo.clone(), health.clone(), root.join("bin"), "stable".into()));
    crate::worker::run_job(repo, engine, OWNER, job, CancellationToken::new(), &root.join("evidence"), &ctx, &health, &canary)
        .await
        .unwrap();
}

/// A failure that is not an unresolved video on a web page ends exactly as
/// before, with the ladder (a panicking env) never reached, in every mode.
#[tokio::test]
async fn guarantee_a_non_eligible_failure_through_run_job_never_calls_the_ladder() {
    for mode in [RepairMode::Off, RepairMode::Shadow, RepairMode::Hold] {
        let dir = Scratch::new();
        let root = dir.0.clone();
        let engine = engine_in(&root, None);
        let repo = Repository::new(root.join("omni.db")).unwrap();
        let mut new = NewJob::new("attachment://m1@example.gr/1", "1_ANNA_TEST", "ANNA");
        new.extraction_method = Some("attachment".into());
        let id = repo.enqueue(&new, omni_core::repository::DEFAULT_DEDUP_WINDOW_HOURS).unwrap().job_id();
        let job = repo.lease_job(OWNER, 600).unwrap().expect("leased");
        assert_eq!(job.id, id);
        work(&repo, &engine, &root, job, mode).await;
        let done = repo.get_job(id).unwrap().unwrap();
        assert_ne!(done.status, JobStatus::AwaitingApproval, "{mode:?}");
        assert!(done.status.is_terminal() || done.status == JobStatus::ManualDownload, "{mode:?}: {:?}", done.status);
        assert!(repo.latest_attempt(id).unwrap().is_none(), "{mode:?}: the ladder left a record");
    }
}

/// A job whose normal path succeeds never reaches the ladder: it is delivered,
/// COMPLETED, and the panicking env is never touched.
#[tokio::test]
async fn guarantee_a_successful_job_never_calls_the_ladder() {
    let (Some(ffmpeg), Some(ffprobe), Some(bmx)) = (tool("ffmpeg"), tool("ffprobe"), tool("bmxtranswrap")) else {
        eprintln!("WARNING: skipping the successful-job guarantee -- ffmpeg/ffprobe/bmxtranswrap not in bin/");
        return;
    };
    let dir = Scratch::new();
    let root = dir.0.clone();
    let source = root.join("attachments").join("1").join("source.mp4");
    std::fs::create_dir_all(source.parent().unwrap()).unwrap();
    let args: Vec<String> = [
        "-y", "-v", "error", "-f", "lavfi", "-i", "testsrc2=size=1280x720:rate=25:duration=2", "-f", "lavfi", "-i",
        "sine=frequency=1000:sample_rate=48000:duration=2", "-c:v", "libx264", "-pix_fmt", "yuv420p", "-c:a", "aac", "-shortest",
    ]
    .iter()
    .map(|s| s.to_string())
    .chain([source.to_string_lossy().into_owned()])
    .collect();
    assert!(omni_core::process::run(&ffmpeg, &args, omni_core::process::RunOpts::new(Duration::from_secs(120))).await.unwrap().success);
    let engine = engine_in(&root, Some((ffmpeg, ffprobe, bmx)));
    let repo = Repository::new(root.join("omni.db")).unwrap();
    let mut new = NewJob::new("attachment://m1@example.gr/1", "1_ANNA_TEST", "ANNA");
    new.extraction_method = Some("attachment".into());
    new.status = JobStatus::ManualDownload;
    let id = repo.enqueue(&new, omni_core::repository::DEFAULT_DEDUP_WINDOW_HOURS).unwrap().job_id();
    assert!(repo.attach_source(id, &source.to_string_lossy()).unwrap());
    let job = repo.lease_job(OWNER, 600).unwrap().expect("released job is leasable");
    work(&repo, &engine, &root, job, RepairMode::Hold).await;
    let done = repo.get_job(id).unwrap().unwrap();
    assert_eq!(done.status, JobStatus::Completed, "{:?}", done.error_message);
    assert!(repo.latest_attempt(id).unwrap().is_none());
    assert_eq!(std::fs::read_dir(root.join("watchfolder")).unwrap().filter(|e| e.as_ref().unwrap().file_name().to_string_lossy().ends_with(".mxf")).count(), 1);
}

// ---- P10.11c: recipes with live actions, one live page load per ladder run ----

const LIVE_A: &str = "https://cdn.news.example.gr/live/a.m3u8";
const LIVE_B: &str = "https://cdn.news.example.gr/live/b.m3u8";
/// A video host the passive page never showed: observed only after the click.
const LIVE_OTHER: &str = "https://video.player-cdn.example.net/live/c.m3u8";

/// Store a recipe of `scope` ("site" on the page's domain, or "generic");
/// steps `[click css, net re, media]`. Returns its row id.
fn add_live_recipe(r: &Rig, scope: &str, click: &str, url_re: &str) -> i64 {
    use omni_core::recipe_score::{InsertOutcome, NewRecipe, Origin, ScopeKind};
    let json = format!(
        r#"{{"dsl_version":1,"steps":[{{"op":"click","css":"{click}"}},{{"op":"net","url_re":"{url_re}"}},{{"op":"media","from":1,"referer":"page"}}]}}"#
    );
    let rec = Recipe::from_json(&json).unwrap();
    let key = if scope == "site" { DOMAIN } else { "live-test" };
    let new = NewRecipe {
        scope_kind: if scope == "site" { ScopeKind::Site } else { ScopeKind::Generic },
        scope_key: key.to_string(),
        family: None,
        recipe_json: rec.canonical_json(),
        hash: recipe::scope_hash(scope, key, &rec),
        steps_hash: recipe::steps_hash(&rec),
        dsl_version: rec.dsl_version,
        origin: Origin::Admin,
    };
    match r.repo.insert_recipe(&new, Utc::now()).unwrap() {
        InsertOutcome::Inserted(id) | InsertOutcome::Merged(id) => id,
        other => panic!("recipe not stored: {other:?}"),
    }
}

fn live_page(urls: &[&str]) -> PageSnapshot {
    let mut s = page("<html><body><button id=\"load\">play</button></body></html>");
    for u in urls {
        s.network.push(NetworkEntry {
            url: (*u).to_string(),
            method: Some("GET".into()),
            status: Some(200),
            mime: None,
            resource_type: None,
            frame_id: None,
        });
    }
    s
}

fn set_live(f: &Fake, snap: PageSnapshot, complete: LiveRun, outcomes: &[&str]) {
    *f.live_result.lock().unwrap() = Some((snap, complete, outcomes.iter().map(|s| s.to_string()).collect()));
}

/// Whether the recipe has an event row on the page's domain.
fn has_event(r: &Rig, id: i64) -> bool {
    r.repo.recipes_for_site(DOMAIN, None, Utc::now()).unwrap().iter().find(|x| x.id == id).unwrap().site_state.is_some()
}

fn blank() -> PageSnapshot {
    page("<html><body><p>no video yet</p></body></html>")
}

#[tokio::test]
async fn three_live_recipes_cost_one_live_load_and_those_sharing_its_actions_are_all_read() {
    let fake = Fake::new();
    let live_o = "https://cdn.news.example.gr/live/o.m3u8";
    set_live(&fake, live_page(&[LIVE_A, LIVE_B, live_o]), LiveRun::Complete, &["clicked"]);
    let r = rig_with(RepairMode::Shadow, Duration::from_secs(120), fake);
    // (id, click, the address its regex finds): two share the actions, one differs.
    let made = [
        (add_live_recipe(&r, "site", "#play", "a[.]m3u8"), "#play", LIVE_A),
        (add_live_recipe(&r, "site", "#play", "b[.]m3u8"), "#play", LIVE_B),
        (add_live_recipe(&r, "site", "#load", "o[.]m3u8"), "#load", live_o),
    ];
    // Which one the ladder takes first is the store's ranking, not this test's business.
    let order: Vec<i64> = r.repo.recipes_for_site(DOMAIN, None, Utc::now()).unwrap().iter().map(|x| x.id).collect();
    let first = made.iter().min_by_key(|m| order.iter().position(|i| *i == m.0).unwrap()).unwrap();
    let res = go(&r, Some(blank()), &Prior::default()).await;
    let LadderResult::ShadowFound { verified } = res else { panic!("expected a find, got {res:?}") };
    assert_eq!(r.fake.live_calls.load(Ordering::SeqCst), 1, "one live load, three live recipes");
    assert_eq!(*r.fake.live_seen.lock().unwrap(), vec![vec![LiveAction::Click(first.1.into())]]);
    let mut urls: Vec<String> = verified.iter().map(|v| v.candidate.url.clone()).collect();
    urls.sort();
    let mut want: Vec<String> = made.iter().filter(|m| m.1 == first.1).map(|m| m.2.to_string()).collect();
    want.sort();
    assert_eq!(want.len(), 2, "the test needs the shared pair to be first");
    assert_eq!(urls, want, "every recipe sharing the first one's actions was read, no other");
    for m in &made {
        assert!(!has_event(&r, m.0), "a read recipe found its video; one with other actions is skipped without an event");
    }
    let at = r.repo.latest_attempt(r.job.id).unwrap().unwrap();
    assert_eq!(at.rung.as_deref(), Some("recipes_live:clicked"));
}

#[tokio::test]
async fn a_live_candidate_goes_through_the_gate_with_the_passive_ones() {
    let fake = Fake::new();
    set_live(&fake, live_page(&[LIVE_A]), LiveRun::Complete, &["clicked"]);
    let r = rig_with(RepairMode::Shadow, Duration::from_secs(120), fake);
    add_live_recipe(&r, "site", "#load", "a[.]m3u8");
    let res = go(&r, Some(page(&next_data(B))), &Prior::default()).await;
    let LadderResult::ShadowFound { verified } = res else { panic!("expected a find, got {res:?}") };
    let urls: Vec<&str> = verified.iter().map(|v| v.candidate.url.as_str()).collect();
    assert!(urls.contains(&B) && urls.contains(&LIVE_A), "{urls:?}");
    assert_eq!(r.fake.probes(), 2, "one gate run for both");
    assert!(verified.iter().find(|v| v.candidate.url == LIVE_A).unwrap().candidate.origin.starts_with("recipe:"));
}

#[tokio::test]
async fn hosts_seen_only_after_the_click_count_as_observed_for_the_gate() {
    let fake = Fake::new();
    set_live(&fake, live_page(&[LIVE_OTHER]), LiveRun::Complete, &["clicked"]);
    let r = rig_with(RepairMode::Shadow, Duration::from_secs(120), fake);
    add_live_recipe(&r, "site", "#load", "c[.]m3u8");
    let res = go(&r, Some(blank()), &Prior::default()).await;
    let LadderResult::ShadowFound { verified } = res else { panic!("expected a find, got {res:?}") };
    assert_eq!(verified[0].candidate.url, LIVE_OTHER);
}

#[tokio::test]
async fn an_incomplete_live_run_gives_no_candidates_and_no_events() {
    let fake = Fake::new();
    // The click found nothing; the network shows a video anyway (must not be used).
    set_live(&fake, live_page(&[LIVE_A]), LiveRun::Inconclusive, &["timeout"]);
    let r = rig_with(RepairMode::Shadow, Duration::from_secs(120), fake);
    let id = add_live_recipe(&r, "site", "#load", "a[.]m3u8");
    let res = go(&r, Some(blank()), &Prior::default()).await;
    assert!(matches!(res, LadderResult::NothingVerified), "{res:?}");
    assert_eq!(r.fake.probes(), 0);
    assert!(!has_event(&r, id), "an incomplete run says nothing about the recipe");
    let at = r.repo.latest_attempt(r.job.id).unwrap().unwrap();
    assert_eq!(at.rung.as_deref(), Some("recipes_live:timeout"));
}

#[tokio::test]
async fn a_complete_live_run_that_finds_nothing_is_a_miss_for_the_recipe() {
    let fake = Fake::new();
    set_live(&fake, live_page(&[]), LiveRun::Complete, &["clicked"]);
    let r = rig_with(RepairMode::Shadow, Duration::from_secs(120), fake);
    let id = add_live_recipe(&r, "site", "#load", "a[.]m3u8");
    let res = go(&r, Some(blank()), &Prior::default()).await;
    assert!(matches!(res, LadderResult::NothingVerified), "{res:?}");
    assert!(has_event(&r, id), "complete run, no value: NoCandidate");
}

#[tokio::test]
async fn a_live_candidate_the_gate_rejects_conclusively_is_a_miss_for_the_recipe() {
    let fake = Fake::new();
    fake.probe.lock().unwrap().insert(LIVE_A.to_string(), Err("ffprobe could not read the address".to_string()));
    set_live(&fake, live_page(&[LIVE_A]), LiveRun::Complete, &["clicked"]);
    let r = rig_with(RepairMode::Shadow, Duration::from_secs(120), fake);
    let id = add_live_recipe(&r, "site", "#load", "a[.]m3u8");
    let res = go(&r, Some(blank()), &Prior::default()).await;
    assert!(matches!(res, LadderResult::NothingVerified), "{res:?}");
    assert_eq!(r.fake.probes(), 1);
    assert!(has_event(&r, id));
}

#[tokio::test]
async fn with_less_than_thirty_seconds_left_there_is_no_live_load() {
    let fake = Fake::new();
    set_live(&fake, live_page(&[LIVE_A]), LiveRun::Complete, &["clicked"]);
    let r = rig_with(RepairMode::Shadow, Duration::from_secs(25), fake);
    let id = add_live_recipe(&r, "site", "#load", "a[.]m3u8");
    let res = go(&r, Some(blank()), &Prior::default()).await;
    assert!(matches!(res, LadderResult::NothingVerified), "{res:?}");
    assert_eq!(r.fake.live_calls.load(Ordering::SeqCst), 0);
    assert!(!has_event(&r, id), "a recipe that was not tried has no event");
}

#[tokio::test]
async fn cancel_during_the_live_load_is_lost_and_writes_nothing() {
    let mut fake = Fake::new();
    fake.live_hangs = true;
    let r = rig_with(RepairMode::Hold, Duration::from_secs(120), fake);
    let id = add_live_recipe(&r, "site", "#load", "a[.]m3u8");
    let cancel = CancellationToken::new();
    // Cancel once the live load has started (P14.7: a fixed 300 ms timer could
    // fire before the ladder reached it on a loaded machine), and time from there.
    let (c2, fake) = (cancel.clone(), r.fake.clone());
    let cancelled_at = tokio::spawn(async move {
        while fake.live_calls.load(Ordering::SeqCst) == 0 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        c2.cancel();
        Instant::now()
    });
    let res = run(&r.ctx, &r.job, OWNER, PAGE, Some(blank()), &Prior::default(), &cancel).await;
    let ended = Instant::now();
    assert!(matches!(res, LadderResult::Lost), "{res:?}");
    assert!(cancel.is_cancelled(), "the ladder ended before the live load was cancelled");
    let after_cancel = ended - cancelled_at.await.unwrap();
    assert!(after_cancel < Duration::from_secs(3), "ended {after_cancel:?} after the cancel");
    assert_eq!(r.fake.live_calls.load(Ordering::SeqCst), 1);
    assert!(!has_event(&r, id));
    assert!(r.fake.downloads().is_empty());
    assert!(events(&r).iter().all(|m| !m.contains("επισκευή")), "{:?}", events(&r));
    let at = r.repo.latest_attempt(r.job.id).unwrap().unwrap();
    assert_eq!(at.outcome.as_deref(), Some("lost"));
}

#[tokio::test]
async fn without_live_recipes_the_ladder_never_asks_for_a_live_load() {
    let mut fake = Fake::new();
    fake.live_panics = true;
    let r = rig_with(RepairMode::Shadow, Duration::from_secs(120), fake);
    let res = go(&r, Some(page(&next_data(A))), &Prior::default()).await;
    assert!(matches!(res, LadderResult::ShadowFound { .. }), "{res:?}");
    assert_eq!(r.fake.live_calls.load(Ordering::SeqCst), 0);
    let at = r.repo.latest_attempt(r.job.id).unwrap().unwrap();
    assert_eq!(at.rung.as_deref(), Some("recipes"));
}

#[tokio::test]
async fn a_live_load_that_overruns_never_eats_the_gates_time() {
    // The live run sleeps far past its allowance; a passive candidate exists.
    let mut fake = Fake::new();
    fake.live_hangs = true;
    fake.live_limits = Some((1, Duration::from_millis(500)));
    fake.script.lock().unwrap().push_back(Ok(RunOutcome::Held));
    let r = rig_with(RepairMode::Hold, Duration::from_secs(120), fake);
    let id = add_live_recipe(&r, "site", "#load", "a[.]m3u8");
    let t = Instant::now();
    let res = go(&r, Some(page(&next_data(B))), &Prior::default()).await;
    assert!(matches!(res, LadderResult::Held { .. }), "{res:?}");
    assert_eq!(r.fake.downloads().iter().map(|d| d.0.clone()).collect::<Vec<_>>(), vec![B.to_string()]);
    assert_eq!(r.fake.live_calls.load(Ordering::SeqCst), 1);
    assert!(t.elapsed() < Duration::from_secs(10), "the wait ended at the ladder deadline: {:?}", t.elapsed());
    assert!(!has_event(&r, id), "an overrun says nothing about the recipe");
}

#[tokio::test]
async fn too_little_budget_for_the_gate_reserve_means_no_live_load() {
    let fake = Fake::new();
    set_live(&fake, live_page(&[LIVE_A]), LiveRun::Complete, &["clicked"]);
    // 40 s is over the old 30 s rule, under 30 s + the gate's 20 s.
    let r = rig_with(RepairMode::Shadow, Duration::from_secs(40), fake);
    add_live_recipe(&r, "site", "#load", "a[.]m3u8");
    let res = go(&r, Some(page(&next_data(B))), &Prior::default()).await;
    assert!(matches!(res, LadderResult::ShadowFound { .. }), "{res:?}");
    assert_eq!(r.fake.live_calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn a_click_target_missing_on_a_clean_page_is_a_miss_for_every_recipe_with_those_actions() {
    let fake = Fake::new();
    set_live(&fake, live_page(&[LIVE_A, LIVE_B]), LiveRun::Missing, &["missing"]);
    let r = rig_with(RepairMode::Shadow, Duration::from_secs(120), fake);
    let a = add_live_recipe(&r, "site", "#load", "a[.]m3u8");
    let b = add_live_recipe(&r, "site", "#load", "b[.]m3u8");
    let res = go(&r, Some(blank()), &Prior::default()).await;
    assert!(matches!(res, LadderResult::NothingVerified), "{res:?}");
    assert_eq!(r.fake.probes(), 0, "a missing target gives no candidates, even if the network shows a video");
    assert!(has_event(&r, a) && has_event(&r, b), "NoCandidate for each recipe sharing the actions");
    assert_eq!(r.repo.latest_attempt(r.job.id).unwrap().unwrap().rung.as_deref(), Some("recipes_live:missing"));
}

#[tokio::test]
async fn an_inconclusive_live_run_gives_no_events_whatever_its_outcome() {
    for outcome in ["timeout", "error", "refused", "skipped"] {
        let fake = Fake::new();
        set_live(&fake, live_page(&[]), LiveRun::Inconclusive, &[outcome]);
        let r = rig_with(RepairMode::Shadow, Duration::from_secs(120), fake);
        let id = add_live_recipe(&r, "site", "#load", "a[.]m3u8");
        go(&r, Some(blank()), &Prior::default()).await;
        assert!(!has_event(&r, id), "{outcome}");
    }
}

#[tokio::test]
async fn no_live_note_when_the_browser_never_ran_the_live_load() {
    // The fake returns None, as RealEnv does for a launch failure.
    let r = rig_with(RepairMode::Shadow, Duration::from_secs(120), Fake::new());
    let id = add_live_recipe(&r, "site", "#load", "a[.]m3u8");
    go(&r, Some(blank()), &Prior::default()).await;
    assert_eq!(r.repo.latest_attempt(r.job.id).unwrap().unwrap().rung.as_deref(), Some("recipes"));
    assert!(!has_event(&r, id));
}

#[test]
fn a_run_without_action_outcomes_is_no_live_load() {
    use omni_browser::evidence::Diagnostic;
    let acts = [LiveAction::Click("#load".into())];
    // launch failure: the default diagnostic
    assert!(live_result(blank(), &Diagnostic::default(), &acts).is_none());
    let ran = Diagnostic { live_actions: vec!["clicked".into()], complete: true, live_page_ok: true, ..Default::default() };
    let (_, run, outcomes) = live_result(blank(), &ran, &acts).unwrap();
    assert_eq!((run, outcomes), (LiveRun::Complete, vec!["clicked".to_string()]));
}

#[tokio::test]
async fn the_live_seconds_leave_the_gate_its_reserve() {
    let fake = Fake::new();
    set_live(&fake, live_page(&[LIVE_A]), LiveRun::Complete, &["clicked"]);
    let r = rig_with(RepairMode::Shadow, Duration::from_secs(55), fake);
    add_live_recipe(&r, "site", "#load", "a[.]m3u8");
    go(&r, Some(page(&next_data(B))), &Prior::default()).await;
    let secs = r.fake.live_secs_seen.lock().unwrap().clone();
    assert_eq!(secs.len(), 1, "55 s left is enough for a live load");
    // left is at most 55 s: the load may use at most 35 s, never the gate's 20 s.
    assert!(secs[0] <= 35 && secs[0] >= 30, "{secs:?}");
}

#[tokio::test]
async fn under_fifty_seconds_left_no_live_load_is_requested() {
    let fake = Fake::new();
    set_live(&fake, live_page(&[LIVE_A]), LiveRun::Complete, &["clicked"]);
    let r = rig_with(RepairMode::Shadow, Duration::from_secs(49), fake);
    add_live_recipe(&r, "site", "#load", "a[.]m3u8");
    go(&r, Some(page(&next_data(B))), &Prior::default()).await;
    assert!(r.fake.live_secs_seen.lock().unwrap().is_empty());
}

#[path = "repair_llm_tests.rs"]
mod llm;

#[path = "repair_probe_tests.rs"]
mod probe;

// ---- P10.13: learning from MCR, «Επόμενη επιλογή» ----

/// MCR called `url` a wrong video on `DOMAIN`: another job of the store held it and was rejected as wrong.
fn mcr_calls_wrong(repo: &Repository, n: u32, url: &str) {
    let id = repo
        .enqueue(&NewJob::new(format!("https://news.example.gr/other-{n}"), format!("{n}_PETROU_X"), "PETROU"), omni_core::repository::DEFAULT_DEDUP_WINDOW_HOURS)
        .unwrap()
        .job_id();
    assert!(repo.lease_job_by_id(id, "desk-test", 600).unwrap());
    let at = repo.start_attempt(id, "hold", Utc::now()).unwrap();
    let end = AttemptEnd {
        rung: Some("recipes".into()),
        outcome: Some("held".into()),
        domain: Some(DOMAIN.into()),
        held_url: Some(url.to_string()),
        candidates_json: Some(serde_json::json!([{"url": url}]).to_string()),
        ..Default::default()
    };
    repo.finish_attempt(at, &end, Utc::now()).unwrap();
    assert!(repo.hold_output(id, "desk-test", "temp/held/x/clip.mxf", 3, &"ab".repeat(32), Some(9.0), Utc::now() + chrono::Duration::hours(24)).unwrap());
    assert!(repo.finish(id, "desk-test", JobStatus::AwaitingApproval, None, None, None).unwrap());
    assert!(repo.reject_held(id, "wrong_video", "no", "desk").unwrap());
}

#[tokio::test]
async fn a_skipped_address_is_dropped_before_the_gate_with_no_recipe_event() {
    let skip = omni_core::urlnorm::skip_pattern(A).unwrap();
    // Control: without the skip the same page is found and probed.
    let r = rig(RepairMode::Shadow);
    assert!(matches!(go(&r, Some(page(&next_data(A))), &Prior::default()).await, LadderResult::ShadowFound { .. }));
    assert!(r.fake.probes() > 0);
    // The query is not part of the pattern: the skip holds for a changed token.
    let r = rig(RepairMode::Shadow);
    let p = Prior { skips: vec![skip], ..Default::default() };
    let res = go(&r, Some(page(&next_data(&format!("{A}?token=new")))), &p).await;
    assert!(matches!(res, LadderResult::NothingVerified), "{res:?}");
    assert_eq!(r.fake.probes(), 0, "dropped before the gate");
    let rows = r.repo.recipes_for_site(DOMAIN, None, Utc::now()).unwrap();
    let hit = rows.iter().find(|x| x.hash == shipped_hash("next_data_media")).unwrap();
    assert!(hit.site_state.is_none(), "a skip is MCR's doing, not a miss of the recipe");
}

#[tokio::test]
async fn the_ladder_reads_the_skip_list_of_the_site_from_the_store() {
    let r = rig(RepairMode::Hold);
    mcr_calls_wrong(&r.repo, 1, &format!("{A}?sig=1"));
    r.fake.script.lock().unwrap().push_back(Ok(RunOutcome::Held));
    let got = after_failure(&r.ctx, &r.job, OWNER, PAGE, ErrorCode::VideoUnresolved, &Some(page(&next_data(A))), vec![], &CancellationToken::new()).await;
    assert!(matches!(got, Some(LadderResult::NothingVerified)), "{got:?}");
    assert_eq!(r.fake.probes(), 0);
    assert!(r.fake.downloads().is_empty(), "the wrong video is not downloaded again");
}

#[tokio::test]
async fn the_attempt_names_the_recipe_behind_every_verified_candidate() {
    let r = rig(RepairMode::Shadow);
    let res = go(&r, Some(three()), &Prior::default()).await;
    assert!(matches!(res, LadderResult::ShadowFound { .. }), "{res:?}");
    let at = r.repo.latest_attempt(r.job.id).unwrap().unwrap();
    let list: serde_json::Value = serde_json::from_str(at.candidates_json.as_deref().unwrap()).unwrap();
    let rows = r.repo.recipes_for_site(DOMAIN, None, Utc::now()).unwrap();
    let id_of = |hash: &str| rows.iter().find(|x| x.hash == hash).unwrap().id;
    let (first, second) = (shipped_hash("og_video"), shipped_hash("next_data_media"));
    assert_eq!(list[0]["url"], A);
    assert_eq!((list[0]["recipe_id"].as_i64(), list[0]["recipe_hash"].as_str()), (Some(id_of(&first)), Some(first.as_str())));
    assert_eq!((list[1]["recipe_id"].as_i64(), list[1]["recipe_hash"].as_str()), (Some(id_of(&second)), Some(second.as_str())));
    assert!(list[1]["origin"].as_str().unwrap().starts_with("recipe:"), "the existing fields stay");
}

/// The world of the next-candidate path: it may only download (and resolve the
/// host just before). Anything else the ladder uses panics the test.
struct NextEnv {
    downloads: Mutex<Vec<(String, Option<String>, DeliveryMode)>>,
    script: Mutex<VecDeque<std::result::Result<RunOutcome, ErrorCode>>>,
}

impl NextEnv {
    fn new(script: Vec<std::result::Result<RunOutcome, ErrorCode>>) -> Arc<Self> {
        Arc::new(Self { downloads: Mutex::new(Vec::new()), script: Mutex::new(script.into()) })
    }
}

#[async_trait]
impl Env for NextEnv {
    async fn diagnose(&self, _: &str, _: u64) -> Option<PageSnapshot> {
        panic!("the next path looked at the page")
    }
    async fn live_snapshot(&self, _: &str, _: &[LiveAction], _: u64) -> Option<(PageSnapshot, LiveRun, Vec<String>)> {
        panic!("the next path asked for a live page load")
    }
    fn model(&self) -> Option<&dyn RepairModel> {
        panic!("the next path asked for the model")
    }
    fn fetcher(&self) -> &dyn Fetcher {
        panic!("the next path ran a recipe")
    }
    fn prober(&self) -> &dyn Prober {
        panic!("the next path ran the gate")
    }
    fn resolver(&self) -> &dyn Resolver {
        panic!("the next path ran the gate")
    }
    fn is_ad(&self, _: &str) -> bool {
        panic!("the next path ran the gate")
    }
    async fn host_is_public(&self, _: &str, _: u16) -> bool {
        true
    }
    async fn download(&self, job: Job, _: &str, referer: Option<String>, _: &CancellationToken, mode: DeliveryMode) -> Result<RunOutcome> {
        self.downloads.lock().unwrap().push((job.url.clone(), referer, mode));
        match self.script.lock().unwrap().pop_front() {
            Some(Ok(o)) => Ok(o),
            Some(Err(code)) => Err(anyhow::anyhow!("scripted failure").context(code.as_str())),
            None => panic!("a download nobody scripted"),
        }
    }
}

struct NextRig {
    _dir: Scratch,
    root: PathBuf,
    repo: Repository,
    engine: Arc<BroadcastEngine>,
    job_id: i64,
}

/// A job that held candidate #1 of [A, B, C] (recipe-made, with the recipe's id and hash on
/// each entry) and that MCR answered with «Επόμενη επιλογή»: PENDING, a `next` attempt on B.
fn next_rig() -> NextRig {
    let dir = Scratch::new();
    let root = dir.0.clone();
    let engine = engine_in(&root, None);
    let repo = Repository::new(root.join("omni.db")).unwrap();
    let job = leased_job(&repo);
    let entry = |url: &str, id: i64| {
        serde_json::json!({
            "url": url, "referer": PAGE, "origin": format!("recipe:{:08}", id), "duration_secs": 61.0,
            "recipe_id": id, "recipe_hash": format!("{id:064}"), "checks": [],
        })
    };
    let at = repo.start_attempt(job.id, "hold", Utc::now()).unwrap();
    let end = AttemptEnd {
        rung: Some("recipes".into()),
        outcome: Some("held".into()),
        domain: Some(DOMAIN.into()),
        candidates_json: Some(serde_json::json!([entry(A, 1), entry(B, 2), entry(C, 3)]).to_string()),
        held_url: Some(A.to_string()),
        next_index: 0,
        expected_secs: Some(60.0),
        ..Default::default()
    };
    repo.finish_attempt(at, &end, Utc::now()).unwrap();
    assert!(repo.hold_output(job.id, OWNER, "temp/held/x/clip.mxf", 3, &"ab".repeat(32), Some(61.0), Utc::now() + chrono::Duration::hours(24)).unwrap());
    assert!(repo.finish(job.id, OWNER, JobStatus::AwaitingApproval, None, None, None).unwrap());
    assert_eq!(repo.next_candidate(job.id, &"ab".repeat(32), "desk", Utc::now()).unwrap(), Some(1));
    NextRig { _dir: dir, root, repo, engine, job_id: job.id }
}

impl NextRig {
    fn lease(&self) -> Job {
        self.repo.lease_job(OWNER, 600).unwrap().expect("the job is queued again")
    }

    async fn run(&self, env: Arc<NextEnv>, job: Job) {
        let mut c = cfg(RepairMode::Hold, Duration::from_secs(5));
        c.llm = LlmCfg { enabled: true, model: Some("m".into()), ..LlmCfg::default() };
        let ctx = RepairCtx { repo: self.repo.clone(), cfg: c, env };
        let health = omni_core::health::HealthState::new();
        let canary = Arc::new(crate::canary::CanaryEnv::new(self.repo.clone(), health.clone(), self.root.join("bin"), "stable".into()));
        crate::worker::run_job(&self.repo, &self.engine, OWNER, job, CancellationToken::new(), &self.root.join("evidence"), &ctx, &health, &canary)
            .await
            .unwrap();
    }
}

/// «Επόμενη επιλογή» through the worker: candidate #2 is downloaded held with the
/// hold the ladder uses, and nothing else of the ladder (page look, recipes, model,
/// the normal download -- the engine here has no tools at all) is reached.
#[tokio::test]
async fn the_next_choice_holds_candidate_two_and_never_reruns_the_rungs() {
    let n = next_rig();
    let env = NextEnv::new(vec![Ok(RunOutcome::Held)]);
    n.run(env.clone(), n.lease()).await;

    let d = env.downloads.lock().unwrap().clone();
    assert_eq!(d.len(), 1, "one download, of the next candidate only");
    assert_eq!((d[0].0.as_str(), d[0].1.as_deref()), (B, Some(PAGE)));
    assert_eq!(d[0].2, DeliveryMode::Hold { hold_hours: 24, held_max_bytes: 20 << 30 }, "held again, for MCR");
    let job = n.repo.get_job(n.job_id).unwrap().unwrap();
    assert_eq!(job.status, JobStatus::AwaitingApproval, "parked by the worker: {:?}", job.error_message);
    assert_eq!(job.extraction_method, Some(format!("repair:recipe:{:08}", 2)), "named after the recipe behind #2");
    let at = n.repo.latest_attempt(n.job_id).unwrap().unwrap();
    assert_eq!((at.rung.as_deref(), at.outcome.as_deref()), (Some("next"), Some("held")));
    assert_eq!((at.held_url.as_deref(), at.next_index, at.recipe_id), (Some(B), 1, Some(2)));
    assert_eq!(at.recipe_hash.as_deref(), Some(format!("{:064}", 2).as_str()));
    assert_eq!(at.expected_secs, Some(60.0), "the page's stated length is carried over");
    assert!(at.finished_at.is_some());
    // It is the attempt the card describes now, and C is still offered.
    assert_eq!(n.repo.latest_held_attempt(n.job_id).unwrap().unwrap().id, at.id);
    assert_eq!(n.repo.next_left(n.job_id, Utc::now()).unwrap(), 1);
    assert_eq!(n.repo.rejected_held_urls(n.job_id).unwrap(), vec![A.to_string()]);
}

#[tokio::test]
async fn a_failed_next_download_ends_in_review_with_the_greek_message_and_tries_nothing_else() {
    let n = next_rig();
    let env = NextEnv::new(vec![Err(ErrorCode::Http403), Ok(RunOutcome::Held)]);
    n.run(env.clone(), n.lease()).await;
    assert_eq!(env.downloads.lock().unwrap().len(), 1, "no further candidate by itself, though C is verified");
    let job = n.repo.get_job(n.job_id).unwrap().unwrap();
    assert_eq!(job.status, JobStatus::RequiresReview);
    assert_eq!(job.error_code.as_deref(), Some("VIDEO_UNRESOLVED"));
    assert_eq!(job.error_message.as_deref(), Some("Η επόμενη επιλογή δεν κατέβηκε"));
    assert_eq!(job.extraction_method, None, "the repair mark is taken back");
    let at = n.repo.latest_attempt(n.job_id).unwrap().unwrap();
    assert_eq!((at.rung.as_deref(), at.outcome.as_deref()), (Some("next"), Some("next_failed")));
    assert!(n.repo.get_held(n.job_id).unwrap().is_some_and(|h| h.decision.as_deref() == Some("rejected")), "nothing is held");
}

#[tokio::test]
async fn the_next_path_checks_the_skip_list_and_rejections_again_before_downloading() {
    // B was called a wrong video (another job) after MCR chose it.
    let n = next_rig();
    mcr_calls_wrong(&n.repo, 7, &format!("{B}?sig=zz"));
    let env = NextEnv::new(vec![Ok(RunOutcome::Held)]);
    n.run(env.clone(), n.lease()).await;
    assert!(env.downloads.lock().unwrap().is_empty(), "a skipped address is never downloaded");
    let job = n.repo.get_job(n.job_id).unwrap().unwrap();
    assert_eq!((job.status, job.error_message.as_deref()), (JobStatus::RequiresReview, Some("Η επόμενη επιλογή δεν κατέβηκε")));
    assert_eq!(n.repo.latest_attempt(n.job_id).unwrap().unwrap().outcome.as_deref(), Some("next_skipped"));

    // The rejected-URL half: MCR rejected the address for this very job (not as «wrong»).
    let dir = Scratch::new();
    let repo = Repository::new(dir.0.join("omni.db")).unwrap();
    let job = leased_job(&repo);
    let at = repo.start_attempt(job.id, "hold", Utc::now()).unwrap();
    let end = AttemptEnd { rung: Some("recipes".into()), outcome: Some("held".into()), domain: Some(DOMAIN.into()), held_url: Some(B.into()), ..Default::default() };
    repo.finish_attempt(at, &end, Utc::now()).unwrap();
    assert!(repo.hold_output(job.id, OWNER, "temp/held/x/clip.mxf", 3, &"ab".repeat(32), Some(9.0), Utc::now() + chrono::Duration::hours(24)).unwrap());
    assert!(repo.finish(job.id, OWNER, JobStatus::AwaitingApproval, None, None, None).unwrap());
    assert_eq!(next_barred(&repo, job.id, DOMAIN, B), Some(false), "still undecided");
    assert!(repo.reject_held(job.id, "not_usable", "no", "desk").unwrap());
    assert_eq!(next_barred(&repo, job.id, DOMAIN, B), Some(true), "rejected for this job");
    assert_eq!(next_barred(&repo, job.id, DOMAIN, &format!("{B}#t=3")), Some(true), "on the normalized address");
    assert_eq!(next_barred(&repo, job.id, DOMAIN, C), Some(false));
}

#[tokio::test]
async fn the_next_path_writes_nothing_once_the_lease_is_gone() {
    let n = next_rig();
    let job = n.lease();
    let ctx = RepairCtx { repo: n.repo.clone(), cfg: cfg(RepairMode::Hold, Duration::from_secs(5)), env: NextEnv::new(vec![Ok(RunOutcome::Held)]) };
    let attempt = open_next(&n.repo, n.job_id).unwrap().expect("an open next attempt");
    let got = run_next(&ctx, &job, "someone-else", &n.root.join("evidence"), &attempt, &CancellationToken::new()).await;
    assert_eq!(got, NextResult::Lost);
    assert!(open_next(&n.repo, n.job_id).unwrap().is_some(), "the attempt stays open: a new lease does it again");
    assert_eq!(n.repo.get_job(n.job_id).unwrap().unwrap().status, JobStatus::Running);
}

/// A plain failed job with an older ladder attempt is not a next run.
#[tokio::test]
async fn only_an_unfinished_next_attempt_is_a_next_run() {
    let r = rig(RepairMode::Hold);
    assert!(open_next(&r.repo, r.job.id).unwrap().is_none(), "no attempt");
    let at = r.repo.start_attempt(r.job.id, "hold", Utc::now()).unwrap();
    assert!(open_next(&r.repo, r.job.id).unwrap().is_none(), "an open attempt that is not a next one");
    r.repo.finish_attempt(at, &AttemptEnd { rung: Some("next".into()), outcome: Some("held".into()), ..Default::default() }, Utc::now()).unwrap();
    assert!(open_next(&r.repo, r.job.id).unwrap().is_none(), "a finished next attempt");
}

/// With repair off or in shadow a pending next choice downloads nothing: review, with the Greek reason.
#[tokio::test]
async fn a_pending_next_choice_is_not_run_unless_repair_mode_is_hold() {
    for mode in [RepairMode::Off, RepairMode::Shadow] {
        let n = next_rig();
        let env = NextEnv::new(vec![Ok(RunOutcome::Held)]);
        let ctx = RepairCtx { repo: n.repo.clone(), cfg: cfg(mode, Duration::from_secs(5)), env: env.clone() };
        let health = omni_core::health::HealthState::new();
        let canary = Arc::new(crate::canary::CanaryEnv::new(n.repo.clone(), health.clone(), n.root.join("bin"), "stable".into()));
        crate::worker::run_job(&n.repo, &n.engine, OWNER, n.lease(), CancellationToken::new(), &n.root.join("evidence"), &ctx, &health, &canary)
            .await
            .unwrap();
        assert!(env.downloads.lock().unwrap().is_empty(), "{mode:?}: nothing is downloaded");
        let job = n.repo.get_job(n.job_id).unwrap().unwrap();
        assert_eq!((job.status, job.error_message.as_deref()), (JobStatus::RequiresReview, Some("Η αυτόματη επισκευή είναι απενεργοποιημένη")), "{mode:?}");
        assert_eq!(n.repo.latest_attempt(n.job_id).unwrap().unwrap().outcome.as_deref(), Some("repair_off"));
    }
}

/// P11.9: `run_job` reads the mode the admin's switch set after the context was
/// built: started in shadow, switched to hold, a pending next choice is held.
#[tokio::test]
async fn run_job_uses_the_live_mode_switched_after_the_context_was_built() {
    let n = next_rig();
    let env = NextEnv::new(vec![Ok(RunOutcome::Held)]);
    let live = omni_core::config::LiveRepairMode::new(RepairMode::Shadow);
    let mut c = cfg(RepairMode::Shadow, Duration::from_secs(5));
    c.live = Some(live.clone());
    let ctx = RepairCtx { repo: n.repo.clone(), cfg: c, env: env.clone() };
    live.set(RepairMode::Hold);
    let health = omni_core::health::HealthState::new();
    let canary = Arc::new(crate::canary::CanaryEnv::new(n.repo.clone(), health.clone(), n.root.join("bin"), "stable".into()));
    crate::worker::run_job(&n.repo, &n.engine, OWNER, n.lease(), CancellationToken::new(), &n.root.join("evidence"), &ctx, &health, &canary)
        .await
        .unwrap();
    assert_eq!(env.downloads.lock().unwrap().len(), 1, "held in hold, not refused as in shadow");
    let at = n.repo.latest_attempt(n.job_id).unwrap().unwrap();
    assert_eq!((at.rung.as_deref(), at.outcome.as_deref()), (Some("next"), Some("held")));
    assert_eq!(n.repo.get_job(n.job_id).unwrap().unwrap().status, JobStatus::AwaitingApproval);
}

#[path = "repair_dry_tests.rs"]
mod dry_run_tests;

/// P3.16: the addresses the page showed that are the site's furniture are dropped from the
/// candidates as MCR's rejected ones are, so no recipe holds the promo.
#[tokio::test]
async fn a_video_that_is_the_sites_furniture_is_not_held_by_the_ladder() {
    let r = rig(RepairMode::Hold);
    let cancel = CancellationToken::new();
    let got = crate::repair::after_failure_with(&r.ctx, &r.job, OWNER, PAGE, ErrorCode::VideoUnresolved, &Some(triple(A, A, A)), vec![], vec![A.to_string()], &cancel).await;
    assert!(matches!(got, Some(LadderResult::NothingVerified)), "{got:?}");
    assert!(held_urls(&r).is_empty(), "the promo was not downloaded");
    // Control: the same page with nothing taken out holds it.
    let r = rig(RepairMode::Hold);
    r.fake.script.lock().unwrap().push_back(Ok(RunOutcome::Held));
    let got = crate::repair::after_failure_with(&r.ctx, &r.job, OWNER, PAGE, ErrorCode::VideoUnresolved, &Some(triple(A, A, A)), vec![], Vec::new(), &cancel).await;
    assert!(matches!(got, Some(LadderResult::Held { .. })), "{got:?}");
}

// ---------------------------------------------------------------- P10.16a: trusted recipes deliver

/// The shipped recipe that finds `A` on the page, with `approvals` MCR approvals on the site.
fn trusted_rig(approvals: usize, auto: i64) -> (Rig, i64) {
    let mut r = rig(RepairMode::Hold);
    r.ctx.cfg.auto_deliver_after_approvals = auto;
    let hash = shipped_hash("next_data_media");
    let id = r.repo.recipes_for_site(DOMAIN, None, Utc::now()).unwrap().into_iter().find(|x| x.hash == hash).expect("shipped recipe").id;
    for _ in 0..approvals {
        r.repo.recipe_event(id, DOMAIN, Event::Approval, Utc::now()).unwrap();
    }
    (r, id)
}

/// (approvals, rejections, uses) of the recipe on the page's domain.
fn site_counts(r: &Rig, id: i64) -> (i64, i64, i64) {
    let conn = rusqlite::Connection::open(r._dir.0.join("omni.db")).unwrap();
    conn.query_row(
        "SELECT approvals, rejections, uses FROM recipe_sites WHERE recipe_id = ? AND domain = ?",
        rusqlite::params![id, DOMAIN],
        |x| Ok((x.get(0)?, x.get(1)?, x.get(2)?)),
    )
    .unwrap()
}

fn hold_mode() -> DeliveryMode {
    DeliveryMode::Hold { hold_hours: 24, held_max_bytes: 20 << 30 }
}

#[test]
fn the_mode_is_deliver_only_for_a_stored_recipe_that_earned_it() {
    let (r, id) = trusted_rig(5, 5);
    let hash = shipped_hash("next_data_media");
    assert_eq!(mode_for(&r.ctx, DOMAIN, Some((id, &hash))), (DeliveryMode::Deliver, Some(5)));
    // The same recipe on another site, or with another hash behind the id, or no recipe at all.
    assert_eq!(mode_for(&r.ctx, "other.example", Some((id, &hash))), (hold_mode(), None));
    assert_eq!(mode_for(&r.ctx, DOMAIN, Some((id, "not-its-hash"))), (hold_mode(), None));
    assert_eq!(mode_for(&r.ctx, DOMAIN, Some((0, ""))), (hold_mode(), None));
    assert_eq!(mode_for(&r.ctx, DOMAIN, None), (hold_mode(), None));
    // 4 approvals are not enough.
    let (r4, id4) = trusted_rig(4, 5);
    assert_eq!(mode_for(&r4.ctx, DOMAIN, Some((id4, &hash))), (hold_mode(), None));
    // 0 means never, however many approvals; a negative value reads as 0.
    let (r0, id0) = trusted_rig(10, 0);
    assert_eq!(mode_for(&r0.ctx, DOMAIN, Some((id0, &hash))), (hold_mode(), None));
    let (rn, idn) = trusted_rig(10, -3);
    assert_eq!(mode_for(&rn.ctx, DOMAIN, Some((idn, &hash))), (hold_mode(), None));
    // One rejection ends it.
    r.repo.recipe_event(id, DOMAIN, Event::Rejection, Utc::now()).unwrap();
    assert_eq!(mode_for(&r.ctx, DOMAIN, Some((id, &hash))), (hold_mode(), None));
}

#[tokio::test]
async fn a_trusted_recipe_delivers_through_the_pipeline_and_scores_a_use_not_an_approval() {
    let (r, id) = trusted_rig(5, 5);
    r.fake.script.lock().unwrap().push_back(Ok(RunOutcome::Delivered));
    let res = go(&r, Some(page(&next_data(A))), &Prior::default()).await;
    let LadderResult::Delivered { recipe_hash } = res else { panic!("expected Delivered, got {res:?}") };
    assert_eq!(recipe_hash, shipped_hash("next_data_media"));
    assert_eq!(disposition(&LadderResult::Delivered { recipe_hash }, RepairMode::Hold, Duration::from_secs(60)), Disposition::Delivered);
    let d = r.fake.downloads();
    assert_eq!((d.len(), d[0].0.as_str(), d[0].2), (1, A, DeliveryMode::Deliver), "the unchanged pipeline, asked to deliver");
    assert_eq!(site_counts(&r, id), (5, 0, 6), "a use: approvals unchanged, uses + 1");
    let at = r.repo.latest_attempt(r.job.id).unwrap().unwrap();
    assert_eq!((at.outcome.as_deref(), at.recipe_id, at.domain.as_deref()), (Some("auto_delivered"), Some(id), Some(DOMAIN)));
    assert_eq!(at.held_url.as_deref(), Some(A));
    assert!(at.mcr_decision.is_none());
    let ev = events(&r);
    assert!(ev.iter().any(|m| m.starts_with("Παραδόθηκε χωρίς έγκριση: έμπιστη συνταγή (5 εγκρίσεις στο site)")), "{ev:?}");
    assert!(r.repo.get_recent_audit_logs(5).unwrap().iter().any(|a| a.message.contains("delivered without approval")), "an audit row");
    // The ladder never sets a status: the worker does.
    assert_eq!(r.repo.get_job(r.job.id).unwrap().unwrap().status, JobStatus::Running);
}

/// P23.3: a trusted recipe that found a long video delivers nothing unasked.
/// The job waits, no other candidate is tried, no use is scored, and the
/// attempt no longer says that an automatic delivery is under way.
#[tokio::test]
async fn a_long_video_of_a_trusted_recipe_waits_instead_of_being_delivered() {
    let (r, id) = trusted_rig(5, 5);
    let wait = omni_broadcast::clip_gate::ClipWait { source: Some("source.mp4".into()), source_ms: 2_820_000, why: omni_broadcast::clip_gate::Why::Long };
    r.fake.script.lock().unwrap().push_back(Ok(RunOutcome::ClipWait(wait.clone())));
    let res = go(&r, Some(page(&next_data(A))), &Prior::default()).await;
    assert!(matches!(&res, LadderResult::ClipWait(w) if *w == wait), "{res:?}");
    for mode in [RepairMode::Hold, RepairMode::Shadow] {
        assert_eq!(disposition(&res, mode, Duration::from_secs(60)), Disposition::ClipWait(wait.clone()));
    }
    let d = r.fake.downloads();
    assert_eq!((d.len(), d[0].2), (1, DeliveryMode::Deliver), "it was a delivery without approval");
    assert_eq!(site_counts(&r, id), (5, 0, 5), "no delivery is scored");
    assert_eq!(r.repo.latest_attempt(r.job.id).unwrap().unwrap().outcome.as_deref(), Some("clip_wait"));
    assert!(!r.repo.get_recent_audit_logs(20).unwrap().iter().any(|a| a.message.contains("delivered without approval")));
}

#[tokio::test]
async fn a_recipe_one_approval_short_or_switched_off_is_still_held() {
    for (approvals, auto) in [(4, 5), (10, 0), (10, -1)] {
        let (r, id) = trusted_rig(approvals, auto);
        r.fake.script.lock().unwrap().push_back(Ok(RunOutcome::Held));
        let res = go(&r, Some(page(&next_data(A))), &Prior::default()).await;
        assert!(matches!(res, LadderResult::Held { .. }), "{approvals} approvals, auto {auto}: {res:?}");
        assert_eq!(r.fake.downloads()[0].2, hold_mode());
        assert_eq!(site_counts(&r, id).2, approvals as i64, "no AutoDelivered use was scored");
        assert!(!events(&r).iter().any(|m| m.contains("χωρίς έγκριση")));
    }
}

#[tokio::test]
async fn a_new_download_after_an_automatic_delivery_is_held_even_for_a_trusted_recipe() {
    let (r, id) = trusted_rig(5, 5);
    // The job was delivered by the trusted recipe, then MCR pressed «Νέα λήψη».
    let at = r.repo.start_attempt(r.job.id, "hold", Utc::now()).unwrap();
    let end = omni_core::repository::AttemptEnd {
        outcome: Some("auto_delivered".into()),
        recipe_id: Some(id),
        recipe_hash: Some(shipped_hash("next_data_media")),
        domain: Some(DOMAIN.into()),
        held_url: Some(A.into()),
        ..Default::default()
    };
    r.repo.finish_attempt(at, &end, Utc::now()).unwrap();
    let conn = rusqlite::Connection::open(r._dir.0.join("omni.db")).unwrap();
    conn.execute("UPDATE repair_attempts SET mcr_decision = 'superseded' WHERE id = ?", rusqlite::params![at]).unwrap();

    r.fake.script.lock().unwrap().push_back(Ok(RunOutcome::Held));
    let res = go(&r, Some(page(&next_data(A))), &Prior::default()).await;
    assert!(matches!(res, LadderResult::Held { .. }), "{res:?}");
    assert_eq!(r.fake.downloads()[0].2, hold_mode(), "the same video waits for MCR this time");
    assert_eq!(site_counts(&r, id), (5, 0, 5), "no AutoDelivered use was scored");
}

#[tokio::test]
async fn a_recipe_with_a_rejection_on_the_site_is_held() {
    let (r, id) = trusted_rig(5, 5);
    r.repo.recipe_event(id, DOMAIN, Event::Rejection, Utc::now()).unwrap();
    // Suspended there it is not offered at all: nothing is found, nothing delivered.
    let res = go(&r, Some(page(&next_data(A))), &Prior::default()).await;
    assert!(!matches!(res, LadderResult::Delivered { .. }), "{res:?}");
    assert!(r.fake.downloads().iter().all(|d| d.2 != DeliveryMode::Deliver));
}

/// Recipes with the ids and hashes the next-choice rig's candidates name, so id 2 can be trusted.
fn next_recipes(n: &NextRig, approvals_of_two: usize) {
    for i in 1..=3i64 {
        let new = omni_core::recipe_score::NewRecipe {
            scope_kind: omni_core::recipe_score::ScopeKind::Site,
            scope_key: DOMAIN.into(),
            family: None,
            recipe_json: "{}".into(),
            hash: format!("{i:064}"),
            steps_hash: format!("steps-{i}"),
            dsl_version: 1,
            origin: Origin::Admin,
        };
        let got = n.repo.insert_recipe(&new, Utc::now()).unwrap();
        assert_eq!(got, InsertOutcome::Inserted(i));
    }
    for _ in 0..approvals_of_two {
        n.repo.recipe_event(2, DOMAIN, Event::Approval, Utc::now()).unwrap();
    }
}

#[tokio::test]
async fn the_next_choice_of_a_trusted_recipe_is_still_held() {
    // MCR is reviewing this job: even a recipe with 5 approvals does not skip the hold here.
    let n = next_rig();
    next_recipes(&n, 5);
    let env = NextEnv::new(vec![Ok(RunOutcome::Held)]);
    n.run(env.clone(), n.lease()).await;
    let d = env.downloads.lock().unwrap().clone();
    assert_eq!((d.len(), d[0].0.as_str(), d[0].2), (1, B, hold_mode()));
    assert_eq!(n.repo.get_job(n.job_id).unwrap().unwrap().status, JobStatus::AwaitingApproval);
    let at = n.repo.latest_attempt(n.job_id).unwrap().unwrap();
    assert_eq!(at.outcome.as_deref(), Some("held"));
    assert_eq!(n.repo.recipe_site_approvals(2, DOMAIN).unwrap(), 5, "no use was scored");
}

#[tokio::test]
async fn the_next_choice_of_a_recipe_with_four_approvals_is_held_as_before() {
    let n = next_rig();
    next_recipes(&n, 4);
    let env = NextEnv::new(vec![Ok(RunOutcome::Held)]);
    n.run(env.clone(), n.lease()).await;
    assert_eq!(env.downloads.lock().unwrap()[0].2, hold_mode());
    assert_eq!(n.repo.get_job(n.job_id).unwrap().unwrap().status, JobStatus::AwaitingApproval);
}

/// The outcome of the job's latest repair attempt, read from the database file.
fn attempt_outcome(db: &std::path::Path, job_id: i64) -> Option<String> {
    let conn = rusqlite::Connection::open(db).unwrap();
    conn.query_row("SELECT outcome FROM repair_attempts WHERE job_id = ? ORDER BY id DESC LIMIT 1", rusqlite::params![job_id], |x| x.get(0))
        .unwrap()
}

#[tokio::test]
async fn a_trusted_video_with_no_attempt_to_mark_is_held() {
    let (r, _id) = trusted_rig(5, 5);
    // The attempt row cannot be written: there is nowhere to put the marker.
    let conn = rusqlite::Connection::open(r._dir.0.join("omni.db")).unwrap();
    conn.execute_batch(
        "CREATE TRIGGER no_attempts BEFORE INSERT ON repair_attempts BEGIN SELECT RAISE(ABORT, 'refused'); END;",
    )
    .unwrap();
    r.fake.script.lock().unwrap().push_back(Ok(RunOutcome::Held));
    let res = go(&r, Some(page(&next_data(A))), &Prior::default()).await;
    assert!(!matches!(res, LadderResult::Delivered { .. }), "{res:?}");
    let d = r.fake.downloads();
    assert!(!d.is_empty(), "the video was still downloaded");
    assert!(d.iter().all(|x| x.2 == hold_mode()), "held, never delivered unrecorded: {d:?}");
}

#[tokio::test]
async fn a_trusted_delivery_is_marked_on_the_attempt_before_the_pipeline_runs() {
    let (r, id) = trusted_rig(5, 5);
    let db = r._dir.0.join("omni.db");
    type Seen = Vec<(Option<String>, Option<i64>, Option<String>)>;
    let seen: Arc<Mutex<Seen>> = Arc::default();
    let (job_id, seen2) = (r.job.id, seen.clone());
    *r.fake.at_download.lock().unwrap() = Some(Box::new(move || {
        let conn = rusqlite::Connection::open(&db).unwrap();
        let row = conn
            .query_row(
                "SELECT outcome, recipe_id, held_url FROM repair_attempts WHERE job_id = ? ORDER BY id DESC LIMIT 1",
                rusqlite::params![job_id],
                |x| Ok((x.get(0)?, x.get(1)?, x.get(2)?)),
            )
            .unwrap();
        seen2.lock().unwrap().push(row);
    }));
    r.fake.script.lock().unwrap().push_back(Ok(RunOutcome::Delivered));
    let res = go(&r, Some(page(&next_data(A))), &Prior::default()).await;
    assert!(matches!(res, LadderResult::Delivered { .. }), "{res:?}");
    assert_eq!(
        seen.lock().unwrap().clone(),
        vec![(Some("auto_delivering".to_string()), Some(id), Some(A.to_string()))],
        "the marker was in the database while the pipeline ran"
    );
    assert_eq!(attempt_outcome(&r._dir.0.join("omni.db"), r.job.id).as_deref(), Some("auto_delivered"), "then the real outcome replaces it");
}

#[tokio::test]
async fn a_held_video_is_never_marked_as_delivering() {
    let (r, _) = trusted_rig(4, 5);
    let db = r._dir.0.join("omni.db");
    let seen: Arc<Mutex<Vec<Option<String>>>> = Arc::default();
    let (job_id, seen2) = (r.job.id, seen.clone());
    *r.fake.at_download.lock().unwrap() = Some(Box::new(move || seen2.lock().unwrap().push(attempt_outcome(&db, job_id))));
    r.fake.script.lock().unwrap().push_back(Ok(RunOutcome::Held));
    let res = go(&r, Some(page(&next_data(A))), &Prior::default()).await;
    assert!(matches!(res, LadderResult::Held { .. }), "{res:?}");
    assert!(seen.lock().unwrap().iter().all(|o| o.as_deref() != Some("auto_delivering")), "{:?}", seen.lock().unwrap());
}

#[tokio::test]
async fn a_failed_trusted_delivery_does_not_leave_the_marker() {
    let (r, _) = trusted_rig(5, 5);
    r.fake.script.lock().unwrap().push_back(Err(ErrorCode::PipelineFailed));
    let _ = go(&r, Some(page(&next_data(A))), &Prior::default()).await;
    assert_ne!(attempt_outcome(&r._dir.0.join("omni.db"), r.job.id).as_deref(), Some("auto_delivering"), "the real outcome replaced it");
}

/// P11.2a, risk (c): the trusted recipe's video was made and verified but the
/// watchfolder did not answer, so the pipeline parked it. The ladder stops
/// there (nothing else is made into the workspace that holds it), the attempt
/// keeps `auto_delivering` with the recipe, so the job's card reads «delivered
/// without approval» once the wait ends in a delivery, and the worker requeues
/// the job to wait.
#[tokio::test]
async fn a_trusted_delivery_that_found_the_share_down_waits_with_its_marker() {
    let (r, id) = trusted_rig(5, 5);
    let (repo, job_id) = (r.repo.clone(), r.job.id);
    *r.fake.at_download.lock().unwrap() = Some(Box::new(move || {
        assert!(repo.park_for_delivery(job_id, OWNER, "temp/jobs/1/1_output.mxf", 10, "00", 2.0).unwrap());
    }));
    r.fake.script.lock().unwrap().push_back(Err(ErrorCode::DeliveryFailed));
    let res = go(&r, Some(page(&next_data(A))), &Prior::default()).await;
    let LadderResult::Parked { recipe_hash } = res else { panic!("expected Parked, got {res:?}") };
    assert_eq!(recipe_hash, shipped_hash("next_data_media"));
    assert_eq!(disposition(&LadderResult::Parked { recipe_hash }, RepairMode::Hold, Duration::from_secs(60)), Disposition::Parked);
    assert_eq!(r.fake.downloads().len(), 1);
    let at = r.repo.latest_attempt(r.job.id).unwrap().unwrap();
    assert_eq!((at.outcome.as_deref(), at.recipe_id, at.held_url.as_deref()), (Some("auto_delivering"), Some(id), Some(A)));
    assert_eq!(site_counts(&r, id), (5, 0, 5), "no use is scored before anything is delivered");
    assert_eq!(r.repo.get_job(r.job.id).unwrap().unwrap().status, JobStatus::Running, "the worker requeues it, not the ladder");

    // Control: the same failure without a parked video is an ordinary failed download.
    // (The delivery after the wait is `a_trusted_delivery_that_waited_is_counted_once_when_it_lands`.)
    let (r, _) = trusted_rig(5, 5);
    r.fake.script.lock().unwrap().push_back(Err(ErrorCode::DeliveryFailed));
    let res = go(&r, Some(page(&next_data(A))), &Prior::default()).await;
    assert!(!matches!(res, LadderResult::Parked { .. } | LadderResult::Delivered { .. }), "{res:?}");
    assert_ne!(attempt_outcome(&r._dir.0.join("omni.db"), r.job.id).as_deref(), Some("auto_delivering"));
}

/// P11.2a review, finding 3: the trusted recipe's video that waited for the
/// watchfolder and is then delivered is counted and told exactly as one that
/// did not wait: one AutoDelivered use, the «Παραδόθηκε χωρίς έγκριση» note,
/// the REPAIR audit row, outcome `auto_delivered`; a second pass adds nothing.
#[tokio::test]
async fn a_trusted_delivery_that_waited_is_counted_once_when_it_lands() {
    let (r, id) = trusted_rig(5, 5);
    let root = r._dir.0.clone();
    let job_id = r.job.id;
    let ws = root.join("temp").join("jobs").join(job_id.to_string());
    std::fs::create_dir_all(&ws).unwrap();
    let ready = ws.join(format!("{job_id}_output.mxf"));
    std::fs::write(&ready, b"the verified video").unwrap();
    let sha = omni_core::held::sha256_file(&ready).unwrap();
    let (repo, ready_s, sha2) = (r.repo.clone(), ready.to_string_lossy().into_owned(), sha.clone());
    *r.fake.at_download.lock().unwrap() = Some(Box::new(move || {
        assert!(repo.park_for_delivery(job_id, OWNER, &ready_s, 18, &sha2, 2.0).unwrap());
    }));
    r.fake.script.lock().unwrap().push_back(Err(ErrorCode::DeliveryFailed));
    assert!(matches!(go(&r, Some(page(&next_data(A))), &Prior::default()).await, LadderResult::Parked { .. }));

    let watch = root.join("watch");
    std::fs::create_dir_all(&watch).unwrap();
    let engine = Arc::new(BroadcastEngine::new(
        r.repo.clone(),
        root.join("y.exe"),
        root.join("f.exe"),
        root.join("p.exe"),
        root.join("b.exe"),
        root.join("temp"),
        watch.clone(),
    ));
    assert!(crate::worker::wait_for_watchfolder(&r.repo, &engine, job_id, OWNER, ErrorCode::DeliveryFailed).unwrap());
    rusqlite::Connection::open(root.join("omni.db"))
        .unwrap()
        .execute("UPDATE queue SET not_before = NULL WHERE id = ?1", rusqlite::params![job_id])
        .unwrap();
    let job = r.repo.lease_job_when(OWNER, 600, true).unwrap().expect("the waiting job");
    crate::worker::run_waiting_delivery(&r.repo, &engine, OWNER, &job, &CancellationToken::new(), &r.ctx).await.unwrap();

    assert_eq!(r.repo.get_job(job_id).unwrap().unwrap().status, JobStatus::Completed);
    assert_eq!(std::fs::read_dir(&watch).unwrap().count(), 1, "delivered once");
    assert_eq!(site_counts(&r, id), (5, 0, 6), "one use, no approval");
    let at = r.repo.latest_attempt(job_id).unwrap().unwrap();
    assert_eq!(at.outcome.as_deref(), Some("auto_delivered"));
    let told = |r: &Rig| events(r).iter().filter(|m| m.starts_with("Παραδόθηκε χωρίς έγκριση: έμπιστη συνταγή (5 εγκρίσεις στο site)")).count();
    let audited = |r: &Rig| r.repo.get_recent_audit_logs(500).unwrap().iter().filter(|a| a.category == "REPAIR" && a.message.contains("delivered without approval")).count();
    assert_eq!((told(&r), audited(&r)), (1, 1));

    // A second pass (a repeated call, a later run) counts nothing more.
    crate::repair::after_waiting_delivery(&r.ctx, job_id);
    assert_eq!(site_counts(&r, id), (5, 0, 6));
    assert_eq!((told(&r), audited(&r)), (1, 1));
}

/// P11.2b review, finding 1: a trusted recipe's unapproved delivery was being
/// renamed (marker written, no park) when the daemon died, and at start-up the
/// share does not answer. The job waits with its `auto_delivering` marker
/// intact and no "check Dalet" warning; when the share answers with the file
/// in place it is COMPLETED and counted, told and offered «Λάθος βίντεο»
/// exactly as a delivery that was proven at start-up.
#[tokio::test]
async fn a_trusted_delivery_cut_by_a_restart_and_proven_later_is_an_automatic_delivery() {
    use omni_core::models::JobStage;
    const HOST_OWNER: &str = "host:1:1";
    let (r, id) = trusted_rig(5, 5);
    let root = r._dir.0.clone();
    let watch = root.join("watch");
    let new = NewJob::new("https://news.example.gr/story/2", "2_ANNA_TEST", "ANNA");
    let job_id = r.repo.enqueue(&new, omni_core::repository::DEFAULT_DEDUP_WINDOW_HOURS).unwrap().job_id();
    assert_eq!(r.repo.lease_job(HOST_OWNER, 600).unwrap().unwrap().id, job_id);
    let at = r.repo.start_attempt(job_id, "hold", Utc::now()).unwrap();
    r.repo.mark_attempt_auto_delivering(at, id, &shipped_hash("next_data_media"), DOMAIN, A).unwrap();
    assert!(r.repo.set_stage(job_id, HOST_OWNER, JobStage::Deliver).unwrap());
    let target = watch.join("2_ANNA_TEST.mxf");
    let video: &[u8] = b"the trusted recipe's video";
    assert!(r.repo.mark_delivering(job_id, HOST_OWNER, &target.to_string_lossy(), video.len() as u64).unwrap());

    // Start-up with the share down (the watchfolder is not there).
    assert_eq!(r.repo.recover_on_startup("host").unwrap(), 1);
    let row = r.repo.get_job(job_id).unwrap().unwrap();
    assert!(row.delivery_wait, "{:?} {:?}", row.status, row.error_message);
    assert_eq!(attempt_outcome(&root.join("omni.db"), job_id).as_deref(), Some("auto_delivering"), "the marker was ended before the wait");
    let job_events = |r: &Rig| -> Vec<String> { r.repo.get_job_events(job_id, 500).unwrap().into_iter().map(|e| e.message).collect() };
    assert!(!job_events(&r).iter().any(|m| m.contains("ελέγξτε αν το βίντεο είναι ήδη στο Dalet")), "judged before the wait");

    // The share answers: the rename had landed.
    std::fs::create_dir_all(&watch).unwrap();
    std::fs::write(&target, video).unwrap();
    rusqlite::Connection::open(root.join("omni.db"))
        .unwrap()
        .execute("UPDATE queue SET not_before = NULL WHERE id = ?1", rusqlite::params![job_id])
        .unwrap();
    let engine = Arc::new(BroadcastEngine::new(
        r.repo.clone(),
        root.join("y.exe"),
        root.join("f.exe"),
        root.join("p.exe"),
        root.join("b.exe"),
        root.join("temp"),
        watch.clone(),
    ));
    let job = r.repo.lease_job_when(HOST_OWNER, 600, true).unwrap().expect("the recovered waiting job");
    assert_eq!(job.id, job_id);
    crate::worker::run_waiting_delivery(&r.repo, &engine, HOST_OWNER, &job, &CancellationToken::new(), &r.ctx).await.unwrap();

    assert_eq!(r.repo.get_job(job_id).unwrap().unwrap().status, JobStatus::Completed);
    assert_eq!(std::fs::read_dir(&watch).unwrap().count(), 1, "copied again");
    assert_eq!(site_counts(&r, id), (5, 0, 6), "one use, counted once");
    let told = job_events(&r).iter().filter(|m| m.starts_with("Παραδόθηκε χωρίς έγκριση: έμπιστη συνταγή (5 εγκρίσεις στο site)")).count();
    let audited = r
        .repo
        .get_recent_audit_logs(500)
        .unwrap()
        .iter()
        .filter(|a| a.category == "REPAIR" && a.message.contains("delivered without approval"))
        .count();
    assert_eq!((told, audited), (1, 1));
    // What the desk's Completed card reads (routes.rs `auto_delivered_for_desk`): the latest attempt.
    let latest = r.repo.latest_attempt(job_id).unwrap().unwrap();
    assert_eq!((latest.outcome.as_deref(), latest.recipe_id, latest.mcr_decision.as_deref()), (Some("auto_delivered"), Some(id), None));
    assert_eq!(
        r.repo.wrong_video_after_auto_delivery(job_id, "desk", Utc::now()).unwrap(),
        omni_core::repository::WrongVideoOutcome::Recorded,
        "«Λάθος βίντεο» refused"
    );
}

/// P11.2b review, deviation 1: a recovered waiting row whose rename was
/// attempted and whose file is gone when the share answers goes to review as
/// DELIVERY_UNCONFIRMED. When it was a trusted recipe's delivery nobody
/// approved, MCR is told so (the P10.16b note and REPAIR audit row, once) and
/// the attempt ends `interrupted`; a job without such an attempt gets neither.
#[tokio::test]
async fn an_unconfirmed_trusted_delivery_in_review_says_nobody_approved_it() {
    use omni_core::models::JobStage;
    const HOST_OWNER: &str = "host:1:1";
    const NOTE: &str = "Διακοπή κατά την αυτόματη παράδοση χωρίς έγκριση: ελέγξτε αν το βίντεο είναι ήδη στο Dalet";
    let (r, id) = trusted_rig(5, 5);
    let root = r._dir.0.clone();
    let watch = root.join("watch");
    // Job 2: the trusted recipe's delivery. Job 3: an ordinary one. Both cut at the rename.
    let mut jobs = Vec::new();
    for n in [2, 3] {
        let new = NewJob::new(format!("https://news.example.gr/story/{n}"), format!("{n}_ANNA_TEST"), "ANNA");
        let job_id = r.repo.enqueue(&new, omni_core::repository::DEFAULT_DEDUP_WINDOW_HOURS).unwrap().job_id();
        assert_eq!(r.repo.lease_job(HOST_OWNER, 600).unwrap().unwrap().id, job_id);
        if n == 2 {
            let at = r.repo.start_attempt(job_id, "hold", Utc::now()).unwrap();
            r.repo.mark_attempt_auto_delivering(at, id, &shipped_hash("next_data_media"), DOMAIN, A).unwrap();
        }
        assert!(r.repo.set_stage(job_id, HOST_OWNER, JobStage::Deliver).unwrap());
        let target = watch.join(format!("{n}_ANNA_TEST.mxf"));
        assert!(r.repo.mark_delivering(job_id, HOST_OWNER, &target.to_string_lossy(), 26).unwrap());
        jobs.push(job_id);
    }
    // Start-up with the share down; then it answers, and neither file is there.
    assert_eq!(r.repo.recover_on_startup("host").unwrap(), 2);
    std::fs::create_dir_all(&watch).unwrap();
    rusqlite::Connection::open(root.join("omni.db")).unwrap().execute("UPDATE queue SET not_before = NULL", []).unwrap();
    let engine = Arc::new(BroadcastEngine::new(
        r.repo.clone(),
        root.join("y.exe"),
        root.join("f.exe"),
        root.join("p.exe"),
        root.join("b.exe"),
        root.join("temp"),
        watch.clone(),
    ));
    for _ in 0..2 {
        let job = r.repo.lease_job_when(HOST_OWNER, 600, true).unwrap().expect("a recovered waiting job");
        crate::worker::run_waiting_delivery(&r.repo, &engine, HOST_OWNER, &job, &CancellationToken::new(), &r.ctx).await.unwrap();
    }
    assert_eq!(std::fs::read_dir(&watch).unwrap().count(), 0, "copied on its own");

    let audits = r.repo.get_recent_audit_logs(500).unwrap();
    for (n, job_id) in [2, 3].into_iter().zip(jobs) {
        let row = r.repo.get_job(job_id).unwrap().unwrap();
        let msg = format!("The delivery of {n}_ANNA_TEST.mxf was interrupted and the file is not in the watchfolder now. Check Dalet for {n}_ANNA_TEST.mxf before retrying");
        assert_eq!(
            (row.status, row.error_code.as_deref(), row.error_message.as_deref()),
            (JobStatus::RequiresReview, Some("DELIVERY_UNCONFIRMED"), Some(msg.as_str()))
        );
        let notes = r.repo.get_job_events(job_id, 500).unwrap().into_iter().filter(|e| e.message == NOTE).count();
        let repair_audits = audits
            .iter()
            .filter(|a| a.category == "REPAIR" && a.message.starts_with(&format!("Job {job_id}: interrupted at DELIVER during a trusted recipe's delivery")))
            .count();
        if n == 2 {
            assert_eq!((notes, repair_audits), (1, 1), "MCR was not told the delivery was never approved");
            assert_eq!(attempt_outcome(&root.join("omni.db"), job_id).as_deref(), Some("interrupted"));
        } else {
            assert_eq!((notes, repair_audits), (0, 0), "an ordinary job was called an automatic delivery");
            assert_eq!(r.repo.latest_attempt(job_id).unwrap().map(|a| a.id), None);
        }
    }
    assert_eq!(site_counts(&r, id), (5, 0, 5), "an unconfirmed delivery was counted as a use");
}

// ------------------------------- P11.2b review round 2: every exit from the wait

const HOST_OWNER: &str = "host:1:1";
const NOTE: &str = "Διακοπή κατά την αυτόματη παράδοση χωρίς έγκριση: ελέγξτε αν το βίντεο είναι ήδη στο Dalet";

/// Job `n` of host `host`, cut mid-rename and recovered at start-up with the
/// share down: PENDING and waiting, its marker kept. With `trusted`, its latest
/// repair attempt is the trusted recipe's `auto_delivering`.
fn recovered_waiting_job(r: &Rig, recipe: i64, n: u32, trusted: bool, submitted_by: Option<i64>) -> i64 {
    use omni_core::models::JobStage;
    let mut new = NewJob::new(format!("https://news.example.gr/story/{n}"), format!("{n}_ANNA_TEST"), "ANNA");
    new.submitted_by_user_id = submitted_by;
    let job_id = r.repo.enqueue(&new, omni_core::repository::DEFAULT_DEDUP_WINDOW_HOURS).unwrap().job_id();
    assert_eq!(r.repo.lease_job(HOST_OWNER, 600).unwrap().unwrap().id, job_id);
    if trusted {
        let at = r.repo.start_attempt(job_id, "hold", Utc::now()).unwrap();
        r.repo.mark_attempt_auto_delivering(at, recipe, &shipped_hash("next_data_media"), DOMAIN, A).unwrap();
    }
    assert!(r.repo.set_stage(job_id, HOST_OWNER, JobStage::Deliver).unwrap());
    let target = r._dir.0.join("share-that-is-down").join(format!("{n}_ANNA_TEST.mxf"));
    assert!(r.repo.mark_delivering(job_id, HOST_OWNER, &target.to_string_lossy(), 26).unwrap());
    r.repo.recover_on_startup("host").unwrap();
    let row = r.repo.get_job(job_id).unwrap().unwrap();
    assert!(row.status == JobStatus::Pending && row.delivery_wait, "{:?} {:?}", row.status, row.error_message);
    if trusted {
        assert_eq!(attempt_outcome(&r._dir.0.join("omni.db"), job_id).as_deref(), Some("auto_delivering"));
    }
    job_id
}

/// (P10.16b notes on the job, REPAIR audit rows naming it.)
fn notes(r: &Rig, job_id: i64) -> (usize, usize) {
    let events = r.repo.get_job_events(job_id, 500).unwrap().into_iter().filter(|e| e.message == NOTE).count();
    let audits = r
        .repo
        .get_recent_audit_logs(1000)
        .unwrap()
        .iter()
        .filter(|a| a.category == "REPAIR" && a.message.starts_with(&format!("Job {job_id}: interrupted at DELIVER during a trusted recipe's delivery")))
        .count();
    (events, audits)
}

/// Job `n` parked before its rename was tried and put back to wait: PENDING
/// and waiting with no marker (`delivering_to` NULL), the one waiting state
/// a cancel may still end (P18.17 R2). With `trusted`, its latest repair
/// attempt is the trusted recipe's `auto_delivering`.
fn unmarked_waiting_job(r: &Rig, recipe: i64, n: u32, trusted: bool, submitted_by: Option<i64>) -> i64 {
    use omni_core::models::JobStage;
    let mut new = NewJob::new(format!("https://news.example.gr/story/{n}"), format!("{n}_ANNA_TEST"), "ANNA");
    new.submitted_by_user_id = submitted_by;
    let job_id = r.repo.enqueue(&new, omni_core::repository::DEFAULT_DEDUP_WINDOW_HOURS).unwrap().job_id();
    // By id: an earlier job of this helper waits with no backoff and would be leased first.
    assert!(r.repo.lease_job_by_id(job_id, HOST_OWNER, 600).unwrap());
    if trusted {
        let at = r.repo.start_attempt(job_id, "hold", Utc::now()).unwrap();
        r.repo.mark_attempt_auto_delivering(at, recipe, &shipped_hash("next_data_media"), DOMAIN, A).unwrap();
    }
    assert!(r.repo.set_stage(job_id, HOST_OWNER, JobStage::Deliver).unwrap());
    let ready = r._dir.0.join("temp").join("jobs").join(job_id.to_string()).join(format!("{n}_output.mxf"));
    assert!(r.repo.park_for_delivery(job_id, HOST_OWNER, &ready.to_string_lossy(), 26, "00", 2.0).unwrap());
    assert!(r.repo.requeue_waiting_delivery(job_id, HOST_OWNER, chrono::Duration::zero(), "waits").unwrap());
    let row = r.repo.get_job(job_id).unwrap().unwrap();
    assert!(row.status == JobStatus::Pending && row.delivery_wait, "{:?} {:?}", row.status, row.error_message);
    let marker: Option<String> = rusqlite::Connection::open(r._dir.0.join("omni.db"))
        .unwrap()
        .query_row("SELECT delivering_to FROM queue WHERE id = ?", [job_id], |r| r.get(0))
        .unwrap();
    assert_eq!(marker, None, "the wait carries a marker");
    if trusted {
        assert_eq!(attempt_outcome(&r._dir.0.join("omni.db"), job_id).as_deref(), Some("auto_delivering"));
    }
    job_id
}

/// (a) and (d): MCR's «Ακύρωση» on a waiting trusted-recipe delivery (no
/// rename tried yet) tells MCR it was never approved and ends the attempt; on
/// a waiting job without such an attempt it writes no note.
#[test]
fn cancelling_a_waiting_trusted_delivery_says_nobody_approved_it() {
    let (r, id) = trusted_rig(5, 5);
    let trusted = unmarked_waiting_job(&r, id, 2, true, None);
    let plain = unmarked_waiting_job(&r, id, 3, false, None);

    assert_eq!(r.repo.cancel_job(trusted).unwrap(), omni_core::repository::CancelOutcome::Cancelled);
    assert_eq!(r.repo.get_job(trusted).unwrap().unwrap().status, JobStatus::Cancelled);
    assert_eq!(attempt_outcome(&r._dir.0.join("omni.db"), trusted).as_deref(), Some("interrupted"));
    assert_eq!(notes(&r, trusted), (1, 1), "a cancelled unapproved delivery was not reported");

    assert_eq!(r.repo.cancel_job(plain).unwrap(), omni_core::repository::CancelOutcome::Cancelled);
    assert_eq!(notes(&r, plain), (0, 0));
    assert_eq!(site_counts(&r, id), (5, 0, 5));
}

/// (b): the journalist's own cancel does the same.
#[test]
fn a_journalists_cancel_of_a_waiting_trusted_delivery_says_nobody_approved_it() {
    let (r, id) = trusted_rig(5, 5);
    let user = r.repo.create_user("anna.test@example.test", "a-long-test-password-1", omni_core::models::UserRole::User, "Anna Test", Some("TEST")).unwrap();
    let trusted = unmarked_waiting_job(&r, id, 2, true, Some(user));
    let plain = unmarked_waiting_job(&r, id, 3, false, Some(user));

    assert_eq!(r.repo.cancel_own_pending(trusted, user).unwrap(), omni_core::repository::OwnCancelOutcome::Cancelled);
    assert_eq!(r.repo.get_job(trusted).unwrap().unwrap().status, JobStatus::Cancelled);
    assert_eq!(attempt_outcome(&r._dir.0.join("omni.db"), trusted).as_deref(), Some("interrupted"));
    assert_eq!(notes(&r, trusted), (1, 1));

    assert_eq!(r.repo.cancel_own_pending(plain, user).unwrap(), omni_core::repository::OwnCancelOutcome::Cancelled);
    assert_eq!(notes(&r, plain), (0, 0));
}

/// P18.17 R2 on a trusted delivery: once its rename was tried (marker kept),
/// the file may already be in Dalet, so neither MCR nor the journalist can
/// cancel it. The wait and the attempt stay, and no note or audit row is
/// written: the path that settles the delivery reports it.
#[test]
fn a_waiting_trusted_delivery_whose_rename_was_tried_cannot_be_cancelled() {
    let (r, id) = trusted_rig(5, 5);
    let user = r.repo.create_user("anna.test@example.test", "a-long-test-password-1", omni_core::models::UserRole::User, "Anna Test", Some("TEST")).unwrap();
    let trusted = recovered_waiting_job(&r, id, 2, true, Some(user));

    assert_eq!(r.repo.cancel_job(trusted).unwrap(), omni_core::repository::CancelOutcome::TooLate);
    assert_eq!(r.repo.cancel_own_pending(trusted, user).unwrap(), omni_core::repository::OwnCancelOutcome::NotCancellable);
    let row = r.repo.get_job(trusted).unwrap().unwrap();
    assert!(row.status == JobStatus::Pending && row.delivery_wait, "{:?}", row.status);
    assert_eq!(attempt_outcome(&r._dir.0.join("omni.db"), trusted).as_deref(), Some("auto_delivering"));
    assert_eq!(notes(&r, trusted), (0, 0), "a refused cancel reported the delivery");
}

/// (c) and (d): «Δοκιμή ξανά» on a waiting trusted-recipe delivery reports it,
/// ends the attempt, and holds the new run for approval as «Νέα λήψη» does:
/// the trusted recipe's next result is held, never delivered a second time.
/// A waiting job without such an attempt retries as before.
#[tokio::test]
async fn retrying_a_waiting_trusted_delivery_reports_it_and_holds_the_next_run() {
    use omni_core::models::JobStage;
    let (r, id) = trusted_rig(5, 5);
    // The trusted recipe's delivery found the share down at the rename and parked.
    let job_id = r.job.id;
    let at = r.repo.start_attempt(job_id, "hold", Utc::now()).unwrap();
    r.repo.mark_attempt_auto_delivering(at, id, &shipped_hash("next_data_media"), DOMAIN, A).unwrap();
    assert!(r.repo.set_stage(job_id, OWNER, JobStage::Deliver).unwrap());
    let target = r._dir.0.join("watch").join("1_ANNA_TEST.mxf");
    assert!(r.repo.mark_delivering(job_id, OWNER, &target.to_string_lossy(), 26).unwrap());
    assert!(r.repo.park_for_delivery(job_id, OWNER, "temp/jobs/1/1_output.mxf", 26, "00", 2.0).unwrap());
    assert!(r.repo.requeue_waiting_delivery(job_id, OWNER, chrono::Duration::zero(), "waits").unwrap());
    assert!(!r.repo.job_auto_delivery_superseded(job_id).unwrap());

    assert!(r.repo.retry_job(job_id, None).unwrap());

    let row = r.repo.get_job(job_id).unwrap().unwrap();
    assert_eq!((row.status, row.delivery_wait), (JobStatus::Pending, false), "not a full run");
    let attempt = r.repo.latest_attempt(job_id).unwrap().unwrap();
    assert_eq!((attempt.id, attempt.outcome.as_deref(), attempt.mcr_decision.as_deref()), (at, Some("interrupted"), Some("superseded")));
    assert_eq!(notes(&r, job_id), (1, 1));
    assert!(r.repo.job_auto_delivery_superseded(job_id).unwrap(), "the next run may deliver without approval again");

    // The full run: the trusted recipe finds the same video, and it is held for MCR.
    assert_eq!(r.repo.lease_job(OWNER, 600).unwrap().unwrap().id, job_id);
    r.fake.script.lock().unwrap().push_back(Ok(RunOutcome::Held));
    let res = go(&r, Some(page(&next_data(A))), &Prior::default()).await;
    assert!(matches!(res, LadderResult::Held { .. }), "{res:?}");
    assert_eq!(r.fake.downloads()[0].2, hold_mode(), "the same video went to air unapproved a second time");
    assert_eq!(site_counts(&r, id), (5, 0, 5));
    assert_eq!(notes(&r, job_id), (1, 1), "the note was written twice");
    // The guard outlives attempt retention while the job exists, as «Νέα λήψη»'s does.
    r.repo.purge_repair_attempts(0).unwrap();
    assert!(r.repo.job_auto_delivery_superseded(job_id).unwrap(), "retention removed the hold guard");

    // (d) A waiting job without an automatic delivery: no note, no hold rule.
    let plain = recovered_waiting_job(&r, id, 3, false, None);
    assert!(r.repo.retry_job(plain, None).unwrap());
    assert_eq!(notes(&r, plain), (0, 0));
    assert!(!r.repo.job_auto_delivery_superseded(plain).unwrap());
}

/// Job `job_id`'s back-off is over.
fn ready_now(r: &Rig, job_id: i64) {
    rusqlite::Connection::open(r._dir.0.join("omni.db"))
        .unwrap()
        .execute("UPDATE queue SET not_before = NULL WHERE id = ?1", rusqlite::params![job_id])
        .unwrap();
}

/// P11.3a (8a): «Δοκιμή ξανά» pressed after a DELIVERY_UNCONFIRMED review of a
/// waiting trusted-recipe delivery. The review already ended the attempt
/// `interrupted` and told MCR; the retry still marks it `superseded`, so the
/// trusted recipe's next result is held, never delivered a second time
/// unapproved, and the note is not written again. A waiting row without such
/// an attempt gets nothing.
#[tokio::test]
async fn retrying_after_an_unconfirmed_review_of_a_trusted_waiting_delivery_holds_the_next_run() {
    use omni_core::models::JobStage;
    let (r, id) = trusted_rig(5, 5);
    let job_id = r.job.id;
    let at = r.repo.start_attempt(job_id, "hold", Utc::now()).unwrap();
    r.repo.mark_attempt_auto_delivering(at, id, &shipped_hash("next_data_media"), DOMAIN, A).unwrap();
    assert!(r.repo.set_stage(job_id, OWNER, JobStage::Deliver).unwrap());
    let target = r._dir.0.join("watch").join("1_ANNA_TEST.mxf");
    assert!(r.repo.mark_delivering(job_id, OWNER, &target.to_string_lossy(), 26).unwrap());
    assert!(r.repo.park_for_delivery(job_id, OWNER, "temp/jobs/1/1_output.mxf", 26, "00", 2.0).unwrap());
    assert!(r.repo.requeue_waiting_delivery(job_id, OWNER, chrono::Duration::zero(), "waits").unwrap());
    // The share answers and the file is not at the marker: review, the wait kept.
    let waiting = r.repo.lease_job_when(OWNER, 600, true).unwrap().expect("the waiting job");
    assert_eq!((waiting.id, waiting.stage), (job_id, JobStage::Deliver));
    assert!(r.repo.review_waiting_delivery(job_id, OWNER, "DELIVERY_UNCONFIRMED", "Check Dalet for 1_ANNA_TEST.mxf before retrying").unwrap());
    let row = r.repo.get_job(job_id).unwrap().unwrap();
    assert_eq!((row.status, row.delivery_wait), (JobStatus::RequiresReview, true));
    let attempt = r.repo.latest_attempt(job_id).unwrap().unwrap();
    assert_eq!((attempt.outcome.as_deref(), attempt.mcr_decision.as_deref()), (Some("interrupted"), None));
    assert_eq!(notes(&r, job_id), (1, 1));
    assert!(!r.repo.job_auto_delivery_superseded(job_id).unwrap());

    assert!(r.repo.retry_job(job_id, None).unwrap());

    let attempt = r.repo.latest_attempt(job_id).unwrap().unwrap();
    assert_eq!((attempt.id, attempt.outcome.as_deref(), attempt.mcr_decision.as_deref()), (at, Some("interrupted"), Some("superseded")));
    assert!(r.repo.job_auto_delivery_superseded(job_id).unwrap(), "the retry after the review may deliver without approval again");
    assert_eq!(notes(&r, job_id), (1, 1), "the note was written twice");

    // The full run: the trusted recipe finds the same video, and it is held for MCR.
    assert_eq!(r.repo.lease_job(OWNER, 600).unwrap().unwrap().id, job_id);
    r.fake.script.lock().unwrap().push_back(Ok(RunOutcome::Held));
    let res = go(&r, Some(page(&next_data(A))), &Prior::default()).await;
    assert!(matches!(res, LadderResult::Held { .. }), "{res:?}");
    assert_eq!(r.fake.downloads()[0].2, hold_mode(), "the same video went to air unapproved a second time");
    assert_eq!(site_counts(&r, id), (5, 0, 5));

    // A waiting row without an automatic delivery, after the same review: nothing.
    let plain = recovered_waiting_job(&r, id, 3, false, None);
    ready_now(&r, plain);
    assert_eq!(r.repo.lease_job_when(HOST_OWNER, 600, true).unwrap().expect("the plain waiting job").id, plain);
    assert!(r.repo.review_waiting_delivery(plain, HOST_OWNER, "DELIVERY_UNCONFIRMED", "check Dalet").unwrap());
    assert!(r.repo.retry_job(plain, None).unwrap());
    assert_eq!(notes(&r, plain), (0, 0));
    assert_eq!(r.repo.latest_attempt(plain).unwrap().map(|a| a.id), None);
    assert!(!r.repo.job_auto_delivery_superseded(plain).unwrap());
}

/// P11.3a (8b): «Το έβαλα στο Dalet» on a waiting trusted-recipe delivery in
/// the 2-hour PIPELINE_FAILED review: done by hand, the attempt ends
/// `interrupted` (never `auto_delivering` for ever) and MCR's note is written
/// once. A waiting row without such an attempt gets no note.
#[test]
fn marking_a_waiting_trusted_delivery_done_by_hand_ends_its_attempt() {
    let (r, id) = trusted_rig(5, 5);
    let trusted = recovered_waiting_job(&r, id, 2, true, None);
    let plain = recovered_waiting_job(&r, id, 3, false, None);
    for job_id in [trusted, plain] {
        ready_now(&r, job_id);
        assert_eq!(r.repo.lease_job_when(HOST_OWNER, 600, true).unwrap().expect("a waiting job").id, job_id);
        let msg = "The finished video in the workspace could not be read for 2 hours: access denied";
        assert!(r.repo.review_waiting_delivery(job_id, HOST_OWNER, "PIPELINE_FAILED", msg).unwrap());
        assert!(r.repo.get_job(job_id).unwrap().unwrap().delivery_wait);
    }
    assert_eq!(attempt_outcome(&r._dir.0.join("omni.db"), trusted).as_deref(), Some("auto_delivering"));
    assert_eq!(notes(&r, trusted), (0, 0));

    assert!(r.repo.mark_completed_manually(trusted).unwrap());
    let row = r.repo.get_job(trusted).unwrap().unwrap();
    assert_eq!((row.status, row.delivery_wait), (JobStatus::CompletedManual, false));
    assert_eq!(attempt_outcome(&r._dir.0.join("omni.db"), trusted).as_deref(), Some("interrupted"));
    assert_eq!(notes(&r, trusted), (1, 1));
    assert!(!r.repo.mark_completed_manually(trusted).unwrap(), "a done job was marked again");
    assert_eq!(notes(&r, trusted), (1, 1), "the note was written twice");

    assert!(r.repo.mark_completed_manually(plain).unwrap());
    assert_eq!(notes(&r, plain), (0, 0));
    assert_eq!(site_counts(&r, id), (5, 0, 5));
}

/// Finding 2: a waiting trusted-recipe delivery whose run panics at DELIVER
/// with no file at the marker goes to review with MCR's note and its attempt
/// ended; a non-waiting one keeps today's behaviour, with the note once.
#[test]
fn a_panic_while_delivering_a_waiting_trusted_video_says_nobody_approved_it() {
    use omni_core::models::JobStage;
    use omni_core::repository::DeliverySettled;
    let (r, id) = trusted_rig(5, 5);
    let waiting = recovered_waiting_job(&r, id, 2, true, None);
    // The share answers again, but the file is not at the marker.
    std::fs::create_dir_all(r._dir.0.join("share-that-is-down")).unwrap();
    rusqlite::Connection::open(r._dir.0.join("omni.db"))
        .unwrap()
        .execute("UPDATE queue SET not_before = NULL WHERE id = ?1", rusqlite::params![waiting])
        .unwrap();
    let job = r.repo.lease_job_when(HOST_OWNER, 600, true).unwrap().expect("the waiting job");
    assert_eq!((job.id, job.stage), (waiting, JobStage::Deliver));
    assert_eq!(attempt_outcome(&r._dir.0.join("omni.db"), waiting).as_deref(), Some("auto_delivering"));

    assert_eq!(r.repo.settle_after_delivery_panic(waiting, HOST_OWNER).unwrap(), DeliverySettled::Review);

    let row = r.repo.get_job(waiting).unwrap().unwrap();
    assert_eq!((row.status, row.error_code.as_deref()), (JobStatus::RequiresReview, Some("DELIVERY_UNCONFIRMED")));
    assert_eq!(attempt_outcome(&r._dir.0.join("omni.db"), waiting).as_deref(), Some("interrupted"));
    assert_eq!(notes(&r, waiting), (1, 1), "a waiting unapproved delivery went to review silently");

    // Pinned: a trusted delivery that did not wait, panicking at DELIVER with no file.
    let new = NewJob::new("https://news.example.gr/story/4", "4_ANNA_TEST", "ANNA");
    let plain = r.repo.enqueue(&new, omni_core::repository::DEFAULT_DEDUP_WINDOW_HOURS).unwrap().job_id();
    assert_eq!(r.repo.lease_job(HOST_OWNER, 600).unwrap().unwrap().id, plain);
    let at = r.repo.start_attempt(plain, "hold", Utc::now()).unwrap();
    r.repo.mark_attempt_auto_delivering(at, id, &shipped_hash("next_data_media"), DOMAIN, A).unwrap();
    assert!(r.repo.set_stage(plain, HOST_OWNER, JobStage::Deliver).unwrap());
    let target = r._dir.0.join("share-that-is-down").join("4_ANNA_TEST.mxf");
    assert!(r.repo.mark_delivering(plain, HOST_OWNER, &target.to_string_lossy(), 26).unwrap());
    assert_eq!(r.repo.settle_after_delivery_panic(plain, HOST_OWNER).unwrap(), DeliverySettled::Review);
    let row = r.repo.get_job(plain).unwrap().unwrap();
    assert_eq!((row.status, row.error_code.as_deref(), row.delivery_wait), (JobStatus::RequiresReview, Some("DELIVERY_UNCONFIRMED"), false));
    assert_eq!(attempt_outcome(&r._dir.0.join("omni.db"), plain).as_deref(), Some("interrupted"));
    assert_eq!(notes(&r, plain), (1, 1), "the note was written twice, or not at all");
}

// ------------------------------------------- the egress rule through run_job (P2.12)

/// `work` with a network allowlist.
async fn work_allowing(repo: &Repository, engine: &Arc<BroadcastEngine>, root: &Path, job: Job, allow: &[&str], cancel: CancellationToken) {
    let mut c = cfg(RepairMode::Off, Duration::from_secs(5));
    c.egress_allow = omni_core::net::CidrSet::parse_lossy(&allow.iter().map(|s| s.to_string()).collect::<Vec<_>>());
    let ctx = RepairCtx { repo: repo.clone(), cfg: c, env: Arc::new(PanicEnv) };
    let health = omni_core::health::HealthState::new();
    let canary = Arc::new(crate::canary::CanaryEnv::new(repo.clone(), health.clone(), root.join("bin"), "stable".into()));
    crate::worker::run_job(repo, engine, OWNER, job, cancel, &root.join("evidence"), &ctx, &health, &canary).await.unwrap();
}

fn leased_url(repo: &Repository, url: &str) -> Job {
    repo.enqueue(&NewJob::new(url, "1_ANNA_TEST", "ANNA"), omni_core::repository::DEFAULT_DEDUP_WINDOW_HOURS).unwrap();
    repo.lease_job(OWNER, 600).unwrap().expect("leased")
}

/// A job whose link is a loopback, private or link-local address ends in
/// review as NON_PUBLIC_ADDRESS without any request of any kind: the listener
/// bound on the loopback address sees no connection. The job's events and
/// message name the host, never the path or the query.
#[tokio::test]
async fn an_internal_job_url_ends_in_review_and_nothing_connects() {
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    l.set_nonblocking(true).unwrap();
    let port = l.local_addr().unwrap().port();
    for (url, host) in [
        (format!("http://127.0.0.1:{port}/v.mp4?token=SECRET"), "127.0.0.1"),
        ("http://10.0.0.5/v.mp4?token=SECRET".to_string(), "10.0.0.5"),
        ("http://169.254.169.254/latest/meta-data?token=SECRET".to_string(), "169.254.169.254"),
        ("http://[::1]/v.mp4?token=SECRET".to_string(), "::1"),
        // The scheme and host as typed in the MCR form: judged by the parsed form, not skipped.
        ("HTTP://10.0.0.5/v.mp4?token=SECRET".to_string(), "10.0.0.5"),
        (format!("Http://127.0.0.1:{port}/?token=SECRET"), "127.0.0.1"),
        ("HTTP://169.254.169.254/latest?token=SECRET".to_string(), "169.254.169.254"),
    ] {
        let dir = Scratch::new();
        let root = dir.0.clone();
        let engine = engine_in(&root, None);
        let repo = Repository::new(root.join("omni.db")).unwrap();
        let job = leased_url(&repo, &url);
        let id = job.id;
        work_allowing(&repo, &engine, &root, job, &[], CancellationToken::new()).await;
        let done = repo.get_job(id).unwrap().unwrap();
        assert_eq!(done.status, JobStatus::RequiresReview, "{url}");
        assert_eq!(done.error_code.as_deref(), Some("NON_PUBLIC_ADDRESS"), "{url}");
        let shown = format!(
            "{} {}",
            done.error_message.clone().unwrap_or_default(),
            repo.get_job_events(id, 100).unwrap().iter().map(|e| e.message.clone()).collect::<Vec<_>>().join(" ")
        );
        assert!(shown.contains(host), "{shown}");
        assert!(!shown.contains("SECRET") && !shown.contains("v.mp4"), "host only: {shown}");
        assert_eq!(done.attempts, 1, "not retried");
    }
    assert_eq!(l.accept().unwrap_err().kind(), std::io::ErrorKind::WouldBlock, "the loopback listener saw a connection");
}

/// The negative control: with the loopback network allowlisted the same job is
/// not refused by the rule. The token is cancelled before the run so the job
/// stops where the page scan would begin (no yt-dlp or browser here): it is
/// neither ended in review nor given the refusal's code or event, and nothing
/// connected (the dead-link check keeps the strict rule).
#[tokio::test]
async fn an_allowlisted_network_is_not_refused() {
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    l.set_nonblocking(true).unwrap();
    let port = l.local_addr().unwrap().port();
    let dir = Scratch::new();
    let root = dir.0.clone();
    let engine = engine_in(&root, None);
    let repo = Repository::new(root.join("omni.db")).unwrap();
    let job = leased_url(&repo, &format!("http://127.0.0.1:{port}/v.mp4"));
    let id = job.id;
    let cancel = CancellationToken::new();
    cancel.cancel();
    work_allowing(&repo, &engine, &root, job, &["127.0.0.0/8"], cancel).await;
    let done = repo.get_job(id).unwrap().unwrap();
    assert_ne!(done.status, JobStatus::RequiresReview, "{:?}", done.error_message);
    assert_ne!(done.error_code.as_deref(), Some("NON_PUBLIC_ADDRESS"));
    assert!(!repo.get_job_events(id, 100).unwrap().iter().any(|e| e.message.contains("internal")), "no refusal event");
    assert!(l.accept().is_err());
}

/// A link that is not a plain web address (another scheme, user info) is refused too, fail
/// closed, with its own text: no host is called internal and no credential is echoed.
#[tokio::test]
async fn a_link_that_is_not_a_plain_web_address_ends_in_review_with_its_own_text() {
    for url in ["ftp://files.example/v.mp4", "http://admin:hunter2@news.example/v.mp4"] {
        let dir = Scratch::new();
        let root = dir.0.clone();
        let engine = engine_in(&root, None);
        let repo = Repository::new(root.join("omni.db")).unwrap();
        let job = leased_url(&repo, url);
        let id = job.id;
        work_allowing(&repo, &engine, &root, job, &[], CancellationToken::new()).await;
        let done = repo.get_job(id).unwrap().unwrap();
        assert_eq!(done.status, JobStatus::RequiresReview, "{url}");
        assert_eq!(done.error_code.as_deref(), Some("NON_PUBLIC_ADDRESS"), "{url}");
        assert_eq!(done.error_message.as_deref(), Some(crate::egress::MALFORMED_LINK_EL), "{url}");
        let events: String = repo.get_job_events(id, 100).unwrap().iter().map(|e| e.message.clone()).collect::<Vec<_>>().join(" ");
        assert!(!events.contains("hunter2") && !events.contains("admin"), "{events}");
    }
}

/// P11.4 review round 1: the ladder's world is not a job's. While a platform
/// cools down after a rate limit, its yt-dlp probe (the admin's Test URL, the
/// ladder) and its gate prober answer at once with the cool-down, never wait
/// it out against their own time limits.
#[tokio::test(start_paused = true)]
async fn the_ladders_probes_report_a_cool_down_at_once_and_a_jobs_ladder_waits_it_out() {
    let dir = Scratch::new();
    let repo = Repository::new(dir.0.join("omni.db")).unwrap();
    let p = |n: &str| dir.0.join(n);
    let engine = Arc::new(BroadcastEngine::new(repo, p("no-yt-dlp.exe"), p("f.exe"), p("p.exe"), p("b.exe"), p("temp"), p("watch")));
    let env = RealEnv::new(engine.clone(), p("no-ffprobe.exe"), p("no-yt-dlp.exe"), p("no-ffmpeg.exe"));
    engine.pacer().penalize("youtube", omni_broadcast::pacing::RATE_LIMIT_COOL_DOWN);
    let yt = "https://www.youtube.com/watch?v=abcdefghijk";
    let t0 = tokio::time::Instant::now();
    let e = env.ytdl_probe(yt, Duration::from_secs(30)).await.unwrap_err();
    assert!(e.contains("youtube is cooling down for 120 s"), "the Test URL shows: {e}");
    assert_eq!(omni_broadcast::errors::classify_download_error(&e), ErrorCode::RateLimited);
    let scan = env.page_scan(yt, Duration::from_secs(30)).await;
    assert_eq!(scan, omni_broadcast::downloader::PageScan::default());
    let cand = omni_broadcast::repair_gate::Candidate { url: yt.into(), referer: None, origin: "recipe:abcd1234".into(), position: None, in_article: None };
    let e = env.prober().probe(&cand).await.unwrap_err();
    assert_eq!(omni_broadcast::errors::classify_download_error(&e), ErrorCode::RateLimited, "{e}");
    assert_eq!(tokio::time::Instant::now(), t0, "a probe waited for the cool-down");
    // Review round 2: a job's ladder waits the cool-down out (the gate's
    // deadline bounds it), then probes (no yt-dlp here: it cannot start).
    let e = env.job_prober().probe(&cand).await.unwrap_err();
    assert_eq!(tokio::time::Instant::now() - t0, omni_broadcast::pacing::RATE_LIMIT_COOL_DOWN, "a job's probe did not wait");
    assert!(e.contains("could not run yt-dlp"), "{e}");
}

/// P17.20c: the ladder's yt-dlp runs (its probe, page scan and both gate
/// probers) take the live build of `bin\` when the engine's jobs do: once the
/// folder build is installed, the next run starts it. Neither file runs here,
/// so the spawn error names the one started.
#[tokio::test]
async fn the_ladders_yt_dlp_runs_start_the_live_build() {
    let dir = Scratch::new();
    let repo = Repository::new(dir.0.join("omni.db")).unwrap();
    let p = |n: &str| dir.0.join(n);
    let bin = p("bin");
    std::fs::create_dir_all(bin.join("yt-dlp")).unwrap();
    let legacy = bin.join("yt-dlp.exe");
    let folder = bin.join("yt-dlp").join("yt-dlp.exe");
    std::fs::write(&legacy, b"one-file").unwrap();
    let engine = Arc::new(
        BroadcastEngine::new(repo, legacy.clone(), p("f.exe"), p("p.exe"), p("b.exe"), p("temp"), p("watch")).with_live_ytdl(Some(bin.clone())),
    );
    let env = RealEnv::new(engine, p("no-ffprobe.exe"), legacy.clone(), p("no-ffmpeg.exe"));
    let page = "https://news.example.invalid/story/1";
    let cand = omni_broadcast::repair_gate::Candidate { url: page.into(), referer: None, origin: "recipe:abcd1234".into(), position: None, in_article: None };
    let e = env.ytdl_probe(page, Duration::from_secs(10)).await.unwrap_err();
    assert!(e.contains(&format!("{legacy:?}")), "{e}");
    std::fs::write(&folder, b"folder").unwrap();
    let e = env.ytdl_probe(page, Duration::from_secs(10)).await.unwrap_err();
    assert!(e.contains(&format!("{folder:?}")), "the ladder's probe kept the start-up yt-dlp: {e}");
    assert_eq!(env.downloader().ytdl(), folder, "the page scan keeps the start-up yt-dlp");
    for (name, prober) in [("prober", env.prober()), ("job prober", env.job_prober())] {
        let e = prober.probe(&cand).await.unwrap_err();
        assert!(e.contains(&format!("{folder:?}")), "the {name} kept the start-up yt-dlp: {e}");
    }
}

// ---------------------------------------------------------------- P28.2: the evidence in place of the approvals

/// `A` in a player of the article body, found by a recipe MCR has not approved yet.
fn in_article_page(url: &str) -> PageSnapshot {
    let mut s = page(&next_data(url));
    s.players.push(omni_browser::evidence::PlayerBlock { tag: "video".into(), html: format!("<video src=\"{url}\"></video>"), index: 0, in_article: true });
    s
}

fn judged_as(min_secs: u32) -> DeliveryMode {
    DeliveryMode::Judged { min_secs, hold_hours: 24, held_max_bytes: 20 << 30 }
}

fn why_held(r: &Rig) -> Option<String> {
    r.repo.get_held(r.job.id).unwrap().and_then(|h| h.why)
}

/// The next run holds a file, as the engine does.
fn will_hold(r: &Rig) {
    let (repo, id) = (r.repo.clone(), r.job.id);
    *r.fake.at_download.lock().unwrap() = Some(Box::new(move || {
        assert!(repo.hold_output(id, OWNER, "temp/held/x/clip.mxf", 10, "ab", Some(9.0), Utc::now() + chrono::Duration::hours(24)).unwrap());
    }));
    r.fake.script.lock().unwrap().push_back(Ok(RunOutcome::Held));
}

/// KEY: the marker is there while the pipeline runs, and the note claims no approvals.
#[tokio::test]
async fn good_evidence_delivers_a_repaired_video_no_recipe_is_trusted_for() {
    let (r, id) = trusted_rig(0, 5);
    let (db, job_id) = (r._dir.0.join("omni.db"), r.job.id);
    let seen: Arc<Mutex<Vec<Option<String>>>> = Arc::default();
    let seen2 = seen.clone();
    // The normal path of this run took a player's video first.
    assert!(r.repo.set_auto_player(job_id, OWNER, "player.example-video.test").unwrap());
    let db2 = db.clone();
    *r.fake.at_download.lock().unwrap() = Some(Box::new(move || seen2.lock().unwrap().push(attempt_outcome(&db2, job_id))));
    r.fake.script.lock().unwrap().push_back(Ok(RunOutcome::Delivered));
    let res = go(&r, Some(in_article_page(A)), &Prior::default()).await;
    assert!(matches!(res, LadderResult::Delivered { .. }), "{res:?}");
    assert_eq!(r.fake.downloads()[0].2, judged_as(32), "the only video, no length on the page: longer than an ad");
    assert_eq!(*seen.lock().unwrap(), [Some("auto_delivering".to_string())]);
    assert_eq!(attempt_outcome(&db, job_id).as_deref(), Some("auto_delivered"));
    let player: Option<String> = rusqlite::Connection::open(&db).unwrap().query_row("SELECT auto_player_host FROM queue WHERE id = ?", [job_id], |x| x.get(0)).unwrap();
    assert_eq!(player, None, "«Λάθος βίντεο» would reject a player that gave nothing");
    let ev = events(&r);
    assert!(ev.iter().any(|m| m.starts_with("Παραδόθηκε χωρίς έγκριση: τα στοιχεία της σελίδας συμφωνούν")), "{ev:?}");
    assert!(!ev.iter().any(|m| m.contains("έμπιστη συνταγή")), "{ev:?}");
    assert_eq!(site_counts(&r, id).0, 0, "a delivery is no approval");
}

/// The page's own length, when it is told, is the better proof.
#[tokio::test]
async fn a_repaired_video_of_the_page_s_own_length_may_be_short() {
    let (r, _) = trusted_rig(0, 5);
    let mut snap = in_article_page(A);
    snap.ld_json.push(r#"{"@type":"VideoObject","duration":"PT12S"}"#.into());
    r.fake.probe.lock().unwrap().insert(A.into(), Ok(info(12.0)));
    r.fake.script.lock().unwrap().push_back(Ok(RunOutcome::Delivered));
    let res = go(&r, Some(snap), &Prior::default()).await;
    assert!(matches!(res, LadderResult::Delivered { .. }), "{res:?}");
    assert_eq!(r.fake.downloads()[0].2, judged_as(5));
}

/// KEY: every doubt is held, with its reason, and never marked as delivering.
#[tokio::test]
async fn a_doubt_about_a_repaired_video_holds_it() {
    type Change = fn(&mut Rig, i64, &mut PageSnapshot, &mut Prior);
    let cases: [(&str, Change, &str); 14] = [
        ("another candidate that refused us", another_refused, "recipe"),
        ("an address the normal path had tried", another_tried, "recipe"),
        ("a search cut by its budget", cut_short, "recipe"),
        ("a recipe with no budget left for its page load", no_live_load, "recipe"),
        ("a video queued as a sibling", |r, _, _, _| queue_sibling(r, A), "recipe"),
        ("switched off", |r, _, _, _| r.ctx.cfg.auto_approve = false, "recipe"),
        ("no automatic delivery", |r, _, _, _| r.ctx.cfg.auto_deliver_after_approvals = 0, "recipe"),
        ("not in the article", |_, _, s, _| s.players.clear(), "recipe"),
        ("an advertisement on the page", |_, _, s, _| s.ad_media.push("https://ads.example/spot.mp4".into()), "recipe"),
        ("no longer than one", |r, _, _, _| drop(r.fake.probe.lock().unwrap().insert(A.into(), Ok(info(30.0)))), "recipe"),
        ("a second verified video", |_, _, s, _| s.ld_json.push(format!(r#"{{"@type":"VideoObject","contentUrl":"{C}"}}"#)), "recipe"),
        (
            "another candidate nobody could look at",
            |r, _, s, _| {
                s.ld_json.push(format!(r#"{{"@type":"VideoObject","contentUrl":"{C}"}}"#));
                r.fake.probe.lock().unwrap().insert(C.into(), Err("HTTP Error 429: Too Many Requests".into()));
            },
            "recipe",
        ),
        (
            "a recipe the model wrote",
            |r, id, _, _| {
                rusqlite::Connection::open(r._dir.0.join("omni.db")).unwrap().execute("UPDATE recipes SET origin = 'llm' WHERE id = ?", [id]).unwrap();
            },
            "llm",
        ),
        (
            "MCR refused a video of the job",
            |r, _, _, _| {
                rusqlite::Connection::open(r._dir.0.join("omni.db")).unwrap().execute("UPDATE queue SET auto_player_wrong = 1", []).unwrap();
            },
            "wrong_before",
        ),
    ];
    for (name, change, why) in cases {
        let (mut r, id) = trusted_rig(0, 5);
        let mut snap = in_article_page(A);
        let mut prior = Prior::default();
        change(&mut r, id, &mut snap, &mut prior);
        will_hold(&r);
        let res = go(&r, Some(snap), &prior).await;
        assert!(matches!(res, LadderResult::Held { .. }), "{name}: {res:?}");
        assert_eq!(r.fake.downloads()[0].2, hold_mode(), "{name}");
        assert_eq!(why_held(&r).as_deref(), Some(why), "{name}");
        assert_eq!(attempt_outcome(&r._dir.0.join("omni.db"), r.job.id).as_deref(), Some("held"), "{name}");
    }
}

/// A second video on the page, at `C`.
fn beside(s: &mut PageSnapshot) {
    s.ld_json.push(format!(r#"{{"@type":"VideoObject","contentUrl":"{C}"}}"#));
}

fn another_refused(r: &mut Rig, _: i64, s: &mut PageSnapshot, _: &mut Prior) {
    beside(s);
    r.fake.probe.lock().unwrap().insert(C.into(), Err("Server returned 403 Forbidden (access denied)".into()));
}

fn another_tried(_: &mut Rig, _: i64, s: &mut PageSnapshot, p: &mut Prior) {
    beside(s);
    p.tried.push(Tried { url: C.into(), referer: Some(PAGE.into()) });
}

/// The video verified just after the deadline.
fn cut_short(r: &mut Rig, _: i64, _: &mut PageSnapshot, _: &mut Prior) {
    r.ctx.cfg.budget = Duration::from_secs(4);
    *r.fake.probe_blocks.lock().unwrap() = Duration::from_millis(4100);
}

fn no_live_load(r: &mut Rig, _: i64, _: &mut PageSnapshot, _: &mut Prior) {
    r.ctx.cfg.budget = Duration::from_secs(40);
    add_live_recipe(r, "site", "#load", "a[.]m3u8");
}

/// `url` has a job of its own already, found in the same article.
fn queue_sibling(r: &Rig, url: &str) {
    let mut new = NewJob::new(url, "1B_ANNA_TEST", "ANNA");
    new.parent_job_id = Some(r.job.id);
    r.repo.enqueue(&new, omni_core::repository::DEFAULT_DEDUP_WINDOW_HOURS).unwrap();
}

/// KEY: what was not looked at says nothing against a video of the page's own length; a video
/// queued as a sibling is held even so, and even when its recipe is trusted: it would air twice.
#[tokio::test]
async fn only_a_queued_sibling_holds_a_video_of_the_pages_own_length() {
    for change in [another_refused, another_tried, cut_short, no_live_load] {
        let (mut r, id) = trusted_rig(0, 5);
        let (mut snap, mut prior) = (in_article_page(A), Prior::default());
        snap.ld_json.push(r#"{"@type":"VideoObject","duration":"PT2M"}"#.into());
        change(&mut r, id, &mut snap, &mut prior);
        r.fake.script.lock().unwrap().push_back(Ok(RunOutcome::Delivered));
        let res = go(&r, Some(snap), &prior).await;
        assert!(matches!(res, LadderResult::Delivered { .. }), "{res:?}");
        assert_eq!(r.fake.downloads()[0].2, judged_as(5));
    }
    for approvals in [0, 5] {
        let (r, _) = trusted_rig(approvals, 5);
        // Queued with another signature.
        queue_sibling(&r, &format!("{A}?token=0a1b2c3d4e5f"));
        let mut snap = in_article_page(A);
        snap.ld_json.push(r#"{"@type":"VideoObject","duration":"PT2M"}"#.into());
        will_hold(&r);
        let res = go(&r, Some(snap), &Prior::default()).await;
        assert!(matches!(res, LadderResult::Held { .. }), "{approvals} approvals: {res:?}");
        assert_eq!((r.fake.downloads()[0].2, why_held(&r).as_deref()), (hold_mode(), Some("recipe")), "{approvals} approvals");
    }
}

/// The other side of the doubts: a candidate refused for what it is was looked at, the job's own
/// link is no other video, and a sibling's other video is none of this one.
#[tokio::test]
async fn a_candidate_that_was_looked_at_is_no_doubt() {
    type Change = fn(&mut Rig, &mut PageSnapshot, &mut Prior);
    let cases: [(&str, Change); 3] = [
        ("too short", |r, s, _| {
            beside(s);
            r.fake.probe.lock().unwrap().insert(C.into(), Ok(info(3.0)));
        }),
        ("the job's own link", |_, s, p| {
            s.ld_json.push(format!(r#"{{"@type":"VideoObject","contentUrl":"{PAGE}"}}"#));
            p.tried.push(Tried { url: PAGE.into(), referer: Some(PAGE.into()) });
        }),
        ("a sibling with another video", |r, _, _| queue_sibling(r, B)),
    ];
    for (name, change) in cases {
        let (mut r, _) = trusted_rig(0, 5);
        let (mut snap, mut prior) = (in_article_page(A), Prior::default());
        change(&mut r, &mut snap, &mut prior);
        r.fake.script.lock().unwrap().push_back(Ok(RunOutcome::Delivered));
        let res = go(&r, Some(snap), &prior).await;
        assert!(matches!(res, LadderResult::Delivered { .. }), "{name}: {res:?}");
        assert_eq!(r.fake.downloads()[0].2, judged_as(32), "{name}");
    }
}

/// KEY: the engine held a judged video for its sound: the attempt no longer says that a delivery
/// is under way, the engine's reason stays, and MCR's rejection then teaches the recipe.
#[tokio::test]
async fn a_judged_video_the_engine_held_loses_its_marker() {
    let (r, _) = trusted_rig(0, 5);
    let (repo, id, db) = (r.repo.clone(), r.job.id, r._dir.0.join("omni.db"));
    *r.fake.at_download.lock().unwrap() = Some(Box::new(move || {
        assert!(repo.hold_output(id, OWNER, "temp/held/x/clip.mxf", 10, "ab", Some(9.0), Utc::now()).unwrap());
        assert!(repo.set_held_why(id, OWNER, "no_sound").unwrap());
        // The run's own end is not written: only the cleared marker can say `held` later.
        rusqlite::Connection::open(&db).unwrap().execute_batch("CREATE TRIGGER no_end BEFORE UPDATE OF finished_at ON repair_attempts BEGIN SELECT RAISE(ABORT, 'refused'); END;").unwrap();
    }));
    r.fake.script.lock().unwrap().push_back(Ok(RunOutcome::Held));
    let res = go(&r, Some(in_article_page(A)), &Prior::default()).await;
    assert!(matches!(res, LadderResult::Held { .. }), "{res:?}");
    assert_eq!(r.fake.downloads()[0].2, judged_as(32));
    assert_eq!(why_held(&r).as_deref(), Some("no_sound"));
    assert_ne!(attempt_outcome(&r._dir.0.join("omni.db"), r.job.id).as_deref(), Some("auto_delivering"));
    assert!(!events(&r).iter().any(|m| m.contains("χωρίς έγκριση")));
}

/// A retry of a job whose judged run failed is judged again: with nothing changed as before, and
/// with a rejection of the recipe since, held.
#[tokio::test]
async fn a_retry_after_a_failed_judged_run_is_judged_again() {
    let (r, id) = trusted_rig(0, 5);
    r.fake.script.lock().unwrap().push_back(Err(ErrorCode::PipelineFailed));
    let res = go(&r, Some(in_article_page(A)), &Prior::default()).await;
    assert!(matches!(res, LadderResult::NothingVerified), "{res:?}");
    let db = r._dir.0.join("omni.db");
    assert_ne!(attempt_outcome(&db, r.job.id).as_deref(), Some("auto_delivering"));
    // Rejected on the site in a way that leaves the recipe in use there.
    r.repo.recipe_event(id, DOMAIN, Event::AutoDelivered, Utc::now()).unwrap();
    let n = rusqlite::Connection::open(&db).unwrap().execute("UPDATE recipe_sites SET rejections = 1 WHERE recipe_id = ?", [id]).unwrap();
    assert_eq!(n, 1);
    will_hold(&r);
    let res = go(&r, Some(in_article_page(A)), &Prior::default()).await;
    assert!(matches!(res, LadderResult::Held { .. }), "{res:?}");
    let modes: Vec<DeliveryMode> = r.fake.downloads().into_iter().map(|d| d.2).collect();
    assert_eq!(modes, [judged_as(32), hold_mode()]);
}

/// KEY: a crash after the rename of a judged delivery (the run's future is dropped inside the
/// pipeline): recovery completes the job and it is an automatic delivery, with «Λάθος βίντεο».
#[tokio::test]
async fn a_crash_after_the_rename_of_a_judged_delivery_is_an_automatic_delivery() {
    let (r, _) = trusted_rig(0, 5);
    let (repo, id) = (r.repo.clone(), r.job.id);
    *r.fake.at_download.lock().unwrap() = Some(Box::new(move || {
        assert!(repo.set_stage(id, OWNER, omni_core::models::JobStage::Archive).unwrap());
        panic!("the daemon died here");
    }));
    let ctx = RepairCtx { repo: r.repo.clone(), cfg: r.ctx.cfg.clone(), env: r.fake.clone() };
    let job = r.job.clone();
    let died = tokio::spawn(async move { run(&ctx, &job, OWNER, PAGE, Some(in_article_page(A)), &Prior::default(), &CancellationToken::new()).await }).await;
    assert!(died.unwrap_err().is_panic());
    let db = r._dir.0.join("omni.db");
    assert_eq!(attempt_outcome(&db, id).as_deref(), Some("auto_delivering"));
    rusqlite::Connection::open(&db).unwrap().execute("UPDATE queue SET lease_owner = 'host:1:0' WHERE id = ?", [id]).unwrap();
    assert_eq!(r.repo.recover_on_startup("host").unwrap(), 0, "it is finished, not requeued");
    assert_eq!(r.repo.get_job(id).unwrap().unwrap().status, JobStatus::Completed);
    assert_eq!(attempt_outcome(&db, id).as_deref(), Some("auto_delivered"));
    assert_eq!(r.repo.wrong_video_after_auto_delivery(id, "desk", Utc::now()).unwrap(), omni_core::repository::WrongVideoOutcome::Recorded);
}
