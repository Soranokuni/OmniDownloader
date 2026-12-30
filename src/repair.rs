//! The repair ladder: recipes (plan P10.11a-c), then a model that only points (P10.12).
//!
//! Runs only after a web job's normal path has finished in failure AND the
//! page showed a video that was not resolved (`VIDEO_UNRESOLVED`). It tries
//! the learned and shipped recipes on the page the browser saw, checks every
//! candidate with the repair gate, and then, by `repair.mode`, either only
//! records what it would have used (shadow) or downloads the best verified
//! candidate through the unchanged pipeline in `DeliveryMode::Hold`, so MCR
//! approves it before anything reaches the watchfolder (`DeliveryMode::Deliver`
//! only for a recipe MCR has approved enough times on the site, P10.16a; `Judged` when
//! the evidence stands in for those approvals, P28.2). Never creates a
//! job, never sets a status (the worker does), writes nothing once the lease
//! is gone, and spends a bounded time (`repair.budget_secs`) before the download.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::Result;
use async_trait::async_trait;
use chrono::Utc;
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};

use omni_broadcast::auto_decision::{judge_repaired, Decision, RepairEvidence, Why};
use omni_broadcast::downloader::{Downloader, LinkInfo};
use omni_broadcast::errors::ErrorCode;
use omni_broadcast::card::{self, ImageEvidence, ImageSource};
use omni_broadcast::repair::JobKind;
use omni_broadcast::clip_gate::ClipWait;
use omni_broadcast::pipeline::{BroadcastEngine, DeliveryMode, LeaseLost, RunOutcome};
use omni_broadcast::repair_gate::{self, Candidate, GateFacts, Prober, Resolver, ToolProber, Verified};
use omni_browser::recipe::{self, Fetcher, LiveAction, Recipe, RecipeOutcome};
use omni_browser::repair_llm::{self, Assessment, Reason, RoundNote};
use omni_browser::sniffer::{classify_live_run, LiveRun};
use omni_browser::{HttpFetcher, PageSnapshot, StreamSniffer};
use omni_core::config::RepairMode;
use omni_core::models::{Job, JobStage};
use omni_core::recipe_score::{Event, InsertOutcome, NewRecipe, Origin, RankedRecipe, ScopeKind, SiteState};
use omni_email::llm::{LlmClient, Usage};
use omni_core::repository::{AttemptEnd, RepairAttempt, Repository};

/// One recipe may not use more than this of the budget.
const RECIPE_SLICE: Duration = Duration::from_secs(10);
/// The page look the ladder may ask for when the sniff left no page text.
const DIAGNOSE_SECS: u64 = 30;
/// Safety net around steps a-d: they end at the deadline by themselves.
const GRACE: Duration = Duration::from_secs(2);
/// A live page load (P10.11c) starts only with at least this much budget left.
const LIVE_MIN_LEFT: Duration = Duration::from_secs(30);
/// The most one live page load may take.
const LIVE_SECS: u64 = 40;
/// Budget the gate keeps for itself: a live load never takes it.
const GATE_RESERVE: Duration = Duration::from_secs(20);
/// Time past a live run's own seconds that its browser launch may take.
const LIVE_LAUNCH_ALLOWANCE: Duration = Duration::from_secs(5);
/// Largest `candidates_json` of one attempt.
const CANDIDATES_JSON_MAX: usize = 32 * 1024;
/// Downloads tried for one job, however many candidates verified.
const MAX_DOWNLOADS: usize = 2;
/// The time allowed to resolve a host just before the download.
const CONNECT_CHECK: Duration = Duration::from_secs(5);
/// The model rung starts a round only with the gate's reserve and this much more left.
const LLM_MIN_ROUND: Duration = Duration::from_secs(15);
/// Rounds one ladder run may ask the model.
const LLM_MAX_ROUNDS: usize = 3;
/// The same page bundle is not sent again within this time.
const LLM_RESEND_HOURS: i64 = 24;
/// After this many misses on a site within 24 h the model rung closes for it for 24 h.
const LLM_BREAKER_MISSES: u32 = 3;

/// What `run_job` does with the ladder's answer.
#[derive(Debug, PartialEq, Eq)]
pub enum Disposition {
    /// A verified video is held: park the job for MCR, no site-health record.
    Held,
    /// A trusted recipe's video was delivered without approval: complete the job.
    Delivered,
    /// A trusted recipe's video is made and verified but the watchfolder did not
    /// answer (P11.2a): the job waits for it, with its automatic-delivery marker.
    Parked,
    /// The video found is long and the desk must choose (P23.3): park the job.
    ClipWait(ClipWait),
    /// The job is no longer ours: write nothing more.
    Lost,
    /// End the job (REQUIRES_REVIEW) with this code and message instead of the one it had.
    Finish { code: ErrorCode, message: String },
    /// The job ends as it would have, and its message gains this (the model's reason, in Greek).
    Annotate(String),
    /// The job ends exactly as it would have without the ladder.
    Unchanged,
}

/// The ladder's answer in `mode` as what the worker does. Only Hold changes how a
/// job ends; shadow never does, not even for a spent budget.
pub fn disposition(result: &LadderResult, mode: RepairMode, budget: Duration) -> Disposition {
    match result {
        LadderResult::Held { .. } => Disposition::Held,
        LadderResult::Delivered { .. } => Disposition::Delivered,
        LadderResult::Parked { .. } => Disposition::Parked,
        LadderResult::ClipWait(wait) => Disposition::ClipWait(wait.clone()),
        LadderResult::Lost => Disposition::Lost,
        LadderResult::Exhausted if mode == RepairMode::Hold => Disposition::Finish {
            code: ErrorCode::RepairExhausted,
            message: format!("Η αυτόματη επισκευή δεν ολοκληρώθηκε μέσα σε {} δευτερόλεπτα", budget.as_secs()),
        },
        LadderResult::Unresolvable { reason } if mode == RepairMode::Hold => Disposition::Annotate(reason.greek().to_string()),
        LadderResult::Exhausted
        | LadderResult::ShadowFound { .. }
        | LadderResult::NothingVerified
        | LadderResult::Unresolvable { .. } => Disposition::Unchanged,
    }
}

/// `message` with the model's reason added (what MCR reads on the card).
pub fn annotate(message: &str, reason_el: &str) -> String {
    if message.trim().is_empty() {
        format!("Η αυτόματη επισκευή: {reason_el}")
    } else {
        format!("{message} (Η αυτόματη επισκευή: {reason_el})")
    }
}

/// The code site health counts a finished job under: a repair that ran out of
/// time was an unresolved video.
pub fn site_code(code: ErrorCode) -> ErrorCode {
    if code == ErrorCode::RepairExhausted {
        ErrorCode::VideoUnresolved
    } else {
        code
    }
}

/// What the ladder settled on.
#[derive(Debug)]
pub enum LadderResult {
    /// The best verified video was downloaded, checked and is held for MCR.
    Held { recipe_hash: String },
    /// A recipe MCR trusts on this site found it, or the evidence was good (P28.2): the video is
    /// in the watchfolder, unapproved (P10.16a).
    Delivered { recipe_hash: String },
    /// As `Delivered`, but the watchfolder did not answer: the made and verified
    /// video waits for it (P11.2a), and the attempt stays `auto_delivering`.
    Parked { recipe_hash: String },
    /// The best verified video is long: nothing was made, the desk must choose (P23.3).
    ClipWait(ClipWait),
    /// Shadow mode: this is what would have been used. Nothing was downloaded.
    ShadowFound { verified: Vec<Verified> },
    /// No candidate passed the gate, or the downloads of those that did failed.
    NothingVerified,
    /// The time budget ran out before anything verified.
    Exhausted,
    /// The job is no longer this worker's (cancelled, lease gone). Write nothing.
    Lost,
    /// The model said the page has nothing to resolve (DRM, login, a click, no media data)
    /// and nothing else verified.
    Unresolvable { reason: Reason },
}

/// Addresses the normal path already tried, and videos MCR already rejected.
#[derive(Debug, Clone, Default)]
pub struct Prior {
    /// A candidate equal to one of these is dropped, unless its referer differs.
    pub tried: Vec<Tried>,
    /// Addresses of videos MCR rejected for this job: never offered again.
    pub rejected_by_mcr: Vec<String>,
    /// `urlnorm::skip_pattern`s MCR called a wrong video on this site (30 days):
    /// a candidate with one is dropped before the gate, with no recipe event.
    pub skips: Vec<String>,
}

impl Prior {
    /// MCR called this address a wrong video on this site.
    fn skipped(&self, url: &str) -> bool {
        omni_core::urlnorm::skip_pattern(url).is_some_and(|p| self.skips.contains(&p))
    }
}

#[derive(Debug, Clone)]
pub struct Tried {
    pub url: String,
    pub referer: Option<String>,
}

#[derive(Debug, Clone)]
pub struct RepairCfg {
    /// The mode at start-up; a run reads `live` instead, through [`RepairCtx::current`].
    pub mode: RepairMode,
    /// The mode the admin panel can switch without a restart (P11.9); `None` in tests that fix one.
    pub live: Option<omni_core::config::LiveRepairMode>,
    pub budget: Duration,
    pub hold_hours: i64,
    pub held_max_bytes: u64,
    /// MCR approvals of a recipe on a site after which its video skips the hold (0 = never).
    pub auto_deliver_after_approvals: i64,
    /// Good evidence takes the place of those approvals, and of an unknown player's (P28.2).
    pub auto_approve: bool,
    pub llm: LlmCfg,
    /// Networks the job path may request although they are internal (`security.egress_allow_networks`, P2.12).
    pub egress_allow: omni_core::net::CidrSet,
}

/// The model rung's settings (`repair.llm_*`). Off unless enabled AND a model is named.
#[derive(Debug, Clone)]
pub struct LlmCfg {
    pub enabled: bool,
    pub model: Option<String>,
    /// One model call may take this long.
    pub timeout: Duration,
    pub max_calls_per_day: u32,
}

impl Default for LlmCfg {
    fn default() -> Self {
        Self { enabled: false, model: None, timeout: Duration::from_secs(60), max_calls_per_day: 15 }
    }
}

impl LlmCfg {
    /// The rung runs only with both set; it never falls back to the mail model.
    pub fn active(&self) -> bool {
        self.enabled && self.model.as_deref().is_some_and(|m| !m.trim().is_empty())
    }
}

/// The model the repair rung asks. It returns the JSON answer and the tokens used.
#[async_trait]
pub trait RepairModel: Send + Sync {
    async fn ask(&self, system: &str, user: &str, schema: &serde_json::Value) -> Result<(serde_json::Value, Usage)>;
}

/// The real model: the OpenAI-compatible client of the mail assist (same endpoint, key and
/// auth) with the repair model name, and the contact-detail redaction the assist applies to
/// an online provider.
pub struct LlmModel {
    client: LlmClient,
    max_tokens: u32,
    redact: bool,
}

impl LlmModel {
    pub fn new(client: LlmClient, max_tokens: u32) -> Self {
        let redact = client.is_online();
        Self { client, max_tokens, redact }
    }

    /// Test only: force the redaction on or off whatever the endpoint is.
    #[cfg(test)]
    fn with_redaction(mut self, on: bool) -> Self {
        self.redact = on;
        self
    }
}

#[async_trait]
impl RepairModel for LlmModel {
    async fn ask(&self, system: &str, user: &str, schema: &serde_json::Value) -> Result<(serde_json::Value, Usage)> {
        // Page text may hold an address or a phone number: online, they stay home.
        if self.redact {
            let clean = omni_email::assist::redact_contacts(user);
            self.client.chat_json_usage(system, &clean, schema, self.max_tokens).await
        } else {
            self.client.chat_json_usage(system, user, schema, self.max_tokens).await
        }
    }
}

/// Run `work` to its own end even when the caller stops waiting (the ladder
/// budget, a cancel). A dropped browser run would leave Chrome to chromiumoxide
/// kill-on-drop with its profile removed under it; left to finish, the run
/// stops at its own budget and closes the browser and removes the profile itself.
async fn detached<T: Send + 'static>(work: impl std::future::Future<Output = T> + Send + 'static) -> Option<T> {
    tokio::spawn(work).await.ok()
}

/// What the ladder needs from the outside world; the real one is [`RealEnv`].
#[async_trait]
pub trait Env: Send + Sync {
    /// One diagnostic look at the page; `Some` only when the run was complete.
    async fn diagnose(&self, url: &str, secs: u64) -> Option<PageSnapshot>;
    /// One live page load that performs a recipe's actions (P10.11c): the page
    /// afterwards, what the run can say about the recipe, and what each action
    /// did. `None` when no live load ran (the browser did not start). The
    /// default sees nothing.
    async fn live_snapshot(&self, _url: &str, _actions: &[LiveAction], _secs: u64) -> Option<(PageSnapshot, LiveRun, Vec<String>)> {
        None
    }
    /// Test only: the longest live run, and how long past it the ladder waits.
    fn live_limits(&self) -> (u64, Duration) {
        (LIVE_SECS, LIVE_LAUNCH_ALLOWANCE)
    }
    /// The model of the LLM rung (P10.12); `None`: there is none.
    fn model(&self) -> Option<&dyn RepairModel> {
        None
    }
    fn fetcher(&self) -> &dyn Fetcher;
    /// The gate's prober for a ladder that is not a job's (the admin's Test
    /// URL, the nightly self-heal): a platform cooling down after a rate limit
    /// is reported at once (P11.4).
    fn prober(&self) -> &dyn Prober;
    /// The gate's prober for a ladder that runs inside a job: it waits out a
    /// cool-down like the job's own runs, within the gate's deadline. The
    /// default is [`Self::prober`].
    fn job_prober(&self) -> &dyn Prober {
        self.prober()
    }
    fn resolver(&self) -> &dyn Resolver;
    fn is_ad(&self, url: &str) -> bool;
    /// Test only: accept a loopback answer from the resolver.
    fn allow_loopback(&self) -> bool {
        false
    }
    /// Just before a download: does `host` still resolve to public addresses only?
    async fn host_is_public(&self, host: &str, port: u16) -> bool;
    /// What the approval card's picture comparison needs (P10.11b): ffmpeg and
    /// a source of article pictures. `None`: the card gets no picture.
    fn card_tools(&self) -> Option<(std::path::PathBuf, &dyn ImageSource)> {
        None
    }
    /// The time the card step may take (not part of the repair budget).
    fn card_cap(&self) -> Duration {
        card::CARD_CAP
    }
    /// The video the site's own API names for a page (`pages::resolve`, as the real job asks first).
    /// The default has none.
    async fn site_api(&self, _url: &str) -> std::result::Result<Option<String>, String> {
        Ok(None)
    }
    /// An article's headline and the videos its text embeds, from the site's public WordPress interface
    /// (P23.5). The default asks nothing.
    async fn article_videos(&self, _url: &str) -> Result<Option<omni_browser::wordpress::Article>> {
        Ok(None)
    }
    /// What the page of a Facebook post says of its album (P25.3). The default cannot read it.
    async fn facebook_post(&self, _url: &str) -> omni_browser::facebook::PostRead {
        omni_browser::facebook::PostRead::Unknown
    }
    /// What yt-dlp says about a link without downloading it (Test URL, P10.15b).
    /// The default has no yt-dlp.
    async fn ytdl_probe(&self, _url: &str, _timeout: Duration) -> std::result::Result<LinkInfo, String> {
        Err("yt-dlp is not available here".to_string())
    }
    /// Where a job's page title comes from, for its name (P21.4b). The default
    /// knows no title.
    fn titles(&self) -> omni_email::link_titles::TitleSource {
        omni_email::link_titles::TitleSource::Fixed(Default::default())
    }
    /// Where a job's link is asked for its title beside the run (P23.2), only
    /// for the desk to read. The default asks nothing.
    fn source_titles(&self) -> Option<omni_email::link_titles::TitleSource> {
        None
    }
    /// yt-dlp's page scan (`--flat-playlist -J`), whose `generic_only` says the browser would choose
    /// the video (P3.15). The default has no yt-dlp: nothing is generic only.
    async fn page_scan(&self, _url: &str, _timeout: Duration) -> omni_broadcast::downloader::PageScan {
        omni_broadcast::downloader::PageScan::default()
    }
    /// Where a page's address ends up after redirects (P3.15); `None` when that cannot be told.
    /// The default cannot.
    async fn final_url(&self, _url: &str) -> Option<String> {
        None
    }
    /// One sniff of a page for its streams (Test URL, P10.15b); read-only. The default sees nothing.
    async fn sniff(&self, _url: &str, _secs: u64) -> SniffSeen {
        SniffSeen::default()
    }
    /// The unchanged pipeline, for one verified address.
    async fn download(
        &self,
        job: Job,
        owner: &str,
        referer: Option<String>,
        cancel: &CancellationToken,
        mode: DeliveryMode,
    ) -> Result<RunOutcome>;
}

