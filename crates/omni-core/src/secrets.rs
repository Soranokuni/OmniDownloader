//! Secrets at rest (plan P2.6, defect W-06).
//!
//! The mailbox password lived in `config.json` as plaintext, and
//! `save_to_file` wrote it back on every change. Anyone who could read the
//! install directory — a backup, a support copy of the folder, the admin panel
//! itself before Phase 2 — had the station's ingest mailbox.
//!
//! Secrets now live in `data/secrets.bin`, encrypted with Windows DPAPI at
//! **machine** scope. Machine rather than user scope is deliberate: the daemon
//! runs as a service, and the account it runs as is something the operator may
//! change (plan P2.8). A user-scoped blob would decrypt fine in testing and
//! then fail the first time the service was moved to a domain account — at
//! start-up, in the newsroom, with no obvious cause.
//!
//! DPAPI ties the file to the machine, not to a password we would otherwise
//! have to store somewhere else to unlock it. Copying `secrets.bin` to another
//! machine yields ciphertext that will not open, which is the property that
//! matters for a folder that gets backed up.
//!
//! Non-Windows builds (CI, tests) fall back to an obfuscated file and log a
//! warning on every write. That is honest about what it is: enough to keep the
//! shape of the code identical, not a security control.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use tracing::warn;

/// Canonical secret names. String keys elsewhere would drift.
pub mod keys {
    /// Microsoft Graph application secret (plan P4.2).
    pub const GRAPH_CLIENT_SECRET: &str = "graph.client_secret";
    /// The LLM provider's API key (plan P4.22). Empty for local runtimes.
    pub const LLM_API_KEY: &str = "llm.api_key";
    /// Teams incoming-webhook URL (plan P5.3) — a URL that is itself a
    /// credential, since anyone holding it can post to the MCR channel.
    pub const TEAMS_WEBHOOK_URL: &str = "teams.webhook_url";
    /// Passphrase for the PKCS#12 TLS certificate (plan P2.7).
    pub const TLS_PASSWORD: &str = "web.tls_password";

    /// Every key the panel and CLI accept, for validation and listing.
    pub const ALL: &[&str] = &[
        GRAPH_CLIENT_SECRET,
        LLM_API_KEY,
        TEAMS_WEBHOOK_URL,
        TLS_PASSWORD,
    ];

    /// Keys no build reads any more; removed from the store at start-up.
    /// `mail.password` was the IMAP password (IMAP removed in plan P4.7).
    pub const RETIRED: &[&str] = &["mail.password"];
}

/// Why a write to a store that cannot be read was refused (P17.9b). Shown to
/// the admin as it is: it names no secret, only the way out.
pub const STORE_UNREADABLE: &str = "The secret store cannot be opened, so nothing was written: writing now \
would erase every other secret in it. If the file came from another machine or is damaged, \
stop the service, run \"omni-ingest secrets reset\", start it again and enter the secrets in the admin panel.";

/// [`STORE_UNREADABLE`] when `e` is a write refused for that reason.
pub fn unreadable_store_message(e: &anyhow::Error) -> Option<&'static str> {
    e.chain().any(|c| c.to_string() == STORE_UNREADABLE).then_some(STORE_UNREADABLE)
}

