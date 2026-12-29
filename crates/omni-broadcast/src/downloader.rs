//! yt-dlp runner (plan P1.8; defects D-17, D-18).
//!
//! Everything here goes through `omni_core::process::run`, so the download has a
//! timeout and dies with its whole process tree — yt-dlp spawns ffmpeg to mux
//! fragments, and an orphaned ffmpeg holds the job's workspace open (defect
//! D-03). Every start goes through [`paced`] too: a run on a video platform
//! waits for its turn there (P11.4).

use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{anyhow, Context, Result};
use omni_core::process::{run, RunOpts, RunOutcome};
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};

use crate::errors::{classify_download_error, classify_for_url, ErrorCode};
use crate::pacing::{platform_key, HostPacer, PacePermit, Refused, RATE_LIMIT_COOL_DOWN};

pub struct DownloadProgress {
    pub percent: f64,
    pub speed: String,
    pub eta: String,
}

/// A download failure with its classification already applied, so the pipeline
/// does not have to re-read stderr to decide whether a retry could help.
#[derive(Debug)]
pub struct DownloadError {
    pub code: ErrorCode,
    pub message: String,
}

impl std::fmt::Display for DownloadError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.code, self.message)
    }
}

impl std::error::Error for DownloadError {}

/// The longest a download may run, however steadily it progresses (P17.14):
/// a long programme over a slow link, not a flat 30 minutes.
pub const DOWNLOAD_WALL_CLOCK: Duration = Duration::from_secs(4 * 3600);

/// A download that prints no line for this long is stopped (P17.14): with
/// `--progress`, yt-dlp prints a line per progress update, so silence means stalled.
pub const DOWNLOAD_IDLE: Duration = Duration::from_secs(10 * 60);

/// Options for one download.
pub struct DownloadOpts<'a> {
    /// Sent with the request. Many Greek portals 403 a bare fetch of a stream
    /// URL but serve it happily with the article page as the referer.
    pub referer: Option<&'a str>,
    pub user_agent: Option<&'a str>,
    pub cookie_header: Option<&'a str>,
    /// Netscape cookie jar for this domain (plan P3.5).
    pub cookie_jar: Option<&'a Path>,
    /// The jar's values: yt-dlp quotes a line it rejects, so every error text of a
    /// run that had a jar is scrubbed of them.
    pub cookie_values: &'a [String],
    /// Skip TLS verification. Off by default (defect D-17): a station that
    /// ingests whatever a MITM hands it is not a station with working ingest.
    pub insecure_tls: bool,
    pub max_height: u32,
    /// `None`: by the host ([`fragments_for`]).
    pub concurrent_fragments: Option<u32>,
    /// The wall clock of the whole download ([`DOWNLOAD_WALL_CLOCK`] by default).
    pub timeout: Duration,
    /// A download that prints nothing for this long has stalled (P17.14).
    pub idle_timeout: Duration,
    pub cancel: Option<CancellationToken>,
    /// Deno, for YouTube's JavaScript challenge (plan P6.8). `download`
    /// fills it from `bin/` when the caller leaves it empty.
    pub js_runtime: Option<&'a Path>,
    /// The pinned ffmpeg for the merge (P11.4e). `download` fills it from
    /// the downloader when the caller leaves it empty.
    pub ffmpeg: Option<&'a Path>,
    /// Which formats to ask for: the usual ones, or the second route's (P11.6).
    pub formats: FormatRoute,
    /// The second run at a site that refused a plain request (P22.4): yt-dlp
    /// asks as Chrome does. Never set by a caller: [`Downloader::download`] does.
    pub as_browser: bool,
    /// The largest file to download, in bytes (`--max-filesize`): a file-locker
    /// share (P11.15a2). yt-dlp skips a bigger one quietly, which ends as
    /// [`ErrorCode::ManualDownload`] with the limit named.
    pub max_filesize: Option<u64>,
    /// What the log may say of the address instead of its host and path: the
    /// site of a file-locker share, whose path carries its key (P11.15a4).
    pub log_label: Option<&'a str>,
}

/// The format selection of a download (P11.6).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum FormatRoute {
    /// H.264/AAC merged into MP4 where offered, else the best up to the cap.
    #[default]
    Usual,
    /// The second route after a source that failed probe, encode, wrap or the
    /// gate: another video codec at the same cap, else a file the site serves
    /// already merged as MP4 (no merge step of ours), both at least 720 lines
    /// high so the second try is no big drop in picture; else as usual.
    Second,
}

/// The lowest height the second route's own alternatives take (P11.6).
pub const SECOND_ROUTE_MIN_HEIGHT: u32 = 720;

/// The `-f` selector for `route`, every alternative capped at `h` but the last.
pub fn format_selector(route: FormatRoute, h: u32) -> String {
    match route {
        FormatRoute::Usual => format!(
            "bestvideo[height<={h}][vcodec^=avc1]+bestaudio[acodec^=mp4a]/\
             bestvideo[height<={h}]+bestaudio/best[height<={h}]/best"
        ),
        FormatRoute::Second => {
            let floor = SECOND_ROUTE_MIN_HEIGHT;
            format!(
                "bestvideo[height<={h}][height>={floor}][vcodec!^=avc1]+bestaudio/\
                 best[height<={h}][height>={floor}][ext=mp4]/best[height<={h}]/best"
            )
        }
    }
}

impl Default for DownloadOpts<'_> {
    fn default() -> Self {
        Self {
            referer: None,
            user_agent: None,
            cookie_header: None,
            cookie_jar: None,
            cookie_values: &[],
            insecure_tls: false,
            max_height: 1080,
            concurrent_fragments: None,
            timeout: DOWNLOAD_WALL_CLOCK,
            idle_timeout: DOWNLOAD_IDLE,
            cancel: None,
            js_runtime: None,
            ffmpeg: None,
            formats: FormatRoute::Usual,
            as_browser: false,
            max_filesize: None,
            log_label: None,
        }
    }
}

/// Hosts yt-dlp has a native extractor for, which want to be fetched as
/// themselves, never with another site's page context.
pub(crate) const VIDEO_PLATFORMS: &[&str] = &[
    "youtube.com",
    "youtu.be",
    "youtube-nocookie.com",
    "x.com",
    "twitter.com",
    "facebook.com",
    "fb.watch",
    "instagram.com",
    "tiktok.com",
    "vimeo.com",
    "dailymotion.com",
    "dai.ly",
    "streamable.com",
    "t.me",
    "telegram.me",
];

/// The `--match-filters` expression that keeps live and upcoming videos out.
/// Its skip message names it, which is how [`skipped_as_live`] recognises it.
pub const LIVE_FILTER: &str = "!is_live & live_status!=?is_upcoming";

/// Did yt-dlp skip the video because [`LIVE_FILTER`] did not pass? Without
/// `--print` it says `[download] <title> does not pass filter (<filter>),
/// skipping ..` on stdout; with our `--print` (which implies quiet) it says
/// nothing, so this is only a secondary signal: see [`empty_download_is_live`].
pub fn skipped_as_live(lines: &[String]) -> bool {
    lines.iter().any(|l| l.contains("does not pass filter") && l.contains(LIVE_FILTER))
}

/// What a download's log line says of `url` (P11.15a4): `label` when the caller
/// gives one (a file-locker share's site), else the host and path, never the query.
pub fn download_label(url: &str, label: Option<&str>) -> String {
    match label {
        Some(label) => label.to_string(),
        None => omni_core::cookies::host_and_path(url),
    }
}

/// The card's line for a file-locker share bigger than its limit of `bytes` (P11.15a2).
pub fn too_big_el(bytes: u64) -> String {
    format!(
        "Το αρχείο είναι μεγαλύτερο από {} GB (όριο locker.max_file_gb) και δεν κατέβηκε αυτόματα. Κατεβάστε το με το χέρι και χρησιμοποιήστε «Μεταφόρτωση αρχείου» σε αυτή την εργασία.",
        bytes >> 30
    )
}

/// yt-dlp exited 0 and produced no file. Was that the live filter skipping a
/// live or upcoming video? Yes if its skip line is in `lines`, or if `probe`
/// (yt-dlp's own `is_live` / `live_status` for the same address) says so. A
/// probe that cannot answer says no, and the caller reports the plain
/// "no file" error.
pub async fn empty_download_is_live<F, Fut>(lines: &[String], probe: F) -> bool
where
    F: FnOnce() -> Fut,
    Fut: std::future::Future<Output = Option<bool>>,
{
    skipped_as_live(lines) || probe().await == Some(true)
}

/// How many candidates [`choose_primary`] asks about, at most.
pub const MAX_LIVE_PROBES: usize = 3;

/// One video the job might take as its own.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Cand {
    pub url: String,
    /// Not the article's own: outside it, a link outside its body, a
    /// contextual glomex playlist. Held candidates are only taken when no
    /// other exists.
    pub held: bool,
    /// A platform video, whose live flag can be asked of yt-dlp. A raw
    /// stream has none (the generic extractor sets no `is_live`).
    pub probe_able: bool,
}

/// The candidates of a sniff for [`choose_primary`], in the sniffer's rank order. Every kind is
/// probe-able here (a raw stream or a player page can be gone as well as a platform post);
/// `held` says which are outside the article's own content.
pub fn sniffed_cands(streams: &[String], held: impl Fn(&str) -> bool) -> Vec<Cand> {
    streams.iter().map(|u| Cand { url: u.clone(), held: held(u), probe_able: true }).collect()
}

/// What a probe says about one candidate (P3.14, P3.15).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Probe {
    /// A live or upcoming stream: never taken.
    Live,
    /// The candidate is gone (see [`is_dead_candidate`]): never taken.
    Dead(ErrorCode),
    /// yt-dlp reads it.
    Ok,
    /// Timeout, a retryable or other failure, no answer: the candidate stays in play.
    Unknown,
}

impl Probe {
    /// From a length probe (`probe_media`), which knows live but not dead.
    pub fn from_length(info: Option<PlatformInfo>) -> Self {
        match info {
            Some(i) if i.live => Probe::Live,
            Some(_) => Probe::Ok,
            None => Probe::Unknown,
        }
    }
}

/// The outcome of [`choose_primary`]; `live` and `dead` are the candidates found so.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Choice {
    Primary { url: String, live: Vec<String>, dead: Vec<String> },
    /// Every candidate of the tier in play is a live video.
    AllLive { live: Vec<String> },
    /// Every candidate of the tier in play is known dead, or dead or live with none readable:
    /// `code` is the first dead one's.
    AllDead { code: ErrorCode, live: Vec<String> },
    /// There was no candidate.
    Nothing,
}

/// The job's video among `cands` (in the order the caller ranks them).
///
/// Only the article's own candidates (`!held`) are walked while any exist; a
/// held one is never a fallback for them. With none of the own, the held ones
/// are walked, which is how a page whose only video is held still yields it.
/// In the walk a probe-able candidate is asked (at most `max_probes` asks in
/// all); a live or dead one is skipped, and the first that is readable, unknown,
/// or not asked wins. A tier whose every candidate is known live is `AllLive`;
/// one with every candidate known dead, or dead and live with none readable, is
/// `AllDead` with the first dead code. One candidate is never asked: there is
/// nothing to choose, and the download itself decides.
pub async fn choose_primary<F, Fut>(cands: &[Cand], max_probes: usize, mut probe: F) -> Choice
where
    F: FnMut(String) -> Fut,
    Fut: std::future::Future<Output = Probe>,
{
    match cands {
        [] => return Choice::Nothing,
        [only] => return Choice::Primary { url: only.url.clone(), live: Vec::new(), dead: Vec::new() },
        _ => {}
    }
    let own: Vec<&Cand> = cands.iter().filter(|c| !c.held).collect();
    let tier: Vec<&Cand> = if own.is_empty() { cands.iter().collect() } else { own };
    let mut live = Vec::new();
    let mut dead: Vec<String> = Vec::new();
    let mut first_dead: Option<ErrorCode> = None;
    let mut asked = 0usize;
    for c in tier {
        if c.probe_able && asked < max_probes {
            asked += 1;
            match probe(c.url.clone()).await {
                Probe::Live => {
                    live.push(c.url.clone());
                    continue;
                }
                Probe::Dead(code) => {
                    first_dead.get_or_insert(code);
                    dead.push(c.url.clone());
                    continue;
                }
                Probe::Ok | Probe::Unknown => {}
            }
        }
        return Choice::Primary { url: c.url.clone(), live, dead };
    }
    match first_dead {
        Some(code) => Choice::AllDead { code, live },
        None => Choice::AllLive { live },
    }
}

/// Whether `url` is on YouTube.
pub fn is_youtube(url: &str) -> bool {
    let host = host_of(url);
    ["youtube.com", "youtu.be", "youtube-nocookie.com"]
        .iter()
        .any(|d| host == *d || host.ends_with(&format!(".{d}")))
}

pub(crate) fn host_of(url: &str) -> String {
    url.split_once("://")
        .map(|(_, rest)| rest)
        .unwrap_or(url)
        .split(['/', '?', '#'])
        .next()
        .unwrap_or("")
        .rsplit('@')
        .next()
        .unwrap_or("")
        .split(':')
        .next()
        .unwrap_or("")
        .to_ascii_lowercase()
}

/// Whether `url` is a page on a video platform (as opposed to a raw stream
/// or a news portal's article).
pub fn is_video_platform(url: &str) -> bool {
    let host = url
        .split_once("://")
        .map(|(_, rest)| rest)
        .unwrap_or(url)
        .split(['/', '?', '#'])
        .next()
        .unwrap_or("")
        .rsplit('@')
        .next()
        .unwrap_or("")
        .split(':')
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();
    VIDEO_PLATFORMS
        .iter()
        .any(|d| host == *d || host.ends_with(&format!(".{d}")))
}

pub struct Downloader {
    ytdl_path: PathBuf,
    /// When set, each run takes the live yt-dlp of this `bin\` at its start
    /// (`ytdl_exe_in`), instead of `ytdl_path` (P17.20c).
    live_bin: Option<PathBuf>,
    /// `deno.exe` next to yt-dlp, when it is there.
    deno: Option<PathBuf>,
    /// The ffmpeg the daemon resolved, handed to every run ([`hardening_args`]).
    ffmpeg: Option<PathBuf>,
    /// The site's cookie jar file for the probes of this value (P3.5); a
    /// download takes its own from `DownloadOpts::cookie_jar`.
    cookie_jar: Option<PathBuf>,
    cookie_values: Vec<String>,
    /// Every run on a video platform waits here for its turn (P11.4).
    pacer: HostPacer,
    /// Told of a wait for a turn longer than [`crate::pacing::NOTE_WAIT_OVER`].
    on_wait: Option<WaitNote>,
    /// Told that a refused run is tried once more as a browser (P22.4).
    on_browser_try: Option<BrowserTryNote>,
    /// Told what a finished download says of itself (P23.2).
    on_words: Option<WordsNote>,
    /// Not a job's: a cool-down is reported at once, not waited out (see [`paced`]).
    fail_fast: bool,
    /// Not started at all unless the platform has a free turn (see [`paced_if_free`]).
    if_free: bool,
    /// The internal networks this value's egress proxy admits; `None`: the
    /// daemon's ([`omni_core::egress_proxy::allow`]).
    egress_allow: Option<omni_core::net::CidrSet>,
}

/// Told the platform key and the wait when a run waited for its turn.
pub type WaitNote = std::sync::Arc<dyn Fn(&'static str, Duration) + Send + Sync>;

/// Told what a finished download says of itself: `title`, `uploader` and
/// `description`. Never to be logged.
pub type WordsNote = std::sync::Arc<dyn Fn(LinkInfo) + Send + Sync>;

/// Starts the download's line of words ([`SOURCE_WORDS`]).
const WORDS_MARK: &str = "OMNIWORDS";
/// Printed with the path of the finished file. JSON, so a title's line breaks
/// are escaped and nothing in it can start a line.
const SOURCE_WORDS: &str = "after_move:OMNIWORDS %(.{title,uploader,description})j";

/// What a download run printed besides its progress.
#[derive(Default)]
struct Printed {
    /// The path of `--print after_move:filepath`, and any other line.
    lines: Vec<String>,
    /// The last line that began with [`WORDS_MARK`], without it: never a path.
    words: Option<String>,
}

impl Printed {
    fn take(&mut self, line: &str) {
        let line = line.trim();
        if let Some(words) = line.strip_prefix(WORDS_MARK) {
            self.words = Some(words.to_string());
        } else if !line.is_empty() {
            self.lines.push(line.to_string());
        }
    }

    /// The words; `None` when missing, broken, or cut at the line's limit.
    fn said(&self) -> Option<LinkInfo> {
        let line = self.words.as_deref().filter(|w| w.len() < omni_core::process::LINE_CAP)?;
        let words = serde_json::from_str(line.trim()).ok()?;
        let info = LinkInfo {
            title: said_in(&words, "title", 200),
            uploader: said_in(&words, "uploader", 200),
            description: said_in(&words, "description", 2000),
            ..Default::default()
        };
        (info != LinkInfo::default()).then_some(info)
    }
}

/// Told that a site refused a plain request and is asked as a browser next.
pub type BrowserTryNote = std::sync::Arc<dyn Fn() + Send + Sync>;

/// A run that never started because its wait for a turn was cancelled: read
/// like a cancelled run by every caller.
fn cancelled_before_start() -> RunOutcome {
    RunOutcome {
        exit_code: None,
        success: false,
        elapsed: Duration::ZERO,
        stdout: String::new(),
        stderr_tail: String::new(),
        timed_out: false,
        cancelled: true,
        stalled: false,
    }
}

/// A run that was not started because `key` is cooling down for `left`: a
/// failure whose error line classifies as RATE_LIMITED and says so.
fn cooling_down(key: &str, left: Duration) -> RunOutcome {
    RunOutcome { stderr_tail: crate::pacing::cooling_down_line(key, left), cancelled: false, ..cancelled_before_start() }
}

/// Where a download keeps its turn on the platform, so its stdout handler can
/// give it back at the first progress line ([`release_turn`]).
pub(crate) type TurnSlot = std::sync::Arc<std::sync::Mutex<Option<PacePermit>>>;

/// Give back the turn in `slot`, if it is still there. Taking it out of the
/// slot is what makes the release happen once, whoever comes first.
pub(crate) fn release_turn(slot: &TurnSlot) {
    let permit = slot.lock().unwrap_or_else(|p| p.into_inner()).take();
    drop(permit);
}

/// A progress line of the download (`rest` after `OMNIPROGRESS `), parsed. The
/// first one parsed means extraction is over and bytes are flowing: the turn
/// on the platform is given back then, not when the transfer ends (P11.4).
fn progress_line(rest: &str, turn: &TurnSlot) -> Option<DownloadProgress> {
    let p = parse_progress(rest)?;
    release_turn(turn);
    Some(p)
}

/// Run a yt-dlp process (`start`) whose target is `url`, paced (P11.4): on a
/// video platform the turn is taken immediately before the start, so the
/// process's own timeout does not count the wait, and held until the process
/// ends. With `early`, the turn is kept in that slot instead, and whoever
/// takes it out first gives it back: the download's first progress line
/// (the platform's bot check reacts to the burst of page and API requests at
/// the start of a run, not to the transfer), or the end of the process. The
/// wait ends early with `cancel`, and the run then reads as cancelled. A run
/// the platform refused as a rate limit holds every new start there for
/// [`RATE_LIMIT_COOL_DOWN`], whether or not it still held its turn. Any other
/// link starts at once.
///
/// `fail_fast` is for a caller that is not a job: during a cool-down with more
/// than [`crate::pacing::FAIL_FAST_COOL_DOWN_OVER`] left the run is not started
/// and comes back at once as a failure whose error line says the platform is
/// cooling down (RATE_LIMITED), instead of waiting against the caller's own
/// time limit. A job (`false`) waits the cool-down out.
///
/// Every yt-dlp start of this module goes through here.
pub(crate) async fn paced<F, Fut>(
    pacer: &HostPacer,
    url: &str,
    cancel: Option<&CancellationToken>,
    on_wait: Option<&WaitNote>,
    early: Option<&TurnSlot>,
    fail_fast: bool,
    start: F,
) -> Result<RunOutcome>
where
    F: FnOnce() -> Fut,
    Fut: std::future::Future<Output = Result<RunOutcome>>,
{
    let Some(key) = platform_key(url) else {
        return start().await;
    };
    let never = CancellationToken::new();
    let acquired = if fail_fast {
        pacer.acquire_unless_cooling(key, cancel.unwrap_or(&never)).await
    } else {
        pacer.acquire(key, cancel.unwrap_or(&never)).await.map_err(|_| Refused::Cancelled)
    };
    let permit = match acquired {
        Ok(p) => p,
        Err(Refused::Cancelled) => return Ok(cancelled_before_start()),
        Err(Refused::CoolingDown(left)) => {
            info!("yt-dlp not started: {key} is cooling down for {} s", left.as_secs());
            return Ok(cooling_down(key, left));
        }
    };
    if permit.waited() > crate::pacing::NOTE_WAIT_OVER {
        info!("yt-dlp waited {} s for its turn on {key}", permit.waited().as_secs());
        if let Some(note) = on_wait {
            note(key, permit.waited());
        }
    }
    in_turn(pacer, key, permit, early, start).await
}

/// A run that has its turn on `key`: held (or kept in `early`'s slot) while it
/// lasts, and a rate limit it meets holds the next starts ([`paced`]).
async fn in_turn<F, Fut>(pacer: &HostPacer, key: &'static str, permit: PacePermit, early: Option<&TurnSlot>, start: F) -> Result<RunOutcome>
where
    F: FnOnce() -> Fut,
    Fut: std::future::Future<Output = Result<RunOutcome>>,
{
    let held = match early {
        Some(slot) => {
            *slot.lock().unwrap_or_else(|p| p.into_inner()) = Some(permit);
            None
        }
        None => Some(permit),
    };
    // The slot's turn goes back when this run ends, or when it is dropped
    // (cancelled) first, if no progress line gave it back already.
    let give_back = GiveBackAtEnd(early);
    let outcome = start().await;
    if let Ok(o) = &outcome {
        if !o.success && !o.timed_out && !o.cancelled && classify_download_error(&yt_dlp_words(&o.stderr_tail)) == ErrorCode::RateLimited {
            warn!("{key} is limiting our requests; no new yt-dlp start there for {} s", RATE_LIMIT_COOL_DOWN.as_secs());
            pacer.penalize(key, RATE_LIMIT_COOL_DOWN);
        }
    }
    drop(give_back);
    drop(held);
    outcome
}

/// [`paced`] for a run nothing depends on (P23.2): it takes no place in the
/// line. When the platform has no free turn at this moment the run is not
/// started and comes back as a failure.
async fn paced_if_free<F, Fut>(pacer: &HostPacer, url: &str, start: F) -> Result<RunOutcome>
where
    F: FnOnce() -> Fut,
    Fut: std::future::Future<Output = Result<RunOutcome>>,
{
    let Some(key) = platform_key(url) else {
        return start().await;
    };
    match pacer.try_acquire(key) {
        Some(permit) => in_turn(pacer, key, permit, None, start).await,
        None => Ok(RunOutcome { stderr_tail: format!("ERROR: no free turn on {key}"), cancelled: false, ..cancelled_before_start() }),
    }
}

/// Gives back the turn left in a download's slot when dropped.
struct GiveBackAtEnd<'a>(Option<&'a TurnSlot>);

impl Drop for GiveBackAtEnd<'_> {
    fn drop(&mut self) {
        if let Some(slot) = self.0 {
            release_turn(slot);
        }
    }
}

/// `line` without any of the jar's `values` (and without query strings, see
/// [`omni_core::cookies::scrub_detail`]); unchanged when there is no jar.
pub(crate) fn scrub_error(line: String, values: &[String]) -> String {
    if values.is_empty() {
        line
    } else {
        omni_core::cookies::scrub_detail(&line, values)
    }
}

/// A run's arguments behind its egress proxy (P18.9): `--proxy <url>` first,
/// the built arguments after it unchanged. A proxy that did not start fails
/// the run closed, as a retryable network fault: yt-dlp never runs with a
/// direct connection.
pub fn behind_proxy(proxy: std::result::Result<String, String>, args: Vec<String>) -> Result<Vec<String>> {
    match proxy {
        Ok(url) => Ok(["--proxy".to_string(), url].into_iter().chain(args).collect()),
        Err(e) => Err(anyhow::Error::new(DownloadError {
            code: ErrorCode::Network,
            message: format!("the egress proxy did not start ({e}); yt-dlp is not run without it"),
        })
        .context(ErrorCode::Network.as_str())),
    }
}

/// `--cookies <path>` when a jar is given.
fn cookie_args(jar: Option<&Path>) -> Vec<String> {
    match jar {
        Some(p) => vec!["--cookies".into(), p.to_string_lossy().into_owned()],
        None => Vec::new(),
    }
}

/// `--js-runtimes deno:<path>`: yt-dlp only looks for Deno on PATH by
/// itself, and the service's PATH has no bin/.
fn js_runtime_args(deno: Option<&Path>) -> Vec<String> {
    match deno {
        Some(p) => vec!["--js-runtimes".into(), format!("deno:{}", p.display())],
        None => Vec::new(),
    }
}

/// The flags every yt-dlp run of an extraction, a probe or a download starts
/// with (P11.4e): no `yt-dlp.conf` and no plugin folder of the account's
/// profile changes what it does, and the merge uses the pinned ffmpeg, not
/// whichever one yt-dlp finds.
/// `--encoding utf-8`: on a pipe yt-dlp otherwise writes in the ANSI code
/// page (cp1253 on a Greek Windows), and the runner reads UTF-8 (P17.13).
///
/// `--ffmpeg-location` is decided from the path's text alone (no disk access).
/// yt-dlp looks for `ffmpeg` inside a folder it is given, and checks that a
/// file it is given exists:
/// - a bare name with no folder part (`ffmpeg.exe`, found on PATH): no
///   location, yt-dlp finds it the way the encoder does;
/// - `…\ffmpeg.exe` or `…\ffmpeg` (any case): its folder;
/// - any other name: the path as it is, a renamed binary
///   (`ffmpeg-arm64.exe`) or a folder (`…\bin`, `…\ffmpeg-7.1`).
///
/// `None` leaves the location to yt-dlp.
pub fn hardening_args(ffmpeg: Option<&Path>) -> Vec<String> {
    let mut args = vec![
        "--ignore-config".to_string(),
        "--no-plugin-dirs".to_string(),
        "--encoding".to_string(),
        "utf-8".to_string(),
    ];
    if let Some(p) = ffmpeg {
        let dir = p.parent().filter(|d| !d.as_os_str().is_empty());
        let named_ffmpeg = p.file_name().and_then(|n| n.to_str()).is_some_and(|n| {
            n.eq_ignore_ascii_case("ffmpeg.exe") || n.eq_ignore_ascii_case("ffmpeg")
        });
        let location = match dir {
            None => None,
            Some(dir) if named_ffmpeg => Some(dir),
            Some(_) => Some(p),
        };
        if let Some(location) = location {
            args.push("--ffmpeg-location".into());
            args.push(location.to_string_lossy().into_owned());
        }
    }
    args
}

/// The flags of a run that asks as Chrome does, handshake and headers (P22.4).
/// yt-dlp's own help warns that forcing it can slow a download, so only after a
/// plain request was refused.
const AS_BROWSER_ARGS: [&str; 4] = ["--impersonate", "chrome", "--extractor-args", "generic:impersonate"];

/// How many fragments of `url` are fetched at once: 4 from a platform, which
/// counts requests, 8 from any other host.
pub fn fragments_for(url: &str) -> u32 {
    if is_video_platform(url) {
        4
    } else {
        8
    }
}

/// Whether `yt-dlp --list-impersonate-targets` names a Chrome it can use. The
/// table may follow warnings; a target whose library is missing is listed as
/// `(unavailable)`.
pub fn lists_chrome(stdout: &str) -> bool {
    stdout.lines().map(|l| l.trim().to_ascii_lowercase()).any(|l| {
        let client = l.split_whitespace().next().unwrap_or("");
        (client == "chrome" || client.starts_with("chrome-")) && !l.contains("unavailable")
    })
}

/// Whether a run ended because a site that is no platform refused a plain
/// request (HTTP 403), which a browser may not be. A login wall, a country
/// block and a protected video have their own codes and are not.
fn refused_plainly(url: &str, o: &RunOutcome) -> bool {
    !o.success
        && !o.timed_out
        && !o.cancelled
        && !is_video_platform(url)
        && !o.stderr_tail.to_ascii_lowercase().contains("drm")
        && classify_download_error(&o.stderr_tail) == ErrorCode::Http403
}

/// `run(false)`, and when the site refused it plainly, `run(true)` once at
/// once (P22.4), if `available` says yt-dlp can. The second run counts when it
/// succeeds or was cancelled; else the first refusal is the answer, as before.
async fn plain_then_as_browser<A, R, Fut>(
    url: &str,
    cancel: Option<&CancellationToken>,
    available: A,
    note: impl Fn(),
    mut run: R,
) -> Result<RunOutcome>
where
    A: std::future::Future<Output = bool>,
    R: FnMut(bool) -> Fut,
    Fut: std::future::Future<Output = Result<RunOutcome>>,
{
    let cancelled = || cancel.is_some_and(|c| c.is_cancelled());
    let first = run(false).await?;
    if !refused_plainly(url, &first) || cancelled() || !available.await || cancelled() {
        return Ok(first);
    }
    note();
    match run(true).await {
        Ok(second) if second.success || second.cancelled => Ok(second),
        _ => Ok(first),
    }
}

/// The answers of [`Downloader::can_ask_as_browser`], by program, size and
/// time: an updated yt-dlp is asked again.
type BrowserAnswers = std::collections::HashMap<(PathBuf, u64, Option<std::time::SystemTime>), bool>;
static CAN_ASK_AS_BROWSER: std::sync::LazyLock<std::sync::Mutex<BrowserAnswers>> = std::sync::LazyLock::new(Default::default);

/// What a yt-dlp run is given for `url` (P18.29): video K of a post with several
/// ([`omni_core::urlnorm::post_item`]) is the post's address without our
/// fragment and `--playlist-items K`; any other link is itself and `1`.
fn target(url: &str) -> (&str, String) {
    match omni_core::urlnorm::post_item(url) {
        Some((base, k)) => (base, k.to_string()),
        None => (url, "1".to_string()),
    }
}

impl Downloader {
    /// A downloader whose runs on a video platform wait for their turn in
    /// `pacer` (P11.4): the daemon's engine's, shared by everything that runs
    /// yt-dlp in the process. It is not a job's: a platform cooling down after
    /// a rate limit is reported at once ([`paced`]'s `fail_fast`), unless
    /// [`Self::for_a_job`] says otherwise.
    /// `ffmpeg` is the path the daemon resolved for its own ffmpeg (P11.4e).
    pub fn new<P: AsRef<Path>>(ytdl_path: P, ffmpeg: Option<&Path>, pacer: &HostPacer) -> Self {
        let ytdl_path = ytdl_path.as_ref().to_path_buf();
        // bin/deno.exe sits next to the legacy bin/yt-dlp.exe, and one level
        // up from the folder build's bin/yt-dlp/yt-dlp.exe (plan P2.10).
        let deno = ytdl_path
            .ancestors()
            .skip(1)
            .take(2)
            .map(|d| d.join("deno.exe"))
            .find(|p| p.is_file());
        Self {
            ytdl_path,
            live_bin: None,
            deno,
            ffmpeg: ffmpeg.map(Path::to_path_buf),
            cookie_jar: None,
            cookie_values: Vec::new(),
            pacer: pacer.clone(),
            on_wait: None,
            on_browser_try: None,
            on_words: None,
            fail_fast: true,
            if_free: false,
            egress_allow: None,
        }
    }

    /// Each run takes the live yt-dlp of `bin_dir` when it starts (the folder
    /// build once installed, else the one-file exe), so a build installed or
    /// updated during the run is used by the next run (P17.20c). Swaps rename
    /// whole folders, so a run always starts a complete build. `None`: the
    /// path given to [`Self::new`] (a `ytdl_path` set in config.json).
    pub fn resolving_live_in(mut self, bin_dir: Option<&Path>) -> Self {
        self.live_bin = bin_dir.map(Path::to_path_buf);
        self
    }

    /// The yt-dlp the next run starts.
    pub fn ytdl(&self) -> PathBuf {
        match &self.live_bin {
            Some(bin) => omni_core::dependencies::ytdl_exe_in(bin),
            None => self.ytdl_path.clone(),
        }
    }

    /// A job's runs: they wait out a cool-down like any other wait for a turn
    /// (the job has no time limit of its own around them).
    pub fn for_a_job(mut self) -> Self {
        self.fail_fast = false;
        self
    }

    /// Runs that must hold nothing back (the lookup of a name, P23.2): one
    /// that would have to wait for its turn is not started and fails.
    pub fn only_if_free(mut self) -> Self {
        self.if_free = true;
        self
    }