/// What one sniff saw: the best stream and how many there were (or why none), and the page.
#[derive(Debug, Clone, Default)]
pub struct SniffSeen {
    pub stream: Option<String>,
    pub streams: usize,
    /// Every stream the browser saw, `stream` among them (P3.16: the Test URL leaves out the site's furniture).
    pub all: Vec<String>,
    /// Which of `all` the page placed outside the article (a rail, a header, a contextual list).
    pub held: Vec<String>,
    /// Held videos the Test URL's screen left out because furniture took the article's own (yt-dlp's pick may not take them).
    pub refused: Vec<String>,
    pub error: Option<String>,
    pub snapshot: Option<PageSnapshot>,
}

/// Everything a worker needs to run the ladder.
pub struct RepairCtx {
    pub repo: Repository,
    pub cfg: RepairCfg,
    pub env: Arc<dyn Env>,
}

impl RepairCtx {
    /// This context with the mode the panel set last (P11.9, `cfg.live`), for
    /// one run: a job, a night's self-heal or a test reads one mode from start
    /// to end, even when the admin switches to `hold` meanwhile.
    pub fn current(&self) -> RepairCtx {
        let mut cfg = self.cfg.clone();
        if let Some(live) = &cfg.live {
            cfg.mode = live.get();
        }
        RepairCtx { repo: self.repo.clone(), cfg, env: self.env.clone() }
    }
}

/// The real world: the headless browser, the network, the tools, the pipeline.
pub struct RealEnv {
    engine: Arc<BroadcastEngine>,
    fetcher: HttpFetcher,
    images: HttpImages,
    ffmpeg: std::path::PathBuf,
    ytdl: std::path::PathBuf,
    /// Not a job's: the Test URL and the nightly self-heal (P11.4).
    prober: ToolProber,
    /// A job's ladder: waits out a platform's cool-down.
    job_prober: ToolProber,
    resolver: repair_gate::SystemResolver,
    model: Option<LlmModel>,
    /// Ask a job's link for its title beside the run (P23.2): the daemon, not a test.
    source_titles: bool,
}

/// Article pictures over the same public-address rule as a recipe fetch, up to 2 MiB.
pub struct HttpImages(pub HttpFetcher);

#[async_trait]
impl ImageSource for HttpImages {
    async fn get_image(&self, url: &str, deadline: Instant) -> Result<Vec<u8>> {
        self.0.get_image_bytes(url, deadline).await
    }
}

impl RealEnv {
    pub fn new(
        engine: Arc<BroadcastEngine>,
        ffprobe: std::path::PathBuf,
        ytdl: std::path::PathBuf,
        ffmpeg: std::path::PathBuf,
    ) -> Self {
        // Every yt-dlp run of the ladder waits for its turn in the engine's pacer (P11.4),
        // and takes the live build when the engine's jobs do (P17.20c).
        let pacer = engine.pacer();
        let live = engine.ytdl_live_bin().map(std::path::Path::to_path_buf);
        Self {
            engine,
            fetcher: HttpFetcher::new(),
            images: HttpImages(HttpFetcher::new()),
            ytdl: ytdl.clone(),
            prober: ToolProber::new(ffprobe.clone(), Some(ytdl.clone()), Some(&ffmpeg), &pacer).resolving_live_in(live.as_deref()),
            job_prober: ToolProber::new(ffprobe, Some(ytdl), Some(&ffmpeg), &pacer).for_a_job().resolving_live_in(live.as_deref()),
            ffmpeg,
            resolver: repair_gate::SystemResolver,
            model: None,
            source_titles: false,
        }
    }

    /// Ask a job's link for its title beside the run (P23.2).
    pub fn with_source_titles(mut self) -> Self {
        self.source_titles = true;
        self
    }

    /// The model the LLM rung asks.
    pub fn with_model(mut self, model: LlmModel) -> Self {
        self.model = Some(model);
        self
    }

    /// A downloader for one probe or page scan of the ladder: the live yt-dlp
    /// when the engine's jobs take it (P17.20c).
    fn downloader(&self) -> Downloader {
        Downloader::new(&self.ytdl, Some(&self.ffmpeg), &self.engine.pacer()).resolving_live_in(self.engine.ytdl_live_bin())
    }
}

#[async_trait]
impl Env for RealEnv {
    async fn diagnose(&self, url: &str, secs: u64) -> Option<PageSnapshot> {
        let url = url.to_string();
        let (snap, diag) = detached(async move { StreamSniffer::diagnose(&url, secs).await }).await?;
        diag.complete.then_some(snap)
    }
    async fn live_snapshot(&self, url: &str, actions: &[LiveAction], secs: u64) -> Option<(PageSnapshot, LiveRun, Vec<String>)> {
        let (url, acts) = (url.to_string(), actions.to_vec());
        let (snap, diag) = detached(async move { StreamSniffer::diagnose_live(&url, secs, &acts).await }).await?;
        live_result(snap, &diag, actions)
    }
    fn model(&self) -> Option<&dyn RepairModel> {
        self.model.as_ref().map(|m| m as &dyn RepairModel)
    }
    fn fetcher(&self) -> &dyn Fetcher {
        &self.fetcher
    }
    fn prober(&self) -> &dyn Prober {
        &self.prober
    }
    fn job_prober(&self) -> &dyn Prober {
        &self.job_prober
    }
    fn resolver(&self) -> &dyn Resolver {
        &self.resolver
    }
    fn is_ad(&self, url: &str) -> bool {
        StreamSniffer::is_ad_or_tracking(url)
    }
    async fn host_is_public(&self, host: &str, port: u16) -> bool {
        omni_core::net::resolve_public(host, port, CONNECT_CHECK).await.is_ok()
    }
    fn card_tools(&self) -> Option<(std::path::PathBuf, &dyn ImageSource)> {
        Some((self.ffmpeg.clone(), &self.images))
    }
    async fn site_api(&self, url: &str) -> std::result::Result<Option<String>, String> {
        match tokio::time::timeout(Duration::from_secs(20), omni_browser::pages::resolve(url)).await {
            Ok(Ok(v)) => Ok(v),
            Ok(Err(e)) => Err(format!("{e:#}")),
            Err(_) => Err("the site's API did not answer in time".to_string()),
        }
    }
    async fn article_videos(&self, url: &str) -> Result<Option<omni_browser::wordpress::Article>> {
        omni_browser::wordpress::article_videos(url).await
    }
    async fn facebook_post(&self, url: &str) -> omni_browser::facebook::PostRead {
        omni_browser::facebook::read_post(url).await
    }
    async fn ytdl_probe(&self, url: &str, timeout: Duration) -> std::result::Result<LinkInfo, String> {
        self.downloader().probe_info(url, timeout).await
    }
    fn titles(&self) -> omni_email::link_titles::TitleSource {
        omni_email::link_titles::TitleSource::Web
    }
    fn source_titles(&self) -> Option<omni_email::link_titles::TitleSource> {
        self.source_titles.then_some(omni_email::link_titles::TitleSource::Web)
    }
    async fn page_scan(&self, url: &str, timeout: Duration) -> omni_broadcast::downloader::PageScan {
        self.downloader().page_videos(url, timeout).await
    }
    async fn final_url(&self, url: &str) -> Option<String> {
        final_page_url(url).await
    }
    async fn sniff(&self, url: &str, secs: u64) -> SniffSeen {
        let url = url.to_string();
        // The wait for a free browser is within `secs` (P17.18): the run never
        // outlasts the caller that stopped waiting by more than one budget.
        let Some(s) = detached(async move { StreamSniffer::extract_within(&url, secs).await }).await else {
            return SniffSeen { error: Some("the browser run ended abnormally".into()), ..Default::default() };
        };
        match s.media {
            Ok(m) => {
                let held = m.all_streams.iter().filter(|u| omni_browser::sniffer::is_demoted(&m.meta, u)).cloned().collect();
                SniffSeen { stream: Some(m.primary_stream), streams: m.all_streams.len(), all: m.all_streams, held, refused: Vec::new(), error: None, snapshot: Some(s.snapshot) }
            }
            Err(e) => SniffSeen { error: Some(format!("{e:#}").chars().take(200).collect()), snapshot: Some(s.snapshot), ..Default::default() },
        }
    }
    async fn download(
        &self,
        job: Job,
        owner: &str,
        referer: Option<String>,
        cancel: &CancellationToken,
        mode: DeliveryMode,
    ) -> Result<RunOutcome> {
        // The user agent the sniffer's browser used to find the address (P17.51).
        self.engine
            .process_job_mode(job, owner, referer.as_deref(), Some(omni_browser::browser::current_user_agent()), None, Some(cancel.clone()), mode)
            .await
    }
}

/// A finished live run as the ladder reads it. `None` when the browser never
/// started (no action has an outcome): no live load ran, so none is recorded.
fn live_result(snap: PageSnapshot, diag: &omni_browser::evidence::Diagnostic, actions: &[LiveAction]) -> Option<(PageSnapshot, LiveRun, Vec<String>)> {
    if diag.live_actions.is_empty() {
        return None;
    }
    Some((snap, classify_live_run(actions, diag), diag.live_actions.clone()))
}

/// Where a page's address ends up after its redirects (P3.15): one bounded request, the body
/// never read. `None` when it fails; the caller then does what it did before. Only host and
/// path are logged.
pub async fn final_page_url(url: &str) -> Option<String> {
    match final_page_landing(url).await {
        Landing::At(found) => Some(found),
        Landing::Internal(_) | Landing::Unknown => None,
    }
}

/// Where [`final_page_landing`] found a page's chain of redirects to end.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Landing {
    /// The final address.
    At(String),
    /// A hop was refused as a loopback, private or reserved address (its host).
    Internal(String),
    /// The lookup failed for any other reason.
    Unknown,
}

/// [`final_page_url`], telling a refused internal hop (P2.12) from a failed lookup.
pub async fn final_page_landing(url: &str) -> Landing {
    match omni_browser::HttpFetcher::new().final_url(url).await {
        Ok(found) => Landing::At(found),
        Err(e) => match e.downcast_ref::<omni_browser::http_fetcher::Refused>() {
            Some(refused) => Landing::Internal(refused.host.clone()),
            None => {
                tracing::debug!(page = %omni_core::cookies::host_and_path(url), "page address lookup failed: {e:#}");
                Landing::Unknown
            }
        },
    }
}


/// What kind of job this is, for [`omni_broadcast::repair::eligible`].
pub fn job_kind(job: &Job, url: &str) -> JobKind {
    kind_of(url, job.extraction_method.as_deref() == Some("locker"), job.parent_job_id.is_some())
}

/// [`job_kind`] from its facts: whether the job was marked a locker, and whether it is an article's sibling.
pub fn kind_of(url: &str, marked_locker: bool, sibling: bool) -> JobKind {
    if url.starts_with("attachment://") {
        return JobKind::Attachment;
    }
    // Any file-locker link, direct or not (P11.15a): the ladder is for article pages.
    if marked_locker || omni_core::locker::is_locker(url) {
        return JobKind::Locker;
    }
    if !(url.starts_with("http://") || url.starts_with("https://")) {
        return JobKind::Other;
    }
    if omni_broadcast::downloader::is_video_platform(url) {
        return JobKind::Platform;
    }
    if sibling {
        return JobKind::ArticleSibling;
    }
    JobKind::WebPage
}

impl Tried {
    /// Every address the normal path already used for this job: the link, the
    /// video the page scan named, and the streams the sniffer found.
    pub fn of(
        job: &Job,
        orig_url: &str,
        page_referer: Option<&str>,
        sniffed: &[String],
        sniff_referer: Option<&str>,
    ) -> Vec<Tried> {
        let mut tried = vec![Tried { url: orig_url.to_string(), referer: page_referer.map(str::to_string) }];
        if job.url != orig_url {
            tried.push(Tried { url: job.url.clone(), referer: page_referer.map(str::to_string) });
        }
        tried.extend(sniffed.iter().map(|u| Tried { url: u.clone(), referer: sniff_referer.map(str::to_string) }));
        tried
    }
}

/// Every address MCR rejected for this job in any earlier run (an expired or
/// approved hold is not among them). Never offered again. `None` when the
/// store cannot say: better no repair than a wrong video held again.
fn rejected_before(repo: &Repository, job: &Job) -> Option<Vec<String>> {
    match repo.rejected_held_urls(job.id) {
        Ok(v) => Some(v),
        Err(e) => {
            warn!("Job #{}: the repair history could not be read, no repair: {e:#}", job.id);
            None
        }
    }
}

/// The one place the worker asks for repair, after a web job's normal path
/// ended in failure with `code`. `None` (and nothing touched, nothing
/// recorded) unless the failure is an unresolved video on a web page, repair
/// is on, and MCR has not already rejected this video.
#[cfg(test)]
pub async fn after_failure(
    ctx: &RepairCtx,
    job: &Job,
    owner: &str,
    orig_url: &str,
    code: ErrorCode,
    snapshot: &Option<PageSnapshot>,
    tried: Vec<Tried>,
    cancel: &CancellationToken,
) -> Option<LadderResult> {
    after_failure_with(ctx, job, owner, orig_url, code, snapshot, tried, Vec::new(), cancel).await
}

