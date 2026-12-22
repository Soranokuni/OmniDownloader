use omni_core::config::AppConfig;
use omni_core::repository::Repository;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use tokio::sync::{RwLock, Semaphore};

use crate::ratelimit::LoginRateLimiter;

/// What «Run now» on the admin's Sites card got (P10.15a).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunNow {
    /// The check runs in the background.
    Started,
    /// Another canary run, or the yt-dlp update, holds the lock.
    Busy,
    /// The site was started less than the cooldown ago; this many seconds remain.
    Cooldown(u64),
}

/// Starts one canary check of a site (and the self-heal when it is broken and
/// repair is on). The daemon implements it; the web crate cannot see the canary
/// code. Never waits for the check.
pub trait SiteRunner: Send + Sync {
    fn run_now(&self, domain: &str) -> RunNow;
}

/// Why a Test URL run did not happen (P10.15b).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TestUrlError {
    /// Another test is running; only one at a time in the process.
    Busy,
    /// The address may not be tested; the reason is short and names no path.
    Refused(String),
}

pub type TestUrlFuture<'a> =
    std::pin::Pin<Box<dyn std::future::Future<Output = Result<serde_json::Value, TestUrlError>> + Send + 'a>>;

/// The admin's «Test URL»: a dry run of the normal path and the repair ladder
/// on one address. The daemon implements it; the web crate cannot see the repair
/// code. Nothing is downloaded, queued or delivered.
pub trait UrlTester: Send + Sync {
    fn test_url<'a>(&'a self, url: &'a str, use_llm: bool) -> TestUrlFuture<'a>;
}

pub type CookieTestFuture<'a> =
    std::pin::Pin<Box<dyn std::future::Future<Output = Result<(bool, String), String>> + Send + 'a>>;

/// The admin's cookie-jar «Test» (P3.5): runs yt-dlp with the site's jar on a
/// sample link and stores the outcome. The daemon implements it (it knows where
/// yt-dlp is). `Ok((ok, detail))`; `Err` is a reason the test could not start.
pub trait CookieTester: Send + Sync {
    fn test<'a>(&'a self, domain: &'a str, url: &'a str) -> CookieTestFuture<'a>;
}

/// What the Benchmarks card's «Start» asks for (P6.4).
pub struct BenchRequest {
    pub mode: omni_core::benchmark::Mode,
    /// Target numbers, already checked against the corpus.
    pub targets: Vec<i64>,
    pub parallel: u32,
    /// Run although a job is running.
    pub force: bool,
}

/// Why a benchmark run did not start.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BenchStartError {
    /// A job is running, or another run is; the reason is short and names no address.
    Refused(String),
    /// Anything else (the database); the reason is logged, not shown.
    Failed,
}

/// Starts a benchmark run in the background and returns its id. The daemon
/// implements it (it knows where the tools are); the web crate cannot see the
/// runner. Never waits for the run.
pub trait BenchmarkStarter: Send + Sync {
    fn start(&self, request: BenchRequest) -> Result<i64, BenchStartError>;
}

/// What `/metrics` reads at scrape time besides the state (P6.5). The disk
/// figures come from [`AppState::disks`] (P17.12).
#[derive(Debug, Clone)]
pub struct MetricsSources {
    /// The configured number of workers.
    pub workers_max: usize,
}