    /// Tell `note` of a wait for a turn longer than two seconds (the job's history, P11.4).
    pub fn on_pace_wait(mut self, note: WaitNote) -> Self {
        self.on_wait = Some(note);
        self
    }

    /// Tell `note` when a refused run is tried again as a browser (P22.4).
    pub fn on_browser_try(mut self, note: BrowserTryNote) -> Self {
        self.on_browser_try = Some(note);
        self
    }

    /// Tell `note` what a finished download says of itself (P23.2).
    pub fn on_words(mut self, note: Option<WordsNote>) -> Self {
        self.on_words = note;
        self
    }

    fn note_words(&self, printed: &Printed) {
        if let (Some(note), Some(info)) = (&self.on_words, printed.said()) {
            note(info);
        }
    }

    fn note_browser_try(&self) {
        info!("yt-dlp: the site refused a plain request; trying as a browser");
        if let Some(note) = &self.on_browser_try {
            note();
        }
    }

    /// Whether this yt-dlp can ask as Chrome (P22.4): asked of it once, and
    /// again when it was updated. It opens no connection for that. No answer in
    /// 20 s is no, and not kept.
    async fn can_ask_as_browser(&self, cancel: Option<&CancellationToken>) -> bool {
        let ytdl = self.ytdl();
        let Ok(meta) = std::fs::metadata(&ytdl) else { return false };
        let key = (ytdl.clone(), meta.len(), meta.modified().ok());
        if let Some(known) = CAN_ASK_AS_BROWSER.lock().unwrap_or_else(|p| p.into_inner()).get(&key) {
            return *known;
        }
        let mut opts = RunOpts::new(Duration::from_secs(20)).capture_stdout();
        if let Some(c) = cancel {
            opts = opts.with_cancel(c.clone());
        }
        let args = hardening_args(None).into_iter().chain(["--no-update".to_string(), "--list-impersonate-targets".to_string()]);
        match run(&ytdl, args, opts).await {
            Ok(o) if o.success => {
                let can = lists_chrome(&o.stdout);
                CAN_ASK_AS_BROWSER.lock().unwrap_or_else(|p| p.into_inner()).insert(key, can);
                can
            }
            _ => false,
        }
    }

    /// One yt-dlp run at `url`, through [`paced`]; `early` as there (the
    /// download's slot, `None` for a probe, which holds its turn to the end).
    async fn run_ytdlp(
        &self,
        url: &str,
        args: Vec<String>,
        opts: RunOpts,
        cancel: Option<&CancellationToken>,
        early: Option<&TurnSlot>,
    ) -> Result<RunOutcome> {
        // yt-dlp's ffmpeg inherits this environment: no host list around the proxy.
        let opts = opts.without_env(omni_core::egress_proxy::BYPASS_ENV);
        let start = || {
            // Resolved when the turn comes, as the run starts (P17.20c).
            let ytdl = self.ytdl();
            let allow = self.egress_allow.clone().unwrap_or_else(omni_core::egress_proxy::allow);
            async move {
                // Every connection of the run, every redirect hop and every
                // segment (yt-dlp hands its proxy to ffmpeg) goes through the
                // run's own egress proxy (P18.9), held until the run ends.
                let proxy = omni_core::egress_proxy::start_open(allow).await;
                let args = behind_proxy(proxy.as_ref().map(|p| p.url()).map_err(|e| e.to_string()), args)?;
                let outcome = run(&ytdl, args, opts).await;
                drop(proxy);
                outcome
            }
        };
        if self.if_free {
            return paced_if_free(&self.pacer, url, start).await;
        }
        paced(&self.pacer, url, cancel, self.on_wait.as_ref(), early, self.fail_fast, start).await
    }

    /// Runs through this value admit `allow` as internal networks, not the
    /// daemon's [`omni_core::egress_proxy::allow`] (tests on loopback hosts).
    pub fn with_egress(mut self, allow: omni_core::net::CidrSet) -> Self {
        self.egress_allow = Some(allow);
        self
    }

    /// A probe's run, as `run_capture` runs it: stdout kept. The public probes
    /// have no token (their callers drop the future to cancel them, which also
    /// ends the wait); the download's own live probe passes the job's.
    async fn capture(&self, url: &str, args: Vec<String>, timeout: Duration, cancel: Option<&CancellationToken>) -> Result<RunOutcome> {
        let mut opts = RunOpts::new(timeout).capture_stdout();
        if let Some(token) = cancel {
            opts = opts.with_cancel(token.clone());
        }
        self.run_ytdlp(url, args, opts, cancel, None).await
    }

    /// Probes made through this value carry the jar file (plan P3.5). The caller
    /// keeps the file alive for the call and removes it after.
    pub fn with_cookie_jar(mut self, jar: Option<&crate::cookie_file::CookieFile>) -> Self {
        self.cookie_jar = jar.map(|j| j.path().to_path_buf());
        self.cookie_values = jar.map(|j| j.values().to_vec()).unwrap_or_default();
        self
    }

    /// A yt-dlp error line as it may be stored, logged or returned: with a jar
    /// in play, without its values.
    fn scrubbed(&self, line: String) -> String {
        scrub_error(line, &self.cookie_values)
    }

    /// Build the yt-dlp argument vector.
    ///
    /// Pure, so the format selection and the hardening flags are unit-testable
    /// without a network.
    pub fn build_args(url: &str, output_dir: &Path, opts: &DownloadOpts<'_>) -> Vec<String> {
        let (url, item) = target(url);
        let h = opts.max_height;
        let mut args = hardening_args(opts.ffmpeg);
        if opts.as_browser {
            args.extend(AS_BROWSER_ARGS.map(String::from));
        }
        args.extend::<Vec<String>>(vec![
            // Never pull 4K to downscale it to 1080 (defect D-18): on a news
            // deadline that is minutes of wasted download for no visible gain,
            // since the output is 1080i50 either way. Prefer H.264/AAC so the
            // merge is a remux rather than a re-encode.
            "-f".into(),
            format_selector(opts.formats, h),
            "--merge-output-format".into(),
            "mp4".into(),
            // A journalist's link often carries a playlist id; ingesting the
            // whole playlist would flood the watchfolder.
            "--no-playlist".into(),
            // --no-playlist does not stop a news page that yt-dlp's generic
            // extractor reads as a playlist of its embeds: an iefimerida.gr
            // article with four Streamable videos downloaded all four into
            // one job and delivered one of them. The page's other videos are
            // queued as their own jobs (`page_videos`). Video K of an X post
            // with several is its own job too, and takes its K (P18.29).
            "--playlist-items".into(),
            item,
            // A live or upcoming video is skipped, not recorded: yt-dlp
            // downloads a live YouTube stream without error and the job sat in
            // DOWNLOAD until the timeout (protothema, 2026-10-17). A raw HLS list
            // without an end is live to yt-dlp too, and is skipped. `?` lets a video
            // whose live status is unknown (a plain mp4) through: not guarded here.
            "--match-filters".into(),
            LIVE_FILTER.into(),
            "--retries".into(),
            "5".into(),
            "--fragment-retries".into(),
            "10".into(),
            "--retry-sleep".into(),
            "exp=1:30".into(),
            // The untyped sleep above is for http only.
            "--retry-sleep".into(),
            "fragment:exp=1:20".into(),
            // A segment that never arrives ends the run (P25.4). By default
            // yt-dlp leaves it out and exits 0 without a word: a file of the
            // full length with a hole in it, on its way to air. No live
            // recording is lost: LIVE_FILTER lets none start.
            "--abort-on-unavailable-fragments".into(),
            // An extractor may ask for ffmpeg (protocol `m3u8`), which skips a
            // segment it cannot get and exits 0: yt-dlp's own downloader takes
            // these lists instead (P25.9). A SAMPLE-AES list and a YouTube clip (a
            // start and end time) go to ffmpeg whatever we say, and there its
            // warnings, which yt-dlp silences, are the only sign of a lost segment
            // ([`lost_a_segment`]). No `-seg_max_retry`: it breaks the clip links.
            "--downloader".into(),
            "m3u8:native".into(),
            "--downloader-args".into(),
            "ffmpeg_i:-loglevel warning".into(),
            "--socket-timeout".into(),
            "30".into(),
            "--concurrent-fragments".into(),
            opts.concurrent_fragments.unwrap_or_else(|| fragments_for(url)).to_string(),
            // Never resume a `.part` left by an earlier or cancelled run: the
            // same job may be retried with a different link (P1.15).
            "--no-continue".into(),
            // The file keeps its download time, not the server's Last-Modified.
            "--no-mtime".into(),
            // Nor take a complete `source.*` left in a kept workspace (a
            // restart or reap, then an override to a new link) as "already
            // downloaded": that would deliver the old link's video (P1.16).
            "--force-overwrites".into(),
            // `--print` implies `--quiet`, which hides progress; without this
            // flag the pinned yt-dlp prints no OMNIPROGRESS line, the desk's
            // bar never moves, the platform turn is held to the end (P11.4),
            // and the idle limit would kill every long download (P17.14).
            "--progress".into(),
            "--newline".into(),
            "--no-warnings".into(),
            "--no-color".into(),
            // Machine-readable progress instead of scraping the human format.
            "--progress-template".into(),
            "download:OMNIPROGRESS %(progress.downloaded_bytes)s %(progress.total_bytes_estimate)s \
             %(progress.speed)s %(progress.eta)s"
                .into(),
            // The definitive output path, instead of guessing by scanning the
            // directory for a name we hope matches (defect D-18).
            "--print".into(),
            "after_move:filepath".into(),
            // What the video says of itself, for the desk (P23.2): the same moment, a
            // line of its own ([`Printed`]).
            "--print".into(),
            SOURCE_WORDS.into(),
            "-o".into(),
            output_dir
                .join("source.%(ext)s")
                .to_string_lossy()
                .into_owned(),
        ]);

        // A file-locker share's download is bounded (P11.15a2).
        if let Some(bytes) = opts.max_filesize {
            args.push("--max-filesize".into());
            args.push(bytes.to_string());
        }
        if opts.insecure_tls {
            args.push("--no-check-certificates".into());
        }
        args.extend(js_runtime_args(opts.js_runtime));
        // The article page's session (referer, browser UA, its cookies) is for
        // raw streams on the portal's own CDN. A video platform the sniffer
        // found embedded in the article is fetched by yt-dlp's own extractor,
        // and the platform rejects a foreign referer: X's video CDN answers
        // 403 to an x.com post fetched "from" a news article.
        if !is_video_platform(url) {
            if let Some(r) = opts.referer {
                args.push("--referer".into());
                args.push(r.to_string());
            }
            // Asking as Chrome, its own user agent goes with its handshake.
            if let Some(ua) = opts.user_agent.filter(|_| !opts.as_browser) {
                args.push("--user-agent".into());
                args.push(ua.to_string());
            }
            if let Some(c) = opts.cookie_header {
                args.push("--add-header".into());
                args.push(format!("Cookie: {c}"));
            }
        }
        if let Some(jar) = opts.cookie_jar {
            args.push("--cookies".into());
            args.push(jar.to_string_lossy().into_owned());
        }

        args.push(url.to_string());
        args
    }

    /// `opts` with this downloader's Deno and ffmpeg where the caller left them empty.
    fn own_tools<'a>(&'a self, mut opts: DownloadOpts<'a>) -> DownloadOpts<'a> {
        if opts.js_runtime.is_none() {
            opts.js_runtime = self.deno.as_deref();
        }
        if opts.ffmpeg.is_none() {
            opts.ffmpeg = self.ffmpeg.as_deref();
        }
        opts
    }

    /// Download `url` into `output_dir`, reporting progress.
    ///
    /// Returns the downloaded file, or a [`DownloadError`] carrying the
    /// classified reason.
    pub async fn download<F>(
        &self,
        job_id: i64,
        url: &str,
        output_dir: &Path,
        opts: DownloadOpts<'_>,
        on_progress: F,
    ) -> Result<PathBuf>
    where
        F: FnMut(DownloadProgress) + Send + 'static,
    {
        tokio::fs::create_dir_all(output_dir).await?;
        let opts = self.own_tools(opts);
        // A second run as a browser (P22.4) reports its progress the same way.
        let on_progress = std::sync::Arc::new(std::sync::Mutex::new(on_progress));

        info!("Job #{job_id}: downloading {}", download_label(url, opts.log_label));

        // yt-dlp prints the final path on stdout as well as progress lines, so
        // both are collected from the same stream.
        let printed_lines = std::sync::Arc::new(std::sync::Mutex::new(Printed::default()));
        let (opts_of, printed, progress) = (&opts, &printed_lines, &on_progress);
        let one_run = |as_browser: bool| {
            let args = Self::build_args(url, output_dir, &DownloadOpts { as_browser, cancel: None, ..*opts_of });
            let (sink, on_progress) = (printed.clone(), progress.clone());
            async move {
                *sink.lock().unwrap() = Printed::default();
                // The turn on the platform (P11.4), given back at the first progress
                // line: extraction is over and the transfer has begun.
                let turn: TurnSlot = std::sync::Arc::new(std::sync::Mutex::new(None));
                let first_progress = turn.clone();

                // A stream yt-dlp hands to ffmpeg (an HLS it cannot fetch natively)
                // prints nothing until the end, so the growth of the files in the
                // job's download folder counts as activity too (P17.14).
                let mut run_opts = RunOpts::new(opts_of.timeout)
                    .with_idle_timeout(opts_of.idle_timeout)
                    .with_activity_dir(output_dir)
                    .on_stdout_line(move |line| {
                        if let Some(rest) = line.strip_prefix("OMNIPROGRESS ") {
                            if let Some(p) = progress_line(rest, &first_progress) {
                                (on_progress.lock().unwrap_or_else(|p| p.into_inner()))(p);
                            }
                        } else {
                            sink.lock().unwrap().take(line);
                        }
                    });
                // ffmpeg's warnings on that route say when a segment was lost (P25.9);
                // one real run wrote 25 KB, and the default tail lost the line.
                run_opts.stderr_tail_bytes = 4 << 20;
                if let Some(token) = opts_of.cancel.clone() {
                    run_opts = run_opts.with_cancel(token);
                }

                // The workspace is this job's own; a `source.*` left by an earlier
                // owner must not be mistaken for this run's file by the fallback scan.
                if let Err(e) = clear_stale_sources_when_free(output_dir).await {
                    return Err(DownloadError {
                        code: stale_source_code(&e),
                        message: format!("could not clear a leftover source file in {output_dir:?}: {e}"),
                    }
                    .into());
                }
                let mut outcome = self
                    .run_ytdlp(url, args, run_opts, opts_of.cancel.as_ref(), Some(&turn))
                    .await
                    .with_context(|| format!("Could not run yt-dlp at {:?}", self.ytdl()))?;
                let lost = lost_a_segment(&outcome.stderr_tail);
                outcome.stderr_tail = yt_dlp_words(&outcome.stderr_tail);
                if outcome.success && lost {
                    // It exited 0 with a hole in the file: the file is dropped and
                    // the attempt failed (P25.9). One that cannot be removed now is
                    // cleared, or refused, before the next run.
                    let _ = clear_stale_sources_when_free(output_dir).await;
                    return Err(DownloadError {
                        code: ErrorCode::Network,
                        message: "a segment of the stream never arrived; the video would have a hole".to_string(),
                    }
                    .into());
                }
                Ok(outcome)
            }
        };
        let outcome = plain_then_as_browser(
            url,
            opts.cancel.as_ref(),
            self.can_ask_as_browser(opts.cancel.as_ref()),
            || self.note_browser_try(),
            one_run,
        )
        .await?;

        if !outcome.success {
            let code = if outcome.timed_out {
                ErrorCode::DownloadTimeout
            } else if outcome.cancelled {
                ErrorCode::PipelineFailed
            } else {
                classify_for_url(url, &outcome.stderr_tail)
            };
            let line = if outcome.timed_out {
                timeout_message(outcome.stalled, opts.idle_timeout, opts.timeout, &outcome.stderr_tail)
            } else {
                first_error_line(&outcome.stderr_tail)
            };
            return Err(DownloadError { code, message: scrub_error(line, opts.cookie_values) }.into());
        }

        // `--print after_move:filepath` gives the real path. Fall back to a
        // directory scan only if that produced nothing usable, because a wrong
        // guess here feeds the wrong file to the transcoder.
        let printed = std::mem::take(&mut *printed_lines.lock().unwrap());
        if let Some(p) = printed_path_in_dir(&printed.lines, output_dir) {
            self.note_words(&printed);
            return Ok(p);
        }
        warn!("Job #{job_id}: yt-dlp did not print a usable output path; scanning {output_dir:?}");
        if let Some(p) = find_downloaded_file(output_dir).await {
            self.note_words(&printed);
            return Ok(p);
        }
        // With a size limit (a file-locker share, P11.15a2) exit 0 and nothing written is
        // yt-dlp skipping a bigger file (`--print` keeps its skip line quiet). Said before
        // the live probe, which would ask the share's address again.
        if let Some(bytes) = opts.max_filesize {
            return Err(DownloadError { code: ErrorCode::ManualDownload, message: too_big_el(bytes) }.into());
        }
        // Exit 0 and nothing written is what the live filter leaves behind
        // (`--print` keeps its skip message quiet): ask yt-dlp whether the
        // video is live or upcoming. Same jar as the download; the probe takes
        // no referer or user agent.
        let prober = Downloader {
            ytdl_path: self.ytdl_path.clone(),
            live_bin: self.live_bin.clone(),
            deno: self.deno.clone(),
            ffmpeg: opts.ffmpeg.map(Path::to_path_buf),
            cookie_jar: opts.cookie_jar.map(Path::to_path_buf).or_else(|| self.cookie_jar.clone()),
            cookie_values: opts.cookie_values.to_vec(),
            pacer: self.pacer.clone(),
            on_wait: self.on_wait.clone(),
            on_browser_try: None,
            on_words: None,
            fail_fast: self.fail_fast,
            if_free: self.if_free,
            egress_allow: self.egress_allow.clone(),
        };
        // Its wait for a turn ends with the job's token, like the download's.
        let live = empty_download_is_live(&printed.lines, || async {
            prober.probe_media_until(url, Duration::from_secs(15), opts.cancel.as_ref()).await.ok().map(|i| i.live)
        })
        .await;
        if live {
            return Err(DownloadError {
                code: ErrorCode::LiveStream,
                message: "the video is live or not yet started; yt-dlp skipped it".to_string(),
            }
            .into());
        }
        Err(anyhow!("yt-dlp reported success but produced no file in {output_dir:?}"))
    }
}

/// The videos yt-dlp sees on a page (`--flat-playlist -J`), in page order,
/// when it reads the page as several; empty for a single video or anything
/// else. Only http(s) entry URLs are kept, each once.
pub fn parse_page_videos(json: &str) -> Vec<String> {
    let Ok(v) = serde_json::from_str::<serde_json::Value>(json) else {
        return Vec::new();
    };
    if v.get("_type").and_then(|t| t.as_str()) != Some("playlist") {
        return Vec::new();
    }
    let mut out: Vec<String> = Vec::new();
    for e in v.get("entries").and_then(|e| e.as_array()).into_iter().flatten() {
        let Some(u) = e.get("url").or_else(|| e.get("webpage_url")).and_then(|u| u.as_str()) else {
            continue;
        };
        if !is_http_url(u) {
            continue;
        }
        let u = canonical_streamable(u).unwrap_or_else(|| u.to_string());
        if !out.contains(&u) {
            out.push(u);
        }
    }
    out
}

/// `https://streamable.com/ID` for the player forms (`/e/ID`, `/o/ID`,
/// `/s/ID`), the form the sniffer reports too, so one video found by both
/// is one job.
pub fn canonical_streamable(url: &str) -> Option<String> {
    let rest = url.split_once("://")?.1;
    let rest = rest.strip_prefix("www.").unwrap_or(rest);
    let path = rest.strip_prefix("streamable.com/")?;
    let mut parts = path.split(['/', '?', '#']).filter(|p| !p.is_empty());
    let first = parts.next()?;
    let id = if matches!(first, "e" | "o" | "s") { parts.next()? } else { first };
    id.chars().all(|c| c.is_ascii_alphanumeric()).then(|| format!("https://streamable.com/{id}"))
}

/// What a probe of a link found: the extractor and the video id.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Probed {
    pub extractor: String,
    pub id: String,
}

/// `--print "%(extractor)s %(id)s"` output: the first non-empty line.
pub fn parse_probe_line(stdout: &str) -> Option<Probed> {
    let line = stdout.lines().map(str::trim).find(|l| !l.is_empty())?;
    let (extractor, id) = line.split_once(' ')?;
    let id = id.trim();
    (!extractor.is_empty() && !id.is_empty() && id != "NA").then(|| Probed { extractor: extractor.to_string(), id: id.to_string() })
}

impl Downloader {
    /// Whether yt-dlp can still get the video at `url`, without downloading
    /// it (`--simulate`: the page is read and the formats are chosen). The
    /// self-check (plan P6.7) uses this. `Err` is the one-line reason.
    pub async fn probe(&self, url: &str, timeout: Duration) -> std::result::Result<Probed, String> {
        let args = self.probe_args(url);
        match self.capture(url, args, timeout, None).await {
            Ok(o) if o.success => parse_probe_line(&o.stdout).ok_or_else(|| "yt-dlp found no video".to_string()),
            Ok(o) if o.timed_out => Err(format!("yt-dlp did not answer within {} s", timeout.as_secs())),
            Ok(o) => Err(self.scrubbed(first_error_line(&o.stderr_tail))),
            Err(e) => Err(format!("could not run yt-dlp: {e:#}")),
        }
    }

    /// [`Self::probe`]'s arguments.
    fn probe_args(&self, url: &str) -> Vec<String> {
        let (url, item) = target(url);
        let mut args = hardening_args(self.ffmpeg.as_deref());
        args.extend(
            [
                "--simulate",
                "--no-playlist",
                "--playlist-items",
                item.as_str(),
                "--no-warnings",
                "--socket-timeout",
                "30",
                "--print",
                "%(extractor)s %(id)s",
            ]
            .iter()
            .map(|s| s.to_string()),
        );
        args.extend(js_runtime_args(self.deno.as_deref()));
        args.extend(cookie_args(self.cookie_jar.as_deref()));
        args.push(url.to_string());
        args
    }

    /// The videos on a news page, when yt-dlp reads it as several (see
    /// [`parse_page_videos`]), and whether yt-dlp said it has no extractor
    /// for the page at all. Any other failure is no videos: the download
    /// that follows reports it properly.
    pub async fn page_videos(&self, url: &str, timeout: Duration) -> PageScan {
        let scan = |as_browser: bool| self.capture(url, self.page_videos_args(url, as_browser), timeout, None);
        match plain_then_as_browser(url, None, self.can_ask_as_browser(None), || self.note_browser_try(), scan).await {
            Ok(o) if o.success => {
                let json = serde_json::from_str::<serde_json::Value>(&o.stdout).ok();
                let why = json.as_ref().and_then(|v| generic_why(v, url));
                PageScan {
                    videos: parse_page_videos(&o.stdout),
                    unsupported: false,
                    generic_only: why.is_some(),
                    hand_off_only: why == Some(GenericWhy::HandOff),
                    webpage_url: json.as_ref().and_then(|v| v.get("webpage_url")).and_then(|v| v.as_str()).map(str::to_string),
                    media_urls: json.as_ref().map(|v| parse_scan_media_urls(v, url)).unwrap_or_default(),
                    fetch_urls: json.as_ref().map(parse_scan_fetch_urls).unwrap_or_default(),
                }
            }
            Ok(o) if !o.timed_out => PageScan {
                videos: Vec::new(),
                unsupported: crate::errors::classify_download_error(&o.stderr_tail) == ErrorCode::UnsupportedUrl,
                ..Default::default()
            },
            _ => PageScan::default(),
        }
    }

    /// [`Self::page_videos`]'s arguments.
    fn page_videos_args(&self, url: &str, as_browser: bool) -> Vec<String> {
        let (url, _) = target(url);
        let mut args = hardening_args(self.ffmpeg.as_deref());
        if as_browser {
            args.extend(AS_BROWSER_ARGS.map(String::from));
        }
        args.extend(["--flat-playlist", "-J", "--no-warnings", "--socket-timeout", "30"].iter().map(|s| s.to_string()));
        args.extend(js_runtime_args(self.deno.as_deref()));
        args.extend(cookie_args(self.cookie_jar.as_deref()));
        args.push(url.to_string());
        args
    }
}

/// What yt-dlp says about the video at a link, without downloading it.
#[derive(Debug, Clone, PartialEq)]
pub struct PlatformInfo {
    pub duration_secs: Option<f64>,
    pub height: Option<u32>,
    pub live: bool,
}

/// `--print "%(duration)s|%(height)s|%(is_live)s|%(live_status)s"`: the first
/// non-empty line. A field yt-dlp does not know is `NA`.
pub fn parse_platform_line(stdout: &str) -> Option<PlatformInfo> {
    let line = stdout.lines().map(str::trim).find(|l| !l.is_empty())?;
    let f: Vec<&str> = line.split('|').map(str::trim).collect();
    if f.len() != 4 {
        return None;
    }
    Some(platform_fields([f[0], f[1], f[2], f[3]]))
}

/// The four trimmed fields `duration|height|is_live|live_status`, read the one
/// way both [`parse_platform_line`] and [`parse_facts_line`] read them.
fn platform_fields(f: [&str; 4]) -> PlatformInfo {
    fn known(s: &str) -> Option<&str> {
        (s != "NA" && !s.is_empty()).then_some(s)
    }
    PlatformInfo {
        duration_secs: known(f[0]).and_then(|s| s.parse::<f64>().ok()).filter(|d| d.is_finite()),
        height: known(f[1]).and_then(|s| s.parse::<f64>().ok()).filter(|h| *h >= 0.0).map(|h| h as u32),
        live: f[2] == "True" || matches!(f[3], "is_live" | "is_upcoming"),
    }
}

impl Downloader {
    /// Length, height and live flag of the video at `url` (a page or platform
    /// link), without downloading it. `Err` is the one-line reason.
    pub async fn probe_media(&self, url: &str, timeout: Duration) -> std::result::Result<PlatformInfo, String> {
        self.probe_media_until(url, timeout, None).await
    }

    /// [`Self::probe_media`], its wait for a turn and its run ended by `cancel`.
    async fn probe_media_until(
        &self,
        url: &str,
        timeout: Duration,
        cancel: Option<&CancellationToken>,
    ) -> std::result::Result<PlatformInfo, String> {
        let args = self.probe_media_args(url);
        match self.capture(url, args, timeout, cancel).await {
            Ok(o) if o.success => parse_platform_line(&o.stdout).ok_or_else(|| "yt-dlp found no video".to_string()),
            Ok(o) if o.timed_out => Err(format!("yt-dlp did not answer within {} s", timeout.as_secs())),
            Ok(o) => Err(self.scrubbed(first_error_line(&o.stderr_tail))),
            Err(e) => Err(format!("could not run yt-dlp: {e:#}")),
        }
    }

    /// [`Self::probe_media_until`]'s arguments.
    fn probe_media_args(&self, url: &str) -> Vec<String> {
        let (url, item) = target(url);
        let mut args = hardening_args(self.ffmpeg.as_deref());
        args.extend(
            [
                "--simulate",
                "--no-playlist",
                "--playlist-items",
                item.as_str(),
                "--no-warnings",
                "--socket-timeout",
                "15",
                "--print",
                "%(duration)s|%(height)s|%(is_live)s|%(live_status)s",
            ]
            .iter()
            .map(|s| s.to_string()),
        );
        args.extend(js_runtime_args(self.deno.as_deref()));
        args.extend(cookie_args(self.cookie_jar.as_deref()));
        args.push(url.to_string());
        args
    }
}

impl Downloader {
    /// What yt-dlp says about one of the sniffer's candidates, without downloading it (P3.15):
    /// live, gone (a dead-candidate code from its error), readable, or unknown. The sniffer's
    /// referer, user agent and cookies go along for a stream that is not a platform's, as in the
    /// download itself.
    pub async fn probe_candidate(
        &self,
        url: &str,
        referer: Option<&str>,
        user_agent: Option<&str>,
        cookie_header: Option<&str>,
        timeout: Duration,
    ) -> Probe {
        let args = self.probe_candidate_args(url, referer, user_agent, cookie_header);
        match self.capture(url, args, timeout, None).await {
            Ok(o) if o.success => Probe::from_length(parse_platform_line(&o.stdout)),
            Ok(o) if o.timed_out => Probe::Unknown,
            Ok(o) => {
                let code = classify_for_url(url, &o.stderr_tail);
                if is_dead_candidate(code) { Probe::Dead(code) } else { Probe::Unknown }
            }
            Err(_) => Probe::Unknown,
        }
    }

    /// [`Self::probe_candidate`]'s arguments.
    fn probe_candidate_args(&self, url: &str, referer: Option<&str>, user_agent: Option<&str>, cookie_header: Option<&str>) -> Vec<String> {
        let (url, item) = target(url);
        let mut args = hardening_args(self.ffmpeg.as_deref());
        args.extend(
            [
                "--simulate",
                "--no-playlist",
                "--playlist-items",
                item.as_str(),
                "--no-warnings",
                "--socket-timeout",
                "15",
                "--print",
                "%(duration)s|%(height)s|%(is_live)s|%(live_status)s",
            ]
            .iter()
            .map(|s| s.to_string()),
        );
        args.extend(js_runtime_args(self.deno.as_deref()));
        if !is_video_platform(url) {
            if let Some(r) = referer {
                args.push("--referer".into());
                args.push(r.to_string());
            }
            if let Some(ua) = user_agent {
                args.push("--user-agent".into());
                args.push(ua.to_string());
            }
            if let Some(c) = cookie_header {
                args.push("--add-header".into());
                args.push(format!("Cookie: {c}"));
            }
        }
        args.extend(cookie_args(self.cookie_jar.as_deref()));
        args.push(url.to_string());
        args
    }
}

/// The merged probe's `--print` (P18.23): the length probe's four fields, the
/// number of videos yt-dlp lists for the link (P18.29: an X post with several
/// is a playlist of them; one video is `NA`), then the post probe's extractor
/// and id. The id is last, so a `|` in it stays in it.
const FACTS_TEMPLATE: &str = "%(duration)s|%(height)s|%(is_live)s|%(live_status)s|%(playlist_count)s|%(extractor)s|%(id)s";

/// [`FACTS_TEMPLATE`] output: the first non-empty line, read as
/// [`parse_platform_line`] reads its four fields and [`parse_probe_line`] its
/// extractor and id, and the number of entries when yt-dlp gave one (1 or
/// more). Fewer than seven fields is nothing.
pub fn parse_facts_line(stdout: &str) -> (Option<PlatformInfo>, Option<Probed>, Option<u32>) {
    let Some(line) = stdout.lines().map(str::trim).find(|l| !l.is_empty()) else {
        return (None, None, None);
    };
    let f: Vec<&str> = line.splitn(7, '|').collect();
    if f.len() < 7 {
        return (None, None, None);
    }
    let platform = platform_fields([f[0].trim(), f[1].trim(), f[2].trim(), f[3].trim()]);
    let entries = f[4].trim().parse::<u32>().ok().filter(|n| *n >= 1);
    let (extractor, id) = (f[5].trim(), f[6].trim());
    let post = (!extractor.is_empty() && extractor != "NA" && !id.is_empty() && id != "NA")
        .then(|| Probed { extractor: extractor.to_string(), id: id.to_string() });
    (Some(platform), post, entries)
}

/// The sniffer's session for a probe of a stream that is not a platform's.
#[derive(Debug, Clone, Copy, Default)]
pub struct ProbeSession<'a> {
    pub referer: Option<&'a str>,
    pub user_agent: Option<&'a str>,
    pub cookie_header: Option<&'a str>,
}

/// Whether `url`'s path is a media file or a manifest itself, not a player's page.
pub fn is_direct_media(url: &str) -> bool {
    is_manifest(url) || path_ends(url, &[".mp4", ".m4v", ".mov", ".webm", ".mkv"])
}

/// Whether `url`'s path is one whole video file a page's player plays (P22.8).
pub(crate) fn is_plain_file(url: &str) -> bool {
    path_ends(url, &[".mp4", ".m4v", ".mov", ".webm"])
}

pub(crate) fn is_manifest(url: &str) -> bool {
    path_ends(url, &[".m3u8", ".mpd"])
}

fn path_ends(url: &str, endings: &[&str]) -> bool {
    let path = url.split(['?', '#']).next().unwrap_or("").to_ascii_lowercase();
    endings.iter().any(|e| path.ends_with(e))
}

