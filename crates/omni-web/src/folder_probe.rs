//! The test of a folder this service writes into: the watchfolder's (P7.12)
//! and the Dalet folder's of «Ingest στο Dalet» (P27.1). Each reason has a
//! stable code with its values, for the panel's own text, and a plain English
//! message.

use std::path::{Path, PathBuf};
use std::time::Duration;

use axum::http::StatusCode;
use omni_core::paths::FolderProblem;

use crate::auth::ApiError;

/// A UNC path can hang for a long time on a dead server; the answer must not.
pub(crate) const PROBE_TIMEOUT: Duration = Duration::from_secs(15);

/// At most one folder probe thread alive.
pub(crate) static PROBE_SLOT: std::sync::LazyLock<std::sync::Arc<tokio::sync::Semaphore>> =
    std::sync::LazyLock::new(|| std::sync::Arc::new(tokio::sync::Semaphore::new(1)));

/// Why a folder failed its test.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ProbeRefusal {
    Path(FolderProblem),
    /// It is not there, and this test never creates it.
    NoFolder { path: String },
    NotFolder { path: String },
    /// `doing`: "write in", "rename a file in", …
    Denied { path: String, account: String, doing: &'static str },
    /// Files allowed, subfolders refused (the day folders need them).
    DeniedFolders { path: String, account: String },
    Timeout { path: String, secs: u64 },
    /// Another test still runs.
    Busy,
    OverlapDelivery { path: String, other: String },
    OverlapArchive { path: String, other: String },
    OverlapTemp { path: String, other: String },
    Other { detail: String },
}

impl ProbeRefusal {
    pub(crate) fn code(&self) -> &'static str {
        match self {
            Self::Path(p) => p.code(),
            Self::NoFolder { .. } => "NO_FOLDER",
            Self::NotFolder { .. } => "NOT_FOLDER",
            Self::Denied { .. } => "DENIED",
            Self::DeniedFolders { .. } => "DENIED_FOLDERS",
            Self::Timeout { .. } => "TIMEOUT",
            Self::Busy => "BUSY",
            Self::OverlapDelivery { .. } => "OVERLAP_DELIVERY",
            Self::OverlapArchive { .. } => "OVERLAP_ARCHIVE",
            Self::OverlapTemp { .. } => "OVERLAP_TEMP",
            Self::Other { .. } => "OTHER",
        }
    }

    pub(crate) fn params(&self) -> serde_json::Value {
        use serde_json::json;
        match self {
            Self::Path(p) => p.params(),
            Self::NoFolder { path } | Self::NotFolder { path } => json!({ "path": path }),
            Self::Denied { path, account, .. } | Self::DeniedFolders { path, account } => json!({ "path": path, "account": account }),
            Self::Timeout { path, secs } => json!({ "path": path, "secs": secs }),
            Self::Busy => json!({}),
            Self::OverlapDelivery { path, other } | Self::OverlapArchive { path, other } | Self::OverlapTemp { path, other } => {
                json!({ "path": path, "other": other })
            }
            Self::Other { detail } => json!({ "detail": detail }),
        }
    }

    pub(crate) fn message(&self) -> String {
        match self {
            Self::Path(p) => p.message(),
            Self::NoFolder { path } => format!("{path} does not exist. Create the folder, or correct the path, then test again."),
            Self::NotFolder { path } => format!("{path} is not a folder."),
            Self::Denied { path, account, doing } => format!(
                "Access denied while {doing} {path}. Grant {account} Modify permission on the share (Sharing tab) \
                 and on the folder (Security tab), then test again."
            ),
            Self::DeniedFolders { path, account } => cannot_make_folders(path, account, "access denied"),
            Self::Timeout { path, secs } => {
                format!("{path} did not answer within {secs} seconds. Check that the server is up and the share name is right.")
            }
            Self::Busy => {
                "A watchfolder test is still running (a slow share can take a while). Wait for it, then test again.".to_string()
            }
            Self::OverlapDelivery { path, other } => {
                format!("{path} and the delivery folder ({other}) would contain one another. Choose a folder outside it.")
            }
            Self::OverlapArchive { path, other } => {
                format!("{path} and the archive ({other}) would contain one another. Choose a folder outside it.")
            }
            Self::OverlapTemp { path, other } => {
                format!("{path} and the working folder ({other}) would contain one another. Choose a folder outside it.")
            }
            Self::Other { detail } => detail.clone(),
        }
    }

    /// The refusal of a save whose test failed.
    pub(crate) fn into_error(self) -> ApiError {
        ApiError::new(StatusCode::BAD_REQUEST, self.code(), self.message()).with("params", self.params())
    }
}

fn cannot_make_folders(path: &str, account: &str, why: &str) -> String {
    format!(
        "Could not create a folder in {path} ({why}). A folder per journalist and day needs {account} to have the \
         right to create folders there: grant Modify permission on the share (Sharing tab) and on the folder \
         (Security tab), or turn the day folders off, then test again."
    )
}

/// The account this process runs as, for the operator to grant access to.
pub(crate) fn process_account() -> String {
    let user = std::env::var("USERNAME").unwrap_or_default();
    let domain = std::env::var("USERDOMAIN").unwrap_or_default();
    match (domain.is_empty(), user.is_empty()) {
        (_, true) => "the account the OmniIngest service runs as".to_string(),
        (true, false) => user,
        (false, false) => format!("{domain}\\{user}"),
    }
}

fn io_refusal(path: &Path, doing: &'static str, e: &std::io::Error) -> ProbeRefusal {
    let path = path.display().to_string();
    if e.kind() == std::io::ErrorKind::PermissionDenied {
        ProbeRefusal::Denied { path, account: process_account(), doing }
    } else {
        ProbeRefusal::Other { detail: format!("Could not {doing} {path}: {e}") }
    }
}