#[derive(Clone)]
pub struct AppState {
    pub repo: Repository,
    pub config: Arc<RwLock<AppConfig>>,
    pub config_path: PathBuf,
    /// config.json as this daemon read it at start or an unattended save left
    /// it (P22.6): such a save changes no file an operator edited meanwhile.
    pub config_file_seen: Arc<std::sync::Mutex<Vec<u8>>>,
    /// Live-update bus shared with the worker side (P1.10); `/api/events` streams it.
    pub events: omni_core::events::EventBus,
    /// Shared across every request, so the counters are global to the process
    /// rather than per connection.
    pub login_limiter: Arc<LoginRateLimiter>,
    /// The encrypted secret store (plan P2.6).
    ///
    /// The panel can say whether a secret is *set* and can replace it; there
    /// is deliberately no route that reads one back out, so a compromised
    /// admin session cannot exfiltrate the mailbox password — only overwrite
    /// it, which is loud.
    pub secrets: Arc<omni_core::secrets::SecretStore>,
    /// Live subsystem health (plan P6.2).
    ///
    /// Written by the subsystems as they run and read by the status endpoints,
    /// so the panel reflects what actually happened rather than what a probe
    /// fired at page-load time would say.
    pub health: omni_core::health::HealthState,
    /// Whether the listener actually serves HTTPS.
    ///
    /// Drives the `Secure` cookie attribute. It is a property of the running
    /// listener, not of config alone: marking a cookie `Secure` on a
    /// plain-HTTP deployment means the browser never sends it back, which
    /// presents to operators as "login does nothing".
    pub tls_enabled: bool,
    /// The LLM assist in use, shared with the mail watcher: saving LLM
    /// settings in the admin panel swaps it without a restart (plan P4.22).
    pub llm: omni_email::assist::LiveAssist,
    /// The mail settings the watcher reads with: saving the mail settings swaps
    /// them without a restart (P11.11c), and a tool update asks for the mail
    /// given up on to be read again (P11.11b). `None` in tests that have none;
    /// a save then says a restart is needed.
    pub mail: Option<omni_email::watcher::LiveMail>,
    /// The watchfolder and archive the daemon delivers with (P13.2): a save
    /// swaps them between jobs. `None` in tests that have none; a save then
    /// says a restart is needed.
    pub delivery: Option<crate::admin_delivery::LiveDelivery>,
    /// Carries out «Επανεκκίνηση υπηρεσίας» (P13.2); `None` outside the Windows service.
    pub restarter: Option<Arc<dyn crate::admin_delivery::ServiceRestarter>>,
    /// Set while a restart is under way (P13.2b): a second request starts no
    /// second helper and no second stop.
    pub restarting: Arc<std::sync::atomic::AtomicBool>,
    /// One diagnostics package at a time (P13.8b); held until its file is written.
    pub diagnostics_lock: Arc<tokio::sync::Mutex<()>>,
    /// Jobs a worker is still busy with; a retry waits until it has stopped
    /// (plan P7.20). Shared with the worker pool by the daemon.
    pub busy_jobs: omni_core::busy::BusyJobs,
    /// The daemon's temp directory, where `held/{id}` keeps a video waiting
    /// for approval (P10.5). `None` in tests that have none: a rejection then
    /// leaves the directory to the sweep.
    pub temp_dir: Option<PathBuf>,
    /// The canary runner behind «Run now» (P10.15a); `None` in tests that have none.
    pub site_runner: Option<Arc<dyn SiteRunner>>,
    /// The dry-run tester behind the admin's «Test URL» (P10.15b); `None` in tests that have none.
    pub url_tester: Option<Arc<dyn UrlTester>>,
    /// The cookie-jar tester behind the Cookies card (P3.5); `None` in tests that have none.
    pub cookie_tester: Option<Arc<dyn CookieTester>>,
    /// The benchmark runner behind the Benchmarks card (P6.4); `None` in tests that have none.
    pub benchmark_starter: Option<Arc<dyn BenchmarkStarter>>,
    /// The log redactor: an uploaded jar's values join it at once (P3.5).
    pub redactions: Option<omni_core::logging::Redactions>,
    /// The update gate the worker pool holds a pass on; a tool swap waits for it to drain (P9.3).
    pub update_gate: omni_core::update_gate::UpdateGate,
    /// The one running tool install, how each ended, and the hash cache (P9.3).
    pub tool_installer: omni_core::dependencies::ToolInstaller,
    /// Where pinned archives come from; HTTP in the daemon, bytes in tests.
    pub tool_fetcher: Arc<dyn omni_core::dependencies::Fetcher>,
    /// The daemon's `bin/`, anchored to the install dir; `None` in tests, where the config dir is used.
    pub bin_dir: Option<PathBuf>,
    /// Tools that were not in `bin/` when the daemon started: it cached a fallback path for them,
    /// so a new install is only used after a restart.
    pub tools_missing_at_start: Arc<Vec<String>>,
    /// Tool paths `config.json` set, as the daemon resolved them at start-up (name -> path).
    pub tool_overrides: Arc<std::collections::HashMap<String, PathBuf>>,
    /// The canary run lock: a canary's yt-dlp starts without a gate pass, so a yt-dlp or
    /// Deno swap holds it too, as the nightly task does. `None` in tests that have none.
    pub canary_lock: Option<Arc<tokio::sync::Mutex<()>>>,
    /// The Prometheus recorder's handle behind `GET /metrics` (P6.5); `None` when
    /// `metrics.enabled` is off, and the route is then a 404.
    pub metrics: Option<metrics_exporter_prometheus::PrometheusHandle>,
    /// The worker count the scrape reads; `None` in tests that have none.
    pub metrics_sources: Option<Arc<MetricsSources>>,
    /// True while the first-run `admin` / `Admin` account still logs in with that
    /// password (P2.14). A session of that account is then limited to changing
    /// its password and creating a user. Cached: an Argon2 check per request
    /// would be a denial-of-service lever. Recomputed by [`Self::refresh_default_admin`]
    /// wherever a password or account changes.
    pub default_admin_live: Arc<AtomicBool>,
    /// The `Host` values the panel answers to (P2.17). `None` means the check is off, which only a
    /// test harness building the router directly leaves; `WebServer::run` installs one.
    pub allowed_hosts: Option<Arc<crate::middleware::AllowedHosts>>,
    /// At most [`ARGON_CONCURRENCY`] Argon2 jobs run at once (P2.18): each takes 64 MiB and
    /// about a core, so an unbounded burst of logins would starve the runtime and the box.
    pub argon_permits: Arc<Semaphore>,
    /// How many password verifications the login path has started. Test-visible: proves
    /// a burst was stopped by the limiter before it reached Argon2, without timing.
    pub password_checks: Arc<AtomicUsize>,
    /// The repair mode the workers read at each job (P11.9): the switch to
    /// `hold` sets it together with config.json, so no restart is needed.
    pub repair_mode: omni_core::config::LiveRepairMode,
    /// The performance settings the engine reads at each encode (P22.6).
    pub performance: omni_core::config::LivePerformance,
    /// `clip.ask_over_mins` as the engine reads it for each video (P23.3).
    pub clip: omni_core::config::LiveClip,
    /// What the desk watches of a long video's source (P23.3); `None` in tests that have none.
    pub previews: Option<omni_broadcast::source_preview::SourcePreviews>,
    /// The speed test and the encoder slots; `None` in tests that have none: a
    /// new number of encodes at once then waits for a restart.
    pub speed: Option<crate::admin_performance::Performance>,
    /// The MCR desks connected to `/api/events?desk=1` (P11.10): a held video's approval
    /// clock runs only while one has been connected. Shared with the reaper.
    pub desks: omni_core::held::DeskPresence,
    /// The free space of temp, the watchfolder and the archive as the daemon's
    /// sampler last read it (P17.12): the status route and `/metrics` never ask
    /// a volume themselves. Empty in tests that record none.
    pub disks: omni_core::disk_watch::DiskWatch,
    /// The Email tab's entries, built at most once every few seconds and
    /// shared by every desk and by the settlement poll (P17.32).
    pub inbox: crate::inbox_cache::InboxCache,
}