/// ffprobe's arguments for the length of the media file at `url` (P22.3):
/// network protocols only, every connection through the egress proxy at
/// `proxy`, the sniffer's referer and user agent. Never its cookies: ffprobe
/// would send them to every host the address leads to; a file that needs them
/// has no known length. A line break in a value would start a header of its
/// own: such a value is left out.
fn remote_length_args(url: &str, proxy: &str, session: ProbeSession<'_>) -> Vec<String> {
    let demuxers = format!("{},hls,dash,aac,mp3,ac3,eac3,webvtt", crate::probe::SOURCE_DEMUXERS);
    let mut args: Vec<String> = [
        "-v", "error", "-show_entries", "format=duration", "-of", "default=noprint_wrappers=1:nokey=1",
        "-format_whitelist", demuxers.as_str(), "-protocol_whitelist", "http,https,httpproxy,tcp,tls,crypto,data",
        "-http_proxy", proxy,
    ]
    .iter()
    .map(|s| s.to_string())
    .collect();
    let safe = |v: Option<&str>| v.filter(|v| !v.contains(['\r', '\n'])).map(str::to_string);
    if let Some(r) = safe(session.referer) {
        args.extend(["-referer".to_string(), r]);
    }
    if let Some(ua) = safe(session.user_agent) {
        args.extend(["-user_agent".to_string(), ua]);
    }
    args.push(url.to_string());
    args
}

/// The length of the media file at `url`, read by `ffprobe` from its header
/// (P22.3): yt-dlp's generic extractor knows no length for a plain file.
/// Through an egress proxy of its own, as every yt-dlp run; without one it is
/// not asked. `None`: not known (a refusal, a live stream, no answer in time).
///
/// A plain file is asked once more after [`LENGTH_RETRY_AFTER`] (P22.8): one
/// whose index is at its end takes three connections, each with its own name
/// lookup, so among several asked together it is the likeliest to lose one.
pub async fn remote_length(ffprobe: &Path, url: &str, session: ProbeSession<'_>, allow: omni_core::net::CidrSet, timeout: Duration) -> Option<f64> {
    if !is_http_url(url) {
        return None;
    }
    let tries = if is_plain_file(url) { 2 } else { 1 };
    for n in 1..=tries {
        if n > 1 {
            tokio::time::sleep(LENGTH_RETRY_AFTER).await;
        }
        match ask_remote_length(ffprobe, url, session, allow.clone(), timeout).await {
            Ok(secs) => return Some(secs),
            Err(why) => info!("Length of {}: not known ({why}), try {n} of {tries}", omni_core::cookies::host_and_path(url)),
        }
    }
    None
}

/// The wait before a plain file's length is asked again.
const LENGTH_RETRY_AFTER: Duration = Duration::from_secs(1);

/// One ask of [`remote_length`]; the error is its class, never the tool's text
/// (that holds the whole address).
async fn ask_remote_length(
    ffprobe: &Path,
    url: &str,
    session: ProbeSession<'_>,
    allow: omni_core::net::CidrSet,
    timeout: Duration,
) -> std::result::Result<f64, &'static str> {
    let mut proxy = omni_core::egress_proxy::start_open(allow).await.map_err(|_| "no egress proxy")?;
    let args = remote_length_args(url, &proxy.url(), session);
    let opts = RunOpts::new(timeout).capture_stdout().without_env(omni_core::egress_proxy::BYPASS_ENV);
    let out = run(ffprobe, args, opts).await.map_err(|_| "ffprobe could not run")?;
    if out.timed_out {
        return Err("no answer in time");
    }
    let secs = out.stdout.lines().find_map(|l| l.trim().parse::<f64>().ok()).filter(|d| d.is_finite() && *d > 0.0);
    match secs {
        Some(secs) if out.success => Ok(secs),
        _ if proxy.refused.try_recv().is_ok() => Err("the egress rule refused it, or its name was not found in time"),
        _ => Err(length_failure(out.success, &out.stderr_tail)),
    }
}

/// The class of an ffprobe run that gave no length.
fn length_failure(success: bool, stderr: &str) -> &'static str {
    let t = stderr.to_ascii_lowercase();
    let has = |words: &[&str]| words.iter().any(|w| t.contains(w));
    if has(&["401 unauthorized", "403 forbidden", "429 too many"]) {
        "the server refused it"
    } else if has(&["404 not found", "410 gone"]) {
        "not there"
    } else if has(&["5xx", "server error"]) {
        "server error"
    } else if has(&["connection", "timed out", "i/o error", "end of file", "tls", "-10054", "error number"]) {
        "the connection failed"
    } else if has(&["invalid data", "moov atom"]) {
        "not a readable media file"
    } else if success {
        "it states no length"
    } else {
        "ffprobe failed"
    }
}

/// What one merged probe said (P18.23): only what [`has_video`], [`candidate`]
/// and [`length`] read. No stderr text is kept.
#[derive(Debug, Clone, PartialEq)]
pub struct ProbeAnswer {
    /// `false`: yt-dlp could not be run at all.
    pub ran: bool,
    pub success: bool,
    pub timed_out: bool,
    pub cancelled: bool,
    pub platform: Option<PlatformInfo>,
    pub post: Option<Probed>,
    /// How many entries yt-dlp lists for the link, when it said (P18.29).
    pub entries: Option<u32>,
    /// yt-dlp printed a line on stdout (P21.5): with `--print` and no match filter it prints
    /// one for every video it extracted, so a success with none extracted nothing.
    pub printed: bool,
    /// The whole stderr tail, classified.
    pub code_tail: ErrorCode,
    /// The first error line (scrubbed of the jar's values), classified.
    pub code_first_line: ErrorCode,
}

impl ProbeAnswer {
    /// The answer when yt-dlp could not be run.
    pub fn not_run() -> Self {
        ProbeAnswer {
            ran: false,
            success: false,
            timed_out: false,
            cancelled: false,
            platform: None,
            post: None,
            entries: None,
            printed: false,
            code_tail: ErrorCode::PipelineFailed,
            code_first_line: ErrorCode::PipelineFailed,
        }
    }
}

/// Whether the post has a video, as [`Downloader::probe`] read for the engine's
/// `post_has_video`: `Some(false)` only on "no video in this post", or on a run
/// that succeeded and printed nothing: the extractor returned nothing (a
/// Telegram photo post, P21.5).
pub fn has_video(a: &ProbeAnswer) -> Option<bool> {
    if a.success {
        if a.post.is_some() {
            Some(true)
        } else if a.ran && !a.timed_out && !a.cancelled && !a.printed {
            Some(false)
        } else {
            None
        }
    } else if a.ran && !a.timed_out && a.code_first_line == ErrorCode::NoStreamFound {
        Some(false)
    } else {
        None
    }
}

/// The candidate's state, as [`Downloader::probe_candidate`] reads it.
pub fn candidate(a: &ProbeAnswer) -> Probe {
    if a.success {
        Probe::from_length(a.platform.clone())
    } else if !a.ran || a.timed_out {
        Probe::Unknown
    } else if is_dead_candidate(a.code_tail) {
        Probe::Dead(a.code_tail)
    } else {
        Probe::Unknown
    }
}

/// Length and live flag, as [`Downloader::probe_media`] gives them.
pub fn length(a: &ProbeAnswer) -> Option<PlatformInfo> {
    if a.success {
        a.platform.clone()
    } else {
        None
    }
}

/// How many videos an X post holds (P18.29), as the merged probe read it: the
/// entries yt-dlp's twitter extractor lists (videos only, photos are not
/// entries), 1 when it gave no number or another extractor answered (a real
/// playlist is never counted). `Err`: the probe could not tell.
pub fn post_count(a: &ProbeAnswer) -> Result<u32, ErrorCode> {
    if a.success {
        let twitter = a.post.as_ref().is_some_and(|p| p.extractor.eq_ignore_ascii_case("twitter"));
        Ok(if twitter { a.entries.unwrap_or(1) } else { 1 })
    } else if !a.ran {
        Err(ErrorCode::PipelineFailed)
    } else {
        Err(a.code_tail)
    }
}

/// Whether the same probe a few seconds later would say the same: a success, or
/// a failure that is the link's own. A rate limit (and a cool-down), a network
/// failure, a 403, a timeout, a cancelled run and a run that never started are
/// asked again.
pub fn cacheable(a: &ProbeAnswer) -> bool {
    a.success
        || (a.ran
            && !a.timed_out
            && !a.cancelled
            && matches!(
                a.code_tail,
                ErrorCode::LoginRequired
                    | ErrorCode::PrivateOrRemoved
                    | ErrorCode::PageNotFound
                    | ErrorCode::UnsupportedUrl
                    | ErrorCode::NoStreamFound
                    | ErrorCode::GeoBlocked
            ))
}

/// Which items of an Instagram post are videos (P25.2).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AlbumVideos {
    /// The places of its videos, 1 first; empty for photos only.
    pub positions: Vec<u32>,
    /// How many photos and videos it holds.
    pub items: u32,
}

/// The album probe's `--print`: one line per item of the post, its last field `F`
/// for an item with a format to download, else `-`.
const ALBUM_TEMPLATE: &str = "%(playlist_index)s|%(vcodec)s|%(format_id&F|-)s";

/// [`ALBUM_TEMPLATE`] output. A video has a format whose codec is not `none`
/// (sound only); a codec yt-dlp does not know is `NA`, as a photo's is, which has
/// no format. A post that is one video or one photo is a single line whose place
/// is `NA`. `None` (not known) when any line cannot be read, or the places do not
/// rise.
pub fn parse_album_lines(stdout: &str) -> Option<AlbumVideos> {
    let lines: Vec<&str> = stdout.lines().map(str::trim).filter(|l| !l.is_empty()).collect();
    let mut album = AlbumVideos { positions: Vec::new(), items: 0 };
    let mut last = 0;
    for line in &lines {
        let fields: Vec<&str> = line.split('|').map(str::trim).collect();
        let [place, codec, format] = fields[..] else { return None };
        let place = if place == "NA" && lines.len() == 1 { 1 } else { place.parse::<u32>().ok()? };
        if place <= last || place > omni_core::urlnorm::MAX_ALBUM_ITEMS || codec.is_empty() || !matches!(format, "F" | "-") {
            return None;
        }
        last = place;
        album.items += 1;
        if format == "F" && codec != "none" {
            album.positions.push(place);
        }
    }
    (album.items > 0).then_some(album)
}

/// The merged probes of one extraction attempt (P18.23), so a link is asked of
/// yt-dlp once however many of the attempt's steps want to know about it. One
/// per attempt, made with [`ProbeCache::new`] and dropped with it: never shared
/// across attempts or jobs, never persisted.
pub struct ProbeCache {
    answers: std::sync::Mutex<std::collections::HashMap<(String, bool), ProbeAnswer>>,
    /// The album probe's answers (P25.2), by post: another question than the merged probe's.
    albums: std::sync::Mutex<std::collections::HashMap<String, AlbumVideos>>,
}

impl Default for ProbeCache {
    fn default() -> Self {
        Self::new()
    }
}

impl ProbeCache {
    pub fn new() -> Self {
        ProbeCache { answers: Default::default(), albums: Default::default() }
    }

    /// The album kept for `post`, else `run`'s, kept when it is known.
    pub async fn album<F, Fut>(&self, post: &str, run: F) -> Result<AlbumVideos, ErrorCode>
    where
        F: FnOnce() -> Fut,
        Fut: std::future::Future<Output = Result<AlbumVideos, ErrorCode>>,
    {
        if let Some(hit) = self.albums.lock().unwrap_or_else(|p| p.into_inner()).get(post) {
            return Ok(hit.clone());
        }
        let album = run().await?;
        self.albums.lock().unwrap_or_else(|p| p.into_inner()).insert(post.to_string(), album.clone());
        Ok(album)
    }

    /// The key of `url` asked with or without the sniffer's session: the session
    /// counts only where [`Downloader::probe_facts`] sends it (not a platform's link).
    pub fn key(url: &str, session: bool) -> (String, bool) {
        (omni_core::urlnorm::normalize(url), session && !is_video_platform(url))
    }

    /// The answer kept for `key`, else `run`'s, kept when [`cacheable`]. Kept
    /// only after `run` ends, so an ask dropped half way keeps nothing.
    pub async fn answer<F, Fut>(&self, key: (String, bool), run: F) -> ProbeAnswer
    where
        F: FnOnce() -> Fut,
        Fut: std::future::Future<Output = ProbeAnswer>,
    {
        if let Some(hit) = self.answers.lock().unwrap_or_else(|p| p.into_inner()).get(&key) {
            return hit.clone();
        }
        let answer = run().await;
        if cacheable(&answer) {
            self.answers.lock().unwrap_or_else(|p| p.into_inner()).insert(key, answer.clone());
        }
        answer
    }
}

impl Downloader {
    /// The merged probe (P18.23): what [`Self::probe`], [`Self::probe_media`] and
    /// [`Self::probe_candidate`] each ask, in one run. `session` goes along for a
    /// link that is not a platform's, as in [`Self::probe_candidate`].
    pub async fn probe_facts(
        &self,
        url: &str,
        session: Option<ProbeSession<'_>>,
        socket_timeout_secs: u32,
        timeout: Duration,
    ) -> ProbeAnswer {
        let args = self.probe_facts_args(url, session, socket_timeout_secs);
        match self.capture(url, args, timeout, None).await {
            Ok(o) => self.facts_answer(url, &o),
            Err(_) => ProbeAnswer::not_run(),
        }
    }

    /// What a merged probe of `url` said, read once for every caller.
    fn facts_answer(&self, url: &str, o: &RunOutcome) -> ProbeAnswer {
        let (platform, post, entries) = if o.success { parse_facts_line(&o.stdout) } else { (None, None, None) };
        ProbeAnswer {
            ran: true,
            success: o.success,
            timed_out: o.timed_out,
            cancelled: o.cancelled,
            platform,
            post,
            entries,
            printed: o.stdout.lines().any(|l| !l.trim().is_empty()),
            code_tail: classify_for_url(url, &o.stderr_tail),
            code_first_line: classify_for_url(url, &self.scrubbed(first_error_line(&o.stderr_tail))),
        }
    }

    /// [`Self::probe_facts`]'s arguments.
    fn probe_facts_args(&self, url: &str, session: Option<ProbeSession<'_>>, socket_timeout_secs: u32) -> Vec<String> {
        let (url, item) = target(url);
        let mut args = hardening_args(self.ffmpeg.as_deref());
        args.extend(
            ["--simulate", "--no-playlist", "--playlist-items", item.as_str(), "--no-warnings", "--socket-timeout"]
                .iter()
                .map(|s| s.to_string()),
        );
        args.push(socket_timeout_secs.to_string());
        args.push("--print".into());
        args.push(FACTS_TEMPLATE.into());
        args.extend(js_runtime_args(self.deno.as_deref()));
        if let Some(s) = session.filter(|_| !is_video_platform(url)) {
            if let Some(r) = s.referer {
                args.push("--referer".into());
                args.push(r.to_string());
            }
            if let Some(ua) = s.user_agent {
                args.push("--user-agent".into());
                args.push(ua.to_string());
            }
            if let Some(c) = s.cookie_header {
                args.push("--add-header".into());
                args.push(format!("Cookie: {c}"));
            }
        }
        args.extend(cookie_args(self.cookie_jar.as_deref()));
        args.push(url.to_string());
        args
    }
}

impl Downloader {
    /// Which items of the Instagram post at `url` are videos (P25.2), without
    /// downloading any. `Err`: not known, and why.
    pub async fn album_videos(&self, url: &str, timeout: Duration) -> Result<AlbumVideos, ErrorCode> {
        match self.capture(url, self.album_videos_args(url), timeout, None).await {
            Ok(o) if o.success => parse_album_lines(&o.stdout).ok_or(ErrorCode::PipelineFailed),
            Ok(o) if o.timed_out => Err(ErrorCode::ExtractTimeout),
            Ok(o) => Err(classify_for_url(url, &o.stderr_tail)),
            Err(_) => Err(ErrorCode::PipelineFailed),
        }
    }

    /// [`Self::album_videos`]'s arguments. A photo is an item without formats,
    /// which must not end the run. No `--no-playlist`: the whole album is asked for.
    fn album_videos_args(&self, url: &str) -> Vec<String> {
        let (url, _) = target(url);
        let mut args = hardening_args(self.ffmpeg.as_deref());
        args.extend(["--simulate", "--ignore-no-formats-error", "--no-warnings", "--playlist-items"].map(String::from));
        args.push(format!("1:{}", omni_core::urlnorm::MAX_ALBUM_ITEMS));
        args.extend(["--socket-timeout", "15", "--print", ALBUM_TEMPLATE].map(String::from));
        args.extend(js_runtime_args(self.deno.as_deref()));
        args.extend(cookie_args(self.cookie_jar.as_deref()));
        args.push(url.to_string());
        args
    }
}

/// [`Downloader::probe_info`]'s two printed lines. The words are JSON, so no
/// line break or `|` of a caption can pass for the first line.
const INFO_LINE: &str = "%(extractor)s|%(duration)s|%(formats.:.format_id)j|%(title)s";
const INFO_WORDS: &str = "%(.{uploader,description})j";

/// What yt-dlp says about a link, for the admin's Test URL (P10.15b) and for
/// the name of a post's video (P23.2).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct LinkInfo {
    pub extractor: String,
    pub title: Option<String>,
    pub duration_secs: Option<f64>,
    pub formats: usize,
    /// The post's own text, at most 2000 characters. Never logged.
    pub description: Option<String>,
    /// The account or channel.
    pub uploader: Option<String>,
}

/// The text under `key`, at most `max` characters; `None` when empty.
fn said_in(words: &serde_json::Value, key: &str, max: usize) -> Option<String> {
    let text: String = words.get(key)?.as_str()?.trim().chars().take(max).collect();
    Some(text).filter(|t| !t.is_empty())
}

/// [`INFO_LINE`], then [`INFO_WORDS`] on a line of its own: the first
/// non-empty line, whose title is last so a `|` in it stays in it, and the last
/// JSON object. That one missing or unreadable is no description, not an error.
pub fn parse_info_line(stdout: &str) -> Option<LinkInfo> {
    let line = stdout.lines().map(str::trim).find(|l| !l.is_empty())?;
    let f: Vec<&str> = line.splitn(4, '|').collect();
    if f.len() != 4 || f[0].is_empty() || f[0] == "NA" {
        return None;
    }
    let known = |s: &str| (s != "NA" && !s.is_empty()).then(|| s.to_string());
    let words: Option<serde_json::Value> =
        stdout.lines().rev().map(str::trim).find(|l| l.starts_with('{')).and_then(|l| serde_json::from_str(l).ok());
    let said = |key: &str, max: usize| said_in(words.as_ref()?, key, max);
    Some(LinkInfo {
        extractor: f[0].to_string(),
        title: known(f[3].trim()).map(|t| t.chars().take(200).collect()),
        duration_secs: known(f[1].trim()).and_then(|s| s.parse::<f64>().ok()).filter(|d| d.is_finite() && *d >= 0.0),
        formats: serde_json::from_str::<Vec<serde_json::Value>>(f[2].trim()).map(|v| v.len()).unwrap_or(0),
        description: said("description", 2000),
        uploader: said("uploader", 200),
    })
}

impl Downloader {
    /// Extractor, title, length and number of formats of the video at `url`, without
    /// downloading it (`--simulate`). `Err` is the one-line reason.
    pub async fn probe_info(&self, url: &str, timeout: Duration) -> std::result::Result<LinkInfo, String> {
        let args = self.probe_info_args(url);
        match self.capture(url, args, timeout, None).await {
            Ok(o) if o.success => parse_info_line(&o.stdout).ok_or_else(|| "yt-dlp found no video".to_string()),
            Ok(o) if o.timed_out => Err(format!("yt-dlp did not answer within {} s", timeout.as_secs())),
            Ok(o) => Err(self.scrubbed(first_error_line(&o.stderr_tail))),
            Err(e) => Err(format!("could not run yt-dlp: {e:#}")),
        }
    }

    /// [`Self::probe_info`]'s arguments.
    fn probe_info_args(&self, url: &str) -> Vec<String> {
        let (url, item) = target(url);
        let mut args = hardening_args(self.ffmpeg.as_deref());
        args.extend(
            [
                "--simulate",
                "--no-playlist",
                "--playlist-items",
                item.as_str(),
                "--no-warnings",
                "--socket-timeout",
                "15",
                "--print",
                INFO_LINE,
                "--print",
                INFO_WORDS,
            ]
            .iter()
            .map(|s| s.to_string()),
        );
        args.extend(js_runtime_args(self.deno.as_deref()));
        args.extend(cookie_args(self.cookie_jar.as_deref()));
        args.push(url.to_string());
        args
    }
}

/// What `--flat-playlist -J` made of a page.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PageScan {
    /// The page's videos when it holds several, in page order.
    pub videos: Vec<String>,
    /// yt-dlp has no extractor for the page ("Unsupported URL"): a download
    /// attempt would only read the page again to say the same, so the
    /// caller can go straight to the sniffer.
    pub unsupported: bool,
    /// yt-dlp reaches the page's video only through its generic page scan (P3.15):
    /// see [`generic_only`]. Never set with `unsupported`, or when the scan failed.
    pub generic_only: bool,
    /// `generic_only` fired only because the scan's `webpage_url` is on another site (a
    /// hand-off to an embed's extractor), not because the generic or html5 extractor
    /// answered. A redirect to a post looks the same, so the caller checks where the page
    /// really is ([`first_attempt_resolved`]).
    pub hand_off_only: bool,
    /// The scan's own `webpage_url`.
    pub webpage_url: Option<String>,
    /// The address(es) of the one video the scan read, when it is not a playlist (P3.16):
    /// its media `url`, its formats' and the scan's `webpage_url` when that is another address
    /// than the page. What yt-dlp's own pick would download, for the site-wide check.
    pub media_urls: Vec<String>,
    /// Every address the single video's result could make yt-dlp fetch ([`parse_scan_fetch_urls`]),
    /// uncapped: what the egress screen judges before yt-dlp reads the page (P2.12).
    pub fetch_urls: Vec<String>,
}

/// At most this many format addresses of a single-video scan are kept.
const MAX_SCAN_MEDIA_URLS: usize = 8;

/// The addresses a single-video `-J` result names (see [`PageScan::media_urls`]); empty for a
/// playlist, whose entries are the page's videos.
pub fn parse_scan_media_urls(scan: &serde_json::Value, page_url: &str) -> Vec<String> {
    if scan.get("_type").and_then(|t| t.as_str()) == Some("playlist") {
        return Vec::new();
    }
    let mut out: Vec<String> = Vec::new();
    // The scan's `webpage_url` first and outside the cap: for a hand-off it is the form the browser
    // records (a `watch?v=` address), and a long format list must not crowd it out.
    if let Some(w) = scan.get("webpage_url").and_then(|u| u.as_str()) {
        if is_http_url(w) && omni_core::urlnorm::normalize(w) != omni_core::urlnorm::normalize(page_url) {
            out.push(w.to_string());
        }
    }
    let reserved = out.len();
    let mut add = |u: &str| {
        if is_http_url(u) && out.len() < reserved + MAX_SCAN_MEDIA_URLS && !out.iter().any(|o| o == u) {
            out.push(u.to_string());
        }
    };
    if let Some(u) = scan.get("url").and_then(|u| u.as_str()) {
        add(u);
    }
    for f in scan.get("formats").and_then(|f| f.as_array()).into_iter().flatten() {
        if let Some(u) = f.get("url").and_then(|u| u.as_str()) {
            add(u);
        }
    }
    out
}

/// An http(s) address, however its scheme is written (`HTTP://` too: yt-dlp reads it alike).
pub fn is_http_url(u: &str) -> bool {
    let has = |p: &str| u.get(..p.len()).is_some_and(|h| h.eq_ignore_ascii_case(p));
    has("http://") || has("https://")
}

/// Every address a single-video `-J` result could make yt-dlp fetch, for the egress screen (P2.12):
/// the scan's `webpage_url` (a hand-off), its `url`, `manifest_url` and `fragment_base_url`, and
/// the same of every format and requested format. Uncapped, unlike [`parse_scan_media_urls`]:
/// yt-dlp's pick is often the last format. Another protocol (`rtmp://host/…`) is given as
/// `http://host/…` so its host is judged; a value with no scheme (a relative fragment path) is
/// not an address. Empty for a playlist, whose entries are the page's videos.
pub fn parse_scan_fetch_urls(scan: &serde_json::Value) -> Vec<String> {
    if scan.get("_type").and_then(|t| t.as_str()) == Some("playlist") {
        return Vec::new();
    }
    let mut out: Vec<String> = Vec::new();
    let mut add = |v: &serde_json::Value| {
        for key in ["url", "manifest_url", "fragment_base_url"] {
            let Some(u) = v.get(key).and_then(|u| u.as_str()).map(str::trim) else {
                continue;
            };
            let u = match u.find("://") {
                _ if is_http_url(u) => u.to_string(),
                Some(i) if i > 0 && u[..i].chars().all(|c| c.is_ascii_alphanumeric() || "+-.".contains(c)) => format!("http://{}", &u[i + 3..]),
                _ => continue,
            };
            if !out.contains(&u) {
                out.push(u);
            }
        }
    };
    add(scan);
    for list in ["formats", "requested_formats"] {
        for f in scan.get(list).and_then(|f| f.as_array()).into_iter().flatten() {
            add(f);
        }
    }
    if let Some(w) = scan.get("webpage_url").and_then(|u| u.as_str()) {
        if is_http_url(w) && !out.iter().any(|o| o == w) {
            out.push(w.to_string());
        }
    }
    out
}

/// Why [`generic_why`] says a page is read only generically.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GenericWhy {
    /// The generic or html5 extractor answered (or a `webpage_url` no dedicated extractor of an
    /// http page would report).
    Extractor,
    /// `webpage_url` is on another registrable domain than the page's.
    HandOff,
}

/// Whether a `--flat-playlist -J` result of `page_url` came from yt-dlp's generic
/// scan rather than an extractor for the page's own site: the generic or html5
/// extractor itself (a site-wide promo `<video>` is taken before the article's
/// player), or a hand-off from it to another site's extractor (the first YouTube
/// embed of the page, with no idea where on the page it sat). A dedicated
/// extractor on the page's own registrable domain is not.
pub fn generic_only(scan: &serde_json::Value, page_url: &str) -> bool {
    generic_why(scan, page_url).is_some()
}

/// Whether a failed download or probe says the candidate itself is gone, so another of the
/// page's videos may be the right one (P3.15). Retryable codes, a login or geo wall and a live
/// stream say nothing about the page's other videos.
pub fn is_dead_candidate(code: ErrorCode) -> bool {
    matches!(code, ErrorCode::PageNotFound | ErrorCode::PrivateOrRemoved | ErrorCode::UnsupportedUrl | ErrorCode::NoStreamFound)
}

/// Whether the browser's final page address is a video platform's (a meta refresh or script
/// redirect to a post): the browser's choice is not taken then, yt-dlp follows it (P3.15).
pub fn landed_on_platform(final_url: Option<&str>) -> bool {
    final_url.is_some_and(is_video_platform)
}

/// Whether the scan shows the page address is itself a media file or stream (a direct
/// `.mp4` or `.m3u8`): yt-dlp's generic extractor reads it as a video of its own, and the
/// browser has no page to choose from.
fn direct_media(scan: &serde_json::Value, page_url: &str) -> bool {
    if scan.get("direct").and_then(|v| v.as_bool()) == Some(true) {
        return true;
    }
    if scan.get("webpage_url").and_then(|v| v.as_str()) != Some(page_url) {
        return false;
    }
    let path = page_url.split(['?', '#']).next().unwrap_or("").to_ascii_lowercase();
    [".m3u8", ".mpd", ".mp4", ".m4v", ".mov", ".webm", ".ts", ".mkv"].iter().any(|e| path.ends_with(e))
}

/// [`generic_only`], with the reason it fired. A direct media address is never generic only.
/// Known limit: a dedicated extractor that itself delegates to another domain's extractor
/// (its `webpage_url` off the page's site) reads as a hand-off; the redirect check in
/// [`first_attempt_resolved`] is the only guard.
pub fn generic_why(scan: &serde_json::Value, page_url: &str) -> Option<GenericWhy> {
    if direct_media(scan, page_url) {
        return None;
    }
    let named = |key: &str, names: &[&str]| {
        scan.get(key).and_then(|v| v.as_str()).is_some_and(|s| names.iter().any(|n| s.eq_ignore_ascii_case(n)))
    };
    if named("extractor_key", &["generic", "html5mediaembed"]) || named("extractor", &["generic", "html5"]) {
        return Some(GenericWhy::Extractor);
    }
    let landed = scan.get("webpage_url").and_then(|v| v.as_str())?;
    // A dedicated extractor called on an http page never reports a webpage_url that is not
    // http(s) (an id such as `kaltura:...`): that came from a hand-off.
    if !(landed.starts_with("http://") || landed.starts_with("https://")) {
        return Some(GenericWhy::Extractor);
    }
    match (omni_core::urlnorm::registrable_domain(page_url), omni_core::urlnorm::registrable_domain(landed)) {
        (Some(page), Some(landed)) if page != landed => Some(GenericWhy::HandOff),
        _ => None,
    }
}

/// Who takes a web page's first attempt (P3.15).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FirstAttempt {
    /// yt-dlp downloads the page (or its page-scan pick), as before.
    YtDlp,
    /// yt-dlp has no extractor for the page: straight to the browser.
    SnifferOnly,
    /// yt-dlp reads the page only generically: the browser chooses the video,
    /// and yt-dlp's own pick is the fallback when it finds none.
    SnifferFirst,
}

/// [`first_attempt`], for a hand-off that only the cross-domain rule flagged: a shortener or
/// redirect to a platform post (bit.ly to a YouTube watch page) looks the same as a news
/// page's embed, and yt-dlp downloads the post itself, so `final_url` (where `page_url` really
/// ends up after redirects) decides. A final address that is a video platform or on the scan's
/// own `webpage_url` domain is a redirect to the post: yt-dlp. No answer: yt-dlp. A page that
/// stays on another, non-platform site: the browser.
pub async fn first_attempt_resolved<F, Fut>(
    site_api_hit: bool,
    is_platform: bool,
    is_sibling: bool,
    scan: &PageScan,
    page_url: &str,
    final_url: F,
) -> FirstAttempt
where
    F: FnOnce(String) -> Fut,
    Fut: std::future::Future<Output = Option<String>>,
{
    let first = first_attempt(site_api_hit, is_platform, is_sibling, scan);
    if first != FirstAttempt::SnifferFirst || !scan.hand_off_only {
        return first;
    }
    let Some(landed) = final_url(page_url.to_string()).await else {
        return FirstAttempt::YtDlp;
    };
    if is_video_platform(&landed) {
        return FirstAttempt::YtDlp;
    }
    let same_as_scan = match (
        omni_core::urlnorm::registrable_domain(&landed),
        scan.webpage_url.as_deref().and_then(omni_core::urlnorm::registrable_domain),
    ) {
        (Some(a), Some(b)) => a == b,
        _ => false,
    };
    if same_as_scan {
        FirstAttempt::YtDlp
    } else {
        FirstAttempt::SnifferFirst
    }
}

/// The first attempt for a page. A link the site's API named, a video platform's own, or an
/// article sibling's (its parent already chose the address) never goes to the sniffer first;
/// otherwise the page scan decides.
pub fn first_attempt(site_api_hit: bool, is_platform: bool, is_sibling: bool, scan: &PageScan) -> FirstAttempt {
    if site_api_hit || is_platform {
        FirstAttempt::YtDlp
    } else if scan.unsupported {
        FirstAttempt::SnifferOnly
    } else if scan.generic_only && !is_sibling {
        FirstAttempt::SnifferFirst
    } else {
        FirstAttempt::YtDlp
    }
}

/// `downloaded total speed eta`, with `NA` for values yt-dlp does not know yet.
fn parse_progress(rest: &str) -> Option<DownloadProgress> {
    let f: Vec<&str> = rest.split_whitespace().collect();
    if f.len() < 4 {
        return None;
    }
    let downloaded: f64 = f[0].parse().ok()?;
    let total: f64 = f[1].parse().unwrap_or(0.0);
    let percent = if total > 0.0 {
        ((downloaded / total) * 100.0).clamp(0.0, 100.0)
    } else {
        0.0
    };
    let speed = match f[2].parse::<f64>() {
        Ok(bps) if bps > 0.0 => format!("{:.1} MB/s", bps / 1_048_576.0),
        _ => "--".to_string(),
    };
    let eta = match f[3].parse::<f64>() {
        Ok(s) if s > 0.0 => format!("{:02}:{:02}", (s as u64) / 60, (s as u64) % 60),
        _ => "--:--".to_string(),
    };
    Some(DownloadProgress {
        percent,
        speed,
        eta,
    })
}

/// The last printed line that names a file inside `output_dir`. A path that
/// resolves elsewhere is refused: it is not this run's download.
fn printed_path_in_dir(lines: &[String], output_dir: &Path) -> Option<PathBuf> {
    let root = output_dir.canonicalize();
    lines.iter().rev().find_map(|line| {
        let p = PathBuf::from(line);
        if !p.is_file() {
            return None;
        }
        let inside = match (p.canonicalize(), &root) {
            (Ok(real), Ok(root)) => real.starts_with(root),
            _ => lexically_directly_inside(&p, output_dir),
        };
        inside.then_some(p)
    })
}