/// [`after_failure`], also told which addresses the page showed that are the site's furniture
/// (P3.16): they are dropped from the candidates as MCR's rejected ones are, so no recipe holds the promo.
pub async fn after_failure_with(
    ctx: &RepairCtx,
    job: &Job,
    owner: &str,
    orig_url: &str,
    code: ErrorCode,
    snapshot: &Option<PageSnapshot>,
    tried: Vec<Tried>,
    furniture: Vec<String>,
    cancel: &CancellationToken,
) -> Option<LadderResult> {
    // The model breaker (P10.12) closes only the model rung, inside the ladder:
    // the recipe rung still runs for a site whose breaker is open.
    let site_breaker_open = false;
    // A video MCR rejected is dropped from the candidates inside the ladder
    // (the top candidate is not known before it runs).
    let already_rejected_same = false;
    if !omni_broadcast::repair::eligible(ctx.cfg.mode, code, job_kind(job, orig_url), site_breaker_open, already_rejected_same)
        || cancel.is_cancelled()
        || !crate::worker::still_ours(&ctx.repo, job.id, owner)
    {
        return None;
    }
    let mut rejected_by_mcr = rejected_before(&ctx.repo, job)?;
    rejected_by_mcr.extend(furniture);
    let prior = Prior { tried, rejected_by_mcr, skips: skips_of_site(&ctx.repo, job, orig_url)? };
    Some(run(ctx, job, owner, orig_url, snapshot.clone(), &prior, cancel).await)
}

/// The wrong-video patterns MCR set for this job's site. `None` when the store
/// cannot say: better no repair than a wrong video offered again.
fn skips_of_site(repo: &Repository, job: &Job, orig_url: &str) -> Option<Vec<String>> {
    let Some(domain) = omni_core::urlnorm::registrable_domain(orig_url) else { return Some(Vec::new()) };
    match repo.repair_skip_patterns(&domain, Utc::now()) {
        Ok(v) => Some(v),
        Err(e) => {
            warn!("Job #{}: the repair skip list could not be read, no repair: {e:#}", job.id);
            None
        }
    }
}

/// The job id of a self-heal probe (P10.14): there is no job, so no lease to lose.
const NO_JOB: i64 = 0;

fn lost(ctx: &RepairCtx, job_id: i64, owner: &str, cancel: &CancellationToken) -> bool {
    cancel.is_cancelled() || (job_id != NO_JOB && !crate::worker::still_ours(&ctx.repo, job_id, owner))
}

fn note(ctx: &RepairCtx, job_id: i64, level: &str, text: &str) {
    if let Err(e) = ctx.repo.record_event(job_id, level, Some(JobStage::Extract), text) {
        warn!("Job #{job_id}: could not note the repair step: {e:#}");
    }
}

fn host_of(url: &str) -> String {
    omni_core::net::parse_public_url(url).map(|(_, h)| h).unwrap_or_else(|_| "?".to_string())
}

fn mm_ss(secs: f64) -> String {
    let s = secs.max(0.0).round() as u64;
    format!("{:02}:{:02}", s / 60, s % 60)
}

fn hash8(hash: &str) -> &str {
    hash.get(..8).unwrap_or(hash)
}

/// The gate's view of the page: every observed host, plus `host:port` for each
/// network address with an explicit non-default port (the gate allows such a
/// port only when the page itself used that host and port).
fn gate_facts(snap: &PageSnapshot, domain: &str) -> GateFacts {
    let mut hosts = snap.observed_hosts();
    for n in &snap.network {
        if let Ok((url, _)) = omni_core::net::parse_public_url(&n.url) {
            if let (Some(port), Some(host)) = (url.port(), url.host_str()) {
                hosts.insert(format!("{}:{port}", host.to_ascii_lowercase().trim_end_matches('.')));
            }
        }
    }
    GateFacts {
        observed_hosts: hosts,
        page_domain: Some(domain.to_string()),
        ad_media: snap.ad_media.iter().cloned().collect(),
        expected_secs: omni_browser::evidence::expected_duration_secs(snap),
    }
}

/// The player block that contains this address, if any: its place in the
/// page and whether it sits in the article body.
fn player_for(snap: &PageSnapshot, url: &str) -> (Option<usize>, Option<bool>) {
    let tail = url.split_once(':').map(|(_, t)| t).unwrap_or(url);
    for block in &snap.players {
        let html = block.html.replace("\\/", "/").replace("&amp;", "&");
        if html.contains(url) || html.contains(tail) {
            return (Some(block.index), Some(block.in_article));
        }
    }
    (None, None)
}

/// The verified candidates in rank order, with every check, as stored on the attempt.
///
/// An entry a stored recipe produced also carries that recipe's `recipe_id` and
/// full `recipe_hash` (from `recipes`, address -> (id, hash)), so «Επόμενη
/// επιλογή» can name the recipe behind a later candidate (P10.13).
fn verified_json(list: &[Verified], recipes: &HashMap<String, (i64, String)>) -> String {
    let mut items: Vec<serde_json::Value> = list
        .iter()
        .map(|v| {
            let link = recipes.get(&v.candidate.url);
            serde_json::json!({
                "url": v.candidate.url,
                "referer": v.candidate.referer,
                "origin": v.candidate.origin,
                "recipe_id": link.map(|l| l.0),
                "recipe_hash": link.map(|l| l.1.as_str()),
                "duration_secs": v.duration_secs,
                "height": v.height,
                "score": v.score,
                "checks": v.checks.iter().map(|c| serde_json::json!({"name": c.name, "ok": c.ok, "detail": c.detail})).collect::<Vec<_>>(),
            })
        })
        .collect();
    loop {
        let text = serde_json::to_string(&items).unwrap_or_else(|_| "[]".to_string());
        if text.len() <= CANDIDATES_JSON_MAX || items.is_empty() {
            return text;
        }
        // Rank order is kept: the weakest entries go first.
        items.pop();
    }
}

fn equal_address(a: &str, b: &str) -> bool {
    omni_core::urlnorm::normalize(a) == omni_core::urlnorm::normalize(b)
}

/// What steps a-d found.
enum Phase {
    Lost,
    Exhausted,
    NoPage,
    Found {
        verified: Vec<Verified>,
        /// Address -> the first recipe (id, full hash) that produced it.
        recipes: HashMap<String, (i64, String)>,
        /// The budget cut the search short.
        cut: bool,
        /// The page the recipes ran on (the card picture comes from it).
        snap: Box<PageSnapshot>,
        /// A live page load ran: "recipes_live:" and what each action did.
        live: Option<String>,
        /// A live page load was tried (it may have failed): the one live load is spent.
        live_tried: bool,
        /// An ad server named a media file on a page that was looked at, the live one too.
        ad_media: bool,
        /// What the search met beside the verified ones was not all looked at (P28.2): one of
        /// those may be the story's video.
        unjudged: bool,
    },
}

/// One recipe that produced an address.
struct Ran {
    id: i64,
    url: String,
}

/// What the recipes have produced so far.
#[derive(Default)]
struct Acc {
    cands: Vec<Candidate>,
    by_url: HashMap<String, (i64, String)>,
    ran: Vec<Ran>,
    /// The budget cut the search short.
    cut: bool,
    /// An address the normal path had tried was left out, or a recipe gave no answer: what the
    /// gate sees may not be all the page has (P28.2).
    missed: bool,
}

/// Take one recipe's outcome on `page` (the passive page, or the one the live
/// load produced) into the candidates, or record its miss.
fn absorb(
    ctx: &RepairCtx,
    acc: &mut Acc,
    prior: &Prior,
    orig_url: &str,
    r: &RankedRecipe,
    page: &PageSnapshot,
    outcome: RecipeOutcome,
    domain: &str,
    deadline: Instant,
) {
    match outcome {
        RecipeOutcome::Media { url, referer } => {
            let url = omni_core::net::parse_public_url(&url).map(|(u, _)| u.to_string()).unwrap_or(url);
            // Not the recipe fault: MCR rejected this address before (the desk records
            // that itself), or called it a wrong video on this site: dropped before the gate.
            if prior.rejected_by_mcr.iter().any(|u| equal_address(u, &url)) || prior.skipped(&url) {
                return;
            }
            // Nor when the normal path tried it. Its video failed there, and may be the
            // story's; only the job's own link says nothing.
            if prior.tried.iter().any(|t| equal_address(&t.url, &url) && t.referer == referer) {
                acc.missed |= !equal_address(orig_url, &url);
                return;
            }
            acc.by_url.entry(url.clone()).or_insert_with(|| (r.id, r.hash.clone()));
            if !acc.cands.iter().any(|c| c.url == url && c.referer == referer) {
                let (position, in_article) = player_for(page, &url);
                acc.cands.push(Candidate {
                    url: url.clone(),
                    referer,
                    origin: format!("recipe:{}", hash8(&r.hash)),
                    position,
                    in_article,
                });
            }
            acc.ran.push(Ran { id: r.id, url });
        }
        // A live recipe is never passed here; nothing to learn from it.
        RecipeOutcome::NeedsLivePage => {}
        // Not the recipe's fault: another evaluation held the one permit, or time ran out.
        RecipeOutcome::Rejected(why) if why == "busy" => acc.missed = true,
        RecipeOutcome::Rejected(why) if why == "deadline exceeded" => {
            acc.missed = true;
            acc.cut = acc.cut || Instant::now() >= deadline;
        }
        RecipeOutcome::NoValue { .. } | RecipeOutcome::Rejected(_) => no_candidate(ctx, r.id, domain),
    }
}

fn no_candidate(ctx: &RepairCtx, id: i64, domain: &str) {
    if let Err(e) = ctx.repo.recipe_event(id, domain, Event::NoCandidate, Utc::now()) {
        warn!("recipe #{id}: could not record the miss on {domain}: {e:#}");
    }
}

/// After the gate: at most one miss per recipe, as the canary probe decides it.
/// A recipe misses only when every address it produced was looked at and
/// conclusively failed; one verified, unprobed or timed-out address says
/// nothing against it.
fn record_misses(ctx: &RepairCtx, ran: &[Ran], verified: &[Verified], rejected: &[repair_gate::Rejected], domain: &str) {
    let mut ids: Vec<i64> = Vec::new();
    for r in ran {
        if !ids.contains(&r.id) {
            ids.push(r.id);
        }
    }
    for id in ids {
        let mine: Vec<&String> = ran.iter().filter(|r| r.id == id).map(|r| &r.url).collect();
        let any_verified = mine.iter().any(|u| verified.iter().any(|v| &&v.candidate.url == u));
        if !any_verified && mine.iter().all(|u| rejected.iter().find(|x| &&x.candidate.url == u).is_some_and(|x| x.is_conclusive())) {
            no_candidate(ctx, id, domain);
        }
    }
}

/// Steps a-d: the page, the recipes, the gate.
async fn find_and_verify(
    ctx: &RepairCtx,
    job: &Job,
    owner: &str,
    orig_url: &str,
    domain: &str,
    snapshot: Option<PageSnapshot>,
    prior: &Prior,
    cancel: &CancellationToken,
    deadline: Instant,
) -> Phase {
    let env = &ctx.env;
    let tokio_deadline = tokio::time::Instant::from_std(deadline);

    // a. A page with its text. A sniff that found a stream which then
    // failed leaves none: look once more.
    let mut snap = snapshot;
    if snap.as_ref().is_none_or(|s| s.html.is_none()) {
        if lost(ctx, job.id, owner, cancel) {
            return Phase::Lost;
        }
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Phase::Exhausted;
        }
        let secs = left.as_secs().clamp(1, DIAGNOSE_SECS);
        let seen = tokio::select! {
            r = tokio::time::timeout_at(tokio_deadline, env.diagnose(orig_url, secs)) => r.ok().flatten(),
            _ = cancel.cancelled() => return Phase::Lost,
        };
        if seen.as_ref().is_some_and(|s| s.html.is_some()) {
            snap = seen;
        }
    }
    let Some(snap) = snap.filter(|s| s.html.is_some()) else {
        return if Instant::now() >= deadline { Phase::Exhausted } else { Phase::NoPage };
    };
    if lost(ctx, job.id, owner, cancel) {
        return Phase::Lost;
    }

    // b. Recipes, best first: this site's, the player family's, the shipped ones.
    let family = omni_browser::player_family(&snap);
    let ranked = match ctx.repo.recipes_for_site(domain, family, Utc::now()) {
        Ok(r) => r,
        Err(e) => {
            warn!("Job #{}: the recipe store could not be read: {e:#}", job.id);
            return Phase::NoPage;
        }
    };
    let mut acc = Acc::default();
    // Recipes that need a click or a wait: held back for the one live load.
    let mut live: Vec<(&RankedRecipe, Recipe)> = Vec::new();
    // One batch on one parse of the page (P17.36); nothing is recorded until
    // the batch is back and the lease is still ours.
    let snap = Arc::new(snap);
    if Instant::now() >= deadline {
        acc.cut = true;
    } else {
        let parsed: Vec<Option<Recipe>> = ranked.iter().map(|r| Recipe::from_json(&r.recipe_json).ok()).collect();
        let refs: Vec<&Recipe> = parsed.iter().flatten().collect();
        let runs = tokio::select! {
            o = recipe::run_many(&refs, Arc::clone(&snap), env.fetcher(), RECIPE_SLICE, deadline) => o,
            _ = cancel.cancelled() => return Phase::Lost,
        };
        if lost(ctx, job.id, owner, cancel) {
            return Phase::Lost;
        }
        let mut runs = runs.into_iter();
        for (r, p) in ranked.iter().zip(parsed) {
            let Some(p) = p else {
                no_candidate(ctx, r.id, domain);
                continue;
            };
            let Some(run) = runs.next() else { break };
            if run.outcome == RecipeOutcome::NeedsLivePage {
                live.push((r, p));
            } else if run.elapsed.is_none() {
                acc.cut = true;
            } else {
                absorb(ctx, &mut acc, prior, orig_url, r, &snap, run.outcome, domain, deadline);
            }
        }
    }

    // b2. Recipes with live actions: at most one live page load per ladder
    // run, and only with enough budget left for it. The first such recipe
    // (best first) sets the actions; every other with the same actions is read
    // from the same page, the rest wait for another run.
    let mut live_note: Option<String> = None;
    let mut live_facts: Option<GateFacts> = None;
    let mut live_tried = false;
    let mut live_read = 0;
    let left = deadline.saturating_duration_since(Instant::now());
    // The gate keeps its own share of the budget: the live load never takes it.
    if let (Some((first, _)), true) = (live.first(), left >= LIVE_MIN_LEFT + GATE_RESERVE) {
        if lost(ctx, job.id, owner, cancel) {
            return Phase::Lost;
        }
        let actions = Recipe::from_json(&first.recipe_json).map(|p| recipe::live_actions(&p)).unwrap_or_default();
        let key = recipe::action_key(&actions);
        let (cap_secs, allowance) = env.live_limits();
        let secs = (left - GATE_RESERVE).as_secs().min(cap_secs).max(1);
        live_tried = true;
        // The run ends itself at `secs` after its browser started; the launch is
        // outside that, so the wait is bounded here too, never by the ladder deadline.
        let wait_until = (Instant::now() + Duration::from_secs(secs) + allowance).min(deadline);
        let seen = tokio::select! {
            r = tokio::time::timeout_at(tokio::time::Instant::from_std(wait_until), env.live_snapshot(orig_url, &actions, secs)) => r.ok().flatten(),
            _ = cancel.cancelled() => return Phase::Lost,
        };
        if lost(ctx, job.id, owner, cancel) {
            return Phase::Lost;
        }
        match seen {
            None => {}
            Some((lsnap, run, outcomes)) => {
                live_note = Some(format!("recipes_live:{}", outcomes.join(",")));
                info!("Job #{}: repair live load on {}: {run:?}", job.id, domain);
                // Only a complete run can produce candidates. A missing click
                // target on an otherwise clean page is a conclusive miss for every
                // recipe with these actions; anything else says nothing about them.
                if run == LiveRun::Missing {
                    for (r, parsed) in &live {
                        if recipe::action_key(&recipe::live_actions(parsed)) == key {
                            no_candidate(ctx, r.id, domain);
                            live_read += 1;
                        }
                    }
                }
                if run == LiveRun::Complete {
                    live_facts = Some(gate_facts(&lsnap, domain));
                    for (r, parsed) in &live {
                        if recipe::action_key(&recipe::live_actions(parsed)) != key {
                            continue;
                        }
                        if lost(ctx, job.id, owner, cancel) {
                            return Phase::Lost;
                        }
                        if Instant::now() >= deadline {
                            acc.cut = true;
                            break;
                        }
                        let slice = (Instant::now() + RECIPE_SLICE).min(deadline);
                        let outcome = tokio::select! {
                            o = recipe::run_after_live(parsed, &lsnap, env.fetcher(), slice) => o,
                            _ = cancel.cancelled() => return Phase::Lost,
                        };
                        absorb(ctx, &mut acc, prior, orig_url, r, &lsnap, outcome, domain, deadline);
                        live_read += 1;
                    }
                }
            }
        }
    }
    // No budget for the one load, a load that failed, or other actions than its own.
    acc.missed |= live_read < live.len();
    let Acc { cands, by_url, ran, mut cut, missed } = acc;
    if cands.is_empty() {
        return Phase::Found { verified: Vec::new(), recipes: by_url, cut, snap: Box::new(Arc::unwrap_or_clone(snap)), live: live_note, live_tried, ad_media: false, unjudged: false };
    }
    if lost(ctx, job.id, owner, cancel) {
        return Phase::Lost;
    }

    // c. The gate, for every candidate.
    let mut facts = gate_facts(&snap, domain);
    if let Some(lf) = live_facts {
        // What the page requested after the live actions counts as observed.
        facts.observed_hosts.extend(lf.observed_hosts);
        facts.ad_media.extend(lf.ad_media);
    }
    let is_ad = |u: &str| env.is_ad(u);
    // A job's ladder waits out a platform's cool-down within the deadline (P11.4).
    let prober = if job.id != NO_JOB { env.job_prober() } else { env.prober() };
    let gate = async {
        if env.allow_loopback() {
            repair_gate::verify_allowing_loopback_for_tests(cands, &facts, &is_ad, prober, env.resolver(), deadline).await
        } else {
            repair_gate::verify(cands, &facts, &is_ad, prober, env.resolver(), deadline).await
        }
    };
    let (verified, rejected) = tokio::select! {
        r = gate => r,
        _ = cancel.cancelled() => return Phase::Lost,
    };
    if lost(ctx, job.id, owner, cancel) {
        return Phase::Lost;
    }
    // A recipe whose every address was looked at by the gate and failed has
    // "tried, no verified candidate". A candidate the gate never probed (a
    // better one was accepted first) or that ran out of time says nothing.
    if Instant::now() >= deadline {
        cut = true;
    }
    record_misses(ctx, &ran, &verified, &rejected, domain);
    let unjudged = cut || missed || rejected.iter().any(|r| !r.was_looked_at());
    Phase::Found { verified, recipes: by_url, cut, snap: Box::new(Arc::unwrap_or_clone(snap)), live: live_note, live_tried, ad_media: !facts.ad_media.is_empty(), unjudged }
}