/// Concurrent Argon2 hash/verify jobs the panel allows.
pub const ARGON_CONCURRENCY: usize = 2;

impl AppState {
    pub fn new(repo: Repository, config: AppConfig, config_path: PathBuf) -> Self {
        let limiter = LoginRateLimiter::new(
            config.security.login_rate_limit_per_5min,
            config.security.login_rate_limit_per_account_hour,
        );
        let tls_enabled = config.tls.is_enabled();
        let repair_mode = omni_core::config::LiveRepairMode::new(config.repair.mode);
        let performance = omni_core::config::LivePerformance::new(config.performance);
        let clip = omni_core::config::LiveClip::new(config.clip);
        // One Argon2 check, and only when an `admin` account exists.
        let default_admin_live = Arc::new(AtomicBool::new(repo.default_admin_still_works()));
        let llm = omni_email::assist::LiveAssist::new(omni_email::assist::Assist::from_config(&config));
        // Tests and callers that do not configure secrets get a store rooted
        // beside the config; the daemon replaces it with the real one.
        let default_store = omni_core::secrets::SecretStore::new(
            config_path
                .parent()
                .unwrap_or_else(|| std::path::Path::new("."))
                .join("data")
                .join("secrets.bin"),
        );
        Self {
            repo,
            config: Arc::new(RwLock::new(config)),
            config_file_seen: Arc::new(std::sync::Mutex::new(std::fs::read(&config_path).unwrap_or_default())),
            config_path,
            events: omni_core::events::EventBus::new(),
            login_limiter: Arc::new(limiter),
            secrets: Arc::new(default_store),
            health: omni_core::health::HealthState::new(),
            tls_enabled,
            llm,
            mail: None,
            delivery: None,
            restarter: None,
            restarting: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            diagnostics_lock: Arc::new(tokio::sync::Mutex::new(())),
            busy_jobs: omni_core::busy::BusyJobs::new(),
            temp_dir: None,
            site_runner: None,
            url_tester: None,
            cookie_tester: None,
            benchmark_starter: None,
            redactions: None,
            update_gate: omni_core::update_gate::UpdateGate::new(),
            tool_installer: omni_core::dependencies::ToolInstaller::new(),
            tool_fetcher: Arc::new(omni_core::dependencies::HttpFetcher),
            bin_dir: None,
            tools_missing_at_start: Arc::new(Vec::new()),
            tool_overrides: Arc::new(std::collections::HashMap::new()),
            canary_lock: None,
            metrics: None,
            metrics_sources: None,
            default_admin_live,
            allowed_hosts: None,
            argon_permits: Arc::new(Semaphore::new(ARGON_CONCURRENCY)),
            password_checks: Arc::new(AtomicUsize::new(0)),
            repair_mode,
            performance,
            clip,
            previews: None,
            speed: None,
            desks: omni_core::held::DeskPresence::new(),
            disks: omni_core::disk_watch::DiskWatch::new(),
            inbox: crate::inbox_cache::InboxCache::new(),
        }
    }

