use anyhow::{Context, Result};
use chromiumoxide::browser::{Browser, BrowserConfig, BrowserConfigBuilder};
use futures::StreamExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tokio::time::Instant;
use tracing::{info, warn};

pub struct HeadlessBrowserManager;

/// Fewest and most browsers one daemon runs at once (P17.18): the default
/// number of downloads (`config.rs` default_concurrent_downloads) so the
/// self-check, a repair and Test URL still get one, and four, past which
/// a PC that also encodes slows every page down.
pub const BROWSER_LIMIT_MIN: usize = 3;
pub const BROWSER_LIMIT_MAX: usize = 4;
/// How long a launch with no budget of its own waits for a free browser.
pub const SLOT_WAIT: Duration = Duration::from_secs(180);

/// The daemon's limit for `max_concurrent_downloads` (pure, tested).
pub fn browser_limit_for(max_concurrent_downloads: usize) -> usize {
    max_concurrent_downloads.clamp(BROWSER_LIMIT_MIN, BROWSER_LIMIT_MAX)
}

/// No browser became free in time.
#[derive(Debug, thiserror::Error)]
#[error("no browser was free within {waited_secs} s (at most {limit} run at once)")]
pub struct BrowsersBusy {
    pub waited_secs: u64,
    pub limit: usize,
}

/// The browser slots of this process and the limit set, if any.
static SLOTS: OnceLock<(Arc<Semaphore>, Option<usize>)> = OnceLock::new();

/// The slots; without a limit set (tests, the CLI commands) there is none (D2).
fn slots() -> &'static (Arc<Semaphore>, Option<usize>) {
    SLOTS.get_or_init(|| (Arc::new(Semaphore::new(Semaphore::MAX_PERMITS)), None))
}

/// Allow at most `n` (at least 1) browsers at once in this process, from now
/// on. Set once, at the daemon's start; returns the limit in force (the
/// earlier one when one was already set, `None` when slots were already used
/// without a limit).
pub fn set_browser_limit(n: usize) -> Option<usize> {
    let n = n.max(1);
    SLOTS.get_or_init(|| (Arc::new(Semaphore::new(n)), Some(n))).1
}

/// A running browser with a profile directory of its own.
///
/// chromiumoxide's default profile is one fixed `%TEMP%\chromiumoxide-runner`
/// for every launch. Chrome allows one process per profile, so the second of
/// two concurrent sniffs handed its window to the first and exited, and the
/// job failed "Failed launching Chromium via CDP" (trial run 2026-09-25, two
/// workers sniffing X posts at once).
///
/// A session holds one of the process's browser slots until it is dropped
/// (P17.18).
///
/// Call [`BrowserSession::shutdown`] when done; it closes Chrome and removes
/// the profile. `Drop` is the fallback for an early return or a cancel: it
/// kills Chrome first, then removes the profile from a short-lived thread
/// (Chrome's helpers let go of it a moment later); a profile still held
/// after that is swept by a later launch.
pub struct BrowserSession {
    pub browser: Browser,
    handler: tokio::task::JoinHandle<()>,
    profile: PathBuf,
    /// The profile folders of the tries that did not start (P18.7): removed
    /// with the session's own, never while that browser's helpers may hold them.
    left_behind: Vec<PathBuf>,
    /// A persistent profile (the sign-in profile) is never removed.
    keep_profile: bool,
    /// Released when the session is dropped.
    _slot: OwnedSemaphorePermit,
    slot_wait: Duration,
    /// `shutdown` ran: `Drop` has nothing left to do.
    closed: bool,
    /// The egress proxy every connection of this browser goes through (P18.9), stopped with it.
    _egress: Option<omni_core::egress_proxy::EgressProxy>,
    /// Which browser started, and whether it was a fallback (P18.7).
    in_use: BrowserInUse,
}

impl BrowserSession {
    /// Which browser this session runs, and whether it was a fallback (P18.7).
    pub fn in_use(&self) -> &BrowserInUse {
        &self.in_use
    }

    pub fn profile_dir(&self) -> &Path {
        &self.profile
    }

    /// How long the launch waited for a free browser.
    pub fn slot_wait(&self) -> Duration {
        self.slot_wait
    }

    pub async fn shutdown(&mut self) {
        let closed = tokio::time::timeout(Duration::from_secs(5), self.browser.close()).await;
        if !matches!(closed, Ok(Ok(_))) {
            let _ = self.browser.kill().await;
        }
        let _ = tokio::time::timeout(Duration::from_secs(10), self.browser.wait()).await;
        self.handler.abort();
        self.closed = true;
        if self.keep_profile {
            return;
        }
        // Chrome's helper processes let go of the profile a moment after the
        // main process exits.
        for dir in std::iter::once(&self.profile).chain(&self.left_behind) {
            let mut removed = false;
            for _ in 0..10 {
                if !dir.exists() || std::fs::remove_dir_all(dir).is_ok() {
                    removed = true;
                    break;
                }
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
            if !removed {
                warn!("Browser profile {:?} still in use; the next launch removes it", dir);
            }
        }
    }
}

impl Drop for BrowserSession {
    fn drop(&mut self) {
        if self.closed {
            return;
        }        // Kill first: a profile Chrome still holds cannot be removed (P17.18).
        if let Some(child) = self.browser.get_mut_child() {
            let _ = child.as_mut_inner().start_kill();
        }
        self.handler.abort();
        if self.keep_profile {
            return;
        }
        let dirs: Vec<PathBuf> = std::iter::once(&self.profile).chain(&self.left_behind).filter(|d| d.exists()).cloned().collect();
        if dirs.is_empty() {
            return;
        }
        // A failed spawn leaves the folders to a later launch's sweep.
        let _ = std::thread::Builder::new().name("browser-profile-cleanup".to_string()).spawn(move || {
            for profile in dirs {
                let mut removed = false;
                for _ in 0..50 {
                    if !profile.exists() || std::fs::remove_dir_all(&profile).is_ok() {
                        removed = true;
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(200));
                }
                if !removed {
                    warn!("Browser profile {:?} still in use; the next launch removes it", profile);
                }
            }
        });
    }
}

/// How long starting the browser may take, up to a connected DevTools
/// socket (P15.14). A cold Edge start on a slow PC takes ~10 s. chromiumoxide
/// bounds only reading the DevTools address (20 s), not the connect after it.
pub const LAUNCH: Duration = Duration::from_secs(30);

/// Await `launch` for at most `limit`. Past it the launch is dropped, and
/// with it the browser it started: chromiumoxide spawns Chrome with
/// `kill_on_drop`, so dropping its launch future kills the process.
async fn within_launch<T>(limit: Duration, launch: impl std::future::Future<Output = Result<T>>) -> Result<T> {
    match tokio::time::timeout(limit, launch).await {
        Ok(launched) => launched,
        Err(_) => Err(anyhow::anyhow!("the browser did not start within {} s", limit.as_secs())),
    }
}

/// Where this process's browser profiles live.
fn profiles_root() -> PathBuf {
    std::env::temp_dir().join("omni-sniffer")
}

/// A profile directory no other launch uses, in this process or another.
fn unique_profile_dir(root: &Path) -> PathBuf {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    root.join(format!("{}-{}", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed)))
}