/// Run the ladder once for a failed web job.
pub async fn run(
    ctx: &RepairCtx,
    job: &Job,
    owner: &str,
    orig_url: &str,
    snapshot: Option<PageSnapshot>,
    prior: &Prior,
    cancel: &CancellationToken,
) -> LadderResult {
    let started = Instant::now();
    let mode = match ctx.cfg.mode {
        RepairMode::Off => return LadderResult::NothingVerified,
        RepairMode::Shadow => "shadow",
        RepairMode::Hold => "hold",
    };
    let attempt = match ctx.repo.start_attempt(job.id, mode, Utc::now()) {
        Ok(id) => Some(id),
        Err(e) => {
            warn!("Job #{}: the repair attempt could not be recorded: {e:#}", job.id);
            None
        }
    };
    let mut end = AttemptEnd { rung: Some("recipes".into()), ..Default::default() };
    let result = ladder(ctx, job, owner, orig_url, snapshot, prior, cancel, started, attempt, &mut end).await;
    let outcome = match &result {
        LadderResult::Held { .. } => "held".to_string(),
        LadderResult::Delivered { .. } => "auto_delivered".to_string(),
        // Not delivered yet: the marker the delivery after the wait completes (P11.2a).
        LadderResult::Parked { .. } => "auto_delivering".to_string(),
        LadderResult::ClipWait(_) => "clip_wait".to_string(),
        LadderResult::ShadowFound { .. } => "shadow_found".to_string(),
        LadderResult::NothingVerified => end.outcome.take().unwrap_or_else(|| "nothing_verified".to_string()),
        LadderResult::Exhausted => "exhausted".to_string(),
        LadderResult::Lost => "lost".to_string(),
        LadderResult::Unresolvable { .. } => "not_resolvable".to_string(),
    };
    end.outcome = Some(outcome);
    end.duration_ms = Some(started.elapsed().as_millis() as i64);
    if let Some(id) = attempt {
        // Bookkeeping of the ladder's own table, not a write on the job.
        if let Err(e) = ctx.repo.finish_attempt(id, &end, Utc::now()) {
            warn!("Job #{}: the repair attempt could not be closed: {e:#}", job.id);
        }
    }
    // A model rung that found nothing is a miss; three on one site within 24 h
    // close the rung for it for 24 h (a canary pass or a new yt-dlp build reopens it).
    let found = matches!(
        result,
        LadderResult::Held { .. }
            | LadderResult::Delivered { .. }
            | LadderResult::Parked { .. }
            | LadderResult::ClipWait(_)
            | LadderResult::ShadowFound { .. }
            | LadderResult::Lost
    );
    if end.llm_calls > 0 && !found {
        if let Some(domain) = end.domain.as_deref() {
            let now = Utc::now();
            match ctx.repo.llm_misses_since(domain, now - chrono::Duration::hours(LLM_RESEND_HOURS)) {
                Ok(n) if n >= LLM_BREAKER_MISSES => {
                    if let Err(e) = ctx.repo.open_llm_breaker(domain, now + chrono::Duration::hours(LLM_RESEND_HOURS)) {
                        warn!("Job #{}: the repair model breaker could not be opened: {e:#}", job.id);
                    } else {
                        info!("Job #{}: the repair model is not asked about {domain} for 24 h ({n} misses)", job.id);
                    }
                }
                Ok(_) => {}
                Err(e) => warn!("Job #{}: the repair model misses could not be counted: {e:#}", job.id),
            }
        }
    }
    result
}

/// The held video's directory: the parent of the held row's file.
fn held_dir_of(repo: &Repository, job_id: i64) -> Option<std::path::PathBuf> {
    let held = repo.waiting_held(job_id).ok()??;
    std::path::Path::new(&held.path).parent().map(std::path::Path::to_path_buf)
}

/// Right after a download was held: the article's picture and the preview frame
/// closest to it, for MCR's card (P10.11b). Best effort and bounded by its own
/// 45 s cap (not part of the repair budget): any failure leaves the hold exactly
/// as it was. Writes only while the lease is still ours.
async fn card_step(
    ctx: &RepairCtx,
    job_id: i64,
    owner: &str,
    attempt: Option<i64>,
    snap: &PageSnapshot,
    facts: &GateFacts,
    duration: f64,
    cancel: &CancellationToken,
) {
    let Some((ffmpeg, source)) = ctx.env.card_tools() else { return };
    let candidates = omni_browser::evidence::article_images(snap);
    if candidates.is_empty() || lost(ctx, job_id, owner, cancel) {
        return;
    }
    let Some(dir) = held_dir_of(&ctx.repo, job_id) else { return };
    let work = card::card_evidence_capped(&ffmpeg, &dir, &candidates, facts, duration, source, ctx.env.card_cap());
    let ev = tokio::select! {
        ev = work => ev,
        _ = cancel.cancelled() => {
            // Stopped part-way: nothing of it is recorded, so nothing of it stays.
            card::remove_dir_retrying(&dir.join(card::WORK_DIR)).await;
            for f in [omni_broadcast::preview::ARTICLE_FILE, omni_broadcast::preview::FRAME_FILE] {
                let _ = std::fs::remove_file(dir.join(f));
            }
            return;
        }
    };
    record_card(ctx, job_id, owner, attempt, &dir, &ev);
}

/// Write what the card step found on the held attempt, if the lease is ours.
/// Without it the picture files are removed too: nothing of a lost job stays.
fn record_card(ctx: &RepairCtx, job_id: i64, owner: &str, attempt: Option<i64>, dir: &std::path::Path, ev: &ImageEvidence) {
    if ev.host.is_none() {
        return;
    }
    let written = attempt.is_some_and(|id| {
        ctx.repo
            .record_card_evidence(id, job_id, owner, ev.distance.map(i64::from), ev.frame_secs, ev.host.as_deref())
            .unwrap_or_else(|e| {
                warn!("Job #{job_id}: the card evidence could not be recorded: {e:#}");
                false
            })
    });
    if !written {
        for f in [omni_broadcast::preview::ARTICLE_FILE, omni_broadcast::preview::FRAME_FILE] {
            let _ = std::fs::remove_file(dir.join(f));
        }
    }
}

/// What the model rung cost and concluded (kept outside the rung so a timeout cannot lose it).
#[derive(Default)]
struct LlmStats {
    rounds: usize,
    calls: i64,
    tokens_in: i64,
    tokens_out: i64,
    /// The model's verdict when it said nothing can be resolved.
    reason: Option<Reason>,
    /// The budget ran out between rounds.
    cut: bool,
    /// What the gate rejected among the addresses the model pointed at (Test URL shows them).
    rejected: Vec<repair_gate::Rejected>,
}

/// An address the model pointed at: the hash its method name carries (of the recipe
/// scope when one reproduced it, else of the pointer) and that recipe.
struct LlmFound {
    hash: String,
    recipe: Option<Recipe>,
}

struct LlmVerified {
    verified: Vec<Verified>,
    found: HashMap<String, LlmFound>,
    /// The gate's facts, with the hosts a click page showed merged in.
    facts: GateFacts,
}

enum LlmFlow {
    Lost,
    Verified(LlmVerified),
    Nothing,
}

/// Store the model's recipe (scope: this site) as a candidate. `None`: the store
/// refused it or failed; the hold stands either way.
fn store_llm_recipe(ctx: &RepairCtx, domain: &str, snap: &PageSnapshot, rec: &Recipe) -> Option<(i64, String)> {
    let hash = recipe::scope_hash("site", domain, rec);
    let new = NewRecipe {
        scope_kind: ScopeKind::Site,
        scope_key: domain.to_string(),
        family: omni_browser::player_family(snap).map(str::to_string),
        recipe_json: rec.canonical_json(),
        hash: hash.clone(),
        steps_hash: recipe::steps_hash(rec),
        dsl_version: rec.dsl_version,
        origin: Origin::Llm,
    };
    match ctx.repo.insert_recipe(&new, Utc::now()) {
        // A merge can land on another recipe (a player recipe with the same steps): the
        // hash is the stored recipe's own, so MCR's decision finds it.
        Ok(InsertOutcome::Inserted(id) | InsertOutcome::Merged(id) | InsertOutcome::Revived(id)) => match ctx.repo.recipe_hash_of(id) {
            Ok(Some(stored)) => Some((id, stored)),
            _ => None,
        },
        Ok(InsertOutcome::Refused(_) | InsertOutcome::OverCap) => {
            info!("the model's recipe for {domain} was not stored (refused or the store is full)");
            None
        }
        Err(e) => {
            warn!("the model's recipe for {domain} could not be stored: {e:#}");
            None
        }
    }
}

/// The reason line of one gate rejection: the failing check, hosts only.
fn rejection_note(round: usize, r: &repair_gate::Rejected) -> RoundNote {
    let why = r
        .checks
        .iter()
        .rev()
        .find(|c| !c.ok)
        .map(|c| format!("{}: {}", c.name, c.detail))
        .unwrap_or_else(|| "not checked".to_string());
    RoundNote { what: format!("round {round}: an address you pointed at was rejected"), host: Some(host_of(&r.candidate.url)), reason: why }
}

