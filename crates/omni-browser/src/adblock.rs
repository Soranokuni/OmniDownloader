use anyhow::{Context, Result};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{Arc, OnceLock, RwLock};
use tracing::{info, warn};

/// High-impact default rules embedded at compile-time to guarantee immediate
/// ad & tracker filtering even prior to initial network synchronization.
const EMBEDDED_BASELINE_RULES: &[&str] = &[
    // Major Greek Ad Networks & Trackers
    "exitbee.com",
    "cdn.exitbee.com",
    "orangeclickmedia.com",
    "cdn.orangeclickmedia.com",
    "e-go.gr",
    "ads.e-go.gr",
    "adman.gr",
    "project-agora.com",
    "projectagora.com",
    "liquidmedia.gr",
    "astrack.mediacdn.com",
    "2810.gr",
    "grxchange.gr",
    "x.grxchange.gr",
    "adform.net",
    "adform.com",
    "yieldlove.com",
    "seedtag.com",
    "connatix.com",
    "aniview.com",
    "brid.tv",
    // International Video Ad Networks & Trackers
    "doubleclick.net",
    "securepubads.g.doubleclick.net",
    "googleads.g.doubleclick.net",
    "googlesyndication.com",
    "2mdn.net",
    "gcdn.2mdn.net",
    "teads.tv",
    "teads.com",
    "smartadserver.com",
    "criteo.com",
    "criteo.net",
    "pubmatic.com",
    "rubiconproject.com",
    "taboola.com",
    "outbrain.com",
    "adnxs.com",
    "openx.net",
    "spotxchange.com",
    "spotx.tv",
    "appnexus.com",
    "inmobi.com",
    "advertising.com",
    "amazon-adsystem.com",
    "bidswitch.net",
    "casalemedia.com",
    "revcontent.com",
    "mgid.com",
    "trafficfactory.biz",
    "ad-delivery.net",
    "quantserve.com",
    "scorecardresearch.com",
    "moatads.com",
    "adtech.de",
    "kwikmotion.com",
    "stat.kwikmotion.com",
    "hotjar.com",
    "clarity.ms",
    // Seen serving advertisements on Greek news sites (P22.8)
    "smart-ads.gr",
    "ax-easy.com",
    "banners.otenet.gr",
    "fvcreatives.s3.amazonaws.com",
];

/// Advertising folders of a host that also serves the sites' own media (P22.8):
/// the folder is blocked, never the host.
const EMBEDDED_PATH_RULES: &str = "\
||static.24media.gr/interstitials/
||static.24media.gr/push_down/
";

pub struct AdBlockStats {
    pub total_domains: usize,
    pub hagezi_count: usize,
    pub greek_count: usize,
    pub last_updated: Option<chrono::DateTime<chrono::Local>>,
}

/// UnifiedAdBlocker merges HaGeZi DNS Blocklist (~39,500 domains) with
/// the authoritative Greek AdBlock Filter (kargig/void-gr-filters, ~1,260 domains)
/// into an ultra-fast O(1) in-memory domain suffix trie/hashset.
pub struct UnifiedAdBlocker {
    blocked_domains: RwLock<HashSet<String>>,
    /// Rules for a part of a site, by host (P22.7): they never block the site itself.
    blocked_paths: RwLock<HashMap<String, Vec<PathRule>>>,
    blocked_path_patterns: RwLock<Vec<String>>,
    cache_dir: PathBuf,
    /// Why the last download of each list was refused, in Greek for the `adblock`
    /// line (P18.6); a list taken since has none.
    refused: RwLock<HashMap<&'static str, String>>,
}

static GLOBAL_BLOCKER: OnceLock<Arc<UnifiedAdBlocker>> = OnceLock::new();

impl UnifiedAdBlocker {
    pub fn new(cache_dir: PathBuf) -> Self {
        let mut domains = HashSet::new();
        for &d in EMBEDDED_BASELINE_RULES {
            domains.insert(d.to_lowercase());
        }

        let blocker = Self {
            blocked_domains: RwLock::new(domains),
            blocked_paths: RwLock::new(HashMap::new()),
            blocked_path_patterns: RwLock::new(vec![
                "/ads/".to_string(),
                "/ad/".to_string(),
                "/vast".to_string(),
                "/vpaid".to_string(),
                "preroll".to_string(),
                "midroll".to_string(),
                "postroll".to_string(),
                "creative".to_string(),
                "user-template-uploads".to_string(),
                "web_video_ads".to_string(),
                "/beacon".to_string(),
                "/telemetry".to_string(),
                "/metrics".to_string(),
                "/ping".to_string(),
            ]),
            cache_dir,
            refused: RwLock::new(HashMap::new()),
        };

        blocker.parse_and_insert_rules(EMBEDDED_PATH_RULES);
        // Try loading existing cached files from disk if available
        blocker.load_cached_lists_from_disk();
        blocker
    }

    /// Initialize the process-wide blocker with an **absolute** cache directory
    /// (plan P0.1, defect W-10).
    ///
    /// Must be called once during start-up, before any sniff. The previous
    /// `global()` defaulted to the CWD-relative `data/adblock`, which under the
    /// Windows service resolved to `C:\Windows\System32\data\adblock` — an
    /// unwritable path, so the lists silently never loaded and promotional
    /// streams could reach the watchfolder.
    ///
    /// Calling it a second time keeps the first directory and returns that
    /// instance; the caller is expected to initialize exactly once.
    pub fn init(cache_dir: PathBuf) -> Arc<Self> {
        GLOBAL_BLOCKER
            .get_or_init(|| Arc::new(Self::new(cache_dir)))
            .clone()
    }

    /// Returns the global blocker.
    ///
    /// # Panics
    /// If [`UnifiedAdBlocker::init`] has not been called. This is a programming
    /// error in start-up ordering, and failing loudly at boot is far safer than
    /// silently sniffing with an empty blocklist.
    pub fn global() -> Arc<Self> {
        GLOBAL_BLOCKER
            .get()
            .expect(
                "UnifiedAdBlocker::init(paths.data.join(\"adblock\")) must be called \
                 during start-up before any sniff or adblock command",
            )
            .clone()
    }