    /// Share the daemon's disk sampler figures (P17.12).
    pub fn with_disk_watch(mut self, disks: omni_core::disk_watch::DiskWatch) -> Self {
        self.disks = disks;
        self
    }

    /// Share the reaper's count of connected desks (P11.10).
    pub fn with_desks(mut self, desks: omni_core::held::DeskPresence) -> Self {
        self.desks = desks;
        self
    }

    /// Share the workers' repair mode (P11.9).
    pub fn with_repair_mode(mut self, mode: omni_core::config::LiveRepairMode) -> Self {
        self.repair_mode = mode;
        self
    }

    /// The previews of kept sources (P23.3).
    pub fn with_previews(mut self, previews: omni_broadcast::source_preview::SourcePreviews) -> Self {
        self.previews = Some(previews);
        self
    }

    /// Share the engine's long-video limit (P23.3).
    pub fn with_clip(mut self, live: omni_core::config::LiveClip) -> Self {
        self.clip = live;
        self
    }

    /// Share the engine's performance settings, its encoder slots and the
    /// speed test (P22.6).
    pub fn with_performance(
        mut self,
        live: omni_core::config::LivePerformance,
        test: Arc<omni_broadcast::speed_test::SpeedTest>,
    ) -> Self {
        self.performance = live;
        self.speed = Some(crate::admin_performance::Performance::new(test));
        self
    }

    /// Run `f` (anything that hashes or verifies a password) on the blocking pool, behind the
    /// Argon2 semaphore. The permit is held only while `f` runs.
    pub async fn argon<T, F>(&self, f: F) -> T
    where
        T: Send + 'static,
        F: FnOnce(AppState) -> T + Send + 'static,
    {
        let permit = Arc::clone(&self.argon_permits)
            .acquire_owned()
            .await
            .expect("the Argon2 semaphore is never closed");
        let state = self.clone();
        // The permit travels into the job: if the request is dropped (client
        // disconnect) the job keeps running, and so must its permit.
        match tokio::task::spawn_blocking(move || {
            let _permit = permit;
            f(state)
        })
        .await
        {
            Ok(v) => v,
            Err(e) if e.is_panic() => std::panic::resume_unwind(e.into_panic()),
            Err(e) => panic!("Argon2 task cancelled: {e}"),
        }
    }