/// The model rung (P10.12): up to three rounds in which the model points at page
/// items, our code computes the addresses and the gate checks them. Never creates
/// a URL from the answer's text; stops at the first verified candidate.
async fn llm_rung(
    ctx: &RepairCtx,
    job_id: i64,
    owner: &str,
    orig_url: &str,
    domain: &str,
    snap: &PageSnapshot,
    recipe_urls: &[String],
    prior: &Prior,
    cancel: &CancellationToken,
    deadline: Instant,
    live_used: bool,
    max_rounds: usize,
    dry: bool,
    stats: &mut LlmStats,
) -> LlmFlow {
    let cfg = &ctx.cfg.llm;
    let Some(model) = ctx.env.model().filter(|_| cfg.active()) else {
        return LlmFlow::Nothing;
    };
    let now = Utc::now();
    match ctx.repo.llm_breaker_open(domain, now) {
        Ok(false) => {}
        Ok(true) => {
            info!("Job #{job_id}: the repair model is shut for {domain} (breaker open)");
            return LlmFlow::Nothing;
        }
        Err(e) => {
            warn!("Job #{job_id}: the repair model breaker could not be read, no model call: {e:#}");
            return LlmFlow::Nothing;
        }
    }
    if deadline.saturating_duration_since(Instant::now()) < GATE_RESERVE + LLM_MIN_ROUND {
        return LlmFlow::Nothing;
    }
    let mut notes = vec![RoundNote { what: "recipes".into(), host: None, reason: "no recipe produced a verified video".into() }];
    // The notes are not part of the hash: the same page is the same bundle.
    let first = repair_llm::build_bundle(snap, &notes);
    // A dry run (Test URL) neither honours nor sets the 24 h resend memory: it is the admin's own question.
    match ctx.repo.llm_bundle_sent_since(&first.hash, now - chrono::Duration::hours(LLM_RESEND_HOURS)) {
        Ok(false) => {}
        Ok(true) if dry => {}
        Ok(true) => {
            info!("Job #{job_id}: the same page bundle went to the repair model in the last 24 h, not sent again");
            return LlmFlow::Nothing;
        }
        Err(e) => {
            warn!("Job #{job_id}: the repair model history could not be read, no model call: {e:#}");
            return LlmFlow::Nothing;
        }
    }

    let schema = repair_llm::answer_schema();
    let mut first = Some(first);
    let mut live_snap: Option<PageSnapshot> = None;
    let mut facts = gate_facts(snap, domain);
    let mut tried: Vec<String> = recipe_urls.to_vec();
    // The click this run performed, and whether its one live load is spent.
    let mut clicked: Option<String> = None;
    let mut live_spent = live_used;
    let mut click_attempted = false;

    for round in 1..=max_rounds {
        if lost(ctx, job_id, owner, cancel) {
            return LlmFlow::Lost;
        }
        let left = deadline.saturating_duration_since(Instant::now());
        if left < GATE_RESERVE + LLM_MIN_ROUND {
            stats.cut = true;
            break;
        }
        // The day's cap is reserved before the call, atomically, over all jobs.
        let day = chrono::Local::now().format("%Y-%m-%d").to_string();
        match ctx.repo.reserve_llm_call(&day, cfg.max_calls_per_day) {
            Ok(true) => {}
            Ok(false) => {
                info!("Job #{job_id}: the repair model's calls for today are used up");
                break;
            }
            Err(e) => {
                warn!("Job #{job_id}: the repair model call could not be reserved: {e:#}");
                break;
            }
        }
        stats.calls += 1;
        stats.rounds = round;
        let bundle = match first.take() {
            Some(b) => {
                if !dry {
                    if let Err(e) = ctx.repo.record_llm_bundle(&b.hash, domain, Utc::now()) {
                        warn!("Job #{job_id}: the repair model bundle could not be recorded: {e:#}");
                    }
                }
                b
            }
            None => repair_llm::build_bundle(live_snap.as_ref().unwrap_or(snap), &notes),
        };
        let timeout = cfg.timeout.min(left - GATE_RESERVE);
        let asked = tokio::select! {
            r = tokio::time::timeout(timeout, model.ask(repair_llm::REPAIR_PROMPT_V1, &bundle.text, &schema)) => r,
            _ = cancel.cancelled() => return LlmFlow::Lost,
        };
        let (answer, usage) = match asked {
            Ok(Ok(x)) => x,
            Ok(Err(e)) => {
                warn!("Job #{job_id}: the repair model call failed");
                tracing::debug!("Job #{job_id}: repair model failure: {e:#}");
                break;
            }
            Err(_) => {
                warn!("Job #{job_id}: the repair model call timed out");
                break;
            }
        };
        // The Messages wire counts what the prompt cache read and took in apart (P23.1).
        let tokens_in = usage.prompt_tokens.saturating_add(usage.cached_tokens).saturating_add(usage.cache_write_tokens);
        stats.tokens_in += i64::from(tokens_in);
        stats.tokens_out += i64::from(usage.completion_tokens);
        if let Err(e) = ctx.repo.add_llm_tokens(&day, tokens_in, usage.completion_tokens) {
            warn!("Job #{job_id}: the repair model tokens could not be counted: {e:#}");
        }
        if lost(ctx, job_id, owner, cancel) {
            return LlmFlow::Lost;
        }

        let cur: &PageSnapshot = live_snap.as_ref().unwrap_or(snap);
        let resolved = repair_llm::resolve_answer(&answer, &bundle, cur);
        // "Needs a click" with a click to make and the one live load free is a click round,
        // not an end; every other not_resolvable ends the rung with its reason.
        let not_resolvable = resolved.assessment == Assessment::NotResolvable;
        if not_resolvable {
            let click_round = resolved.reason == Some(Reason::NeedsClick)
                && resolved.click.is_some()
                && !live_spent
                && !click_attempted
                && round < max_rounds;
            if !click_round {
                stats.reason = resolved.reason;
                break;
            }
        }
        for why in &resolved.dropped {
            tracing::debug!("Job #{job_id}: repair model answer, round {round}: {why}");
        }
        // Steps MCR rejected on this site stay barred: nothing built on them is offered.
        let mut recipe_in = resolved.recipe.clone();
        let barred = recipe_in
            .as_ref()
            .is_some_and(|r| ctx.repo.recipe_steps_barred(&recipe::steps_hash(r), domain).unwrap_or(false));
        if barred {
            recipe_in = None;
            notes.push(RoundNote { what: format!("round {round}"), host: None, reason: "that recipe was rejected by MCR on this site".into() });
        }
        let page_ref = cur.final_url.clone().unwrap_or_else(|| cur.page_url.clone());
        let fresh: Vec<&repair_llm::LlmCandidate> = if barred || not_resolvable {
            Vec::new()
        } else {
            resolved
                .candidates
                .iter()
                .filter(|c| {
                    !(prior.tried.iter().any(|t| equal_address(&t.url, &c.url) && t.referer.as_deref() == Some(page_ref.as_str()))
                        || prior.rejected_by_mcr.iter().any(|u| equal_address(u, &c.url))
                        || prior.skipped(&c.url)
                        || tried.iter().any(|u| equal_address(u, &c.url)))
                })
                .collect()
        };

        if !fresh.is_empty() {
            // Each address is read again by the recipe the model offered, if it gave one;
            // only an exact match keeps the recipe, and only for that address.
            let mut found: HashMap<String, LlmFound> = HashMap::new();
            let mut cands: Vec<Candidate> = Vec::new();
            for c in &fresh {
                let mut reproduced: Option<Recipe> = None;
                if let Some(rec) = &recipe_in {
                    let acts = recipe::live_actions(rec);
                    // No actions: the recipe has to work on the page as every later run
                    // sees it. The click it names: on the page after exactly that click.
                    let on: Option<&PageSnapshot> = if acts.is_empty() {
                        Some(snap)
                    } else if clicked
                        .as_ref()
                        .is_some_and(|css| recipe::action_key(&acts) == recipe::action_key(&[LiveAction::Click(css.clone())]))
                    {
                        Some(cur)
                    } else {
                        None
                    };
                    if let Some(on) = on {
                        let slice = (Instant::now() + RECIPE_SLICE).min(deadline);
                        let ok = tokio::select! {
                            ok = repair_llm::recipe_reproduces(rec, on, &c.url, ctx.env.fetcher(), slice) => ok,
                            _ = cancel.cancelled() => return LlmFlow::Lost,
                        };
                        // The recipe must depend on the page: without the item the address came
                        // from, it must no longer give the address. (If another item carries the
                        // same address the recipe is not kept: one place to depend on.) Not
                        // checkable on a page other than the one the bundle was built from: not kept.
                        let page_dependent = ok && std::ptr::eq(on, cur) && match bundle.item(&c.from) {
                            Some(item) => {
                                let blank = repair_llm::blank_item(cur, item);
                                let still = tokio::select! {
                                    v = repair_llm::recipe_reproduces(rec, &blank, &c.url, ctx.env.fetcher(), slice) => v,
                                    _ = cancel.cancelled() => return LlmFlow::Lost,
                                };
                                // And it must follow the item: with the address stem changed in the
                                // item it must give the changed address (nothing is written into it).
                                !still && tokio::select! {
                                    v = repair_llm::follow_check(rec, cur, item, &c.url, ctx.env.fetcher(), slice) => v,
                                    _ = cancel.cancelled() => return LlmFlow::Lost,
                                }
                            }
                            None => false,
                        };
                        if page_dependent {
                            reproduced = Some(rec.clone());
                        }
                    }
                }
                let hash = match &reproduced {
                    Some(r) => recipe::scope_hash("site", domain, r),
                    None => repair_llm::candidate_hash(c),
                };
                let (position, in_article) = player_for(cur, &c.url);
                cands.push(Candidate {
                    url: c.url.clone(),
                    referer: Some(page_ref.clone()),
                    origin: format!("llm:{}", hash8(&hash)),
                    position,
                    in_article,
                });
                found.insert(c.url.clone(), LlmFound { hash, recipe: reproduced });
            }
            tried.extend(cands.iter().map(|c| c.url.clone()));
            let is_ad = |u: &str| ctx.env.is_ad(u);
            // A job's ladder waits out a platform's cool-down within the deadline (P11.4).
            let prober = if job_id != NO_JOB { ctx.env.job_prober() } else { ctx.env.prober() };
            let gate = async {
                if ctx.env.allow_loopback() {
                    repair_gate::verify_allowing_loopback_for_tests(cands, &facts, &is_ad, prober, ctx.env.resolver(), deadline).await
                } else {
                    repair_gate::verify(cands, &facts, &is_ad, prober, ctx.env.resolver(), deadline).await
                }
            };
            let (verified, rejected) = tokio::select! {
                r = gate => r,
                _ = cancel.cancelled() => return LlmFlow::Lost,
            };
            if lost(ctx, job_id, owner, cancel) {
                return LlmFlow::Lost;
            }
            if !verified.is_empty() {
                stats.rejected.extend(rejected);
                found.retain(|u, _| verified.iter().any(|v| &v.candidate.url == u));
                return LlmFlow::Verified(LlmVerified { verified, found, facts });
            }
            notes.extend(rejected.iter().map(|r| rejection_note(round, r)));
            stats.rejected.extend(rejected);
        }

        // A click: once per ladder run, with the budget for it and for the gate.
        let click = resolved.click.clone().filter(|_| !live_spent && !click_attempted && round < max_rounds);
        if let Some(css) = click {
            let left = deadline.saturating_duration_since(Instant::now());
            if left >= LIVE_MIN_LEFT + GATE_RESERVE {
                click_attempted = true;
                let actions = vec![LiveAction::Click(css.clone())];
                let (cap_secs, allowance) = ctx.env.live_limits();
                let secs = (left - GATE_RESERVE).as_secs().min(cap_secs).max(1);
                let wait_until = (Instant::now() + Duration::from_secs(secs) + allowance).min(deadline);
                let seen = tokio::select! {
                    r = tokio::time::timeout_at(tokio::time::Instant::from_std(wait_until), ctx.env.live_snapshot(orig_url, &actions, secs)) => r.ok().flatten(),
                    _ = cancel.cancelled() => return LlmFlow::Lost,
                };
                if lost(ctx, job_id, owner, cancel) {
                    return LlmFlow::Lost;
                }
                match seen {
                    Some((lsnap, run, _)) => {
                        live_spent = true;
                        info!("Job #{job_id}: repair live load on {domain} for the model's click: {run:?}");
                        if run == LiveRun::Complete {
                            let lf = gate_facts(&lsnap, domain);
                            facts.observed_hosts.extend(lf.observed_hosts);
                            facts.ad_media.extend(lf.ad_media);
                            clicked = Some(css);
                            live_snap = Some(lsnap);
                            notes.push(RoundNote { what: format!("round {round}"), host: None, reason: "your click was done; the page below is the page after it".into() });
                        } else {
                            notes.push(RoundNote { what: format!("round {round}"), host: None, reason: "your click could not be done on the page".into() });
                        }
                    }
                    None => notes.push(RoundNote { what: format!("round {round}"), host: None, reason: "the click could not be tried".into() }),
                }
                continue;
            }
        }
        if fresh.is_empty() {
            // Nothing new and nothing to click: another round would get the same answer.
            if not_resolvable {
                stats.reason = resolved.reason;
            }
            break;
        }
    }
    LlmFlow::Nothing
}