/// The profile folder of launch try `tries` (0: the first) on `base`. The
/// first try's is `base`; a fallback's is a fresh, empty `base-fb` (P18.7):
/// the first browser's helpers may still hold files in `base`, so it is never
/// wiped or reused. A persistent profile is always `base`. `preferences`, if
/// any, is written as `Default\Preferences` into the try's folder after it is
/// made (P18.9: the WebRTC and prediction lock-down), so a fallback never
/// starts without it; a folder it cannot be written into fails the try.
fn profile_for_try(base: &Path, tries: usize, keep_profile: bool, preferences: Option<&str>) -> std::io::Result<PathBuf> {
    let dir = if tries == 0 || keep_profile {
        base.to_path_buf()
    } else {
        let mut name = base.as_os_str().to_owned();
        name.push(if tries == 1 { "-fb".to_string() } else { format!("-fb{tries}") });
        let dir = PathBuf::from(name);
        if dir.exists() {
            std::fs::remove_dir_all(&dir)?;
        }
        std::fs::create_dir_all(&dir)?;
        dir
    };
    if let Some(prefs) = preferences {
        std::fs::create_dir_all(dir.join("Default"))?;
        std::fs::write(dir.join("Default").join("Preferences"), prefs)?;
    }
    Ok(dir)
}

/// Remove profiles a crash or a still-running Chrome left behind. Only old
/// ones: a profile younger than a sniff could still be in use.
fn sweep_stale_profiles(root: &Path, older_than: Duration) {
    let Ok(entries) = std::fs::read_dir(root) else { return };
    for entry in entries.flatten() {
        let stale = entry
            .metadata()
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.elapsed().ok())
            .is_some_and(|age| age > older_than);
        if stale {
            let _ = std::fs::remove_dir_all(entry.path());
        }
    }
}

/// Used when the installed version cannot be read. Only a fallback: a fixed
/// version ages a month at a time, and portals start treating an old
/// browser as a bot (the old hard-coded "Chrome/126" was 28 versions behind
/// the installed Chrome 154 by October 2026).
const FALLBACK_MAJOR: u32 = 154;

/// The highest major version among Chrome/Edge's version-named folders
/// (`141.0.7390.55`), which sit next to the executable.
pub fn major_from_dir_names<I: IntoIterator<Item = String>>(names: I) -> Option<u32> {
    names
        .into_iter()
        .filter(|n| {
            let parts: Vec<&str> = n.split('.').collect();
            parts.len() == 4 && parts.iter().all(|p| !p.is_empty() && p.chars().all(|c| c.is_ascii_digit()))
        })
        .filter_map(|n| n.split('.').next()?.parse().ok())
        .max()
}

/// The installed browser's major version, if it can be read from disk.
pub fn installed_major_version(exe: &Path) -> Option<u32> {
    let dir = exe.parent()?;
    let names = std::fs::read_dir(dir)
        .ok()?
        .filter_map(|e| e.ok())
        .filter(|e| e.path().is_dir())
        .map(|e| e.file_name().to_string_lossy().into_owned());
    major_from_dir_names(names)
}

/// The user agent the installed browser would send if it were not headless.
/// Headless Chrome says "HeadlessChrome", which portals block; this says
/// what a desktop browser of the same version says, Chrome's reduced form
/// (`141.0.0.0`), plus Edge's own token for Edge.
pub fn desktop_user_agent(edge: bool, major: u32) -> String {
    let base = format!(
        "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/{major}.0.0.0 Safari/537.36"
    );
    if edge {
        format!("{base} Edg/{major}.0.0.0")
    } else {
        base
    }
}

/// Whether `exe` is Edge, and its installed major version (the fallback when
/// it cannot be read): what a launch of `exe` presents as.
fn identity(exe: Option<&Path>) -> (bool, u32) {
    let edge = exe
        .and_then(|p| p.file_name())
        .is_some_and(|n| n.to_string_lossy().eq_ignore_ascii_case("msedge.exe"));
    let major = exe.and_then(installed_major_version).unwrap_or(FALLBACK_MAJOR);
    (edge, major)
}

/// The user agent a headless launch of `exe` sends.
pub fn user_agent_for(exe: Option<&Path>) -> String {
    let (edge, major) = identity(exe);
    desktop_user_agent(edge, major)
}

/// The user agent the sniffer's browser sends (P17.51): the one browser
/// identity for every request the daemon makes as a browser. Read once.
pub fn current_user_agent() -> &'static str {
    static UA: OnceLock<String> = OnceLock::new();
    UA.get_or_init(|| user_agent_for(HeadlessBrowserManager::find_system_browser().as_deref()))
}

