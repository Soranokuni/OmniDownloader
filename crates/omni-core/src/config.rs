use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

use crate::paths::AppPaths;

/// The full-extraction prompt the LLM used before the deterministic parser
/// (plan P4.3). Kept for `llm.mode = primary`, which is not implemented yet;
/// nothing reads it today.
pub const DEFAULT_SYSTEM_PROMPT: &str =r#"You are a broadcast automation parsing engine for a Greek newsroom. Analyze the email and extract video asset links into a strict JSON array.

=== FEW-SHOT EXAMPLES ===

EXAMPLE 1 — Simple single-link numbered section:
Input:
"1.
Πάνω από 1 εκατ. φίλαθλοι των Knicks στην παρέλαση του NBA
https://www.lifo.gr/now/sport/eimaste-oloi-mia-oikogeneia-pano-apo-1-ekat-filathloi-ton-knicks-stin-parelasi-ton
ΓΙΑ ΠΛΑΝΑ: https://www.youtube.com/watch?v=mOMyiwJCX6I"
Output:
{
  "journalist_surname": "PAPADAKI",
  "jobs": [
    {"url": "https://www.youtube.com/watch?v=mOMyiwJCX6I", "index_str": "1", "keyword": "KNICKS", "confidence": 1.0}
  ]
}

EXAMPLE 2 — Multi-link section with sub-indexing:
Input:
"4.
Στο Ρεκόρ Γκίνες ο «Τζόναθαν» ως το γηραιότερο χερσαίο ζώο στον κόσμο
https://www.lifo.gr/now/world/rekor-gkines-i-194hroni-helona-tzonathan-einai-giraiotero-hersaio-zoo-ston-kosmo
ΓΙΑ ΠΛΑΝΑ: https://www.youtube.com/watch?v=aO8YWYaNoew&t=50s"
Output:
{
  "journalist_surname": "PAPADAKI",
  "jobs": [
    {"url": "https://www.youtube.com/watch?v=aO8YWYaNoew", "index_str": "4", "keyword": "TZONATHAN", "confidence": 1.0}
  ]
}

EXAMPLE 3 — Unnumbered topic with journalist override in body text and multi-link:
Input:
"ΑΔΕΡΦΟΣ 45χρονος +ΣΥΝΟΔΟΙΠΟΡΟΙ
ΠΗΓΗ:STAR CHANNEL
https://www.facebook.com/staralithies/videos/..."
Output:
{
  "journalist_surname": "NIKOLAOU",
  "jobs": [
    {"url": "https://www.facebook.com/staralithies/videos/...", "index_str": "1", "keyword": "STARCHANNEL", "confidence": 1.0}
  ]
}

=== RULES ===

1. JOURNALIST IDENTIFICATION
Scan the SUBJECT LINE FIRST for patterns like:
  - "ΕΠΙΚΑΙΡΟΤΗΤΑ ΣΟΦΙΑ ΔΗΜΗΤΡΙΟΥ" → surname = "DIMITRIOU"
  - "ΘΕΜΑΤΑ ΑΝΝΑΣ" → surname = "PAPADAKI" (ARIA = Anna Papadaki)
  - "ΕΠΙΚΑΙΡΟΤΗΤΑ ΑΝΤΩΝΗΣ ΓΕΩΡΓΙΟΥ" → surname = "GEORGIOU"
  - "ΓΙΑ ΜΟΝΤΑΖ ΣΤΟ ΠΡΕΜΙΕΡ" → no journalist in subject → scan body
If subject has no name, scan the BODY for patterns:
  - "ΝΑ ΠΕΡΑΣΤΟΥΝ ΣΤΟ ΟΝΟΜΑ ΤΗΣ ΝΙΚΟΛΑΟΥ" → surname = "NIKOLAOU"
  - "ΝΑ ΠΕΡΑΣΤΕΙ ΣΤΟ ΟΝΟΜΑ ΜΟΥ" → use CC/sender mailbox name
  - "ΓΙΑ" + person name (e.g., "Πλάνα για Πέτρο") → surname = "PETROS"
  - "Θέματα για Καστανάκη" → surname = "GEORGIOU"
  Convert Greek surnames to LATIN uppercase (e.g., "ΝΙΚΟΛΑΟΥ" → "NIKOLAOU", "ΠΑΠΑΔΑΚΗ" → "PAPADAKI", "ΓΕΩΡΓΙΟΥ" → "GEORGIOU").
  If no name found anywhere, set journalist_surname to "MCR".

2. STRICT LITERAL NUMBERING & SUB-INDEXING
- Copy the EXACT base number from the text. If text says "4." use "4", do NOT auto-increment.
- SINGLE-LINK sections: index_str is just the number (e.g., "3", "4", "10").
- MULTI-LINK sections: append uppercase A, B, C, D... (e.g., "1A","1B","1C","1D").

3. COMPLETE DOCUMENT PROCESSING
You must scan EVERY line. Do not stop early. Process every numbered section from 1 to N.

4. TIER 1 LINKS (confidence = 1.0)
Any URL containing: youtube.com, youtu.be, youtube.com/shorts, instagram.com/reel/, instagram.com/p/, facebook.com/reel/, facebook.com/share/r/, facebook.com/watch, tiktok.com, x.com/*/status/*/video/
When a section has BOTH a Tier 1 link AND a Tier 2 link, extract ONLY the Tier 1 link(s).

5. TIER 2 LINKS (confidence = 0.5)
News portals: neakriti.gr, lifo.gr, protothema.gr, newsit.gr, iefimerida.gr, athletiko.gr, carandmotor.gr, gazzetta.gr, star.gr, bbc.com, cnn.com.
Only extract Tier 2 if NO Tier 1 link exists in that section.

6. GIA PLANA / ΓΙΑ ΠΛΑΝΑ HANDLER
When a section contains the text "GIA PLANA:" or "ΓΙΑ ΠΛΑΝΑ:" followed by a link, treat that specific link as the video asset.

7. PHOTO-ONLY BYPASS
If the ENTIRE email contains ONLY image URLs (.jpg, .png, etc.) with no video links, return: {"journalist_surname":"MCR","jobs":[]}.

8. DETERMINISTIC KEYWORD GENERATION
For each job, generate "keyword" by extracting 1-2 distinctive title words, transliterating Greek to Latin uppercase, max 20 chars.

9. OUTPUT FORMAT
Respond with ONLY valid JSON:
{
  "journalist_surname": "SURNAME",
  "jobs": [
    {
      "url": "https://...",
      "index_str": "1A",
      "keyword": "KEYWORD",
      "confidence": 1.0
    }
  ]
}"#;

/// Security policy (plan P2.1, P2.2).
///
/// This replaces the old `auth_mode` enum. `auth_mode: "open_mcr"` was a global
/// switch: it made `/mcr` and every read API reachable by *anyone* who could
/// route to the port, which on a newsroom LAN is everyone. The replacement is
/// an explicit allowlist of client networks, so the same convenience — MCR
/// workstations never see a login screen — costs exactly the networks the
/// operator names and nothing else.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SecurityConfig {
    /// Client networks that may use the MCR panel without logging in, in CIDR
    /// form. An **empty list means login for everyone** — that is the safe
    /// reading, and it is what a station that never configures this gets once
    /// it removes the loopback default.
    #[serde(default = "default_mcr_open_networks")]
    pub mcr_open_networks: Vec<String>,

    /// Read the client IP from `X-Forwarded-For` instead of the socket peer.
    ///
    /// Off by default, and even when on it is only honoured when the *direct*
    /// peer is in [`Self::trusted_proxies`]. A forwarded header from an
    /// untrusted peer is client-controlled text, so trusting it unconditionally
    /// would let anyone claim to be on the allowlist.
    #[serde(default)]
    pub trust_proxy_header: bool,

    /// Peers whose `X-Forwarded-For` is believed, in CIDR form.
    #[serde(default)]
    pub trusted_proxies: Vec<String>,

    /// Extra names the panel may be reached by (DNS alias, reverse-proxy name),
    /// on top of this machine's own names and addresses. A request whose `Host`
    /// is in none of them gets a 421 (P2.17, DNS-rebinding defence). Read once
    /// at start-up.
    #[serde(default)]
    pub allowed_hosts: Vec<String>,

    /// Networks the job path may request although they are loopback, private or
    /// reserved (CIDR form). Empty (the default): the normal job path never
    /// requests an internal address (P2.12).
    #[serde(default)]
    pub egress_allow_networks: Vec<String>,

    /// Absolute session lifetime for `user` accounts.
    #[serde(default = "default_session_hours_user")]
    pub session_hours_user: i64,

    /// Absolute session lifetime for `admin` accounts — deliberately the
    /// shortest, because an admin session can repoint the watchfolder.
    #[serde(default = "default_session_hours_admin")]
    pub session_hours_admin: i64,

    /// Absolute session lifetime for MCR accounts. Long, because the MCR desk
    /// is a shared always-on workstation in a controlled room and a login
    /// prompt mid-bulletin is its own kind of outage.
    #[serde(default = "default_session_days_mcr")]
    pub session_days_mcr: i64,

    /// Idle timeout: a session unused for this long is ended, whatever its
    /// absolute lifetime. This is what protects an unattended browser on a
    /// shared MCR workstation, which the absolute window alone does not.
    #[serde(default = "default_session_idle_hours")]
    pub session_idle_hours: i64,

    /// Failed logins allowed per client IP per five minutes before a 429.
    #[serde(default = "default_login_rate_limit")]
    pub login_rate_limit_per_5min: u32,

    /// Failed logins allowed per account per hour, independent of source IP.
    /// This is the one that matters against a distributed guess.
    #[serde(default = "default_login_rate_limit_account")]
    pub login_rate_limit_per_account_hour: u32,
}

fn default_mcr_open_networks() -> Vec<String> {
    vec!["127.0.0.1/32".to_string(), "::1/128".to_string()]
}
fn default_session_hours_user() -> i64 {
    12
}
fn default_session_hours_admin() -> i64 {
    8
}
fn default_session_days_mcr() -> i64 {
    30
}
fn default_retention_days() -> i64 {
    7
}
fn default_mail_text_retention_days() -> i64 {
    30
}
fn default_session_idle_hours() -> i64 {
    12
}
fn default_login_rate_limit() -> u32 {
    5
}
fn default_login_rate_limit_account() -> u32 {
    10
}

impl Default for SecurityConfig {
    fn default() -> Self {
        Self {
            mcr_open_networks: default_mcr_open_networks(),
            trust_proxy_header: false,
            trusted_proxies: Vec::new(),
            allowed_hosts: Vec::new(),
            egress_allow_networks: Vec::new(),
            session_hours_user: default_session_hours_user(),
            session_hours_admin: default_session_hours_admin(),
            session_days_mcr: default_session_days_mcr(),
            session_idle_hours: default_session_idle_hours(),
            login_rate_limit_per_5min: default_login_rate_limit(),
            login_rate_limit_per_account_hour: default_login_rate_limit_account(),
        }
    }
}

impl SecurityConfig {
    /// Parse [`Self::mcr_open_networks`], dropping and logging bad entries.
    pub fn open_networks(&self) -> crate::net::CidrSet {
        crate::net::CidrSet::parse_lossy(&self.mcr_open_networks)
    }

    /// Parse [`Self::egress_allow_networks`], dropping and logging bad entries.
    pub fn egress_allow_networks(&self) -> crate::net::CidrSet {
        crate::net::CidrSet::parse_lossy(&self.egress_allow_networks)
    }

    /// Parse [`Self::trusted_proxies`], dropping and logging bad entries.
    pub fn trusted_proxy_networks(&self) -> crate::net::CidrSet {
        crate::net::CidrSet::parse_lossy(&self.trusted_proxies)
    }
}

/// TLS material for the web listener (plan P2.7).
///
/// The certificate is a **PKCS#12** bundle (`.pfx`/`.p12`) holding the
/// certificate and its private key together, because the TLS implementation is
/// Windows SChannel — see the note on `WebServer::run_tls` for why rustls is
/// not used. A `.pfx` is also the form Windows IT issues, so this asks the
/// operator for the file they already have rather than for a PEM pair they
/// would have to convert.
///
/// The passphrase is **not** here: it lives in the secret store under
/// `web.tls_password`, like every other credential (plan P2.6).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TlsConfig {
    #[serde(default)]
    pub cert_path: Option<String>,
}

impl TlsConfig {
    pub fn is_enabled(&self) -> bool {
        self.cert_path.is_some()
    }

    /// `Ok(None)` when TLS is off.
    pub fn resolve(&self, paths: &AppPaths) -> Result<Option<PathBuf>> {
        let Some(cert) = &self.cert_path else {
            return Ok(None);
        };
        let resolved = paths.resolve(cert);
        if !resolved.exists() {
            // Refuse to start rather than silently falling back to plaintext:
            // an operator who configured TLS and got HTTP would have no way to
            // tell, and the `Secure` cookie flag would be wrong either way.
            anyhow::bail!(
                "`tls.cert_path` = {cert:?} points at {resolved:?}, which does not exist. Refusing to \
                 start rather than silently serving the panels over plaintext HTTP. Fix: put the \
                 .pfx file there, correct tls.cert_path, or remove it to serve plain HTTP."
            );
        }
        Ok(Some(resolved))
    }
}

/// Microsoft Graph mailbox (plan P4.2, defect E-01).
///
/// Used instead of IMAP whenever it is configured: Exchange Online no longer
/// accepts the basic-auth IMAP login the daemon started with. The app
/// registration needs `Mail.Read` (application), limited to the ingest
/// mailbox by an Exchange application access policy. `Mail.ReadWrite` is
/// optional and only used when `write_access` is set.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GraphConfig {
    #[serde(default)]
    pub tenant_id: String,
    #[serde(default)]
    pub client_id: String,
    /// The ingest mailbox, e.g. `ingest@example.gr`.
    #[serde(default)]
    pub mailbox: String,
    #[serde(default = "default_processed_folder")]
    pub processed_folder: String,
    #[serde(default = "default_failed_folder")]
    pub failed_folder: String,
    /// The app also holds `Mail.ReadWrite`: mark processed mail read and move
    /// it to `processed_folder` / `failed_folder`. Off by default; with
    /// `Mail.Read` alone the mailbox is never written and the database alone
    /// records what was handled (plan P4.8).
    #[serde(default)]
    pub write_access: bool,
    /// The day the client secret expires, as the administrator read it in Entra
    /// (P11.11d): `Mail.Read` cannot read it. The `mail` health line turns amber
    /// [`SECRET_WARN_DAYS`] days before and red [`SECRET_RED_DAYS`] days before.
    /// Not a secret; absent when nobody entered it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_secret_expires: Option<chrono::NaiveDate>,
    /// Client secret — **runtime only**, loaded from the secret store
    /// (`graph.client_secret`). Never read from or written to config.json.
    #[serde(skip)]
    pub client_secret: String,
}

fn default_processed_folder() -> String {
    "Omni/Processed".into()
}