/// Create the folder if missing, then write, rename and remove one probe file,
/// in this process (so the answer is about the service's own account). The
/// probe name is unique and dot-prefixed; nothing else in the folder is touched.
/// With `day_folders` (P18.3b) a probe subfolder is also created and removed:
/// each delivery then makes its day folder, which needs the right to create
/// folders, not only files.
pub(crate) fn probe_watchfolder_blocking(path: &Path, day_folders: bool) -> Result<(), ProbeRefusal> {
    probe_watchfolder_with(path, day_folders, |p| std::fs::create_dir(p))
}

/// [`probe_watchfolder_blocking`] with the subfolder creation given, so a
/// share that refuses folders can be tested.
pub(crate) fn probe_watchfolder_with(
    path: &Path,
    day_folders: bool,
    make_dir: impl Fn(&Path) -> std::io::Result<()>,
) -> Result<(), ProbeRefusal> {
    if !path.exists() {
        std::fs::create_dir_all(path).map_err(|e| io_refusal(path, "create", &e))?;
    }
    if !path.is_dir() {
        return Err(ProbeRefusal::NotFolder { path: path.display().to_string() });
    }
    let stem = probe_files(path)?;
    if day_folders {
        let dir = path.join(format!("{stem}.dir"));
        make_dir(&dir).map_err(|e| {
            let (path, account) = (path.display().to_string(), process_account());
            if e.kind() == std::io::ErrorKind::PermissionDenied {
                ProbeRefusal::DeniedFolders { path, account }
            } else {
                ProbeRefusal::Other { detail: cannot_make_folders(&path, &account, &e.to_string()) }
            }
        })?;
        std::fs::remove_dir(&dir).map_err(|e| io_refusal(path, "remove a folder from", &e))?;
    }
    Ok(())
}

/// Write, rename and remove one probe file in `path`; the stem of its name.
fn probe_files(path: &Path) -> Result<String, ProbeRefusal> {
    let nonce = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let stem = format!(".omni-probe-{}-{nonce}", std::process::id());
    let tmp = path.join(format!("{stem}.tmp"));
    let done = path.join(format!("{stem}.ok"));
    std::fs::write(&tmp, b"omni").map_err(|e| io_refusal(path, "write in", &e))?;
    if let Err(e) = std::fs::rename(&tmp, &done) {
        let _ = std::fs::remove_file(&tmp);
        return Err(io_refusal(path, "rename a file in", &e));
    }
    std::fs::remove_file(&done).map_err(|e| io_refusal(path, "remove a file from", &e))?;
    Ok(stem)
}

/// The folders the Dalet folder may not contain or lie in.
pub(crate) struct OwnFolders {
    /// The watchfolder in use, and the saved one when it waits for its turn.
    pub(crate) delivery: Vec<PathBuf>,
    pub(crate) archive: PathBuf,
    pub(crate) temp: PathBuf,
}

/// The test of the Dalet folder (P27.1): it is there (never created), it is
/// clear of this program's own folders, and a probe file can be written,
/// renamed and removed in it.
pub(crate) fn probe_target_blocking(path: &Path, own: &OwnFolders) -> Result<(), ProbeRefusal> {
    let shown = path.display().to_string();
    match std::fs::metadata(path) {
        Ok(m) if m.is_dir() => {}
        Ok(_) => return Err(ProbeRefusal::NotFolder { path: shown }),
        // No such file, path or share name; a server that is not found is another matter.
        Err(e) if matches!(e.raw_os_error(), Some(2 | 3 | 67)) => return Err(ProbeRefusal::NoFolder { path: shown }),
        Err(e) => return Err(io_refusal(path, "open", &e)),
    }
    let hits = |other: &Path| omni_core::archive::overlaps(path, other);
    let other = |p: &Path| p.display().to_string();
    if let Some(d) = own.delivery.iter().find(|d| hits(d)) {
        return Err(ProbeRefusal::OverlapDelivery { path: shown, other: other(d) });
    }
    if hits(&own.archive) {
        return Err(ProbeRefusal::OverlapArchive { path: shown, other: other(&own.archive) });
    }
    if hits(&own.temp) {
        return Err(ProbeRefusal::OverlapTemp { path: shown, other: other(&own.temp) });
    }
    probe_files(path).map(|_| ())
}

/// `probe` of the folder `shown` on a blocking thread, one at a time: a probe
/// on a dead share keeps its thread until the OS gives up, so another one is
/// refused instead of piling threads up. The permit travels with the thread. A
/// short wait covers a probe that is just finishing; a stuck one is not waited for.
pub(crate) async fn run_probe(
    shown: &Path,
    probe: impl FnOnce() -> Result<(), ProbeRefusal> + Send + 'static,
) -> Result<(), ProbeRefusal> {
    let permit = tokio::time::timeout(Duration::from_secs(2), PROBE_SLOT.clone().acquire_owned())
        .await
        .ok()
        .and_then(|p| p.ok())
        .ok_or(ProbeRefusal::Busy)?;
    let probe = tokio::task::spawn_blocking(move || {
        let _permit = permit;
        probe()
    });
    match tokio::time::timeout(PROBE_TIMEOUT, probe).await {
        Err(_) => Err(ProbeRefusal::Timeout { path: shown.display().to_string(), secs: PROBE_TIMEOUT.as_secs() }),
        Ok(Err(e)) => Err(ProbeRefusal::Other { detail: format!("The folder test failed: {e}") }),
        Ok(Ok(answer)) => answer,
    }
}