/// The browser predicts, prefetches and preconnects nothing: a preconnect
/// opens a connection no request (and so no egress check) goes with. WebRTC
/// sends no UDP the proxy does not carry, which is none (P11.15b3): STUN and
/// ICE would otherwise reach any address, inside the network too. Used by the
/// locker capture and the sniffer's guarded launch (P18.9).
///
/// chromiumoxide joins its own `--disable-features=TranslateUI` with this one
/// (P24.3). Chrome keeps only the last of two, so this one names TranslateUI as well.
pub const QUIET_FLAGS: &[&str] = &[
    "--dns-prefetch-disable",
    "--force-webrtc-ip-handling-policy=disable_non_proxied_udp",
    "--disable-features=TranslateUI,NetworkPrediction,Prerender2,SpeculationRulesPrefetchProxy,PreloadingHeuristics,LoadingPredictorUseLocalPredictions",
];

/// The same, in the profile (`Default\Preferences`): `network_prediction_options`
/// 2 is «never». The WebRTC policy here is the one that holds (measured: with
/// the flag above alone, ICE still sent UDP; with this alone, none); the flag
/// stays as well.
pub const QUIET_PREFERENCES: &str = r#"{"net":{"network_prediction_options":2},"webrtc":{"ip_handling_policy":"disable_non_proxied_udp"}}"#;

/// The extra flags of a guarded launch (P18.9): [`QUIET_FLAGS`], then every
/// connection through the egress proxy at `addr`.
pub fn guarded_launch_args(addr: std::net::SocketAddr) -> Vec<String> {
    QUIET_FLAGS.iter().map(|f| f.to_string()).chain(egress_proxy_args(addr)).collect()
}

/// The flags that send every connection of a browser through the egress proxy
/// at `addr`, loopback included: Chrome skips a proxy for loopback unless told
/// otherwise (P11.15b2, P18.9).
pub fn egress_proxy_args(addr: std::net::SocketAddr) -> Vec<String> {
    vec![format!("--proxy-server=http://{addr}"), "--proxy-bypass-list=<-loopback>".to_string()]
}

/// The flags every headless launch (sniffer and cookie export) adds to chromiumoxide's.
/// Never `--no-sandbox` (P2.13): a renderer exploit on a mailed page must stay inside
/// Chromium's sandbox, not run as the service account. A launch that fails sandboxed is
/// an error (the self-test turns the `browser` line red), never a relaunch without it.
pub fn headless_args(edge: bool, major: u32) -> Vec<String> {
    vec![
        "--headless=new".to_string(),
        "--disable-gpu".to_string(),
        "--mute-audio".to_string(),
        "--disable-dev-shm-usage".to_string(),
        format!("--user-agent={}", desktop_user_agent(edge, major)),
    ]
}

/// Adds a `--name=value` flag the way chromiumoxide takes it (P24.3): it writes
/// the `--` itself, and given the whole string it would start the browser with
/// `----name=value`, which the browser ignores without an error (the egress
/// proxy and the WebRTC policy among them). Only the first `=` splits: a value
/// may hold more, and commas and spaces, and arrives as it is.
fn with_flag(builder: BrowserConfigBuilder, flag: &str) -> BrowserConfigBuilder {
    let flag = flag.strip_prefix("--").unwrap_or(flag);
    match flag.split_once('=') {
        Some((name, value)) => builder.arg((name, value)),
        None => builder.arg(flag),
    }
}

/// Where Edge and Chrome are installed, in the order they are preferred.
const BROWSER_CANDIDATES: [&str; 4] = [
    r"C:\Program Files (x86)\Microsoft\Edge\Application\msedge.exe",
    r"C:\Program Files\Microsoft\Edge\Application\msedge.exe",
    r"C:\Program Files\Google\Chrome\Application\chrome.exe",
    r"C:\Program Files (x86)\Google\Chrome\Application\chrome.exe",
];

/// The installed browser that last started, for the life of the process
/// (P18.7): a launch tries it first, so an Edge that does not start is not
/// tried again before Chrome at every launch.
fn preferred() -> &'static std::sync::Mutex<Option<PathBuf>> {
    static PREFERRED: OnceLock<std::sync::Mutex<Option<PathBuf>>> = OnceLock::new();
    PREFERRED.get_or_init(|| std::sync::Mutex::new(None))
}

/// `installed` with `preferred` first, when it is one of them; otherwise as it is.
fn in_launch_order(installed: Vec<PathBuf>, preferred: Option<&Path>) -> Vec<PathBuf> {
    let mut order = installed;
    if let Some(i) = preferred.and_then(|p| order.iter().position(|c| c == p)) {
        let first = order.remove(i);
        order.insert(0, first);
    }
    order
}

/// The browser a launch uses and, when it is not the first one installed,
/// the one it fell back from (P18.7).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BrowserInUse {
    pub exe: Option<PathBuf>,
    pub fell_back_from: Option<PathBuf>,
}

impl BrowserInUse {
    /// "msedge.exe", or "chrome.exe, used because msedge.exe did not start".
    pub fn describe(&self) -> String {
        let name = |p: &Path| p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        let used = self.exe.as_deref().map(name).unwrap_or_else(|| "the browser chromiumoxide found".into());
        match &self.fell_back_from {
            Some(first) => format!("{used}, used because {} did not start", name(first)),
            None => used,
        }
    }
}

/// Whether `exe` is Edge (by its file name).
fn is_edge(exe: &Path) -> bool {
    exe.file_name().is_some_and(|n| n.to_string_lossy().eq_ignore_ascii_case("msedge.exe"))
}