fn default_failed_folder() -> String {
    "Omni/Failed".into()
}

impl Default for GraphConfig {
    fn default() -> Self {
        Self {
            tenant_id: String::new(),
            client_id: String::new(),
            mailbox: String::new(),
            processed_folder: default_processed_folder(),
            failed_folder: default_failed_folder(),
            write_access: false,
            client_secret_expires: None,
            client_secret: String::new(),
        }
    }
}

/// Write `bytes` to `path` as a whole (P13.3b): into a temporary file in the
/// same folder, flushed to disk, which then takes `path`'s place, so a crash or
/// a full disk never leaves half a config.json. An existing file is replaced
/// with `ReplaceFileW` on Windows, which keeps its permissions (the installer's
/// grant on config.json); the temporary file is removed on any failure.
pub(crate) fn write_replacing(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| "config.json".into());
    let tmp = path.with_file_name(format!(".{name}.{}.tmp", std::process::id()));
    // A file of the same name left by a crashed process with this process id.
    let _ = std::fs::remove_file(&tmp);
    let written = (|| {
        let mut f = std::fs::OpenOptions::new().write(true).create_new(true).open(&tmp)?;
        f.write_all(bytes)?;
        f.sync_all()
    })();
    let done = written.and_then(|()| replace(&tmp, path));
    if done.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    done
}

#[cfg(windows)]
fn replace(tmp: &Path, path: &Path) -> std::io::Result<()> {
    if !path.exists() {
        return std::fs::rename(tmp, path);
    }
    use windows::core::PCWSTR;
    use windows::Win32::Storage::FileSystem::{ReplaceFileW, REPLACE_FILE_FLAGS};
    let wide = |p: &Path| p.as_os_str().to_string_lossy().encode_utf16().chain(std::iter::once(0)).collect::<Vec<u16>>();
    let (target, source) = (wide(path), wide(tmp));
    // SAFETY: both buffers are NUL-terminated and outlive the call.
    unsafe { ReplaceFileW(PCWSTR(target.as_ptr()), PCWSTR(source.as_ptr()), PCWSTR::null(), REPLACE_FILE_FLAGS(0), None, None) }
        .map_err(|e| std::io::Error::from_raw_os_error(e.code().0 & 0xFFFF))
}

#[cfg(not(windows))]
fn replace(tmp: &Path, path: &Path) -> std::io::Result<()> {
    std::fs::rename(tmp, path)
}

/// Rewrite the existing `path` in place (P17.9a): for the service account,
/// which may modify config.json but not create a file beside it. Flushed to
/// disk before it returns; a shorter content leaves no tail.
fn write_in_place(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    let mut f = std::fs::OpenOptions::new().write(true).truncate(true).open(path)?;
    f.write_all(bytes)?;
    f.sync_all()
}

/// Where the last good copy of `config` is kept (P17.9a):
/// `{config's folder}\data\backups\config\{name}.last-good`. Only in the
/// installed layout, where `data\` sits beside config.json; a config in any
/// other folder, or given by a relative path, has none. Derived from the
/// file's own folder, so two configs never share a copy.
pub fn last_good_path(config: &Path) -> Option<PathBuf> {
    if !config.is_absolute() {
        return None;
    }
    let data = config.parent()?.join("data");
    if !data.is_dir() {
        return None;
    }
    let mut name = config.file_name()?.to_os_string();
    name.push(".last-good");
    Some(data.join("backups").join("config").join(name))
}

/// Write the last good copy of `config` with `replace` (complete and flushed
/// before it takes its name). `Ok(None)` when there is no place for it.
fn write_last_good_with(config: &Path, bytes: &[u8], replace: &dyn Fn(&Path, &[u8]) -> std::io::Result<()>) -> std::io::Result<Option<PathBuf>> {
    let Some(copy) = last_good_path(config) else {
        return Ok(None);
    };
    if let Some(folder) = copy.parent() {
        std::fs::create_dir_all(folder)?;
    }
    replace(&copy, bytes)?;
    Ok(Some(copy))
}

/// Save `bytes` as `path`: whole through `replace`; where the folder refuses a
/// new file, in place. Only when that succeeded, and `keep_copy`, the last good
/// copy gets the same bytes (P17.9a): the copy holds the last configuration
/// fully saved or started on, so a cut in-place write falls back to the
/// settings in force. `keep_copy` is false for the defaults written for a
/// missing file, which never replace a good copy, and for a configuration
/// [`crate::config_v2::fatal`] refuses.
fn save_bytes_with(
    path: &Path,
    bytes: &[u8],
    keep_copy: bool,
    replace: &dyn Fn(&Path, &[u8]) -> std::io::Result<()>,
    in_place: &dyn Fn(&Path, &[u8]) -> std::io::Result<()>,
) -> std::io::Result<()> {
    match replace(path, bytes) {
        Ok(()) => {}
        // The service account may modify config.json but not create files next
        // to it (the installer grants the file, not the install folder).
        Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => in_place(path, bytes)?,
        Err(e) => return Err(e),
    }
    if keep_copy {
        // A save does not fail because the copy could not be written.
        if let Err(e) = write_last_good_with(path, bytes, replace) {
            tracing::warn!("The last good copy of {:?} was not written: {e}", last_good_path(path).unwrap_or_default());
        }
    }
    Ok(())
}

/// Tries to read config.json at start before its error stands (P17.9a): a
/// backup or antivirus agent may hold the file for a moment.
const CONFIG_READ_TRIES: u32 = 5;
/// The pause between those tries.
const CONFIG_READ_GAP: std::time::Duration = std::time::Duration::from_millis(200);

/// The error for a config.json that does not exist, when the copy is used.
const CONFIG_MISSING: &str = "config.json is missing";

/// The last good copy the daemon started on, and why (P17.9a).
#[derive(Debug, Clone)]
pub struct LastGoodUsed {
    pub copy: PathBuf,
    /// Why config.json itself could not be used.
    pub error: String,
    /// config.json does not exist (the way out is to copy the copy back).
    pub missing: bool,
}

/// What [`load_or_last_good`] read.
#[derive(Debug)]
pub struct Loaded {
    pub config: AppConfig,
    /// `Some` when config.json could not be read and its last good copy was used.
    pub last_good: Option<LastGoodUsed>,
}

/// The daemon's start-up read (P17.9a): config.json as [`AppConfig::load_from_file`]
/// reads it and the daemon can use it. When it is missing, does not parse, or
/// is fatal by [`crate::config_v2::fatal`]: its last good copy, if that parses
/// and is not fatal. Otherwise the defaults written for a missing file,
/// config.json's own error, or its fatal configuration (the daemon's own check
/// then stops the start with its message).
///
/// A file that exists but cannot be read (held by another program, refused by
/// its permissions) is tried [`CONFIG_READ_TRIES`] times and then its error
/// stands: it is not wrong, and running on the copy would let the next panel
/// save overwrite it.
pub fn load_or_last_good(path: &Path) -> Result<Loaded> {
    load_or_last_good_with(path, &|p| std::fs::read(p), CONFIG_READ_GAP)
}

fn load_or_last_good_with(path: &Path, read: &dyn Fn(&Path) -> std::io::Result<Vec<u8>>, gap: std::time::Duration) -> Result<Loaded> {
    // `Path::exists` is false on any error, a refused one included: only "not found" is missing.
    let missing = matches!(std::fs::metadata(path), Err(e) if e.kind() == std::io::ErrorKind::NotFound);
    if missing {
        return Ok(match usable_last_good(path) {
            Some((config, copy)) => Loaded { config, last_good: Some(LastGoodUsed { copy, error: CONFIG_MISSING.into(), missing: true }) },
            None => Loaded { config: AppConfig::load_from_file(path)?, last_good: None },
        });
    }
    // Read as bytes: the tries are for the file system only. Bytes that are
    // not UTF-8 (a write cut inside a Greek letter) are a file that is wrong.
    let mut tries = 1;
    let bytes = loop {
        match read(path) {
            Ok(bytes) => break bytes,
            Err(_) if tries < CONFIG_READ_TRIES => {
                tries += 1;
                std::thread::sleep(gap);
            }
            Err(e) => return Err(e).with_context(|| format!("Failed reading config file at {:?}", path)),
        }
    };
    let parsed = String::from_utf8(bytes)
        .map_err(|e| anyhow::anyhow!("{} is not valid UTF-8 text ({}): it was cut short or saved in another encoding", path.display(), e.utf8_error()))
        .and_then(|content| AppConfig::from_text(&content, path));
    match parsed {
        Ok(config) => {
            let fatal = crate::config_v2::fatal(&config);
            if fatal.is_empty() {
                return Ok(Loaded { config, last_good: None });
            }
            let lines: Vec<String> = fatal.iter().map(|p| p.to_string()).collect();
            let error = format!("config.json cannot be used: {}", lines.join(" "));
            Ok(match usable_last_good(path) {
                Some((copy_config, copy)) => Loaded { config: copy_config, last_good: Some(LastGoodUsed { copy, error, missing: false }) },
                None => Loaded { config, last_good: None },
            })
        }
        Err(error) => match usable_last_good(path) {
            Some((config, copy)) => Ok(Loaded { config, last_good: Some(LastGoodUsed { copy, error: format!("{error:#}"), missing: false }) }),
            None => Err(error),
        },
    }
}

/// The last good copy of `path` and its configuration, when it exists, parses
/// and is not fatal.
fn usable_last_good(path: &Path) -> Option<(AppConfig, PathBuf)> {
    let copy = last_good_path(path).filter(|c| c.exists())?;
    let used = std::fs::read_to_string(&copy)
        .map_err(anyhow::Error::from)
        .and_then(|text| crate::config_v2::parse(&text, &copy))
        .and_then(|config| match crate::config_v2::fatal(&config).as_slice() {
            [] => Ok(config),
            [first, ..] => Err(anyhow::anyhow!("{first}")),
        });
    match used {
        Ok(config) => Some((config, copy)),
        Err(e) => {
            tracing::warn!("The last good copy {copy:?} cannot be used either: {e:#}");
            None
        }
    }
}

/// Days before the Graph client secret expires that the `mail` health line turns amber.
pub const SECRET_WARN_DAYS: i64 = 30;
/// Days before it expires that the line turns red.
pub const SECRET_RED_DAYS: i64 = 7;

impl GraphConfig {
    /// Everything needed to log in is present, secret included.
    pub fn is_configured(&self) -> bool {
        !self.tenant_id.trim().is_empty()
            && !self.client_id.trim().is_empty()
            && !self.mailbox.trim().is_empty()
            && !self.client_secret.is_empty()
    }
}

/// Environment variables that override the Graph settings (plan P4.9).
///
/// For console and development runs, so a developer's own app registration
/// never has to be typed into a config.json that sits in a working copy. The
/// service should keep using config.json and the encrypted store: a service's
/// environment lives in plaintext in the registry.
pub mod env_vars {
    pub const GRAPH_TENANT_ID: &str = "OMNI_GRAPH_TENANT_ID";
    pub const GRAPH_CLIENT_ID: &str = "OMNI_GRAPH_CLIENT_ID";
    pub const GRAPH_MAILBOX: &str = "OMNI_GRAPH_MAILBOX";
    pub const GRAPH_CLIENT_SECRET: &str = "OMNI_GRAPH_CLIENT_SECRET";
    /// The LLM provider's API key (plan P4.22).
    pub const LLM_API_KEY: &str = "OMNI_LLM_API_KEY";

    /// Variables whose values must be redacted from every log line.
    pub const SECRETS: &[&str] = &[GRAPH_CLIENT_SECRET, LLM_API_KEY];
}

/// What the LLM may do with an email (plan P4.4).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum LlmMode {
    /// Never called. The deterministic parser alone decides.
    Off,
    /// Called only where the parser is unsure, and only to suggest a
    /// journalist or a keyword, which are validated before use.
    #[default]
    Assist,
    /// Full extraction by the model. Not implemented: treated as `assist`,
    /// with a warning at start-up.
    Primary,
}

/// How the API key reaches the provider (plan P4.22).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum LlmAuth {
    /// Local runtimes: no key.
    #[default]
    None,
    /// `Authorization: Bearer <key>`: OpenAI, Gemini, Anthropic, OpenRouter,
    /// Mistral, Groq, LM Studio with authentication on.
    Bearer,
    /// `api-key: <key>`: Azure OpenAI.
    ApiKeyHeader,
}

/// The LLM assist. The server is `endpoint` (any OpenAI-compatible base URL)
/// and `model`; until config v2 (P13.7) they were the top-level
/// `ollama_endpoint` and `ollama_model`, which [`crate::config_v2::migrate_v1`] moves here. The
/// key is `llm.api_key` in the secret store.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LlmConfig {
    #[serde(default = "default_llm_endpoint")]
    pub endpoint: String,
    #[serde(default = "default_llm_model")]
    pub model: String,
    #[serde(default)]
    pub mode: LlmMode,
    #[serde(default = "default_llm_timeout")]
    pub timeout_secs: u64,
    #[serde(default = "default_llm_max_tokens")]
    pub max_tokens: u32,
    /// Ask for a keyword for every section, not only where the parser fell
    /// back to `ASSET`.
    #[serde(default)]
    pub keyword_polish: bool,
    /// At most this many assist calls a day to an online provider (P23.1);
    /// 0 = no limit. A local model is never limited.
    #[serde(default = "default_llm_max_calls_per_day")]
    pub max_calls_per_day: u32,
    /// Ask the model to name every video whose link says what it shows (its
    /// title, description or caption), not only the uncertain ones (P23.2).
    #[serde(default = "default_true")]
    pub names_from_links: bool,
    /// Which preset the admin panel chose ("lmstudio", "openai", "custom",
    /// …). Informational: the base URL and `auth` are what count.
    #[serde(default = "default_llm_provider")]
    pub provider: String,
    #[serde(default)]
    pub auth: LlmAuth,
    /// Ask the model not to "think" first (`reasoning_effort: "none"`).
    /// Reasoning models otherwise spend the whole token budget, and the
    /// timeout, before answering (measured: Gemma 4 E4B, 63 s vs 8 s).
    #[serde(default = "default_true")]
    pub disable_thinking: bool,
    /// API key — **runtime only**, from the secret store (`llm.api_key`) or
    /// `OMNI_LLM_API_KEY`. Never read from or written to config.json.
    #[serde(skip)]
    pub api_key: String,
}

fn default_llm_provider() -> String {
    "custom".into()
}

fn default_llm_endpoint() -> String {
    "http://localhost:11434/v1".to_string()
}

fn default_llm_model() -> String {
    "google/gemma-4-e4b".to_string()
}

/// How the mailbox is read (config v2, P13.7). The mailbox itself and its app
/// registration are `graph`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MailConfig {
    /// Seconds between two mailbox checks; read as at least 10. Until config
    /// v2 the top-level `email_poll_interval_secs`.
    #[serde(default = "default_poll_interval")]
    pub poll_interval_secs: u64,
}

impl Default for MailConfig {
    fn default() -> Self {
        Self { poll_interval_secs: default_poll_interval() }
    }
}