    /// Checks whether an arbitrary URL is classified as an advertisement, tracker, or telemetry beacon.
    pub fn is_blocked(&self, url: &str) -> bool {
        let lower = url.to_lowercase();

        // 1. Check non-video asset extensions
        const NON_MEDIA_EXTS: &[&str] = &[
            ".png", ".jpg", ".jpeg", ".gif", ".webp", ".svg", ".css", ".js", ".json", ".woff",
            ".woff2", ".ttf", ".ico", ".otf",
        ];
        if let Some(clean_path) = lower.split('?').next() {
            for ext in NON_MEDIA_EXTS {
                if clean_path.ends_with(ext) {
                    return true;
                }
            }
        }

        // 2. The host and its parent domains against the domain set and the path rules
        if let Some(host) = extract_host(&lower) {
            let domains = self.blocked_domains.read().unwrap();
            let path_rules = self.blocked_paths.read().unwrap();
            let path = path_and_query(&lower);
            let parts: Vec<&str> = host.split('.').collect();
            for i in 0..parts.len().saturating_sub(1) {
                let candidate = parts[i..].join(".");
                if domains.contains(&candidate) || path_rules.get(&candidate).is_some_and(|rules| rules.iter().any(|r| r.matches(path))) {
                    return true;
                }
            }
        }

        // 3. Check path and query patterns
        let patterns = self.blocked_path_patterns.read().unwrap();
        for p in patterns.iter() {
            if lower.contains(p) {
                return true;
            }
        }

        false
    }

    /// Generates top wildcard domain patterns for Chrome CDP `Network.setBlockedURLs`
    /// to abort ad requests before network socket transmission.
    pub fn generate_cdp_blocked_patterns(&self) -> Vec<String> {
        let mut patterns = Vec::new();
        // High-impact ad and telemetry wildcard patterns
        let high_impact = [
            "*exitbee.com*",
            "*orangeclickmedia.com*",
            "*doubleclick.net*",
            "*2mdn.net*",
            "*teads.tv*",
            "*teads.com*",
            "*smartadserver.com*",
            "*criteo.com*",
            "*pubmatic.com*",
            "*rubiconproject.com*",
            "*taboola.com*",
            "*outbrain.com*",
            "*adnxs.com*",
            "*openx.net*",
            "*spotxchange.com*",
            "*appnexus.com*",
            "*inmobi.com*",
            "*grxchange.gr*",
            "*adman.gr*",
            "*ads.e-go.gr*",
            "*project-agora.com*",
            "*astrack.mediacdn.com*",
            "*connatix.com*",
            "*aniview.com*",
            "*brid.tv*",
            "*kwikmotion.com*",
            "*/ads/*",
            "*/vast*",
            "*/vpaid*",
            "*user-template-uploads*",
            "*web_video_ads*",
        ];

        for &p in &high_impact {
            patterns.push(p.to_string());
        }

        patterns
    }

    /// Loads cached HaGeZi and Greek filter files from disk if present.
    fn load_cached_lists_from_disk(&self) {
        let hagezi_file = self.cache_dir.join("hagezi_light.txt");
        let greek_file = self.cache_dir.join("greek_adblock.txt");

        if hagezi_file.exists() {
            if let Ok(content) = std::fs::read_to_string(&hagezi_file) {
                self.parse_and_insert_rules(&content);
                info!("Loaded cached HaGeZi blocklist from {:?}", hagezi_file);
            }
        }

        if greek_file.exists() {
            if let Ok(content) = std::fs::read_to_string(&greek_file) {
                self.parse_and_insert_rules(&content);
                info!("Loaded cached Greek AdBlock list from {:?}", greek_file);
            }
        }
    }

    /// Parses Adblock Plus / uBlock formatted rules (e.g. `||domain.com^` or `domain.com`)
    /// and populates the in-memory domain and pattern sets.
    pub fn parse_and_insert_rules(&self, content: &str) -> usize {
        let rules = parse_rules(content);

        self.blocked_domains.write().unwrap().extend(rules.domains);
        {
            let mut paths = self.blocked_paths.write().unwrap();
            for (host, rule) in rules.paths {
                let of_host = paths.entry(host).or_default();
                // The nightly update brings the same rules again.
                if !of_host.contains(&rule) {
                    of_host.push(rule);
                }
            }
        }
        self.blocked_path_patterns.write().unwrap().extend(rules.patterns);

        rules.count
    }

    /// The cache file of `list`.
    fn cache_file(&self, list: &BlockList) -> PathBuf {
        self.cache_dir.join(list.file)
    }

    /// Take a freshly downloaded `body` of `list` (P18.6): parsed first, and
    /// refused when it looks like an HTML page, is empty, has fewer rules than
    /// the list's floor, or fewer than half of the cached file's rules while
    /// that file is younger than [`STALE_AFTER`] (a list that really shrank is
    /// taken once the cache is that old). An accepted body is written as
    /// `<file>.tmp` and renamed over the cache, then loaded. A refused one
    /// leaves the cache file as it was, and its reason goes on the `adblock`
    /// line. `Ok`: its rule count.
    pub fn accept_list(&self, list: &BlockList, body: &str) -> Result<usize> {
        self.accept_list_at(list, body, std::time::SystemTime::now())
    }