    /// Verify a password off the runtime, bounded.
    pub async fn verify_password(&self, password: String, hash: String) -> bool {
        self.argon(move |s| {
            s.password_checks.fetch_add(1, Ordering::Relaxed);
            omni_core::auth::verify_password(&password, &hash)
        })
        .await
    }

    /// Verify a login password and, when it is right but the stored hash is below the current
    /// Argon2 parameters, rewrite the hash (P2.18). A legacy hash verifies several times faster
    /// than the dummy, so leaving one would let a fast refusal tell that the account exists.
    pub async fn verify_and_upgrade(&self, user_id: i64, password: String, hash: String) -> bool {
        self.argon(move |s| {
            s.password_checks.fetch_add(1, Ordering::Relaxed);
            if !omni_core::auth::verify_password(&password, &hash) {
                return false;
            }
            if omni_core::auth::needs_rehash(&hash) {
                match omni_core::auth::hash_password(&password)
                    .and_then(|new| s.repo.upgrade_password_hash(user_id, &hash, &new))
                {
                    Ok(true) => tracing::info!(user_id, "Password hash upgraded to the current Argon2 parameters"),
                    Ok(false) => tracing::info!(user_id, "Password hash changed concurrently; not upgraded"),
                    Err(e) => tracing::warn!(user_id, error = ?e, "Password hash upgrade failed"),
                }
            }
            true
        })
        .await
    }

    /// Burn the cost of one verification against the dummy hash and discard it, so an unknown
    /// or inactive account takes as long to refuse as a wrong password does.
    pub async fn verify_dummy(&self) {
        let _ = self
            .verify_password("dummy".to_string(), omni_core::auth::DUMMY_PASSWORD_HASH.to_string())
            .await;
    }

    /// [`Self::refresh_default_admin`] off the runtime, bounded.
    pub async fn refresh_default_admin_blocking(&self) {
        self.argon(|s| s.refresh_default_admin()).await;
    }

    /// Whether this session's account is the first-run default one while its
    /// default password still works (P2.14).
    pub fn default_admin_locks(&self, user: &omni_core::models::User) -> bool {
        self.default_admin_live.load(Ordering::Relaxed)
            && user.email.eq_ignore_ascii_case(omni_core::repository::DEFAULT_ADMIN_LOGIN)
    }

    /// At daemon start: while the default password is live, end every session of
    /// the default account, so one opened from the network before the loopback-only
    /// rule existed does not survive the upgrade. Returns how many ended.
    pub fn end_default_admin_sessions(&self) -> usize {
        if !self.default_admin_live.load(Ordering::Relaxed) {
            return 0;
        }
        let ended = match self.repo.get_user_by_email(omni_core::repository::DEFAULT_ADMIN_LOGIN) {
            Ok(Some(u)) => self.repo.delete_sessions_for_user(u.id).unwrap_or(0),
            _ => 0,
        };
        if ended > 0 {
            tracing::info!(ended, "Ended sessions of the first-run account (default password still live)");
        }
        ended
    }

    /// Recompute the cached flag, and the `accounts` health line with it (one
    /// Argon2 check). Call after every password or account change.
    pub fn refresh_default_admin(&self) {
        let live = omni_core::selftest::check_default_admin(&self.repo, &self.health);
        self.default_admin_live.store(live, Ordering::Relaxed);
    }

    /// The `Host` allowlist (built once; tests inject their own).
    pub fn with_allowed_hosts(mut self, hosts: crate::middleware::AllowedHosts) -> Self {
        self.allowed_hosts = Some(Arc::new(hosts));
        self
    }

    /// Where held videos live, so a rejection can remove its file now.
    pub fn with_temp_dir(mut self, temp_dir: PathBuf) -> Self {
        self.temp_dir = Some(temp_dir);
        self
    }

    /// The canary runner for the Sites card's «Run now».
    pub fn with_site_runner(mut self, runner: Arc<dyn SiteRunner>) -> Self {
        self.site_runner = Some(runner);
        self
    }