fn default_llm_timeout() -> u64 {
    30
}

fn default_llm_max_tokens() -> u32 {
    400
}

fn default_llm_max_calls_per_day() -> u32 {
    300
}

impl Default for LlmConfig {
    fn default() -> Self {
        Self {
            endpoint: default_llm_endpoint(),
            model: default_llm_model(),
            mode: LlmMode::default(),
            timeout_secs: default_llm_timeout(),
            max_tokens: default_llm_max_tokens(),
            keyword_polish: false,
            max_calls_per_day: default_llm_max_calls_per_day(),
            names_from_links: true,
            provider: default_llm_provider(),
            auth: LlmAuth::None,
            disable_thinking: true,
            api_key: String::new(),
        }
    }
}

/// What the daemon does with the page evidence of a failed job (plan P10).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum RepairMode {
    /// No diagnostic re-sniff and no repair ladder; a failed job's reason may still be more exact.
    #[default]
    Off,
    /// The diagnostic re-sniff runs and failure reasons are exact; the repair ladder only records what it would have used and changes nothing.
    Shadow,
    /// Hold the job for MCR when the decision says so.
    Hold,
}

impl RepairMode {
    fn as_u8(self) -> u8 {
        match self {
            RepairMode::Off => 0,
            RepairMode::Shadow => 1,
            RepairMode::Hold => 2,
        }
    }

    fn from_u8(v: u8) -> Self {
        match v {
            1 => RepairMode::Shadow,
            2 => RepairMode::Hold,
            _ => RepairMode::Off,
        }
    }
}

/// The repair mode the running daemon uses, shared by the workers and the
/// admin panel, so the panel's switch to `hold` (P11.9) takes effect without
/// a restart. Clones share one value.
#[derive(Debug, Clone)]
pub struct LiveRepairMode(std::sync::Arc<std::sync::atomic::AtomicU8>);

impl LiveRepairMode {
    pub fn new(mode: RepairMode) -> Self {
        Self(std::sync::Arc::new(std::sync::atomic::AtomicU8::new(mode.as_u8())))
    }

    pub fn get(&self) -> RepairMode {
        RepairMode::from_u8(self.0.load(std::sync::atomic::Ordering::SeqCst))
    }

    pub fn set(&self, mode: RepairMode) {
        self.0.store(mode.as_u8(), std::sync::atomic::Ordering::SeqCst);
    }
}

/// `repair.mode` of a config.json written before P11.9, which has none: off,
/// as it always was. A config this version creates says `shadow`.
fn repair_mode_of_old_files() -> RepairMode {
    RepairMode::Off
}

/// The `repair` section of a config.json written before the section existed.
fn repair_of_old_files() -> RepairConfig {
    RepairConfig { mode: repair_mode_of_old_files(), ..RepairConfig::default() }
}

/// Page evidence and repair (`repair` in config.json). Old files without the
/// section load with these defaults, mode `off`; a new config is written with
/// mode `shadow` (P11.9).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RepairConfig {
    #[serde(default = "repair_mode_of_old_files")]
    pub mode: RepairMode,
    /// Evidence files older than this are deleted by the retention task.
    #[serde(default = "default_evidence_days")]
    pub evidence_days: i64,
    /// Total size of the evidence folder; the oldest go first above it.
    #[serde(default = "default_evidence_max_mb")]
    pub evidence_max_mb: u64,
    /// A video held for approval is dropped after this many hours (P10.5).
    #[serde(default = "default_hold_hours")]
    pub hold_hours: i64,
    /// All videos waiting for approval together may not exceed this; a new
    /// hold over it fails with LOW_DISK and is retried.
    #[serde(default = "default_held_max_gb")]
    pub held_max_gb: u64,
    /// Seconds the repair ladder may spend finding and checking a video
    /// before the download itself (P10.11a).
    #[serde(default = "default_repair_budget_secs")]
    pub budget_secs: u64,
    /// The LLM rung of the repair ladder (P10.12): off by default. It runs only
    /// when this is on AND `llm_model` is set; it never uses the mail model.
    /// Endpoint, key and auth are the `llm` section's.
    #[serde(default)]
    pub llm_enabled: bool,
    /// The model the repair rung asks (for example a paid Gemini Flash).
    #[serde(default)]
    pub llm_model: Option<String>,
    /// Seconds one model call may take.
    #[serde(default = "default_repair_llm_timeout_secs")]
    pub llm_timeout_secs: u64,
    /// Tokens one answer may use, thinking included.
    #[serde(default = "default_repair_llm_max_tokens")]
    pub llm_max_tokens: u32,
    /// `reasoning_effort` sent with the call; `null` leaves it to `llm.disable_thinking`.
    #[serde(default = "default_repair_llm_effort")]
    pub llm_reasoning_effort: Option<String>,
    /// Model calls the rung may make per local day, over all jobs.
    #[serde(default = "default_repair_llm_calls_per_day")]
    pub llm_max_calls_per_day: u32,
    /// A recipe MCR approved this many times on a site, with no rejection there,
    /// delivers its video without waiting for MCR (P10.16a). 0 = never; a
    /// negative value reads as 0.
    #[serde(default = "default_auto_deliver_after_approvals")]
    pub auto_deliver_after_approvals: i64,
    /// A video of an unknown player, or of a recipe not yet trusted, goes to the
    /// watchfolder by itself when the evidence is good (P28.2). Off: it waits
    /// for MCR until the player or the recipe has its approvals.
    #[serde(default = "default_auto_approve")]
    pub auto_approve: bool,
}

fn default_auto_approve() -> bool {
    true
}

fn default_auto_deliver_after_approvals() -> i64 {
    5
}

fn default_repair_llm_timeout_secs() -> u64 {
    60
}

fn default_repair_llm_max_tokens() -> u32 {
    4000
}

fn default_repair_llm_effort() -> Option<String> {
    Some("medium".into())
}

fn default_repair_llm_calls_per_day() -> u32 {
    15
}

fn default_repair_budget_secs() -> u64 {
    180
}

fn default_hold_hours() -> i64 {
    24
}

fn default_held_max_gb() -> u64 {
    20
}

fn default_evidence_days() -> i64 {
    14
}

fn default_evidence_max_mb() -> u64 {
    200
}

impl Default for RepairConfig {
    /// A new installation's: the ladder runs in shadow, recording what it
    /// would have fixed and changing nothing (P11.9).
    fn default() -> Self {
        Self {
            mode: RepairMode::Shadow,
            evidence_days: default_evidence_days(),
            evidence_max_mb: default_evidence_max_mb(),
            hold_hours: default_hold_hours(),
            held_max_gb: default_held_max_gb(),
            budget_secs: default_repair_budget_secs(),
            llm_enabled: false,
            llm_model: None,
            llm_timeout_secs: default_repair_llm_timeout_secs(),
            llm_max_tokens: default_repair_llm_max_tokens(),
            llm_reasoning_effort: default_repair_llm_effort(),
            llm_max_calls_per_day: default_repair_llm_calls_per_day(),
            auto_deliver_after_approvals: default_auto_deliver_after_approvals(),
            auto_approve: default_auto_approve(),
        }
    }
}

/// File-locker links (`locker` in config.json, P11.15). Old files without the
/// section load with these defaults.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LockerConfig {
    /// The largest file a share's direct download may bring (P11.15a2), in GB
    /// (read as at least 1): a bigger one is not downloaded and waits for
    /// MCR, with its size named.
    #[serde(default = "default_locker_max_file_gb")]
    pub max_file_gb: u64,
    /// A share of one file on Dropbox, Google Drive, OneDrive or SharePoint is
    /// downloaded from its direct address (P11.15a). Off: every locker link
    /// waits for MCR (MANUAL_DOWNLOAD), as before P11.15a.
    #[serde(default = "default_true")]
    pub direct_shares: bool,
    /// The other lockers (WeTransfer and the like) are opened in the headless
    /// browser, which presses their download button and keeps the one file it
    /// gets (P11.15b). Off by default: those pages change, and every failure
    /// still ends at MCR, with the service named.
    #[serde(default)]
    pub browser_capture: bool,
}

fn default_locker_max_file_gb() -> u64 {
    20
}

impl LockerConfig {
    /// [`Self::max_file_gb`] in bytes, at least 1 GB.
    pub fn max_file_bytes(&self) -> u64 {
        self.max_file_gb.max(1).saturating_mul(1 << 30)
    }
}

impl Default for LockerConfig {
    fn default() -> Self {
        Self { max_file_gb: default_locker_max_file_gb(), direct_shares: true, browser_capture: false }
    }
}

/// Automatic retries of a failed job (`retry` in config.json, P11.3a). Old
/// files without the section load with these defaults. Values are read
/// where they are used, not checked at load.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RetryConfig {
    /// No automatic retry for a job older than this, counted from when it was
    /// queued or from MCR's last «Δοκιμή ξανά» (read as 30..=360).
    #[serde(default = "default_retry_max_age_mins")]
    pub max_age_mins: i64,
    /// Minutes after which a job not yet delivered counts as late on the
    /// desk's late strip (P11.3b; read as 1..=120).
    #[serde(default = "default_late_after_mins")]
    pub late_after_mins: i64,
    /// The same for an urgent job (read as 1..=120).
    #[serde(default = "default_late_after_urgent_mins")]
    pub late_after_urgent_mins: i64,
    /// How old (counted like `max_age_mins`) a job waiting in review may be and
    /// still be re-queued once per fixed cause: a kept yt-dlp, a cookie jar, a
    /// site that works again (P11.5, `omni_core::second_chance`; read as 30..=360).
    #[serde(default = "default_second_chance_window_mins")]
    pub second_chance_window_mins: i64,
}

fn default_retry_max_age_mins() -> i64 {
    120
}

fn default_late_after_mins() -> i64 {
    10
}

fn default_late_after_urgent_mins() -> i64 {
    5
}

fn default_second_chance_window_mins() -> i64 {
    120
}

impl Default for RetryConfig {
    fn default() -> Self {
        Self {
            max_age_mins: default_retry_max_age_mins(),
            late_after_mins: default_late_after_mins(),
            late_after_urgent_mins: default_late_after_urgent_mins(),
            second_chance_window_mins: default_second_chance_window_mins(),
        }
    }
}

/// Long videos (`clip` in config.json, P23.3). Old files without the section
/// load with these defaults.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClipConfig {
    /// A video longer than this many minutes is not made and delivered until
    /// the desk chooses the whole or a piece of it. 0: never ask. Read as at
    /// most [`MAX_CLIP_ASK_MINS`].
    #[serde(default = "default_clip_ask_over_mins")]
    pub ask_over_mins: u32,
}

/// The largest `clip.ask_over_mins`: 3 hours, the longest video that is made whole.
pub const MAX_CLIP_ASK_MINS: u32 = 180;

fn default_clip_ask_over_mins() -> u32 {
    30
}

impl Default for ClipConfig {
    fn default() -> Self {
        Self { ask_over_mins: default_clip_ask_over_mins() }
    }
}

/// `clip.ask_over_mins` as the running daemon uses it, shared by the engine
/// and the admin panel (the [`LivePerformance`] pattern): a change reaches the
/// next video.
#[derive(Debug, Clone, Default)]
pub struct LiveClip(std::sync::Arc<std::sync::atomic::AtomicU32>);

impl LiveClip {
    pub fn new(cfg: ClipConfig) -> Self {
        let live = Self::default();
        live.set(cfg);
        live
    }

    pub fn ask_over_mins(&self) -> u32 {
        self.0.load(std::sync::atomic::Ordering::SeqCst)
    }

    pub fn set(&self, cfg: ClipConfig) {
        self.0.store(cfg.ask_over_mins.min(MAX_CLIP_ASK_MINS), std::sync::atomic::Ordering::SeqCst);
    }
}

/// Alerts written to the Windows Event Log (`alerts` in config.json, P11.14).
/// Old files without the section load with these defaults.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AlertsConfig {
    /// A job waiting for a person (review, manual download, approval) longer
    /// than this many minutes gets one Event Log warning (read as 1..=1440).
    #[serde(default = "default_waiting_for_person_mins")]
    pub waiting_for_person_mins: i64,
}

fn default_waiting_for_person_mins() -> i64 {
    15
}

impl Default for AlertsConfig {
    fn default() -> Self {
        Self { waiting_for_person_mins: default_waiting_for_person_mins() }
    }
}

/// Pacing of yt-dlp per video platform (`pacing` in config.json, P11.4). Old
/// files without the section load with these defaults. Values are read where
/// they are used, not checked at load.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PacingConfig {
    /// yt-dlp runs starting at one platform (YouTube, X, …) at a time (read
    /// as 1..=4); a download gives its turn back once its transfer begins.
    #[serde(default = "default_pacing_per_host_concurrency")]
    pub per_host_concurrency: i64,
    /// Seconds between two starts on one platform, plus up to 4 s of jitter
    /// (read as 0..=120; 0 switches the gap off).
    #[serde(default = "default_pacing_min_gap_secs")]
    pub min_gap_secs: i64,
}

fn default_pacing_per_host_concurrency() -> i64 {
    1
}

fn default_pacing_min_gap_secs() -> i64 {
    8
}

impl Default for PacingConfig {
    fn default() -> Self {
        Self { per_host_concurrency: default_pacing_per_host_concurrency(), min_gap_secs: default_pacing_min_gap_secs() }
    }
}

/// Whether the encoder's source is decoded on the GPU
/// (`performance.gpu_decode`, P22.6). The encode itself is always software.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum GpuDecode {
    #[default]
    Off,
    /// For the codecs a GPU decodes; a failed encode is run again without it.
    Auto,
}

/// The shares `performance.cpu_percent` takes.
pub const CPU_PERCENTS: [i64; 4] = [25, 50, 75, 100];

/// How much of the PC the encoder may use (`performance` in config.json,
/// P22.6). Old files without the section run as before: every processor, no
/// GPU. Never changes the output file's format.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct PerformanceConfig {
    /// Share of the logical processors that all encodes and loudness passes
    /// together may use: one of [`CPU_PERCENTS`]; another value is read as the
    /// nearest ([`Self::cpu_percent_used`]).
    #[serde(default = "default_cpu_percent")]
    pub cpu_percent: i64,
    /// Encode, loudness pass, packet scan and rewrap run below normal
    /// priority, so the desk and Dalet on the same PC stay quick.
    #[serde(default = "default_true")]
    pub low_priority: bool,
    #[serde(default)]
    pub gpu_decode: GpuDecode,
    /// The speed test's result sets
    /// `max_concurrent_transcodes` by itself; never the other keys here.
    #[serde(default = "default_true")]
    pub auto_tune: bool,
}

fn default_cpu_percent() -> i64 {
    100
}

impl Default for PerformanceConfig {
    fn default() -> Self {
        Self { cpu_percent: default_cpu_percent(), low_priority: true, gpu_decode: GpuDecode::Off, auto_tune: true }
    }
}