    /// [`Self::accept_list`] at `now` (the cache's age is read against it).
    pub fn accept_list_at(&self, list: &BlockList, body: &str, now: std::time::SystemTime) -> Result<usize> {
        let file = self.cache_file(list);
        let cached = std::fs::read_to_string(&file).ok().map(|c| parse_rules(&c).count);
        let age = std::fs::metadata(&file).and_then(|m| m.modified()).ok().map(|m| now.duration_since(m).unwrap_or_default());
        let count = match judge_list(body, cached, age, list.floor) {
            Ok(n) => n,
            Err(why) => {
                self.refused.write().unwrap_or_else(|p| p.into_inner()).insert(list.name, why.el(list.name));
                anyhow::bail!("{} refused: {why}; the cached list stays", list.name);
            }
        };
        std::fs::create_dir_all(&self.cache_dir).with_context(|| format!("could not create {:?}", self.cache_dir))?;
        let dest = self.cache_file(list);
        let tmp = self.cache_dir.join(format!("{}.tmp", list.file));
        let written = std::fs::write(&tmp, body).and_then(|()| std::fs::rename(&tmp, &dest));
        if let Err(e) = written {
            let _ = std::fs::remove_file(&tmp);
            return Err(anyhow::Error::new(e).context(format!("{} could not be saved as {dest:?}", list.name)));
        }
        self.parse_and_insert_rules(body);
        self.refused.write().unwrap_or_else(|p| p.into_inner()).remove(list.name);
        Ok(count)
    }

    /// The `adblock` health line (P18.6): the age of each cached list, and why a
    /// list's last download was refused. See [`lists_check`] for its colour.
    pub fn health_check(&self, now: std::time::SystemTime, updates: ListUpdates) -> omni_core::health::Check {
        let ages: Vec<(&str, Option<std::time::Duration>)> = BLOCK_LISTS
            .iter()
            .map(|l| {
                let modified = std::fs::metadata(self.cache_file(l)).and_then(|m| m.modified()).ok();
                (l.name, modified.map(|m| now.duration_since(m).unwrap_or_default()))
            })
            .collect();
        let refused: Vec<String> = {
            let r = self.refused.read().unwrap_or_else(|p| p.into_inner());
            BLOCK_LISTS.iter().filter_map(|l| r.get(l.name).cloned()).collect()
        };
        lists_check(&ages, updates, &refused)
    }
}

/// One upstream blocklist and its cache file.
pub struct BlockList {
    pub name: &'static str,
    pub url: &'static str,
    pub file: &'static str,
    /// A download with fewer rules than this is refused (a cut or wrong body).
    pub floor: usize,
}

/// HaGeZi Light (about 54,000 rules on 2026-10-09) and the Greek filter
/// (about 350 network rules); the floors leave a wide margin below both.
pub const BLOCK_LISTS: [BlockList; 2] = [
    BlockList {
        name: "HaGeZi Light",
        url: "https://raw.githubusercontent.com/hagezi/dns-blocklists/main/adblock/light.txt",
        file: "hagezi_light.txt",
        floor: 1_000,
    },
    BlockList { name: "Greek AdBlock", url: "https://www.void.gr/kargig/void-gr-filters.txt", file: "greek_adblock.txt", floor: 20 },
];

/// A cached list older than this turns the `adblock` line amber.
pub const STALE_AFTER: std::time::Duration = std::time::Duration::from_secs(7 * 24 * 60 * 60);

/// Why a downloaded list was refused (P18.6).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Refusal {
    Empty,
    Html,
    /// Fewer rules than the list's floor.
    BelowFloor { count: usize, floor: usize },
    /// Fewer than half of the cached file's rules, while that file is fresh.
    Shrank { count: usize, cached: usize },
}

impl std::fmt::Display for Refusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Empty => write!(f, "the download is empty"),
            Self::Html => write!(f, "the download is an HTML page, not a blocklist"),
            Self::BelowFloor { count, floor } => write!(f, "it has {count} rules, fewer than the {floor} a real list has"),
            Self::Shrank { count, cached } => write!(f, "it has {count} rules, fewer than half of the {cached} cached"),
        }
    }
}

impl Refusal {
    /// The reason for the `adblock` line, in Greek.
    pub fn el(&self, list: &str) -> String {
        let why = match self {
            Self::Empty => "η λήψη ήταν κενή".to_string(),
            Self::Html => "η λήψη ήταν σελίδα HTML, όχι λίστα".to_string(),
            Self::BelowFloor { count, floor } => format!("{count} κανόνες, λιγότεροι από {floor}"),
            Self::Shrank { count, cached } => format!("{count} κανόνες έναντι {cached}"),
        };
        format!("η λίστα {list} απορρίφθηκε: {why}")
    }
}

/// Whether a downloaded list `body` may replace the cached one, which had
/// `cached` rules (`None`: no cache) and is `cache_age` old (`None`: not
/// known). The half-of-the-cache rule holds only while the cache is no older
/// than [`STALE_AFTER`]: a list that really shrank is taken after that, once
/// it passes the HTML and floor checks. `Ok`: the body's rule count.
pub fn judge_list(body: &str, cached: Option<usize>, cache_age: Option<std::time::Duration>, floor: usize) -> std::result::Result<usize, Refusal> {
    let head = body.trim_start();
    if head.is_empty() {
        return Err(Refusal::Empty);
    }
    if head.starts_with('<') {
        return Err(Refusal::Html);
    }
    let count = parse_rules(body).count;
    if count < floor {
        return Err(Refusal::BelowFloor { count, floor });
    }
    let cache_is_stale = cache_age.is_some_and(|a| a > STALE_AFTER);
    if let Some(c) = cached.filter(|c| count.saturating_mul(2) < *c && !cache_is_stale) {
        return Err(Refusal::Shrank { count, cached: c });
    }
    Ok(count)
}

/// Whether the blocklists are updated automatically, for the `adblock` line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ListUpdates {
    /// `adblock_auto_update_nightly` off, or the task disabled: the lists are
    /// what the operator keeps, so their age is only told.
    Off,
    /// On, and no run has been tried yet (a fresh install).
    NotYetRun,
    /// On, and a run has been tried.
    Ran,
}