    /// The dry-run tester for the admin's «Test URL».
    pub fn with_url_tester(mut self, tester: Arc<dyn UrlTester>) -> Self {
        self.url_tester = Some(tester);
        self
    }

    /// The cookie-jar tester for the Cookies card's «Test».
    pub fn with_cookie_tester(mut self, tester: Arc<dyn CookieTester>) -> Self {
        self.cookie_tester = Some(tester);
        self
    }

    /// The benchmark runner for the Benchmarks card.
    pub fn with_benchmark_starter(mut self, starter: Arc<dyn BenchmarkStarter>) -> Self {
        self.benchmark_starter = Some(starter);
        self
    }

    /// Share the worker pool's update gate, so a tool swap waits for running jobs.
    pub fn with_update_gate(mut self, gate: omni_core::update_gate::UpdateGate) -> Self {
        self.update_gate = gate;
        self
    }

    /// The daemon's `bin/` directory and the tools it found missing at start-up.
    pub fn with_tool_dirs(mut self, bin_dir: PathBuf, missing_at_start: Vec<String>) -> Self {
        self.bin_dir = Some(bin_dir);
        self.tools_missing_at_start = Arc::new(missing_at_start);
        self
    }

    /// The tool paths `config.json` sets, which the daemon runs instead of `bin/`.
    pub fn with_tool_overrides(mut self, overrides: Vec<(String, PathBuf)>) -> Self {
        self.tool_overrides = Arc::new(overrides.into_iter().collect());
        self
    }

    /// Share the daemon's install state, so its hash cache and the health line serve both.
    pub fn with_tool_installer(mut self, installer: omni_core::dependencies::ToolInstaller) -> Self {
        self.tool_installer = installer;
        self
    }

    /// The canary run lock a yt-dlp or Deno swap must hold.
    pub fn with_canary_lock(mut self, lock: Arc<tokio::sync::Mutex<()>>) -> Self {
        self.canary_lock = Some(lock);
        self
    }

    /// Serve `GET /metrics` from this recorder's handle.
    pub fn with_metrics(mut self, handle: metrics_exporter_prometheus::PrometheusHandle, sources: MetricsSources) -> Self {
        self.metrics = Some(handle);
        self.metrics_sources = Some(Arc::new(sources));
        self
    }

    /// Replace where pinned archives are fetched from (tests).
    pub fn with_tool_fetcher(mut self, fetcher: Arc<dyn omni_core::dependencies::Fetcher>) -> Self {
        self.tool_fetcher = fetcher;
        self
    }

    /// The daemon's log redactor, so a jar uploaded while it runs is redacted at once.
    pub fn with_redactions(mut self, redactions: omni_core::logging::Redactions) -> Self {
        self.redactions = Some(redactions);
        self
    }

    /// Share the daemon's health state, so the endpoints report what the
    /// subsystems observed rather than a second, private copy.
    pub fn with_health(mut self, health: omni_core::health::HealthState) -> Self {
        self.health = health;
        self
    }

    /// Share the worker pool's busy-job set.
    pub fn with_busy_jobs(mut self, busy: omni_core::busy::BusyJobs) -> Self {
        self.busy_jobs = busy;
        self
    }

    /// Share the daemon's live LLM assist with the admin panel.
    pub fn with_llm(mut self, llm: omni_email::assist::LiveAssist) -> Self {
        self.llm = llm;
        self
    }

    /// Share the daemon's delivery paths with the admin panel (P13.2).
    pub fn with_delivery(mut self, delivery: crate::admin_delivery::LiveDelivery) -> Self {
        self.delivery = Some(delivery);
        self
    }