async fn ladder(
    ctx: &RepairCtx,
    job: &Job,
    owner: &str,
    orig_url: &str,
    snapshot: Option<PageSnapshot>,
    prior: &Prior,
    cancel: &CancellationToken,
    started: Instant,
    attempt: Option<i64>,
    end: &mut AttemptEnd,
) -> LadderResult {
    let job_id = job.id;
    let deadline = started + ctx.cfg.budget;
    let Some(domain) = omni_core::urlnorm::registrable_domain(orig_url) else {
        end.outcome = Some("no_domain".into());
        return LadderResult::NothingVerified;
    };
    end.domain = Some(domain.clone());
    if lost(ctx, job_id, owner, cancel) {
        return LadderResult::Lost;
    }

    let phase = tokio::time::timeout_at(
        tokio::time::Instant::from_std(deadline + GRACE),
        find_and_verify(ctx, job, owner, orig_url, &domain, snapshot, prior, cancel, deadline),
    )
    .await
    .unwrap_or(Phase::Exhausted);
    let (mut verified, recipes, mut cut, snap, live_used, ad_media, unjudged) = match phase {
        Phase::Lost => return LadderResult::Lost,
        Phase::Exhausted => return LadderResult::Exhausted,
        Phase::NoPage => {
            end.outcome = Some("no_page".into());
            return LadderResult::NothingVerified;
        }
        Phase::Found { verified, recipes, cut, snap, live, live_tried, ad_media, unjudged } => {
            let used = live_tried;
            if let Some(note) = live {
                end.rung = Some(note);
            }
            (verified, recipes, cut, snap, used, ad_media, unjudged)
        }
    };
    if lost(ctx, job_id, owner, cancel) {
        return LadderResult::Lost;
    }

    // d. What was found, in rank order, for MCR and for what comes next.
    let mut facts = gate_facts(&snap, &domain);
    end.expected_secs = facts.expected_secs;

    // d2. The recipes found nothing that verified: ask the model to point (P10.12).
    let mut llm_found: HashMap<String, LlmFound> = HashMap::new();
    let mut unresolvable: Option<Reason> = None;
    if verified.is_empty() && ctx.cfg.llm.active() {
        let tried: Vec<String> = recipes.keys().cloned().collect();
        let mut stats = LlmStats::default();
        let flow = tokio::time::timeout_at(
            tokio::time::Instant::from_std(deadline + GRACE),
            llm_rung(ctx, job_id, owner, orig_url, &domain, &snap, &tried, prior, cancel, deadline, live_used, LLM_MAX_ROUNDS, false, &mut stats),
        )
        .await;
        end.llm_calls = stats.calls;
        end.tokens_in = stats.tokens_in;
        end.tokens_out = stats.tokens_out;
        let verdict = match flow {
            Err(_) => {
                cut = true;
                "out of time"
            }
            Ok(LlmFlow::Lost) => return LadderResult::Lost,
            Ok(LlmFlow::Verified(v)) => {
                verified = v.verified;
                llm_found = v.found;
                facts = v.facts;
                "found"
            }
            Ok(LlmFlow::Nothing) => {
                cut = cut || stats.cut;
                unresolvable = stats.reason;
                if stats.reason.is_some() { "not resolvable" } else { "nothing" }
            }
        };
        if stats.calls > 0 {
            info!(
                "Job #{job_id}: repair model rung: {verdict}, {} round(s), {} call(s), {} tokens in, {} out",
                stats.rounds, stats.calls, stats.tokens_in, stats.tokens_out
            );
        }
        if lost(ctx, job_id, owner, cancel) {
            return LadderResult::Lost;
        }
    }
    end.candidates_json = Some(verified_json(&verified, &recipes));
    let Some(best) = verified.first() else {
        if ctx.cfg.mode == RepairMode::Shadow {
            note(ctx, job_id, "INFO", "Η αυτόματη επισκευή δεν βρήκε επαληθευμένο βίντεο");
        }
        if let Some(reason) = unresolvable {
            return LadderResult::Unresolvable { reason };
        }
        return if cut { LadderResult::Exhausted } else { LadderResult::NothingVerified };
    };
    let (top_id, top_hash) = recipes.get(&best.candidate.url).cloned().unwrap_or((0, String::new()));
    if llm_found.contains_key(&best.candidate.url) {
        end.rung = Some("llm".into());
    }

    // Shadow: only say what would have been used.
    if ctx.cfg.mode == RepairMode::Shadow {
        end.recipe_id = (top_id != 0).then_some(top_id);
        end.recipe_hash = (!top_hash.is_empty()).then(|| top_hash.clone());
        note(
            ctx,
            job_id,
            "INFO",
            &format!(
                "Η αυτόματη επισκευή θα χρησιμοποιούσε: {} ({}, {})",
                host_of(&best.candidate.url),
                mm_ss(best.duration_secs),
                best.candidate.origin
            ),
        );
        info!("Job #{job_id}: repair (shadow) would use {}", host_of(&best.candidate.url));
        return LadderResult::ShadowFound { verified };
    }

    // Hold: download the best one through the unchanged pipeline, held for MCR
    // (delivered at once only when a recipe MCR trusts on this site found it).
    let restore = |ctx: &RepairCtx| {
        let _ = ctx.repo.set_leased_extraction_method(job_id, owner, job.extraction_method.as_deref());
    };
    let unmark = |mode: DeliveryMode| {
        if let (true, Some(attempt_id)) = (mode.may_deliver(), attempt) {
            if let Err(e) = ctx.repo.clear_attempt_auto_delivering(attempt_id) {
                warn!("Job #{job_id}: the automatic-delivery marker could not be cleared: {e:#}");
            }
        }
    };
    for (index, v) in verified.iter().enumerate().take(MAX_DOWNLOADS) {
        // The method names the recipe behind the candidate being downloaded now.
        let (mut recipe_id, mut recipe_hash) = recipes.get(&v.candidate.url).cloned().unwrap_or((0, String::new()));
        let from_llm = llm_found.get(&v.candidate.url);
        let method = match from_llm {
            Some(l) => format!("repair:llm:{}", hash8(&l.hash)),
            None => format!("repair:recipe:{}", hash8(&recipe_hash)),
        };
        // A video the model found is never trusted: only a stored recipe that has earned it.
        // A job MCR sent back for a new download after an automatic delivery is held.
        let resent = ctx.repo.job_auto_delivery_superseded(job_id).unwrap_or(true);
        // Nor is a video another job of this article has: it would air twice.
        let already_queued = queued_as_sibling(ctx, job_id, &v.candidate.url);
        let trust_recipe = if from_llm.is_none() && !resent && !already_queued { Some((recipe_id, recipe_hash.as_str())) } else { None };
        let (mut mode, trusted_approvals) = mode_for(ctx, &domain, trust_recipe);
        // One that has not earned it yet is judged from the evidence (P28.2).
        let mut why = None;
        if !mode.may_deliver() {
            let around = Around { resent, already_queued, only_verified: verified.len() == 1 && !unjudged, ad_media };
            (mode, why) = judged_mode(ctx, job_id, &domain, (recipe_id, recipe_hash.as_str()), from_llm.is_some(), v, &around);
        }
        // Before the pipeline can reach the watchfolder, the attempt says an automatic delivery
        // is under way: a crash after the rename still leaves the marker for the recovery (P10.16b).
        // Without the marker the video is held, never delivered unrecorded.
        if mode.may_deliver() {
            let marked = match attempt {
                Some(attempt_id) => ctx
                    .repo
                    .clear_auto_player(job_id, owner)
                    .and_then(|()| ctx.repo.mark_attempt_auto_delivering(attempt_id, recipe_id, &recipe_hash, &domain, &v.candidate.url)),
                None => Err(anyhow::anyhow!("no repair attempt is open")),
            };
            if let Err(e) = marked {
                warn!("Job #{job_id}: the automatic delivery could not be marked, the video is held: {e:#}");
                mode = DeliveryMode::Hold { hold_hours: ctx.cfg.hold_hours, held_max_bytes: ctx.cfg.held_max_bytes };
            }
        }
        let url = match hold_one(ctx, job, owner, &v.candidate.url, v.candidate.referer.clone(), &method, mode, cancel).await {
            HoldStep::Held { url } => {
                // A judged video that ended held was not delivered: its marker goes.
                unmark(mode);
                if let Some(why) = why {
                    if let Err(e) = ctx.repo.set_held_why(job_id, owner, why.as_str()) {
                        warn!("Job #{job_id}: why the video waits could not be recorded: {e:#}");
                    }
                }
                url
            }
            HoldStep::Delivered { url } => {
                let host = host_of(&v.candidate.url);
                auto_delivered(ctx, job_id, recipe_id, &domain, trusted_approvals, &host, v.duration_secs);
                end.recipe_id = Some(recipe_id);
                end.recipe_hash = Some(recipe_hash.clone());
                end.held_url = Some(url);
                end.next_index = index as i64;
                return LadderResult::Delivered { recipe_hash };
            }
            HoldStep::Parked { url } => {
                // Made and verified, waiting for the watchfolder (P11.2a): no next
                // candidate (it would be made into the same workspace), and the
                // marker stays, so the delivery after the wait is an automatic one.
                note(ctx, job_id, "WARN", "Η αυτόματη επισκευή: ο φάκελος του Dalet δεν απαντά· το βίντεο περιμένει και παραδίδεται μόλις απαντήσει");
                end.recipe_id = Some(recipe_id);
                end.recipe_hash = Some(recipe_hash.clone());
                end.held_url = Some(url);
                end.next_index = index as i64;
                return LadderResult::Parked { recipe_hash };
            }
            HoldStep::ClipWait(wait) => {
                // The video is found and nothing was delivered: no next candidate, and no
                // automatic-delivery marker, since a person decides now.
                unmark(mode);
                end.recipe_id = (recipe_id != 0).then_some(recipe_id);
                end.recipe_hash = (!recipe_hash.is_empty()).then(|| recipe_hash.clone());
                end.next_index = index as i64;
                return LadderResult::ClipWait(wait);
            }
            HoldStep::Skipped | HoldStep::Failed => {
                // This candidate never reached the watchfolder: its marker must not outlive it.
                unmark(mode);
                continue;
            }
            HoldStep::Lost => return LadderResult::Lost,
            HoldStep::Stop => return LadderResult::NothingVerified,
        };
        let host = host_of(&v.candidate.url);
        note(
            ctx,
            job_id,
            "INFO",
            &format!(
                "Η αυτόματη επισκευή βρήκε βίντεο: {host} ({}, {}), περιμένει έγκριση από το MCR",
                mm_ss(v.duration_secs),
                v.candidate.origin
            ),
        );
        // The model's pointer is stored as a recipe only now that a video is
        // really held, and only when the recipe reproduces the address.
        if let Some(l) = from_llm {
            end.rung = Some("llm".into());
            if lost(ctx, job_id, owner, cancel) {
                return LadderResult::Lost;
            }
            recipe_hash = l.hash.clone();
            (recipe_id, end.recipe_hash) = match &l.recipe {
                Some(rec) => match store_llm_recipe(ctx, &domain, &snap, rec) {
                    Some((id, hash)) => (id, Some(hash)),
                    None => (0, None),
                },
                None => (0, None),
            };
        } else {
            end.recipe_hash = (!recipe_hash.is_empty()).then(|| recipe_hash.clone());
        }
        // What MCR decision will find: the candidate actually held.
        end.recipe_id = (recipe_id != 0).then_some(recipe_id);
        end.held_url = Some(url);
        end.next_index = index as i64;
        card_step(ctx, job_id, owner, attempt, &snap, &facts, v.duration_secs, cancel).await;
        return LadderResult::Held { recipe_hash };
    }
    // No download worked: the job is as it was, without the repair mark.
    restore(ctx);
    end.outcome = Some("download_failed".into());
    LadderResult::NothingVerified
}

/// What the next-candidate path (P10.13) came to.
#[derive(Debug, PartialEq, Eq)]
pub enum NextResult {
    /// The next verified video is held for MCR: park the job.
    Held,
    /// The job is no longer this worker's: write nothing more.
    Lost,
    /// It was not held (the download failed, or the address was rejected or skipped
    /// meanwhile): the job ends in review; no further candidate is tried by itself.
    Failed,
}

/// The Greek message of a job whose next choice did not come.
pub const NEXT_FAILED_EL: &str = "Η επόμενη επιλογή δεν κατέβηκε";

/// The message of a job whose pending next choice found repair switched off.
pub const REPAIR_OFF_EL: &str = "Η αυτόματη επισκευή είναι απενεργοποιημένη";

/// MCR's pending «Επόμενη επιλογή» for this job: its latest repair attempt is a
/// `next` one nobody has finished.
pub fn open_next(repo: &Repository, job_id: i64) -> Result<Option<RepairAttempt>> {
    Ok(repo.latest_attempt(job_id)?.filter(|a| a.rung.as_deref() == Some("next") && a.outcome.is_none()))
}

/// «Επόμενη επιλογή» (P10.13): hold the candidate MCR's choice named, from the
/// list the earlier run already verified. No page look, no recipe, no model, no
/// normal download: only the hold step the ladder uses. A lost lease writes
/// nothing (the attempt stays open: a new lease does it again, a retry drops it).
pub async fn run_next(
    ctx: &RepairCtx,
    job: &Job,
    owner: &str,
    evidence_dir: &std::path::Path,
    attempt: &RepairAttempt,
    cancel: &CancellationToken,
) -> NextResult {
    let started = Instant::now();
    let mut end = AttemptEnd {
        rung: Some("next".into()),
        domain: attempt.domain.clone(),
        candidates_json: attempt.candidates_json.clone(),
        next_index: attempt.next_index,
        ..Default::default()
    };
    let result = next_step(ctx, job, owner, evidence_dir, attempt, cancel, &mut end).await;
    if result != NextResult::Lost {
        end.outcome = Some(match result {
            NextResult::Held => "held".to_string(),
            _ => end.outcome.take().unwrap_or_else(|| "next_failed".to_string()),
        });
        end.duration_ms = Some(started.elapsed().as_millis() as i64);
        // Bookkeeping of the ladder's own table, not a write on the job.
        if let Err(e) = ctx.repo.finish_attempt(attempt.id, &end, Utc::now()) {
            warn!("Job #{}: the next-choice attempt could not be closed: {e:#}", job.id);
        }
    }
    result
}

/// Is this address one MCR rejected for the job, or called a wrong video on its
/// site? `None` when the store cannot say.
fn next_barred(repo: &Repository, job_id: i64, domain: &str, url: &str) -> Option<bool> {
    let rejected = repo.rejected_held_urls(job_id).ok()?;
    let skips = repo.repair_skip_patterns(domain, Utc::now()).ok()?;
    Some(rejected.iter().any(|u| equal_address(u, url)) || omni_core::urlnorm::skip_pattern(url).is_some_and(|p| skips.contains(&p)))
}

async fn next_step(
    ctx: &RepairCtx,
    job: &Job,
    owner: &str,
    evidence_dir: &std::path::Path,
    attempt: &RepairAttempt,
    cancel: &CancellationToken,
    end: &mut AttemptEnd,
) -> NextResult {
    let job_id = job.id;
    let restore = || {
        let _ = ctx.repo.set_leased_extraction_method(job_id, owner, job.extraction_method.as_deref());
    };
    let list: Vec<serde_json::Value> = attempt.candidates_json.as_deref().and_then(|t| serde_json::from_str(t).ok()).unwrap_or_default();
    let entry = usize::try_from(attempt.next_index).ok().and_then(|i| list.get(i));
    let (Some(entry), Some(domain)) = (entry, attempt.domain.as_deref()) else {
        warn!("Job #{job_id}: the next choice names no candidate");
        return NextResult::Failed;
    };
    let Some(url) = entry.get("url").and_then(serde_json::Value::as_str) else { return NextResult::Failed };
    let referer = entry.get("referer").and_then(serde_json::Value::as_str).map(str::to_string);
    let origin = entry.get("origin").and_then(serde_json::Value::as_str).unwrap_or("");
    let duration = entry.get("duration_secs").and_then(serde_json::Value::as_f64).unwrap_or(0.0);
    if lost(ctx, job_id, owner, cancel) {
        return NextResult::Lost;
    }
    // MCR may have rejected or skipped this address since the choice was made.
    let Some(barred) = next_barred(&ctx.repo, job_id, domain, url) else {
        warn!("Job #{job_id}: the repair history could not be read, the next choice is not downloaded");
        return NextResult::Failed;
    };
    if barred {
        note(ctx, job_id, "WARN", &format!("Η επόμενη επιλογή ({}) έχει απορριφθεί από το MCR, δεν κατεβαίνει", host_of(url)));
        end.outcome = Some("next_skipped".into());
        return NextResult::Failed;
    }
    // The method names the recipe behind the candidate, as the ladder's does.
    let tag = |t: &str| t.chars().filter(char::is_ascii_alphanumeric).collect::<String>();
    let method = match origin.split_once(':') {
        Some(("recipe", h)) => format!("repair:recipe:{}", tag(h)),
        Some(("llm", h)) => format!("repair:llm:{}", tag(h)),
        _ => "repair:next".to_string(),
    };
    // MCR is reviewing this job: a next choice is always held, whatever the recipe's trust (P10.16a).
    let mode = DeliveryMode::Hold { hold_hours: ctx.cfg.hold_hours, held_max_bytes: ctx.cfg.held_max_bytes };
    let held_url = match hold_one(ctx, job, owner, url, referer, &method, mode, cancel).await {
        HoldStep::Held { url } => {
            if let Err(e) = ctx.repo.set_held_why(job_id, owner, Why::WrongBefore.as_str()) {
                warn!("Job #{job_id}: why the video waits could not be recorded: {e:#}");
            }
            url
        }
        // Hold never delivers (`hold_one` reports that as a stop), so it never waits for the watchfolder.
        HoldStep::Delivered { .. } | HoldStep::Parked { .. } => return NextResult::Failed,
        // A next choice is held, and has no earlier choice of a piece: never asked about.
        HoldStep::ClipWait(_) => {
            restore();
            return NextResult::Failed;
        }
        HoldStep::Lost => return NextResult::Lost,
        HoldStep::Skipped | HoldStep::Failed => {
            restore();
            return NextResult::Failed;
        }
        HoldStep::Stop => return NextResult::Failed,
    };
    note(
        ctx,
        job_id,
        "INFO",
        &format!("Η επόμενη επιλογή: {} ({}, {origin}), περιμένει έγκριση από το MCR", host_of(url), mm_ss(duration)),
    );
    end.recipe_id = entry.get("recipe_id").and_then(serde_json::Value::as_i64).filter(|id| *id != 0);
    end.recipe_hash = entry.get("recipe_hash").and_then(serde_json::Value::as_str).map(str::to_string);
    end.held_url = Some(held_url);
    // The length the page stated is the earlier run's; the page's own evidence, when saved, says it again.
    end.expected_secs = ctx.repo.latest_held_attempt(job_id).ok().flatten().and_then(|a| a.expected_secs);
    // The card's picture: only from the page evidence the job saved (no page look here).
    let saved = tokio::fs::read_to_string(evidence_dir.join(format!("{job_id}.json"))).await.ok();
    if let Some(snap) = saved.and_then(|t| serde_json::from_str::<PageSnapshot>(&t).ok()) {
        let facts = gate_facts(&snap, domain);
        end.expected_secs = facts.expected_secs.or(end.expected_secs);
        card_step(ctx, job_id, owner, Some(attempt.id), &snap, &facts, duration, cancel).await;
    }
    NextResult::Held
}

/// The delivery mode for one repaired candidate and, when it skips the hold, the
/// recipe's MCR approvals on the site (P10.16a). `Deliver` only for a stored recipe
/// that `recipe_trusted_on` says MCR has approved enough times on `domain` with no
/// rejection there; everything else, and any doubt, is held.
fn mode_for(ctx: &RepairCtx, domain: &str, recipe: Option<(i64, &str)>) -> (DeliveryMode, Option<i64>) {
    let hold = DeliveryMode::Hold { hold_hours: ctx.cfg.hold_hours, held_max_bytes: ctx.cfg.held_max_bytes };
    let min = ctx.cfg.auto_deliver_after_approvals.max(0);
    let Some((id, hash)) = recipe.filter(|(id, hash)| *id != 0 && !hash.is_empty()) else { return (hold, None) };
    match ctx.repo.recipe_trusted_on(id, hash, domain, min) {
        Ok(true) => (DeliveryMode::Deliver, Some(ctx.repo.recipe_site_approvals(id, domain).unwrap_or(min))),
        Ok(false) => (hold, None),
        Err(e) => {
            warn!("Recipe #{id}: trust on {domain} could not be read, the video is held: {e:#}");
            (hold, None)
        }
    }
}