/// The one fallback after `candidates[0]`: the first of the other brand (Edge ↔
/// Chrome), since two installs of one brand usually fail together (an update
/// that broke both); the next candidate only when no other brand is installed.
fn fallback_for(candidates: &[PathBuf]) -> Option<&PathBuf> {
    let first = candidates.first()?;
    let rest = &candidates[1..];
    rest.iter().find(|c| is_edge(c) != is_edge(first)).or_else(|| rest.first())
}

/// Launch with the first of `candidates`, then once with [`fallback_for`] when
/// it failed to start (at most one fallback), never after [`BrowsersBusy`].
/// The one that started is remembered in `remember`. `launch` starts one.
async fn launch_falling_back<T, F, Fut>(candidates: &[PathBuf], remember: &std::sync::Mutex<Option<PathBuf>>, mut launch: F) -> Result<(T, BrowserInUse)>
where
    F: FnMut(Option<PathBuf>) -> Fut,
    Fut: std::future::Future<Output = Result<T>>,
{
    let Some(first) = candidates.first() else {
        // None installed where we look: chromiumoxide's own search, nothing to fall back to.
        return launch(None).await.map(|t| (t, BrowserInUse { exe: None, fell_back_from: None }));
    };
    let first_err = match launch(Some(first.clone())).await {
        Ok(t) => {
            *remember.lock().unwrap_or_else(|p| p.into_inner()) = Some(first.clone());
            return Ok((t, BrowserInUse { exe: Some(first.clone()), fell_back_from: None }));
        }
        Err(e) => e,
    };
    let busy = first_err.chain().any(|c| c.downcast_ref::<BrowsersBusy>().is_some());
    let Some(next) = fallback_for(candidates).filter(|_| !busy) else {
        return Err(first_err);
    };
    warn!("{first:?} did not start ({first_err:#}); trying {next:?}");
    match launch(Some(next.clone())).await {
        Ok(t) => {
            *remember.lock().unwrap_or_else(|p| p.into_inner()) = Some(next.clone());
            Ok((t, BrowserInUse { exe: Some(next.clone()), fell_back_from: Some(first.clone()) }))
        }
        Err(e) => Err(e.context(format!("{first:?} did not start either ({first_err:#})"))),
    }
}

impl HeadlessBrowserManager {
    /// Every installed Edge and Chrome, in the order they are preferred.
    pub fn installed_browsers() -> Vec<PathBuf> {
        BROWSER_CANDIDATES.iter().map(PathBuf::from).filter(|p| p.exists()).collect()
    }

    /// The installed browsers in the order a launch tries them: the one that
    /// last started first (P18.7), then the usual order.
    pub fn find_system_browsers() -> Vec<PathBuf> {
        let remembered = preferred().lock().unwrap_or_else(|p| p.into_inner()).clone();
        in_launch_order(Self::installed_browsers(), remembered.as_deref())
    }

    /// The browser a launch tries first.
    pub fn find_system_browser() -> Option<PathBuf> {
        Self::find_system_browsers().into_iter().next()
    }

    /// Launch on a fresh profile, waiting up to [`SLOT_WAIT`] for a free browser.
    pub async fn launch() -> Result<BrowserSession> {
        Self::launch_by(Instant::now() + SLOT_WAIT).await
    }

    /// Launch on a fresh profile, waiting for a free browser until `slot_by`
    /// at the latest (then [`BrowsersBusy`]).
    pub async fn launch_by(slot_by: Instant) -> Result<BrowserSession> {
        let root = profiles_root();
        sweep_stale_profiles(&root, Duration::from_secs(3600));
        // Created only once a slot is held: no empty profile while waiting.
        let profile = unique_profile_dir(&root);
        Self::launch_in(Self::find_system_browsers(), profile, false, slot_by).await
    }

    /// [`Self::launch_by`] for a mailed page (P18.9): every connection the
    /// browser makes (the page, a redirect, its scripts, a worker) goes through
    /// a new open egress proxy ([`omni_core::egress_proxy`]), which refuses a
    /// private address on every hop. The proxy is stopped with the session. If
    /// it does not start, nothing is launched: never a direct connection.
    pub async fn launch_guarded_by(slot_by: Instant) -> Result<BrowserSession> {
        let proxy = omni_core::egress_proxy::start_open(omni_core::egress_proxy::allow())
            .await
            .context("the egress proxy did not start; the page is not opened without it")?;
        let root = profiles_root();
        sweep_stale_profiles(&root, Duration::from_secs(3600));
        let profile = unique_profile_dir(&root);
        let mut session =
            Self::launch_in_with(Self::find_system_browsers(), profile, false, guarded_launch_args(proxy.addr), Some(QUIET_PREFERENCES), slot_by).await?;
        session._egress = Some(proxy);
        Ok(session)
    }

    /// Launch headless on a persistent profile (the sign-in profile) with the
    /// debugging port, to read its cookies. The profile is kept on shutdown.
    /// That browser only: its profile is its own, so no fallback.
    pub async fn launch_persistent(exe: &Path, profile: &Path) -> Result<BrowserSession> {
        Self::launch_in(vec![exe.to_path_buf()], profile.to_path_buf(), true, Instant::now() + SLOT_WAIT).await
    }

    /// Launch headless on `profile` (removed on shutdown) with `extra_args`
    /// after the usual flags: the locker capture's own launch (P11.15b), whose
    /// profile lives in the job's workspace. `preferences`, if any, is written
    /// as `Default\Preferences` into the profile of every launch try, the
    /// fallback's own folder included (P18.9). Waits for a free browser until
    /// `slot_by`.
    pub async fn launch_with(profile: PathBuf, extra_args: Vec<String>, preferences: Option<&str>, slot_by: Instant) -> Result<BrowserSession> {
        Self::launch_in_with(Self::find_system_browsers(), profile, false, extra_args, preferences, slot_by).await
    }