/// The `adblock` line for each list's name and cache-file age (`None`: no
/// file), with the reasons any last download was refused. With updates off,
/// always green (the ages and reasons told). Otherwise amber when a list is
/// older than [`STALE_AFTER`] or missing; with no list file at all, red only
/// once an update has been tried (amber until the first run: a red line
/// raises an Event Log alert and makes /api/health answer 503).
pub fn lists_check(ages: &[(&str, Option<std::time::Duration>)], updates: ListUpdates, refused: &[String]) -> omni_core::health::Check {
    use omni_core::health::Check;
    let days = |d: std::time::Duration| d.as_secs() / 86_400;
    let said: Vec<String> = ages
        .iter()
        .map(|(name, age)| match age {
            Some(a) => format!("{name}: {} day(s) old", days(*a)),
            None => format!("{name}: no cached list"),
        })
        .chain(refused.iter().cloned())
        .collect();
    let text = said.join("; ");
    if updates == ListUpdates::Off {
        return Check::ok(format!("{text}; the automatic blocklist update is off"));
    }
    if ages.iter().all(|(_, a)| a.is_none()) {
        if updates == ListUpdates::NotYetRun {
            return Check::degraded(format!("{text}; the first blocklist update has not run yet, so only the built-in ad rules are loaded"));
        }
        return Check::down(format!("{text}; only the built-in ad rules are loaded, so ads can be picked up as the video"));
    }
    if ages.iter().any(|(_, a)| a.is_none_or(|a| a > STALE_AFTER)) {
        return Check::degraded(format!("{text}; the nightly blocklist update has not refreshed every list for over 7 days"));
    }
    Check::ok(text)
}

/// What [`parse_rules`] read from a list.
#[derive(Default)]
struct ParsedRules {
    /// The rules taken, path rules included.
    count: usize,
    domains: Vec<String>,
    /// The host of a rule with a path, and that path.
    paths: Vec<(String, PathRule)>,
    /// "banner"/"adserver" lines, looked for anywhere in an address.
    patterns: Vec<String>,
}

/// The part of `||host/path` after the host, in lower case (P22.7): `*` is any
/// run of characters, `^` one separator or the end of the address.
#[derive(Debug, Clone, PartialEq, Eq)]
struct PathRule {
    pattern: String,
    /// The rule ended in `|`: the address must end where the pattern does.
    to_end: bool,
}

impl PathRule {
    /// Whether `path` (with its query, in lower case) starts as the rule says.
    fn matches(&self, path: &str) -> bool {
        let (p, s) = (self.pattern.as_bytes(), path.as_bytes());
        let (mut pi, mut si) = (0, 0);
        // After the last `*`: where its rest starts, and the first byte not yet given to it.
        let mut star: Option<(usize, usize)> = None;
        loop {
            if pi == p.len() && (!self.to_end || si == s.len()) {
                return true;
            }
            if p.get(pi) == Some(&b'*') {
                pi += 1;
                star = Some((pi, si));
                continue;
            }
            if si == s.len() {
                return p[pi..].iter().all(|c| matches!(c, b'*' | b'^'));
            }
            let same = p.get(pi).is_some_and(|c| if *c == b'^' { is_separator(s[si]) } else { *c == s[si] });
            if same {
                pi += 1;
                si += 1;
            } else if let Some((after, from)) = star {
                star = Some((after, from + 1));
                (pi, si) = (after, from + 1);
            } else {
                return false;
            }
        }
    }
}

/// What `^` stands for in a rule: not a letter, a digit or one of `_-.%`.
fn is_separator(b: u8) -> bool {
    b.is_ascii() && !b.is_ascii_alphanumeric() && !matches!(b, b'_' | b'-' | b'.' | b'%')
}

/// A rule about the elements of a page (`##`, `#@#`, `#?#`, `#$#`, `#$?#`), not about addresses.
fn is_cosmetic(line: &str) -> bool {
    line.match_indices('#').any(|(i, _)| line[i + 1..].trim_start_matches(['@', '?', '$']).starts_with('#'))
}

/// `rule` without its `$options`, or `None` when they limit it to requests that
/// are not media, or to some pages: the blocker sees neither the kind of a
/// request nor its page, so such a rule would block too much.
fn without_options(rule: &str) -> Option<&str> {
    let Some((pattern, options)) = rule.rsplit_once('$') else { return Some(rule) };
    if options.contains('/') {
        // The `$` belongs to the path.
        return Some(rule);
    }
    let (mut limited, mut media) = (false, false);
    for option in options.split(',').map(str::trim) {
        match option {
            "" | "third-party" | "3p" | "all" | "popup" | "important" => {}
            "media" | "object" => media = true,
            "image" | "script" | "stylesheet" | "font" | "xmlhttprequest" | "subdocument" | "websocket" | "ping" | "other" => limited = true,
            _ => return None,
        }
    }
    (media || !limited).then_some(pattern)
}

/// Adblock Plus / uBlock rules (`||domain.com^`, `||domain.com/path`,
/// `*.domain.com`, `domain.com`), read without touching the engine. Exceptions
/// (`@@`), element rules and rules for other requests than media are left out.
fn parse_rules(content: &str) -> ParsedRules {
    let mut rules = ParsedRules::default();
    for line in content.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty()
            || trimmed.starts_with('!')
            || trimmed.starts_with('#')
            || trimmed.starts_with('[')
            || trimmed.starts_with("@@")
            || is_cosmetic(trimmed)
        {
            continue;
        }

        // Standard Adblock syntax: ||domain.com^ or ||domain.com/path
        if let Some(rest) = trimmed.strip_prefix("||") {
            let lower = rest.to_lowercase();
            let Some(rule) = without_options(&lower) else { continue };
            let host_end = rule.find(|c: char| !(c.is_alphanumeric() || matches!(c, '.' | '-' | '_'))).unwrap_or(rule.len());
            let (host, tail) = rule.split_at(host_end);
            if host.is_empty() {
                continue;
            }
            if matches!(tail, "" | "^" | "/") {
                rules.domains.push(host.to_string());
            } else if tail.starts_with(['/', '^']) {
                // Never the host alone: that would block the whole site (P22.7).
                let (pattern, to_end) = match tail.strip_suffix('|') {
                    Some(p) => (p, true),
                    None => (tail, false),
                };
                rules.paths.push((host.to_string(), PathRule { pattern: pattern.to_string(), to_end }));
            } else {
                // A port or a wildcard in the host: not supported.
                continue;
            }
            rules.count += 1;
        } else if let Some(rest) = trimmed.strip_prefix("*.") {
            // Wildcard domain syntax: *.domain.com
            rules.domains.push(rest.to_lowercase());
            rules.count += 1;
        } else if !trimmed.contains('/') && !trimmed.contains(' ') && trimmed.contains('.') {
            // Raw domain
            rules.domains.push(trimmed.to_lowercase());
            rules.count += 1;
        } else if trimmed.contains("banner") || trimmed.contains("adserver") {
            rules.patterns.push(trimmed.to_lowercase());
        }
    }
    rules
}