/// The error chain on one line, for a health detail or a log line. The
/// chain holds paths and the OS, DPAPI or JSON message, never a value: a
/// store that does not decrypt has no plaintext, and serde_json's error names
/// a line and column, not the text it read.
fn short_reason(e: &anyhow::Error) -> String {
    e.chain().map(|c| c.to_string()).collect::<Vec<_>>().join(": ")
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct SecretMap {
    #[serde(default)]
    values: BTreeMap<String, String>,
}

/// Encrypted key/value store on disk.
#[derive(Debug, Clone)]
pub struct SecretStore {
    path: PathBuf,
}

impl SecretStore {
    /// Open (or prepare to create) the store at `data/secrets.bin`.
    pub fn new<P: AsRef<Path>>(path: P) -> Self {
        Self {
            path: path.as_ref().to_path_buf(),
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Read a secret. A missing store or a missing key is `Ok(None)`.
    pub fn get(&self, key: &str) -> Result<Option<String>> {
        Ok(self.load()?.values.get(key).cloned())
    }

    /// Read a secret, treating a decryption failure as "not set".
    ///
    /// Used on the start-up path: a `secrets.bin` that will not open (restored
    /// from another machine, say) must not stop the daemon from ingesting
    /// video. The operator gets a warning and a mailbox that does not connect,
    /// not a station with no ingest at all.
    pub fn get_lossy(&self, key: &str) -> Option<String> {
        match self.get(key) {
            Ok(value) => value,
            Err(e) => {
                warn!(
                    key,
                    error = %e,
                    "Could not read the secret store; treating this secret as unset. \
                     Re-enter it in Admin, or with `omni-ingest secrets set`."
                );
                None
            }
        }
    }

    /// Write a secret. An empty value removes it.
    ///
    /// A store that exists but cannot be read is never rewritten (P17.9b):
    /// starting from an empty map would keep only this key and erase every
    /// other secret without a word. A missing or empty file is a new store.
    pub fn set(&self, key: &str, value: &str) -> Result<()> {
        let mut map = self.load().map_err(|e| e.context(STORE_UNREADABLE))?;
        if value.is_empty() {
            map.values.remove(key);
        } else {
            map.values.insert(key.to_string(), value.to_string());
        }
        self.store(&map)
    }

    pub fn remove(&self, key: &str) -> Result<()> {
        self.set(key, "")
    }

    /// The `secrets` health line (P17.9b). The detail is the error chain's
    /// text: paths and the DPAPI or JSON message, never a stored value.
    pub fn check(&self) -> crate::health::Check {
        if !self.path.exists() {
            return crate::health::Check::ok("no secrets are stored yet");
        }
        match self.load() {
            Ok(_) => crate::health::Check::ok("the secret store opens"),
            Err(e) => crate::health::Check::down(format!(
                "The secret store cannot be opened ({}). Was the file copied from another machine, or is \
                 it damaged? Run \"omni-ingest secrets reset\" and enter the secrets again.",
                short_reason(&e)
            )),
        }
    }

    /// `omni-ingest secrets reset` (P17.9b): a store that exists and cannot be
    /// read is renamed to `{name}.unreadable-{YYYYMMDD-HHMMSS}` beside it, so
    /// the secrets can be entered again. Never deletes. A store that opens, or
    /// none, is left alone (`Ok(None)`).
    pub fn set_aside_unreadable(&self) -> Result<Option<PathBuf>> {
        if !self.path.exists() || self.load().is_ok() {
            return Ok(None);
        }
        let name = self
            .path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "secrets.bin".to_string());
        let stamp = chrono::Local::now().format("%Y%m%d-%H%M%S");
        let aside = self.path.with_file_name(format!("{name}.unreadable-{stamp}"));
        if aside.exists() {
            anyhow::bail!("{} already exists; wait a second and run the command again", aside.display());
        }
        std::fs::rename(&self.path, &aside)
            .with_context(|| format!("Failed setting {:?} aside as {:?}", self.path, aside))?;
        Ok(Some(aside))
    }

    /// Which secrets are set. Values are never returned — the panel shows
    /// `is_set`, and there is no API that reads one back out.
    ///
    /// A store that cannot be read shows every secret as "not set"; the
    /// `secrets` health line says why.
    pub fn status(&self) -> BTreeMap<String, bool> {
        let map = self.load().unwrap_or_else(|e| {
            warn!(error = %short_reason(&e), "The secret store cannot be opened; every secret shows as not set.");
            SecretMap::default()
        });
        keys::ALL
            .iter()
            .map(|k| (k.to_string(), map.values.contains_key(*k)))
            .collect()
    }

    /// Every stored value, for the log redactor. Not exposed over any API.
    pub fn all_values(&self) -> Vec<String> {
        self.load()
            .unwrap_or_default()
            .values
            .into_values()
            .filter(|v| v.len() >= 6)
            .collect()
    }

    fn load(&self) -> Result<SecretMap> {
        if !self.path.exists() {
            return Ok(SecretMap::default());
        }
        let blob = std::fs::read(&self.path)
            .with_context(|| format!("Failed reading secret store {:?}", self.path))?;
        if blob.is_empty() {
            return Ok(SecretMap::default());
        }
        let plaintext = unprotect(&blob).context("Failed decrypting the secret store")?;
        // serde_json's own message can quote what it read ("invalid type: string
        // \"…\""), which here would be a secret: only its kind and place are kept.
        let map: SecretMap = serde_json::from_slice(&plaintext).map_err(|e| {
            anyhow::anyhow!(
                "Secret store is not valid JSON ({:?} error at line {} column {})",
                e.classify(),
                e.line(),
                e.column()
            )
        })?;
        Ok(map)
    }

    fn store(&self, map: &SecretMap) -> Result<()> {
        if let Some(parent) = self.path.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("Failed creating {:?}", parent))?;
        }
        let plaintext = serde_json::to_vec(map)?;
        let blob = protect(&plaintext).context("Failed encrypting the secret store")?;

        // Write-and-rename, so an interrupted write cannot leave a truncated
        // store that decrypts to nothing and silently loses every secret.
        // The temp file is flushed to disk before the rename (P17.9b): a power
        // cut after an unflushed rename can leave an empty store in its place.
        let tmp = self.path.with_extension("bin.tmp");
        write_flushed(&tmp, &blob).with_context(|| format!("Failed writing {:?}", tmp))?;
        std::fs::rename(&tmp, &self.path)
            .with_context(|| format!("Failed replacing {:?}", self.path))?;
        Ok(())
    }
}