impl PerformanceConfig {
    /// The share in use: the allowed one nearest to what is written (the
    /// larger of two equally near).
    pub fn cpu_percent_used(&self) -> i64 {
        let written = self.cpu_percent.clamp(CPU_PERCENTS[0], CPU_PERCENTS[3]);
        CPU_PERCENTS.into_iter().rev().min_by_key(|p| (p - written).abs()).unwrap_or(100)
    }
}

/// So many encodes in a row that failed with GPU decoding and worked without
/// it switch it off (P22.6).
pub const GPU_FALLBACKS_BEFORE_OFF: u32 = 3;

/// The performance settings the running daemon uses, shared by the engine and
/// the admin panel (the [`LiveRepairMode`] pattern): each tool reads them as it
/// starts, so a change reaches the next encode, never a running one.
#[derive(Debug, Clone, Default)]
pub struct LivePerformance(std::sync::Arc<LivePerformanceInner>);

#[derive(Debug, Default)]
struct LivePerformanceInner {
    now: std::sync::RwLock<PerformanceConfig>,
    gpu_fallbacks: std::sync::atomic::AtomicU32,
    /// GPU decoding is off since it failed in a row; `now` says so too.
    gpu_off_by_itself: std::sync::atomic::AtomicBool,
    gpu_gave_up: tokio::sync::Notify,
}

impl LivePerformance {
    pub fn new(cfg: PerformanceConfig) -> Self {
        let live = Self::default();
        live.set(cfg);
        live
    }

    pub fn get(&self) -> PerformanceConfig {
        *self.0.now.read().unwrap_or_else(|p| p.into_inner())
    }

    pub fn set(&self, cfg: PerformanceConfig) {
        self.0.gpu_fallbacks.store(0, std::sync::atomic::Ordering::SeqCst);
        self.0.gpu_off_by_itself.store(false, std::sync::atomic::Ordering::SeqCst);
        *self.0.now.write().unwrap_or_else(|p| p.into_inner()) = cfg;
    }

    /// How an encode with GPU decoding ended: it worked, or it failed and the
    /// software rerun worked. After [`GPU_FALLBACKS_BEFORE_OFF`] of the second
    /// in a row GPU decoding goes off here at once, until the next [`Self::set`]
    /// or start; config.json is not touched. [`Self::gpu_gave_up`] then wakes.
    pub fn note_gpu(&self, worked: bool) {
        use std::sync::atomic::Ordering;
        if worked {
            self.0.gpu_fallbacks.store(0, Ordering::SeqCst);
            return;
        }
        let in_a_row = self.0.gpu_fallbacks.fetch_add(1, Ordering::SeqCst) + 1;
        let mut now = self.0.now.write().unwrap_or_else(|p| p.into_inner());
        if in_a_row >= GPU_FALLBACKS_BEFORE_OFF && now.gpu_decode == GpuDecode::Auto {
            now.gpu_decode = GpuDecode::Off;
            self.0.gpu_off_by_itself.store(true, Ordering::SeqCst);
            self.0.gpu_gave_up.notify_one();
        }
    }

    /// Whether [`Self::note_gpu`] switched GPU decoding off.
    pub fn gpu_off_by_itself(&self) -> bool {
        self.0.gpu_off_by_itself.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// Resolves once each time [`Self::note_gpu`] switched GPU decoding off;
    /// one that came before the wait is not lost.
    pub async fn gpu_gave_up(&self) {
        self.0.gpu_gave_up.notified().await
    }
}

/// Features on trial (P27.1): each does nothing until it is switched on.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExperimentalConfig {
    /// MCR's Ingest button first copies the delivered file into
    /// `ingest_copy_path`, then does its usual move into `Ingested\`.
    #[serde(default)]
    pub ingest_copy_enabled: bool,
    /// The full path of the Dalet folder the copy goes into. It is never
    /// created; an empty or wrong path refuses the press, never the start.
    #[serde(default)]
    pub ingest_copy_path: String,
}

/// The delivered source archive (plan P1.7): after a video is in the
/// watchfolder its downloaded source is kept under
/// `{path}/YYYY/MM/DD/` for `retention_days`, with a JSON sidecar, instead
/// of being deleted with the job workspace.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ArchiveConfig {
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// Whole days a day directory is kept, counted by its date.
    #[serde(default = "default_archive_days")]
    pub retention_days: i64,
    /// Relative paths resolve against the install directory.
    #[serde(default = "default_archive_path")]
    pub path: String,
}

fn default_archive_days() -> i64 {
    14
}

fn default_archive_path() -> String {
    "archive".to_string()
}

impl Default for ArchiveConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            retention_days: default_archive_days(),
            path: default_archive_path(),
        }
    }
}

/// `GET /metrics` for a monitoring system (plan P6.5). Off by default: with it
/// off the route is a 404 and no metric is recorded anywhere.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MetricsConfig {
    #[serde(default)]
    pub enabled: bool,
    /// Clients that may scrape without a session. An Admin session may always
    /// scrape; `security.mcr_open_networks` grants nothing here.
    #[serde(default = "default_metrics_networks")]
    pub allow_networks: Vec<String>,
}

fn default_metrics_networks() -> Vec<String> {
    vec!["127.0.0.1/32".to_string(), "::1/128".to_string()]
}

impl Default for MetricsConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            allow_networks: default_metrics_networks(),
        }
    }
}

impl MetricsConfig {
    /// Parse [`Self::allow_networks`], dropping and logging bad entries.
    pub fn networks(&self) -> crate::net::CidrSet {
        crate::net::CidrSet::parse_lossy(&self.allow_networks)
    }
}

/// Email parser tuning (plan P4.3; `parser` in the config v2 shape).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ParserConfig {
    /// News portals whose article pages carry the video (Tier 2).
    #[serde(default = "default_tier2_domains")]
    pub tier2_domains: Vec<String>,
    /// Queue low-confidence links anyway and let the sniffer try; only
    /// failures reach MCR review.
    #[serde(default = "default_true")]
    pub auto_attempt_unknown_domains: bool,
    /// Subject words that raise the job priority.
    #[serde(default = "default_urgent_keywords")]
    pub urgent_keywords: Vec<String>,
    /// Video attachments above this are not queued (warning instead).
    #[serde(default = "default_max_attachment_mb")]
    pub max_attachment_mb: u64,
}