/// Whether the video at `url` is one of the job's siblings, in whatever state (P28.2): the
/// article's other videos have their own jobs. `true` also when the store cannot say.
fn queued_as_sibling(ctx: &RepairCtx, job_id: i64, url: &str) -> bool {
    use omni_broadcast::article::{queued_children, remaining_after_queued};
    match ctx.repo.jobs_with_children(job_id) {
        Ok(jobs) => remaining_after_queued(&[url.to_string()], &queued_children(&jobs, job_id)).1,
        Err(e) => {
            warn!("Job #{job_id}: its queued siblings could not be read, the video is held: {e:#}");
            true
        }
    }
}

/// What is known beside the candidate itself, for [`judged_mode`].
struct Around {
    /// MCR sent the job back after an automatic delivery.
    resent: bool,
    /// The video is queued as a sibling of the job.
    already_queued: bool,
    /// No other candidate passed the gate, and none was left unlooked at.
    only_verified: bool,
    ad_media: bool,
}

/// The delivery mode for a repaired candidate that no trusted recipe gave (P28.2), and why it
/// is held when it is: judged from the gate's checks, the page and MCR's earlier decisions
/// ([`omni_broadcast::auto_decision::judge_repaired`]). What cannot be read counts against it.
fn judged_mode(
    ctx: &RepairCtx,
    job_id: i64,
    domain: &str,
    (recipe_id, recipe_hash): (i64, &str),
    from_llm: bool,
    v: &Verified,
    around: &Around,
) -> (DeliveryMode, Option<Why>) {
    let (hold_hours, held_max_bytes) = (ctx.cfg.hold_hours, ctx.cfg.held_max_bytes);
    let stored = recipe_id != 0 && !recipe_hash.is_empty();
    let record = if stored {
        ctx.repo.recipe_record_on(recipe_id, recipe_hash, domain).unwrap_or_else(|e| {
            warn!("Recipe #{recipe_id}: its record on {domain} could not be read, the video is held: {e:#}");
            None
        })
    } else {
        None
    };
    let wrong_before = around.resent
        || ctx.repo.job_had_wrong_video(job_id).unwrap_or_else(|e| {
            warn!("Job #{job_id}: its earlier decisions could not be read, the video is held: {e:#}");
            true
        });
    let decision = judge_repaired(&RepairEvidence {
        auto_approve: ctx.cfg.auto_approve,
        after_approvals: ctx.cfg.auto_deliver_after_approvals,
        stored_recipe: record.is_some(),
        by_model: from_llm || record.is_some_and(|r| r.by_model),
        wrong_before,
        recipe_rejected: record.is_some_and(|r| r.rejected),
        already_queued: around.already_queued,
        checks_ok: !v.checks.is_empty() && v.checks.iter().all(|c| c.ok),
        in_article: v.candidate.in_article,
        length_matched: v.checks.iter().any(|c| c.name == "length" && c.ok),
        only_verified: around.only_verified,
        ad_media: around.ad_media,
        duration_secs: v.duration_secs,
    });
    match decision {
        Decision::Auto { min_secs } => (DeliveryMode::Judged { min_secs, hold_hours, held_max_bytes }, None),
        Decision::Hold(why) => (DeliveryMode::Hold { hold_hours, held_max_bytes }, why),
    }
}

/// A repaired video is in the watchfolder without approval: score the use (not an approval),
/// and leave a job note and an audit row saying why MCR was not asked. `approvals`: the trusted
/// recipe's on the site; `None`: the evidence decided (P28.2).
fn auto_delivered(ctx: &RepairCtx, job_id: i64, recipe_id: i64, domain: &str, approvals: Option<i64>, host: &str, duration: f64) {
    if let Err(e) = ctx.repo.recipe_event(recipe_id, domain, Event::AutoDelivered, Utc::now()) {
        warn!("Job #{job_id}: the automatic delivery could not be scored: {e:#}");
    }
    let (said, reason) = match approvals {
        Some(n) => (format!("έμπιστη συνταγή ({n} εγκρίσεις στο site)"), format!("{n} MCR approvals, no rejection")),
        None => ("τα στοιχεία της σελίδας συμφωνούν".to_string(), "the page's evidence agrees, no rejection".to_string()),
    };
    note(ctx, job_id, "INFO", &format!("Παραδόθηκε χωρίς έγκριση: {said} · {host} ({})", mm_ss(duration)));
    if let Err(e) = ctx.repo.log_audit("INFO", "REPAIR", &format!("Job #{job_id}: delivered without approval by recipe #{recipe_id} on {domain} ({reason})")) {
        warn!("Job #{job_id}: the audit row could not be written: {e:#}");
    }
    info!("Job #{job_id}: delivered without approval, recipe #{recipe_id} on {domain} ({reason})");
}

/// A video that waited for the watchfolder has been delivered and its job
/// completed (P11.2a). When a trusted recipe's automatic delivery is what
/// waited (the job's latest attempt is still `auto_delivering`), it is now
/// what [`auto_delivered`] makes of a delivery that did not wait: the use is
/// scored, MCR's note and the audit row are written, and the attempt becomes
/// `auto_delivered`. The outcome changes first and only once, so a second
/// call counts nothing.
pub fn after_waiting_delivery(ctx: &RepairCtx, job_id: i64) {
    let attempt = match ctx.repo.latest_attempt(job_id) {
        Ok(Some(a)) if a.outcome.as_deref() == Some("auto_delivering") => a,
        Ok(_) => return,
        Err(e) => {
            warn!("Job #{job_id}: the repair attempt could not be read after the delivery: {e:#}");
            return;
        }
    };
    match ctx.repo.promote_attempt_auto_delivered(attempt.id) {
        Ok(true) => {}
        Ok(false) => return,
        Err(e) => {
            warn!("Job #{job_id}: the automatic delivery could not be recorded: {e:#}");
            return;
        }
    }
    let (Some(recipe_id), Some(domain)) = (attempt.recipe_id, attempt.domain.clone()) else {
        warn!("Job #{job_id}: the automatic delivery names no recipe or site; not scored");
        return;
    };
    // Fewer approvals than trust takes: the evidence decided (P28.2).
    let min = ctx.cfg.auto_deliver_after_approvals.max(1);
    let approvals = ctx.repo.recipe_site_approvals(recipe_id, &domain).ok().filter(|n| *n >= min);
    let host = attempt.held_url.as_deref().map(host_of).unwrap_or_default();
    let duration = ctx.repo.get_job(job_id).ok().flatten().map(|j| j.duration_secs).unwrap_or(0.0);
    auto_delivered(ctx, job_id, recipe_id, &domain, approvals, &host, duration);
}

/// What one held download of a verified address came to.
enum HoldStep {
    /// Held, from this address; the caller records it.
    Held { url: String },
    /// Delivered to the watchfolder without approval (only in `DeliveryMode::Deliver`).
    Delivered { url: String },
    /// Made and verified for `DeliveryMode::Deliver`, but the watchfolder did not
    /// answer: the video waits for it (P11.2a).
    Parked { url: String },
    /// Downloaded, and long: nothing was made or delivered, the desk must choose (P23.3).
    ClipWait(ClipWait),
    /// Not tried: the address or its host is no longer one to use.
    Skipped,
    /// The download failed (noted on the job).
    Failed,
    /// The job is no longer this worker's: write nothing more.
    Lost,
    /// Stop here: the repair mark could not be written, or the pipeline delivered.
    Stop,
}

/// Download one verified address through the unchanged pipeline, held for MCR
/// (the ladder's hold step and the next-candidate path share it). DNS can change
/// between the gate and now: the host must still resolve to public addresses
/// only, and the pipeline gets the gate's own address. `method` is written as the
/// job's `extraction_method` first; on a failure it is put back.
async fn hold_one(
    ctx: &RepairCtx,
    job: &Job,
    owner: &str,
    candidate_url: &str,
    referer: Option<String>,
    method: &str,
    mode: DeliveryMode,
    cancel: &CancellationToken,
) -> HoldStep {
    let job_id = job.id;
    let restore = || {
        let _ = ctx.repo.set_leased_extraction_method(job_id, owner, job.extraction_method.as_deref());
    };
    if lost(ctx, job_id, owner, cancel) {
        return HoldStep::Lost;
    }
    let host = host_of(candidate_url);
    let Ok((url, host_name)) = omni_core::net::parse_public_url(candidate_url) else {
        return HoldStep::Skipped;
    };
    // A rooted name ("host.") could miss an address pin; never used.
    if url.host_str().is_some_and(|h| h.ends_with('.')) {
        return HoldStep::Skipped;
    }
    let port = url.port_or_known_default().unwrap_or(443);
    if host_name.parse::<std::net::IpAddr>().is_err() && !ctx.env.host_is_public(&host_name, port).await {
        note(ctx, job_id, "WARN", &format!("Η αυτόματη επισκευή: το {host} δεν δείχνει πια σε δημόσια διεύθυνση, παραλείφθηκε"));
        return HoldStep::Skipped;
    }
    if lost(ctx, job_id, owner, cancel) {
        return HoldStep::Lost;
    }
    match ctx.repo.set_leased_extraction_method(job_id, owner, Some(method)) {
        Ok(true) => {}
        Ok(false) => return HoldStep::Lost,
        Err(e) => {
            warn!("Job #{job_id}: the repair method could not be noted: {e:#}");
            restore();
            return HoldStep::Stop;
        }
    }
    let mut repaired = job.clone();
    repaired.url = url.to_string();
    match ctx.env.download(repaired, owner, referer, cancel, mode).await {
        Ok(RunOutcome::Held) => HoldStep::Held { url: url.to_string() },
        Ok(RunOutcome::ClipWait(wait)) => HoldStep::ClipWait(wait),
        Ok(RunOutcome::Delivered) if mode.may_deliver() => HoldStep::Delivered { url: url.to_string() },
        Ok(RunOutcome::Delivered) => {
            // Hold never delivers; if it ever did, say so loudly and stop.
            warn!("Job #{job_id}: a held repair download reported a delivery; stopping the ladder");
            note(ctx, job_id, "ERROR", "Η αυτόματη επισκευή: απροσδόκητη παράδοση, διακόπηκε");
            restore();
            HoldStep::Stop
        }
        Err(e) => {
            if e.downcast_ref::<LeaseLost>().is_some() || lost(ctx, job_id, owner, cancel) {
                return HoldStep::Lost;
            }
            let code: ErrorCode = crate::worker::classify_pipeline_error(&e);
            let waits = code == ErrorCode::DeliveryFailed
                && ctx.repo.get_job(job_id).ok().flatten().is_some_and(|j| j.delivery_wait && j.lease_owner.as_deref() == Some(owner));
            if waits {
                info!("Job #{job_id}: the repaired video from {host} waits for the watchfolder");
                return HoldStep::Parked { url: url.to_string() };
            }
            info!("Job #{job_id}: repair download from {host} failed: {code}");
            note(ctx, job_id, "WARN", &format!("Η αυτόματη επισκευή: η λήψη από {host} απέτυχε ({})", code.as_str()));
            HoldStep::Failed
        }
    }
}

// ------------------------------------------------------- self-heal (P10.14)

/// Canary pages one probe looks at, per site.
const PROBE_MAX_PAGES: usize = 3;
/// Model calls one self-heal run may make in all, on top of the day's cap.
pub(crate) const PROBE_LLM_CALLS: u32 = 5;
/// Model calls one daytime heal may make.
pub(crate) const DAY_PROBE_LLM_CALLS: u32 = 1;
/// Pages a recipe must give a verified, matching video on before it earns any pass.
const PROBE_MIN_PAGES: usize = 2;

/// What a probe found for a broken site.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HealFound {
    pub recipe_id: i64,
    /// The recipe's full hash.
    pub recipe_hash: String,
    /// `shipped` | `admin` | `llm`.
    pub origin: String,
    /// Canary pages it gave a verified, matching video on.
    pub pages: usize,
}

/// What the overnight self-heal came to for one site.
#[derive(Debug, Clone)]
pub struct SiteHeal {
    pub domain: String,
    pub found: Option<HealFound>,
    /// `found` | `nothing` | `skipped` | `outage`.
    pub outcome: &'static str,
    pub detail: String,
}

impl SiteHeal {
    pub fn skipped(domain: &str, detail: &str) -> Self {
        Self { domain: domain.to_string(), found: None, outcome: "skipped", detail: detail.to_string() }
    }
}