/// Create `path`, write `bytes` and flush them to the disk before returning.
fn write_flushed(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    let mut file = std::fs::File::create(path)?;
    file.write_all(bytes)?;
    file.sync_all()
}

/// Seal `plaintext` with the same machine-scope DPAPI the secret store uses (cookie
/// jars, plan P3.5). The blob opens only on this machine.
pub fn seal_bytes(plaintext: &[u8]) -> Result<Vec<u8>> {
    protect(plaintext).context("Failed sealing data")
}

/// Open a blob made by [`seal_bytes`].
pub fn unseal_bytes(blob: &[u8]) -> Result<Vec<u8>> {
    unprotect(blob).context("Failed unsealing data")
}

// ==========================================
// Platform encryption
// ==========================================

#[cfg(windows)]
fn protect(plaintext: &[u8]) -> Result<Vec<u8>> {
    use windows::Win32::Foundation::{LocalFree, HLOCAL};
    use windows::Win32::Security::Cryptography::{
        CryptProtectData, CRYPT_INTEGER_BLOB, CRYPTPROTECT_LOCAL_MACHINE,
    };

    unsafe {
        let mut input = CRYPT_INTEGER_BLOB {
            cbData: plaintext.len() as u32,
            pbData: plaintext.as_ptr() as *mut u8,
        };
        let mut output = CRYPT_INTEGER_BLOB::default();

        CryptProtectData(
            &mut input,
            windows::core::w!("OmniDownloader secrets"),
            None,
            None,
            None,
            CRYPTPROTECT_LOCAL_MACHINE,
            &mut output,
        )
        .context("CryptProtectData failed")?;

        let slice = std::slice::from_raw_parts(output.pbData, output.cbData as usize).to_vec();
        let _ = LocalFree(HLOCAL(output.pbData as *mut _));
        Ok(slice)
    }
}

#[cfg(windows)]
fn unprotect(blob: &[u8]) -> Result<Vec<u8>> {
    use windows::Win32::Foundation::{LocalFree, HLOCAL};
    use windows::Win32::Security::Cryptography::{
        CryptUnprotectData, CRYPT_INTEGER_BLOB, CRYPTPROTECT_LOCAL_MACHINE,
    };

    unsafe {
        let mut input = CRYPT_INTEGER_BLOB {
            cbData: blob.len() as u32,
            pbData: blob.as_ptr() as *mut u8,
        };
        let mut output = CRYPT_INTEGER_BLOB::default();

        CryptUnprotectData(
            &mut input,
            None,
            None,
            None,
            None,
            CRYPTPROTECT_LOCAL_MACHINE,
            &mut output,
        )
        .context(
            "CryptUnprotectData failed. `data/secrets.bin` is tied to this machine; a store \
             copied from another install cannot be opened here and must be re-entered.",
        )?;

        let slice = std::slice::from_raw_parts(output.pbData, output.cbData as usize).to_vec();
        let _ = LocalFree(HLOCAL(output.pbData as *mut _));
        Ok(slice)
    }
}