impl UnifiedAdBlocker {
    /// Downloads the latest HaGeZi Light and Greek AdBlock filter lists into
    /// memory, and each one that passes [`Self::accept_list`] replaces its cache
    /// file and is loaded. An error when no list was updated (P18.6), so the
    /// scheduled task is recorded as failed and the `maintenance` line shows it.
    pub async fn update_blocklists(&self) -> Result<AdBlockStats> {
        info!("UnifiedAdBlocker: Initiating blocklist synchronization...");
        let client = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(30))
            .user_agent("OmniDownloader-IngestEngine/1.0")
            .build()?;
        let mut bodies = Vec::new();
        for list in &BLOCK_LISTS {
            let body = match client.get(list.url).send().await {
                Ok(resp) if resp.status().is_success() => resp.text().await.map_err(|e| format!("reading it failed: {}", e.without_url())),
                Ok(resp) => Err(format!("upstream returned HTTP {}", resp.status())),
                Err(e) => Err(format!("download failed: {}", e.without_url())),
            };
            bodies.push(body);
        }
        self.take_downloads(bodies)
    }

    /// [`Self::update_blocklists`] after the downloads: `bodies` in the order of
    /// [`BLOCK_LISTS`], each a body or why there is none.
    pub fn take_downloads(&self, bodies: Vec<std::result::Result<String, String>>) -> Result<AdBlockStats> {
        let mut counts = [0usize; 2];
        let mut problems = Vec::new();
        for (i, (list, body)) in BLOCK_LISTS.iter().zip(bodies).enumerate() {
            let taken = body.map_err(|why| anyhow::anyhow!("{}: {why}", list.name)).and_then(|b| self.accept_list(list, &b));
            match taken {
                Ok(n) => {
                    info!("UnifiedAdBlocker: {} updated successfully ({n} rules)", list.name);
                    counts[i] = n;
                }
                Err(e) => {
                    warn!("UnifiedAdBlocker: {e:#}");
                    problems.push(format!("{e:#}"));
                }
            }
        }
        let total = self.blocked_domains.read().unwrap().len();
        if counts.iter().all(|n| *n == 0) {
            anyhow::bail!("no blocklist was updated ({}); the cached lists stay in use", problems.join("; "));
        }
        info!("UnifiedAdBlocker: Engine active with {total} unique blocked domains across global & Greek lists.");
        Ok(AdBlockStats { total_domains: total, hagezi_count: counts[0], greek_count: counts[1], last_updated: Some(chrono::Local::now()) })
    }

    pub fn stats(&self) -> AdBlockStats {
        let total = self.blocked_domains.read().unwrap().len();
        AdBlockStats {
            total_domains: total,
            hagezi_count: 0,
            greek_count: 0,
            last_updated: None,
        }
    }
}

fn extract_host(url: &str) -> Option<String> {
    let clean = if let Some(stripped) = url.strip_prefix("https://") {
        stripped
    } else if let Some(stripped) = url.strip_prefix("http://") {
        stripped
    } else {
        url
    };

    let host = clean.split('/').next()?.split(':').next()?;
    if host.is_empty() {
        None
    } else {
        Some(host.to_string())
    }
}