    /// The install the daemon runs from (never the working directory).
    pub fn install(&self) -> omni_core::paths::AppPaths {
        match &self.delivery {
            Some(live) => live.install.clone(),
            None => {
                let root = self.config_path.parent().map(PathBuf::from).unwrap_or_default();
                let name = self.config_path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| "config.json".into());
                omni_core::paths::AppPaths::with_root(root, &name)
            }
        }
    }

    /// The service restart behind «Επανεκκίνηση υπηρεσίας» (P13.2).
    pub fn with_restarter(mut self, restarter: Arc<dyn crate::admin_delivery::ServiceRestarter>) -> Self {
        self.restarter = Some(restarter);
        self
    }

    /// Share the mail watcher's live settings with the admin panel.
    pub fn with_mail(mut self, mail: omni_email::watcher::LiveMail) -> Self {
        self.mail = Some(mail);
        self
    }

    /// Use the mailbox `graph` names from the next poll on (P11.11c). `false`
    /// when there is no running watcher to tell: the change waits for a restart.
    pub fn apply_mail_settings(&self, graph: &omni_core::config::GraphConfig) -> bool {
        match &self.mail {
            Some(live) => {
                live.replace(omni_email::watcher::MailSettings::graph(graph));
                true
            }
            None => false,
        }
    }

    /// A tool was updated or installed: the mail given up on gets its one more
    /// reading after the next good poll (P11.11b).
    pub fn tools_changed(&self) {
        if let Some(live) = &self.mail {
            live.arm_failed_retry(omni_email::watcher::RETRY_AFTER_TOOL_UPDATE);
        }
    }

    /// Point the state at the daemon's real secret store.
    pub fn with_secret_store(mut self, store: omni_core::secrets::SecretStore) -> Self {
        self.secrets = Arc::new(store);
        self
    }

    /// Mark the listener as serving HTTPS, which turns on the `Secure` cookie
    /// attribute (plan P2.7).
    pub fn with_tls(mut self, enabled: bool) -> Self {
        self.tls_enabled = enabled;
        self
    }

    /// Share the daemon's event bus, the one the repository announces on.
    pub fn with_events(mut self, bus: omni_core::events::EventBus) -> Self {
        self.events = bus;
        self
    }

    /// Announce `{"type":"<event>"}` to the desks.
    pub fn broadcast_event(&self, event: &str) {
        self.events.event(event, None);
    }

    /// Same, naming the job so the desk can update just that card.
    pub fn broadcast_job_event(&self, event: &str, job_id: i64) {
        self.events.event(event, Some(job_id));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn broadcast_event_sends_typed_json_and_job_events_carry_the_id() {
        let dir = tempfile::tempdir().unwrap();
        let repo = Repository::new(dir.path().join("omni.db")).unwrap();
        let state = AppState::new(repo, AppConfig::default(), dir.path().join("config.json"));
        let mut rx = state.events.subscribe();
        state.broadcast_event("x");
        state.broadcast_job_event("job_updated", 12);
        let a: serde_json::Value = serde_json::from_str(&rx.try_recv().unwrap()).unwrap();
        let b: serde_json::Value = serde_json::from_str(&rx.try_recv().unwrap()).unwrap();
        assert_eq!(a, serde_json::json!({"type": "x"}));
        assert_eq!(b, serde_json::json!({"type": "job_updated", "id": 12}));
    }

    /// P17.4: the daemon's install (its delivery's), else the config's folder; never the CWD.
    #[test]
    fn install_is_the_deliverys_install_else_the_configs_folder() {
        let dir = tempfile::tempdir().unwrap();
        let repo = Repository::new(dir.path().join("omni.db")).unwrap();
        let state = AppState::new(repo, AppConfig::default(), dir.path().join("site").join("dev.json"));

        let fallback = state.install();
        let expected = omni_core::paths::AppPaths::with_root(dir.path().join("site"), "dev.json");
        assert_eq!(fallback.root, expected.root);
        assert_eq!(fallback.config, expected.config);
        assert!(fallback.config.ends_with("site/dev.json"), "{:?}", fallback.config);

        let other = dir.path().join("install");
        let install = omni_core::paths::AppPaths::with_root(&other, "sub/config.json");
        let live = crate::admin_delivery::LiveDelivery::new(
            omni_broadcast::pipeline::DeliveryPaths::new(dir.path().join("watch"), None),
            install.clone(),
        );
        let with = state.with_delivery(live).install();
        assert_eq!(with.root, install.root);
        assert_eq!(with.config, install.config);
        assert_ne!(with.root, expected.root);
    }
}