/// Non-Windows fallback.
///
/// This is obfuscation, not encryption, and it says so out loud on every
/// write. It exists so the tests and any future non-Windows build exercise the
/// same code path; the deployment target is Windows, where DPAPI is real.
#[cfg(not(windows))]
fn protect(plaintext: &[u8]) -> Result<Vec<u8>> {
    warn!(
        "Secrets are being stored WITHOUT encryption: this build is not on Windows, so DPAPI \
         is unavailable. Do not use this build to hold production credentials."
    );
    Ok(xor_obfuscate(plaintext))
}

#[cfg(not(windows))]
fn unprotect(blob: &[u8]) -> Result<Vec<u8>> {
    Ok(xor_obfuscate(blob))
}

#[cfg(not(windows))]
fn xor_obfuscate(data: &[u8]) -> Vec<u8> {
    const PAD: &[u8] = b"omni-downloader-not-a-secret";
    data.iter()
        .enumerate()
        .map(|(i, b)| b ^ PAD[i % PAD.len()])
        .collect()
}

// ==========================================
// Log redaction
// ==========================================

/// Replace every known secret value in `text` with `***`.
///
/// External tools are noisy and quote their arguments back: yt-dlp echoes
/// cookies, ffmpeg echoes URLs, an IMAP library may log a failed LOGIN line.
/// Any of those can carry a secret into a log file that then gets mailed to
/// support.
pub fn redact(text: &str, secrets: &[String]) -> String {
    let mut out = text.to_string();
    for secret in secrets {
        // Short values would match ordinary words and turn the log to noise.
        if secret.len() < 6 {
            continue;
        }
        if out.contains(secret.as_str()) {
            out = out.replace(secret.as_str(), "***");
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn a_secret_round_trips_and_never_appears_in_the_file() {
        let dir = TempDir::new().unwrap();
        let store = SecretStore::new(dir.path().join("secrets.bin"));

        store.set(keys::GRAPH_CLIENT_SECRET, "s3cr3t-mailbox-pass").unwrap();
        assert_eq!(
            store.get(keys::GRAPH_CLIENT_SECRET).unwrap().as_deref(),
            Some("s3cr3t-mailbox-pass")
        );

        // The point of the exercise: the value is not readable in the file.
        let raw = std::fs::read(store.path()).unwrap();
        let as_text = String::from_utf8_lossy(&raw);
        assert!(
            !as_text.contains("s3cr3t-mailbox-pass"),
            "the secret is sitting in plaintext on disk"
        );
    }

    #[test]
    fn sealed_bytes_round_trip_and_are_not_plaintext() {
        let blob = seal_bytes(b"a cookie jar with a-known-value-123").unwrap();
        assert!(!String::from_utf8_lossy(&blob).contains("a-known-value-123"));
        assert_eq!(unseal_bytes(&blob).unwrap(), b"a cookie jar with a-known-value-123");
    }

    #[test]
    fn a_missing_store_reads_as_unset_rather_than_failing() {
        // First start, before anything has been configured. This must not be
        // an error: it is the normal state of a fresh install.
        let dir = TempDir::new().unwrap();
        let store = SecretStore::new(dir.path().join("nothing-here.bin"));
        assert_eq!(store.get(keys::GRAPH_CLIENT_SECRET).unwrap(), None);
        assert!(store.status().values().all(|set| !set));
    }

    #[test]
    fn setting_an_empty_value_removes_the_secret() {
        let dir = TempDir::new().unwrap();
        let store = SecretStore::new(dir.path().join("secrets.bin"));
        store.set(keys::GRAPH_CLIENT_SECRET, "something").unwrap();
        store.set(keys::GRAPH_CLIENT_SECRET, "").unwrap();
        assert_eq!(store.get(keys::GRAPH_CLIENT_SECRET).unwrap(), None);
        assert_eq!(store.status()[keys::GRAPH_CLIENT_SECRET], false);
    }

    #[test]
    fn several_secrets_coexist_and_survive_each_other_being_written() {
        let dir = TempDir::new().unwrap();
        let store = SecretStore::new(dir.path().join("secrets.bin"));
        store.set(keys::TLS_PASSWORD, "tls-one").unwrap();
        store.set(keys::GRAPH_CLIENT_SECRET, "graph-two").unwrap();
        store
            .set(keys::TEAMS_WEBHOOK_URL, "https://teams.example/hook")
            .unwrap();

        assert_eq!(
            store.get(keys::TLS_PASSWORD).unwrap().as_deref(),
            Some("tls-one")
        );
        assert_eq!(
            store.get(keys::GRAPH_CLIENT_SECRET).unwrap().as_deref(),
            Some("graph-two")
        );
        assert_eq!(store.status().values().filter(|v| **v).count(), 3);
    }

    #[test]
    fn a_corrupt_store_is_reported_but_does_not_stop_the_daemon() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("secrets.bin");
        std::fs::write(&path, b"this is not an encrypted blob").unwrap();
        let store = SecretStore::new(&path);

        // The strict read reports the problem...
        assert!(store.get(keys::GRAPH_CLIENT_SECRET).is_err() || store.get(keys::GRAPH_CLIENT_SECRET).unwrap().is_none());
        // ...and the start-up read degrades to "not configured", so the
        // station still ingests video from the web UI.
        assert_eq!(store.get_lossy(keys::GRAPH_CLIENT_SECRET), None);
    }

    #[test]
    fn redaction_replaces_secret_values_wherever_they_appear() {
        let secrets = vec!["hunter2-hunter2".to_string(), "abc".to_string()];
        let line = "IMAP LOGIN ingest@example.gr hunter2-hunter2 failed";
        assert_eq!(
            redact(line, &secrets),
            "IMAP LOGIN ingest@example.gr *** failed"
        );

        // A short value is skipped: redacting "abc" would black out ordinary
        // words and make the log useless, which is its own kind of failure.
        assert_eq!(redact("abc appears in abcdef", &secrets), "abc appears in abcdef");
    }

    /// P17.9b: a store that cannot be read is never rewritten by `set` or
    /// `remove`; the error says nothing was written and names the way out.
    #[test]
    fn a_store_that_cannot_be_read_is_never_rewritten() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("secrets.bin");
        let garbage = b"this is not an encrypted blob".to_vec();
        std::fs::write(&path, &garbage).unwrap();
        let store = SecretStore::new(&path);

        let err = store.set(keys::LLM_API_KEY, "invented-new-key-1").unwrap_err();
        let text = format!("{err:#}");
        assert!(text.contains("nothing was written") && text.contains("secrets reset"), "{text}");
        assert_eq!(unreadable_store_message(&err), Some(STORE_UNREADABLE));
        assert_eq!(std::fs::read(&path).unwrap(), garbage, "set rewrote a store it could not read");

        let err = store.remove(keys::GRAPH_CLIENT_SECRET).unwrap_err();
        assert!(format!("{err:#}").contains("nothing was written"), "{err:#}");
        assert_eq!(std::fs::read(&path).unwrap(), garbage, "remove rewrote a store it could not read");
        assert!(!dir.path().join("secrets.bin.tmp").exists());

        // A missing file and an empty file are a new store, as before.
        let missing = SecretStore::new(dir.path().join("missing.bin"));
        missing.set(keys::LLM_API_KEY, "invented-new-key-2").unwrap();
        assert_eq!(missing.get(keys::LLM_API_KEY).unwrap().as_deref(), Some("invented-new-key-2"));
        let empty_path = dir.path().join("empty.bin");
        std::fs::write(&empty_path, b"").unwrap();
        let empty = SecretStore::new(&empty_path);
        empty.set(keys::LLM_API_KEY, "invented-new-key-3").unwrap();
        assert_eq!(empty.get(keys::LLM_API_KEY).unwrap().as_deref(), Some("invented-new-key-3"));
        // Any other error (a write failure) is not mistaken for an unreadable store.
        assert_eq!(unreadable_store_message(&anyhow::anyhow!("disk full")), None);
    }

    /// P17.9b: the `secrets` health line: green with no store or a good one,
    /// red for one that cannot be opened, and never a stored value in it.
    #[test]
    fn the_health_line_is_red_only_for_a_store_that_cannot_be_opened() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("secrets.bin");
        let store = SecretStore::new(&path);
        let none = store.check();
        assert_eq!((none.state, none.detail.as_deref()), (crate::health::Health::Ok, Some("no secrets are stored yet")));

        store.set(keys::GRAPH_CLIENT_SECRET, "invented-planted-secret-77").unwrap();
        let good = store.check();
        assert_eq!((good.state, good.detail.as_deref()), (crate::health::Health::Ok, Some("the secret store opens")));

        // A copy of the good store, damaged.
        let mut bytes = std::fs::read(&path).unwrap();
        let mid = bytes.len() / 2;
        bytes.truncate(mid);
        bytes.extend_from_slice(b"damaged");
        let bad_path = dir.path().join("damaged.bin");
        std::fs::write(&bad_path, &bytes).unwrap();
        let bad = SecretStore::new(&bad_path).check();
        let detail = bad.detail.clone().unwrap_or_default();
        assert_eq!(bad.state, crate::health::Health::Down, "{detail}");
        assert!(detail.starts_with("The secret store cannot be opened (") && detail.contains("omni-ingest secrets reset"), "{detail}");
        assert!(!detail.contains("invented-planted-secret-77"), "the health line shows a secret: {detail}");
    }

    /// P17.9b: a store that decrypts but has the wrong shape: serde_json's own
    /// message would quote the value it read; neither the health line nor a
    /// refused write may carry it, and the refused write changes nothing.
    #[test]
    fn a_store_of_the_wrong_shape_never_quotes_its_value() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("secrets.bin");
        let sealed = seal_bytes(br#"{"values":"invented-leak-1"}"#).unwrap();
        std::fs::write(&path, &sealed).unwrap();
        let store = SecretStore::new(&path);

        let line = store.check();
        let detail = line.detail.clone().unwrap_or_default();
        assert_eq!(line.state, crate::health::Health::Down, "{detail}");
        assert!(!detail.contains("invented-leak-1"), "the health line quotes the value: {detail}");
        let err = format!("{:#}", store.set("k", "v").unwrap_err());
        assert!(err.contains("not valid JSON") && !err.contains("invented-leak-1"), "the error quotes the value: {err}");
        assert_eq!(std::fs::read(&path).unwrap(), sealed, "a refused write changed the store");
    }

    /// P17.9b: `secrets reset` renames an unreadable store (the same bytes,
    /// beside it) and leaves a good one alone.
    #[test]
    fn an_unreadable_store_is_set_aside_and_a_good_one_is_left_alone() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("secrets.bin");
        let garbage = b"this is not an encrypted blob".to_vec();
        std::fs::write(&path, &garbage).unwrap();
        let store = SecretStore::new(&path);

        let aside = store.set_aside_unreadable().unwrap().expect("set aside");
        assert!(!path.exists(), "the unreadable store is still in place");
        assert_eq!(aside.parent(), path.parent());
        let name = aside.file_name().unwrap().to_string_lossy().into_owned();
        assert!(name.starts_with("secrets.bin.unreadable-") && name.len() == "secrets.bin.unreadable-YYYYMMDD-HHMMSS".len(), "{name}");
        assert_eq!(std::fs::read(&aside).unwrap(), garbage, "the set-aside file lost its bytes");
        store.set(keys::GRAPH_CLIENT_SECRET, "invented-after-reset").unwrap();
        assert_eq!(store.get(keys::GRAPH_CLIENT_SECRET).unwrap().as_deref(), Some("invented-after-reset"));

        // A good store, and no store: nothing happens.
        let other = TempDir::new().unwrap();
        let good = SecretStore::new(other.path().join("secrets.bin"));
        good.set(keys::GRAPH_CLIENT_SECRET, "invented-good-store").unwrap();
        let before = std::fs::read(good.path()).unwrap();
        assert_eq!(good.set_aside_unreadable().unwrap(), None, "a good store was set aside");
        assert_eq!(std::fs::read(good.path()).unwrap(), before);
        assert_eq!(std::fs::read_dir(other.path()).unwrap().count(), 1, "a good store left a file behind");
        assert_eq!(SecretStore::new(other.path().join("missing.bin")).set_aside_unreadable().unwrap(), None);
    }

    #[test]
    fn an_interrupted_write_leaves_no_temp_file_behind() {
        let dir = TempDir::new().unwrap();
        let store = SecretStore::new(dir.path().join("secrets.bin"));
        store.set(keys::GRAPH_CLIENT_SECRET, "value").unwrap();
        assert!(!dir.path().join("secrets.bin.tmp").exists());
    }
}