/// Fallback when a path cannot be canonicalised: absolute, and its parent is
/// exactly `output_dir`.
fn lexically_directly_inside(p: &Path, output_dir: &Path) -> bool {
    p.is_absolute() && p.parent() == Some(output_dir)
}

/// How long a leftover source that another program has open is waited for (P25.4).
const STALE_IN_USE_WAIT: Duration = Duration::from_secs(5);

/// Windows' ERROR_SHARING_VIOLATION: another program has the file open.
fn in_use(e: &std::io::Error) -> bool {
    e.raw_os_error() == Some(32)
}

/// The code of a leftover source that could not be cleared: one in use, by
/// another run of the same job that has not ended yet, is free a little later.
fn stale_source_code(e: &std::io::Error) -> ErrorCode {
    if in_use(e) {
        ErrorCode::Network
    } else {
        ErrorCode::PipelineFailed
    }
}

/// Remove every `source.*` file left in `dir` by an earlier owner of the job,
/// so the fallback scan can only ever see this run's output. A file that
/// cannot be removed is an error: running on with it present is the bug.
async fn clear_stale_sources(dir: &Path) -> std::io::Result<()> {
    let mut entries = tokio::fs::read_dir(dir).await?;
    while let Some(entry) = entries.next_entry().await? {
        if !entry.file_name().to_string_lossy().to_lowercase().starts_with("source.") {
            continue;
        }
        if entry.metadata().await?.is_file() {
            tokio::fs::remove_file(entry.path()).await?;
        }
    }
    Ok(())
}