/// The path and query of `url` as a path rule reads them: `/` when it has none, no fragment.
fn path_and_query(url: &str) -> &str {
    let rest = url.split_once("://").map_or(url, |(_, r)| r);
    let rest = rest.split('#').next().unwrap_or("");
    rest.find('/').map_or("/", |i| &rest[i..])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_unified_adblocker_baseline_rules() {
        let blocker = UnifiedAdBlocker::new(PathBuf::from("temp/test_adblock"));

        // Global ad domains
        assert!(blocker.is_blocked("https://securepubads.g.doubleclick.net/gampad/ads?env=vp"));
        assert!(blocker.is_blocked("https://s.teads.tv/media/vast.xml"));
        assert!(blocker.is_blocked("https://gcdn.2mdn.net/videoplayback/file.mp4"));

        // Greek-specific ad domains & servers
        assert!(blocker.is_blocked("https://cdn.exitbee.com/user-template-uploads/ad.mp4"));
        assert!(blocker.is_blocked("https://cdn.orangeclickmedia.com/videos/ovp.mp4"));
        assert!(blocker.is_blocked("https://ads.e-go.gr/gbanner/sponsor.png"));
        assert!(blocker.is_blocked("https://astrack.mediacdn.com/ipquery?siteorigin=sportfm"));
        assert!(blocker.is_blocked("https://x.grxchange.gr/videoad/30291?vast=4.2"));

        // Legitimate broadcast CDNs & media hosts
        assert!(!blocker.is_blocked("https://starmotionvod.siliconweb.com/starvod/index.m3u8"));
        assert!(!blocker.is_blocked("https://video.twimg.com/amplify_video/123/pl/master.m3u8"));
        assert!(!blocker.is_blocked("https://videostream.protothema.gr/vod/hls/video.m3u8"));
        assert!(!blocker.is_blocked("https://www.youtube.com/watch?v=sample123"));
        assert!(!blocker.is_blocked("https://player.glomex.com/integration/1/iframe-player.html"));
    }

    /// P22.8: the ad servers and ad folders a check of live news sites found.
    #[test]
    fn the_built_in_rules_name_the_ad_servers_of_greek_news_sites() {
        let b = UnifiedAdBlocker::new(PathBuf::new());
        for ad in [
            "https://cdn.smart-ads.gr/spot.mp4",
            "https://ax-easy.com/v/spot.mp4",
            "https://banners.otenet.gr/spot.mp4",
            "https://fvcreatives.s3.amazonaws.com/spot.mp4",
            "https://static.24media.gr/interstitials/2026/spot.mp4",
            "https://static.24media.gr/push_down/spot.mp4?x=1",
        ] {
            assert!(b.is_blocked(ad), "{ad}");
        }
        for own in [
            "https://static.24media.gr/videos/2026/film.mp4",
            "https://static.24media.gr/videos/interstitials/film.mp4",
            "https://www.24media.gr/push_down/film.mp4",
            "https://www.otenet.gr/film.mp4",
            "https://newsroom.s3.amazonaws.com/film.mp4",
        ] {
            assert!(!b.is_blocked(own), "{own}");
        }
    }

    /// A list body of `n` network rules.
    fn list_of(n: usize) -> String {
        let mut s = String::from("[Adblock Plus 1.1]\n! Title: test list\n");
        for i in 0..n {
            s.push_str(&format!("||ads{i}.example^\n"));
        }
        s
    }

    fn files_in(dir: &std::path::Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(dir).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
        names.sort();
        names
    }

    /// P18.6: an HTML page, a cut body and an empty body are refused, and the
    /// cached file is left exactly as it was.
    #[test]
    fn a_bad_download_never_replaces_the_cached_list() {
        let dir = tempfile::tempdir().unwrap();
        let hagezi = &BLOCK_LISTS[0];
        let cached = list_of(4_000);
        std::fs::write(dir.path().join(hagezi.file), &cached).unwrap();
        let blocker = UnifiedAdBlocker::new(dir.path().to_path_buf());
        let bad = [
            ("html", "<!DOCTYPE html><html><body>Captive portal</body></html>".to_string()),
            ("html after blank lines", "\n\n  <html>".to_string()),
            // Cut short: above the floor, under half of the cache.
            ("truncated", list_of(1_500)),
            ("empty", String::new()),
            ("blank", " \n\n".to_string()),
        ];
        for (what, body) in bad {
            let e = blocker.accept_list(hagezi, &body).unwrap_err();
            assert!(format!("{e:#}").contains("the cached list stays"), "{what}: {e:#}");
            assert_eq!(std::fs::read_to_string(dir.path().join(hagezi.file)).unwrap(), cached, "{what} changed the cache");
            assert_eq!(files_in(dir.path()), vec![hagezi.file.to_string()], "{what} left a file behind");
        }
        // With no cache, the floor still holds.
        let greek = &BLOCK_LISTS[1];
        assert!(blocker.accept_list(greek, &list_of(greek.floor - 1)).is_err());
        assert!(!dir.path().join(greek.file).exists());
    }

    /// P18.6: a good body replaces the cache through `.tmp` + rename, leaves no
    /// `.tmp`, and its rules are loaded.
    #[test]
    fn a_good_download_replaces_the_cache_and_leaves_no_tmp() {
        let dir = tempfile::tempdir().unwrap();
        let hagezi = &BLOCK_LISTS[0];
        std::fs::write(dir.path().join(hagezi.file), list_of(4_000)).unwrap();
        let blocker = UnifiedAdBlocker::new(dir.path().to_path_buf());
        let fresh = format!("{}||fresh-tracker.example^\n", list_of(3_000));
        assert_eq!(blocker.accept_list(hagezi, &fresh).unwrap(), 3_001);
        assert_eq!(std::fs::read_to_string(dir.path().join(hagezi.file)).unwrap(), fresh);
        assert_eq!(files_in(dir.path()), vec![hagezi.file.to_string()], "a .tmp was left");
        assert!(blocker.is_blocked("https://cdn.fresh-tracker.example/x"));
    }

    /// P18.6: when no list updates, the update is an error (the task is failed);
    /// one good list is enough for success.
    #[test]
    fn the_update_fails_only_when_no_list_was_updated() {
        let dir = tempfile::tempdir().unwrap();
        let blocker = UnifiedAdBlocker::new(dir.path().to_path_buf());
        let none = blocker.take_downloads(vec![Err("download failed: offline".into()), Ok("<html>".into())]);
        let e = none.err().expect("both lists failed, yet the update succeeded");
        assert!(format!("{e:#}").contains("no blocklist was updated"), "{e:#}");
        let one = blocker.take_downloads(vec![Err("upstream returned HTTP 503".into()), Ok(list_of(40))]).unwrap();
        assert_eq!((one.hagezi_count, one.greek_count), (0, 40));
    }

    /// P18.6: the `adblock` line: green when fresh, amber when a list is over 7
    /// days old or missing, red only when there is no list at all.
    #[test]
    fn the_adblock_line_reads_the_age_of_each_list() {
        use omni_core::health::Health;
        let day = std::time::Duration::from_secs(86_400);
        let ran = ListUpdates::Ran;
        assert_eq!(lists_check(&[("A", Some(day)), ("B", Some(2 * day))], ran, &[]).state, Health::Ok);
        assert_eq!(lists_check(&[("A", Some(8 * day)), ("B", Some(day))], ran, &[]).state, Health::Degraded);
        assert_eq!(lists_check(&[("A", None), ("B", Some(day))], ran, &[]).state, Health::Degraded);
        let none = lists_check(&[("A", None), ("B", None)], ran, &[]);
        assert_eq!(none.state, Health::Down);
        assert!(none.detail.unwrap().contains("only the built-in ad rules"));
        // Through the files.
        let dir = tempfile::tempdir().unwrap();
        let blocker = UnifiedAdBlocker::new(dir.path().to_path_buf());
        assert_eq!(blocker.health_check(std::time::SystemTime::now(), ran).state, Health::Down);
        for l in &BLOCK_LISTS {
            std::fs::write(dir.path().join(l.file), list_of(l.floor)).unwrap();
        }
        assert_eq!(blocker.health_check(std::time::SystemTime::now(), ran).state, Health::Ok);
        assert_eq!(blocker.health_check(std::time::SystemTime::now() + 8 * day, ran).state, Health::Degraded);
    }

    /// P18.6 review: with the automatic update off (or its task disabled) the
    /// line is never amber or red, only the ages told; a fresh install with no
    /// list yet is amber, not red, until the first update has been tried.
    #[test]
    fn the_adblock_line_is_never_stuck_red_or_amber() {
        use omni_core::health::Health;
        let day = std::time::Duration::from_secs(86_400);
        for ages in [vec![("A", None), ("B", None)], vec![("A", Some(30 * day)), ("B", None)], vec![("A", Some(day)), ("B", Some(day))]] {
            let off = lists_check(&ages, ListUpdates::Off, &[]);
            assert_eq!(off.state, Health::Ok, "{ages:?}");
            assert!(off.detail.unwrap().contains("update is off"));
        }
        let fresh = lists_check(&[("A", None), ("B", None)], ListUpdates::NotYetRun, &[]);
        assert_eq!(fresh.state, Health::Degraded, "a fresh install is red before its first update");
        assert!(fresh.detail.unwrap().contains("has not run yet"));
        assert_eq!(lists_check(&[("A", None), ("B", None)], ListUpdates::Ran, &[]).state, Health::Down);
        // Stale lists with the update on still turn it amber.
        assert_eq!(lists_check(&[("A", Some(8 * day)), ("B", Some(day))], ListUpdates::NotYetRun, &[]).state, Health::Degraded);
    }

    /// Set `path`'s modification time to `age` before now.
    fn aged(path: &std::path::Path, age: std::time::Duration) {
        let f = std::fs::OpenOptions::new().write(true).open(path).unwrap();
        f.set_modified(std::time::SystemTime::now() - age).unwrap();
    }

    /// P18.6 review: a list that really shrinks by more than half is taken once
    /// the cache is older than 7 days; within them it is refused, and the
    /// reason is on the line in Greek.
    #[test]
    fn a_list_that_really_shrank_is_taken_once_the_cache_is_stale() {
        let day = std::time::Duration::from_secs(86_400);
        let hagezi = &BLOCK_LISTS[0];
        let smaller = list_of(4_000);

        // A one-day-old cache of 10,000: the 40 % body is refused, the reason told.
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join(hagezi.file);
        std::fs::write(&file, list_of(10_000)).unwrap();
        aged(&file, day);
        let blocker = UnifiedAdBlocker::new(dir.path().to_path_buf());
        assert!(blocker.accept_list(hagezi, &smaller).is_err(), "a fresh cache's half rule did not hold");
        assert_eq!(parse_rules(&std::fs::read_to_string(&file).unwrap()).count, 10_000);
        let line = blocker.health_check(std::time::SystemTime::now(), ListUpdates::Ran);
        let detail = line.detail.clone().unwrap();
        assert!(detail.contains("η λίστα HaGeZi Light απορρίφθηκε: 4000 κανόνες έναντι 10000"), "{detail}");

        // An eight-day-old cache: the same body is taken, and the reason is gone.
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join(hagezi.file);
        std::fs::write(&file, list_of(10_000)).unwrap();
        aged(&file, 8 * day);
        let blocker = UnifiedAdBlocker::new(dir.path().to_path_buf());
        assert_eq!(blocker.accept_list(hagezi, &smaller).unwrap(), 4_000, "a list that really shrank is refused for ever");
        assert_eq!(std::fs::read_to_string(&file).unwrap(), smaller);
        let line = blocker.health_check(std::time::SystemTime::now(), ListUpdates::Ran);
        assert!(!line.detail.unwrap_or_default().contains("απορρίφθηκε"));

        // The HTML and floor checks still hold for a stale cache.
        assert_eq!(judge_list("<html>", Some(10_000), Some(30 * day), 1_000), Err(Refusal::Html));
        assert_eq!(judge_list(&list_of(500), Some(10_000), Some(30 * day), 1_000), Err(Refusal::BelowFloor { count: 500, floor: 1_000 }));
    }

    #[test]
    fn test_parse_adblock_syntax() {
        let blocker = UnifiedAdBlocker::new(PathBuf::from("temp/test_adblock_parse"));
        let sample = r#"
        ! Title: Sample Adblock
        ||bad-ad-server.com^
        ||greek-tracker.gr/api
        *.wildcard-ad.net
        clean-banner-domain.org
        "#;

        let count = blocker.parse_and_insert_rules(sample);
        assert_eq!(count, 4);

        assert!(blocker.is_blocked("https://sub.bad-ad-server.com/banner.js"));
        assert!(blocker.is_blocked("https://greek-tracker.gr/api/collect"));
        assert!(blocker.is_blocked("https://sub.wildcard-ad.net/pixel.gif"));
        assert!(blocker.is_blocked("https://clean-banner-domain.org/ad"));
    }

    /// A blocker with the built-in rules and `rules`, and no list on disk.
    fn blocker_with(rules: &str) -> UnifiedAdBlocker {
        let blocker = UnifiedAdBlocker::new(PathBuf::new());
        blocker.parse_and_insert_rules(rules);
        blocker
    }

    /// P22.7, the defect: one old banner rule of a news site made every address
    /// of that site an advertisement, its own videos with it.
    #[test]
    fn a_banner_rule_of_a_news_site_leaves_its_own_videos_alone() {
        let b = blocker_with("||news.example/flash/banners/2015/06/\n||ad-network.example^\n");
        for own in [
            "https://news.example/uploads/video.mp4",
            "https://www.news.example/uploads/video.mp4",
            "https://cdn.news.example:8443/hls/master.m3u8",
            "https://news.example/",
            "https://news.example",
            // The rule's path further on in the address is another path.
            "https://news.example/uploads/flash/banners/2015/06/video.mp4",
        ] {
            assert!(!b.is_blocked(own), "{own}");
        }
        for ad in [
            "https://news.example/flash/banners/2015/06/spot.mp4",
            "https://www.news.example/flash/banners/2015/06/spot.mp4?x=1",
            "http://news.example:8080/Flash/Banners/2015/06/spot.mp4",
            // A whole-domain rule blocks as before.
            "https://ad-network.example/uploads/video.mp4",
            "https://eu.ad-network.example/uploads/video.mp4",
        ] {
            assert!(b.is_blocked(ad), "{ad}");
        }
        assert!(!b.is_blocked("https://othernews.example/flash/banners/2015/06/spot.mp4"));
    }

    /// P22.7: which rules without a path block the whole domain.
    #[test]
    fn only_a_rule_for_all_or_media_requests_blocks_a_whole_domain() {
        let table = [
            ("||h.example^", true),
            ("||h.example", true),
            ("||H.Example/", true),
            ("||h.example^$third-party", true),
            ("||h.example$third-party", true),
            ("||h.example^$all", true),
            ("||h.example^$popup", true),
            ("||h.example^$important", true),
            ("||h.example^$media", true),
            ("||h.example^$object,third-party", true),
            ("||h.example^$image,media", true),
            ("||h.example^$document", false),
            ("||h.example^$image", false),
            ("||h.example^$script,third-party", false),
            ("||h.example^$domain=site.example", false),
            ("||h.example^$media,domain=site.example", false),
            ("||h.example^$~third-party", false),
            ("||h.example^$~media", false),
            ("||h.example^$badfilter", false),
            ("||h.example^$important,image", false),
            ("@@||h.example^", false),
            ("h.example##.advert", false),
            ("h.example#@#.advert", false),
            ("h.example#?#.advert:has(.x)", false),
            ("h.example#$#.advert{top:0}", false),
            ("*.h.example", true),
            ("h.example", true),
        ];
        let builtin = blocker_with("").blocked_domains.read().unwrap().len();
        for (rule, blocked) in table {
            let b = blocker_with(rule);
            for url in ["https://h.example/uploads/video.mp4", "https://cdn.h.example/uploads/video.mp4"] {
                assert_eq!(b.is_blocked(url), blocked, "{rule} on {url}");
            }
            let stored = b.blocked_domains.read().unwrap().len() - builtin;
            assert_eq!(stored, usize::from(blocked), "{rule} is stored as a string that matches nothing");
        }
    }

    /// P22.7: how a rule's path is matched.
    #[test]
    fn a_path_rule_blocks_only_the_addresses_it_describes() {
        let table = [
            ("||h.example/spots/", "/spots/a.mp4", true),
            ("||h.example/spots/", "/spots", false),
            ("||h.example/spot", "/spots/a.mp4", true),
            ("||h.example/play?kind=spot", "/play?kind=spot&n=1", true),
            ("||h.example/play?kind=spot", "/play?kind=news", false),
            ("||h.example/*/spots/", "/2026/12/spots/a.mp4", true),
            ("||h.example/*/spots/", "/2026/12/news/a.mp4", false),
            ("||h.example/files/*.mp4|", "/files/a.mp4.b.mp4", true),
            ("||h.example/files/*.mp4|", "/files/a.mp4?t=1", false),
            ("||h.example/files/a|", "/files/a", true),
            ("||h.example/files/a|", "/files/ab", false),
            ("||h.example/spot^", "/spot", true),
            ("||h.example/spot^", "/spot/a.mp4", true),
            ("||h.example/spot^", "/spot?a", true),
            ("||h.example/spot^", "/spotlight/a.mp4", false),
            ("||h.example/spot^", "/spot-news/a.mp4", false),
            ("||h.example/spot^", "/spot_1.mp4", false),
            ("||h.example/spot^", "/spot.mp4", false),
            ("||h.example/spot^", "/spot%20.mp4", false),
            ("||h.example/*^b^|", "/a/b/c/b", true),
            ("||h.example^spots/", "/spots/a.mp4", true),
            ("||h.example/spots/$third-party", "/spots/a.mp4", true),
            ("||h.example/spots/$media", "/spots/a.mp4", true),
            ("||h.example/spots/*$image", "/spots/a.mp4", false),
            ("||h.example/spots/$script,domain=site.example", "/spots/a.mp4", false),
            ("||h.example/spots/$subdocument", "/spots/a.mp4", false),
            ("@@||h.example/spots/", "/spots/a.mp4", false),
        ];
        for (rule, path, blocked) in table {
            let b = blocker_with(rule);
            for host in ["h.example", "www.h.example"] {
                assert_eq!(b.is_blocked(&format!("https://{host}{path}")), blocked, "{rule} on {host}{path}");
                assert!(!b.is_blocked(&format!("https://{host}/uploads/own.mp4")), "{rule} blocks all of {host}");
            }
        }
    }

    /// P22.7: path rules count, so a list keeps its floor; the rules that are not
    /// used do not; and the nightly update does not store a rule again.
    #[test]
    fn path_rules_count_and_are_stored_once() {
        let b = blocker_with("");
        let list = "||a.example^\n||b.example/spots/\n||b.example/ban/\n@@||b.example/x/\nb.example##.ad\n||b.example/i/$image\n";
        assert_eq!(b.parse_and_insert_rules(list), 3);
        assert_eq!(b.parse_and_insert_rules(list), 3);
        assert_eq!(b.blocked_paths.read().unwrap()["b.example"].len(), 2);
    }
}