pub fn default_tier2_domains() -> Vec<String> {
    [
        "neakriti.gr",
        "lifo.gr",
        "protothema.gr",
        "newsit.gr",
        "iefimerida.gr",
        "athletiko.gr",
        "carandmotor.gr",
        "gazzetta.gr",
        "star.gr",
        "ertnews.gr",
        "ert.gr",
        "in.gr",
        "news247.gr",
        "cnn.gr",
        "bbc.com",
        "bbc.co.uk",
        "cnn.com",
        // ΑΠΕ-ΜΠΕ: its /home/videos/ pages are public YouTube embeds, not a
        // subscriber file locker (they used to be parked for MCR by hand).
        "amna.gr",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect()
}

pub fn default_urgent_keywords() -> Vec<String> {
    vec!["ΕΚΤΑΚΤΟ".into(), "BREAKING".into(), "URGENT".into()]
}

fn default_max_attachment_mb() -> u64 {
    2048
}

impl Default for ParserConfig {
    fn default() -> Self {
        Self {
            tier2_domains: default_tier2_domains(),
            auto_attempt_unknown_domains: true,
            urgent_keywords: default_urgent_keywords(),
            max_attachment_mb: default_max_attachment_mb(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AppConfig {
    #[serde(default = "default_db_path")]
    pub database_path: String,

    #[serde(default = "default_watchfolder")]
    pub watchfolder_path: String,

    /// Each delivered video into `{TOKEN}_{YYYY-MM-DD}\` inside the
    /// watchfolder (P18.3), for a plain folder MCR moves to Dalet by hand. Off
    /// for a folder Dalet watches itself.
    #[serde(default)]
    pub watchfolder_per_journalist_day: bool,

    #[serde(default = "default_temp_path")]
    pub temp_path: String,

    #[serde(default = "default_bin_dir")]
    pub bin_dir: String,

    #[serde(default = "default_web_port")]
    pub web_port: u16,

    #[serde(default = "default_web_host")]
    pub web_host: String,

    #[serde(default)]
    pub security: SecurityConfig,

    #[serde(default)]
    pub tls: TlsConfig,

    #[serde(default)]
    pub log: crate::logging::LogConfig,

    #[serde(default)]
    pub parser: ParserConfig,

    #[serde(default)]
    pub graph: GraphConfig,

    /// How long a finished job's working files are kept before the nightly
    /// retention task removes them (plan P6.6).
    ///
    /// Only the *workspace* — the download and the intermediate transcode —
    /// not the delivered MXF, which belongs to playout, and not the job row,
    /// which is the record of what went to air.
    #[serde(default = "default_retention_days")]
    pub retention_days: i64,

    /// How long the text of each handled mail is kept for the MCR mail
    /// view (plan P7.6). The nightly retention task clears it after this;
    /// the mail's sender, subject and jobs stay. Also how far back the
    /// view's list reaches.
    #[serde(default = "default_mail_text_retention_days")]
    pub mail_text_retention_days: i64,

    /// Jobs downloading (or being sniffed) at once. A job hands its slot
    /// back when its source is on disk (plan P1.13).
    #[serde(default = "default_concurrent_downloads")]
    pub max_concurrent_downloads: usize,

    /// Encodes at once. CPU-bound: one 1080i50 MPEG-2 encode keeps about
    /// six cores busy, so more than cores/6 only slows each one down.
    #[serde(default = "default_concurrent_transcodes")]
    pub max_concurrent_transcodes: usize,

    // Email ingest: the mailbox itself is `graph` above (plan P4.7).
    /// Pre-Graph IMAP password, read so [`AppConfig::adopt_secrets`] can wipe
    /// it from an old config.json. IMAP is gone; the value is never stored,
    /// used or written back.
    #[serde(default, skip_serializing, rename = "email_password")]
    legacy_email_password: String,

    /// How often the mailbox is read (config v2, P13.7).
    #[serde(default)]
    pub mail: MailConfig,

    /// The LLM assist: server, model and policy (plan P4.4; config v2).
    ///
    /// There is deliberately no `system_prompt` any more (defect E-03): the
    /// deployed config.json overrode the tuned prompt with a one-liner and
    /// nobody could tell. An old file that still has the key loads fine; it
    /// is ignored, and the next save drops it.
    #[serde(default)]
    pub llm: LlmConfig,

    /// Page evidence of failed jobs and the repair mode (plan P10.1).
    #[serde(default = "repair_of_old_files")]
    pub repair: RepairConfig,

    /// Automatic retries of a failed job (P11.3a).
    #[serde(default)]
    pub retry: RetryConfig,

    /// Long videos wait for the desk (P23.3).
    #[serde(default)]
    pub clip: ClipConfig,

    /// File-locker links (P11.15).
    #[serde(default)]
    pub locker: LockerConfig,

    /// Event Log alerts (P11.14).
    #[serde(default)]
    pub alerts: AlertsConfig,

    /// yt-dlp paced per video platform (P11.4).
    #[serde(default)]
    pub pacing: PacingConfig,

    /// How much of the PC the encoder may use (P22.6).
    #[serde(default)]
    pub performance: PerformanceConfig,

    /// Delivered sources kept for a while after air (plan P1.7).
    #[serde(default)]
    pub archive: ArchiveConfig,

    /// Features on trial, each off unless switched on (P27.1).
    #[serde(default)]
    pub experimental: ExperimentalConfig,

    /// The optional Prometheus endpoint (plan P6.5).
    #[serde(default)]
    pub metrics: MetricsConfig,

    /// First-setup wizard (plan P7.12). A config.json written before the wizard
    /// existed has no key and reads as completed, so an upgrade never meets it;
    /// a config this version creates writes `false`.
    #[serde(default = "default_true")]
    pub setup_completed: bool,

    /// "beginner", "intermediate" or "it": which wizard mode was last chosen.
    #[serde(default = "default_setup_mode")]
    pub setup_mode: String,

    /// The link the wizard's last step, «Δοκιμαστική λήψη», runs through every
    /// stage into the watchfolder (P13.4). Default: [`DEFAULT_SETUP_TEST_URL`].
    #[serde(default = "default_setup_test_url")]
    pub setup_test_url: String,

    // Update settings
    #[serde(default = "default_channel")]
    pub ytdl_channel: String,

    #[serde(default = "default_true")]
    pub ytdl_auto_update_nightly: bool,

    // Adblock settings
    #[serde(default = "default_true")]
    pub adblock_enabled: bool,

    #[serde(default = "default_true")]
    pub adblock_hagezi_enabled: bool,

    #[serde(default = "default_true")]
    pub adblock_greek_enabled: bool,

    #[serde(default = "default_true")]
    pub adblock_auto_update_nightly: bool,

    #[serde(default)]
    pub adblock_ubol_extension_enabled: bool,

    // Tool overrides
    pub ffmpeg_path: Option<String>,
    pub ffprobe_path: Option<String>,
    pub bmxtranswrap_path: Option<String>,
    pub ytdl_path: Option<String>,
}

fn default_db_path() -> String {
    "data/omni.db".to_string()
}
fn default_watchfolder() -> String {
    "watchfolder".to_string()
}
fn default_temp_path() -> String {
    "temp".to_string()
}
fn default_bin_dir() -> String {
    "bin".to_string()
}
fn default_web_port() -> u16 {
    8080
}
fn default_web_host() -> String {
    "0.0.0.0".to_string()
}
fn default_concurrent_downloads() -> usize {
    3
}
fn default_concurrent_transcodes() -> usize {
    2
}
fn default_poll_interval() -> u64 {
    10
}

fn default_channel() -> String {
    "stable".to_string()
}
fn default_setup_mode() -> String {
    "beginner".to_string()
}
fn default_true() -> bool {
    true
}

/// The wizard's test link (P13.4): YouTube's first upload, "Me at the zoo",
/// 19 seconds with sound, online unchanged since 2005. Short, so the test
/// takes about a minute; YouTube, so it uses the same download path, pacing
/// and JavaScript runtime as the newsroom's links. Change `setup_test_url`
/// where YouTube is not reachable.
pub const DEFAULT_SETUP_TEST_URL: &str = "https://www.youtube.com/watch?v=jNQXAC9IVRw";

fn default_setup_test_url() -> String {
    DEFAULT_SETUP_TEST_URL.to_string()
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            database_path: default_db_path(),
            watchfolder_path: default_watchfolder(),
            watchfolder_per_journalist_day: false,
            temp_path: default_temp_path(),
            bin_dir: default_bin_dir(),
            web_port: default_web_port(),
            web_host: default_web_host(),
            security: SecurityConfig::default(),
            tls: TlsConfig::default(),
            log: crate::logging::LogConfig::default(),
            parser: ParserConfig::default(),
            graph: GraphConfig::default(),
            retention_days: default_retention_days(),
            mail_text_retention_days: default_mail_text_retention_days(),
            max_concurrent_downloads: default_concurrent_downloads(),
            max_concurrent_transcodes: default_concurrent_transcodes(),
            legacy_email_password: String::new(),
            mail: MailConfig::default(),
            llm: LlmConfig::default(),
            repair: RepairConfig::default(),
            retry: RetryConfig::default(),
            clip: ClipConfig::default(),
            locker: LockerConfig::default(),
            alerts: AlertsConfig::default(),
            pacing: PacingConfig::default(),
            performance: PerformanceConfig::default(),
            archive: ArchiveConfig::default(),
            experimental: ExperimentalConfig::default(),
            metrics: MetricsConfig::default(),
            setup_completed: false,
            setup_mode: default_setup_mode(),
            setup_test_url: default_setup_test_url(),
            ytdl_channel: default_channel(),
            ytdl_auto_update_nightly: true,
            adblock_enabled: true,
            adblock_hagezi_enabled: true,
            adblock_greek_enabled: true,
            adblock_auto_update_nightly: true,
            adblock_ubol_extension_enabled: false,
            ffmpeg_path: None,
            ffprobe_path: None,
            bmxtranswrap_path: None,
            ytdl_path: None,
        }
    }
}

/// Tell the operator, loudly, that `auth_mode` no longer does anything.
///
/// Serde ignores unknown fields, so an existing deployment that ran
/// `auth_mode: "open_mcr"` would upgrade into the new loopback-only default and
/// the MCR desk would meet a login screen with no explanation. The tightening
/// is deliberate — the old switch was open to the whole LAN — but it must not
/// be silent.
fn warn_on_removed_auth_mode(raw: &str, path: &Path) {
    let Ok(value) = serde_json::from_str::<serde_json::Value>(crate::config_v2::without_bom(raw)) else {
        return;
    };
    let Some(mode) = value.get("auth_mode").and_then(|v| v.as_str()) else {
        return;
    };
    if mode == "open_mcr" {
        tracing::warn!(
            config = ?path,
            "`auth_mode: open_mcr` has been removed: it opened the MCR panel to every host \
             that could reach the port. Access without login is now granted per client \
             network. Set security.mcr_open_networks to the newsroom subnet (e.g. \
             [\"10.20.0.0/16\"]); until then only loopback skips the login screen."
        );
    } else {
        tracing::warn!(
            config = ?path,
            "`auth_mode` has been removed and is ignored; see security.mcr_open_networks."
        );
    }
}

impl AppConfig {
    /// A brand-new installation (its database was just created, with the
    /// first-run account) always starts with setup pending (P13.5b), whatever
    /// config.json says: a hand-made or copied config.json without the key
    /// reads as completed (the rule for upgrades), and must not skip the
    /// wizard's test download. Returns whether it changed anything; the caller
    /// saves. Setup becomes complete only through the wizard's Finish or Skip.
    pub fn pending_setup_for_new_installation(&mut self, brand_new_database: bool) -> bool {
        if brand_new_database && self.setup_completed {
            self.setup_completed = false;
            return true;
        }
        false
    }

    /// The daemon's start-up step (P13.5b): on a brand-new database, setup is
    /// pending in memory and in config.json. The file is re-read and saved
    /// with only that change: environment overrides in `self` are never
    /// written (P4.9). Returns whether anything changed.
    pub fn settle_new_installation(&mut self, path: &Path, brand_new_database: bool) -> Result<bool> {
        if !self.pending_setup_for_new_installation(brand_new_database) {
            return Ok(false);
        }
        let mut on_disk = AppConfig::load_from_file(path)?;
        on_disk.setup_completed = false;
        on_disk.save_to_file(path)?;
        Ok(true)
    }

    pub fn load_from_file<P: AsRef<Path>>(path: P) -> Result<Self> {
        let p = path.as_ref();
        if p.exists() {
            let content = std::fs::read_to_string(p)
                .with_context(|| format!("Failed reading config file at {:?}", p))?;
            Self::from_text(&content, p)
        } else if let Some((config, copy)) = usable_last_good(p) {
            // P17.9c: the settings in force; nothing is written.
            tracing::warn!("{} is missing; its last good copy {} was read instead (nothing was written)", p.display(), copy.display());
            Ok(config)
        } else {
            // The defaults never replace a good copy (P17.9a).
            let config = AppConfig::default();
            config.save_with(p, false)?;
            Ok(config)
        }
    }

    /// config.json's text, read from `file`.
    fn from_text(content: &str, file: &Path) -> Result<Self> {
        // v1 keys are read as v2; a bad value names its key, value and fix (P13.7).
        let config = crate::config_v2::parse(content, file)?;
        warn_on_removed_auth_mode(content, file);
        Ok(config)
    }

    /// Write config.json.
    ///
    /// Secrets are `skip_serializing`, so they cannot reach this file even if
    /// a caller forgets. `secrets_never_reach_config_json` asserts it.
    pub fn save_to_file<P: AsRef<Path>>(&self, path: P) -> Result<()> {
        // A saved configuration the daemon can start on becomes the last good copy (P17.9a).
        self.save_with(path.as_ref(), crate::config_v2::fatal(self).is_empty())
    }

    fn save_with(&self, p: &Path, keep_copy: bool) -> Result<()> {
        if let Some(parent) = p.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("Failed creating directory for config {:?}", parent))?;
        }
        let json_str = serde_json::to_string_pretty(self)
            .context("Failed serializing AppConfig to JSON")?;
        // Where the folder refuses a new file, config.json is rewritten in
        // place; then its last good copy (P17.9a).
        save_bytes_with(p, json_str.as_bytes(), keep_copy, &write_replacing, &write_in_place)
            .with_context(|| format!("Failed writing config file {:?}", p))
    }

    /// Write the last good copy of `config` from this configuration (P17.9a),
    /// serialised as [`AppConfig::save_to_file`] does, so no secret reaches it.
    /// A copy that already holds exactly these bytes is not rewritten.
    pub fn refresh_last_good(&self, config: &Path) -> std::io::Result<Option<PathBuf>> {
        self.refresh_last_good_with(config, &write_replacing)
    }

    fn refresh_last_good_with(&self, config: &Path, replace: &dyn Fn(&Path, &[u8]) -> std::io::Result<()>) -> std::io::Result<Option<PathBuf>> {
        let json_str = serde_json::to_string_pretty(self)?;
        if let Some(copy) = last_good_path(config) {
            if std::fs::read(&copy).is_ok_and(|held| held == json_str.as_bytes()) {
                return Ok(Some(copy));
            }
        }
        write_last_good_with(config, json_str.as_bytes(), replace)
    }

    /// Move any plaintext secret out of config.json and load the real ones
    /// from the encrypted store (plan P2.6).
    ///
    /// Returns `true` when config.json needs rewriting because a secret was
    /// harvested from it. The caller must then save, or the plaintext stays on
    /// disk until something else happens to save.
    ///
    /// Idempotent: on every later start there is nothing to harvest and this
    /// just repopulates the runtime field.
    pub fn adopt_secrets(&mut self, store: &crate::secrets::SecretStore) -> Result<bool> {
        use crate::secrets::keys;

        let mut rewrote = false;

        if !self.legacy_email_password.is_empty() {
            // IMAP is gone (plan P4.7): nothing reads this password any more,
            // so it is dropped rather than moved into the store.
            self.legacy_email_password.clear();
            tracing::warn!(
                "Removed the old IMAP mailbox password from config.json; IMAP is no longer                  supported. The value is still in any backup of config.json taken before now."
            );
            rewrote = true;
        }
        for key in keys::RETIRED {
            if store.get_lossy(key).is_some() {
                store.remove(key).with_context(|| format!("Failed removing retired secret {key}"))?;
                tracing::warn!("Removed the retired secret `{key}` from the encrypted store.");
            }
        }

        // Always read back from the store, so the store is the single source
        // of truth and a secret removed there takes effect on restart.
        self.graph.client_secret = store.get_lossy(keys::GRAPH_CLIENT_SECRET).unwrap_or_default();
        self.llm.api_key = store.get_lossy(keys::LLM_API_KEY).unwrap_or_default();
        Ok(rewrote)
    }

    /// Apply the `OMNI_GRAPH_*` overrides ([`env_vars`]). An unset or blank
    /// variable leaves the setting alone. Returns the names applied, never
    /// the values, for the start-up log.
    ///
    /// Call after [`AppConfig::adopt_secrets`]: the environment wins over the
    /// store for the life of the process and is never written anywhere.
    pub fn apply_env_overrides(&mut self, get: impl Fn(&str) -> Option<String>) -> Vec<&'static str> {
        let mut applied = Vec::new();
        let targets: [(&'static str, &mut String); 5] = [
            (env_vars::GRAPH_TENANT_ID, &mut self.graph.tenant_id),
            (env_vars::GRAPH_CLIENT_ID, &mut self.graph.client_id),
            (env_vars::GRAPH_MAILBOX, &mut self.graph.mailbox),
            (env_vars::GRAPH_CLIENT_SECRET, &mut self.graph.client_secret),
            (env_vars::LLM_API_KEY, &mut self.llm.api_key),
        ];
        for (name, field) in targets {
            if let Some(value) = get(name).map(|v| v.trim().to_string()).filter(|v| !v.is_empty()) {
                *field = value;
                applied.push(name);
            }
        }
        applied
    }

    /// Resolve a config path against the **install directory** (plan P0.1, W-10).
    ///
    /// Under the Windows service the process working directory is
    /// `C:\Windows\System32`, so a CWD-relative path would silently create a
    /// second, empty `data/omni.db` there. Callers that hold an [`AppPaths`]
    /// use [`AppPaths::resolve`]; this is for call sites that have no
    /// `AppPaths` to hand. It discovers the root from the executable
    /// location, never from the CWD.
    pub fn resolve_path(&self, relative_or_absolute: &str) -> PathBuf {
        let p = Path::new(relative_or_absolute);
        if p.is_absolute() {
            return p.to_path_buf();
        }
        AppPaths::discover("config.json").resolve(relative_or_absolute)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::secrets::{keys, SecretStore};
    use tempfile::TempDir;

    /// P18.25: the mailbox is read every 10 s unless config.json sets another value.
    #[test]
    fn default_mail_poll_is_ten_seconds() {
        assert_eq!(AppConfig::default().mail.poll_interval_secs, 10);
        assert_eq!(MailConfig::default().poll_interval_secs, 10);
        let dir = TempDir::new().unwrap();
        let without = dir.path().join("without.json");
        std::fs::write(&without, r#"{ "web_port": 8091 }"#).unwrap();
        assert_eq!(AppConfig::load_from_file(&without).unwrap().mail.poll_interval_secs, 10);
        let with = dir.path().join("with.json");
        std::fs::write(&with, r#"{ "web_port": 8091, "mail": { "poll_interval_secs": 30 } }"#).unwrap();
        assert_eq!(AppConfig::load_from_file(&with).unwrap().mail.poll_interval_secs, 30, "a value in the file is not kept");
    }

    /// An installed layout (P17.9a): config.json with `data\` beside it.
    fn installed(port: u16) -> (TempDir, PathBuf) {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("config.json");
        // Saved before `data\` exists: the layout starts with no copy.
        AppConfig { web_port: port, ..AppConfig::default() }.save_to_file(&path).unwrap();
        std::fs::create_dir(dir.path().join("data")).unwrap();
        (dir, path)
    }

    fn json_of(port: u16) -> String {
        serde_json::to_string_pretty(&AppConfig { web_port: port, ..AppConfig::default() }).unwrap()
    }

    /// The service account's folder: config.json's own folder refuses a new file.
    fn refusing(folder: PathBuf) -> impl Fn(&Path, &[u8]) -> std::io::Result<()> {
        move |p: &Path, b: &[u8]| {
            if p.parent() == Some(folder.as_path()) {
                Err(std::io::Error::from(std::io::ErrorKind::PermissionDenied))
            } else {
                write_replacing(p, b)
            }
        }
    }

    /// An installed layout whose copy holds `port`, the settings in force.
    fn installed_with_copy(port: u16) -> (TempDir, PathBuf) {
        let (dir, path) = installed(port);
        AppConfig { web_port: port, ..AppConfig::default() }.save_to_file(&path).unwrap();
        assert_eq!(std::fs::read_to_string(last_good_path(&path).unwrap()).unwrap(), json_of(port));
        (dir, path)
    }

    /// P17.9a: a power cut (the process stops in the middle of the write) or a
    /// full disk during the in-place rewrite leaves half a config.json; the
    /// start runs on the copy, which holds the settings in force before that
    /// save, never the ones a failed save was writing.
    #[test]
    fn a_cut_in_place_write_falls_back_to_the_settings_in_force() {
        for power_cut in [false, true] {
            let (dir, path) = installed_with_copy(8080);
            let new = json_of(8097);
            let cut = |p: &Path, b: &[u8]| -> std::io::Result<()> {
                std::fs::write(p, &b[..b.len() / 2])?;
                if power_cut {
                    panic!("the power is cut");
                }
                Err(std::io::Error::other("disk full"))
            };
            let refuse = refusing(dir.path().to_path_buf());
            let saved = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| save_bytes_with(&path, new.as_bytes(), true, &refuse, &cut)));
            assert!(saved.map_or(true, |s| s.is_err()), "the save is not reported as done");

            assert!(AppConfig::load_from_file(&path).is_err(), "half a file must not parse");
            let loaded = load_or_last_good(&path).expect("the start runs on the copy");
            assert_eq!(loaded.config.web_port, 8080, "the settings in force, not the save that failed");
            let used = loaded.last_good.expect("said to run on the copy");
            assert_eq!(used.copy, dir.path().join("data").join("backups").join("config").join("config.json.last-good"));
            assert!(used.error.contains("is not valid JSON"), "{}", used.error);
        }
        // A writer that reports success over a short file: the save is done
        // as far as anyone knows, so the copy holds it.
        let (dir, path) = installed_with_copy(8080);
        let short = |p: &Path, b: &[u8]| std::fs::write(p, &b[..b.len() / 2]);
        save_bytes_with(&path, json_of(8097).as_bytes(), true, &refusing(dir.path().to_path_buf()), &short).unwrap();
        assert_eq!(load_or_last_good(&path).unwrap().config.web_port, 8097);
    }

    /// P17.9a: the copy is written after config.json, never before it.
    #[test]
    fn the_copy_is_written_after_config_json() {
        let (dir, path) = installed_with_copy(8080);
        let new = json_of(8098);
        let copy = last_good_path(&path).unwrap();
        let checked = std::cell::Cell::new(false);
        let in_place = |p: &Path, b: &[u8]| {
            assert!(std::fs::read_to_string(&copy).unwrap() == json_of(8080), "the copy changed before config.json");
            checked.set(true);
            write_in_place(p, b)
        };
        save_bytes_with(&path, new.as_bytes(), true, &refusing(dir.path().to_path_buf()), &in_place).unwrap();
        assert!(checked.get());
        assert_eq!(AppConfig::load_from_file(&path).unwrap().web_port, 8098);
        assert_eq!(std::fs::read_to_string(&copy).unwrap(), new, "the copy holds the save once it is done");
    }

    /// P17.9c: a missing config.json is read from its usable copy (a CLI
    /// command, `init_logging`) and nothing is written; with no copy, or a
    /// fatal one, the defaults are written as before and never reach the copy.
    #[test]
    fn a_missing_config_json_is_read_from_the_copy_and_nothing_is_written() {
        let (_dir, path) = installed_with_copy(8085);
        let copy = last_good_path(&path).unwrap();
        let before = std::fs::read(&copy).unwrap();
        std::fs::remove_file(&path).unwrap();
        assert_eq!(AppConfig::load_from_file(&path).unwrap().web_port, 8085, "the settings in force");
        assert!(!path.exists(), "config.json is not written from the copy");
        assert_eq!(std::fs::read(&copy).unwrap(), before, "the copy is left as it was");

        // No copy: the defaults are written, and no copy appears.
        std::fs::remove_file(&copy).unwrap();
        assert_eq!(AppConfig::load_from_file(&path).unwrap().web_port, AppConfig::default().web_port);
        assert!(path.exists(), "the defaults are written");
        assert!(!copy.exists(), "the defaults never become the copy");

        // A fatal copy is not used: the defaults are written, the copy is kept.
        std::fs::remove_file(&path).unwrap();
        std::fs::write(&copy, r#"{"web_port":0}"#).unwrap();
        assert_eq!(AppConfig::load_from_file(&path).unwrap().web_port, AppConfig::default().web_port);
        assert!(path.exists(), "the defaults are written");
        assert_eq!(std::fs::read(&copy).unwrap(), br#"{"web_port":0}"#, "the copy is left as it was");
    }

    /// P17.9c: the real start order. `init_logging` reads config.json first;
    /// a missing file must not be written with the defaults there, or the
    /// start-up read runs on them and the copy is overwritten.
    #[test]
    fn a_start_after_a_missing_config_json_runs_on_the_copy() {
        let (_dir, path) = installed_with_copy(8086);
        let copy = last_good_path(&path).unwrap();
        let before = std::fs::read(&copy).unwrap();
        std::fs::remove_file(&path).unwrap();
        AppConfig::load_from_file(&path).unwrap(); // init_logging
        let loaded = load_or_last_good(&path).unwrap();
        assert_eq!(loaded.config.web_port, 8086);
        let used = loaded.last_good.expect("said to run on the copy");
        assert!(used.missing);
        assert!(!path.exists(), "config.json is not written");
        assert_eq!(std::fs::read(&copy).unwrap(), before, "the copy is left as it was");
    }

    /// P17.9c: a brand-new database with config.json missing recreates it from
    /// the copy with setup pending; the defaults reach neither file.
    #[test]
    fn settle_new_installation_with_a_missing_config_json_restores_it_from_the_copy() {
        let (_dir, path) = installed_with_copy(8087);
        // An installation that finished setup (the default is pending).
        AppConfig { web_port: 8087, setup_completed: true, ..AppConfig::default() }.save_to_file(&path).unwrap();
        let copy = last_good_path(&path).unwrap();
        std::fs::remove_file(&path).unwrap();
        let mut config = load_or_last_good(&path).unwrap().config;
        assert!(config.setup_completed, "the copy says setup was completed");
        assert!(config.settle_new_installation(&path, true).unwrap());
        let on_disk = AppConfig::load_from_file(&path).unwrap();
        assert_eq!((on_disk.web_port, on_disk.setup_completed), (8087, false));
        assert_eq!(std::fs::read(&copy).unwrap(), std::fs::read(&path).unwrap(), "the copy holds the same save");
        let in_copy = crate::config_v2::parse(&std::fs::read_to_string(&copy).unwrap(), &copy).unwrap();
        assert_eq!(in_copy.web_port, 8087);
    }

    /// P17.9c: a config.json saved with a UTF-8 BOM (PowerShell 5.1, Notepad)
    /// is read as it is, not replaced by the copy; only one BOM is stripped.
    #[test]
    fn a_config_json_with_a_bom_is_used_and_not_replaced_by_the_copy() {
        let (_dir, path) = installed_with_copy(8088);
        std::fs::write(&path, format!("\u{FEFF}{}", json_of(8089))).unwrap();
        assert_eq!(AppConfig::load_from_file(&path).unwrap().web_port, 8089);
        let loaded = load_or_last_good(&path).unwrap();
        assert_eq!(loaded.config.web_port, 8089);
        assert!(loaded.last_good.is_none(), "{:?}", loaded.last_good);
        assert!(crate::config_v2::parse("\u{FEFF}\u{FEFF}{}", &path).is_err(), "only one BOM is stripped");
    }

    /// P17.9a: a missing config.json runs on the copy when there is one, and
    /// is not written; with none, the defaults are written as before.
    #[test]
    fn a_missing_config_json_runs_on_the_copy_when_there_is_one() {
        let (_dir, path) = installed_with_copy(8086);
        std::fs::remove_file(&path).unwrap();
        let loaded = load_or_last_good(&path).unwrap();
        assert_eq!(loaded.config.web_port, 8086);
        let used = loaded.last_good.expect("said to run on the copy");
        assert_eq!((used.error.as_str(), used.missing), ("config.json is missing", true));
        assert!(!path.exists(), "start-up does not write config.json from the copy");

        let (_dir, path) = installed(8080);
        std::fs::remove_file(&path).unwrap();
        let loaded = load_or_last_good(&path).unwrap();
        assert!(loaded.last_good.is_none());
        assert_eq!(loaded.config.web_port, AppConfig::default().web_port);
        assert!(path.exists(), "the defaults are written");
    }

    /// P17.9a: a config.json that exists but cannot be read is not wrong: it
    /// is tried again, and its error stands; the copy is not used.
    #[test]
    fn a_config_json_that_cannot_be_read_is_tried_again_and_never_replaced_by_the_copy() {
        let (_dir, path) = installed_with_copy(8087);
        let reads = std::cell::Cell::new(0);
        let held = |_: &Path| -> std::io::Result<Vec<u8>> {
            reads.set(reads.get() + 1);
            Err(std::io::Error::other("The process cannot access the file because it is being used by another process."))
        };
        let e = load_or_last_good_with(&path, &held, std::time::Duration::ZERO).expect_err("the copy was used for a file that is only held");
        assert_eq!(reads.get(), CONFIG_READ_TRIES);
        assert!(format!("{e:#}").contains("Failed reading config file"), "{e:#}");

        // Held for a moment: the third try reads it.
        AppConfig { web_port: 8088, ..AppConfig::default() }.save_to_file(&path).unwrap();
        std::fs::write(last_good_path(&path).unwrap(), json_of(8087)).unwrap();
        reads.set(0);
        let briefly = |p: &Path| {
            reads.set(reads.get() + 1);
            if reads.get() < 3 { Err(std::io::Error::other("held")) } else { std::fs::read(p) }
        };
        let loaded = load_or_last_good_with(&path, &briefly, std::time::Duration::ZERO).unwrap();
        assert_eq!((loaded.config.web_port, loaded.last_good.is_none(), reads.get()), (8088, true, 3));
    }

    /// P17.9a: a write cut inside a Greek letter leaves bytes that are not
    /// UTF-8: a file that is wrong, not one that cannot be read, so the start
    /// runs on the copy, without trying the read again.
    #[test]
    fn a_config_json_cut_inside_a_greek_letter_runs_on_the_copy() {
        let (_dir, path) = installed_with_copy(8084);
        let whole = json_of(8099).into_bytes();
        let greek = whole.windows("ΕΚΤΑΚΤΟ".len()).position(|w| w == "ΕΚΤΑΚΤΟ".as_bytes()).expect("the default config holds Greek text");
        std::fs::write(&path, &whole[..greek + 1]).unwrap();
        assert!(std::str::from_utf8(&std::fs::read(&path).unwrap()).is_err(), "cut inside the two-byte letter");
        assert!(AppConfig::load_from_file(&path).is_err());

        let loaded = load_or_last_good(&path).expect("the start runs on the copy");
        assert_eq!(loaded.config.web_port, 8084);
        let used = loaded.last_good.expect("said to run on the copy");
        assert!(used.error.contains("config.json is not valid UTF-8 text"), "{}", used.error);
        assert!(!used.missing);

        let reads = std::cell::Cell::new(0);
        let counted = |p: &Path| {
            reads.set(reads.get() + 1);
            std::fs::read(p)
        };
        std::fs::remove_file(last_good_path(&path).unwrap()).unwrap();
        let e = load_or_last_good_with(&path, &counted, std::time::Duration::ZERO).expect_err("no copy: the error stands");
        assert!(format!("{e:#}").contains("is not valid UTF-8 text"), "{e:#}");
        assert_eq!(reads.get(), 1, "bytes that are not UTF-8 are not read again");
    }

    /// The same with a real file held open without sharing, as a backup agent does.
    #[cfg(windows)]
    #[test]
    fn a_config_json_held_open_by_another_program_is_not_replaced_by_the_copy() {
        use std::os::windows::fs::OpenOptionsExt;
        let (_dir, path) = installed_with_copy(8089);
        let lock = std::fs::OpenOptions::new().read(true).share_mode(0).open(&path).unwrap();
        let e = load_or_last_good(&path).expect_err("the copy was used for a file that is only held");
        assert!(format!("{e:#}").contains("Failed reading config file"), "{e:#}");
        drop(lock);
        assert_eq!(load_or_last_good(&path).unwrap().config.web_port, 8089);
    }

    /// P17.9a: a config.json that parses is used, even beside a different copy
    /// (a crash between the copy and the in-place write: the save did not happen).
    #[test]
    fn a_good_config_json_never_falls_back_to_the_copy() {
        let (_dir, path) = installed(8091);
        let copy = last_good_path(&path).unwrap();
        std::fs::create_dir_all(copy.parent().unwrap()).unwrap();
        std::fs::write(&copy, json_of(8092)).unwrap();
        let loaded = load_or_last_good(&path).unwrap();
        assert!(loaded.last_good.is_none());
        assert_eq!(loaded.config.web_port, 8091);
    }

    /// P17.9a: a save that creates config.json (the service ran on the copy,
    /// an admin saves a setting) writes the copy too.
    #[test]
    fn a_save_that_creates_config_json_writes_the_copy() {
        let dir = TempDir::new().unwrap();
        std::fs::create_dir(dir.path().join("data")).unwrap();
        let path = dir.path().join("config.json");
        AppConfig { web_port: 8083, ..AppConfig::default() }.save_to_file(&path).unwrap();
        assert_eq!(std::fs::read_to_string(last_good_path(&path).unwrap()).unwrap(), json_of(8083));
    }

    /// P17.9a: every save writes the copy, atomic or in place; a configuration
    /// the daemon would refuse writes none; with no `data\` there is no copy
    /// and the save still succeeds.
    #[test]
    fn every_save_of_an_existing_config_writes_the_copy() {
        let (dir, path) = installed(8080);
        let copy = last_good_path(&path).unwrap();
        AppConfig { web_port: 8081, ..AppConfig::default() }.save_to_file(&path).unwrap();
        assert_eq!(std::fs::read_to_string(&copy).unwrap(), json_of(8081), "the atomic save writes the copy");

        let refuse = refusing(dir.path().to_path_buf());
        for port in [8093, 8094] {
            save_bytes_with(&path, json_of(port).as_bytes(), true, &refuse, &write_in_place).unwrap();
            assert_eq!(std::fs::read_to_string(&copy).unwrap(), json_of(port));
            assert_eq!(AppConfig::load_from_file(&path).unwrap().web_port, port);
        }
        AppConfig { web_port: 0, ..AppConfig::default() }.save_to_file(&path).unwrap();
        assert_eq!(std::fs::read_to_string(&copy).unwrap(), json_of(8094), "a fatal configuration never becomes the copy");

        let bare = TempDir::new().unwrap();
        let path = bare.path().join("config.json");
        AppConfig::default().save_to_file(&path).unwrap();
        assert_eq!(last_good_path(&path), None);
        save_bytes_with(&path, json_of(8095).as_bytes(), true, &refusing(bare.path().to_path_buf()), &write_in_place).unwrap();
        assert_eq!(AppConfig::load_from_file(&path).unwrap().web_port, 8095);
        let names: Vec<String> = std::fs::read_dir(bare.path()).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
        assert_eq!(names, ["config.json"], "no copy and no folder made for it");
        assert_eq!(last_good_path(Path::new("config.json")), None, "a relative path has no copy");
    }

    /// P17.9a: a copy that does not parse, or would stop the daemon, is not
    /// used: config.json's own error comes back.
    #[test]
    fn a_bad_or_fatal_copy_is_not_used() {
        for held in ["{ \"web_port\": 80", "{ \"web_port\": 0 }"] {
            let (_dir, path) = installed(8080);
            std::fs::write(&path, "{ \"web_port\": 8099,").unwrap();
            let original = format!("{:#}", AppConfig::load_from_file(&path).unwrap_err());
            let copy = last_good_path(&path).unwrap();
            std::fs::create_dir_all(copy.parent().unwrap()).unwrap();
            std::fs::write(&copy, held).unwrap();
            let e = load_or_last_good(&path).err().unwrap_or_else(|| panic!("the copy {held} was used"));
            assert_eq!(format!("{e:#}"), original);
        }
    }

    /// P17.9a: a config.json that parses but would stop the daemon (here a
    /// `web_port` of 0) runs on a usable copy; with none, the fatal
    /// configuration comes back for the daemon's own check to refuse.
    #[test]
    fn a_fatal_config_json_runs_on_the_copy_when_there_is_one() {
        let (_dir, path) = installed(8080);
        AppConfig { web_port: 0, ..AppConfig::default() }.save_to_file(&path).unwrap();
        let loaded = load_or_last_good(&path).unwrap();
        assert!(loaded.last_good.is_none(), "no copy yet");
        assert_eq!(loaded.config.web_port, 0);
        assert!(!crate::config_v2::fatal(&loaded.config).is_empty());

        let copy = last_good_path(&path).unwrap();
        std::fs::create_dir_all(copy.parent().unwrap()).unwrap();
        std::fs::write(&copy, json_of(8090)).unwrap();
        let loaded = load_or_last_good(&path).unwrap();
        assert_eq!(loaded.config.web_port, 8090, "the copy, not the fatal config.json");
        let used = loaded.last_good.expect("said to run on the copy");
        assert_eq!(used.copy, copy);
        assert!(used.error.starts_with("config.json cannot be used: ") && used.error.contains("web_port"), "{}", used.error);
    }

    /// P17.9a: the start-up refresh writes the copy without a secret, and
    /// leaves a copy that already holds the same bytes alone.
    #[test]
    fn refresh_last_good_writes_no_secret_and_no_identical_bytes() {
        let (_dir, path) = installed(8080);
        let mut config = AppConfig::load_from_file(&path).unwrap();
        config.legacy_email_password = "legacy-secret-value".into();
        config.graph.client_secret = "plaintext-graph-secret".into();
        config.llm.api_key = "plaintext-llm-key".into();
        let writes = std::cell::Cell::new(0);
        let counting = |p: &Path, b: &[u8]| {
            writes.set(writes.get() + 1);
            write_replacing(p, b)
        };
        let copy = config.refresh_last_good_with(&path, &counting).unwrap().expect("installed layout");
        assert_eq!(writes.get(), 1);
        let text = std::fs::read_to_string(&copy).unwrap();
        for secret in ["legacy-secret-value", "plaintext-graph-secret", "plaintext-llm-key", "client_secret", "email_password"] {
            assert!(!text.contains(secret), "`{secret}` reached the copy: {text}");
        }
        assert_eq!(config.refresh_last_good_with(&path, &counting).unwrap(), Some(copy.clone()));
        assert_eq!(writes.get(), 1, "identical bytes are not rewritten");
        config.web_port = 8096;
        config.refresh_last_good(&path).unwrap();
        assert_eq!(AppConfig::load_from_file(&copy).unwrap().web_port, 8096);
    }

    /// P17.9a: the real in-place writer replaces the content, and a shorter
    /// content leaves no tail of the old one.
    #[test]
    fn the_in_place_writer_leaves_no_tail() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("config.json");
        std::fs::write(&path, "a much longer old content than the new one").unwrap();
        write_in_place(&path, b"short").unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "short");
        write_in_place(&path, b"a longer content again").unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "a longer content again");
    }

    /// P13.3b: config.json is written whole, through a file that takes its place;
    /// nothing is left next to it, and a refused write leaves it as it was.
    #[test]
    fn config_json_is_replaced_whole_and_nothing_is_left_beside_it() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("config.json");
        let mut c = AppConfig::default();
        c.save_to_file(&path).unwrap();
        c.web_port = 8097;
        c.save_to_file(&path).unwrap();
        assert_eq!(AppConfig::load_from_file(&path).unwrap().web_port, 8097);
        let names: Vec<String> = std::fs::read_dir(dir.path()).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
        assert_eq!(names, ["config.json"], "no temporary file is left");

        // The temporary file cannot be made (its name is taken by a folder): the
        // write fails, nothing is cut short, and config.json is as it was.
        let before = std::fs::read_to_string(&path).unwrap();
        std::fs::create_dir(dir.path().join(format!(".config.json.{}.tmp", std::process::id()))).unwrap();
        assert!(write_replacing(&path, b"{ half").is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), before);
    }

    /// P13.5b: a config.json without the key reads as completed (an upgrade),
    /// but on a brand-new installation setup is pending all the same.
    #[test]
    fn a_new_installation_starts_with_setup_pending_whatever_config_json_says() {
        let mut copied: AppConfig = serde_json::from_str(r#"{ "web_port": 8085 }"#).unwrap();
        assert!(copied.setup_completed, "the upgrade rule");
        assert!(copied.pending_setup_for_new_installation(true));
        assert!(!copied.setup_completed);
        assert!(!copied.pending_setup_for_new_installation(true), "once");

        let mut used: AppConfig = serde_json::from_str("{}").unwrap();
        assert!(!used.pending_setup_for_new_installation(false), "an installation in use keeps what it has");
        assert!(used.setup_completed);
    }

    /// P13.5b/P13.8d: the start-up step as the daemon runs it: a fresh
    /// database (the first-run account was just created) and a config.json
    /// without the key end with setup pending, in memory and in the file, and
    /// the environment's values are not written.
    #[test]
    fn the_start_up_step_leaves_a_fresh_installation_pending_in_the_file() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("config.json");
        std::fs::write(&path, r#"{ "web_port": 8086 }"#).unwrap();
        let repo = crate::repository::Repository::new(dir.path().join("omni.db")).unwrap();
        let brand_new = repo.ensure_default_admin().unwrap();
        assert!(brand_new);
        let mut config = AppConfig::load_from_file(&path).unwrap();
        assert!(config.setup_completed, "no key: read as completed");
        config.graph.mailbox = "from-env@station.example".into(); // an environment override
        assert!(config.settle_new_installation(&path, brand_new).unwrap());
        assert!(!config.setup_completed);
        let on_disk = AppConfig::load_from_file(&path).unwrap();
        assert!(!on_disk.setup_completed);
        assert_eq!((on_disk.web_port, on_disk.graph.mailbox.as_str()), (8086, ""), "only the flag changed");
        // The next start: the database is no longer new; nothing changes.
        assert!(!repo.ensure_default_admin().unwrap());
        assert!(!config.settle_new_installation(&path, false).unwrap());
    }

    #[test]
    fn an_old_config_without_setup_keys_reads_as_completed() {
        let old: AppConfig = serde_json::from_str("{}").unwrap();
        assert!(old.setup_completed, "an upgrade must never meet the wizard");
        assert_eq!(old.setup_mode, "beginner");
        let marked: AppConfig = serde_json::from_str(r#"{"setup_completed":false}"#).unwrap();
        assert!(!marked.setup_completed);
    }

    #[test]
    fn a_config_created_fresh_writes_setup_not_completed() {
        assert!(!AppConfig::default().setup_completed);
        let dir = TempDir::new().unwrap();
        let p = dir.path().join("config.json");
        let created = AppConfig::load_from_file(&p).unwrap();
        assert!(!created.setup_completed);
        let again = AppConfig::load_from_file(&p).unwrap();
        assert!(!again.setup_completed, "the written file must say false, not omit the key");
        assert!(std::fs::read_to_string(&p).unwrap().contains("\"setup_completed\": false"));
    }

    #[test]
    fn a_config_without_archive_keeps_sources_14_days_in_archive() {
        let old: AppConfig = serde_json::from_str("{}").unwrap();
        assert!(old.archive.enabled);
        assert_eq!(old.archive.retention_days, 14);
        assert_eq!(old.archive.path, "archive");
        let partial: AppConfig = serde_json::from_str(r#"{"archive":{"enabled":false}}"#).unwrap();
        assert!(!partial.archive.enabled);
        assert_eq!(partial.archive.retention_days, 14);
        assert_eq!(partial.archive.path, "archive");
    }

    #[test]
    fn a_config_without_metrics_is_off_and_loopback_only() {
        let old: AppConfig = serde_json::from_str("{}").unwrap();
        assert!(!old.metrics.enabled);
        assert_eq!(old.metrics.allow_networks, vec!["127.0.0.1/32", "::1/128"]);
        let partial: AppConfig = serde_json::from_str(r#"{"metrics":{"enabled":true}}"#).unwrap();
        assert!(partial.metrics.enabled);
        assert_eq!(partial.metrics.allow_networks, vec!["127.0.0.1/32", "::1/128"]);
        let own: AppConfig =
            serde_json::from_str(r#"{"metrics":{"allow_networks":["10.1.2.0/24","junk"]}}"#).unwrap();
        assert!(!own.metrics.enabled);
        let nets = own.metrics.networks();
        assert!(nets.contains("10.1.2.9".parse().unwrap()));
        assert!(!nets.contains("127.0.0.1".parse().unwrap()), "a set list replaces the default");
    }

    /// P11.9: a config this version creates runs the ladder in shadow; it is
    /// written out with the mode, so the next start reads shadow too.
    #[test]
    fn a_new_config_runs_repair_in_shadow_and_keeps_it() {
        let fresh = AppConfig::default();
        assert_eq!(fresh.repair.mode, RepairMode::Shadow);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        let loaded = AppConfig::load_from_file(&path).unwrap();
        assert_eq!(loaded.repair.mode, RepairMode::Shadow, "a missing config.json is created as new");
        assert!(std::fs::read_to_string(&path).unwrap().contains("\"mode\": \"shadow\""));
        assert_eq!(AppConfig::load_from_file(&path).unwrap().repair.mode, RepairMode::Shadow);
    }

    #[test]
    fn the_live_repair_mode_is_shared_by_its_clones() {
        let live = LiveRepairMode::new(RepairMode::Shadow);
        let worker = live.clone();
        assert_eq!(worker.get(), RepairMode::Shadow);
        live.set(RepairMode::Hold);
        assert_eq!(worker.get(), RepairMode::Hold);
        live.set(RepairMode::Off);
        assert_eq!(worker.get(), RepairMode::Off);
    }

    #[test]
    fn the_locker_section_defaults_and_its_size_limit_is_at_least_a_gigabyte() {
        // P11.15a2: an old file without the section gets 20 GB.
        let old: AppConfig = serde_json::from_str("{}").unwrap();
        assert_eq!(old.locker.max_file_gb, 20);
        assert_eq!(old.locker.max_file_bytes(), 20 << 30);
        let set: AppConfig = serde_json::from_str(r#"{"locker":{"max_file_gb":5}}"#).unwrap();
        assert_eq!(set.locker.max_file_bytes(), 5 << 30);
        let zero: AppConfig = serde_json::from_str(r#"{"locker":{"max_file_gb":0}}"#).unwrap();
        assert_eq!(zero.locker.max_file_bytes(), 1 << 30, "read as at least 1 GB");
        // P11.15b: direct shares on, the browser capture off, unless the file says otherwise.
        assert!(old.locker.direct_shares && !old.locker.browser_capture);
        assert!(set.locker.direct_shares && !set.locker.browser_capture, "a section without the switches");
        let switched: AppConfig = serde_json::from_str(r#"{"locker":{"direct_shares":false,"browser_capture":true}}"#).unwrap();
        assert!(!switched.locker.direct_shares && switched.locker.browser_capture);
        assert_eq!(AppConfig::default().locker, LockerConfig::default());
    }

    #[test]
    fn repair_section_defaults_and_parses() {
        let old: AppConfig = serde_json::from_str("{}").unwrap();
        assert_eq!(old.repair.mode, RepairMode::Off);
        assert_eq!(old.repair.evidence_days, 14);
        assert_eq!(old.repair.evidence_max_mb, 200);
        assert_eq!(old.repair.hold_hours, 24);
        assert_eq!(old.repair.held_max_gb, 20);
        let section_without_mode: AppConfig = serde_json::from_str(r#"{"repair":{"evidence_days":3}}"#).unwrap();
        assert_eq!(section_without_mode.repair.mode, RepairMode::Off, "an old file's missing mode stays off");
        let set: AppConfig = serde_json::from_str(r#"{"repair":{"mode":"shadow","evidence_days":3}}"#).unwrap();
        assert_eq!(set.repair.mode, RepairMode::Shadow);
        assert_eq!(set.repair.evidence_days, 3);
        assert_eq!(set.repair.evidence_max_mb, 200);
    }

    #[test]
    fn retry_section_defaults_and_parses() {
        let check = |r: &RetryConfig, want: (i64, i64, i64, i64)| {
            assert_eq!((r.max_age_mins, r.late_after_mins, r.late_after_urgent_mins, r.second_chance_window_mins), want);
        };
        // A config without the section loads with the owner's numbers.
        let old: AppConfig = serde_json::from_str("{}").unwrap();
        check(&old.retry, (120, 10, 5, 120));
        check(&AppConfig::default().retry, (120, 10, 5, 120));
        check(&RetryConfig::default(), (120, 10, 5, 120));
        // A key that is set is taken; the others keep their defaults.
        let set: AppConfig = serde_json::from_str(r#"{"retry":{"max_age_mins":60,"late_after_urgent_mins":3}}"#).unwrap();
        check(&set.retry, (60, 10, 3, 120));
        let all: AppConfig = serde_json::from_str(
            r#"{"retry":{"max_age_mins":200,"late_after_mins":15,"late_after_urgent_mins":7,"second_chance_window_mins":90}}"#,
        )
        .unwrap();
        check(&all.retry, (200, 15, 7, 90));
        // Saved and read back unchanged.
        let back: AppConfig = serde_json::from_str(&serde_json::to_string(&all).unwrap()).unwrap();
        check(&back.retry, (200, 15, 7, 90));
    }

    /// P23.3: a 1.4.0 config asks over 30 minutes; 0 stays 0; the running
    /// value is never over 3 hours; the example has the default.
    #[test]
    fn clip_section_defaults_and_parses() {
        let old: AppConfig = serde_json::from_str("{}").unwrap();
        assert_eq!(old.clip.ask_over_mins, 30);
        let empty: AppConfig = serde_json::from_str(r#"{"clip":{"_comment":"x"}}"#).unwrap();
        assert_eq!(empty.clip, ClipConfig::default());
        let off: AppConfig = serde_json::from_str(r#"{"clip":{"ask_over_mins":0}}"#).unwrap();
        let back: AppConfig = serde_json::from_str(&serde_json::to_string(&off).unwrap()).unwrap();
        assert_eq!(back.clip.ask_over_mins, 0);
        let live = LiveClip::new(old.clip);
        let shared = live.clone();
        assert_eq!(shared.ask_over_mins(), 30);
        live.set(ClipConfig { ask_over_mins: 999 });
        assert_eq!(shared.ask_over_mins(), 180);
        let example: AppConfig = serde_json::from_str(include_str!("../../../config.example.json")).unwrap();
        assert_eq!(example.clip, ClipConfig::default());
    }

    /// P17.56: the shipped example names every top-level setting the daemon
    /// writes, except the short list below; its archive and log sections hold
    /// the real defaults.
    #[test]
    fn the_example_names_every_top_level_setting() {
        // Each with the reason it is left out of the example.
        const NOT_IN_EXAMPLE: &[(&str, &str)] = &[
            ("parser", "long built-in domain and keyword lists; a copy would stop a config getting new defaults"),
            ("setup_test_url", "the wizard's built-in test link; the wizard sets it"),
        ];
        let example: serde_json::Value =
            serde_json::from_str(include_str!("../../../config.example.json")).unwrap();
        let written = serde_json::to_value(AppConfig::default()).unwrap();
        let missing: Vec<&String> = written
            .as_object()
            .unwrap()
            .keys()
            .filter(|k| example.get(k.as_str()).is_none() && !NOT_IN_EXAMPLE.iter().any(|(n, _)| n == k))
            .collect();
        assert!(missing.is_empty(), "config.example.json lacks {missing:?}");
        for (name, reason) in NOT_IN_EXAMPLE {
            assert!(written.get(name).is_some(), "{name} is exempt ({reason}) but no longer written");
        }
        let defaults = AppConfig::default();
        let back: AppConfig = serde_json::from_value(example).unwrap();
        assert_eq!(
            (back.archive.enabled, back.archive.retention_days, back.archive.path.as_str()),
            (defaults.archive.enabled, defaults.archive.retention_days, defaults.archive.path.as_str())
        );
        assert_eq!(
            (back.log.filter.as_str(), back.log.json, back.log.retention_days, back.log.max_total_mb),
            (defaults.log.filter.as_str(), defaults.log.json, defaults.log.retention_days, defaults.log.max_total_mb)
        );
    }

    /// P27.1: an old file loads with the feature off and nothing set; the
    /// section survives a save, is a known one, and a wrong path never stops the start.
    #[test]
    fn experimental_section_is_off_by_default_and_round_trips() {
        let old: AppConfig = serde_json::from_str("{}").unwrap();
        assert_eq!(old.experimental, ExperimentalConfig { ingest_copy_enabled: false, ingest_copy_path: String::new() });
        let doc = serde_json::json!({
            "experimental": { "_comment": "x", "ingest_copy_enabled": true, "ingest_copy_path": r"\\dalet.example\ingest" }
        });
        assert!(crate::config_v2::unknown_keys(&doc).is_empty(), "the section is reported as unknown");
        let on: AppConfig = serde_json::from_value(doc).unwrap();
        let back: AppConfig = serde_json::from_str(&serde_json::to_string(&on).unwrap()).unwrap();
        assert_eq!(back.experimental, ExperimentalConfig { ingest_copy_enabled: true, ingest_copy_path: r"\\dalet.example\ingest".into() });
        for path in ["", "relative\\x"] {
            let mut c = on.clone();
            c.experimental.ingest_copy_path = path.into();
            assert!(crate::config_v2::fatal(&c).is_empty(), "{path:?} stops the daemon");
        }
    }

    /// P11.4: one run per platform, 8 s apart, unless set; a config without
    /// the section loads; a key that is set is taken as written (clamped where used).
    #[test]
    fn pacing_section_defaults_and_parses() {
        let check = |p: &PacingConfig, want: (i64, i64)| assert_eq!((p.per_host_concurrency, p.min_gap_secs), want);
        let old: AppConfig = serde_json::from_str("{}").unwrap();
        check(&old.pacing, (1, 8));
        check(&AppConfig::default().pacing, (1, 8));
        check(&PacingConfig::default(), (1, 8));
        let set: AppConfig = serde_json::from_str(r#"{"pacing":{"min_gap_secs":0}}"#).unwrap();
        check(&set.pacing, (1, 0));
        let all: AppConfig =
            serde_json::from_str(r#"{"pacing":{"_comment":"x","per_host_concurrency":2,"min_gap_secs":20}}"#).unwrap();
        check(&all.pacing, (2, 20));
        let back: AppConfig = serde_json::from_str(&serde_json::to_string(&all).unwrap()).unwrap();
        check(&back.pacing, (2, 20));
        // The shipped example names the section with the defaults.
        let example: serde_json::Value =
            serde_json::from_str(include_str!("../../../config.example.json")).unwrap();
        assert_eq!(example["pacing"]["per_host_concurrency"], 1);
        assert_eq!(example["pacing"]["min_gap_secs"], 8);
    }

    /// P22.6: a 1.3.0 config runs as it did (every processor, no GPU); the
    /// example has the defaults; another share is read as the nearest.
    #[test]
    fn performance_section_defaults_and_parses() {
        let old: AppConfig = serde_json::from_str("{}").unwrap();
        let p = old.performance;
        assert_eq!((p.cpu_percent, p.low_priority, p.gpu_decode, p.auto_tune), (100, true, GpuDecode::Off, true));
        let one: AppConfig = serde_json::from_str(r#"{"performance":{"_comment":"x","gpu_decode":"auto"}}"#).unwrap();
        assert_eq!(one.performance, PerformanceConfig { gpu_decode: GpuDecode::Auto, ..PerformanceConfig::default() });
        let back: AppConfig = serde_json::from_str(&serde_json::to_string(&one).unwrap()).unwrap();
        assert_eq!(back.performance, one.performance);
        let example: AppConfig = serde_json::from_str(include_str!("../../../config.example.json")).unwrap();
        assert_eq!(example.performance, PerformanceConfig::default());
        for (written, used) in [(100, 100), (75, 75), (60, 50), (70, 75), (0, 25), (-5, 25), (900, 100), (i64::MAX, 100), (i64::MIN, 25)] {
            assert_eq!(PerformanceConfig { cpu_percent: written, ..PerformanceConfig::default() }.cpu_percent_used(), used, "{written}");
        }
    }

    /// P22.6: three software reruns in a row switch GPU decoding off for the
    /// sharers at once; a good one in between starts the count again, and so does
    /// the next save.
    #[tokio::test]
    async fn three_gpu_fallbacks_in_a_row_switch_gpu_decoding_off() {
        let on = PerformanceConfig { gpu_decode: GpuDecode::Auto, ..PerformanceConfig::default() };
        let live = LivePerformance::new(on);
        let engine = live.clone();
        for worked in [false, false, true, false, false] {
            engine.note_gpu(worked);
        }
        assert_eq!(live.get().gpu_decode, GpuDecode::Auto, "never three in a row");
        engine.note_gpu(false);
        assert_eq!(live.get(), PerformanceConfig { gpu_decode: GpuDecode::Off, ..on });
        tokio::time::timeout(std::time::Duration::from_secs(5), live.gpu_gave_up()).await.expect("the panel is told");

        assert!(live.gpu_off_by_itself());
        live.set(on);
        assert!(!live.gpu_off_by_itself(), "the next save starts again");
        assert_eq!(live.get().gpu_decode, GpuDecode::Auto);
    }

    #[test]
    fn auto_delivery_after_five_approvals_by_default_and_zero_means_never() {
        let old: AppConfig = serde_json::from_str(r#"{"repair":{"mode":"hold"}}"#).unwrap();
        assert_eq!(old.repair.auto_deliver_after_approvals, 5, "a missing key is the owner's 5");
        assert_eq!(AppConfig::default().repair.auto_deliver_after_approvals, 5);
        let never: AppConfig = serde_json::from_str(r#"{"repair":{"auto_deliver_after_approvals":0}}"#).unwrap();
        assert_eq!(never.repair.auto_deliver_after_approvals, 0);
        let three: AppConfig = serde_json::from_str(r#"{"repair":{"auto_deliver_after_approvals":3}}"#).unwrap();
        assert_eq!(three.repair.auto_deliver_after_approvals, 3);
        assert!(old.repair.auto_approve && AppConfig::default().repair.auto_approve, "a missing key is on (P28.2)");
        let off: AppConfig = serde_json::from_str(r#"{"repair":{"auto_approve":false}}"#).unwrap();
        assert!(!off.repair.auto_approve);
    }

    #[test]
    fn the_repair_model_rung_is_off_by_default_and_needs_a_model_name() {
        let old: AppConfig = serde_json::from_str("{}").unwrap();
        let r = &old.repair;
        assert!(!r.llm_enabled && r.llm_model.is_none(), "off, and no model fallback");
        assert_eq!((r.llm_timeout_secs, r.llm_max_tokens, r.llm_max_calls_per_day), (60, 4000, 15));
        assert_eq!(r.llm_reasoning_effort.as_deref(), Some("medium"));
        let set: AppConfig = serde_json::from_str(
            r#"{"repair":{"llm_enabled":true,"llm_model":"model-x","llm_reasoning_effort":null,"llm_max_calls_per_day":5}}"#,
        )
        .unwrap();
        assert!(set.repair.llm_enabled);
        assert_eq!(set.repair.llm_model.as_deref(), Some("model-x"));
        assert_eq!(set.repair.llm_reasoning_effort, None);
        assert_eq!(set.repair.llm_max_calls_per_day, 5);
        assert_eq!(set.repair.llm_timeout_secs, 60);
    }

    #[test]
    fn secrets_never_reach_config_json() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("config.json");

        let mut config = AppConfig::default();
        config.graph.client_secret = "plaintext-graph-secret".to_string();
        config.save_to_file(&path).unwrap();

        let written = std::fs::read_to_string(&path).unwrap();
        assert!(
            !written.contains("plaintext-graph-secret"),
            "the Graph secret was written to config.json: {written}"
        );
        assert!(!written.contains("client_secret"), "the key itself should not be emitted either: {written}");
    }

    #[test]
    fn an_old_imap_password_is_wiped_from_config_json_and_not_kept() {
        // A config.json from before P4.7, with the IMAP password (and its
        // server fields) still in it, and the password in the store as well.
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("config.json");
        std::fs::write(
            &path,
            r#"{ "imap_server": "outlook.office365.com", "imap_port": 993,
                 "email_address": "ingest@example.gr", "email_password": "legacy-secret-value" }"#,
        )
        .unwrap();
        let store = SecretStore::new(dir.path().join("secrets.bin"));
        store.set("mail.password", "legacy-secret-value").unwrap();

        let mut config = AppConfig::load_from_file(&path).unwrap();
        assert!(config.adopt_secrets(&store).unwrap(), "the caller must be told to rewrite config.json");
        assert_eq!(store.get("mail.password").unwrap(), None, "the retired secret stays in the store");

        config.save_to_file(&path).unwrap();
        let written = std::fs::read_to_string(&path).unwrap();
        assert!(!written.contains("legacy-secret-value"), "{written}");
        assert!(!written.contains("imap"), "IMAP settings survived the rewrite: {written}");

        // Second start: nothing left to wipe.
        let mut config2 = AppConfig::load_from_file(&path).unwrap();
        assert!(!config2.adopt_secrets(&store).unwrap());
    }

    #[test]
    fn removing_a_secret_from_the_store_takes_effect_on_the_next_load() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("config.json");
        AppConfig::default().save_to_file(&path).unwrap();

        let store = SecretStore::new(dir.path().join("secrets.bin"));
        store.set(keys::GRAPH_CLIENT_SECRET, "current-value").unwrap();

        let mut config = AppConfig::load_from_file(&path).unwrap();
        config.adopt_secrets(&store).unwrap();
        assert_eq!(config.graph.client_secret, "current-value");

        store.remove(keys::GRAPH_CLIENT_SECRET).unwrap();
        let mut config = AppConfig::load_from_file(&path).unwrap();
        config.adopt_secrets(&store).unwrap();
        assert_eq!(config.graph.client_secret, "");
    }

    #[test]
    fn environment_overrides_win_over_the_store_and_never_reach_config_json() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("config.json");
        let store = SecretStore::new(dir.path().join("secrets.bin"));
        store.set(keys::GRAPH_CLIENT_SECRET, "stored-secret").unwrap();

        let mut config = AppConfig::default();
        config.graph.tenant_id = "tenant-from-file".into();
        config.adopt_secrets(&store).unwrap();
        let env = |name: &str| match name {
            "OMNI_GRAPH_CLIENT_ID" => Some("client-from-env".to_string()),
            "OMNI_GRAPH_CLIENT_SECRET" => Some("  secret-from-env \n".to_string()),
            "OMNI_GRAPH_MAILBOX" => Some("   ".to_string()),
            _ => None,
        };
        let applied = config.apply_env_overrides(env);

        assert_eq!(applied, vec![env_vars::GRAPH_CLIENT_ID, env_vars::GRAPH_CLIENT_SECRET]);
        assert_eq!(config.graph.tenant_id, "tenant-from-file", "unset variable changed the setting");
        assert_eq!(config.graph.client_id, "client-from-env");
        assert_eq!(config.graph.client_secret, "secret-from-env");
        assert_eq!(config.graph.mailbox, "", "a blank variable must not count");

        config.save_to_file(&path).unwrap();
        assert!(!std::fs::read_to_string(&path).unwrap().contains("secret-from-env"));
        assert_eq!(store.get(keys::GRAPH_CLIENT_SECRET).unwrap().as_deref(), Some("stored-secret"));
    }

    #[test]
    fn the_graph_client_secret_lives_only_in_the_store() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("config.json");

        // Even a hand-edited config.json cannot supply it...
        std::fs::write(
            &path,
            r#"{ "graph": { "tenant_id": "t", "client_id": "c", "mailbox": "ingest@example.gr",
                            "client_secret": "typed-into-config" } }"#,
        )
        .unwrap();
        let mut config = AppConfig::load_from_file(&path).unwrap();
        assert_eq!(config.graph.client_secret, "");
        assert!(!config.graph.is_configured());
        assert_eq!(config.graph.processed_folder, "Omni/Processed");

        // ...the store does, and a save never writes it back.
        let store = SecretStore::new(dir.path().join("secrets.bin"));
        store.set(keys::GRAPH_CLIENT_SECRET, "from-the-store").unwrap();
        config.adopt_secrets(&store).unwrap();
        assert_eq!(config.graph.client_secret, "from-the-store");
        assert!(config.graph.is_configured());

        config.save_to_file(&path).unwrap();
        let written = std::fs::read_to_string(&path).unwrap();
        assert!(!written.contains("from-the-store"));
        assert!(!written.contains("client_secret"));
        assert!(written.contains("ingest@example.gr"));
    }

    #[test]
    fn the_removed_auth_mode_does_not_grant_open_access_after_an_upgrade() {
        // A deployment running `auth_mode: open_mcr` must not silently keep
        // station-wide access; it falls back to the loopback default, and the
        // loader warns.
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("config.json");
        std::fs::write(&path, r#"{ "auth_mode": "open_mcr" }"#).unwrap();

        let config = AppConfig::load_from_file(&path).unwrap();
        assert_eq!(
            config.security.mcr_open_networks,
            vec!["127.0.0.1/32".to_string(), "::1/128".to_string()]
        );
    }

    /// P18.3: a config.json from before the day-folder switch loads with it off,
    /// and the switch survives a save and a load.
    #[test]
    fn an_old_config_has_the_day_folder_switch_off_and_a_saved_one_keeps_it() {
        let old: AppConfig = serde_json::from_str(r#"{ "watchfolder_path": "D:\\Watch", "web_port": 8080 }"#).unwrap();
        assert!(!old.watchfolder_per_journalist_day);
        assert_eq!(old.watchfolder_path, "D:\\Watch");
        assert!(!AppConfig::default().watchfolder_per_journalist_day);

        let on = AppConfig { watchfolder_per_journalist_day: true, ..AppConfig::default() };
        let back: AppConfig = serde_json::from_str(&serde_json::to_string(&on).unwrap()).unwrap();
        assert!(back.watchfolder_per_journalist_day);
    }

    /// P23.1: a 1.4.0 config.json has no daily limit of assist calls: it gets
    /// the default, everything it has is kept, and a saved 0 stays 0.
    #[test]
    fn an_old_llm_section_gets_the_daily_limit_and_keeps_the_rest() {
        let old = r#"{ "llm": { "endpoint": "https://api.anthropic.com/v1/chat/completions", "model": "m", "mode": "assist",
            "provider": "anthropic", "auth": "bearer", "disable_thinking": true, "timeout_secs": 45, "max_tokens": 2000, "keyword_polish": true } }"#;
        let old: AppConfig = serde_json::from_str(old).unwrap();
        assert_eq!(old.llm.max_calls_per_day, 300);
        assert!(old.llm.names_from_links, "on without the key");
        assert_eq!((old.llm.model.as_str(), old.llm.timeout_secs, old.llm.max_tokens, old.llm.keyword_polish), ("m", 45, 2000, true));
        let mut off = AppConfig::default();
        off.llm.max_calls_per_day = 0;
        let back: AppConfig = serde_json::from_str(&serde_json::to_string(&off).unwrap()).unwrap();
        assert_eq!(back.llm.max_calls_per_day, 0);
    }
}