    async fn launch_in(exes: Vec<PathBuf>, profile: PathBuf, keep_profile: bool, slot_by: Instant) -> Result<BrowserSession> {
        Self::launch_in_with(exes, profile, keep_profile, Vec::new(), None, slot_by).await
    }

    /// Launch the first of `exes` that starts, falling back once (P18.7); with
    /// none, chromiumoxide's own search.
    async fn launch_in_with(
        exes: Vec<PathBuf>,
        profile: PathBuf,
        keep_profile: bool,
        extra_args: Vec<String>,
        preferences: Option<&str>,
        slot_by: Instant,
    ) -> Result<BrowserSession> {
        // A free browser slot first, before anything else is made (P17.18).
        let started = Instant::now();
        let (semaphore, limit) = slots();
        let slot = match tokio::time::timeout_at(slot_by, semaphore.clone().acquire_owned()).await {
            Ok(Ok(slot)) => slot,
            // Timed out (or, never, closed).
            _ => {
                if !keep_profile {
                    let _ = std::fs::remove_dir_all(&profile);
                }
                return Err(anyhow::Error::new(BrowsersBusy {
                    waited_secs: started.elapsed().as_secs(),
                    limit: limit.unwrap_or(Semaphore::MAX_PERMITS),
                }));
            }
        };
        let slot_wait = started.elapsed();
        std::fs::create_dir_all(&profile).with_context(|| format!("Failed creating browser profile {profile:?}"))?;

        let mut tries = 0;
        // The sign-in profile's browser is the admin's choice, not what a sniff should try first.
        let not_remembered = std::sync::Mutex::new(None);
        let remember = if keep_profile { &not_remembered } else { preferred() };
        // Every profile folder a try used; the last one is the session's.
        let mut used: Vec<PathBuf> = Vec::new();
        let launched = launch_falling_back(&exes, remember, |exe| {
            let dir = profile_for_try(&profile, tries, keep_profile, preferences);
            tries += 1;
            if let Ok(dir) = &dir {
                used.push(dir.clone());
            }
            let dir_for = dir.as_ref().map(|d| d.clone()).unwrap_or_else(|_| profile.clone());
            let mut builder = BrowserConfig::builder().user_data_dir(&dir_for);
            if let Some(edge_or_chrome) = &exe {
                info!("Found host system browser for CDP automation: {:?}", edge_or_chrome);
                builder = builder.chrome_executable(edge_or_chrome);
            } else {
                info!("System browser not in default path. Letting chromiumoxide auto-detect browser.");
            }
            let (edge, major) = identity(exe.as_deref());
            // chromiumoxide's own `--headless` has no value and joins ours into one
            // `--headless=new`; its `new_headless_mode` would make that `new,new`.
            let config = headless_args(edge, major)
                .iter()
                .chain(&extra_args)
                .fold(builder, |b, flag| with_flag(b, flag))
                .build()
                .map_err(|e| anyhow::anyhow!("Failed building BrowserConfig: {}", e));
            async move {
                dir?;
                within_launch(LAUNCH, async { Browser::launch(config?).await.map_err(anyhow::Error::from) }).await
            }
        })
        .await;
        let ((browser, mut handler), mut in_use) = match launched {
            Ok(launched) => launched,
            Err(e) => {
                if !keep_profile {
                    for dir in std::iter::once(&profile).chain(&used) {
                        let _ = std::fs::remove_dir_all(dir);
                    }
                }
                return Err(e).context("Failed launching Chromium via CDP");
            }
        };
        // The session runs on the last try's folder; the failed tries' folders
        // are removed with it on shutdown (a later launch's sweep, if still held).
        let session_profile = used.last().cloned().unwrap_or_else(|| profile.clone());
        let left_behind: Vec<PathBuf> = if keep_profile {
            Vec::new()
        } else {
            std::iter::once(profile.clone()).chain(used.iter().cloned()).filter(|d| *d != session_profile).collect()
        };
        // A remembered fallback still says which browser it stands in for.
        let first_installed = Self::installed_browsers().into_iter().next();
        if in_use.fell_back_from.is_none() && in_use.exe.is_some() && in_use.exe != first_installed {
            in_use.fell_back_from = first_installed.filter(|_| !keep_profile);
        }

        let handler = tokio::spawn(async move {
            while let Some(event) = handler.next().await {
                let _ = event;
            }
        });

        Ok(BrowserSession {
            browser,
            handler,
            profile: session_profile,
            left_behind,
            keep_profile,
            _slot: slot,
            slot_wait,
            closed: false,
            in_use,
            _egress: None,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// P14.6: our flags never fix the debugging port nor bind it beyond the
    /// loopback, so chromiumoxide's own `--remote-debugging-port=0` (a fresh
    /// random port on 127.0.0.1 for each launch) stands.
    #[test]
    fn the_debugging_port_stays_random_and_on_the_loopback() {
        for edge in [false, true] {
            for a in headless_args(edge, 141) {
                assert!(!a.starts_with("--remote-debugging-port") && !a.starts_with("--remote-debugging-address"), "{a}");
                assert!(!a.starts_with("--remote-allow-origins"), "no web origin may drive it: {a}");
            }
        }
    }

    #[test]
    fn the_user_agent_follows_the_installed_version() {
        let dirs = ["141.0.7390.55", "140.0.7339.208", "SetupMetrics", "Dictionaries", "141.0", "1.2.3.x"];
        assert_eq!(major_from_dir_names(dirs.iter().map(|s| s.to_string())), Some(141));
        assert_eq!(major_from_dir_names(["Locales".to_string()]), None);
        let chrome = desktop_user_agent(false, 141);
        assert!(chrome.contains("Chrome/141.0.0.0 Safari/537.36") && !chrome.contains("Headless") && !chrome.contains("Edg/"), "{chrome}");
        assert!(desktop_user_agent(true, 141).ends_with(" Edg/141.0.0.0"));
    }

    /// P17.51: the one user agent is read from the install folder, Edge's
    /// with its own token, and the fallback when the folder says nothing.
    #[test]
    fn the_user_agent_is_read_from_a_fake_install_folder() {
        let dir = tempfile::tempdir().unwrap();
        for d in ["150.0.7500.12", "149.0.7400.3", "Locales"] {
            std::fs::create_dir(dir.path().join(d)).unwrap();
        }
        let edge = dir.path().join("msedge.exe");
        let chrome = dir.path().join("chrome.exe");
        std::fs::write(&edge, b"").unwrap();
        std::fs::write(&chrome, b"").unwrap();
        let ua = user_agent_for(Some(&edge));
        assert!(ua.contains(" Chrome/150.0.0.0 Safari/537.36 Edg/150.0.0.0"), "{ua}");
        let ua = user_agent_for(Some(&chrome));
        assert!(ua.ends_with(" Chrome/150.0.0.0 Safari/537.36"), "{ua}");
        // The launch flag carries the same string.
        let (e, m) = identity(Some(&edge));
        assert_eq!(headless_args(e, m)[4], format!("--user-agent={}", user_agent_for(Some(&edge))));

        let empty = tempfile::tempdir().unwrap();
        let none = user_agent_for(Some(&empty.path().join("chrome.exe")));
        assert_eq!(none, desktop_user_agent(false, FALLBACK_MAJOR));
        assert_eq!(user_agent_for(None), desktop_user_agent(false, FALLBACK_MAJOR));
        assert!(current_user_agent().starts_with("Mozilla/5.0 (Windows NT 10.0; Win64; x64)"));
    }

    #[test]
    fn the_sniffer_launch_flags_keep_the_sandbox() {
        for edge in [true, false] {
            let args = headless_args(edge, 141);
            assert!(!args.iter().any(|a| a.contains("no-sandbox")), "the sandbox is never turned off: {args:?}");
        }
        assert_eq!(
            headless_args(true, 141),
            [
                "--headless=new",
                "--disable-gpu",
                "--mute-audio",
                "--disable-dev-shm-usage",
                "--user-agent=Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/141.0.0.0 Safari/537.36 Edg/141.0.0.0",
            ]
        );
    }

    /// P24.3: the library gets each flag as a name and one value, never the
    /// whole string (read through the builder's `Debug`, the type is private).
    #[test]
    fn a_launch_flag_becomes_a_name_and_its_whole_value() {
        let arg = |flag: &str| {
            let builder = format!("{:?}", with_flag(BrowserConfig::builder(), flag));
            let from = builder.find("args: [").expect("the arguments") + "args: [".len();
            builder[from..builder.find("], disable_default_args").expect("the field after them")].to_string()
        };
        assert_eq!(arg("--proxy-server=http://127.0.0.1:5000"), r#"Arg { key: "proxy-server", values: ["http://127.0.0.1:5000"] }"#);
        assert_eq!(arg("--proxy-bypass-list=<-loopback>"), r#"Arg { key: "proxy-bypass-list", values: ["<-loopback>"] }"#);
        assert_eq!(arg("--disable-gpu"), r#"Arg { key: "disable-gpu", values: [] }"#);
        assert_eq!(arg("--name=a=b, c=d"), r#"Arg { key: "name", values: ["a=b, c=d"] }"#);
        assert_eq!(arg("--name=--x"), r#"Arg { key: "name", values: ["--x"] }"#);
        assert_eq!(arg("--disable-features=One,Two"), r#"Arg { key: "disable-features", values: ["One,Two"] }"#);
        let flags = headless_args(true, 141).into_iter().chain(guarded_launch_args("127.0.0.1:5000".parse().unwrap()));
        for flag in flags {
            assert!(!arg(&flag).contains(r#"key: "-"#) && flag.starts_with("--"), "{flag}");
        }
    }

    /// P15.14: a browser that never finishes starting ends the launch at
    /// [`LAUNCH`], not earlier and not never.
    #[tokio::test(start_paused = true)]
    async fn a_launch_that_never_finishes_ends_at_the_launch_bound() {
        let start = tokio::time::Instant::now();
        let hung = within_launch(LAUNCH, std::future::pending::<Result<()>>());
        let got = tokio::time::timeout(Duration::from_secs(120), hung).await.expect("the launch must be bounded");
        let err = got.expect_err("a hung launch is an error");
        assert_eq!(err.to_string(), "the browser did not start within 30 s");
        let took = start.elapsed();
        assert!(took >= LAUNCH && took < LAUNCH + Duration::from_secs(1), "{took:?}");
    }

    #[tokio::test(start_paused = true)]
    async fn a_launch_within_the_bound_passes_its_result_through() {
        let slow = async {
            tokio::time::sleep(LAUNCH - Duration::from_millis(100)).await;
            Ok(7)
        };
        assert_eq!(within_launch(LAUNCH, slow).await.unwrap(), 7);
        let failed = within_launch(LAUNCH, async { Err::<(), _>(anyhow::anyhow!("no sandbox")) }).await;
        assert_eq!(failed.unwrap_err().to_string(), "no sandbox");
    }

    /// P17.18 (D3): as many browsers as downloads, at least 3 and at most 4.
    #[test]
    fn the_browser_limit_follows_the_downloads_within_three_and_four() {
        assert_eq!(browser_limit_for(1), 3);
        assert_eq!(browser_limit_for(3), 3);
        assert_eq!(browser_limit_for(4), 4);
        assert_eq!(browser_limit_for(10), 4);
    }

    /// The text of this file before its tests.
    fn production() -> String {
        let src = include_str!("browser.rs").replace("\r\n", "\n");
        src[..src.find("#[cfg(test)]").unwrap()].to_string()
    }

    /// P17.18: no browser starts without a slot, and a dropped session kills
    /// its browser before it removes the profile.
    #[test]
    fn every_launch_takes_a_slot_first() {
        let prod = production();
        assert_eq!(prod.matches("acquire_owned(").count(), 1, "one place takes a slot");
        assert_eq!(prod.matches("Browser::launch(").count(), 1, "one place starts a browser");
        let start = prod.find("async fn launch_in_with(").unwrap();
        let body = &prod[start..];
        let body = &body[..body.find("\n    }\n").unwrap()];
        let slot = body.find("acquire_owned(").expect("the slot is taken in launch_in_with");
        let launch = body.find("Browser::launch(").expect("the browser starts in launch_in_with");
        assert!(slot < launch, "the slot comes before the browser");
        let profile = body.find("create_dir_all(").expect("the profile is made in launch_in_with");
        assert!(slot < profile, "no profile is made while waiting for a slot");

        let start = prod.find("impl Drop for BrowserSession").unwrap();
        let drop = &prod[start..];
        let drop = &drop[..drop.find("\n}\n").unwrap()];
        let kill = drop.find("start_kill()").expect("the drop kills the browser");
        let remove = drop.find("remove_dir_all").expect("the drop removes the profile");
        assert!(kill < remove, "the browser is killed before its profile is removed");
    }

    /// What each fake launch was asked to start, and which ones fail.
    struct FakeLaunches {
        asked: std::sync::Mutex<Vec<PathBuf>>,
        failing: Vec<PathBuf>,
        busy: bool,
    }

    impl FakeLaunches {
        fn launch(&self, exe: Option<PathBuf>) -> impl std::future::Future<Output = Result<PathBuf>> {
            let exe = exe.expect("a candidate");
            self.asked.lock().unwrap().push(exe.clone());
            let result = if self.busy {
                Err(anyhow::Error::new(BrowsersBusy { waited_secs: 1, limit: 3 }))
            } else if self.failing.contains(&exe) {
                Err(anyhow::anyhow!("the browser process exited before giving its DevTools address"))
            } else {
                Ok(exe)
            };
            async move { result }
        }
        fn asked(&self) -> Vec<PathBuf> {
            self.asked.lock().unwrap().clone()
        }
    }

    /// P18.7 review: the fallback starts on its own fresh, empty profile, never
    /// the first browser's folder (its helpers may still hold files there, and
    /// it is not wiped under them); the session runs on the fallback's folder
    /// and removes the first one with it.
    #[tokio::test]
    async fn a_fallback_starts_on_its_own_empty_profile() {
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path().join("4242-0");
        std::fs::create_dir_all(&base).unwrap();
        // A fallback folder an earlier crash left: emptied for this launch.
        let mut stale = base.as_os_str().to_owned();
        stale.push("-fb");
        std::fs::create_dir_all(PathBuf::from(&stale).join("Default")).unwrap();
        std::fs::write(PathBuf::from(&stale).join("Default").join("Cookies"), b"old").unwrap();

        let (a, b) = (PathBuf::from(r"C:\fake\msedge.exe"), PathBuf::from(r"C:\fake\chrome.exe"));
        let mut tries = 0;
        let mut seen: Vec<(PathBuf, bool)> = Vec::new();
        let launched = launch_falling_back(&[a.clone(), b.clone()], &std::sync::Mutex::new(None), |exe| {
            let dir = profile_for_try(&base, tries, false, None).unwrap();
            tries += 1;
            seen.push((dir.clone(), std::fs::read_dir(&dir).unwrap().next().is_none()));
            let first = exe.as_deref() == Some(a.as_path());
            if first {
                // The first browser wrote into its profile before it failed.
                std::fs::create_dir_all(dir.join("Default")).unwrap();
                std::fs::write(dir.join("Default").join("Preferences"), b"first").unwrap();
            }
            async move {
                if first {
                    Err(anyhow::anyhow!("the browser process exited before giving its DevTools address"))
                } else {
                    Ok(dir)
                }
            }
        })
        .await;
        let (used, _) = launched.unwrap();
        assert_eq!(seen.len(), 2);
        assert_eq!(seen[0].0, base, "the first try is the launch's own profile");
        assert_ne!(used, base, "the fallback reused the first browser's profile");
        assert_eq!(seen[1], (used.clone(), true), "the fallback's profile was not empty");
        assert_eq!(std::fs::read(base.join("Default").join("Preferences")).unwrap(), b"first", "the first browser's folder was wiped under it");
        // A persistent profile is always its own.
        assert_eq!(profile_for_try(&base, 1, true, None).unwrap(), base);

        // launch_in_with runs the session on the last try's folder and removes the others with it.
        let prod = include_str!("browser.rs");
        let body = &prod[prod.find("async fn launch_in_with(").unwrap()..];
        assert!(body.contains("let dir = profile_for_try(&profile, tries, keep_profile, preferences);"));
        assert!(body.contains("profile: session_profile,"));
        assert!(body.contains("left_behind,"));
    }

    /// P18.9 after P18.7: the first browser fails to start, and the fallback's
    /// own `-fb` folder carries the WebRTC lock-down too, so a sniff on the
    /// fallback sends no UDP around its proxy.
    #[tokio::test]
    async fn a_fallback_starts_with_the_webrtc_lock_down() {
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path().join("4243-0");
        std::fs::create_dir_all(&base).unwrap();
        let (a, b) = (PathBuf::from(r"C:\fake\msedge.exe"), PathBuf::from(r"C:\fake\chrome.exe"));
        let mut tries = 0;
        let mut dirs: Vec<PathBuf> = Vec::new();
        let launched = launch_falling_back(&[a.clone(), b.clone()], &std::sync::Mutex::new(None), |exe| {
            let dir = profile_for_try(&base, tries, false, Some(QUIET_PREFERENCES)).unwrap();
            tries += 1;
            dirs.push(dir.clone());
            let first = exe.as_deref() == Some(a.as_path());
            async move {
                if first {
                    Err(anyhow::anyhow!("the browser process exited before giving its DevTools address"))
                } else {
                    Ok(dir)
                }
            }
        })
        .await;
        let (used, _) = launched.unwrap();
        assert_eq!(dirs.len(), 2);
        assert_ne!(used, base, "the fallback ran on the first try's folder");
        for dir in [&base, &used] {
            let prefs = std::fs::read_to_string(dir.join("Default").join("Preferences")).unwrap_or_default();
            let prefs: serde_json::Value = serde_json::from_str(&prefs).unwrap_or_default();
            assert_eq!(
                prefs.pointer("/webrtc/ip_handling_policy").and_then(|v| v.as_str()),
                Some("disable_non_proxied_udp"),
                "{dir:?} has no WebRTC lock-down"
            );
        }
    }

    /// P18.7: Edge does not start, Chrome is used, remembered, and tried first
    /// next time; the `browser` line says it is a fallback.
    #[tokio::test]
    async fn a_browser_that_does_not_start_falls_back_to_the_next_and_is_remembered() {
        let (a, b) = (PathBuf::from(r"C:\fake\msedge.exe"), PathBuf::from(r"C:\fake\chrome.exe"));
        let remember = std::sync::Mutex::new(None);
        let fake = FakeLaunches { asked: Default::default(), failing: vec![a.clone()], busy: false };
        let cands = in_launch_order(vec![a.clone(), b.clone()], remember.lock().unwrap().as_deref());
        let (got, in_use) = launch_falling_back(&cands, &remember, |e| fake.launch(e)).await.unwrap();
        assert_eq!(got, b);
        assert_eq!(fake.asked(), vec![a.clone(), b.clone()]);
        assert_eq!(in_use, BrowserInUse { exe: Some(b.clone()), fell_back_from: Some(a.clone()) });
        assert_eq!(in_use.describe(), "chrome.exe, used because msedge.exe did not start");
        assert_eq!(remember.lock().unwrap().as_deref(), Some(b.as_path()));

        // The next launch starts with the one that worked.
        let next = in_launch_order(vec![a.clone(), b.clone()], remember.lock().unwrap().as_deref());
        assert_eq!(next, vec![b.clone(), a.clone()]);
        let fake = FakeLaunches { asked: Default::default(), failing: vec![a.clone()], busy: false };
        launch_falling_back(&next, &remember, |e| fake.launch(e)).await.unwrap();
        assert_eq!(fake.asked(), vec![b.clone()], "the broken one was tried again first");

        // Both fail: the error names both, and only one fallback is made.
        let fake = FakeLaunches { asked: Default::default(), failing: vec![a.clone(), b.clone()], busy: false };
        let e = launch_falling_back(&[a.clone(), b.clone(), a.clone()], &std::sync::Mutex::new(None), |e| fake.launch(e)).await.unwrap_err();
        assert_eq!(fake.asked().len(), 2);
        assert!(format!("{e:#}").contains("did not start either"), "{e:#}");
        // Two Edge installs and Chrome: the fallback is Chrome, not the other Edge.
        let edge_b = PathBuf::from(r"C:\fake2\msedge.exe");
        let fake = FakeLaunches { asked: Default::default(), failing: vec![a.clone(), edge_b.clone()], busy: false };
        let (got, in_use) =
            launch_falling_back(&[a.clone(), edge_b.clone(), b.clone()], &std::sync::Mutex::new(None), |e| fake.launch(e)).await.unwrap();
        assert_eq!(got, b, "the second Edge was tried instead of Chrome");
        assert_eq!(fake.asked(), vec![a.clone(), b.clone()]);
        assert_eq!(in_use.fell_back_from.as_deref(), Some(a.as_path()));
        // Only one brand installed: the next candidate.
        assert_eq!(fallback_for(&[a.clone(), edge_b.clone()]), Some(&edge_b));
        assert_eq!(fallback_for(&[b.clone(), a.clone(), edge_b.clone()]), Some(&a));
        assert_eq!(fallback_for(std::slice::from_ref(&a)), None);
        // The first one works: no fallback, and nothing to say.
        let fake = FakeLaunches { asked: Default::default(), failing: vec![], busy: false };
        let (_, in_use) = launch_falling_back(&[a.clone(), b.clone()], &std::sync::Mutex::new(None), |e| fake.launch(e)).await.unwrap();
        assert_eq!(in_use.describe(), "msedge.exe");
    }

    /// P18.7: every browser busy is not a launch failure: no fallback.
    #[tokio::test]
    async fn browsers_busy_does_not_fall_back() {
        let (a, b) = (PathBuf::from(r"C:\fake\msedge.exe"), PathBuf::from(r"C:\fake\chrome.exe"));
        let remember = std::sync::Mutex::new(None);
        let fake = FakeLaunches { asked: Default::default(), failing: vec![], busy: true };
        let e = launch_falling_back(&[a.clone(), b], &remember, |e| fake.launch(e)).await.unwrap_err();
        assert!(e.downcast_ref::<BrowsersBusy>().is_some(), "{e:#}");
        assert_eq!(fake.asked(), vec![a]);
        assert!(remember.lock().unwrap().is_none());
    }

    #[test]
    fn every_launch_gets_its_own_profile() {
        let root = Path::new(r"C:\Temp\omni-sniffer");
        let a = unique_profile_dir(root);
        let b = unique_profile_dir(root);
        assert_ne!(a, b);
        assert!(a.starts_with(root) && b.starts_with(root));
    }

    #[test]
    fn the_sweep_leaves_a_profile_in_use_alone() {
        let root = tempfile::tempdir().unwrap();
        let fresh = root.path().join("1-0");
        std::fs::create_dir_all(fresh.join("Default")).unwrap();
        sweep_stale_profiles(root.path(), Duration::from_secs(3600));
        assert!(fresh.exists());
        sweep_stale_profiles(root.path(), Duration::ZERO);
        assert!(!fresh.exists());
    }
}