/// Store a run for the admin card and the desk's morning line. Bookkeeping only.
pub fn record_report(repo: &Repository, heal: &SiteHeal, now: chrono::DateTime<Utc>) {
    let (hash, origin, pages) = match &heal.found {
        Some(f) => (Some(f.recipe_hash.as_str()), Some(f.origin.as_str()), f.pages),
        None => (None, None, 0),
    };
    let detail = Some(heal.detail.as_str()).filter(|d| !d.is_empty());
    if let Err(e) = repo.record_selfheal(&heal.domain, heal.outcome, hash, origin, pages, detail, now) {
        warn!("Self-heal: the report for {} could not be stored: {e:#}", heal.domain);
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Verdict {
    /// A verified candidate whose length matches what the canary delivered.
    Hit,
    /// It ran on a complete page and conclusively found nothing.
    Miss,
}

/// What each recipe did on each canary page, in page order.
#[derive(Default)]
struct Tally {
    order: Vec<i64>,
    /// id -> (full hash, origin).
    meta: HashMap<i64, (String, String)>,
    events: Vec<(i64, Verdict)>,
    /// id -> its state on the site before this run (`None`: no row yet).
    before: HashMap<i64, Option<SiteState>>,
    /// id -> the `skip_pattern`s of the addresses it was counted with: one video is one page.
    counted_with: HashMap<i64, Vec<(String, f64)>>,
    /// Pages of this site that got the model rung (at most one per run).
    llm_pages: usize,
}

impl Tally {
    /// Count a hit unless the recipe was already counted with the same video.
    /// The same video is the same host and path with a length within max(3 s, 5 %); a query
    /// that only tells two videos apart by their length still gives two pages.
    fn add_hit(&mut self, id: i64, hash: &str, origin: &str, url: &str, secs: f64) -> bool {
        let key = omni_core::urlnorm::skip_pattern(url).unwrap_or_else(|| url.to_string());
        let seen = self.counted_with.entry(id).or_default();
        if seen.iter().any(|(k, d)| *k == key && (secs - d).abs() <= (d * 0.05).max(3.0)) {
            return false;
        }
        seen.push((key, secs));
        self.add(id, hash, origin, Verdict::Hit);
        true
    }

    fn add(&mut self, id: i64, hash: &str, origin: &str, v: Verdict) {
        if !self.meta.contains_key(&id) {
            self.order.push(id);
            self.meta.insert(id, (hash.to_string(), origin.to_string()));
        }
        self.events.push((id, v));
    }
    fn hits(&self, id: i64) -> usize {
        self.events.iter().filter(|(i, v)| *i == id && *v == Verdict::Hit).count()
    }
}

/// What the recipes gave on one canary page.
#[derive(Default)]
struct PageAcc {
    cands: Vec<Candidate>,
    /// (recipe id, address) for every address a recipe produced.
    produced: Vec<(i64, String)>,
    misses: Vec<i64>,
}

fn probe_take(acc: &mut PageAcc, prior: &Prior, r: &RankedRecipe, page: &PageSnapshot, outcome: RecipeOutcome) {
    match outcome {
        RecipeOutcome::Media { url, referer } => {
            let url = omni_core::net::parse_public_url(&url).map(|(u, _)| u.to_string()).unwrap_or(url);
            // Videos MCR called wrong on this site are never offered, and give no event.
            if prior.skipped(&url) {
                return;
            }
            if !acc.cands.iter().any(|c| c.url == url && c.referer == referer) {
                let (position, in_article) = player_for(page, &url);
                acc.cands.push(Candidate { url: url.clone(), referer, origin: format!("recipe:{}", hash8(&r.hash)), position, in_article });
            }
            acc.produced.push((r.id, url));
        }
        RecipeOutcome::NeedsLivePage => {}
        // Not the recipe's fault: another evaluation held the permit, or time ran out.
        RecipeOutcome::Rejected(why) if why == "busy" || why == "deadline exceeded" => {}
        RecipeOutcome::NoValue { .. } | RecipeOutcome::Rejected(_) => acc.misses.push(r.id),
    }
}

/// Does this verified video count for a canary page? With the length the
/// canary's own job delivered, it must match within max(3 s, 5 %); with none
/// known, the gate must have matched a length the page itself states.
fn duration_counts(v: &Verified, delivered: Option<f64>) -> bool {
    match delivered.filter(|d| *d > 0.0) {
        Some(d) => (v.duration_secs - d).abs() <= (d * 0.05).max(3.0),
        None => v.checks.iter().any(|c| c.name == "length" && c.ok),
    }
}

/// The length the canary's original job delivered; `None` when not known.
fn delivered_secs(repo: &Repository, domain: &str, url: &str) -> Option<f64> {
    let row = repo.list_canaries_for(domain).ok()?.into_iter().find(|c| c.url == url)?;
    let job = repo.get_job(row.job_id?).ok().flatten()?;
    Some(job.video_secs()).filter(|s| *s > 0.0)
}

/// The overnight self-heal for one broken site (P10.14): the recipe rung and,
/// when allowed, the model rung on up to three canary pages, **probe only**:
/// nothing is downloaded, held or delivered, no job and no repair attempt is
/// created. A recipe that gives a verified video of the right length on at
/// least two pages earns a `CanaryPass` for each (so it becomes active, or a
/// recipe suspended as `failing` is lifted); one that ran on a complete page
/// and conclusively missed earns a `CanaryFail`. One counted page records no
/// pass at all: a single page is not proof. Inconclusive pages (an incomplete
/// look, a timeout, a busy evaluation, the budget) record nothing. A recipe
/// suspended as `rejected` is never tried, nor steps MCR barred, nor addresses
/// MCR called a wrong video.
#[cfg(test)]
pub async fn probe_site(
    ctx: &RepairCtx,
    domain: &str,
    pages: &[String],
    now: chrono::DateTime<Utc>,
    deadline: Instant,
) -> SiteHeal {
    probe_site_with(ctx, domain, pages, now, deadline, &AtomicU32::new(PROBE_LLM_CALLS)).await
}

/// [`probe_site`] with the model calls left to this self-heal run, shared by its sites.
pub async fn probe_site_with(
    ctx: &RepairCtx,
    domain: &str,
    pages: &[String],
    now: chrono::DateTime<Utc>,
    deadline: Instant,
    llm_left: &AtomicU32,
) -> SiteHeal {
    if ctx.cfg.mode == RepairMode::Off {
        return SiteHeal::skipped(domain, "repair off");
    }
    let pages = &pages[..pages.len().min(PROBE_MAX_PAGES)];
    if pages.is_empty() {
        return SiteHeal::skipped(domain, "no canary pages");
    }
    let skips = match ctx.repo.repair_skip_patterns(domain, now) {
        Ok(v) => v,
        Err(e) => {
            warn!("Self-heal: the skip list of {domain} could not be read: {e:#}");
            return SiteHeal::skipped(domain, "store unreadable");
        }
    };
    let prior = Prior { skips, ..Default::default() };
    let mut tally = Tally::default();
    let mut complete = 0usize;
    for url in pages {
        if Instant::now() >= deadline {
            break;
        }
        let page_deadline = (Instant::now() + ctx.cfg.budget).min(deadline);
        let delivered = delivered_secs(&ctx.repo, domain, url);
        if probe_page(ctx, domain, url, delivered, &prior, now, page_deadline, llm_left, &mut tally).await {
            complete += 1;
        }
    }

    // A recipe with any conclusive miss in this run gets only its CanaryFail events: a
    // pass between two fails would reset the streak anyway. Passes only with enough
    // pages; the site's heal is `found` only when the last event left the recipe active
    // and it was not active here before this run.
    let mut found = None;
    for &id in &tally.order {
        let hits = tally.hits(id);
        let missed = tally.events.iter().any(|(i, v)| *i == id && *v == Verdict::Miss);
        let passes = !missed && hits >= PROBE_MIN_PAGES;
        let mut last = None;
        for (_, verdict) in tally.events.iter().filter(|(i, _)| *i == id) {
            let event = match verdict {
                Verdict::Hit if passes => Event::CanaryPass,
                Verdict::Hit => continue,
                Verdict::Miss => Event::CanaryFail,
            };
            match ctx.repo.recipe_event(id, domain, event, now) {
                Ok(row) => last = Some(row),
                Err(e) => warn!("recipe #{id}: could not record the canary result on {domain}: {e:#}"),
            }
        }
        let was_active = tally.before.get(&id).copied().flatten() == Some(SiteState::Active);
        if passes && !was_active && found.is_none() && last.is_some_and(|row| row.state == SiteState::Active) {
            let (hash, origin) = tally.meta[&id].clone();
            found = Some(HealFound { recipe_id: id, recipe_hash: hash, origin, pages: hits });
        }
    }
    let (outcome, detail) = match (&found, complete) {
        (Some(_), _) => ("found", String::new()),
        (None, 0) => ("skipped", "no canary page could be looked at".to_string()),
        (None, n) => ("nothing", format!("{n} page(s) looked at")),
    };
    info!("Self-heal: {domain}: {outcome} ({complete} of {} page(s) looked at)", pages.len());
    SiteHeal { domain: domain.to_string(), found, outcome, detail }
}

/// One canary page: the page look, the recipes (passive, then the one live
/// load), the gate, and the model rung when no recipe verified. Adds what each
/// recipe did to `tally`. `true` when the page look was complete.
async fn probe_page(
    ctx: &RepairCtx,
    domain: &str,
    url: &str,
    delivered: Option<f64>,
    prior: &Prior,
    now: chrono::DateTime<Utc>,
    deadline: Instant,
    llm_left: &AtomicU32,
    tally: &mut Tally,
) -> bool {
    let env = &ctx.env;
    let tokio_deadline = tokio::time::Instant::from_std(deadline);
    let secs = deadline.saturating_duration_since(Instant::now()).as_secs().clamp(1, DIAGNOSE_SECS);
    let seen = tokio::time::timeout_at(tokio_deadline, env.diagnose(url, secs)).await.ok().flatten();
    let Some(snap) = seen.filter(|s| s.html.is_some()) else {
        return false;
    };
    let family = omni_browser::player_family(&snap);
    let ranked = match ctx.repo.recipes_for_canary(domain, family, now) {
        Ok(r) => r,
        Err(e) => {
            warn!("Self-heal: the recipe store could not be read: {e:#}");
            return false;
        }
    };
    for r in &ranked {
        tally.before.entry(r.id).or_insert(r.site_state);
    }
    let mut acc = PageAcc::default();
    let mut live: Vec<(&RankedRecipe, Recipe)> = Vec::new();
    // One batch on one parse of the page (P17.36).
    let snap = Arc::new(snap);
    if Instant::now() < deadline {
        let parsed: Vec<Option<Recipe>> = ranked.iter().map(|r| Recipe::from_json(&r.recipe_json).ok()).collect();
        let refs: Vec<&Recipe> = parsed.iter().flatten().collect();
        let mut runs = recipe::run_many(&refs, Arc::clone(&snap), env.fetcher(), RECIPE_SLICE, deadline).await.into_iter();
        for (r, p) in ranked.iter().zip(parsed) {
            let Some(p) = p else {
                acc.misses.push(r.id);
                continue;
            };
            let Some(run) = runs.next() else { break };
            if run.outcome == RecipeOutcome::NeedsLivePage {
                live.push((r, p));
            } else if run.elapsed.is_some() {
                probe_take(&mut acc, prior, r, &snap, run.outcome);
            }
        }
    }

    // The one live page load of this page, with the gate's share of the budget kept.
    let mut live_facts: Option<GateFacts> = None;
    let mut live_tried = false;
    let left = deadline.saturating_duration_since(Instant::now());
    if let (Some((first, _)), true) = (live.first(), left >= LIVE_MIN_LEFT + GATE_RESERVE) {
        let actions = Recipe::from_json(&first.recipe_json).map(|p| recipe::live_actions(&p)).unwrap_or_default();
        let key = recipe::action_key(&actions);
        let (cap_secs, allowance) = env.live_limits();
        let live_secs = (left - GATE_RESERVE).as_secs().min(cap_secs).max(1);
        live_tried = true;
        let wait_until = (Instant::now() + Duration::from_secs(live_secs) + allowance).min(deadline);
        let seen = tokio::time::timeout_at(tokio::time::Instant::from_std(wait_until), env.live_snapshot(url, &actions, live_secs))
            .await
            .ok()
            .flatten();
        if let Some((lsnap, run, _)) = seen {
            if run == LiveRun::Missing {
                for (r, parsed) in &live {
                    if recipe::action_key(&recipe::live_actions(parsed)) == key {
                        acc.misses.push(r.id);
                    }
                }
            }
            if run == LiveRun::Complete {
                live_facts = Some(gate_facts(&lsnap, domain));
                for (r, parsed) in &live {
                    if recipe::action_key(&recipe::live_actions(parsed)) != key || Instant::now() >= deadline {
                        continue;
                    }
                    let slice = (Instant::now() + RECIPE_SLICE).min(deadline);
                    let outcome = recipe::run_after_live(parsed, &lsnap, env.fetcher(), slice).await;
                    probe_take(&mut acc, prior, r, &lsnap, outcome);
                }
            }
        }
    }

    // The gate, for every candidate.
    let mut facts = gate_facts(&snap, domain);
    if let Some(lf) = live_facts {
        facts.observed_hosts.extend(lf.observed_hosts);
        facts.ad_media.extend(lf.ad_media);
    }
    let PageAcc { cands, produced, misses } = acc;
    let (verified, rejected) = if cands.is_empty() {
        (Vec::new(), Vec::new())
    } else {
        let is_ad = |u: &str| env.is_ad(u);
        if env.allow_loopback() {
            repair_gate::verify_allowing_loopback_for_tests(cands, &facts, &is_ad, env.prober(), env.resolver(), deadline).await
        } else {
            repair_gate::verify(cands, &facts, &is_ad, env.prober(), env.resolver(), deadline).await
        }
    };
    for id in misses {
        record_verdict(tally, &ranked, id, Verdict::Miss);
    }
    let mut ids: Vec<i64> = Vec::new();
    for (id, _) in &produced {
        if !ids.contains(id) {
            ids.push(*id);
        }
    }
    let mut hit_any = false;
    for id in ids {
        let mine: Vec<&String> = produced.iter().filter(|(i, _)| *i == id).map(|(_, u)| u).collect();
        let good = verified.iter().find(|v| mine.contains(&&v.candidate.url) && duration_counts(v, delivered));
        let any_verified = mine.iter().any(|u| verified.iter().any(|v| &&v.candidate.url == u));
        if let Some(v) = good {
            // The same clip on every page (a sidebar video) is one page, not several.
            hit_any = true;
            if let Some(r) = ranked.iter().find(|r| r.id == id) {
                tally.add_hit(id, &r.hash, r.origin.as_str(), &v.candidate.url, v.duration_secs);
            }
        } else if !any_verified
            && mine.iter().all(|u| rejected.iter().find(|x| &&x.candidate.url == u).is_some_and(|x| x.is_conclusive()))
        {
            record_verdict(tally, &ranked, id, Verdict::Miss);
        }
        // A verified video of the wrong length, a candidate the gate never looked at, or
        // one that ran out of time: not counted either way.
    }

    // The model rung, only when no recipe gave a verified video here. There is no
    // held video on a canary page, so this is the one place a model recipe is stored
    // without a hold: only one that passed every keeping rule of the ladder (it
    // reproduces the address, depends on the page, follows its item, is not barred),
    // and only for a video of the right length.
    // At most one page per site, and at most PROBE_LLM_CALLS calls per run in all.
    let calls_left = llm_left.load(Ordering::SeqCst) as usize;
    if verified.is_empty() && !hit_any && ctx.cfg.llm.active() && tally.llm_pages == 0 && calls_left > 0 {
        tally.llm_pages += 1;
        let tried: Vec<String> = produced.iter().map(|(_, u)| u.clone()).collect();
        let mut stats = LlmStats::default();
        let flow = tokio::time::timeout_at(
            tokio::time::Instant::from_std(deadline + GRACE),
            llm_rung(ctx, NO_JOB, "", url, domain, &snap, &tried, prior, &CancellationToken::new(), deadline, live_tried, calls_left.min(LLM_MAX_ROUNDS), false, &mut stats),
        )
        .await;
        let spent = u32::try_from(stats.calls).unwrap_or(u32::MAX);
        let _ = llm_left.try_update(Ordering::SeqCst, Ordering::SeqCst, |n| Some(n.saturating_sub(spent)));
        if stats.calls > 0 {
            info!("Self-heal: {domain}: model rung, {} round(s), {} call(s)", stats.rounds, stats.calls);
        }
        if let Ok(LlmFlow::Verified(v)) = flow {
            for ver in v.verified.iter().filter(|x| duration_counts(x, delivered)) {
                let Some(rec) = v.found.get(&ver.candidate.url).and_then(|l| l.recipe.as_ref()) else { continue };
                if let Some((id, hash)) = store_llm_recipe(ctx, domain, &snap, rec) {
                    tally.before.entry(id).or_insert(None);
                    tally.add_hit(id, &hash, "llm", &ver.candidate.url, ver.duration_secs);
                    break;
                }
            }
        }
    }
    true
}

/// Put one recipe's verdict on this page into the tally, with its hash and origin.
fn record_verdict(tally: &mut Tally, ranked: &[RankedRecipe], id: i64, v: Verdict) {
    if let Some(r) = ranked.iter().find(|r| r.id == id) {
        tally.add(id, &r.hash, r.origin.as_str(), v);
    }
}

/// The admin's «Test URL» (P10.15b): the normal path and the ladder, nothing downloaded.
#[path = "repair_dry.rs"]
mod dry;
pub use dry::AdminTester;

#[cfg(test)]
#[path = "repair_tests.rs"]
mod tests;