/// [`clear_stale_sources`], waiting up to [`STALE_IN_USE_WAIT`] for a file that is in use.
async fn clear_stale_sources_when_free(dir: &Path) -> std::io::Result<()> {
    let deadline = tokio::time::Instant::now() + STALE_IN_USE_WAIT;
    loop {
        match clear_stale_sources(dir).await {
            Err(e) if in_use(&e) && tokio::time::Instant::now() < deadline => {
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
            done => return done,
        }
    }
}

/// The largest complete `source.*` file in the job's workspace.
///
/// Only used when yt-dlp printed no path, after [`clear_stale_sources`] ran
/// before the spawn. `.part*` and `.ytdl` are in-progress artefacts; picking
/// one would hand a truncated file to the transcoder. No mtime test: yt-dlp may
/// stamp a fresh file with the server's date.
pub(crate) async fn find_downloaded_file(dir: &Path) -> Option<PathBuf> {
    let mut best: Option<(u64, PathBuf)> = None;
    let mut entries = tokio::fs::read_dir(dir).await.ok()?;
    while let Ok(Some(entry)) = entries.next_entry().await {
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().to_lowercase();
        if !name.starts_with("source.")
            || name.contains(".part")
            || name.ends_with(".ytdl")
            || name.ends_with(".tmp")
            || name.ends_with(".temp")
        {
            continue;
        }
        let Ok(meta) = entry.metadata().await else {
            continue;
        };
        if !meta.is_file() {
            continue;
        }
        if best.as_ref().is_none_or(|(size, _)| meta.len() > *size) {
            best = Some((meta.len(), path));
        }
    }
    best.map(|(_, p)| p)
}

/// The first `ERROR:` line, which is the one worth showing an operator.
pub(crate) fn first_error_line(stderr: &str) -> String {
    stderr
        .lines()
        .find(|l| l.trim_start().to_uppercase().starts_with("ERROR"))
        .or_else(|| stderr.lines().rev().find(|l| !l.trim().is_empty()))
        .unwrap_or("yt-dlp failed with no diagnostic output")
        .trim()
        .chars()
        .take(500)
        .collect()
}

/// A line one of ffmpeg's components wrote (`[http @ 000001b8507f6610] ...`).
/// yt-dlp's own bracketed words (`[download] ...`) hold no ` @ `.
fn is_ffmpeg_component_line(line: &str) -> bool {
    line.trim_start().strip_prefix('[').and_then(|l| l.split_once(']')).is_some_and(|(name, _)| name.contains(" @ "))
}

/// Whether ffmpeg, downloading for yt-dlp, went on without a segment or with a
/// part of one (P25.9). It exits 0 then, and two lost in a row do not even show
/// as a gap in the file's times.
fn lost_a_segment(stderr: &str) -> bool {
    stderr
        .lines()
        .filter(|l| is_ffmpeg_component_line(l))
        .any(|l| l.contains("failed too many times, skipping") || l.contains("Stream ends prematurely"))
}

/// `stderr` without ffmpeg's lines. They can hold full addresses and must
/// never reach a log, an event or an error message (P25.9).
fn without_ffmpeg_lines(stderr: &str) -> String {
    let ffmpegs = |l: &str| {
        let l = l.trim();
        is_ffmpeg_component_line(l) || ["Error opening input", "Error opening output", "Last message repeated"].iter().any(|p| l.starts_with(p))
    };
    stderr.split_inclusive('\n').filter(|l| !ffmpegs(l)).collect()
}

/// What yt-dlp itself said on stderr, and no more of it than any other run
/// keeps: the text a failed download was always judged by.
fn yt_dlp_words(stderr: &str) -> String {
    let mut words = without_ffmpeg_lines(stderr);
    let mut cut = words.len().saturating_sub(omni_core::process::DEFAULT_STDERR_TAIL_BYTES);
    while !words.is_char_boundary(cut) {
        cut += 1;
    }
    words.drain(..cut);
    words
}

/// What a timed-out download says (P17.14): whether it stalled (`idle`) or
/// ran past its wall clock (`wall`), then yt-dlp's last word, if any.
fn timeout_message(stalled: bool, idle: Duration, wall: Duration, stderr: &str) -> String {
    let mut text = if stalled {
        format!("yt-dlp received nothing for {} min and was stopped", idle.as_secs() / 60)
    } else {
        format!("yt-dlp was still downloading after {} min and was stopped", wall.as_secs() / 60)
    };
    if !stderr.trim().is_empty() {
        text.push_str(&format!("; last line: {}", first_error_line(stderr)));
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::SystemTime;

    fn scan_json(text: &str) -> serde_json::Value {
        serde_json::from_str(text).unwrap()
    }

    #[test]
    fn a_page_read_by_the_html5_extractor_is_generic_only() {
        let v = scan_json(r#"{"_type":"video","extractor":"html5","extractor_key":"HTML5MediaEmbed","webpage_url":"https://www.example-news.gr/article/1"}"#);
        assert!(generic_only(&v, "https://www.example-news.gr/article/1"));
    }

    #[test]
    fn a_youtube_hand_off_from_a_news_page_is_generic_only() {
        let v = scan_json(r#"{"_type":"video","extractor":"youtube","extractor_key":"Youtube","webpage_url":"https://www.youtube.com/watch?v=abcdefghijk"}"#);
        assert!(generic_only(&v, "https://www.example-news.gr/story"));
    }

    #[test]
    fn an_embed_extractor_on_another_domain_is_generic_only() {
        let v = scan_json(r#"{"_type":"video","extractor":"ertwebtv:embed","extractor_key":"ERTWebtvEmbed","webpage_url":"https://www.ert.gr/webtv/x"}"#);
        assert!(generic_only(&v, "https://www.ertnews.gr/video/x"));
    }

    #[test]
    fn a_generic_playlist_is_generic_only() {
        let v = scan_json(r#"{"_type":"playlist","extractor":"generic","extractor_key":"Generic","webpage_url":"https://www.example-news.gr/a","entries":[{"url":"https://streamable.com/aaaa"}]}"#);
        assert!(generic_only(&v, "https://www.example-news.gr/a"));
    }

    #[test]
    fn a_direct_media_address_is_not_generic_only() {
        let direct = scan_json(r#"{"_type":"video","extractor":"generic","extractor_key":"Generic","direct":true,"webpage_url":"https://media.example-news.gr/clip.mp4","ext":"mp4"}"#);
        assert!(!generic_only(&direct, "https://media.example-news.gr/clip.mp4"));
        let stream = scan_json(r#"{"_type":"video","extractor":"generic","extractor_key":"Generic","webpage_url":"https://streams.example.test/x/index.M3U8?t=1"}"#);
        assert!(!generic_only(&stream, "https://streams.example.test/x/index.M3U8?t=1"));
        // A media extension on a different address than the page is not the page itself.
        let hand = scan_json(r#"{"extractor":"generic","extractor_key":"Generic","webpage_url":"https://x.example.test/a.mp4"}"#);
        assert!(generic_only(&hand, "https://www.example-news.gr/article"));
        // The html5 article control.
        let html5 = scan_json(r#"{"extractor":"html5","extractor_key":"HTML5MediaEmbed","webpage_url":"https://www.example-news.gr/article"}"#);
        assert!(generic_only(&html5, "https://www.example-news.gr/article"));
    }

    #[test]
    fn a_single_video_scan_names_the_addresses_yt_dlp_would_download() {
        let page = "https://www.example-news.gr/article";
        let html5 = scan_json(
            r#"{"extractor":"html5","webpage_url":"https://www.example-news.gr/article","url":"https://media.example-news.gr/promo.mp4","formats":[{"url":"https://media.example-news.gr/promo-hd.mp4"},{"url":"https://media.example-news.gr/promo.mp4"},{"url":"blob:x"}]}"#,
        );
        assert_eq!(
            parse_scan_media_urls(&html5, page),
            ["https://media.example-news.gr/promo.mp4", "https://media.example-news.gr/promo-hd.mp4"]
        );
        // The webpage address leads and is never crowded out by a long format list.
        let many: Vec<String> = (0..12).map(|i| format!(r#"{{"url":"https://cdn.example-news.gr/f{i}.m3u8"}}"#)).collect();
        let long = scan_json(&format!(
            r#"{{"extractor":"youtube","webpage_url":"https://www.youtube.com/watch?v=xZf1yNC3YDQ","formats":[{}]}}"#,
            many.join(",")
        ));
        let got = parse_scan_media_urls(&long, page);
        assert_eq!(got[0], "https://www.youtube.com/watch?v=xZf1yNC3YDQ");
        assert_eq!(got.len(), 1 + MAX_SCAN_MEDIA_URLS, "the formats are capped, the webpage address is not counted");
        // A hand-off names the other site's address; the page's own address is not a video.
        let hand = scan_json(r#"{"extractor":"youtube","webpage_url":"https://www.youtube.com/watch?v=abcdefghijk"}"#);
        assert_eq!(parse_scan_media_urls(&hand, page), ["https://www.youtube.com/watch?v=abcdefghijk"]);
        // A playlist's entries are the page's videos, not a single pick.
        let list = scan_json(r#"{"_type":"playlist","webpage_url":"https://x.example/","entries":[{"url":"https://x.example/a.mp4"}]}"#);
        assert!(parse_scan_media_urls(&list, page).is_empty());
        // An uppercase scheme is still an address yt-dlp would fetch (P2.12).
        let upper = scan_json(r#"{"extractor":"html5","url":"HTTP://169.254.169.254/latest/x","formats":[{"url":"HTTPS://10.0.0.5/v.mp4"}]}"#);
        assert_eq!(parse_scan_media_urls(&upper, page), ["HTTP://169.254.169.254/latest/x", "HTTPS://10.0.0.5/v.mp4"]);
        let list = scan_json(r#"{"_type":"playlist","entries":[{"url":"HTTP://10.0.0.5/a.mp4"}]}"#);
        assert_eq!(parse_page_videos(&list.to_string()), ["HTTP://10.0.0.5/a.mp4"]);
    }

    /// The egress screen sees every address yt-dlp could fetch for one video: past the media cap,
    /// the manifest and fragment bases, requested formats, another protocol's host (P2.12).
    #[test]
    fn the_fetch_list_names_every_address_uncapped() {
        let mut formats: Vec<String> = (0..12).map(|i| format!(r#"{{"url":"https://cdn.example/f{i}.mp4"}}"#)).collect();
        formats.push(r#"{"url":"https://cdn.example/last.m3u8","manifest_url":"HTTP://10.0.0.5/master.m3u8"}"#.into());
        formats.push(r#"{"url":"rtmp://10.0.0.6/live/x","fragment_base_url":"https://frag.example/b/","fragments":[{"path":"seg1"}]}"#.into());
        let scan = scan_json(&format!(
            r#"{{"extractor":"generic","webpage_url":"https://news.example/a","url":"https://cdn.example/f0.mp4","formats":[{}],"requested_formats":[{{"url":"https://req.example/v"}}]}}"#,
            formats.join(",")
        ));
        let got = parse_scan_fetch_urls(&scan);
        for want in [
            "https://cdn.example/f11.mp4",
            "HTTP://10.0.0.5/master.m3u8",
            "http://10.0.0.6/live/x",
            "https://frag.example/b/",
            "https://req.example/v",
            "https://news.example/a",
        ] {
            assert!(got.iter().any(|u| u == want), "{want} missing from {got:?}");
        }
        assert!(!got.iter().any(|u| u == "seg1"), "a relative fragment path is not an address");
        assert_eq!(got.iter().filter(|u| *u == "https://cdn.example/f0.mp4").count(), 1);
        let list = scan_json(r#"{"_type":"playlist","entries":[{"url":"https://x.example/a.mp4"}]}"#);
        assert!(parse_scan_fetch_urls(&list).is_empty());
    }

    #[test]
    fn an_article_sibling_is_never_sent_to_the_browser_first() {
        let generic = PageScan { generic_only: true, ..Default::default() };
        assert_eq!(first_attempt(false, false, false, &generic), FirstAttempt::SnifferFirst);
        assert_eq!(first_attempt(false, false, true, &generic), FirstAttempt::YtDlp);
    }

    #[test]
    fn a_dedicated_extractor_of_the_pages_own_site_is_not_generic_only() {
        let v = scan_json(r#"{"_type":"video","extractor":"example:article","extractor_key":"ExampleArticle","webpage_url":"https://www.example-news.gr/video/7"}"#);
        assert!(!generic_only(&v, "https://example-news.gr/video/7?x=1"));
        let y = scan_json(r#"{"_type":"video","extractor":"youtube","extractor_key":"Youtube","webpage_url":"https://www.youtube.com/watch?v=abcdefghijk"}"#);
        assert!(!generic_only(&y, "https://www.youtube.com/watch?v=abcdefghijk"));
        assert!(!generic_only(&scan_json("{}"), "https://www.example-news.gr/a"));
    }

    #[test]
    fn a_webpage_url_that_is_not_http_is_generic_only_as_an_extractor_result() {
        let v = scan_json(r#"{"_type":"video","extractor":"kaltura","extractor_key":"Kaltura","webpage_url":"kaltura:1234:0_abcd"}"#);
        assert_eq!(generic_why(&v, "https://www.example-news.gr/a"), Some(GenericWhy::Extractor));
        let h = scan_json(r#"{"extractor":"youtube","webpage_url":"https://www.youtube.com/watch?v=abcdefghijk"}"#);
        assert_eq!(generic_why(&h, "https://www.example-news.gr/a"), Some(GenericWhy::HandOff));
    }

    fn hand_off_scan() -> PageScan {
        PageScan {
            generic_only: true,
            hand_off_only: true,
            webpage_url: Some("https://www.youtube.com/watch?v=abcdefghijk".into()),
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn a_redirect_to_a_platform_post_stays_with_yt_dlp() {
        let got = first_attempt_resolved(false, false, false, &hand_off_scan(), "https://short.example/x", |_| async {
            Some("https://www.youtube.com/watch?v=abcdefghijk".to_string())
        })
        .await;
        assert_eq!(got, FirstAttempt::YtDlp);
        // A redirect to the scan's own site that is not a known platform.
        let mut other = hand_off_scan();
        other.webpage_url = Some("https://clips.example.org/v/1".into());
        let got = first_attempt_resolved(false, false, false, &other, "https://short.example/x", |_| async {
            Some("https://clips.example.org/v/1?x=2".to_string())
        })
        .await;
        assert_eq!(got, FirstAttempt::YtDlp);
    }

    #[tokio::test]
    async fn a_news_page_that_stays_on_its_site_with_an_embed_hand_off_goes_to_the_browser() {
        let got = first_attempt_resolved(false, false, false, &hand_off_scan(), "https://www.example-news.gr/a", |_| async {
            Some("https://www.example-news.gr/a".to_string())
        })
        .await;
        assert_eq!(got, FirstAttempt::SnifferFirst);
    }

    #[tokio::test]
    async fn a_resolver_that_fails_keeps_yt_dlp() {
        let got = first_attempt_resolved(false, false, false, &hand_off_scan(), "https://short.example/x", |_| async { None }).await;
        assert_eq!(got, FirstAttempt::YtDlp);
    }

    #[tokio::test]
    async fn an_html5_result_goes_to_the_browser_without_asking_where_the_page_is() {
        let scan = PageScan { generic_only: true, ..Default::default() };
        let got = first_attempt_resolved(false, false, false, &scan, "https://www.example-news.gr/a", |_| async {
            panic!("an extractor result needs no redirect check")
        })
        .await;
        assert_eq!(got, FirstAttempt::SnifferFirst);
    }

    #[test]
    fn the_first_attempt_goes_to_the_browser_only_for_a_generic_only_page() {
        let generic = PageScan { generic_only: true, ..Default::default() };
        let dedicated = PageScan::default();
        let unsupported = PageScan { unsupported: true, ..Default::default() };
        assert_eq!(first_attempt(false, false, false, &generic), FirstAttempt::SnifferFirst);
        assert_eq!(first_attempt(false, false, false, &dedicated), FirstAttempt::YtDlp);
        assert_eq!(first_attempt(false, false, false, &unsupported), FirstAttempt::SnifferOnly);
        // The site API named the video, or it is a platform link: never the browser first.
        assert_eq!(first_attempt(true, false, false, &generic), FirstAttempt::YtDlp);
        assert_eq!(first_attempt(false, true, false, &generic), FirstAttempt::YtDlp);
    }

    fn args_for(opts: &DownloadOpts<'_>) -> Vec<String> {
        Downloader::build_args(
            "https://www.youtube.com/watch?v=abc",
            Path::new("C:/temp/jobs/7"),
            opts,
        )
    }

    #[test]
    fn the_info_line_gives_extractor_length_formats_and_a_title_with_bars() {
        let i = parse_info_line("generic|93.5|[\"hls-720\",\"hls-480\"]|Ena | dyo\n").unwrap();
        assert_eq!((i.extractor.as_str(), i.duration_secs, i.formats), ("generic", Some(93.5), 2));
        assert_eq!(i.title.as_deref(), Some("Ena | dyo"));
        let n = parse_info_line("youtube|NA|null|NA").unwrap();
        assert_eq!((n.duration_secs, n.formats, n.title), (None, 0, None));
        assert_eq!((n.description, n.uploader), (None, None));
        // P23.2: the post's words on their own line, as yt-dlp writes them.
        let post = parse_info_line(
            "Instagram|12.5|[\"0\"]|Video by x\n{\"uploader\": \"\\u039a\\u03c1\\u03ae\\u03c4\\u03b7\", \"description\": \"Φωτιά\\n#a | b\"}\n",
        )
        .unwrap();
        assert_eq!((post.title.as_deref(), post.duration_secs), (Some("Video by x"), Some(12.5)));
        assert_eq!((post.uploader.as_deref(), post.description.as_deref()), (Some("Κρήτη"), Some("Φωτιά\n#a | b")));
        for words in ["{}", "{\"uploader\": null, \"description\": \"  \"}", "{\"uploader\": 3}", "{broken", "null", ""] {
            let i = parse_info_line(&format!("generic|1|[]|T\n{words}\n")).unwrap();
            assert_eq!((i.title.as_deref(), i.uploader, i.description), (Some("T"), None, None), "{words}");
        }
        let long = parse_info_line(&format!("generic|1|[]|T\n{{\"description\": \"{}\"}}", "ά".repeat(9000))).unwrap();
        assert_eq!(long.description.unwrap().chars().count(), 2000);
        assert!(parse_info_line("").is_none() && parse_info_line("NA|1|[]|x").is_none());
    }

    #[test]
    fn tls_verification_is_on_unless_explicitly_disabled() {
        // Defect D-17: --no-check-certificates was unconditional.
        let args = args_for(&DownloadOpts::default());
        assert!(
            !args.iter().any(|a| a == "--no-check-certificates"),
            "TLS verification must be on by default: {args:?}"
        );

        let args = args_for(&DownloadOpts {
            insecure_tls: true,
            ..Default::default()
        });
        assert!(args.iter().any(|a| a == "--no-check-certificates"));
    }

    #[test]
    fn a_stale_part_file_is_never_resumed() {
        let args = args_for(&DownloadOpts::default());
        assert!(args.iter().any(|a| a == "--no-continue"), "{args:?}");
    }

    #[test]
    fn the_download_is_not_stamped_with_the_servers_date() {
        let args = args_for(&DownloadOpts::default());
        assert!(args.iter().any(|a| a == "--no-mtime"), "{args:?}");
    }

    #[test]
    fn a_leftover_complete_file_is_never_taken_as_already_downloaded() {
        let args = args_for(&DownloadOpts::default());
        assert!(args.iter().any(|a| a == "--force-overwrites"), "{args:?}");
        assert!(!args.iter().any(|a| a == "--no-overwrites" || a == "-w"), "{args:?}");
    }

    #[test]
    fn the_format_selector_never_pulls_more_than_1080() {
        // Defect D-18: the old selector downloaded 4K and then downscaled it,
        // costing minutes of a news deadline for no visible gain.
        let args = args_for(&DownloadOpts::default());
        let i = args.iter().position(|a| a == "-f").expect("-f present");
        let selector = &args[i + 1];
        assert!(
            selector.contains("height<=1080"),
            "format selector must cap the height: {selector}"
        );
        assert!(
            !selector.contains("2160") && !selector.contains("1440"),
            "format selector must not ask for 4K: {selector}"
        );
        // Every fallback must be capped too, or the last one pulls 4K anyway.
        for alt in selector.split('/') {
            assert!(
                alt.contains("height<=1080") || alt == "best",
                "fallback {alt:?} is not height-capped"
            );
        }
    }

    /// P11.6: the second route asks for something else first (another codec,
    /// then a file the site merged), capped like the usual one; every other
    /// argument of the download is the same.
    #[test]
    fn the_second_route_asks_for_other_formats_and_changes_nothing_else() {
        let usual = args_for(&DownloadOpts::default());
        let second = args_for(&DownloadOpts { formats: FormatRoute::Second, ..Default::default() });
        let f = |args: &[String]| args[args.iter().position(|a| a == "-f").unwrap() + 1].clone();
        let selector = f(&second);
        assert_ne!(selector, f(&usual));
        let alts: Vec<&str> = selector.split('/').collect();
        assert_eq!(
            selector,
            "bestvideo[height<=1080][height>=720][vcodec!^=avc1]+bestaudio/best[height<=1080][height>=720][ext=mp4]/best[height<=1080]/best"
        );
        assert_eq!(alts[0], "bestvideo[height<=1080][height>=720][vcodec!^=avc1]+bestaudio", "another codec first, 720 to 1080: {selector}");
        assert_eq!(alts[1], "best[height<=1080][height>=720][ext=mp4]", "then a pre-merged MP4, 720 to 1080: {selector}");
        for alt in &alts {
            assert!(alt.contains("height<=1080") || *alt == "best", "fallback {alt:?} is not height-capped");
        }
        let without_f = |args: &[String]| {
            let i = args.iter().position(|a| a == "-f").unwrap();
            args.iter().enumerate().filter(|(n, _)| *n != i + 1).map(|(_, a)| a.clone()).collect::<Vec<_>>()
        };
        assert_eq!(without_f(&second), without_f(&usual));
    }

    #[test]
    fn resilience_flags_are_present() {
        let args = args_for(&DownloadOpts::default());
        for flag in [
            "--retries",
            "--fragment-retries",
            "--socket-timeout",
            "--concurrent-fragments",
            "--no-playlist",
        ] {
            assert!(args.iter().any(|a| a == flag), "{flag} missing: {args:?}");
        }
    }

    /// iefimerida.gr, 2026-10-05: four Streamable embeds read as a generic
    /// playlist; one job downloaded all four.
    #[test]
    fn only_the_first_video_of_a_page_is_downloaded_into_a_job() {
        let args = args_for(&DownloadOpts::default());
        let i = args.iter().position(|a| a == "--playlist-items").expect("--playlist-items");
        assert_eq!(args[i + 1], "1");
    }

    /// 2026-10-06: two YouTube jobs failed with HTTP 403; yt-dlp said "No
    /// supported JavaScript runtime could be found".
    #[test]
    fn deno_is_handed_to_yt_dlp_when_it_is_there() {
        let deno = PathBuf::from(r"C:\omni\bin\deno.exe");
        let args = args_for(&DownloadOpts { js_runtime: Some(&deno), ..Default::default() });
        let i = args.iter().position(|a| a == "--js-runtimes").expect("--js-runtimes");
        assert_eq!(args[i + 1], r"deno:C:\omni\bin\deno.exe");
        assert!(!args_for(&DownloadOpts::default()).iter().any(|a| a == "--js-runtimes"));

        let dir = tempfile::tempdir().unwrap();
        assert!(Downloader::new(dir.path().join("yt-dlp.exe"), None, &HostPacer::default()).deno.is_none());
        std::fs::write(dir.path().join("deno.exe"), b"x").unwrap();
        assert_eq!(Downloader::new(dir.path().join("yt-dlp.exe"), None, &HostPacer::default()).deno, Some(dir.path().join("deno.exe")));
        // The folder build (P2.10) is one level down: without this YouTube
        // would lose its JavaScript runtime and 403 at random.
        assert_eq!(
            Downloader::new(dir.path().join("yt-dlp").join("yt-dlp.exe"), None, &HostPacer::default()).deno,
            Some(dir.path().join("deno.exe"))
        );
    }

    #[test]
    fn a_probe_reads_the_extractor_and_the_id() {
        assert_eq!(
            parse_probe_line("\nInstagram Dd615LBN4QM\n"),
            Some(Probed { extractor: "Instagram".into(), id: "Dd615LBN4QM".into() })
        );
        assert_eq!(parse_probe_line("generic NA"), None);
        assert_eq!(parse_probe_line(""), None);
    }

    #[test]
    fn a_page_read_as_several_videos_lists_them_in_order() {
        let json = r#"{"_type": "playlist", "extractor": "generic", "entries": [
            {"_type": "url", "url": "https://streamable.com/e/531cym", "ie_key": "Streamable"},
            {"_type": "url", "url": "https://streamable.com/e/k98n7n", "ie_key": "Streamable"},
            {"_type": "url", "url": "https://streamable.com/e/531cym", "ie_key": "Streamable"},
            {"_type": "url", "url": "javascript:void(0)"}]}"#;
        assert_eq!(parse_page_videos(json), vec!["https://streamable.com/531cym", "https://streamable.com/k98n7n"]);
        assert!(parse_page_videos(r#"{"_type": "video", "id": "x", "webpage_url": "https://a/b"}"#).is_empty());
        assert!(parse_page_videos("ERROR: Unsupported URL").is_empty());
        assert!(is_video_platform("https://streamable.com/e/531cym"));
    }

    #[test]
    fn the_output_path_is_requested_explicitly() {
        // Defect D-18: the old code scanned the directory for a filename it
        // hoped matched. --print after_move:filepath is authoritative.
        let args = args_for(&DownloadOpts::default());
        let i = args.iter().position(|a| a == "--print").expect("--print");
        assert_eq!(args[i + 1], "after_move:filepath");
    }

    /// yt-dlp quotes a cookie line it rejects, value included, in its error text.
    #[test]
    fn an_error_of_a_run_that_had_a_jar_is_scrubbed_of_its_values() {
        let dir = tempfile::tempdir().unwrap();
        let jar = crate::cookie_file::CookieFile::write(dir.path(), ".x.com\tTRUE\t/\tTRUE\t0\tauth_token\tleaky-value-998877\n").unwrap();
        let quoted = "ERROR: invalid Netscape format cookies file: '.x.com\tFALSE\t/\tTRUE\t0\tauth_token\tleaky-value-998877'".to_string();

        let dl = Downloader::new("yt-dlp", None, &HostPacer::default()).with_cookie_jar(Some(&jar));
        let out = dl.scrubbed(quoted.clone());
        assert!(!out.contains("leaky-value-998877"), "{out}");
        assert!(out.contains("invalid Netscape format"));
        // The download path uses the same function with the values from its options.
        assert!(!scrub_error(quoted.clone(), jar.values()).contains("leaky-value-998877"));
        // Without a jar the line is left exactly as it was.
        assert_eq!(Downloader::new("yt-dlp", None, &HostPacer::default()).scrubbed(quoted.clone()), quoted);
    }

    #[test]
    fn without_a_jar_there_is_no_cookies_flag_and_with_one_it_is_passed_by_path() {
        let url = "https://x.com/i/status/1";
        let none = Downloader::build_args(url, Path::new("C:/temp/jobs/7"), &DownloadOpts::default());
        assert!(!none.iter().any(|a| a == "--cookies"), "{none:?}");
        let jar = PathBuf::from("C:/temp/jobs/7/cookies.txt");
        let with = Downloader::build_args(url, Path::new("C:/temp/jobs/7"), &DownloadOpts { cookie_jar: Some(&jar), ..Default::default() });
        let i = with.iter().position(|a| a == "--cookies").expect("--cookies");
        assert_eq!(with[i + 1], jar.to_string_lossy());
        assert_eq!(with.last().unwrap(), url, "the link stays last");
        assert_eq!(cookie_args(Some(&jar)), vec!["--cookies".to_string(), jar.to_string_lossy().into_owned()]);
        assert!(cookie_args(None).is_empty());
    }

    #[test]
    fn session_context_is_forwarded_when_given() {
        // Greek portals routinely 403 a bare fetch of a sniffed stream URL but
        // serve it with the article page as the referer.
        let jar = PathBuf::from("C:/temp/x.com.cookies.txt");
        let args = Downloader::build_args(
            "https://cdn.in.gr/media/2026/09/clip/master.m3u8",
            Path::new("C:/temp/jobs/7"),
            &DownloadOpts {
                referer: Some("https://www.in.gr/article"),
                user_agent: Some("Mozilla/5.0 omni"),
                cookie_header: Some("sid=1"),
                cookie_jar: Some(&jar),
                ..Default::default()
            },
        );
        let joined = args.join(" ");
        assert!(joined.contains("--referer https://www.in.gr/article"), "{joined}");
        assert!(joined.contains("--user-agent Mozilla/5.0 omni"), "{joined}");
        assert!(joined.contains("Cookie: sid=1"), "{joined}");
        assert!(joined.contains("--cookies"), "{joined}");
    }

    /// Regression: a newsbomb.gr article embedding an X post. The sniffer
    /// returned the post URL with the article's context, and X's video CDN
    /// answered 403 to the article referer; a plain fetch works.
    #[test]
    fn a_platform_link_found_in_an_article_is_fetched_without_the_article_context() {
        let jar = PathBuf::from("C:/temp/x.com.cookies.txt");
        let opts = DownloadOpts {
            referer: Some("https://www.newsbomb.gr/kosmos/story/1764192/article"),
            user_agent: Some("Mozilla/5.0 omni"),
            cookie_header: Some("_ga=GA1.2.1"),
            cookie_jar: Some(&jar),
            ..Default::default()
        };
        for url in [
            "https://x.com/i/status/2100509173943288138",
            "https://twitter.com/user/status/1",
            "https://www.youtube.com/watch?v=abc",
            "https://m.facebook.com/watch/?v=1",
            "https://www.instagram.com/reel/abc/",
        ] {
            let joined = Downloader::build_args(url, Path::new("C:/temp/jobs/7"), &opts).join(" ");
            assert!(!joined.contains("--referer"), "{url}: {joined}");
            assert!(!joined.contains("--user-agent"), "{url}: {joined}");
            assert!(!joined.contains("Cookie:"), "{url}: {joined}");
            // The station's own login for the platform (P3.5) still applies.
            assert!(joined.contains("--cookies"), "{url}: {joined}");
        }
    }

    #[test]
    fn platform_hosts_are_matched_exactly_not_by_substring() {
        assert!(is_video_platform("https://x.com/i/status/1"));
        assert!(is_video_platform("https://mobile.twitter.com/a/status/1"));
        assert!(is_video_platform("HTTPS://WWW.YOUTUBE.COM/watch?v=1"));
        assert!(!is_video_platform("https://www.newsbomb.gr/x.com/story"));
        assert!(!is_video_platform("https://notyoutube.com/watch?v=1"));
        assert!(!is_video_platform("https://box.com/v"));
        assert!(!is_video_platform("https://cdn.in.gr/master.m3u8?ref=youtube.com"));
    }

    #[test]
    fn the_url_is_always_the_last_argument() {
        // yt-dlp treats anything after the URL as another URL.
        let args = args_for(&DownloadOpts {
            referer: Some("https://example.gr"),
            insecure_tls: true,
            ..Default::default()
        });
        assert_eq!(args.last().unwrap(), "https://www.youtube.com/watch?v=abc");
    }

    /// P11.4e: a `yt-dlp.conf` or plugin folder in the service account's
    /// profile changed what yt-dlp did, and the merge used whatever ffmpeg it
    /// found. Every list a yt-dlp run is started with, with and without the
    /// daemon's ffmpeg.
    #[test]
    fn every_yt_dlp_run_starts_with_the_hardening_flags() {
        let ffmpeg = PathBuf::from(r"C:\omni\bin\ffmpeg.exe");
        let url = "https://www.example.gr/news/1";
        let dir = Path::new("C:/temp/jobs/7");
        let jar = Path::new("C:/temp/jobs/7/cookies.txt");
        for ffmpeg in [Some(ffmpeg.as_path()), None] {
            let dl = Downloader::new("yt-dlp", ffmpeg, &HostPacer::default());
            // (builder, the flag the list started with before the hardening flags)
            let table: Vec<(&str, Vec<String>, &str)> = vec![
                ("download", Downloader::build_args(url, dir, &dl.own_tools(DownloadOpts::default())), "-f"),
                ("probe", dl.probe_args(url), "--simulate"),
                ("page_videos", dl.page_videos_args(url, false), "--flat-playlist"),
                ("probe_media", dl.probe_media_args(url), "--simulate"),
                ("probe_candidate", dl.probe_candidate_args(url, Some("https://r.example"), Some("UA"), Some("a=1")), "--simulate"),
                (
                    "probe_facts",
                    dl.probe_facts_args(url, Some(ProbeSession { referer: Some("https://r.example"), user_agent: Some("UA"), cookie_header: Some("a=1") }), 15),
                    "--simulate",
                ),
                ("probe_info", dl.probe_info_args(url), "--simulate"),
                ("cookie test", crate::cookie_file::test_args(ffmpeg, jar, url), "--cookies"),
            ];
            for (name, args, first) in table {
                assert_eq!(&args[..4], ["--ignore-config", "--no-plugin-dirs", "--encoding", "utf-8"], "{name}: {args:?}");
                let rest = match ffmpeg {
                    Some(_) => {
                        assert_eq!(&args[4..6], ["--ffmpeg-location", r"C:\omni\bin"], "{name}: {args:?}");
                        6
                    }
                    None => 4,
                };
                assert_eq!(args.iter().filter(|a| *a == "--ffmpeg-location").count(), usize::from(ffmpeg.is_some()), "{name}: {args:?}");
                assert_eq!(args[rest], first, "{name}: the rest of the list follows the hardening flags: {args:?}");
                assert_eq!(args.last().unwrap(), url, "{name}: the link stays last");
            }
        }
    }

    /// P18.29: a post link that is not one video of several (and every other link)
    /// is downloaded and probed with the very arguments it had before; written
    /// down before the item's change.
    #[test]
    fn a_single_post_link_keeps_its_arguments_byte_for_byte() {
        let url = "https://x.com/someone/status/123";
        let s = |v: &[&str]| v.iter().map(|a| a.to_string()).collect::<Vec<String>>();
        let out = Path::new("C:/temp/jobs/7").join("source.%(ext)s").to_string_lossy().into_owned();
        let mut download = s(&[
            "--ignore-config",
            "--no-plugin-dirs",
            "--encoding",
            "utf-8",
            "-f",
            "bestvideo[height<=1080][vcodec^=avc1]+bestaudio[acodec^=mp4a]/bestvideo[height<=1080]+bestaudio/best[height<=1080]/best",
            "--merge-output-format",
            "mp4",
            "--no-playlist",
            "--playlist-items",
            "1",
            "--match-filters",
            "!is_live & live_status!=?is_upcoming",
            "--retries",
            "5",
            "--fragment-retries",
            "10",
            "--retry-sleep",
            "exp=1:30",
            "--retry-sleep",
            "fragment:exp=1:20",
            "--abort-on-unavailable-fragments",
            "--downloader",
            "m3u8:native",
            "--downloader-args",
            "ffmpeg_i:-loglevel warning",
            "--socket-timeout",
            "30",
            "--concurrent-fragments",
            "4",
            "--no-continue",
            "--no-mtime",
            "--force-overwrites",
            "--progress",
            "--newline",
            "--no-warnings",
            "--no-color",
            "--progress-template",
            "download:OMNIPROGRESS %(progress.downloaded_bytes)s %(progress.total_bytes_estimate)s %(progress.speed)s %(progress.eta)s",
            "--print",
            "after_move:filepath",
            "--print",
            "after_move:OMNIWORDS %(.{title,uploader,description})j",
            "-o",
        ]);
        download.push(out);
        download.push(url.to_string());
        assert_eq!(Downloader::build_args(url, Path::new("C:/temp/jobs/7"), &DownloadOpts::default()), download);

        let dl = Downloader::new("yt-dlp", None, &HostPacer::default());
        let simulate = |timeout: &str, print: &str| {
            s(&[
                "--ignore-config",
                "--no-plugin-dirs",
                "--encoding",
                "utf-8",
                "--simulate",
                "--no-playlist",
                "--playlist-items",
                "1",
                "--no-warnings",
                "--socket-timeout",
                timeout,
                "--print",
                print,
                url,
            ])
        };
        assert_eq!(dl.probe_media_args(url), simulate("15", "%(duration)s|%(height)s|%(is_live)s|%(live_status)s"));
        assert_eq!(
            dl.probe_candidate_args(url, Some("https://r.example"), Some("UA"), Some("a=1")),
            simulate("15", "%(duration)s|%(height)s|%(is_live)s|%(live_status)s"),
            "a platform's candidate takes no session"
        );
        assert_eq!(dl.probe_args(url), simulate("30", "%(extractor)s %(id)s"));
        let mut info = simulate("15", "%(extractor)s|%(duration)s|%(formats.:.format_id)j|%(title)s");
        info.splice(info.len() - 1..info.len() - 1, s(&["--print", "%(.{uploader,description})j"]));
        assert_eq!(dl.probe_info_args(url), info);
        assert_eq!(
            dl.page_videos_args(url, false),
            s(&["--ignore-config", "--no-plugin-dirs", "--encoding", "utf-8", "--flat-playlist", "-J", "--no-warnings", "--socket-timeout", "30", url])
        );
    }

    #[test]
    fn the_ffmpeg_location_is_one_yt_dlp_finds_the_same_ffmpeg_at() {
        let exe = |p: &str| hardening_args(Some(Path::new(p)));
        // Named ffmpeg: its folder (yt-dlp looks for `ffmpeg` inside).
        assert_eq!(
            exe(r"C:\omni\bin\ffmpeg.exe"),
            ["--ignore-config", "--no-plugin-dirs", "--encoding", "utf-8", "--ffmpeg-location", r"C:\omni\bin"]
        );
        assert_eq!(exe(r"\\server\tools\ffmpeg\FFMPEG.EXE")[5], r"\\server\tools\ffmpeg");
        assert_eq!(exe(r"C:\omni\bin\ffmpeg")[5], r"C:\omni\bin");
        // A renamed binary (a config override): the binary itself, since its
        // folder holds no `ffmpeg.exe`.
        assert_eq!(exe(r"D:\tools\ffmpeg-arm64.exe")[5], r"D:\tools\ffmpeg-arm64.exe");
        // A folder is passed as it is.
        assert_eq!(exe(r"C:\omni\bin")[5], r"C:\omni\bin");
        assert_eq!(exe(r"C:\tools\ffmpeg-7.1")[5], r"C:\tools\ffmpeg-7.1");
        // A bare name (found on PATH) names no location: none is given, and
        // yt-dlp finds it as before.
        assert_eq!(exe("ffmpeg.exe"), ["--ignore-config", "--no-plugin-dirs", "--encoding", "utf-8"]);
        assert_eq!(exe("ffmpeg"), ["--ignore-config", "--no-plugin-dirs", "--encoding", "utf-8"]);
        assert_eq!(hardening_args(None), ["--ignore-config", "--no-plugin-dirs", "--encoding", "utf-8"]);
    }

    /// P17.14: only the download asks yt-dlp for progress lines (`--print`
    /// hides them otherwise); a probe's stdout is its answer and stays clean.
    #[test]
    fn a_download_asks_for_progress_and_a_probe_does_not() {
        let url = "https://www.example.gr/news/1";
        let args = Downloader::build_args(url, Path::new("C:/temp/jobs/7"), &DownloadOpts::default());
        let i = args.iter().position(|a| a == "--progress").expect("the download asks for --progress");
        assert_eq!(args[i + 1], "--newline", "{args:?}");
        let dl = Downloader::new("yt-dlp", None, &HostPacer::default());
        let jar = Path::new("C:/temp/jobs/7/cookies.txt");
        for (name, a) in [
            ("probe", dl.probe_args(url)),
            ("page_videos", dl.page_videos_args(url, false)),
            ("probe_media", dl.probe_media_args(url)),
            ("probe_candidate", dl.probe_candidate_args(url, Some("https://r.example"), Some("UA"), Some("a=1"))),
            ("probe_info", dl.probe_info_args(url)),
            ("cookie test", crate::cookie_file::test_args(None, jar, url)),
        ] {
            assert!(!a.iter().any(|x| x == "--progress"), "{name}: {a:?}");
        }
        let d = DownloadOpts::default();
        assert_eq!(d.timeout, Duration::from_secs(4 * 3600));
        assert_eq!(d.idle_timeout, Duration::from_secs(10 * 60));
    }

    /// P17.14: a timed-out download says which limit stopped it.
    #[test]
    fn a_timeout_says_whether_the_download_stalled_or_ran_too_long() {
        assert_eq!(
            timeout_message(true, DOWNLOAD_IDLE, DOWNLOAD_WALL_CLOCK, ""),
            "yt-dlp received nothing for 10 min and was stopped"
        );
        let long = timeout_message(false, DOWNLOAD_IDLE, DOWNLOAD_WALL_CLOCK, "ERROR: x");
        assert!(long.ends_with("after 240 min and was stopped; last line: ERROR: x"), "{long}");
        assert!(long.starts_with("yt-dlp was still downloading"), "{long}");
    }

    /// Serves `body` as `video/mp4` to every request on loopback, paced so a
    /// download takes about a second. The task ends when aborted.
    async fn serve_clip(body: Vec<u8>) -> (u16, tokio::task::JoinHandle<()>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let body = std::sync::Arc::new(body);
        let task = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else { return };
                let body = body.clone();
                tokio::spawn(async move {
                    let mut head = Vec::new();
                    let mut buf = [0u8; 4096];
                    while !head.windows(4).any(|w| w == b"\r\n\r\n") {
                        match sock.read(&mut buf).await {
                            Ok(0) | Err(_) => return,
                            Ok(n) => head.extend_from_slice(&buf[..n]),
                        }
                        if head.len() > 65536 {
                            return;
                        }
                    }
                    let reply = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: video/mp4\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    if sock.write_all(reply.as_bytes()).await.is_err() {
                        return;
                    }
                    if !head.starts_with(b"HEAD ") {
                        for chunk in body.chunks(256 * 1024) {
                            if sock.write_all(chunk).await.is_err() {
                                return;
                            }
                            tokio::time::sleep(Duration::from_millis(60)).await;
                        }
                    }
                    let _ = sock.shutdown().await;
                });
            }
        });
        (port, task)
    }

    fn loopback_only() -> omni_core::net::CidrSet {
        omni_core::net::CidrSet::parse(&["127.0.0.1/32".to_string()]).unwrap()
    }

    /// P18.9: every yt-dlp run is told its proxy, first, and the built
    /// arguments follow unchanged.
    #[test]
    fn a_run_goes_behind_its_proxy_with_its_arguments_unchanged() {
        let built = Downloader::build_args("https://video.example/v", Path::new("C:/jobs/1"), &DownloadOpts::default());
        let args = behind_proxy(Ok("http://127.0.0.1:5000".into()), built.clone()).unwrap();
        assert_eq!(args[..2], ["--proxy".to_string(), "http://127.0.0.1:5000".to_string()]);
        assert_eq!(args[2..], built[..]);
        let probe = Downloader::new("yt-dlp", None, &HostPacer::default()).probe_args("https://video.example/v");
        assert_eq!(behind_proxy(Ok("http://127.0.0.1:5000".into()), probe.clone()).unwrap()[2..], probe[..]);
    }

    /// P18.9: a proxy that did not start fails the run closed, as a retryable
    /// network fault, never a direct connection.
    #[test]
    fn no_proxy_is_a_retryable_failure_never_a_direct_run() {
        let e = behind_proxy(Err("address in use".into()), vec!["https://video.example/v".into()]).unwrap_err();
        let d = e.downcast_ref::<DownloadError>().expect("a download error");
        assert_eq!(d.code, ErrorCode::Network);
        assert!(d.code.is_retryable());
        assert!(d.message.contains("address in use"), "{}", d.message);
    }

    fn ended(success: bool, stderr: &str) -> RunOutcome {
        RunOutcome { success, stderr_tail: stderr.into(), cancelled: false, ..cancelled_before_start() }
    }

    /// P22.4: which runs are tried again as a browser, once, and whose answer counts.
    #[tokio::test]
    async fn only_a_plain_refusal_by_a_site_is_tried_once_more_as_a_browser() {
        const REFUSED: &str = "ERROR: [generic] Unable to download webpage: HTTP Error 403: Forbidden";
        let site = "https://www.portal.example/a.mp4";
        let go = |url: &'static str, first: RunOutcome, second: RunOutcome, can: bool| async move {
            let (runs, notes) = (std::cell::RefCell::new(Vec::new()), std::cell::Cell::new(0));
            let mut answers = vec![second, first];
            let out = plain_then_as_browser(url, None, async { can }, || notes.set(notes.get() + 1), |as_browser| {
                runs.borrow_mut().push(as_browser);
                let o = answers.pop().unwrap();
                async move { Ok(o) }
            })
            .await
            .unwrap();
            (out.success, out.stderr_tail, runs.into_inner(), notes.get())
        };
        // Refused, then let in.
        let (ok, _, runs, notes) = go(site, ended(false, REFUSED), ended(true, ""), true).await;
        assert_eq!((ok, runs, notes), (true, vec![false, true], 1));
        // Refused twice: the first refusal is the answer.
        let (ok, tail, runs, _) = go(site, ended(false, REFUSED), ended(false, "ERROR: something else"), true).await;
        assert_eq!((ok, tail.as_str(), runs), (false, REFUSED, vec![false, true]));
        for (why, url, first, can) in [
            ("let in at once", site, ended(true, ""), true),
            ("this yt-dlp cannot", site, ended(false, REFUSED), false),
            ("a platform", "https://www.youtube.com/watch?v=abcdefghijk", ended(false, REFUSED), true),
            ("a login wall", site, ended(false, "ERROR: login required. HTTP Error 403: Forbidden"), true),
            ("a country block", site, ended(false, "ERROR: not available in your country. HTTP Error 403: Forbidden"), true),
            ("protected", site, ended(false, "ERROR: This video is DRM protected. HTTP Error 403: Forbidden"), true),
            ("gone", site, ended(false, "ERROR: Unable to download webpage: HTTP Error 404: Not Found"), true),
            ("cancelled", site, cancelled_before_start(), true),
        ] {
            let (_, _, runs, notes) = go(url, first, ended(true, ""), can).await;
            assert_eq!((runs, notes), (vec![false], 0), "{why}");
        }
    }

    #[test]
    fn asking_as_a_browser_changes_only_its_own_flags() {
        let dir = Path::new("C:/temp/jobs/7");
        let opts = |as_browser| DownloadOpts { as_browser, referer: Some("https://r.example"), user_agent: Some("UA"), cookie_header: Some("a=1"), ..Default::default() };
        let site = "https://www.portal.example/a.mp4";
        let (plain, browser) = (Downloader::build_args(site, dir, &opts(false)), Downloader::build_args(site, dir, &opts(true)));
        assert!(!plain.iter().any(|a| a.contains("impersonate")), "never by default: {plain:?}");
        assert_eq!(browser[4..8], AS_BROWSER_ARGS.map(String::from));
        // Chrome's own user agent goes with its handshake; the referer and the cookies stay.
        let rest: Vec<String> = browser[..4].iter().chain(&browser[8..]).cloned().collect();
        let without_ua: Vec<String> = {
            let i = plain.iter().position(|a| a == "--user-agent").unwrap();
            plain[..i].iter().chain(&plain[i + 2..]).cloned().collect()
        };
        assert_eq!(rest, without_ua);
        let dl = Downloader::new("yt-dlp", None, &HostPacer::default());
        assert!(!dl.page_videos_args(site, false).iter().any(|a| a.contains("impersonate")));
        assert_eq!(dl.page_videos_args(site, true)[4..8], AS_BROWSER_ARGS.map(String::from));
        // The egress proxy is told first on that run too.
        assert_eq!(behind_proxy(Ok("http://127.0.0.1:5000".into()), browser).unwrap()[..2], ["--proxy", "http://127.0.0.1:5000"]);
    }

    #[test]
    fn a_site_is_asked_for_eight_fragments_and_a_platform_for_four() {
        let of = |url: &str| {
            let args = Downloader::build_args(url, Path::new("C:/jobs/1"), &DownloadOpts::default());
            args[args.iter().position(|a| a == "--concurrent-fragments").unwrap() + 1].clone()
        };
        assert_eq!((of("https://cdn.portal.example/a.m3u8").as_str(), of("https://www.youtube.com/watch?v=abcdefghijk").as_str()), ("8", "4"));
    }

    #[test]
    fn chrome_is_read_out_of_yt_dlps_table_of_targets() {
        let table = "WARNING: Your yt-dlp version (2026.08.19) is older than 90 days!\n         It is recommended to update.\n[info] Available impersonate targets\nClient          OS           Source\n--------------------------------------\n";
        assert!(lists_chrome(&format!("{table}Chrome-133      Macos-15     curl_cffi\nSafari-18.0     Ios-18.0     curl_cffi\n")));
        assert!(!lists_chrome(&format!("{table}Chrome          Macos-15     curl_cffi (unavailable)\nSafari-18.0     Ios-18.0     curl_cffi\n")));
        assert!(!lists_chrome(table) && !lists_chrome(""));
    }

    /// P22.4 with the pinned yt-dlp: a site that lets in only what looks like Chrome gives its
    /// file on the second run, and that run too reaches it only through the egress proxy.
    #[tokio::test]
    async fn the_pinned_yt_dlp_gets_a_file_as_a_browser_only_through_the_egress_proxy() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let bin = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../bin");
        let (ytdl, ffmpeg) = (omni_core::dependencies::ytdl_exe_in(&bin), bin.join("ffmpeg.exe"));
        if !ytdl.is_file() || !ffmpeg.is_file() {
            eprintln!("WARNING: skipped, no yt-dlp or ffmpeg in {bin:?}");
            return;
        }
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://127.0.0.1:{}/clip.mp4", listener.local_addr().unwrap().port());
        let body: Vec<u8> = (0..200_000u32).map(|i| (i % 251) as u8).collect();
        let (sent, seen) = (body.clone(), std::sync::Arc::new(std::sync::Mutex::new((0u32, 0u32))));
        let count = seen.clone();
        let server = tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                let (body, count) = (sent.clone(), count.clone());
                tokio::spawn(async move {
                    let (mut head, mut buf) = (Vec::new(), [0u8; 4096]);
                    while !head.windows(4).any(|w| w == b"\r\n\r\n") {
                        match sock.read(&mut buf).await {
                            Ok(n) if n > 0 => head.extend_from_slice(&buf[..n]),
                            _ => return,
                        }
                    }
                    let chrome = String::from_utf8_lossy(&head).to_ascii_lowercase().contains("sec-ch-ua");
                    {
                        let mut c = count.lock().unwrap();
                        if chrome { c.1 += 1 } else { c.0 += 1 }
                    }
                    let (status, body) = if chrome { ("200 OK", body) } else { ("403 Forbidden", Vec::new()) };
                    let reply = format!("HTTP/1.1 {status}\r\nContent-Type: video/mp4\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len());
                    let _ = sock.write_all(reply.as_bytes()).await;
                    if !head.starts_with(b"HEAD ") {
                        let _ = sock.write_all(&body).await;
                    }
                    let _ = sock.shutdown().await;
                });
            }
        });
        let tmp = tempfile::tempdir().unwrap();
        let notes = std::sync::Arc::new(std::sync::atomic::AtomicU32::new(0));
        let n = notes.clone();
        let dl = Downloader::new(&ytdl, Some(&ffmpeg), &HostPacer::default())
            .with_egress(loopback_only())
            .on_browser_try(std::sync::Arc::new(move || { n.fetch_add(1, std::sync::atomic::Ordering::SeqCst); }));
        let file = dl.download(1, &url, &tmp.path().join("a"), DownloadOpts::default(), |_| {}).await.expect("the second run is let in");
        assert_eq!(std::fs::read(&file).unwrap(), body);
        assert_eq!(notes.load(std::sync::atomic::Ordering::SeqCst), 1);
        let before = *seen.lock().unwrap();
        assert!(before.0 >= 1 && before.1 >= 1, "{before:?}");

        // The same flags, the address refused by the rule: nothing reaches the site.
        let refused = Downloader::new(&ytdl, Some(&ffmpeg), &HostPacer::default()).with_egress(omni_core::net::CidrSet::default());
        let out = refused.capture(&url, refused.page_videos_args(&url, true), Duration::from_secs(60), None).await.unwrap();
        assert!(!out.success);
        assert_eq!(*seen.lock().unwrap(), before, "a refused address was reached");
        server.abort();
    }

    /// P18.9: a real yt-dlp run goes through the run's proxy: with loopback
    /// outside the allow list the proxy refuses the host and nothing is
    /// written; with it admitted the same run downloads the file.
    #[tokio::test]
    async fn the_pinned_yt_dlp_reaches_hosts_only_through_the_egress_proxy() {
        let bin = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../bin");
        let ytdl = omni_core::dependencies::ytdl_exe_in(&bin);
        let ffmpeg = bin.join("ffmpeg.exe");
        if !ytdl.is_file() || !ffmpeg.is_file() {
            eprintln!("WARNING: skipped, no yt-dlp or ffmpeg in {bin:?}");
            return;
        }
        let body: Vec<u8> = (0..1u32 << 20).map(|i| (i % 251) as u8).collect();
        let (port, server) = serve_clip(body.clone()).await;
        let url = format!("http://127.0.0.1:{port}/clip.mp4");
        let tmp = tempfile::tempdir().unwrap();

        let refused = Downloader::new(&ytdl, Some(&ffmpeg), &HostPacer::default()).with_egress(omni_core::net::CidrSet::default());
        let out = tokio::time::timeout(Duration::from_secs(120), refused.download(1, &url, &tmp.path().join("a"), DownloadOpts::default(), |_| {}))
            .await
            .expect("the refused run ends");
        assert!(out.is_err(), "yt-dlp reached a loopback host the rule refuses: {out:?}");
        assert!(find_downloaded_file(&tmp.path().join("a")).await.is_none());

        let admitted = Downloader::new(&ytdl, Some(&ffmpeg), &HostPacer::default()).with_egress(loopback_only());
        let file = tokio::time::timeout(Duration::from_secs(120), admitted.download(2, &url, &tmp.path().join("b"), DownloadOpts::default(), |_| {}))
            .await
            .expect("the admitted run ends")
            .expect("the admitted run downloads");
        assert_eq!(std::fs::read(&file).unwrap(), body);
        server.abort();
    }

    /// P17.14: the idle limit rests on this. With `--print` (which implies
    /// `--quiet`) the pinned yt-dlp printed no progress line at all; with
    /// `--progress` it does, on stdout, and the `--print` path is still read
    /// from the same stream. Loopback only, no external network.
    #[tokio::test]
    async fn the_pinned_yt_dlp_prints_progress_lines_for_a_download() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::{Arc, Mutex};
        let bin = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../bin");
        let ytdl = omni_core::dependencies::ytdl_exe_in(&bin);
        let ffmpeg = bin.join("ffmpeg.exe");
        if !ytdl.is_file() || !ffmpeg.is_file() {
            eprintln!("WARNING: skipped, no yt-dlp or ffmpeg in {bin:?}");
            return;
        }
        let body: Vec<u8> = (0..4u32 << 20).map(|i| (i % 251) as u8).collect();
        let (port, server) = serve_clip(body.clone()).await;
        let url = format!("http://127.0.0.1:{port}/clip.mp4");
        let tmp = tempfile::tempdir().unwrap();
        let dl = Downloader::new(&ytdl, Some(&ffmpeg), &HostPacer::default()).with_egress(loopback_only());

        // Through `download`, as a job runs it.
        let seen = Arc::new(AtomicUsize::new(0));
        let counter = seen.clone();
        let file = tokio::time::timeout(
            Duration::from_secs(120),
            dl.download(1, &url, &tmp.path().join("a"), DownloadOpts::default(), move |_| {
                counter.fetch_add(1, Ordering::Relaxed);
            }),
        )
        .await
        .expect("the loopback download finishes")
        .expect("the loopback download succeeds");
        assert_eq!(std::fs::metadata(&file).unwrap().len(), body.len() as u64);
        assert!(seen.load(Ordering::Relaxed) >= 1, "no progress line reached the callback");

        // The same arguments, every stdout line kept: each progress line
        // parses, and the one other line is the `--print` path of the file.
        let dir = tmp.path().join("b");
        std::fs::create_dir_all(&dir).unwrap();
        let args = Downloader::build_args(&url, &dir, &dl.own_tools(DownloadOpts::default()));
        let lines = Arc::new(Mutex::new(Vec::<String>::new()));
        let sink = lines.clone();
        let out = run(
            &ytdl,
            args,
            RunOpts::new(Duration::from_secs(120)).on_stdout_line(move |l| sink.lock().unwrap().push(l.to_string())),
        )
        .await
        .unwrap();
        server.abort();
        assert!(out.success, "stderr: {}", out.stderr_tail);
        let lines = lines.lock().unwrap().clone();
        let (progress, other): (Vec<String>, Vec<String>) = lines.into_iter().partition(|l| l.starts_with("OMNIPROGRESS "));
        let (words, other): (Vec<String>, Vec<String>) = other.into_iter().partition(|l| l.starts_with(WORDS_MARK));
        let mut said = Printed::default();
        words.iter().for_each(|l| said.take(l));
        assert_eq!(words.len(), 1, "one line of words per file: {words:?}");
        assert_eq!(said.said().and_then(|i| i.title).as_deref(), Some("clip"));
        assert!(!progress.is_empty(), "no progress line on stdout; other lines {other:?}, stderr {:?}", out.stderr_tail);
        for p in &progress {
            assert!(parse_progress(p.strip_prefix("OMNIPROGRESS ").unwrap()).is_some(), "unparsed: {p:?}");
        }
        let other: Vec<String> = other.into_iter().map(|l| l.trim().to_string()).filter(|l| !l.is_empty()).collect();
        assert_eq!(other.len(), 1, "only the --print path besides progress and words: {other:?}");
        let printed = printed_path_in_dir(&other, &dir).expect("the --print path is read");
        assert_eq!(std::fs::metadata(&printed).unwrap().len(), body.len() as u64);
        assert!(!out.stderr_tail.contains("OMNIPROGRESS"), "progress went to stderr: {:?}", out.stderr_tail);
        eprintln!("progress lines: {}, path line: {:?}", progress.len(), other[0]);
    }

    /// Serves the files of `dir` on loopback, each `.ts` segment after `delay`.
    async fn serve_dir(dir: PathBuf, delay: Duration) -> (u16, tokio::task::JoinHandle<()>) {
        let (port, task, _) = serve_dir_at("127.0.0.1", dir, delay).await;
        (port, task)
    }

    /// [`serve_dir`] on loopback address `ip`, counting the connections it gets.
    async fn serve_dir_at(
        ip: &str,
        dir: PathBuf,
        delay: Duration,
    ) -> (u16, tokio::task::JoinHandle<()>, std::sync::Arc<std::sync::atomic::AtomicUsize>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind((ip, 0)).await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let hits = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counted = hits.clone();
        let task = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else { return };
                counted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let dir = dir.clone();
                tokio::spawn(async move {
                    let mut head = Vec::new();
                    let mut buf = [0u8; 4096];
                    while !head.windows(4).any(|w| w == b"\r\n\r\n") {
                        match sock.read(&mut buf).await {
                            Ok(0) | Err(_) => return,
                            Ok(n) => head.extend_from_slice(&buf[..n]),
                        }
                        if head.len() > 65536 {
                            return;
                        }
                    }
                    let text = String::from_utf8_lossy(&head).into_owned();
                    let path = text.split_whitespace().nth(1).unwrap_or("/").split('?').next().unwrap_or("/").to_string();
                    let name = path.trim_start_matches('/');
                    let ok = !name.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '_');
                    let body = if ok { std::fs::read(dir.join(name)).ok() } else { None };
                    let Some(body) = body else {
                        let _ = sock.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await;
                        return;
                    };
                    let kind = if name.ends_with(".m3u8") { "application/vnd.apple.mpegurl" } else { "video/mp2t" };
                    if name.ends_with(".ts") {
                        tokio::time::sleep(delay).await;
                    }
                    let reply = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: {kind}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    if sock.write_all(reply.as_bytes()).await.is_err() {
                        return;
                    }
                    if !text.starts_with("HEAD ") {
                        let _ = sock.write_all(&body).await;
                    }
                    let _ = sock.shutdown().await;
                });
            }
        });
        (port, task, hits)
    }

    /// P17.14 review: a stream yt-dlp hands to its ffmpeg downloader (our
    /// download arguments plus `--downloader m3u8:ffmpeg`), against a loopback HLS
    /// of sixteen segments served one every 2 s. The pinned 2026.08.19 printed
    /// nothing on stdout or stderr until the end (about 34 s); under the
    /// download's own options, scaled to a 16 s idle limit, the growing file
    /// keeps it alive.
    #[tokio::test]
    async fn the_pinned_yt_dlp_on_the_ffmpeg_route_shows_activity() {
        use std::sync::{Arc, Mutex};
        let bin = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../bin");
        let ytdl = omni_core::dependencies::ytdl_exe_in(&bin);
        let ffmpeg = bin.join("ffmpeg.exe");
        if !ytdl.is_file() || !ffmpeg.is_file() {
            eprintln!("WARNING: skipped, no yt-dlp or ffmpeg in {bin:?}");
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let site = tmp.path().join("site");
        std::fs::create_dir_all(&site).unwrap();
        let seg = site.join("seg%02d.ts").to_string_lossy().into_owned();
        let list = site.join("index.m3u8").to_string_lossy().into_owned();
        let made = run(
            &ffmpeg,
            [
                "-hide_banner", "-loglevel", "error",
                "-f", "lavfi", "-i", "testsrc=duration=32:size=320x240:rate=25",
                "-f", "lavfi", "-i", "sine=frequency=1000:duration=32",
                "-c:v", "mpeg2video", "-g", "25", "-c:a", "mp2",
                "-f", "hls", "-hls_time", "2", "-hls_list_size", "0", "-hls_playlist_type", "vod",
                "-hls_segment_filename", seg.as_str(),
                list.as_str(),
            ],
            RunOpts::new(Duration::from_secs(120)),
        )
        .await
        .unwrap();
        assert!(made.success, "{}", made.stderr_tail);
        let (port, server) = serve_dir(site, Duration::from_secs(2)).await;
        let url = format!("http://127.0.0.1:{port}/index.m3u8");
        let dl = Downloader::new(&ytdl, Some(&ffmpeg), &HostPacer::default()).with_egress(loopback_only());

        let dir = tmp.path().join("job");
        std::fs::create_dir_all(&dir).unwrap();
        let mut args = Downloader::build_args(&url, &dir, &dl.own_tools(DownloadOpts::default()));
        let last = args.pop().unwrap();
        args.extend(["--downloader".to_string(), "m3u8:ffmpeg".to_string(), last]);
        // Seen with the pinned tool: `source.mp4.part` appears at 5.2-6.1 s
        // alone and up to 7.2 s while the rest of the lib runs (yt-dlp's own
        // start, then ffmpeg reads the first segments), then grows by 256 KiB
        // at most 4.1 s apart. The limit counts from the start and the folder
        // is sampled every idle/4, so an 8 s limit raced the sample at 8 s
        // that first saw the file (1.1.4 gate). 16 s leaves the first write
        // until 12 s and twice the largest gap; the 32 s stream still stays
        // silent for about twice the limit.
        let idle = Duration::from_secs(16);
        let started = std::time::Instant::now();
        let first_line = Arc::new(Mutex::new(None::<Duration>));
        let sink = first_line.clone();
        let out = run(
            &ytdl,
            args,
            RunOpts::new(Duration::from_secs(120)).with_idle_timeout(idle).with_activity_dir(&dir).on_stdout_line(move |_| {
                sink.lock().unwrap().get_or_insert(started.elapsed());
            }),
        )
        .await
        .unwrap();
        server.abort();
        let first_line = *first_line.lock().unwrap();
        eprintln!("ffmpeg route: elapsed {:.1} s, first stdout line at {first_line:?}, stderr {:?}", out.elapsed.as_secs_f64(), out.stderr_tail);
        if first_line.is_some_and(|t| t < idle) || !out.stderr_tail.is_empty() {
            eprintln!("WARNING: this yt-dlp now prints early on its ffmpeg route; the folder growth was not what kept it alive");
        }
        assert!(out.elapsed > idle, "the download must outlast the idle limit to prove anything: {out:?}");
        assert!(out.success && !out.stalled && !out.timed_out, "{out:?}");
        assert!(printed_path_in_dir(&[dir.join("source.mp4").to_string_lossy().into_owned()], &dir).is_some());
    }

    /// P25.4: a stream with a segment missing is a failure, never a file with a
    /// hole that says its full length. Our own arguments (one retry instead of
    /// ten, or the test waits two minutes) against a loopback HLS, whole and
    /// with its third segment gone, and a live window (no end in its list).
    #[tokio::test]
    async fn the_pinned_yt_dlp_fails_a_stream_with_a_missing_segment() {
        let bin = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../bin");
        let ytdl = omni_core::dependencies::ytdl_exe_in(&bin);
        let ffmpeg = bin.join("ffmpeg.exe");
        if !ytdl.is_file() || !ffmpeg.is_file() {
            eprintln!("WARNING: skipped, no yt-dlp or ffmpeg in {bin:?}");
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let site = tmp.path().join("site");
        std::fs::create_dir_all(&site).unwrap();
        let seg = site.join("seg%02d.ts").to_string_lossy().into_owned();
        let list = site.join("whole.m3u8").to_string_lossy().into_owned();
        let made = run(
            &ffmpeg,
            [
                "-hide_banner", "-loglevel", "error",
                "-f", "lavfi", "-i", "testsrc=duration=12:size=320x240:rate=25",
                "-f", "lavfi", "-i", "sine=frequency=1000:duration=12",
                "-c:v", "mpeg2video", "-g", "25", "-c:a", "mp2",
                "-f", "hls", "-hls_time", "2", "-hls_list_size", "0", "-hls_playlist_type", "vod",
                "-hls_segment_filename", seg.as_str(),
                list.as_str(),
            ],
            RunOpts::new(Duration::from_secs(120)),
        )
        .await
        .unwrap();
        assert!(made.success, "{}", made.stderr_tail);
        let whole = std::fs::read_to_string(&list).unwrap();
        assert!(whole.contains("seg02.ts") && whole.contains("#EXT-X-ENDLIST"), "{whole}");
        std::fs::write(site.join("hole.m3u8"), whole.replace("seg02.ts", "gone.ts")).unwrap();
        let live = whole.replace("#EXT-X-ENDLIST", "").replace("#EXT-X-PLAYLIST-TYPE:VOD", "");
        std::fs::write(site.join("live.m3u8"), live).unwrap();

        let (port, server) = serve_dir(site, Duration::ZERO).await;
        let url = |name: &str| format!("http://127.0.0.1:{port}/{name}");
        let dl = Downloader::new(&ytdl, Some(&ffmpeg), &HostPacer::default()).with_egress(loopback_only());
        let fetch = |name: &'static str| {
            let (dl, url, dir) = (&dl, url(&format!("{name}.m3u8")), tmp.path().join(name));
            async move { dl.download(1, &url, &dir, DownloadOpts::default(), |_| {}).await }
        };
        let file = fetch("whole").await.expect("the whole stream downloads");
        assert!(std::fs::metadata(&file).unwrap().len() > 0);
        // A live list is skipped, never recorded: the flag can end no recording.
        let e = fetch("live").await.unwrap_err();
        assert_eq!(e.downcast_ref::<DownloadError>().map(|d| d.code), Some(ErrorCode::LiveStream), "{e:#}");

        let dir = tmp.path().join("hole");
        std::fs::create_dir_all(&dir).unwrap();
        let hole = url("hole.m3u8");
        let mut args = Downloader::build_args(&hole, &dir, &dl.own_tools(DownloadOpts::default()));
        let last = args.pop().unwrap();
        args.extend(["--fragment-retries".to_string(), "1".to_string(), last]);
        let out = run(&ytdl, args, RunOpts::new(Duration::from_secs(120))).await.unwrap();
        server.abort();
        assert!(!out.success, "a file with a hole passed as a download; stderr {:?}", out.stderr_tail);
        assert!(!out.timed_out, "{out:?}");
        assert_eq!(classify_for_url(&hole, &out.stderr_tail), ErrorCode::Network, "{}", out.stderr_tail);
        assert!(!dir.join("source.mp4").exists(), "the broken file was left as a source");
    }

    /// P25.9: ffmpeg's own words, kept as the installed tools wrote them.
    #[test]
    fn a_lost_segment_is_read_from_ffmpegs_words_and_no_word_of_it_is_kept() {
        let skipped = "[in#0/hls @ 0000019e4e11a4d0] Segment 4 of playlist 0 failed too many times, skipping";
        let cut = "[http @ 000001b8507f6610] Stream ends prematurely at 332760, should be 665520";
        let harmless = "[http @ 0000019e4e7f6a70] HTTP error 404 Not Found";
        let opening = "Error opening input file http://127.0.0.1:1/clip.mp4.";
        let refused = "ERROR: [generic] x: Unable to download webpage: HTTP Error 403: Forbidden";
        let exited = "ERROR: ffmpeg exited with code 1";
        let own = "[download] Got error: 332760 bytes read, 332760 more expected. Giving up after 5 retries";
        assert!(lost_a_segment(&format!("{harmless}\n{skipped}\r\n")));
        assert!(lost_a_segment(&format!("  {cut}\n{harmless}")));
        assert!(!lost_a_segment(&[harmless, opening, refused, exited, own].join("\n")));
        assert!(!lost_a_segment(""));
        // Only ffmpeg's word counts: a title or a page may hold the same words.
        assert!(!lost_a_segment("[generic] Stream ends prematurely @ noon] x\nERROR: Stream ends prematurely"));

        let raw = [
            harmless,
            refused,
            skipped,
            "[hls @ 0000019e4e11a4d0] Opening 'http://127.0.0.1:1/seg04.ts?token=secret' for reading",
            opening,
            "Error opening input files: Server returned 404 Not Found",
            "Error opening output file C:/temp/jobs/7/source.mp4.part.",
            "    Last message repeated 3 times",
            own,
            cut,
            exited,
        ]
        .join("\n");
        assert_eq!(without_ffmpeg_lines(&raw), format!("{refused}\n{own}\n{exited}"));
        assert!(!yt_dlp_words(&raw).contains("http://"), "an address survived");
        assert_eq!(first_error_line(&yt_dlp_words(&raw)), refused);
        // Without ffmpeg's lines, byte for byte what a run kept before.
        for plain in ["", "ERROR: x\r\n", "\nERROR: x\n\nlast"] {
            assert_eq!(yt_dlp_words(plain), plain);
        }
        let long = format!("ERROR: first\n{}ERROR: last", "ά".repeat(8192));
        let kept = yt_dlp_words(&long);
        assert!(kept.len() <= omni_core::process::DEFAULT_STDERR_TAIL_BYTES && kept.ends_with("ERROR: last") && !kept.contains("first"));
    }

    /// P25.9: ffmpeg's warnings, seen now, start no cool-down that yt-dlp's own words would not.
    #[tokio::test]
    async fn an_ffmpeg_warning_is_no_rate_limit_of_the_platform() {
        let url = "https://www.youtube.com/watch?v=abcdefghijk";
        for (stderr, cools) in [
            ("[http @ 0000019e4e7f6a70] HTTP error 429 Too Many Requests\nERROR: ffmpeg exited with code 1", false),
            ("ERROR: [youtube] abcdefghijk: HTTP Error 429: Too Many Requests", true),
        ] {
            let pacer = HostPacer::default();
            let run = || async { Ok(RunOutcome { stderr_tail: stderr.into(), cancelled: false, ..cancelled_before_start() }) };
            paced(&pacer, url, None, None, None, true, run).await.unwrap();
            let next = paced(&pacer, url, None, None, None, true, run).await.unwrap();
            assert_eq!(next.stderr_tail.contains("cooling down"), cools, "{stderr}: {}", next.stderr_tail);
        }
    }

    /// P25.9: the same on yt-dlp's ffmpeg route, where a lost segment ends in
    /// exit 0: a SAMPLE-AES list, which yt-dlp gives to ffmpeg whatever we say
    /// (the key changes nothing in mpeg2video and mp2). Whole it is a file;
    /// with one segment gone, or two in a row (the times then show no gap), it
    /// is a failure that is tried again, and no file stays.
    #[tokio::test]
    async fn the_pinned_yt_dlp_on_the_ffmpeg_route_fails_a_stream_with_a_missing_segment() {
        let bin = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../bin");
        let ytdl = omni_core::dependencies::ytdl_exe_in(&bin);
        let ffmpeg = bin.join("ffmpeg.exe");
        if !ytdl.is_file() || !ffmpeg.is_file() {
            eprintln!("WARNING: skipped, no yt-dlp or ffmpeg in {bin:?}");
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let site = tmp.path().join("site");
        std::fs::create_dir_all(&site).unwrap();
        let seg = site.join("seg%02d.ts").to_string_lossy().into_owned();
        let list = site.join("plain.m3u8").to_string_lossy().into_owned();
        let made = run(
            &ffmpeg,
            [
                "-hide_banner", "-loglevel", "error",
                "-f", "lavfi", "-i", "testsrc=duration=12:size=320x240:rate=25",
                "-f", "lavfi", "-i", "sine=frequency=1000:duration=12",
                "-c:v", "mpeg2video", "-g", "25", "-c:a", "mp2",
                "-f", "hls", "-hls_time", "2", "-hls_list_size", "0", "-hls_playlist_type", "vod",
                "-hls_segment_filename", seg.as_str(),
                list.as_str(),
            ],
            RunOpts::new(Duration::from_secs(120)),
        )
        .await
        .unwrap();
        assert!(made.success, "{}", made.stderr_tail);
        std::fs::write(site.join("k.bin"), [b'0'; 16]).unwrap();
        let key = "#EXT-X-KEY:METHOD=SAMPLE-AES,URI=\"k.bin\",IV=0x00000000000000000000000000000001\n#EXTINF";
        let whole = std::fs::read_to_string(&list).unwrap().replacen("#EXTINF", key, 1);
        assert!(whole.contains("seg02.ts") && whole.contains("seg03.ts") && whole.contains("SAMPLE-AES"), "{whole}");
        let one = whole.replace("seg02.ts", "gone02.ts");
        std::fs::write(site.join("two.m3u8"), one.replace("seg03.ts", "gone03.ts")).unwrap();
        std::fs::write(site.join("one.m3u8"), one).unwrap();
        std::fs::write(site.join("whole.m3u8"), whole).unwrap();

        let (port, server) = serve_dir(site, Duration::ZERO).await;
        let dl = Downloader::new(&ytdl, Some(&ffmpeg), &HostPacer::default()).with_egress(loopback_only());
        let fetch = |name: &'static str| {
            let (dl, url, dir) = (&dl, format!("http://127.0.0.1:{port}/{name}.m3u8"), tmp.path().join(name));
            async move { dl.download(1, &url, &dir, DownloadOpts::default(), |_| {}).await }
        };
        let file = fetch("whole").await.expect("the whole stream downloads");
        assert!(std::fs::metadata(&file).unwrap().len() > 0);
        for name in ["one", "two"] {
            let e = match fetch(name).await {
                Ok(file) => panic!("{name}: a file with a hole passed as a download: {file:?}"),
                Err(e) => e,
            };
            let d = e.downcast_ref::<DownloadError>().expect("a download error");
            assert_eq!(d.code, ErrorCode::Network, "{name}: {}", d.message);
            assert_eq!(d.message, "a segment of the stream never arrived; the video would have a hole", "{name}");
            let left: Vec<_> = std::fs::read_dir(tmp.path().join(name)).unwrap().map(|f| f.unwrap().file_name()).collect();
            assert!(!left.iter().any(|n| n.to_string_lossy().starts_with("source.")), "{name}: left behind {left:?}");
        }
        server.abort();
    }

    /// `path` held open by another program that does not let it be deleted.
    #[cfg(windows)]
    fn hold_open(path: &Path) -> std::fs::File {
        use std::os::windows::fs::OpenOptionsExt;
        // FILE_SHARE_READ | FILE_SHARE_WRITE, no FILE_SHARE_DELETE.
        std::fs::OpenOptions::new().read(true).share_mode(1 | 2).open(path).unwrap()
    }

    /// P25.4: another run of the job still has its source for a moment.
    #[cfg(windows)]
    #[tokio::test]
    async fn a_stale_source_in_use_for_a_second_is_cleared() {
        let dir = tempfile::tempdir().unwrap();
        let stale = dir.path().join("source.mp4");
        std::fs::write(&stale, b"old").unwrap();
        let held = hold_open(&stale);
        let holder = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_secs(1));
            drop(held);
        });
        clear_stale_sources_when_free(dir.path()).await.unwrap();
        assert!(!stale.exists());
        holder.join().unwrap();
    }

    /// P25.4 (job 201): in use for longer, the job waits and tries again; it
    /// was lost as an unexpected error. The clock is the test's, so the wait
    /// costs nothing; yt-dlp is never started with the old file there.
    #[cfg(windows)]
    #[tokio::test(start_paused = true)]
    async fn a_stale_source_that_stays_in_use_is_a_retried_failure() {
        let dir = tempfile::tempdir().unwrap();
        let stale = dir.path().join("source.mp4");
        std::fs::write(&stale, b"old").unwrap();
        let _held = hold_open(&stale);
        let dl = Downloader::new(dir.path().join("no-such-yt-dlp.exe"), None, &HostPacer::default());
        let started = tokio::time::Instant::now();
        let e = dl
            .download(201, "https://video.example/v", dir.path(), DownloadOpts::default(), |_| {})
            .await
            .unwrap_err();
        let waited = started.elapsed();
        let d = e.downcast_ref::<DownloadError>().expect("a download error");
        assert_eq!(d.code, ErrorCode::Network, "{}", d.message);
        assert!(d.code.is_retryable());
        assert!(waited >= STALE_IN_USE_WAIT && waited < STALE_IN_USE_WAIT * 2, "{waited:?}");
        assert!(stale.exists());
    }

    #[test]
    fn only_a_file_in_use_makes_a_failed_clearing_retryable() {
        for (os, want) in [(32, ErrorCode::Network), (5, ErrorCode::PipelineFailed), (3, ErrorCode::PipelineFailed)] {
            assert_eq!(stale_source_code(&std::io::Error::from_raw_os_error(os)), want, "{os}");
        }
        assert_eq!(stale_source_code(&std::io::Error::other("x")), ErrorCode::PipelineFailed);
    }

    #[test]
    fn a_remote_length_is_asked_through_the_proxy_with_the_session_and_no_injected_header() {
        let session = ProbeSession { referer: Some("https://www.portal.example/a"), user_agent: Some("UA"), cookie_header: Some("a=b") };
        let args = remote_length_args("https://cdn.portal.example/a.mp4", "http://127.0.0.1:9", session);
        let after = |f: &str| args.iter().position(|a| a == f).map(|i| args[i + 1].clone());
        assert_eq!(after("-http_proxy").as_deref(), Some("http://127.0.0.1:9"));
        assert_eq!(after("-referer").as_deref(), Some("https://www.portal.example/a"));
        assert!(!args.iter().any(|a| a == "-headers" || a.contains("a=b")), "no cookie: {args:?}");
        assert!(!after("-protocol_whitelist").unwrap().contains("file"));
        assert_eq!(args.last().map(String::as_str), Some("https://cdn.portal.example/a.mp4"));
        let bad = ProbeSession { referer: Some("x\r\nHost: evil"), user_agent: None, cookie_header: Some("a=b\nX: y") };
        let args = remote_length_args("https://cdn.portal.example/a.mp4", "p", bad);
        assert!(!args.iter().any(|a| a.contains("evil") || a.contains("X: y")), "{args:?}");
    }

    /// P22.3: the lengths the article's own players are compared by, with the real tools: a file
    /// (yt-dlp gives it none) and an HLS list; and no answer from an address the egress rule refuses.
    #[tokio::test]
    async fn the_length_of_a_file_and_of_a_manifest_is_read_only_through_the_egress_proxy() {
        let bin = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../bin");
        let (ffmpeg, ffprobe, ytdl) = (bin.join("ffmpeg.exe"), bin.join("ffprobe.exe"), omni_core::dependencies::ytdl_exe_in(&bin));
        if !ffmpeg.is_file() || !ffprobe.is_file() || !ytdl.is_file() {
            eprintln!("WARNING: skipping -- the bin tools are not here");
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let site = tmp.path().join("site");
        std::fs::create_dir_all(&site).unwrap();
        let at = |n: &str| site.join(n).to_string_lossy().into_owned();
        let src = ["-hide_banner", "-loglevel", "error", "-f", "lavfi", "-i", "testsrc=duration=7:size=160x120:rate=25", "-c:v", "mpeg4"];
        for out in [vec![at("clip.mp4")], vec!["-f".into(), "hls".into(), "-hls_list_size".into(), "0".into(), "-hls_playlist_type".into(), "vod".into(), at("index.m3u8")]] {
            let made = run(&ffmpeg, src.iter().map(|s| s.to_string()).chain(out), RunOpts::new(Duration::from_secs(60))).await.unwrap();
            assert!(made.success, "{}", made.stderr_tail);
        }
        let (port, server, hits) = serve_dir_at("127.0.0.1", site, Duration::ZERO).await;
        let url = |n: &str| format!("http://127.0.0.1:{port}/{n}");
        let limit = Duration::from_secs(20);
        let none = ProbeSession::default();
        assert_eq!(remote_length(&ffprobe, &url("clip.mp4"), none, omni_core::net::CidrSet::default(), limit).await, None);
        assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 0, "a refused address was reached");
        let near = |d: Option<f64>| d.is_some_and(|d| (d - 7.0).abs() <= 0.5);
        for n in ["clip.mp4", "index.m3u8"] {
            let d = remote_length(&ffprobe, &url(n), none, loopback_only(), limit).await;
            assert!(near(d), "{n}: {d:?}");
        }
        let dl = Downloader::new(&ytdl, Some(&ffmpeg), &HostPacer::default()).with_egress(loopback_only());
        let a = dl.probe_facts(&url("index.m3u8"), Some(none), 15, Duration::from_secs(60)).await;
        eprintln!("yt-dlp on a VOD manifest: {:?}", a.platform);
        assert!(a.success);
        server.abort();
    }

    /// P22.8: one lost connection no longer leaves a file's length unknown; a file that fails
    /// twice has none, a list of parts is asked once, and the log's reason holds no address.
    #[tokio::test]
    async fn a_plain_files_length_is_asked_once_more() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let bin = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../bin");
        let (ffmpeg, ffprobe) = (bin.join("ffmpeg.exe"), bin.join("ffprobe.exe"));
        if !ffmpeg.is_file() || !ffprobe.is_file() {
            eprintln!("WARNING: skipping -- the bin tools are not here");
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let clip = tmp.path().join("clip.mp4");
        let args = ["-loglevel", "error", "-f", "lavfi", "-i", "testsrc=duration=7:size=160x120:rate=25", "-c:v", "mpeg4", "-movflags", "+faststart", &clip.to_string_lossy()].map(String::from);
        assert!(run(&ffmpeg, args, RunOpts::new(Duration::from_secs(60))).await.unwrap().success);
        let body = std::sync::Arc::new(std::fs::read(&clip).unwrap());
        // The first `refusals` requests get a 503.
        let serve = |refusals: usize| {
            let (body, asked) = (body.clone(), std::sync::Arc::new(AtomicUsize::new(0)));
            let counted = asked.clone();
            async move {
                let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
                let port = listener.local_addr().unwrap().port();
                let task = tokio::spawn(async move {
                    while let Ok((mut sock, _)) = listener.accept().await {
                        let (mut head, mut buf) = (Vec::new(), [0u8; 4096]);
                        while !head.windows(4).any(|w| w == b"\r\n\r\n") {
                            match sock.read(&mut buf).await {
                                Ok(n) if n > 0 => head.extend_from_slice(&buf[..n]),
                                _ => break,
                            }
                        }
                        let ok = counted.fetch_add(1, Ordering::SeqCst) >= refusals;
                        let (status, len) = if ok { ("200 OK", body.len()) } else { ("503 Service Unavailable", 0) };
                        let _ = sock.write_all(format!("HTTP/1.1 {status}\r\nContent-Length: {len}\r\nConnection: close\r\n\r\n").as_bytes()).await;
                        let _ = sock.write_all(&body[..len]).await;
                        let _ = sock.shutdown().await;
                    }
                });
                (port, task, asked)
            }
        };
        let limit = Duration::from_secs(20);
        for (refusals, name, found, least, most) in [(1, "clip.mp4", true, 2, 9), (99, "clip.mp4", false, 2, 2), (99, "index.m3u8", false, 1, 1)] {
            let (port, task, asked) = serve(refusals).await;
            let url = format!("http://127.0.0.1:{port}/{name}?token=secret");
            let d = remote_length(&ffprobe, &url, ProbeSession::default(), loopback_only(), limit).await;
            assert_eq!(d.is_some_and(|d| (d - 7.0).abs() <= 0.5), found, "{refusals} {name}: {d:?}");
            let n = asked.load(Ordering::SeqCst);
            assert!((least..=most).contains(&n), "{refusals} {name}: asked {n} times");
            task.abort();
        }
        let (port, task, _) = serve(99).await;
        let ask = |url: String, allow| {
            let ffprobe = ffprobe.clone();
            async move { ask_remote_length(&ffprobe, &url, ProbeSession::default(), allow, limit).await }
        };
        let url = format!("http://127.0.0.1:{port}/clip.mp4");
        assert_eq!(ask(url.clone(), loopback_only()).await, Err("server error"));
        assert_eq!(ask(url, omni_core::net::CidrSet::default()).await, Err("the egress rule refused it, or its name was not found in time"));
        task.abort();
    }

    /// P18.9 review: on the ffmpeg route the segments go through the run's
    /// proxy too. The playlist is on the admitted 127.0.0.1, its segments on
    /// 127.0.0.2, outside the allow list, and `NO_PROXY` in the daemon's
    /// environment names 127.0.0.2 (ffmpeg honours it even with
    /// `-http_proxy`): no segment request reaches 127.0.0.2. Through
    /// `run_ytdlp`, as every download runs.
    #[tokio::test]
    async fn the_pinned_yt_dlp_on_the_ffmpeg_route_reaches_no_segment_host_the_rule_refuses() {
        let bin = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../bin");
        let ytdl = omni_core::dependencies::ytdl_exe_in(&bin);
        let ffmpeg = bin.join("ffmpeg.exe");
        if !ytdl.is_file() || !ffmpeg.is_file() {
            eprintln!("WARNING: skipped, no yt-dlp or ffmpeg in {bin:?}");
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let site = tmp.path().join("site");
        std::fs::create_dir_all(&site).unwrap();
        let seg = site.join("seg%02d.ts").to_string_lossy().into_owned();
        let list = site.join("index.m3u8").to_string_lossy().into_owned();
        let made = run(
            &ffmpeg,
            [
                "-hide_banner", "-loglevel", "error",
                "-f", "lavfi", "-i", "testsrc=duration=4:size=320x240:rate=25",
                "-c:v", "mpeg2video", "-g", "25",
                "-f", "hls", "-hls_time", "2", "-hls_list_size", "0", "-hls_playlist_type", "vod",
                "-hls_segment_filename", seg.as_str(),
                list.as_str(),
            ],
            RunOpts::new(Duration::from_secs(120)),
        )
        .await
        .unwrap();
        assert!(made.success, "{}", made.stderr_tail);
        let Ok(probe) = tokio::net::TcpListener::bind("127.0.0.2:0").await else {
            eprintln!("WARNING: skipped, 127.0.0.2 cannot be bound here");
            return;
        };
        drop(probe);
        let (seg_port, seg_server, seg_hits) = serve_dir_at("127.0.0.2", site.clone(), Duration::ZERO).await;
        let playlist = std::fs::read_to_string(&list).unwrap();
        let moved: String = playlist
            .lines()
            .map(|l| if l.ends_with(".ts") { format!("http://127.0.0.2:{seg_port}/{l}\n") } else { format!("{l}\n") })
            .collect();
        assert!(moved.contains("http://127.0.0.2:"), "{moved}");
        std::fs::write(&list, moved).unwrap();
        let (port, server, list_hits) = serve_dir_at("127.0.0.1", site, Duration::ZERO).await;
        let url = format!("http://127.0.0.1:{port}/index.m3u8");
        std::env::set_var("NO_PROXY", "127.0.0.2");
        let ffmpeg_route = |dl: &Downloader, job: &str| {
            let dir = tmp.path().join(job);
            std::fs::create_dir_all(&dir).unwrap();
            let mut args = Downloader::build_args(&url, &dir, &dl.own_tools(DownloadOpts::default()));
            let last = args.pop().unwrap();
            args.extend(["--downloader".to_string(), "m3u8:ffmpeg".to_string(), last]);
            args
        };

        // Nothing admitted: neither host is reached.
        let strict = Downloader::new(&ytdl, Some(&ffmpeg), &HostPacer::default()).with_egress(omni_core::net::CidrSet::default());
        let out = strict.run_ytdlp(&url, ffmpeg_route(&strict, "a"), RunOpts::new(Duration::from_secs(120)), None, None).await.unwrap();
        assert!(!out.success, "{out:?}");
        assert_eq!(list_hits.load(std::sync::atomic::Ordering::SeqCst), 0, "the playlist host was reached: {out:?}");
        assert_eq!(seg_hits.load(std::sync::atomic::Ordering::SeqCst), 0, "the segment host was reached: {out:?}");

        // The playlist's host admitted: ffmpeg is started and asks for the segments through the proxy.
        let dl = Downloader::new(&ytdl, Some(&ffmpeg), &HostPacer::default()).with_egress(loopback_only());
        let out = dl.run_ytdlp(&url, ffmpeg_route(&dl, "b"), RunOpts::new(Duration::from_secs(120)), None, None).await.unwrap();
        server.abort();
        seg_server.abort();
        assert!(list_hits.load(std::sync::atomic::Ordering::SeqCst) >= 1, "the admitted playlist was never read: {out:?}");
        assert_eq!(seg_hits.load(std::sync::atomic::Ordering::SeqCst), 0, "a segment host the rule refuses was reached: {out:?}");
        assert!(out.stderr_tail.lines().any(is_ffmpeg_component_line), "not the ffmpeg route: {out:?}");
        assert!(!out.success, "{out:?}");
    }

    /// The pinned yt-dlp knows the four flags by these names: a `--simulate`
    /// of an address that is not a URL (refused at once, no network) ends the
    /// same with them as without. An unknown flag ends otherwise, checked too:
    /// `--version` would not do, it exits 0 even with an unknown flag.
    #[tokio::test]
    async fn the_pinned_yt_dlp_accepts_the_hardening_flags() {
        let bin = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../bin");
        let ytdl = omni_core::dependencies::ytdl_exe_in(&bin);
        let ffmpeg = bin.join("ffmpeg.exe");
        if !ytdl.is_file() || !ffmpeg.is_file() {
            eprintln!("WARNING: skipped, no yt-dlp or ffmpeg in {bin:?}");
            return;
        }
        let simulate = |pre: Vec<String>| {
            let ytdl = ytdl.clone();
            async move {
                let mut args = pre;
                args.extend(["--simulate".to_string(), "omni-not-a-url".to_string()]);
                let o = run(&ytdl, args, RunOpts::new(Duration::from_secs(120))).await.unwrap();
                (o.exit_code, o.stderr_tail)
            }
        };
        let plain = simulate(Vec::new()).await;
        assert!(plain.1.contains("is not a valid URL"), "{plain:?}");
        let hardened = simulate(hardening_args(Some(&ffmpeg))).await;
        assert_eq!(hardened.0, plain.0, "{hardened:?}");
        assert!(hardened.1.contains("is not a valid URL"), "{hardened:?}");
        let unknown = simulate(vec!["--no-such-flag-omni".to_string()]).await;
        assert_ne!(unknown.0, plain.0, "an unknown flag is refused, so the comparison above means something: {unknown:?}");
        assert!(unknown.1.contains("no such option"), "{unknown:?}");
    }

    #[test]
    fn progress_lines_parse_into_percent_speed_and_eta() {
        let p = parse_progress("5242880 10485760 2097152 5").expect("parses");
        assert!((p.percent - 50.0).abs() < 0.01, "{}", p.percent);
        assert_eq!(p.speed, "2.0 MB/s");
        assert_eq!(p.eta, "00:05");
    }

    #[test]
    fn unknown_progress_values_do_not_produce_nonsense() {
        // yt-dlp emits NA for the total until it knows the size; showing 0% is
        // honest, showing NaN% or 100% is not.
        let p = parse_progress("5242880 NA NA NA").expect("parses");
        assert_eq!(p.percent, 0.0);
        assert_eq!(p.speed, "--");
        assert_eq!(p.eta, "--:--");
        assert!(parse_progress("garbage").is_none());
    }

    #[tokio::test]
    async fn the_fallback_scan_ignores_partial_downloads() {
        let dir = tempfile::tempdir().unwrap();
        // A finished small file and a large in-progress one: picking the .part
        // would feed a truncated file to the transcoder.
        tokio::fs::write(dir.path().join("source.mp4"), vec![0u8; 1000])
            .await
            .unwrap();
        tokio::fs::write(dir.path().join("source.mkv.part"), vec![0u8; 500_000])
            .await
            .unwrap();
        tokio::fs::write(dir.path().join("source.ytdl"), vec![0u8; 900_000])
            .await
            .unwrap();

        let found = find_downloaded_file(dir.path()).await.expect("a file");
        assert_eq!(found.file_name().unwrap(), "source.mp4");
    }

    #[tokio::test]
    async fn leftovers_from_an_earlier_owner_are_cleared_before_the_scan() {
        let dir = tempfile::tempdir().unwrap();
        // What a previous owner left behind: a bigger source and a delivered output.
        tokio::fs::write(dir.path().join("source.webm"), vec![0u8; 900_000]).await.unwrap();
        tokio::fs::write(dir.path().join("SOURCE.MP4"), vec![0u8; 800_000]).await.unwrap();
        tokio::fs::write(dir.path().join("7_output.mxf"), vec![0u8; 950_000]).await.unwrap();

        clear_stale_sources(dir.path()).await.unwrap();
        // This run's file arrives (smaller than the stale ones).
        tokio::fs::write(dir.path().join("source.mkv"), vec![0u8; 1000]).await.unwrap();

        let found = find_downloaded_file(dir.path()).await.expect("the fresh file");
        assert_eq!(found.file_name().unwrap(), "source.mkv");
        // Only source.* is cleared; other files are left alone.
        assert!(dir.path().join("7_output.mxf").exists());
    }

    #[tokio::test]
    async fn nothing_is_found_when_the_run_wrote_no_file() {
        let dir = tempfile::tempdir().unwrap();
        tokio::fs::write(dir.path().join("source.webm"), vec![0u8; 900_000]).await.unwrap();
        tokio::fs::write(dir.path().join("7_output.mxf"), vec![0u8; 950_000]).await.unwrap();
        clear_stale_sources(dir.path()).await.unwrap();
        assert!(find_downloaded_file(dir.path()).await.is_none());
    }

    #[tokio::test]
    async fn a_fresh_file_with_an_old_mtime_is_still_found() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("source.mp4");
        std::fs::write(&path, vec![0u8; 1000]).unwrap();
        // yt-dlp can stamp the server's Last-Modified on the download.
        let old = SystemTime::UNIX_EPOCH + Duration::from_secs(1_680_000_000);
        std::fs::File::options().write(true).open(&path).unwrap().set_modified(old).unwrap();

        let found = find_downloaded_file(dir.path()).await.expect("the file");
        assert_eq!(found.file_name().unwrap(), "source.mp4");
    }

    #[test]
    fn the_lexical_fallback_accepts_only_a_direct_child_of_the_output_dir() {
        let root = if cfg!(windows) { Path::new(r"C:\jobs\7") } else { Path::new("/jobs/7") };
        assert!(lexically_directly_inside(&root.join("source.mp4"), root));
        assert!(!lexically_directly_inside(&root.join("sub").join("source.mp4"), root));
        assert!(!lexically_directly_inside(&root.parent().unwrap().join("source.mp4"), root));
        assert!(!lexically_directly_inside(Path::new("source.mp4"), root));
    }

    #[tokio::test]
    async fn the_fallback_scan_ignores_fresh_partial_fragments() {
        let dir = tempfile::tempdir().unwrap();
        tokio::fs::write(dir.path().join("source.mp4.part"), vec![0u8; 1000]).await.unwrap();
        tokio::fs::write(dir.path().join("source.mp4.part-Frag3"), vec![0u8; 1000]).await.unwrap();
        tokio::fs::write(dir.path().join("source.mp4.ytdl"), vec![0u8; 1000]).await.unwrap();

        assert!(find_downloaded_file(dir.path()).await.is_none());
    }

    /// P23.2: the words' line is never a path, whatever a title holds, and a
    /// line that is no use changes nothing. Negative control: `take` without
    /// the marker → the line is among the paths.
    #[test]
    fn the_words_of_a_video_are_never_read_as_its_path() {
        let dir = tempfile::tempdir().unwrap();
        let (real, other) = (dir.path().join("source.mp4"), dir.path().join("other.mp4"));
        std::fs::write(&real, b"x").unwrap();
        std::fs::write(&other, b"x").unwrap();
        let path = real.to_string_lossy().into_owned();
        let line = |title: &str| format!("OMNIWORDS {}", serde_json::json!({ "title": title, "uploader": "Example", "description": null }));
        for title in [
            "Χαλάζι\nστη Μεσαρά".to_string(),
            "a \"quoted\" title | OMNIWORDS {\"title\":\"x\"}\r\nOMNIWORDS {}".to_string(),
            other.to_string_lossy().into_owned(),
            format!("\n{}\n", other.display()),
            "does not pass filter (!is_live & live_status!=?is_upcoming), skipping ..".to_string(),
        ] {
            let words = line(&title);
            assert!(!words.contains('\n'), "JSON keeps it one line");
            for lines in [[path.as_str(), words.as_str()], [words.as_str(), path.as_str()]] {
                let mut p = Printed::default();
                lines.iter().for_each(|l| p.take(l));
                assert_eq!(p.lines, [path.as_str()], "{title}");
                assert_eq!(printed_path_in_dir(&p.lines, dir.path()).as_deref(), Some(real.as_path()));
                assert_eq!(p.said().unwrap().title.as_deref(), Some(title.trim()), "{title}");
            }
        }
        // The last one counts; one missing, broken, empty or over the limit is nothing.
        let mut p = Printed::default();
        assert_eq!(p.said(), None);
        p.take(&line("first"));
        p.take(&line("last"));
        assert_eq!(p.said().unwrap().title.as_deref(), Some("last"));
        for bad in ["OMNIWORDS", "OMNIWORDS NA", "OMNIWORDS {\"title\":\"cut", "OMNIWORDS {}", "OMNIWORDS []", &line(&"x".repeat(70_000))] {
            p.take(bad);
            assert_eq!((p.said(), p.lines.len()), (None, 0), "{}", &bad[..bad.len().min(30)]);
        }
    }

    #[test]
    fn a_printed_path_outside_the_output_dir_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let other = tempfile::tempdir().unwrap();
        let outside = other.path().join("source.mp4");
        std::fs::write(&outside, b"x").unwrap();
        let inside = dir.path().join("source.mp4");
        std::fs::write(&inside, b"x").unwrap();

        let lines = vec![inside.display().to_string(), outside.display().to_string()];
        // The last line is outside, so it is skipped and the inside one wins.
        let got = printed_path_in_dir(&lines, dir.path()).expect("inside file");
        assert_eq!(got.file_name().unwrap(), "source.mp4");
        assert!(got.canonicalize().unwrap().starts_with(dir.path().canonicalize().unwrap()));
        assert!(printed_path_in_dir(&lines[1..], dir.path()).is_none());
    }

    #[test]
    fn the_operator_facing_message_is_the_error_line_not_the_last_line() {
        let stderr = "[youtube] Extracting URL\n\
                      ERROR: [youtube] abc: Private video. Sign in if you've been granted access\n\
                      [debug] Exiting with code 1";
        let msg = first_error_line(stderr);
        assert!(msg.contains("Private video"), "{msg}");
        assert!(!msg.contains("Exiting with code"), "{msg}");
    }
}

#[cfg(test)]
mod platform_probe_tests {
    use super::*;

    #[test]
    fn platform_line_is_parsed() {
        let p = parse_platform_line("154.5|720|False|not_live\n").unwrap();
        assert_eq!((p.duration_secs, p.height, p.live), (Some(154.5), Some(720), false));
        let p = parse_platform_line("NA|NA|True|is_live").unwrap();
        assert_eq!((p.duration_secs, p.height, p.live), (None, None, true));
        assert!(parse_platform_line("90|480|NA|is_upcoming").unwrap().live);
        assert!(!parse_platform_line("90|480|NA|was_live").unwrap().live);
        assert!(parse_platform_line("garbage").is_none());
        assert!(parse_platform_line("").is_none());
    }

    #[test]
    fn the_download_carries_the_live_filter_and_the_skip_message_is_recognised() {
        let args = Downloader::build_args("https://www.youtube.com/watch?v=x", Path::new("out"), &DownloadOpts::default());
        let i = args.iter().position(|a| a == "--match-filters").expect("filter present");
        assert_eq!(args[i + 1], LIVE_FILTER);
        // The real yt-dlp 2026.08.19 line, with our filter in it.
        let real = format!("[download] Some title does not pass filter ({LIVE_FILTER}), skipping ..");
        assert!(skipped_as_live(&[real]));
        // Another filter's skip, or ordinary output, is not ours.
        assert!(!skipped_as_live(&["[download] t does not pass filter (duration>5), skipping ..".to_string()]));
        assert!(!skipped_as_live(&["[download] Destination: x.mp4".to_string()]));
    }

    #[tokio::test]
    async fn an_empty_exit_zero_download_is_live_when_the_probe_says_so() {
        // The real shape (yt-dlp 2026.08.19 on a live YouTube): exit 0, no output, no file.
        let nothing: Vec<String> = Vec::new();
        assert!(empty_download_is_live(&nothing, || async { Some(true) }).await);
        // Control: the probe says it is not live, or cannot say: the plain no-file error stands.
        assert!(!empty_download_is_live(&nothing, || async { Some(false) }).await);
        assert!(!empty_download_is_live(&nothing, || async { None }).await);
        // The skip line alone is enough, without asking.
        let line = format!("[download] t does not pass filter ({LIVE_FILTER}), skipping ..");
        assert!(empty_download_is_live(&[line], || async { panic!("not needed") }).await);
    }

    fn cand(url: &str, held: bool) -> Cand {
        Cand { url: url.to_string(), held, probe_able: is_video_platform(url) }
    }

    const YT_LIVE: &str = "https://www.youtube.com/watch?v=liveliveli1";
    const YT_LIVE2: &str = "https://www.youtube.com/watch?v=liveliveli2";
    const X_POST: &str = "https://x.com/i/status/2";
    const CL: &str = "https://player.glomex.com/integration/1/iframe-player.html?integrationId=i1&playlistId=cl-abc";

    /// The prober of a test: these addresses are live.
    async fn choose(cands: &[Cand], max: usize, live: &[&str]) -> Choice {
        let live: Vec<String> = live.iter().map(|s| s.to_string()).collect();
        choose_primary(cands, max, |u| {
            let l = live.contains(&u);
            async move { if l { Probe::Live } else { Probe::Ok } }
        })
        .await
    }

    #[tokio::test]
    async fn nothing_live_the_first_own_candidate_wins_as_before() {
        let c = [cand(X_POST, false), cand(YT_LIVE, false), cand(CL, true)];
        assert_eq!(choose(&c, 3, &[]).await, Choice::Primary { url: X_POST.into(), live: vec![], dead: vec![] });
        assert_eq!(choose_primary(&[], 3, |_| async { Probe::Unknown }).await, Choice::Nothing);
    }

    #[tokio::test]
    async fn a_live_own_candidate_is_skipped_for_the_next_own_one() {
        // Page scan: [glomex cl-, a LIVE youtube, an x post]: the x post, not the live one.
        let c = [cand(CL, true), cand(YT_LIVE, false), cand(X_POST, false)];
        assert_eq!(choose(&c, 3, &[YT_LIVE]).await, Choice::Primary { url: X_POST.into(), live: vec![YT_LIVE.into()], dead: vec![] });
    }

    #[tokio::test]
    async fn a_held_candidate_is_never_the_fallback_when_every_own_one_is_live() {
        // [youtube LIVE, glomex cl-]: all live, NOT the cl- list.
        let c = [cand(YT_LIVE, false), cand(CL, true)];
        assert_eq!(choose(&c, 3, &[YT_LIVE]).await, Choice::AllLive { live: vec![YT_LIVE.into()] });
        // Sniff path: [in-article youtube LIVE, sidebar youtube, glomex cl-].
        let side = "https://www.youtube.com/watch?v=sIdEbAr0001";
        let c = [cand(YT_LIVE, false), cand(side, true), cand(CL, true)];
        assert_eq!(choose(&c, 3, &[YT_LIVE]).await, Choice::AllLive { live: vec![YT_LIVE.into()] });
    }

    #[tokio::test]
    async fn a_page_with_only_held_candidates_takes_the_first_that_is_not_live() {
        let side = "https://www.youtube.com/watch?v=sIdEbAr0001";
        let c = [cand(YT_LIVE, true), cand(side, true), cand(CL, true)];
        assert_eq!(choose(&c, 3, &[YT_LIVE]).await, Choice::Primary { url: side.into(), live: vec![YT_LIVE.into()], dead: vec![] });
        let c = [cand(YT_LIVE, true), cand(YT_LIVE2, true)];
        assert!(matches!(choose(&c, 3, &[YT_LIVE, YT_LIVE2]).await, Choice::AllLive { .. }));
        // Today's behaviour: a lone held candidate stays the primary, unasked.
        let c = [cand(CL, true)];
        assert_eq!(choose_primary(&c, 3, |_| async { panic!("not asked") }).await, Choice::Primary { url: CL.into(), live: vec![], dead: vec![] });
    }

    #[tokio::test]
    async fn the_probe_budget_is_respected_and_an_unknown_answer_or_a_raw_stream_is_kept() {
        let c: Vec<Cand> = (1..=5).map(|i| cand(&format!("https://www.youtube.com/watch?v=liveliveli{i}"), false)).collect();
        let n = std::cell::Cell::new(0);
        let r = choose_primary(&c, MAX_LIVE_PROBES, |_| {
            n.set(n.get() + 1);
            async { Probe::Live }
        })
        .await;
        assert_eq!(n.get(), MAX_LIVE_PROBES);
        assert!(matches!(r, Choice::Primary { ref url, .. } if *url == c[3].url), "the fourth is taken unasked: {r:?}");
        // Unknown answer keeps the candidate.
        let two = [cand(X_POST, false), cand(YT_LIVE, false)];
        assert_eq!(choose_primary(&two, 3, |_| async { Probe::Unknown }).await, Choice::Primary { url: X_POST.into(), live: vec![], dead: vec![] });
        // A raw stream is taken without a question.
        let raw = [cand("https://cdn.example.com/a.m3u8", false), cand(YT_LIVE, false)];
        assert_eq!(
            choose_primary(&raw, 3, |_| async { panic!("raw streams are not asked") }).await,
            Choice::Primary { url: raw[0].url.clone(), live: vec![], dead: vec![] }
        );
    }

    const JW: &str = "https://cdn.example-player.test/players/clip-1.html";
    const YT: &str = "https://www.youtube.com/watch?v=abcdefghijk";
    const MP4: &str = "https://cdn.example-news.test/2012/clip-720.mp4";
    const MP4_B: &str = "https://cdn.example-news.test/brightcove/clip-16x9.mp4";

    fn all_probed(url: &str, held: bool) -> Cand {
        Cand { url: url.to_string(), held, probe_able: true }
    }

    /// A prober that answers from a table; an address not in it is readable.
    async fn ask(cands: &[Cand], max: usize, answers: &[(&str, Probe)]) -> Choice {
        let table: Vec<(String, Probe)> = answers.iter().map(|(u, p)| (u.to_string(), *p)).collect();
        choose_primary(cands, max, |u| {
            let p = table.iter().find(|(k, _)| *k == u).map(|(_, p)| *p).unwrap_or(Probe::Ok);
            async move { p }
        })
        .await
    }

    #[test]
    fn only_the_four_gone_codes_are_dead_candidates() {
        use ErrorCode::*;
        for dead in [PageNotFound, PrivateOrRemoved, UnsupportedUrl, NoStreamFound] {
            assert!(is_dead_candidate(dead), "{dead}");
        }
        for other in [
            Http403,
            Network,
            LoginRequired,
            GeoBlocked,
            LiveStream,
            DownloadTimeout,
            ExtractTimeout,
            ProbeFailed,
            TranscodeFailed,
            ComplianceFailed,
            DeliveryFailed,
            LowDisk,
            PipelineFailed,
        ] {
            assert!(!is_dead_candidate(other), "{other}");
        }
    }

    #[test]
    fn every_sniffed_candidate_is_probe_able_and_held_follows_the_rule() {
        let streams = vec![JW.to_string(), YT.to_string(), MP4.to_string()];
        let c = sniffed_cands(&streams, |u| u == YT);
        assert!(c.iter().all(|c| c.probe_able), "a raw stream or player page is asked too");
        assert_eq!(c.iter().map(|c| c.held).collect::<Vec<_>>(), [false, true, false]);
        assert_eq!(c[2].url, MP4);
    }

    #[tokio::test]
    async fn a_dead_player_page_and_a_dead_post_are_skipped_for_the_stream_that_plays() {
        // The Guardian shape: [player page 404, YouTube unavailable, mp4 reads].
        let c = [all_probed(JW, false), all_probed(YT, false), all_probed(MP4, false), all_probed(MP4_B, false)];
        let got = ask(&c, MAX_LIVE_PROBES, &[(JW, Probe::Dead(ErrorCode::PageNotFound)), (YT, Probe::Dead(ErrorCode::PrivateOrRemoved))]).await;
        assert_eq!(got, Choice::Primary { url: MP4.into(), live: vec![], dead: vec![JW.into(), YT.into()] });
    }

    #[tokio::test]
    async fn a_held_candidate_is_never_taken_when_every_own_one_is_dead() {
        let c = [all_probed(JW, false), all_probed(YT, true), all_probed(MP4, true)];
        let got = ask(&c, 3, &[(JW, Probe::Dead(ErrorCode::PageNotFound))]).await;
        // One own candidate is the whole tier: dead, so nothing, and not a held one.
        assert_eq!(got, Choice::AllDead { code: ErrorCode::PageNotFound, live: vec![] });
        let two = [all_probed(JW, false), all_probed(MP4_B, false), all_probed(YT, true)];
        assert!(matches!(
            ask(&two, 3, &[(JW, Probe::Dead(ErrorCode::PageNotFound)), (MP4_B, Probe::Dead(ErrorCode::UnsupportedUrl))]).await,
            Choice::AllDead { code: ErrorCode::PageNotFound, .. }
        ));
    }

    #[tokio::test]
    async fn at_most_three_candidates_are_asked_and_an_unknown_answer_keeps_the_candidate() {
        let urls: Vec<String> = (1..=5).map(|i| format!("https://cdn.example-news.test/v{i}.mp4")).collect();
        let c: Vec<Cand> = urls.iter().map(|u| all_probed(u, false)).collect();
        let asked = std::cell::Cell::new(0);
        let got = choose_primary(&c, MAX_LIVE_PROBES, |_| {
            asked.set(asked.get() + 1);
            async { Probe::Dead(ErrorCode::PageNotFound) }
        })
        .await;
        assert_eq!(asked.get(), 3);
        assert!(matches!(got, Choice::Primary { ref url, .. } if *url == urls[3]), "the fourth is taken unasked: {got:?}");
        let two = [all_probed(JW, false), all_probed(MP4, false)];
        assert_eq!(
            ask(&two, 3, &[(JW, Probe::Unknown)]).await,
            Choice::Primary { url: JW.into(), live: vec![], dead: vec![] }
        );
        // A lone candidate is never asked: its download decides.
        let lone = [all_probed(JW, false)];
        assert_eq!(
            choose_primary(&lone, 3, |_| async { panic!("not asked") }).await,
            Choice::Primary { url: JW.into(), live: vec![], dead: vec![] }
        );
    }

    #[tokio::test]
    async fn every_candidate_dead_is_all_dead_with_the_first_code_and_a_live_mix_follows_the_same_rule() {
        let c = [all_probed(JW, false), all_probed(YT, false), all_probed(MP4, false)];
        let dead = |code| Probe::Dead(code);
        let got = ask(&c, 3, &[(JW, dead(ErrorCode::NoStreamFound)), (YT, dead(ErrorCode::PrivateOrRemoved)), (MP4, dead(ErrorCode::PageNotFound))]).await;
        assert_eq!(got, Choice::AllDead { code: ErrorCode::NoStreamFound, live: vec![] });
        // Dead and live with none readable: all dead (the first dead code), the live one listed.
        let got = ask(&c, 3, &[(JW, Probe::Live), (YT, dead(ErrorCode::PrivateOrRemoved)), (MP4, dead(ErrorCode::PageNotFound))]).await;
        assert_eq!(got, Choice::AllDead { code: ErrorCode::PrivateOrRemoved, live: vec![JW.into()] });
        // Only live ones: all live, as before.
        let got = ask(&c, 3, &[(JW, Probe::Live), (YT, Probe::Live), (MP4, Probe::Live)]).await;
        assert!(matches!(got, Choice::AllLive { .. }));
    }

    // ------------------------------------------------------------ pacing (P11.4)

    fn finished(success: bool, stderr: &str) -> Result<RunOutcome> {
        Ok(RunOutcome {
            success,
            exit_code: Some(if success { 0 } else { 1 }),
            stderr_tail: stderr.to_string(),
            cancelled: false,
            ..cancelled_before_start()
        })
    }

    /// Every platform yt-dlp has its own extractor for is paced, under one key per family.
    #[test]
    fn every_video_platform_has_a_pacing_key() {
        for d in VIDEO_PLATFORMS {
            let url = format!("https://{d}/watch?v=1");
            assert!(platform_key(&url).is_some(), "{d}");
            assert!(is_video_platform(&url), "{d}");
        }
    }

    /// A platform link's run holds a turn while it runs; a news page's takes none.
    #[tokio::test(start_paused = true)]
    async fn a_platform_run_takes_a_turn_and_a_news_page_does_not() {
        let pacer = HostPacer::with_jitter(1, Duration::from_secs(8), || Duration::ZERO);
        let p = pacer.clone();
        let o = paced(&pacer, "https://youtu.be/abcdefghijk", None, None, None, false, || async move {
            assert_eq!(p.running("youtube"), 1, "the run did not hold its turn");
            finished(true, "")
        })
        .await
        .unwrap();
        assert!(o.success);
        assert_eq!(pacer.running("youtube"), 0, "the turn outlived the run");
        // The next start on YouTube waits for the gap: the run counted as a start.
        let t0 = tokio::time::Instant::now();
        paced(&pacer, "https://www.youtube.com/watch?v=abcdefghijk", None, None, None, false, || async move { finished(true, "") }).await.unwrap();
        assert_eq!(tokio::time::Instant::now() - t0, Duration::from_secs(8));

        let p = &pacer;
        let t0 = tokio::time::Instant::now();
        for page in ["https://www.news.example/story/1", "https://cdn.news.example/master.m3u8"] {
            paced(&pacer, page, None, None, None, false, || async move {
                for key in ["youtube", "x", "facebook", "instagram", "tiktok", "vimeo", "dailymotion", "streamable"] {
                    assert_eq!(p.running(key), 0, "{page} took a turn on {key}");
                }
                finished(true, "")
            })
            .await
            .unwrap();
        }
        assert_eq!(tokio::time::Instant::now(), t0, "a news page waited for a platform's turn");
    }

    /// The production bot check holds every new YouTube start for two minutes;
    /// an ordinary failure only the gap. Other platforms are not held.
    #[tokio::test(start_paused = true)]
    async fn a_rate_limited_run_holds_the_platform_for_two_minutes() {
        let pacer = HostPacer::with_jitter(1, Duration::from_secs(8), || Duration::ZERO);
        let bot = "ERROR: [youtube] abc123: Sign in to confirm you’re not a bot. Use --cookies-from-browser or --cookies for the authentication.";
        paced(&pacer, "https://youtu.be/abc123", None, None, None, false, || async move { finished(false, bot) }).await.unwrap();
        let t0 = tokio::time::Instant::now();
        paced(&pacer, "https://x.com/a/status/1", None, None, None, false, || async move { finished(true, "") }).await.unwrap();
        assert_eq!(tokio::time::Instant::now(), t0, "another platform was held");
        paced(&pacer, "https://youtu.be/def456", None, None, None, false, || async move { finished(false, "ERROR: Private video") }).await.unwrap();
        assert_eq!(tokio::time::Instant::now() - t0, RATE_LIMIT_COOL_DOWN);
        // An ordinary failure: the next start waits only the gap.
        let t1 = tokio::time::Instant::now();
        paced(&pacer, "https://youtu.be/ghi789", None, None, None, false, || async move { finished(true, "") }).await.unwrap();
        assert_eq!(tokio::time::Instant::now() - t1, Duration::from_secs(8));
    }

    /// A wait cut short by the job's token never starts the run, reads as cancelled,
    /// and is not told as a wait.
    #[tokio::test(start_paused = true)]
    async fn a_cancelled_wait_never_starts_the_run() {
        let pacer = HostPacer::with_jitter(1, Duration::from_secs(8), || Duration::ZERO);
        let _running = pacer.acquire("youtube", &CancellationToken::new()).await.unwrap();
        let cancel = CancellationToken::new();
        let c = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(3)).await;
            c.cancel();
        });
        let told = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let t = told.clone();
        let note: WaitNote = std::sync::Arc::new(move |k, w| t.lock().unwrap().push((k, w)));
        let o = paced(&pacer, "https://youtu.be/abc", Some(&cancel), Some(&note), None, false, || async move { panic!("the run started") }).await.unwrap();
        assert!(o.cancelled && !o.success);
        assert!(told.lock().unwrap().is_empty());
    }

    /// A wait over two seconds is told once, with the key; a shorter one is not.
    #[tokio::test(start_paused = true)]
    async fn a_wait_over_two_seconds_is_told_once_with_its_key() {
        let pacer = HostPacer::with_jitter(1, Duration::from_secs(8), || Duration::ZERO);
        let told = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let t = told.clone();
        let note: WaitNote = std::sync::Arc::new(move |k, w| t.lock().unwrap().push((k, w)));
        paced(&pacer, "https://youtu.be/a", None, Some(&note), None, false, || async move { finished(true, "") }).await.unwrap();
        assert!(told.lock().unwrap().is_empty(), "no wait, nothing told");
        paced(&pacer, "https://youtu.be/b", None, Some(&note), None, false, || async move { finished(true, "") }).await.unwrap();
        assert_eq!(*told.lock().unwrap(), vec![("youtube", Duration::from_secs(8))]);

        let short = HostPacer::with_jitter(1, Duration::from_secs(2), || Duration::ZERO);
        told.lock().unwrap().clear();
        paced(&short, "https://youtu.be/a", None, Some(&note), None, false, || async move { finished(true, "") }).await.unwrap();
        paced(&short, "https://youtu.be/b", None, Some(&note), None, false, || async move { finished(true, "") }).await.unwrap();
        assert!(told.lock().unwrap().is_empty(), "a two-second wait was told");
    }

    /// The downloader's own probe goes through the pacer: a run that could not
    /// even start (no yt-dlp here) still spaced the next YouTube start.
    #[tokio::test(start_paused = true)]
    async fn the_downloaders_probe_is_paced() {
        let dir = tempfile::tempdir().unwrap();
        let pacer = HostPacer::with_jitter(1, Duration::from_secs(8), || Duration::ZERO);
        let dl = Downloader::new(dir.path().join("no-yt-dlp.exe"), None, &pacer);
        assert!(dl.probe("https://youtu.be/abcdefghijk", Duration::from_secs(5)).await.is_err());
        assert!(dl.probe_media("https://www.news.example/story/1", Duration::from_secs(5)).await.is_err());
        let t0 = tokio::time::Instant::now();
        drop(pacer.acquire("youtube", &CancellationToken::new()).await.unwrap());
        assert_eq!(tokio::time::Instant::now() - t0, Duration::from_secs(8));
    }

    /// P23.2: a lookup made only for a name is not started, nor put in line,
    /// while the platform is taken; on a free one it runs (here it fails to
    /// start, which still counts as a start) and a 429 cools the platform.
    #[tokio::test(start_paused = true)]
    async fn an_only_if_free_run_is_not_started_while_the_platform_is_taken() {
        let dir = tempfile::tempdir().unwrap();
        let url = "https://www.instagram.com/reel/EXAMPLE1/";
        let pacer = HostPacer::with_jitter(1, Duration::from_secs(8), || Duration::ZERO);
        let dl = Downloader::new(dir.path().join("no-yt-dlp.exe"), None, &pacer).only_if_free();
        let held = pacer.acquire("instagram", &CancellationToken::new()).await.unwrap();
        tokio::time::sleep(Duration::from_secs(9)).await;
        let t0 = tokio::time::Instant::now();
        let e = dl.probe_info(url, Duration::from_secs(5)).await.unwrap_err();
        assert!(e.contains("no free turn on instagram"), "{e}");
        assert_eq!(tokio::time::Instant::now(), t0, "it waited");
        drop(held);
        let e = dl.probe_info(url, Duration::from_secs(5)).await.unwrap_err();
        assert!(e.contains("could not run yt-dlp"), "{e}");

        tokio::time::sleep(Duration::from_secs(9)).await;
        let limited = paced_if_free(&pacer, url, || async move { finished(false, "ERROR: HTTP Error 429: Too Many Requests") }).await.unwrap();
        assert!(!limited.success);
        assert_eq!(pacer.cooling_down("instagram"), Some(RATE_LIMIT_COOL_DOWN));
    }

    /// A download run on `pacer` started now: progress at `progress` (never
    /// with `None`), the end at `end`, failing with `stderr` when it is not empty.
    fn long_download(
        pacer: &HostPacer,
        progress: Option<Duration>,
        end: Duration,
        stderr: &'static str,
    ) -> (tokio::task::JoinHandle<RunOutcome>, TurnSlot) {
        let turn: TurnSlot = std::sync::Arc::new(std::sync::Mutex::new(None));
        let (p, slot) = (pacer.clone(), turn.clone());
        let task = tokio::spawn(async move {
            let handler = slot.clone();
            paced(&p, "https://www.youtube.com/watch?v=longshow001", None, None, Some(&slot), false, || async move {
                let t0 = tokio::time::Instant::now();
                if let Some(at) = progress {
                    tokio::time::sleep(at).await;
                    // What the stdout handler does with yt-dlp's first progress line.
                    assert!(progress_line("1048576 734003200 2097152.0 349", &handler).is_some());
                }
                tokio::time::sleep_until(t0 + end).await;
                finished(stderr.is_empty(), stderr)
            })
            .await
            .unwrap()
        });
        (task, turn)
    }

    /// When the next YouTube run on `pacer` starts, from now.
    async fn next_start_after(pacer: &HostPacer) -> Duration {
        let t0 = tokio::time::Instant::now();
        let started = std::sync::Arc::new(std::sync::Mutex::new(None));
        let s = started.clone();
        paced(pacer, "https://youtu.be/urgentclip1", None, None, None, false, || async move {
            *s.lock().unwrap() = Some(tokio::time::Instant::now() - t0);
            finished(true, "")
        })
        .await
        .unwrap();
        let at = started.lock().unwrap().expect("the run started");
        at
    }

    /// P11.4: a download gives its turn back at its first progress line. One
    /// that shows progress at 5 s and ends at 300 s lets the next YouTube run
    /// start at max(5 s, gap + jitter), not at 300 s.
    #[tokio::test(start_paused = true)]
    async fn a_download_gives_its_turn_back_at_its_first_progress() {
        let pacer = HostPacer::with_jitter(1, Duration::from_secs(8), || Duration::from_secs(3));
        let (long, _) = long_download(&pacer, Some(Duration::from_secs(5)), Duration::from_secs(300), "");
        tokio::task::yield_now().await;
        assert_eq!(next_start_after(&pacer).await, Duration::from_secs(11), "gap 8 s + jitter 3 s");
        assert!(!long.is_finished(), "the long download is still running");
        assert!(long.await.unwrap().success);
        assert_eq!(pacer.running("youtube"), 0);

        // Gap shorter than the extraction: the progress line decides.
        let pacer = HostPacer::with_jitter(1, Duration::from_secs(2), || Duration::ZERO);
        let (long, _) = long_download(&pacer, Some(Duration::from_secs(5)), Duration::from_secs(300), "");
        tokio::task::yield_now().await;
        assert_eq!(next_start_after(&pacer).await, Duration::from_secs(5));
        long.await.unwrap();
    }

    /// A run that never shows progress (it failed in extraction, or found the
    /// file complete) holds the platform until it ends, and so does a probe.
    #[tokio::test(start_paused = true)]
    async fn a_run_without_progress_and_a_probe_hold_the_turn_to_the_end() {
        let pacer = HostPacer::with_jitter(1, Duration::from_secs(8), || Duration::ZERO);
        let (long, _) = long_download(&pacer, None, Duration::from_secs(300), "ERROR: [youtube] x: Video unavailable");
        tokio::task::yield_now().await;
        assert_eq!(next_start_after(&pacer).await, Duration::from_secs(300));
        assert!(!long.await.unwrap().success);

        let pacer = HostPacer::with_jitter(1, Duration::from_secs(8), || Duration::ZERO);
        let p = pacer.clone();
        let probe = tokio::spawn(async move {
            paced(&p, "https://youtu.be/probe000001", None, None, None, false, || async move {
                tokio::time::sleep(Duration::from_secs(60)).await;
                finished(true, "")
            })
            .await
            .unwrap()
        });
        tokio::task::yield_now().await;
        assert_eq!(next_start_after(&pacer).await, Duration::from_secs(60));
        probe.await.unwrap();
    }

    /// A download refused as a rate limit after it gave its turn back still
    /// holds the platform for the cool-down from its end.
    #[tokio::test(start_paused = true)]
    async fn a_rate_limit_after_the_turn_was_given_back_still_cools_the_platform_down() {
        let pacer = HostPacer::with_jitter(2, Duration::from_secs(8), || Duration::ZERO);
        let bot = "ERROR: [youtube] longshow001: Sign in to confirm you’re not a bot. Use --cookies-from-browser or --cookies";
        let (long, turn) = long_download(&pacer, Some(Duration::from_secs(5)), Duration::from_secs(300), bot);
        tokio::time::sleep(Duration::from_secs(10)).await;
        assert!(turn.lock().unwrap().is_none(), "the turn was not given back at the progress line");
        assert_eq!(pacer.running("youtube"), 0);
        assert!(!long.await.unwrap().success);
        assert_eq!(next_start_after(&pacer).await, RATE_LIMIT_COOL_DOWN);
    }

    /// The turn goes back exactly once: at the progress line, not again at the
    /// end; and a run dropped (cancelled) before or after its progress line
    /// leaves nothing held.
    #[tokio::test(start_paused = true)]
    async fn the_turn_is_given_back_exactly_once_and_never_leaks() {
        let never = CancellationToken::new();
        // Two at a time, one held outside: a second release would take its count too.
        let pacer = HostPacer::with_jitter(2, Duration::ZERO, || Duration::ZERO);
        let outside = pacer.acquire("youtube", &never).await.unwrap();
        let (long, turn) = long_download(&pacer, Some(Duration::from_secs(5)), Duration::from_secs(30), "");
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert_eq!(pacer.running("youtube"), 2);
        tokio::time::sleep(Duration::from_secs(5)).await;
        assert_eq!(pacer.running("youtube"), 1, "given back at the progress line");
        release_turn(&turn);
        assert_eq!(pacer.running("youtube"), 1, "a second release took another run's count");
        long.await.unwrap();
        assert_eq!(pacer.running("youtube"), 1, "released again at the end");
        // The handler's later progress lines change nothing either.
        assert!(progress_line("2097152 734003200 2097152.0 300", &turn).is_some());
        assert_eq!(pacer.running("youtube"), 1);
        drop(outside);
        assert_eq!(pacer.running("youtube"), 0);

        // Dropped between the progress line and the end, and before any progress.
        for progress in [Some(Duration::from_secs(5)), None] {
            let (long, turn) = long_download(&pacer, progress, Duration::from_secs(300), "");
            tokio::time::sleep(Duration::from_secs(10)).await;
            long.abort();
            assert!(long.await.unwrap_err().is_cancelled());
            assert!(turn.lock().unwrap().is_none(), "{progress:?}: the turn was left in its slot");
            assert_eq!(pacer.running("youtube"), 0, "{progress:?}: the turn leaked");
        }
    }

    /// Only a parsed progress line gives the turn back: yt-dlp's "NA" before it
    /// knows the size, or a malformed line, does not.
    #[tokio::test]
    async fn only_a_parsed_progress_line_gives_the_turn_back() {
        let pacer = HostPacer::with_jitter(1, Duration::ZERO, || Duration::ZERO);
        let turn: TurnSlot = std::sync::Arc::new(std::sync::Mutex::new(None));
        *turn.lock().unwrap() = Some(pacer.acquire("youtube", &CancellationToken::new()).await.unwrap());
        assert!(progress_line("NA NA NA NA", &turn).is_none());
        assert!(progress_line("garbage", &turn).is_none());
        assert_eq!(pacer.running("youtube"), 1);
        assert!(progress_line("1024 NA NA NA", &turn).is_some());
        assert_eq!(pacer.running("youtube"), 0);
    }

    /// Review round 1: a caller that is not a job is answered at once during a
    /// cool-down, with a failure that says so and reads as RATE_LIMITED; the
    /// run is never started and the cool-down is not extended. It still waits
    /// through the ordinary gap.
    #[tokio::test(start_paused = true)]
    async fn a_fail_fast_run_is_answered_at_once_during_a_cool_down_and_waits_through_a_gap() {
        let pacer = HostPacer::with_jitter(1, Duration::from_secs(8), || Duration::ZERO);
        pacer.penalize("youtube", RATE_LIMIT_COOL_DOWN);
        let t0 = tokio::time::Instant::now();
        let o = paced(&pacer, "https://youtu.be/abc", None, None, None, true, || async move { panic!("the run started") })
            .await
            .unwrap();
        assert_eq!(tokio::time::Instant::now(), t0, "it waited for the cool-down");
        assert!(!o.success && !o.cancelled && !o.timed_out);
        assert!(o.stderr_tail.contains("youtube is cooling down for 120 s"), "{}", o.stderr_tail);
        assert_eq!(classify_download_error(&o.stderr_tail), ErrorCode::RateLimited);
        assert_eq!(pacer.cooling_down("youtube"), Some(RATE_LIMIT_COOL_DOWN), "the cool-down was extended");

        let fresh = HostPacer::with_jitter(1, Duration::from_secs(8), || Duration::ZERO);
        paced(&fresh, "https://youtu.be/a", None, None, None, true, || async move { finished(true, "") }).await.unwrap();
        let t1 = tokio::time::Instant::now();
        assert!(paced(&fresh, "https://youtu.be/b", None, None, None, true, || async move { finished(true, "") }).await.unwrap().success);
        assert_eq!(tokio::time::Instant::now() - t1, Duration::from_secs(8), "the ordinary gap is waited");
    }

    /// The downloader's own probes: one that is not a job's reports the
    /// cool-down at once (the Test URL, the ladder, the benchmark, the checks);
    /// a job's waits it out.
    #[tokio::test(start_paused = true)]
    async fn a_downloader_that_is_not_a_jobs_reports_a_cool_down_and_a_jobs_waits_it_out() {
        let dir = tempfile::tempdir().unwrap();
        let pacer = HostPacer::with_jitter(1, Duration::from_secs(8), || Duration::ZERO);
        pacer.penalize("youtube", RATE_LIMIT_COOL_DOWN);
        let t0 = tokio::time::Instant::now();
        let e = Downloader::new(dir.path().join("no-yt-dlp.exe"), None, &pacer)
            .probe_info("https://youtu.be/abcdefghijk", Duration::from_secs(30))
            .await
            .unwrap_err();
        assert_eq!(tokio::time::Instant::now(), t0);
        assert!(e.contains("cooling down"), "{e}");
        assert_eq!(classify_download_error(&e), ErrorCode::RateLimited);
        // A job's probe waits the two minutes, then runs (no yt-dlp here: it fails to start).
        let e = Downloader::new(dir.path().join("no-yt-dlp.exe"), None, &pacer)
            .for_a_job()
            .probe_info("https://youtu.be/abcdefghijk", Duration::from_secs(30))
            .await
            .unwrap_err();
        assert_eq!(tokio::time::Instant::now() - t0, RATE_LIMIT_COOL_DOWN);
        assert!(e.contains("could not run yt-dlp"), "{e}");
    }

    /// P17.20c: a downloader that resolves the live yt-dlp starts, at each run,
    /// the build `bin\` holds then: the one-file exe, then the folder build once
    /// it is installed. Neither file runs here, so the spawn error names it.
    #[tokio::test]
    async fn each_run_starts_the_live_yt_dlp_of_bin() {
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path();
        let legacy = bin.join("yt-dlp.exe");
        let folder = bin.join("yt-dlp").join("yt-dlp.exe");
        std::fs::write(&legacy, b"not a program").unwrap();
        let dl = Downloader::new(&legacy, None, &HostPacer::default()).resolving_live_in(Some(bin));
        let url = "https://example.invalid/clip";
        let e = dl.probe_info(url, Duration::from_secs(10)).await.unwrap_err();
        assert!(e.contains(&format!("{legacy:?}")), "the one-file build was not started: {e}");
        // The background install (or a nightly) puts the folder build in place.
        std::fs::create_dir_all(folder.parent().unwrap()).unwrap();
        std::fs::write(&folder, b"not a program either").unwrap();
        let e = dl.probe_info(url, Duration::from_secs(10)).await.unwrap_err();
        assert!(e.contains(&format!("{folder:?}")), "the next run did not start the folder build: {e}");
        // A fixed path (a `ytdl_path` in config.json) stays fixed.
        let fixed = Downloader::new(&legacy, None, &HostPacer::default()).resolving_live_in(None);
        assert_eq!(fixed.ytdl(), legacy);
    }

    /// P11.15a4: a file-locker share's download is logged by its site, never by
    /// a path that carries its key; any other by host and path, never the query.
    #[test]
    fn a_locker_downloads_log_line_names_its_site_only() {
        let onedrive = omni_core::locker::direct_download("https://1drv.ms/v/s!AkExample123").unwrap();
        let said = download_label(&onedrive, Some("1drv.ms"));
        assert_eq!(said, "1drv.ms");
        assert!(download_label(&onedrive, None).contains("u!"), "without the label the path would carry the token");
        let sp = "https://station-my.sharepoint.com/:v:/g/personal/desk/EaBcDeFgHiJ?e=Xy1Zz9&download=1";
        assert_eq!(download_label(sp, Some("sharepoint.com")), "sharepoint.com");
        assert_eq!(download_label("https://news.example/v.mp4?sig=SECRET", None), "news.example/v.mp4");
    }

    /// P11.15a2: a file-locker share's download carries its size limit; any other does not.
    #[test]
    fn a_locker_share_download_carries_its_size_limit() {
        let dir = Path::new("C:/temp/jobs/7");
        let limited = Downloader::build_args("https://www.dropbox.com/s/a/b.mp4?dl=1", dir, &DownloadOpts { max_filesize: Some(20 << 30), ..Default::default() });
        let at = limited.iter().position(|a| a == "--max-filesize").expect("the limit is passed");
        assert_eq!(limited[at + 1], (20u64 << 30).to_string());
        let usual = Downloader::build_args("https://www.youtube.com/watch?v=abc", dir, &DownloadOpts::default());
        assert!(!usual.iter().any(|a| a == "--max-filesize"), "{usual:?}");
        let said = too_big_el(20 << 30);
        assert!(said.contains("20 GB") && said.contains("locker.max_file_gb") && said.contains("«Μεταφόρτωση αρχείου»"), "{said}");
    }

    fn test_session() -> ProbeSession<'static> {
        ProbeSession { referer: Some("https://r.example"), user_agent: Some("UA"), cookie_header: Some("a=1") }
    }

    /// A merged probe's run as `capture` returns it.
    fn facts_run(success: bool, timed_out: bool, stdout: &str, stderr: &str) -> RunOutcome {
        RunOutcome {
            success,
            exit_code: if timed_out { None } else { Some(if success { 0 } else { 1 }) },
            stdout: stdout.to_string(),
            stderr_tail: stderr.to_string(),
            timed_out,
            cancelled: false,
            ..cancelled_before_start()
        }
    }

    fn answer_of(o: RunOutcome) -> ProbeAnswer {
        answer_for("https://www.example.gr/story", o)
    }

    fn answer_for(url: &str, o: RunOutcome) -> ProbeAnswer {
        Downloader::new("yt-dlp", None, &HostPacer::default()).facts_answer(url, &o)
    }

    const FULL_LINE: &str = "154.5|720|False|not_live|NA|twitter|1234\n";

    /// P18.23: the merged line's fields, its first four read as the length probe reads them.
    #[test]
    fn parse_facts_line_reads_six_fields() {
        let (p, post, _) = parse_facts_line(FULL_LINE);
        assert_eq!(p, Some(PlatformInfo { duration_secs: Some(154.5), height: Some(720), live: false }));
        assert_eq!(post, Some(Probed { extractor: "twitter".into(), id: "1234".into() }));
        let (p, post, _) = parse_facts_line("\nNA|NA|NA|NA|NA|youtube|NA\n");
        assert_eq!(p, Some(PlatformInfo { duration_secs: None, height: None, live: false }));
        assert_eq!(post, None, "an id yt-dlp does not know is no post");
        let (_, post, _) = parse_facts_line("10|360|False|not_live|NA|generic|a|b|c");
        assert_eq!(post, Some(Probed { extractor: "generic".into(), id: "a|b|c".into() }), "an id holding `|` stays whole");
        assert_eq!(parse_facts_line("10|360|False|not_live|NA|NA|1234").1, None, "extractor NA is no post");
        assert_eq!(parse_facts_line("154.5|720|False|not_live"), (None, None, None), "the old four-field line is nothing");
        assert_eq!(parse_facts_line(""), (None, None, None));
        assert_eq!(parse_facts_line("garbage"), (None, None, None));
        // Fields 1-4 read exactly as `parse_platform_line` reads them.
        for four in ["154.5|720|False|not_live", "NA|NA|True|is_live", "90|480|NA|is_upcoming", "90|480|NA|was_live", " 12 | -3 |False| not_live "] {
            assert_eq!(parse_facts_line(&format!("{four}|NA|youtube|abc")).0, parse_platform_line(four), "{four}");
        }
    }

    /// P18.29: the count of a post's videos rides in the merged line.
    #[test]
    fn the_merged_line_carries_the_number_of_videos() {
        let (p, post, n) = parse_facts_line("4.266|720|NA|NA|4|twitter|1577719286659006464\n");
        assert_eq!(n, Some(4));
        assert_eq!(p, Some(PlatformInfo { duration_secs: Some(4.266), height: Some(720), live: false }));
        assert_eq!(post, Some(Probed { extractor: "twitter".into(), id: "1577719286659006464".into() }));
        assert_eq!(parse_facts_line("4.266|720|NA|NA|NA|twitter|1").2, None, "one video: yt-dlp says NA");
        assert_eq!(parse_facts_line("4.266|720|NA|NA|0|twitter|1").2, None);
        assert_eq!(parse_facts_line("4.266|720|NA|NA||twitter|1").2, None);
        assert_eq!(parse_facts_line("154.5|720|False|not_live|twitter|1234"), (None, None, None), "the old six-field line is nothing");
        let (_, post, n) = parse_facts_line("10|360|False|not_live|3|generic|a|b|c");
        assert_eq!((post.map(|p| p.id), n), (Some("a|b|c".to_string()), Some(3)), "an id holding `|` stays whole");
    }

    /// P18.29: only yt-dlp's twitter extractor's count is a number of videos to
    /// queue; a real playlist, a single video and a failed probe are not.
    #[test]
    fn a_post_count_is_twitters_only() {
        let ok = |line: &str| answer_of(facts_run(true, false, line, ""));
        assert_eq!(post_count(&ok("4.2|720|NA|NA|4|twitter|1900")), Ok(4));
        assert_eq!(post_count(&ok("4.2|720|NA|NA|NA|twitter|1900")), Ok(1));
        assert_eq!(post_count(&ok("60|1080|False|not_live|50|youtube|abc")), Ok(1), "a real playlist is never counted");
        assert_eq!(post_count(&ok("60|1080|False|not_live|3|NA|NA")), Ok(1));
        assert_eq!(post_count(&answer_of(facts_run(false, false, "", "ERROR: [twitter] 1: This post is unavailable"))), Err(ErrorCode::LoginRequired));
        assert_eq!(post_count(&ProbeAnswer::not_run()), Err(ErrorCode::PipelineFailed));
    }

    /// P18.29: video K of a post is the post's address and `--playlist-items K` in
    /// every yt-dlp run; our fragment never reaches yt-dlp.
    #[test]
    fn an_item_job_asks_yt_dlp_for_its_own_video_of_the_post() {
        let item = "https://x.com/i/status/123#omni-item=3";
        let base = "https://x.com/i/status/123";
        let dl = Downloader::new("yt-dlp", None, &HostPacer::default());
        let table: Vec<(&str, Vec<String>)> = vec![
            ("download", Downloader::build_args(item, Path::new("C:/temp/jobs/7"), &DownloadOpts::default())),
            ("probe", dl.probe_args(item)),
            ("probe_media", dl.probe_media_args(item)),
            ("probe_candidate", dl.probe_candidate_args(item, None, None, None)),
            ("probe_facts", dl.probe_facts_args(item, None, 15)),
            ("probe_info", dl.probe_info_args(item)),
        ];
        for (name, args) in table {
            let i = args.iter().position(|a| a == "--playlist-items").expect(name);
            assert_eq!(args[i + 1], "3", "{name}: {args:?}");
            assert_eq!(args.last().unwrap(), base, "{name}");
            assert!(!args.iter().any(|a| a.contains('#')), "{name}: {args:?}");
        }
        assert_eq!(dl.page_videos_args(item, false).last().unwrap(), base);
        // The same post without our fragment is its first video, as before.
        let plain = Downloader::build_args(base, Path::new("C:/temp/jobs/7"), &DownloadOpts::default());
        let i = plain.iter().position(|a| a == "--playlist-items").unwrap();
        assert_eq!(plain[i + 1], "1");
    }

    /// P25.2: the places of an album's videos; anything else is not known, never a guess.
    #[test]
    fn an_albums_lines_name_the_places_of_its_videos() {
        let album = |positions: &[u32], items: u32| Some(AlbumVideos { positions: positions.to_vec(), items });
        for (stdout, want) in [
            ("1|vp09.00.21.08|F\r\n2|NA|-\r\n3|vp09.00.30.08|F\r\n4|NA|-\r\n", album(&[1, 3], 4)),
            ("01|NA|-\n02|NA|-\n03|avc1.64001f|F\n", album(&[3], 3)),
            // A video whose codec yt-dlp does not know; sound only; a photo.
            ("1|NA|F\n2|NA|-\n", album(&[1], 2)),
            ("1|none|F\n2|avc1.64001f|F\n", album(&[2], 2)),
            ("NA|avc1.64001f|F\n", album(&[1], 1)),
            ("NA|NA|F\n", album(&[1], 1)),
            ("1|NA|-\n2|NA|-\n", album(&[], 2)),
            ("NA|NA|-\n", album(&[], 1)),
            ("\n 1 | avc1.64001f | F \n\n", album(&[1], 1)),
            ("20|avc1.64001f|F", album(&[20], 1)),
            // Not known.
            ("", None),
            ("\n \n", None),
            ("garbage", None),
            ("1|avc1.64001f", None),
            ("1|avc1.64001f|F\ngarbage", None),
            ("NA|avc1.64001f|F\nNA|NA|-", None),
            ("0|avc1.64001f|F", None),
            ("21|avc1.64001f|F", None),
            ("-1|avc1.64001f|F", None),
            ("2|avc1.64001f|F\n1|avc1.64001f|F", None),
            ("1|avc1.64001f|F\n1|avc1.64001f|F", None),
            ("1||F", None),
            ("1|avc1|x", None),
            ("1|avc1|F|F", None),
        ] {
            assert_eq!(parse_album_lines(stdout), want, "{stdout:?}");
        }
    }

    /// P25.2: the album probe asks for every item, photos too, with the jar and the
    /// hardening every other probe has, and never with our fragment.
    #[test]
    fn the_album_probe_asks_for_every_item_of_the_post() {
        let mut dl = Downloader::new("yt-dlp", None, &HostPacer::default());
        dl.deno = Some(PathBuf::from("C:/bin/deno.exe"));
        dl.cookie_jar = Some(PathBuf::from("C:/temp/jar.txt"));
        let post = "https://www.instagram.com/p/AbCdEfGhIj1";
        let want: Vec<String> = [
            "--ignore-config", "--no-plugin-dirs", "--encoding", "utf-8", "--simulate", "--ignore-no-formats-error", "--no-warnings",
            "--playlist-items", "1:20", "--socket-timeout", "15", "--print", "%(playlist_index)s|%(vcodec)s|%(format_id&F|-)s", "--js-runtimes",
            "deno:C:/bin/deno.exe", "--cookies", "C:/temp/jar.txt", post,
        ]
        .map(String::from)
        .to_vec();
        assert_eq!(dl.album_videos_args(post), want);
        assert_eq!(dl.album_videos_args(&format!("{post}#omni-item=3")), want);
        // An album's item is asked of yt-dlp as an X post's is.
        let item = Downloader::build_args(&format!("{post}#omni-item=13"), Path::new("C:/temp/jobs/7"), &DownloadOpts::default());
        let at = item.iter().position(|a| a == "--playlist-items").unwrap();
        assert_eq!((item[at + 1].as_str(), item.last().unwrap().as_str()), ("13", post));
    }

    /// P25.2: an album probe that does not end in time is a passing failure.
    #[cfg(windows)]
    #[tokio::test]
    async fn an_album_probe_that_takes_too_long_is_a_timeout() {
        let dir = tempfile::tempdir().unwrap();
        let shim = dir.path().join("fake-yt-dlp.cmd");
        std::fs::write(&shim, "@echo off\r\n:again\r\ngoto again\r\n").unwrap();
        let dl = Downloader::new(&shim, None, &HostPacer::default());
        let got = dl.album_videos("https://www.instagram.com/p/AbCdEfGhIj1", Duration::from_millis(300)).await;
        assert_eq!(got, Err(ErrorCode::ExtractTimeout));
        assert!(ErrorCode::ExtractTimeout.is_retryable());
    }

    /// P25.2: a known album is asked once in an attempt; an unknown one again.
    #[tokio::test]
    async fn a_known_album_is_asked_once_and_an_unknown_one_again() {
        let cache = ProbeCache::new();
        let runs = &std::sync::atomic::AtomicUsize::new(0);
        let ask = |answer: Result<AlbumVideos, ErrorCode>| {
            cache.album("https://www.instagram.com/p/AbCdEfGhIj1", move || {
                runs.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                std::future::ready(answer)
            })
        };
        let album = AlbumVideos { positions: vec![3], items: 4 };
        assert_eq!(ask(Err(ErrorCode::Network)).await, Err(ErrorCode::Network));
        assert_eq!(ask(Ok(album.clone())).await, Ok(album.clone()));
        assert_eq!(ask(Err(ErrorCode::Network)).await, Ok(album));
        assert_eq!(runs.load(std::sync::atomic::Ordering::SeqCst), 2);
    }

    /// P18.23: each of the three old probes' answers comes out of the one merged run
    /// as it did out of its own: a drift in classification, or a login wall or rate
    /// limit read as something else, fails here.
    #[test]
    fn the_merged_answer_derives_what_each_old_probe_said() {
        let info = |d: Option<f64>, h: Option<u32>, live: bool| Some(PlatformInfo { duration_secs: d, height: h, live });
        let fail = |stderr: &str| answer_of(facts_run(false, false, "", stderr));
        // (case, merged answer, post_has_video, probe_candidate, video_length)
        type Row<'a> = (&'a str, ProbeAnswer, Option<bool>, Probe, Option<PlatformInfo>);
        let rows: Vec<Row<'_>> = vec![
            ("success", answer_of(facts_run(true, false, FULL_LINE, "")), Some(true), Probe::Ok, info(Some(154.5), Some(720), false)),
            ("success, no extractor", answer_of(facts_run(true, false, "154.5|720|False|not_live|NA|NA|NA", "")), None, Probe::Ok, info(Some(154.5), Some(720), false)),
            ("success, no length", answer_of(facts_run(true, false, "NA|720|False|not_live|NA|youtube|abc", "")), Some(true), Probe::Ok, info(None, Some(720), false)),
            ("success, live", answer_of(facts_run(true, false, "NA|NA|True|is_live|NA|youtube|abc", "")), Some(true), Probe::Live, info(None, None, true)),
            (
                "timed out",
                answer_of(facts_run(false, true, "", "ERROR: [twitter] 1: No video could be found in this tweet")),
                None,
                Probe::Unknown,
                None,
            ),
            ("cancelled before start", answer_of(cancelled_before_start()), None, Probe::Unknown, None),
            ("cool-down", answer_of(cooling_down("x.com", Duration::from_secs(30))), None, Probe::Unknown, None),
            ("no video in the tweet", fail("ERROR: [twitter] 1: No video could be found in this tweet"), Some(false), Probe::Dead(ErrorCode::NoStreamFound), None),
            ("login wall", fail("ERROR: [twitter] 1: This post is unavailable"), None, Probe::Unknown, None),
            ("removed", fail("ERROR: [youtube] abc: Private video. Sign in if you've been granted access"), None, Probe::Dead(ErrorCode::PrivateOrRemoved), None),
            ("403", fail("ERROR: unable to download video data: HTTP Error 403: Forbidden"), None, Probe::Unknown, None),
            ("404 page", fail("ERROR: [generic] Unable to download webpage: HTTP Error 404: Not Found"), None, Probe::Dead(ErrorCode::PageNotFound), None),
            ("could not run", ProbeAnswer::not_run(), None, Probe::Unknown, None),
        ];
        for (name, a, video, cand, len) in rows {
            assert_eq!(has_video(&a), video, "{name}: post_has_video");
            assert_eq!(candidate(&a), cand, "{name}: probe_candidate");
            assert_eq!(length(&a), len, "{name}: video_length");
        }
        assert_eq!(fail("ERROR: [twitter] 1: This post is unavailable").code_tail, ErrorCode::LoginRequired);
        assert_eq!(answer_of(cooling_down("x.com", Duration::from_secs(30))).code_tail, ErrorCode::RateLimited);
    }

    /// P25.1: an embedded X post that holds only a link has no video, so it is no
    /// candidate; the same failure on a news page still says nothing.
    #[test]
    fn a_link_only_x_post_probes_as_no_video() {
        let run = || facts_run(false, false, "", "ERROR: Unsupported URL: https://www.example.org/story");
        let post = answer_for("https://x.com/i/status/1900000000000000001", run());
        assert_eq!(has_video(&post), Some(false));
        assert_eq!(candidate(&post), Probe::Dead(ErrorCode::NoStreamFound));
        assert_eq!(has_video(&answer_for("https://www.example.gr/story", run())), None);
        let waits = facts_run(false, false, "", "ERROR: [generic] story: Unable to download webpage: The read operation timed out");
        assert_eq!(has_video(&answer_for("https://x.com/i/status/1900000000000000001", waits)), None, "a passing failure proves nothing");
    }

    /// P21.5 KEY: a probe that succeeded and printed nothing (yt-dlp's Telegram
    /// extractor on a photo post) is "no video"; only a whole, finished run says so.
    #[test]
    fn a_successful_probe_that_printed_nothing_has_no_video() {
        let empty = answer_of(facts_run(true, false, "", ""));
        assert!(!empty.printed);
        assert_eq!(has_video(&empty), Some(false));
        assert_eq!(has_video(&answer_of(facts_run(true, false, "\n  \n", ""))), Some(false), "blank lines are nothing");
        assert_eq!(has_video(&ProbeAnswer { timed_out: true, ..empty.clone() }), None);
        assert_eq!(has_video(&ProbeAnswer { cancelled: true, ..empty.clone() }), None);
        assert_eq!(has_video(&ProbeAnswer { ran: false, ..empty.clone() }), None);
        let post = answer_of(facts_run(true, false, FULL_LINE, ""));
        assert!(post.printed);
        assert_eq!(has_video(&post), Some(true));
        // A line without an extractor is not "nothing": it is still kept.
        assert_eq!(has_video(&answer_of(facts_run(true, false, "154.5|720|False|not_live|NA|NA|NA", ""))), None);
    }

    /// P21.5: a Telegram post is a platform link; look-alike hosts are not.
    #[test]
    fn telegram_posts_are_a_video_platform() {
        assert!(is_video_platform("https://t.me/ExampleChan/1"));
        assert!(is_video_platform("https://telegram.me/x/1"));
        assert!(!is_video_platform("https://not-t.me/x"));
        assert!(!is_video_platform("https://t.me.example.org/x"));
        assert_eq!(crate::pacing::platform_key("https://t.me/ExampleChan/1"), Some("telegram"));
    }

    /// Counts the runs of a fake probe that answers `answer`.
    fn counted(runs: &std::sync::atomic::AtomicUsize, answer: ProbeAnswer) -> impl std::future::Future<Output = ProbeAnswer> + '_ {
        runs.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        async move { answer }
    }

    fn runs_of(r: &std::sync::atomic::AtomicUsize) -> usize {
        r.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// P18.23 KEY: has-video, candidate and length of one post in one attempt are
    /// one yt-dlp run, so the post waits for one turn on the platform, not three.
    #[tokio::test]
    async fn one_run_serves_every_probe_of_a_url_in_an_attempt() {
        let url = "https://x.com/someone/status/1";
        let cache = ProbeCache::new();
        let runs = std::sync::atomic::AtomicUsize::new(0);
        let ok = answer_of(facts_run(true, false, FULL_LINE, ""));
        let a = cache.answer(ProbeCache::key(url, false), || counted(&runs, ok.clone())).await;
        let video = has_video(&a);
        // The candidate probe carries the sniffer's session, which a platform link never gets.
        let a = cache.answer(ProbeCache::key(url, true), || counted(&runs, ok.clone())).await;
        let cand = candidate(&a);
        let a = cache.answer(ProbeCache::key(url, false), || counted(&runs, ok.clone())).await;
        let len = length(&a);
        assert_eq!(runs_of(&runs), 1, "one run for the three asks");
        assert_eq!((video, cand, len), (Some(true), Probe::Ok, Some(PlatformInfo { duration_secs: Some(154.5), height: Some(720), live: false })));
    }

    /// P18.23: only an answer that a probe a few seconds later would repeat is kept.
    #[tokio::test]
    async fn only_deterministic_failures_are_kept() {
        let url = "https://x.com/someone/status/2";
        let fail = |stderr: &str| answer_of(facts_run(false, false, "", stderr));
        let kept = [
            ("login wall", fail("ERROR: [twitter] 2: This post is unavailable")),
            ("404 page", fail("ERROR: [generic] Unable to download webpage: HTTP Error 404: Not Found")),
        ];
        let asked_again = [
            ("rate limited", fail("ERROR: [twitter] 2: HTTP Error 429: Too Many Requests")),
            ("cool-down", answer_of(cooling_down("x.com", Duration::from_secs(30)))),
            ("network", fail("ERROR: [twitter] 2: Unable to download JSON metadata: <urlopen error [Errno 11001] getaddrinfo failed>")),
            ("403", fail("ERROR: unable to download video data: HTTP Error 403: Forbidden")),
            ("timed out", answer_of(facts_run(false, true, "", "ERROR: [twitter] 2: This post is unavailable"))),
            ("cancelled", answer_of(cancelled_before_start())),
            ("could not run", ProbeAnswer::not_run()),
        ];
        assert_eq!(kept[0].1.code_tail, ErrorCode::LoginRequired);
        assert_eq!(kept[1].1.code_tail, ErrorCode::PageNotFound);
        assert_eq!(asked_again[0].1.code_tail, ErrorCode::RateLimited);
        assert_eq!(asked_again[1].1.code_tail, ErrorCode::RateLimited);
        assert_eq!(asked_again[2].1.code_tail, ErrorCode::Network);
        assert_eq!(asked_again[3].1.code_tail, ErrorCode::Http403);
        for (name, answer, expected) in kept.iter().map(|(n, a)| (n, a, 1)).chain(asked_again.iter().map(|(n, a)| (n, a, 2))) {
            let cache = ProbeCache::new();
            let runs = std::sync::atomic::AtomicUsize::new(0);
            for _ in 0..2 {
                cache.answer(ProbeCache::key(url, false), || counted(&runs, answer.clone())).await;
            }
            assert_eq!(runs_of(&runs), expected, "{name}");
        }
    }

    /// P18.23: a raw stream asked with the sniffer's session and without it are two
    /// different yt-dlp commands, so two runs; a platform link gets no session, so one.
    #[tokio::test]
    async fn a_session_probe_and_a_plain_probe_of_a_raw_stream_are_separate() {
        let ok = answer_of(facts_run(true, false, FULL_LINE, ""));
        for (url, expected) in [("https://cdn.example.gr/v.mp4", 2), ("https://x.com/someone/status/3", 1)] {
            let cache = ProbeCache::new();
            let runs = std::sync::atomic::AtomicUsize::new(0);
            cache.answer(ProbeCache::key(url, true), || counted(&runs, ok.clone())).await;
            cache.answer(ProbeCache::key(url, false), || counted(&runs, ok.clone())).await;
            assert_eq!(runs_of(&runs), expected, "{url}");
        }
    }

    /// P18.23: two addresses of one post (a pair `urlnorm`'s own tests prove equal) are one run.
    #[tokio::test]
    async fn two_addresses_of_one_post_share_an_answer() {
        let (a, b) = ("https://twitter.com/user/status/123", "https://x.com/NewsDeskOne/status/123?s=20&t=AbCdEf");
        assert_eq!(omni_core::urlnorm::normalize(a), omni_core::urlnorm::normalize(b));
        let ok = answer_of(facts_run(true, false, FULL_LINE, ""));
        let cache = ProbeCache::new();
        let runs = std::sync::atomic::AtomicUsize::new(0);
        cache.answer(ProbeCache::key(a, false), || counted(&runs, ok.clone())).await;
        cache.answer(ProbeCache::key(b, false), || counted(&runs, ok.clone())).await;
        assert_eq!(runs_of(&runs), 1);
    }

    /// P18.23: an ask dropped half way (MCR's cancel, a lost lease) keeps nothing; the next ask runs.
    #[tokio::test]
    async fn a_dropped_ask_keeps_nothing() {
        let url = "https://x.com/someone/status/4";
        let cache = ProbeCache::new();
        let started = std::sync::atomic::AtomicUsize::new(0);
        tokio::select! {
            biased;
            _ = cache.answer(ProbeCache::key(url, false), || {
                started.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                std::future::pending::<ProbeAnswer>()
            }) => panic!("a pending run never ends"),
            _ = std::future::ready(()) => {}
        }
        assert_eq!(runs_of(&started), 1, "the first ask did start its run");
        let runs = std::sync::atomic::AtomicUsize::new(0);
        let ok = answer_of(facts_run(true, false, FULL_LINE, ""));
        cache.answer(ProbeCache::key(url, false), || counted(&runs, ok.clone())).await;
        assert_eq!(runs_of(&runs), 1, "the dropped ask kept nothing");
    }

    /// P18.23: the merged probe sends the sniffer's session only for a link that is not a
    /// platform's, in the order the candidate probe sends it, with the caller's socket timeout.
    #[test]
    fn the_merged_probe_sends_the_session_as_the_candidate_probe_did() {
        let dl = Downloader::new("yt-dlp", None, &HostPacer::default());
        let stream = "https://cdn.example.gr/v.mp4";
        let session_part = |args: &[String]| -> Vec<String> {
            let from = args.iter().position(|a| a == "--referer").map(|i| i..i + 6);
            from.map(|r| args[r].to_vec()).unwrap_or_default()
        };
        let merged = dl.probe_facts_args(stream, Some(test_session()), 15);
        let old = dl.probe_candidate_args(stream, Some("https://r.example"), Some("UA"), Some("a=1"));
        assert_eq!(session_part(&merged), session_part(&old));
        assert_eq!(session_part(&merged), ["--referer", "https://r.example", "--user-agent", "UA", "--add-header", "Cookie: a=1"]);
        let platform = dl.probe_facts_args("https://x.com/someone/status/1", Some(test_session()), 15);
        assert!(!platform.iter().any(|a| a == "--referer" || a == "--user-agent" || a == "--add-header"), "{platform:?}");
        let plain = dl.probe_facts_args(stream, None, 30);
        assert!(!plain.iter().any(|a| a == "--referer" || a == "--add-header"), "{plain:?}");
        let at = plain.iter().position(|a| a == "--socket-timeout").unwrap();
        assert_eq!(plain[at + 1], "30");
        let at = plain.iter().position(|a| a == "--print").unwrap();
        assert_eq!(plain[at + 1], "%(duration)s|%(height)s|%(is_live)s|%(live_status)s|%(playlist_count)s|%(extractor)s|%(id)s");
    }
}
