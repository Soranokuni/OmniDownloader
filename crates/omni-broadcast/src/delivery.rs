//! Atomic delivery into the Dalet Galaxy watchfolder (plan P1.4, P1.7).
//!
//! Dalet scans the watchfolder every few seconds and ingests whatever it finds.
//! Two properties follow from that, and both were broken:
//!
//! * **A file must never appear under its final name until it is complete.**
//!   Dalet will happily ingest a half-written MXF. The file is written to a
//!   hidden `.{slug}.mxf.tmp` *inside the destination directory*, flushed to
//!   disk, size-checked, and only then renamed — a same-directory rename is
//!   atomic, including on an SMB share.
//! * **An existing file is never deleted or overwritten** (defect D-05). A slug
//!   collision used to silently replace an asset Dalet had already ingested and
//!   an editor may already have cut into a running order. Collisions now get a
//!   `_2`, `_3` suffix and the job records what it actually delivered.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, SystemTime};

use anyhow::{anyhow, Context, Result};
use omni_core::selftest::{on_blocking_thread, WATCHFOLDER_PROBE_TIMEOUT};
use tracing::{info, warn};

use crate::ingest::INGESTED_DIR;

/// A staging file (`.{name}.mxf.tmp`) or start-up probe untouched for this long
/// is a leftover from an interrupted copy, not a copy in progress (P1.22).
pub const STALE_STAGING_AGE: Duration = Duration::from_secs(10 * 60);

/// Staging paths this process is writing right now. A path in here is never
/// reclaimed, whatever its age.
fn in_flight() -> &'static Mutex<HashSet<PathBuf>> {
    static REGISTRY: OnceLock<Mutex<HashSet<PathBuf>>> = OnceLock::new();
    REGISTRY.get_or_init(|| Mutex::new(HashSet::new()))
}

/// Holds one staging path in the in-flight registry; removed on drop, so every
/// exit path of a delivery (error, early return, cancelled future) releases it.
struct StagingClaim(PathBuf);

impl StagingClaim {
    /// `None` when another delivery in this process already holds `path`.
    fn try_new(path: PathBuf) -> Option<Self> {
        let mut set = in_flight().lock().unwrap_or_else(|e| e.into_inner());
        set.insert(path.clone()).then(|| Self(path))
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for StagingClaim {
    fn drop(&mut self) {
        in_flight().lock().unwrap_or_else(|e| e.into_inner()).remove(&self.0);
    }
}

/// Returned by [`WatchfolderDelivery::deliver_with`] when the caller's hook said
/// the job is no longer ours: nothing reached the final name.
#[derive(Debug)]
pub struct LeaseLostBeforeRename;

impl std::fmt::Display for LeaseLostBeforeRename {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the job's lease was lost before the file was renamed into the watchfolder")
    }
}

impl std::error::Error for LeaseLostBeforeRename {}

/// Why [`WatchfolderDelivery::deliver_with`] delivered nothing (P11.2a), so
/// the caller can tell a share that does not answer from a delivery that will
/// never work. Each carries the message the failure always had.
#[derive(Debug)]
pub enum DeliveryError {
    /// The watchfolder could not be written: creating it, the copy, the flush,
    /// the size check, or a rename that did not land. Worth waiting for.
    Unreachable(String),
    /// Refused by the delivery itself, whatever the share does: the source is
    /// not readable or has no bytes, or 999 files already carry the slug.
    Refused(String),
}

impl DeliveryError {
    fn unreachable(e: anyhow::Error) -> anyhow::Error {
        anyhow::Error::new(Self::Unreachable(format!("{e:#}")))
    }

    fn refused(e: anyhow::Error) -> anyhow::Error {
        anyhow::Error::new(Self::Refused(format!("{e:#}")))
    }
}

impl std::fmt::Display for DeliveryError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unreachable(m) | Self::Refused(m) => f.write_str(m),
        }
    }
}

impl std::error::Error for DeliveryError {}

/// Why [`WatchfolderDelivery::deliver_into`] did not deliver, and what is known
/// of the last name its hook was told (P27.1).
#[derive(Debug)]
pub(crate) struct Undelivered {
    pub(crate) error: anyhow::Error,
    /// No rename to a name the hook was told can have happened. `false` whenever
    /// that is not certain, so a failure of a new kind is a doubt, never a "no".
    pub(crate) nothing_landed: bool,
}

impl Undelivered {
    /// The delivery was given up without a rename, or the name was found taken.
    fn nothing_landed(error: anyhow::Error) -> Self {
        Self { error, nothing_landed: true }
    }
}

impl From<anyhow::Error> for Undelivered {
    fn from(error: anyhow::Error) -> Self {
        Self { error, nothing_landed: false }
    }
}

pub use omni_core::slug::{day_folder_name, is_day_folder_name, is_mail_folder_name};

/// The folder a finished video is delivered into (P18.3, P21.1): the
/// watchfolder itself, or with `per_journalist_day` the journalist's day
/// folder. A job of a mail (`mail`: its stored `NN_SUBJECT` folder and the
/// mail's local received date) goes into that mail's folder inside the day
/// folder of the mail's date, so one mail never splits across midnight. A job
/// with no mail goes into the day folder of `today` (the server's local date at
/// delivery). A stored name that is not a mail folder's name is never joined
/// into the path: that job goes into today's day folder.
pub fn delivery_dir(
    watchfolder: &Path,
    per_journalist_day: bool,
    journalist: &str,
    mail: Option<(&str, chrono::NaiveDate)>,
    today: chrono::NaiveDate,
) -> PathBuf {
    if !per_journalist_day {
        return watchfolder.to_path_buf();
    }
    match mail {
        Some((folder, day)) if is_mail_folder_name(folder) => watchfolder.join(day_folder_name(journalist, day)).join(folder),
        _ => watchfolder.join(day_folder_name(journalist, today)),
    }
}

/// Exactly `.<name>.mxf.tmp`: the staging name this module writes.
fn is_staging_name(name: &str) -> bool {
    name.len() > ".mxf.tmp".len() + 1 && name.starts_with('.') && name.ends_with(".mxf.tmp")
}

/// `.omni-probe-<pid>.tmp`: the writability probe `selftest` leaves if it dies.
fn is_probe_name(name: &str) -> bool {
    name.strip_prefix(".omni-probe-")
        .and_then(|rest| rest.strip_suffix(".tmp"))
        .is_some_and(|pid| !pid.is_empty() && pid.bytes().all(|b| b.is_ascii_digit()))
}

/// The staging file a delivery of a video that waited for the watchfolder
/// left when the share dropped (P11.2a): `.{filename}.tmp` in `dir`, removed
/// however young, but only when it was last touched before this delivery run
/// began (`run_started`, P11.2b: a newer one is another copy's, not a cut
/// one), this process is not writing it (in-flight registry) and nothing
/// anywhere holds it open (exclusive open). Without it the delivery after the
/// wait, which comes inside [`STALE_STAGING_AGE`], would skip its own name and
/// land as `_2`. Only for that delivery's own names; every other staging
/// file, and one newer than the run's start, keeps the age rule. Blocking
/// file I/O.
pub fn reclaim_own_staging(dir: &Path, filename: &str, run_started: SystemTime) -> bool {
    let Some(claim) = StagingClaim::try_new(dir.join(format!(".{filename}.tmp"))) else {
        return false;
    };
    let path = claim.path();
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    // The newer of last-write and creation, as for the age rule.
    let last_touched = [meta.modified().ok(), meta.created().ok()].into_iter().flatten().max();
    let before_run = last_touched.is_some_and(|t| t < run_started);
    if !meta.is_file() || !before_run || !unheld(path) {
        return false;
    }
    let removed = std::fs::remove_file(path).is_ok();
    if removed {
        info!("Removed the staging file {filename} left by the interrupted delivery");
    }
    removed
}

/// Whether the complete staging file of a delivery cut right before its rename
/// is in `dir`: `.{filename}.tmp` with exactly `bytes`, and not one this
/// process is writing now. Blocking file I/O.
pub(crate) fn staging_left(dir: &Path, filename: &str, bytes: u64) -> bool {
    let path = dir.join(format!(".{filename}.tmp"));
    if in_flight().lock().unwrap_or_else(|e| e.into_inner()).contains(&path) {
        return false;
    }
    std::fs::metadata(&path).is_ok_and(|m| m.is_file() && m.len() == bytes)
}

/// Nothing anywhere has `path` open: an exclusive open succeeds (closed again at once).
fn unheld(path: &Path) -> bool {
    let mut opts = std::fs::OpenOptions::new();
    opts.read(true).write(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        opts.share_mode(0);
    }
    opts.open(path).is_ok()
}

/// Remove `path` if it is a leftover: old enough and not open anywhere. The
/// caller has checked the name and the in-flight registry. Never removes
/// anything it could not open exclusively.
fn remove_if_stale(path: &Path) -> bool {
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    // The newer of last-write and creation: a copy can carry its source's old
    // last-write time (`copy_durably` resets it, but a file from elsewhere may not).
    let last_touched = [meta.modified().ok(), meta.created().ok()].into_iter().flatten().max();
    let old_enough = last_touched
        .and_then(|m| SystemTime::now().duration_since(m).ok())
        .is_some_and(|age| age >= STALE_STAGING_AGE);
    if !old_enough {
        return false;
    }
    // Exclusive open: fails when any handle (another daemon, a copy still
    // running, Dalet) has the file open. Closed again before the removal.
    let mut opts = std::fs::OpenOptions::new();
    opts.read(true).write(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        opts.share_mode(0);
    }
    match opts.open(path) {
        Ok(handle) => drop(handle),
        Err(_) => return false,
    }
    match std::fs::remove_file(path) {
        Ok(()) => {
            info!(
                "Removed stale staging file {}",
                path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()
            );
            true
        }
        Err(_) => false,
    }
}

/// A rename that returned an error nevertheless happened when the final file is
/// there with exactly the bytes written and the staging file is gone.
fn rename_landed(final_len: Option<u64>, written: u64, staging_exists: bool) -> bool {
    final_len == Some(written) && !staging_exists
}

/// [`rename_landed`] asked of the share: the final file's size and whether
/// the staging file is still there. Blocking file I/O (P17.12b): called only
/// through `on_blocking_thread`.
fn rename_landed_on_share(final_dest: &Path, staging: &Path, written: u64) -> bool {
    let final_len = std::fs::metadata(final_dest).ok().filter(|m| m.is_file()).map(|m| m.len());
    rename_landed(final_len, written, staging.exists())
}

/// Day folders older than this many days (by the date in their name) are not
/// swept (P18.3b): MCR may leave every folder ever made in place, and a sweep
/// over all of them on an SMB share would grow without limit. A delivery
/// writes into today's folder, or into the folder of its mail's day (P21.1);
/// a leftover in an older one stays there.
pub const DAY_FOLDER_SWEEP_DAYS: i64 = 14;

/// Remove the leftovers of interrupted copies and probes from the top level of
/// the watchfolder (P1.22), and from the per-journalist day folders one level
/// down (P18.3: only folders named as [`day_folder_name`] makes them, dated in
/// the last [`DAY_FOLDER_SWEEP_DAYS`] days of the server's local date, real
/// directories, never removed themselves), and from the mail folders inside
/// those day folders (P21.1: only folders named as
/// [`omni_core::slug::mail_folder_name`] makes them, real directories, one
/// level, never deeper, never `Ingested`, never removed themselves). Only
/// `.<name>.mxf.tmp` and `.omni-probe-<pid>.tmp` files, only when old enough,
/// not being written by this process and not open anywhere. A finished `.mxf`
/// and every other file are never touched. Returns how many were removed.
pub fn sweep_stale_staging(watchfolder: &Path) -> usize {
    sweep_stale_staging_as_of(watchfolder, chrono::Local::now().date_naive())
}

/// The date in a day folder's name, `None` for any other name.
fn day_folder_date(name: &str) -> Option<chrono::NaiveDate> {
    if !is_day_folder_name(name) {
        return None;
    }
    chrono::NaiveDate::parse_from_str(&name[name.len() - 10..], "%Y-%m-%d").ok()
}

/// [`sweep_stale_staging`] with `today` given.
fn sweep_stale_staging_as_of(watchfolder: &Path, today: chrono::NaiveDate) -> usize {
    let Ok(entries) = std::fs::read_dir(watchfolder) else {
        return 0;
    };
    // Today and the 14 days before it; a day ahead too, for a clock set back since.
    let recent = |d: chrono::NaiveDate| {
        let age = (today - d).num_days();
        (-1..=DAY_FOLDER_SWEEP_DAYS).contains(&age)
    };
    let mut removed = 0;
    let mut day_folders = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if let Some(date) = day_folder_date(&name) {
            // `DirEntry::file_type` does not follow a link: a junction is not walked into.
            if recent(date) && entry.file_type().map(|t| t.is_dir()).unwrap_or(false) {
                day_folders.push(entry.path());
            }
            continue;
        }
        removed += sweep_entry(&entry, &name);
    }
    for folder in day_folders {
        let Ok(entries) = std::fs::read_dir(&folder) else {
            continue;
        };
        let mut mail_folders = Vec::new();
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            // A mail's folder (P21.1), a real directory (a junction is not followed).
            if is_mail_folder_name(&name) {
                if entry.file_type().map(|t| t.is_dir()).unwrap_or(false) {
                    mail_folders.push(entry.path());
                }
                continue;
            }
            removed += sweep_entry(&entry, &name);
        }
        // One level only: the files of each mail folder, never its subfolders.
        for mail_folder in mail_folders {
            let Ok(entries) = std::fs::read_dir(&mail_folder) else {
                continue;
            };
            for entry in entries.flatten() {
                let name = entry.file_name().to_string_lossy().into_owned();
                removed += sweep_entry(&entry, &name);
            }
        }
    }
    removed
}

/// Remove the leftovers of interrupted copies from the Dalet folder of
/// «Ingest στο Dalet» (P27.1): its top level only (none of its folders is
/// ours), with the names and the rules of [`sweep_stale_staging`]. A finished
/// file and every other file are never touched. Returns how many were removed.
pub fn sweep_ingest_copy_target(dir: &Path) -> usize {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return 0;
    };
    entries.flatten().map(|entry| sweep_entry(&entry, &entry.file_name().to_string_lossy())).sum()
}

/// One entry of a swept folder: 1 when it was our stale staging or probe file
/// and was removed.
fn sweep_entry(entry: &std::fs::DirEntry, name: &str) -> usize {
    let ours = is_staging_name(name) || is_probe_name(name);
    if !ours || !entry.file_type().map(|t| t.is_file()).unwrap_or(false) {
        return 0;
    }
    // Claimed for the removal, so a delivery that picks this name now waits
    // for the next name instead of staging into a file being deleted.
    let Some(claim) = StagingClaim::try_new(entry.path()) else {
        return 0;
    };
    usize::from(remove_if_stale(claim.path()))
}

/// Result of a delivery, so the job row can record what really landed.
#[derive(Debug, Clone)]
pub struct Delivered {
    pub path: PathBuf,
    /// Final filename, which may carry a collision suffix.
    pub filename: String,
    /// True when the slug collided and a `_N` suffix was used.
    pub suffixed: bool,
    pub bytes: u64,
}

/// Copy `source` to `dest` and flush `dest` to the device; the size on disk.
///
/// The copy is the operating system's (`CopyFileExW` on Windows: large
/// pipelined I/O, server-side copy on an SMB share). It replaces a
/// `tokio::io::copy`, whose 8 KiB chunks each went through the blocking pool
/// — a 5.8 GB file (15 min at 50 Mbps) took 66 s to deliver.
///
/// Flushed *before* the caller renames it. Without this the rename can be
/// visible to Dalet while the data is still in the write cache; a power cut
/// then leaves a correctly named, truncated file in the running order — the
/// worst possible failure mode here, because nothing downstream reports an
/// error. FlushFileBuffers needs write access, so the file is reopened for
/// writing (a read-only handle fails with ERROR_ACCESS_DENIED).
async fn copy_durably(source: &Path, dest: &Path) -> Result<u64> {
    let (source, dest) = (source.to_path_buf(), dest.to_path_buf());
    tokio::task::spawn_blocking(move || -> Result<u64> {
        std::fs::copy(&source, &dest).with_context(|| format!("Failed copying {source:?} to {dest:?}"))?;
        #[cfg(test)]
        short_writes::apply(&source, &dest);
        let f = std::fs::OpenOptions::new()
            .write(true)
            .open(&dest)
            .with_context(|| format!("Failed reopening {dest:?} to flush it"))?;
        // CopyFileExW gives the copy its source's last-write time: an hours-old held
        // file would look stale from the first byte, and another instance on the
        // share could reclaim the staging file before the rename. Written now.
        f.set_modified(SystemTime::now())
            .with_context(|| format!("Failed stamping the time on {dest:?}"))?;
        f.sync_all().with_context(|| format!("Failed flushing {dest:?} to disk"))?;
        Ok(f.metadata().with_context(|| format!("Failed reading the size of {dest:?}"))?.len())
    })
    .await
    .context("delivery copy task")?
}

/// Tests: sources whose copy arrives one byte short.
#[cfg(test)]
pub(crate) mod short_writes {
    use super::*;

    static SOURCES: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());

    pub(crate) fn of(source: &Path) {
        SOURCES.lock().unwrap().push(source.to_path_buf());
    }

    pub(super) fn apply(source: &Path, dest: &Path) {
        if SOURCES.lock().unwrap().iter().any(|s| s == source) {
            let f = std::fs::OpenOptions::new().write(true).open(dest).unwrap();
            f.set_len(f.metadata().unwrap().len() - 1).unwrap();
        }
    }
}

pub struct WatchfolderDelivery;

impl WatchfolderDelivery {
    /// Deliver `source_file` into `watchfolder_dir` as `{slug}.mxf`.
    ///
    /// On a name collision the file is delivered as `{slug}_2.mxf`, `_3`, … The
    /// caller is expected to surface `suffixed` to MCR so an operator knows two
    /// assets now share a slug.
    pub async fn deliver(
        source_file: &Path,
        watchfolder_dir: &Path,
        slug: &str,
    ) -> Result<Delivered> {
        Self::deliver_with(source_file, watchfolder_dir, slug, |_, _| Ok(true)).await
    }

    /// [`Self::deliver`] with a hook that runs after the staging file is
    /// written, flushed and size-checked, immediately before the rename. It gets
    /// the final path and size. `Ok(true)` goes on; `Ok(false)` abandons the
    /// delivery with [`LeaseLostBeforeRename`]; `Err` abandons it with that
    /// error. Either way the staging file is removed and nothing is renamed.
    /// The hook runs again if the name has to change because something took it
    /// during the copy, so it always describes the path about to be renamed to.
    ///
    /// Every other failure is a [`DeliveryError`] (P11.2a): `Unreachable` for
    /// the watchfolder's own I/O, `Refused` for what no wait can fix.
    pub async fn deliver_with<F>(
        source_file: &Path,
        watchfolder_dir: &Path,
        slug: &str,
        before_rename: F,
    ) -> Result<Delivered>
    where
        F: FnMut(&Path, u64) -> Result<bool>,
    {
        // `watchfolder_dir` may be a per-journalist day folder (P18.3): it is
        // created here, just before the staging write, and a failure is the
        // same Unreachable a missing watchfolder gives, never a fall-back to
        // the root. The staging file, the collision `_N` and the rename all
        // stay inside it: "atomic `.tmp` → rename delivery, never overwrite a
        // file in the watchfolder."
        tokio::fs::create_dir_all(watchfolder_dir)
            .await
            .with_context(|| format!("Failed creating watchfolder {watchfolder_dir:?}"))
            .map_err(DeliveryError::unreachable)?;
        Self::deliver_into(source_file, watchfolder_dir, slug, before_rename).await.map_err(|e| e.error)
    }

    /// [`Self::deliver_with`] into a folder that must exist: it is never
    /// created (P27.1: the Dalet folder of «Ingest στο Dalet» is not ours).
    /// The error also says whether a file may have its final name all the same.
    pub(crate) async fn deliver_into<F>(
        source_file: &Path,
        watchfolder_dir: &Path,
        slug: &str,
        mut before_rename: F,
    ) -> std::result::Result<Delivered, Undelivered>
    where
        F: FnMut(&Path, u64) -> Result<bool>,
    {
        let source_bytes = tokio::fs::metadata(source_file)
            .await
            .with_context(|| format!("Delivery source {source_file:?} is not readable"))
            .map_err(DeliveryError::refused)?
            .len();
        if source_bytes == 0 {
            return Err(Undelivered::from(DeliveryError::refused(anyhow!(
                "Refusing to deliver a zero-byte file for slug {slug}"
            ))));
        }

        // The name lookups touch the share (up to 999 `exists()` calls): on the
        // blocking pool, bounded (P17.12b). The pick, its claim and its checks
        // stay one closure, so two workers delivering one slug still pick as
        // before. A share that does not answer in time is waited for; a name
        // that could not be checked is never used.
        let limit = WATCHFOLDER_PROBE_TIMEOUT;
        let (dir, owned_slug) = (watchfolder_dir.to_path_buf(), slug.to_string());
        let picked = on_blocking_thread(limit, move || Self::pick_free_name(&dir, &owned_slug)).await;
        let (mut final_dest, mut filename, mut n, staged) = match picked {
            Some(pick) => pick.map_err(DeliveryError::refused)?,
            None => {
                return Err(Undelivered::from(anyhow::Error::new(DeliveryError::Unreachable(format!(
                    "The watchfolder did not answer within {} s while a name was chosen for {slug}",
                    limit.as_secs()
                )))))
            }
        };

        // Always stage through a hidden temporary file in the *destination*
        // directory. The same-volume rename shortcut is deliberately not used:
        // the copy path is the one that has to be correct on an SMB share, so it
        // is the only path, and it is exercised on every delivery rather than
        // only when the watchfolder happens to be remote.
        //
        // `staged` holds the staging path in the in-flight registry until this
        // function returns, however it returns, so neither the sweep nor another
        // worker's name pick can mistake a copy in progress for a stale leftover.
        let temp_dest = staged.path().to_path_buf();

        let written = match copy_durably(source_file, &temp_dest).await {
            Ok(n) => n,
            Err(e) => {
                let _ = tokio::fs::remove_file(&temp_dest).await;
                return Err(DeliveryError::unreachable(e).into());
            }
        };
        if written != source_bytes {
            let _ = tokio::fs::remove_file(&temp_dest).await;
            return Err(Undelivered::from(DeliveryError::unreachable(anyhow!(
                "Short write delivering {slug}: {written} bytes written, {source_bytes} expected"
            ))));
        }

        // The last moment before the file can be seen under its final name: the
        // caller records where it is going, so a crash after the rename is
        // recognised at the next start-up and the video is not delivered twice.
        loop {
            match before_rename(&final_dest, written) {
                Ok(true) => {}
                Ok(false) => {
                    let _ = tokio::fs::remove_file(&temp_dest).await;
                    return Err(Undelivered::nothing_landed(anyhow::Error::new(LeaseLostBeforeRename)));
                }
                Err(e) => {
                    let _ = tokio::fs::remove_file(&temp_dest).await;
                    return Err(Undelivered::nothing_landed(e));
                }
            }

            // Never replaces: on Windows a plain rename silently overwrites an
            // existing target, and a file that appeared during the copy (another
            // instance, a person) must survive (defect D-05).
            let (from, to) = (temp_dest.clone(), final_dest.clone());
            let renamed = tokio::task::spawn_blocking(move || omni_core::fsutil::rename_no_replace(&from, &to))
                .await
                .context("delivery rename task")
                .map_err(DeliveryError::unreachable)?;
            match renamed {
                Ok(()) => break,
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                    // Taken since the pick: the next free name, same staging file.
                    let taken = filename.clone();
                    let (dir, owned_slug) = (watchfolder_dir.to_path_buf(), slug.to_string());
                    let next = on_blocking_thread(limit, move || Self::next_free_after(&dir, &owned_slug, n)).await;
                    let Some(next) = next else {
                        let _ = tokio::fs::remove_file(&temp_dest).await;
                        return Err(Undelivered::nothing_landed(anyhow::Error::new(DeliveryError::Unreachable(format!(
                            "The watchfolder did not answer within {} s after {taken} was found taken",
                            limit.as_secs()
                        )))));
                    };
                    let Some((next_n, next_name)) = next else {
                        let _ = tokio::fs::remove_file(&temp_dest).await;
                        return Err(Undelivered::nothing_landed(DeliveryError::refused(anyhow!(
                            "Refusing to deliver {slug}: 999 files with that slug already exist in the watchfolder"
                        ))));
                    };
                    warn!("{taken} appeared in the watchfolder during the copy; delivering as {next_name}");
                    (n, filename) = (next_n, next_name);
                    final_dest = watchfolder_dir.join(&filename);
                }
                Err(e) => {
                    // An SMB rename can succeed while its reply is lost: then the file
                    // is there under its final name and the staging file is gone, and
                    // delivering again would put the video on air twice.
                    // Asked off the async thread, bounded: no answer counts as not
                    // landed, the video waits, and the marker written by
                    // `before_rename` settles it at the next lease (never a second copy).
                    let (to, from) = (final_dest.clone(), temp_dest.clone());
                    let landed = on_blocking_thread(limit, move || rename_landed_on_share(&to, &from, written)).await;
                    if landed == Some(true) {
                        warn!("The rename to {filename} reported an error ({e}) but the file arrived complete; treating it as delivered");
                        break;
                    }
                    return Err(Undelivered::from(DeliveryError::unreachable(
                        anyhow::Error::new(e).context(format!("Failed atomic rename to {final_dest:?}")),
                    )));
                }
            }
        }
        drop(staged);
        let suffixed = n > 1;

        if suffixed {
            warn!(
                "Slug collision: delivered as {filename} because {slug}.mxf already exists in the watchfolder"
            );
        }
        info!("Delivered {} ({} bytes) to {:?}", filename, written, final_dest);

        Ok(Delivered {
            path: final_dest,
            filename,
            suffixed,
            bytes: written,
        })
    }

    /// First free `{slug}.mxf`, `{slug}_2.mxf`, … in the destination.
    ///
    /// Also treats a live `.{name}.tmp` as taken, so two workers delivering
    /// colliding slugs at the same moment do not stage into the same temporary
    /// file and corrupt each other. The staging path is claimed in the in-flight
    /// registry as part of the pick, so the choice itself is race-free. A staging
    /// file that is old, unopened and not in flight is a leftover of an
    /// interrupted copy and is reclaimed (P1.22) instead of costing a `_N`.
    /// A name MCR already moved into `Ingested\` («Έγινε ingest», P18.28) is
    /// taken too, so a second, different file never carries it.
    /// Blocking file I/O on the share: called only through `on_blocking_thread`.
    fn pick_free_name(dir: &Path, slug: &str) -> Result<(PathBuf, String, u32, StagingClaim)> {
        for n in 1..=999u32 {
            let filename = if n == 1 {
                format!("{slug}.mxf")
            } else {
                format!("{slug}_{n}.mxf")
            };
            let dest = dir.join(&filename);
            let Some(claim) = StagingClaim::try_new(dir.join(format!(".{filename}.tmp"))) else {
                continue;
            };
            if dest.exists() || dir.join(INGESTED_DIR).join(&filename).exists() {
                continue;
            }
            if claim.path().exists() && !remove_if_stale(claim.path()) {
                continue;
            }
            return Ok((dest, filename, n, claim));
        }
        Err(anyhow!(
            "Refusing to deliver {slug}: 999 files with that slug already exist in the watchfolder"
        ))
    }

    /// The first name after number `after` whose final file does not exist,
    /// in the folder or in its `Ingested\`.
    fn next_free_after(dir: &Path, slug: &str, after: u32) -> Option<(u32, String)> {
        (after + 1..=999u32)
            .map(|n| (n, format!("{slug}_{n}.mxf")))
            .find(|(_, name)| !dir.join(name).exists() && !dir.join(INGESTED_DIR).join(name).exists())
    }

    /// Remove one job's scratch directory (plan P1.4, defect D-04).
    ///
    /// The previous implementation deleted every file in a shared temp
    /// directory whose name started with `"{job_id}_"`. Job 1 therefore deleted
    /// the working files of jobs 10-19, 100-199 and 1000-1999 while they were
    /// mid-transcode — concurrent jobs silently corrupted each other, and the
    /// symptom (ffmpeg failing on a vanished input) pointed nowhere near the
    /// cause.
    ///
    /// Each job now owns `temp/jobs/{id}/` and cleanup removes exactly that
    /// directory. Never reintroduce a filename-prefix match here.
    pub async fn cleanup_job_temp_files(job_temp_dir: &Path) {
        if !job_temp_dir.exists() {
            return;
        }
        if let Err(e) = tokio::fs::remove_dir_all(job_temp_dir).await {
            // A tool still holding a handle is the usual cause. Worth a warning,
            // never worth failing a delivered job over.
            warn!("Could not remove job temp directory {job_temp_dir:?}: {e}");
        }
    }

    /// Remove scratch directories for jobs that are no longer running.
    ///
    /// Called at start-up: a crash leaves per-job directories behind, and on a
    /// busy newsroom machine those are gigabytes of source media.
    pub async fn sweep_orphan_job_dirs(jobs_root: &Path, running: &[i64]) -> usize {
        let mut removed = 0;
        let Ok(mut dir) = tokio::fs::read_dir(jobs_root).await else {
            return 0;
        };
        while let Ok(Some(entry)) = dir.next_entry().await {
            let name = entry.file_name().to_string_lossy().to_string();
            // Only touch directories whose name is a job id. Anything else in
            // there was put there by a human and is not ours to delete.
            let Ok(id) = name.parse::<i64>() else {
                continue;
            };
            if running.contains(&id) {
                continue;
            }
            if tokio::fs::remove_dir_all(entry.path()).await.is_ok() {
                removed += 1;
            }
        }
        if removed > 0 {
            info!("Removed {removed} orphaned job temp director(ies)");
        }
        removed
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn scratch() -> (tempfile::TempDir, PathBuf, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let watchfolder = dir.path().join("watchfolder");
        let work = dir.path().join("work");
        tokio::fs::create_dir_all(&watchfolder).await.unwrap();
        tokio::fs::create_dir_all(&work).await.unwrap();
        (dir, watchfolder, work)
    }

    async fn source(work: &Path, name: &str, content: &[u8]) -> PathBuf {
        let p = work.join(name);
        tokio::fs::write(&p, content).await.unwrap();
        p
    }

    #[tokio::test]
    async fn delivers_under_the_slug_and_leaves_no_temporary_file() {
        let (_d, watchfolder, work) = scratch().await;
        let src = source(&work, "out.mxf", b"MOCK_BROADCAST_MXF_BYTES").await;

        let delivered = WatchfolderDelivery::deliver(&src, &watchfolder, "1_PAPADAKI_TOPIC")
            .await
            .unwrap();

        assert_eq!(delivered.filename, "1_PAPADAKI_TOPIC.mxf");
        assert!(!delivered.suffixed);
        assert!(delivered.path.exists());
        assert_eq!(delivered.bytes, b"MOCK_BROADCAST_MXF_BYTES".len() as u64);

        // Nothing hidden left behind for Dalet's scanner to trip over.
        let leftovers: Vec<String> = std::fs::read_dir(&watchfolder)
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n.starts_with('.') || n.ends_with(".tmp"))
            .collect();
        assert!(leftovers.is_empty(), "staging files left behind: {leftovers:?}");
    }

    #[tokio::test]
    async fn a_large_file_arrives_byte_for_byte_and_quickly() {
        // P1.11: the OS copy replaced an 8 KiB-chunk tokio copy that
        // delivered at ~90 MB/s. 48 MiB of non-repeating bytes, so a copy
        // that dropped or reordered a block cannot pass.
        let (_d, watchfolder, work) = scratch().await;
        let mut x: u64 = 0x9E37_79B9_7F4A_7C15;
        let content: Vec<u8> = (0..48 * 1024 * 1024)
            .map(|_| {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                x as u8
            })
            .collect();
        let src = source(&work, "big.mxf", &content).await;

        let started = std::time::Instant::now();
        let delivered = WatchfolderDelivery::deliver(&src, &watchfolder, "2_NIKOLAOU_BIG").await.unwrap();
        let took = started.elapsed();

        assert_eq!(delivered.bytes, content.len() as u64);
        assert!(std::fs::read(&delivered.path).unwrap() == content, "delivered bytes differ from the source");
        // Generous (the old copy needed ~0.5 s here, an OS copy ~0.05 s):
        // only a return to per-chunk round trips on a slow disk trips it.
        assert!(took < std::time::Duration::from_secs(5), "delivery of 48 MiB took {took:?}");
    }

    #[tokio::test]
    async fn an_existing_watchfolder_file_is_never_overwritten() {
        // Defect D-05. The old code called remove_file on the destination, so a
        // slug collision silently replaced an asset Dalet had already ingested
        // and an editor may already have cut into a running order.
        let (_d, watchfolder, work) = scratch().await;

        let already_on_air = watchfolder.join("3_PAPADAKI_KNICKS.mxf");
        tokio::fs::write(&already_on_air, b"THE_ASSET_ALREADY_IN_DALET")
            .await
            .unwrap();

        let src = source(&work, "new.mxf", b"A_DIFFERENT_CLIP").await;
        let delivered = WatchfolderDelivery::deliver(&src, &watchfolder, "3_PAPADAKI_KNICKS")
            .await
            .unwrap();

        assert_eq!(delivered.filename, "3_PAPADAKI_KNICKS_2.mxf");
        assert!(delivered.suffixed, "collision was not flagged to the operator");

        // The original is byte-for-byte untouched.
        assert_eq!(
            tokio::fs::read(&already_on_air).await.unwrap(),
            b"THE_ASSET_ALREADY_IN_DALET",
            "an asset already in the watchfolder was overwritten"
        );
    }

    #[tokio::test]
    async fn repeated_collisions_keep_counting_up() {
        let (_d, watchfolder, work) = scratch().await;
        for n in 1..=3 {
            let src = source(&work, &format!("clip{n}.mxf"), format!("clip{n}").as_bytes()).await;
            let delivered = WatchfolderDelivery::deliver(&src, &watchfolder, "1_MCR_X")
                .await
                .unwrap();
            let expected = if n == 1 {
                "1_MCR_X.mxf".to_string()
            } else {
                format!("1_MCR_X_{n}.mxf")
            };
            assert_eq!(delivered.filename, expected);
        }
        let count = std::fs::read_dir(&watchfolder).unwrap().count();
        assert_eq!(count, 3, "deliveries replaced each other instead of coexisting");
    }

    #[tokio::test]
    async fn a_zero_byte_source_is_refused() {
        // Better a job in review than a zero-byte file in the running order.
        let (_d, watchfolder, work) = scratch().await;
        let src = source(&work, "empty.mxf", b"").await;
        let err = WatchfolderDelivery::deliver(&src, &watchfolder, "1_MCR_EMPTY")
            .await
            .unwrap_err();
        assert!(err.to_string().contains("zero-byte"), "{err}");
        assert_eq!(
            std::fs::read_dir(&watchfolder).unwrap().count(),
            0,
            "a zero-byte delivery still produced a file"
        );
    }

    #[tokio::test]
    async fn cleanup_removes_only_the_given_jobs_directory() {
        // Defect D-04: cleanup used to match the filename prefix "{id}_", so
        // job 1 deleted the working files of jobs 10-19 and 100-199 mid-flight.
        let (_d, _watchfolder, work) = scratch().await;
        let jobs = work.join("jobs");

        for id in [1i64, 10, 19, 100] {
            let dir = jobs.join(id.to_string());
            tokio::fs::create_dir_all(&dir).await.unwrap();
            tokio::fs::write(dir.join("source.mp4"), b"media").await.unwrap();
        }

        WatchfolderDelivery::cleanup_job_temp_files(&jobs.join("1")).await;

        assert!(!jobs.join("1").exists(), "job 1's directory was not removed");
        for survivor in [10i64, 19, 100] {
            assert!(
                jobs.join(survivor.to_string()).join("source.mp4").exists(),
                "cleaning up job 1 destroyed job {survivor}'s working files"
            );
        }
    }

    #[tokio::test]
    async fn the_startup_sweep_spares_running_jobs_and_foreign_directories() {
        let (_d, _watchfolder, work) = scratch().await;
        let jobs = work.join("jobs");
        for name in ["1", "2", "3", "notes-from-an-engineer"] {
            let dir = jobs.join(name);
            tokio::fs::create_dir_all(&dir).await.unwrap();
            tokio::fs::write(dir.join("f"), b"x").await.unwrap();
        }

        let removed = WatchfolderDelivery::sweep_orphan_job_dirs(&jobs, &[2]).await;

        assert_eq!(removed, 2, "expected jobs 1 and 3 to be swept");
        assert!(!jobs.join("1").exists());
        assert!(jobs.join("2").exists(), "a running job's workspace was deleted");
        assert!(!jobs.join("3").exists());
        assert!(
            jobs.join("notes-from-an-engineer").exists(),
            "the sweep deleted a directory that is not a job id"
        );
    }

    // ---- P1.22: stale staging files ----

    /// Make `path` look like it was last written `secs` ago.
    fn age(path: &Path, secs: u64) {
        let f = std::fs::OpenOptions::new().write(true).open(path).unwrap();
        let then = SystemTime::now() - Duration::from_secs(secs);
        let times = std::fs::FileTimes::new().set_modified(then);
        // A real leftover is old in both senses; the sweep goes by the newer.
        #[cfg(windows)]
        let times = {
            use std::os::windows::fs::FileTimesExt;
            times.set_created(then)
        };
        f.set_times(times).unwrap();
    }

    fn old_file(dir: &Path, name: &str, content: &[u8]) -> PathBuf {
        let p = dir.join(name);
        std::fs::write(&p, content).unwrap();
        age(&p, 3600);
        p
    }

    fn names(dir: &Path) -> Vec<String> {
        let mut v: Vec<String> = std::fs::read_dir(dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        v.sort();
        v
    }

    #[tokio::test]
    async fn an_old_unheld_staging_file_is_reclaimed_and_the_name_is_reused() {
        let (_d, watchfolder, work) = scratch().await;
        let stale = old_file(&watchfolder, ".5_ANNA_CLIP.mxf.tmp", b"half a copy from a crash");
        let src = source(&work, "out.mxf", b"THE_REAL_VIDEO").await;

        let delivered = WatchfolderDelivery::deliver(&src, &watchfolder, "5_ANNA_CLIP").await.unwrap();

        assert_eq!(delivered.filename, "5_ANNA_CLIP.mxf", "a stale staging file cost a _N");
        assert!(!delivered.suffixed);
        assert!(!stale.exists());
        assert_eq!(names(&watchfolder), vec!["5_ANNA_CLIP.mxf".to_string()]);
        assert_eq!(std::fs::read(&delivered.path).unwrap(), b"THE_REAL_VIDEO");
    }

    #[tokio::test]
    async fn a_fresh_staging_file_is_kept_and_the_next_name_is_used() {
        let (_d, watchfolder, work) = scratch().await;
        let fresh = watchfolder.join(".6_ANNA_CLIP.mxf.tmp");
        std::fs::write(&fresh, b"another daemon is copying").unwrap();
        age(&fresh, 60);
        let src = source(&work, "out.mxf", b"VIDEO").await;

        let delivered = WatchfolderDelivery::deliver(&src, &watchfolder, "6_ANNA_CLIP").await.unwrap();

        assert_eq!(delivered.filename, "6_ANNA_CLIP_2.mxf");
        assert_eq!(std::fs::read(&fresh).unwrap(), b"another daemon is copying", "a fresh staging file was touched");
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn an_old_staging_file_another_handle_holds_open_is_kept() {
        let (_d, watchfolder, work) = scratch().await;
        let held = old_file(&watchfolder, ".7_ANNA_CLIP.mxf.tmp", b"still being read or written");
        let _other_handle = std::fs::File::open(&held).unwrap();
        let src = source(&work, "out.mxf", b"VIDEO").await;

        let delivered = WatchfolderDelivery::deliver(&src, &watchfolder, "7_ANNA_CLIP").await.unwrap();

        assert_eq!(delivered.filename, "7_ANNA_CLIP_2.mxf");
        assert!(held.exists(), "a staging file another process had open was removed");
        assert_eq!(sweep_stale_staging(&watchfolder), 0, "the sweep removed a file that was open");
        assert!(held.exists());
    }

    #[tokio::test]
    async fn a_staging_file_in_the_in_flight_registry_is_kept_however_old() {
        let (_d, watchfolder, work) = scratch().await;
        let busy = old_file(&watchfolder, ".8_ANNA_CLIP.mxf.tmp", b"this process is writing it");
        let claim = StagingClaim::try_new(busy.clone()).expect("claimed");
        let src = source(&work, "out.mxf", b"VIDEO").await;

        let delivered = WatchfolderDelivery::deliver(&src, &watchfolder, "8_ANNA_CLIP").await.unwrap();
        assert_eq!(delivered.filename, "8_ANNA_CLIP_2.mxf");
        assert_eq!(sweep_stale_staging(&watchfolder), 0);
        assert!(busy.exists(), "an in-flight staging file was removed");

        // Released on drop: now it is just an old leftover.
        drop(claim);
        assert_eq!(sweep_stale_staging(&watchfolder), 1);
        assert!(!busy.exists());
    }

    #[tokio::test]
    async fn files_that_are_not_ours_and_finished_mxf_files_are_never_touched() {
        let (_d, watchfolder, work) = scratch().await;
        let bystanders = [
            ("9_ANNA_CLIP.mxf", &b"already ingested by Dalet"[..]),
            ("notes.txt", b"an editor's note"),
            (".hidden.tmp", b"not our suffix"),
            ("9_ANNA_CLIP.mxf.tmp", b"no leading dot"),
            (".9_ANNA_CLIP.mxf", b"no .tmp"),
            (".mxf.tmp", b"no name between"),
            (".omni-probe-abc.tmp", b"not a pid"),
            (".omni-probe-.tmp", b"empty pid"),
            (".other-tool-123.tmp", b"somebody else's probe"),
        ];
        for (name, content) in bystanders {
            old_file(&watchfolder, name, content);
        }
        std::fs::create_dir(watchfolder.join("sub")).unwrap();
        old_file(&watchfolder.join("sub"), ".nested.mxf.tmp", b"below the top level");
        let before = names(&watchfolder);
        let src = source(&work, "out.mxf", b"NEW").await;

        // The slug collides with the finished file: it is skipped, never replaced.
        let delivered = WatchfolderDelivery::deliver(&src, &watchfolder, "9_ANNA_CLIP").await.unwrap();
        assert_eq!(delivered.filename, "9_ANNA_CLIP_2.mxf");
        assert_eq!(sweep_stale_staging(&watchfolder), 0);

        let mut expected = before;
        expected.push("9_ANNA_CLIP_2.mxf".to_string());
        expected.sort();
        assert_eq!(names(&watchfolder), expected, "a file that is not ours was removed");
        for (name, content) in bystanders {
            assert_eq!(std::fs::read(watchfolder.join(name)).unwrap(), content, "{name} was changed");
        }
        assert!(watchfolder.join("sub").join(".nested.mxf.tmp").exists(), "the sweep recursed");
    }

    #[tokio::test]
    async fn the_sweep_removes_old_staging_and_probe_files_and_spares_fresh_ones() {
        let (_d, watchfolder, _work) = scratch().await;
        old_file(&watchfolder, ".1_OLD.mxf.tmp", b"x");
        old_file(&watchfolder, ".omni-probe-4242.tmp", b"omni");
        let fresh = watchfolder.join(".2_FRESH.mxf.tmp");
        std::fs::write(&fresh, b"y").unwrap();
        let fresh_probe = watchfolder.join(".omni-probe-99.tmp");
        std::fs::write(&fresh_probe, b"omni").unwrap();

        assert_eq!(sweep_stale_staging(&watchfolder), 2);
        assert_eq!(names(&watchfolder), vec![".2_FRESH.mxf.tmp".to_string(), ".omni-probe-99.tmp".to_string()]);
        assert_eq!(sweep_stale_staging(&watchfolder.join("does-not-exist")), 0);
    }

    #[tokio::test]
    async fn the_in_flight_claim_is_released_on_every_exit_path() {
        let (_d, watchfolder, work) = scratch().await;
        let src = source(&work, "out.mxf", b"VIDEO").await;
        let staging = watchfolder.join(".10_ANNA_CLIP.mxf.tmp");

        // Refused by the hook: nothing renamed, staging gone, claim released.
        let err = WatchfolderDelivery::deliver_with(&src, &watchfolder, "10_ANNA_CLIP", |_, _| Ok(false))
            .await
            .unwrap_err();
        assert!(err.downcast_ref::<LeaseLostBeforeRename>().is_some(), "{err:#}");
        assert!(names(&watchfolder).is_empty(), "a refused delivery left files: {:?}", names(&watchfolder));
        assert!(StagingClaim::try_new(staging.clone()).is_some(), "claim still held after a refusal");

        // The hook failing: same.
        let err = WatchfolderDelivery::deliver_with(&src, &watchfolder, "10_ANNA_CLIP", |_, _| Err(anyhow!("db down")))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("db down"));
        assert!(names(&watchfolder).is_empty());

        assert!(StagingClaim::try_new(staging).is_some(), "claim still held after a failing hook");

        // Success: the claim is released too.
        let ok = WatchfolderDelivery::deliver(&src, &watchfolder, "10_ANNA_CLIP").await.unwrap();
        assert_eq!(ok.filename, "10_ANNA_CLIP.mxf");
        assert!(StagingClaim::try_new(watchfolder.join(".10_ANNA_CLIP.mxf.tmp")).is_some());
    }

    #[tokio::test]
    async fn the_hook_runs_after_the_copy_and_before_the_final_name_exists() {
        let (_d, watchfolder, work) = scratch().await;
        let src = source(&work, "out.mxf", b"TWELVE_BYTES").await;
        let mut seen = None;
        let delivered = WatchfolderDelivery::deliver_with(&src, &watchfolder, "11_ANNA_CLIP", |to, bytes| {
            seen = Some((to.to_path_buf(), bytes, to.exists(), watchfolder.join(".11_ANNA_CLIP.mxf.tmp").exists()));
            Ok(true)
        })
        .await
        .unwrap();
        let (to, bytes, final_existed, staging_existed) = seen.expect("hook ran");
        assert_eq!((to, bytes), (delivered.path.clone(), 12));
        assert!(!final_existed, "the hook ran after the rename");
        assert!(staging_existed, "the hook ran before the copy finished");
    }

    #[tokio::test]
    async fn a_copy_of_an_old_source_is_not_stale_from_its_first_byte() {
        // CopyFileExW stamps the copy with the source's last-write time; an hours-old
        // held file must not make its own staging file reclaimable by another instance.
        let (_d, watchfolder, work) = scratch().await;
        let src = old_file(&work, "held.mxf", b"A_HELD_VIDEO_FROM_THIS_MORNING");
        let staging = watchfolder.join(".12_ANNA_CLIP.mxf.tmp");

        let n = copy_durably(&src, &staging).await.unwrap();

        assert_eq!(n, 30);
        let age_now = SystemTime::now().duration_since(std::fs::metadata(&staging).unwrap().modified().unwrap()).unwrap();
        assert!(age_now < Duration::from_secs(60), "the copy kept its source's last-write time ({age_now:?} old)");
        assert!(!remove_if_stale(&staging), "a staging file just written was judged stale");
        assert!(staging.exists());
        assert_eq!(sweep_stale_staging(&watchfolder), 0);
    }

    #[tokio::test]
    async fn a_file_with_an_old_last_write_time_but_a_fresh_creation_time_is_not_stale() {
        let (_d, watchfolder, _work) = scratch().await;
        let p = watchfolder.join(".14_ANNA_CLIP.mxf.tmp");
        std::fs::write(&p, b"just created, carries an old last-write time").unwrap();
        let f = std::fs::OpenOptions::new().write(true).open(&p).unwrap();
        f.set_modified(SystemTime::now() - Duration::from_secs(3600)).unwrap();
        drop(f);

        assert!(!remove_if_stale(&p), "the newer of last-write and creation must decide");
        assert!(p.exists());
    }

    #[tokio::test]
    async fn a_name_taken_during_the_copy_is_never_replaced_and_the_next_name_is_used() {
        let (_d, watchfolder, work) = scratch().await;
        let src = source(&work, "out.mxf", b"THE_NEW_VIDEO").await;
        let mut seen: Vec<PathBuf> = Vec::new();
        let wf = watchfolder.clone();

        let delivered = WatchfolderDelivery::deliver_with(&src, &watchfolder, "13_ANNA_CLIP", |to, _| {
            if seen.is_empty() {
                // Something else creates the file between the pick and the rename.
                std::fs::write(wf.join("13_ANNA_CLIP.mxf"), b"CREATED_BY_SOMEONE_ELSE").unwrap();
            }
            seen.push(to.to_path_buf());
            Ok(true)
        })
        .await
        .unwrap();

        assert_eq!(std::fs::read(watchfolder.join("13_ANNA_CLIP.mxf")).unwrap(), b"CREATED_BY_SOMEONE_ELSE");
        assert_eq!(delivered.filename, "13_ANNA_CLIP_2.mxf");
        assert!(delivered.suffixed);
        assert_eq!(std::fs::read(&delivered.path).unwrap(), b"THE_NEW_VIDEO");
        assert_eq!(names(&watchfolder), vec!["13_ANNA_CLIP.mxf".to_string(), "13_ANNA_CLIP_2.mxf".to_string()]);
        // The hook was told about the name that was really used.
        assert_eq!(seen, vec![watchfolder.join("13_ANNA_CLIP.mxf"), watchfolder.join("13_ANNA_CLIP_2.mxf")]);
    }

    /// P11.2a review: the waiting delivery's own leftover staging file goes
    /// whatever its age, but never one this process is writing or anything
    /// holds open, and never another name's.
    #[tokio::test]
    async fn a_waiting_deliverys_own_fresh_staging_file_is_reclaimed_but_never_one_in_use() {
        let (_d, watchfolder, _work) = scratch().await;
        let own = watchfolder.join(".20_ANNA_CLIP.mxf.tmp");
        let other = watchfolder.join(".21_ANNA_CLIP.mxf.tmp");
        std::fs::write(&own, b"half a copy, a minute old").unwrap();
        std::fs::write(&other, b"someone else's fresh copy").unwrap();
        // This delivery run began after the cut copy was written.
        let parked = SystemTime::now() + Duration::from_secs(1);

        // In this process's in-flight registry: kept.
        let claim = StagingClaim::try_new(own.clone()).expect("claimed");
        assert!(!reclaim_own_staging(&watchfolder, "20_ANNA_CLIP.mxf", parked));
        assert!(own.exists());
        drop(claim);

        // Held open by another handle (another machine's copy): kept.
        #[cfg(windows)]
        {
            let handle = std::fs::File::open(&own).unwrap();
            assert!(!reclaim_own_staging(&watchfolder, "20_ANNA_CLIP.mxf", parked));
            assert!(own.exists());
            drop(handle);
        }

        assert!(reclaim_own_staging(&watchfolder, "20_ANNA_CLIP.mxf", parked), "a fresh leftover of our own name");
        assert!(!own.exists());
        assert!(other.exists(), "another name's fresh staging file keeps the age rule");
        assert_eq!(sweep_stale_staging(&watchfolder), 0);
        assert!(!reclaim_own_staging(&watchfolder, "20_ANNA_CLIP.mxf", parked), "nothing left to reclaim");
    }

    /// P11.2b review finding 2: a staging file of the video's own name that
    /// was already there when this delivery run began is a cut copy, whatever
    /// its age; one created after the run began (another instance's fresh
    /// copy) keeps the age rule.
    #[tokio::test]
    async fn only_a_staging_file_older_than_the_run_start_is_reclaimed() {
        let (_d, watchfolder, _work) = scratch().await;
        let own = watchfolder.join(".22_ANNA_CLIP.mxf.tmp");
        let run_started = SystemTime::now();
        std::thread::sleep(Duration::from_millis(20));
        std::fs::write(&own, b"a copy started after this run began").unwrap();

        assert!(!reclaim_own_staging(&watchfolder, "22_ANNA_CLIP.mxf", run_started));
        assert!(own.exists(), "a staging file newer than the run's start was reclaimed");
        assert!(!remove_if_stale(&own), "and the age rule keeps it too");

        // The next run starts after it was written: it is a cut copy, reclaimed.
        std::thread::sleep(Duration::from_millis(20));
        assert!(reclaim_own_staging(&watchfolder, "22_ANNA_CLIP.mxf", SystemTime::now()));
        assert!(!own.exists());
    }

    fn kind(err: &anyhow::Error) -> &'static str {
        match err.downcast_ref::<DeliveryError>() {
            Some(DeliveryError::Unreachable(_)) => "unreachable",
            Some(DeliveryError::Refused(_)) => "refused",
            None => "other",
        }
    }

    /// P11.2a: the caller parks the video for a share that does not answer, and
    /// only for that; a delivery that can never work is not waited for.
    #[tokio::test]
    async fn each_failure_says_whether_waiting_for_the_watchfolder_can_help() {
        let (d, watchfolder, work) = scratch().await;
        let src = source(&work, "out.mxf", b"A_FINISHED_MXF").await;

        // The watchfolder cannot be created (its parent is a file): unreachable.
        let blocker = d.path().join("blocker");
        std::fs::write(&blocker, b"a file where the share should be").unwrap();
        let err = WatchfolderDelivery::deliver(&src, &blocker.join("watch"), "1_ANNA_CLIP").await.unwrap_err();
        assert_eq!(kind(&err), "unreachable", "{err:#}");
        assert!(err.to_string().contains("Failed creating watchfolder"), "the message is kept: {err}");

        // The source is gone, or empty: refused.
        let err = WatchfolderDelivery::deliver(&work.join("missing.mxf"), &watchfolder, "2_ANNA_CLIP").await.unwrap_err();
        assert_eq!(kind(&err), "refused", "{err:#}");
        assert!(err.to_string().contains("is not readable"), "{err}");
        let empty = source(&work, "empty.mxf", b"").await;
        let err = WatchfolderDelivery::deliver(&empty, &watchfolder, "3_ANNA_CLIP").await.unwrap_err();
        assert_eq!(kind(&err), "refused", "{err:#}");
        assert!(err.to_string().contains("zero-byte"), "{err}");

        // 999 files with the slug, found at the pick: refused.
        for n in 1..=999u32 {
            let name = if n == 1 { "4_ANNA_CLIP.mxf".to_string() } else { format!("4_ANNA_CLIP_{n}.mxf") };
            std::fs::write(watchfolder.join(name), b"x").unwrap();
        }
        let err = WatchfolderDelivery::deliver(&src, &watchfolder, "4_ANNA_CLIP").await.unwrap_err();
        assert_eq!(kind(&err), "refused", "{err:#}");
        assert!(err.to_string().contains("999 files"), "{err}");

        // ... and taken during the copy, at the rename: refused too.
        let wf = watchfolder.clone();
        let err = WatchfolderDelivery::deliver_with(&src, &watchfolder, "5_ANNA_CLIP", |_, _| {
            for n in 1..=999u32 {
                let name = if n == 1 { "5_ANNA_CLIP.mxf".to_string() } else { format!("5_ANNA_CLIP_{n}.mxf") };
                let _ = std::fs::write(wf.join(name), b"x");
            }
            Ok(true)
        })
        .await
        .unwrap_err();
        assert_eq!(kind(&err), "refused", "{err:#}");

        // The hook's own answers keep their own types.
        let err = WatchfolderDelivery::deliver_with(&src, &watchfolder, "6_ANNA_CLIP", |_, _| Ok(false)).await.unwrap_err();
        assert!(err.downcast_ref::<LeaseLostBeforeRename>().is_some(), "{err:#}");
        assert_eq!(kind(&err), "other");
        let err = WatchfolderDelivery::deliver_with(&src, &watchfolder, "6_ANNA_CLIP", |_, _| Err(anyhow!("db down"))).await.unwrap_err();
        assert_eq!(kind(&err), "other", "{err:#}");
    }

    /// P27.1: the delivery says "nothing landed" only when it gave up before a
    /// rename or the name was taken; a rename that gave an error, and a failure
    /// of any other kind, is a doubt. Negative control: `nothing_landed: true`
    /// in `From<anyhow::Error>` → the last two fail.
    #[tokio::test]
    async fn only_a_delivery_given_up_before_its_rename_says_nothing_landed() {
        let (_d, watchfolder, work) = scratch().await;
        let src = source(&work, "out.mxf", b"VIDEO").await;
        let refused = WatchfolderDelivery::deliver_into(&src, &watchfolder, "1_ANNA_CLIP", |_, _| Ok(false)).await.unwrap_err();
        assert!(refused.nothing_landed && refused.error.is::<LeaseLostBeforeRename>());
        let failed = WatchfolderDelivery::deliver_into(&src, &watchfolder, "1_ANNA_CLIP", |_, _| Err(anyhow!("db down"))).await.unwrap_err();
        assert!(failed.nothing_landed, "{:#}", failed.error);

        let staging = watchfolder.join(".1_ANNA_CLIP.mxf.tmp");
        let renamed = WatchfolderDelivery::deliver_into(&src, &watchfolder, "1_ANNA_CLIP", |_, _| Ok(std::fs::remove_file(&staging).map(|()| true)?))
            .await
            .unwrap_err();
        assert!(!renamed.nothing_landed, "{:#}", renamed.error);
        assert!(!Undelivered::from(anyhow!("a failure of a new kind")).nothing_landed);
    }

    /// The copy itself failing (the source held open with no sharing, as a
    /// share that dropped mid-copy fails it): unreachable, nothing left behind.
    #[cfg(windows)]
    #[tokio::test]
    async fn a_copy_that_fails_is_unreachable_and_leaves_no_staging_file() {
        use std::os::windows::fs::OpenOptionsExt;
        let (_d, watchfolder, work) = scratch().await;
        let src = source(&work, "out.mxf", b"A_FINISHED_MXF").await;
        let _exclusive = std::fs::OpenOptions::new().read(true).write(true).share_mode(0).open(&src).unwrap();
        let err = WatchfolderDelivery::deliver(&src, &watchfolder, "7_ANNA_CLIP").await.unwrap_err();
        assert_eq!(kind(&err), "unreachable", "{err:#}");
        assert!(err.to_string().contains("Failed copying"), "{err}");
        assert!(names(&watchfolder).is_empty(), "{:?}", names(&watchfolder));
    }

    /// P17.12b: a pick that ran out of time keeps its claim only until it
    /// ends; dropping its late result releases the name for the next delivery.
    #[tokio::test]
    async fn a_claim_taken_by_a_pick_that_ran_out_of_time_is_released_when_it_ends() {
        let (_d, watchfolder, _work) = scratch().await;
        let path = watchfolder.join(".9_ANNA_CLIP.mxf.tmp");
        let p = path.clone();
        let late = on_blocking_thread(Duration::from_millis(10), move || {
            let claim = StagingClaim::try_new(p).expect("the test path is free");
            std::thread::sleep(Duration::from_millis(200));
            Some(claim)
        })
        .await;
        assert!(late.is_none(), "the pick answered within its limit");

        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        let reclaimed = loop {
            if let Some(claim) = StagingClaim::try_new(path.clone()) {
                break Some(claim);
            }
            if std::time::Instant::now() > deadline {
                break None;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        };
        assert!(reclaimed.is_some(), "the claim of a pick that ran out of time was never released");
    }

    /// P17.12b: `deliver_with` asks the share nothing on the async thread;
    /// every name lookup and the landed check go through `on_blocking_thread`.
    #[test]
    fn the_share_is_asked_only_off_the_async_threads() {
        let src = include_str!("delivery.rs");
        // Built in two parts so this test's own text is never the match.
        let start = src.find(concat!("\n    pub async fn ", "deliver_with")).expect("deliver_with");
        // The work itself is in `deliver_into`, right after it (P27.1).
        let into = src[start..].find(concat!("\n    pub(crate) async fn ", "deliver_into")).expect("deliver_into");
        let len = into + src[start + into..].find("\n    }\n").expect("the end of deliver_into");
        let body = &src[start..start + len];
        assert!(!body.contains("std::fs::"), "deliver_with calls std::fs:: inline");
        assert!(!body.contains(".exists()"), "deliver_with calls .exists() inline");
        for call in ["pick_free_name(", "next_free_after(", "rename_landed_on_share("] {
            let lines: Vec<&str> = body.lines().filter(|l| l.contains(call)).collect();
            assert_eq!(lines.len(), 1, "{call} is called once in deliver_with: {lines:?}");
            assert!(lines[0].contains("on_blocking_thread("), "{call} runs inline: {}", lines[0]);
        }
    }

    #[test]
    fn a_rename_that_errored_counts_as_delivered_only_when_the_file_is_there_whole_and_staging_is_gone() {
        assert!(rename_landed(Some(100), 100, false), "reply lost, file complete");
        assert!(!rename_landed(Some(100), 100, true), "staging still there: the rename did not happen");
        assert!(!rename_landed(Some(99), 100, false), "a different size is not our file");
        assert!(!rename_landed(None, 100, false), "nothing at the final name");
    }

    // ---- P18.3: per-journalist day folders ----

    fn dec9() -> chrono::NaiveDate {
        chrono::NaiveDate::from_ymd_opt(2026, 12, 9).unwrap()
    }

    #[test]
    fn the_delivery_folder_is_the_day_folder_only_with_the_switch_on() {
        let wf = Path::new(r"\\fileserver\Ingest\FolderTest");
        assert_eq!(delivery_dir(wf, false, "PAPADAKI", None, dec9()), wf.to_path_buf());
        assert_eq!(delivery_dir(wf, true, "PAPADAKI", None, dec9()), wf.join("PAPADAKI_2026-12-09"));
        assert_eq!(delivery_dir(wf, true, "", None, dec9()), wf.join("MCR_2026-12-09"));
        // The date given (the delivery's), at a year's end.
        let dec31 = chrono::NaiveDate::from_ymd_opt(2026, 12, 31).unwrap();
        assert_eq!(delivery_dir(wf, true, "Παπαδάκη", None, dec31), wf.join("PAPADAKI_2026-12-31"));
        // Whatever the journalist field holds, one level below the watchfolder.
        for raw in [r"..\..\Windows", "../x", "C:\\", "a.b."] {
            let dir = delivery_dir(wf, true, raw, None, dec9());
            assert_eq!(dir.parent(), Some(wf), "{raw:?} gave {dir:?}");
        }
    }

    #[tokio::test]
    async fn with_the_switch_on_the_video_lands_in_its_day_folder_and_collides_only_there() {
        let (_d, watchfolder, work) = scratch().await;
        // The same name in the root and in another day folder: not a collision here.
        std::fs::write(watchfolder.join("1_ANNA_CLIP.mxf"), b"ROOT_FILE").unwrap();
        std::fs::create_dir_all(watchfolder.join("ANNA_2026-12-08")).unwrap();
        std::fs::write(watchfolder.join("ANNA_2026-12-08").join("1_ANNA_CLIP.mxf"), b"YESTERDAY").unwrap();
        let day = delivery_dir(&watchfolder, true, "ANNA", None, dec9());
        let src = source(&work, "out.mxf", b"FIRST_VIDEO").await;

        let first = WatchfolderDelivery::deliver(&src, &day, "1_ANNA_CLIP").await.unwrap();

        assert_eq!(first.path, watchfolder.join("ANNA_2026-12-09").join("1_ANNA_CLIP.mxf"));
        assert_eq!((first.filename.as_str(), first.suffixed), ("1_ANNA_CLIP.mxf", false));
        assert_eq!(std::fs::read(&first.path).unwrap(), b"FIRST_VIDEO");
        assert_eq!(names(&day), vec!["1_ANNA_CLIP.mxf".to_string()], "a staging file was left in the day folder");
        assert_eq!(
            names(&watchfolder),
            vec!["1_ANNA_CLIP.mxf".to_string(), "ANNA_2026-12-08".to_string(), "ANNA_2026-12-09".to_string()],
            "something was left in the root"
        );

        // A second job with the same name: `_2` inside the day folder, the first untouched.
        let src2 = source(&work, "out2.mxf", b"SECOND_VIDEO").await;
        let second = WatchfolderDelivery::deliver(&src2, &day, "1_ANNA_CLIP").await.unwrap();
        assert_eq!(second.path, day.join("1_ANNA_CLIP_2.mxf"));
        assert!(second.suffixed);
        assert_eq!(std::fs::read(&first.path).unwrap(), b"FIRST_VIDEO", "the first video was overwritten");
        assert_eq!(std::fs::read(watchfolder.join("1_ANNA_CLIP.mxf")).unwrap(), b"ROOT_FILE");
        assert_eq!(std::fs::read(watchfolder.join("ANNA_2026-12-08").join("1_ANNA_CLIP.mxf")).unwrap(), b"YESTERDAY");
    }

    #[tokio::test]
    async fn with_the_switch_off_the_video_lands_in_the_root_as_before() {
        let (_d, watchfolder, work) = scratch().await;
        let src = source(&work, "out.mxf", b"VIDEO").await;
        let dir = delivery_dir(&watchfolder, false, "ANNA", None, dec9());
        let delivered = WatchfolderDelivery::deliver(&src, &dir, "2_ANNA_CLIP").await.unwrap();
        assert_eq!(delivered.path, watchfolder.join("2_ANNA_CLIP.mxf"));
        assert_eq!(names(&watchfolder), vec!["2_ANNA_CLIP.mxf".to_string()]);
    }

    /// The staging file is written in the day folder itself, so the rename
    /// stays in one folder (atomic, never across folders).
    #[tokio::test]
    async fn the_staging_file_sits_in_the_day_folder_next_to_the_final_name() {
        let (_d, watchfolder, work) = scratch().await;
        let src = source(&work, "out.mxf", b"VIDEO").await;
        let day = delivery_dir(&watchfolder, true, "ANNA", None, dec9());
        let mut seen = None;
        let delivered = WatchfolderDelivery::deliver_with(&src, &day, "3_ANNA_CLIP", |to, _| {
            let staging = to.parent().unwrap().join(".3_ANNA_CLIP.mxf.tmp");
            let root_staging = watchfolder.join(".3_ANNA_CLIP.mxf.tmp");
            seen = Some((to.parent().map(Path::to_path_buf), staging.exists(), root_staging.exists()));
            Ok(true)
        })
        .await
        .unwrap();
        let (to_dir, staged_beside, staged_in_root) = seen.expect("hook ran");
        assert_eq!(to_dir.as_deref(), Some(day.as_path()));
        assert!(staged_beside, "the staging file is not in the day folder");
        assert!(!staged_in_root, "the staging file was written in the root");
        assert_eq!(delivered.path, day.join("3_ANNA_CLIP.mxf"));
    }

    /// A day folder that cannot be created (a file has its name): the same
    /// retryable Unreachable as a missing watchfolder, and nothing in the root.
    #[tokio::test]
    async fn a_day_folder_that_cannot_be_created_is_unreachable_and_nothing_goes_to_the_root() {
        let (_d, watchfolder, work) = scratch().await;
        std::fs::write(watchfolder.join("ANNA_2026-12-09"), b"a file where the folder goes").unwrap();
        let src = source(&work, "out.mxf", b"VIDEO").await;
        let day = delivery_dir(&watchfolder, true, "ANNA", None, dec9());

        let err = WatchfolderDelivery::deliver(&src, &day, "4_ANNA_CLIP").await.unwrap_err();

        assert_eq!(kind(&err), "unreachable", "{err:#}");
        assert!(err.to_string().contains("Failed creating watchfolder"), "{err}");
        assert_eq!(names(&watchfolder), vec!["ANNA_2026-12-09".to_string()], "something went to the root");
        assert_eq!(std::fs::read(watchfolder.join("ANNA_2026-12-09")).unwrap(), b"a file where the folder goes");
    }

    #[tokio::test]
    async fn the_sweep_looks_one_level_down_into_day_folders_only() {
        let (_d, watchfolder, _work) = scratch().await;
        let day = watchfolder.join("ANNA_2026-12-09");
        std::fs::create_dir_all(day.join("deeper")).unwrap();
        let stale = old_file(&day, ".5_ANNA_CLIP.mxf.tmp", b"half a copy");
        let probe = old_file(&day, ".omni-probe-77.tmp", b"omni");
        let finished = old_file(&day, "5_ANNA_CLIP.mxf", b"on its way to Dalet");
        let note = old_file(&day, "notes.txt", b"an editor's note");
        let fresh = day.join(".6_ANNA_CLIP.mxf.tmp");
        std::fs::write(&fresh, b"a copy in progress").unwrap();
        let deep = old_file(&day.join("deeper"), ".7_ANNA_CLIP.mxf.tmp", b"two levels down");
        // A folder that is not a day folder is not ours to look into.
        std::fs::create_dir_all(watchfolder.join("Dalet-Archive")).unwrap();
        let foreign = old_file(&watchfolder.join("Dalet-Archive"), ".8_ANNA_CLIP.mxf.tmp", b"not ours");

        assert_eq!(sweep_stale_staging_as_of(&watchfolder, dec9()), 2);

        assert!(!stale.exists(), "an old staging file in a day folder was left");
        assert!(!probe.exists(), "an old probe file in a day folder was left");
        assert_eq!(std::fs::read(&finished).unwrap(), b"on its way to Dalet");
        assert_eq!(std::fs::read(&note).unwrap(), b"an editor's note");
        assert!(fresh.exists(), "a fresh staging file was removed");
        assert!(deep.exists(), "the sweep went two levels down");
        assert!(foreign.exists(), "the sweep went into a folder that is not a day folder");
        assert!(day.is_dir(), "the day folder was removed");
    }

    // ---- P21.1: one folder per mail inside the day folder ----

    /// The mail's folder in the day folder of the mail's date, only with the
    /// switch on and only for a name the mail folder rule makes.
    #[test]
    fn the_mail_folder_is_used_only_with_the_switch_on_and_a_valid_name() {
        let wf = Path::new(r"\\fileserver\Ingest\FolderTest");
        let dec10 = dec9().succ_opt().unwrap();
        // A mail of 9 December delivered on the 10th: still the 9th's folder (no midnight split).
        assert_eq!(delivery_dir(wf, true, "PAPADAKI", Some(("01_X", dec9())), dec10), wf.join("PAPADAKI_2026-12-09").join("01_X"));
        assert_eq!(delivery_dir(wf, false, "PAPADAKI", Some(("01_X", dec9())), dec10), wf.to_path_buf());
        assert_eq!(delivery_dir(wf, true, "PAPADAKI", None, dec10), wf.join("PAPADAKI_2026-12-10"));
        // A stored name that is not a mail folder's is never joined into the path.
        for bad in [r"..\x", "../x", "..", "", "C:\\", "Ingested", "1_X", "01_X\\..\\..", "PAPADAKI_2026-12-09"] {
            assert_eq!(delivery_dir(wf, true, "PAPADAKI", Some((bad, dec9())), dec10), wf.join("PAPADAKI_2026-12-10"), "{bad:?}");
        }
    }

    /// Two jobs of one mail finishing at once both make the mail's folder: both delivered.
    #[tokio::test]
    async fn two_jobs_of_one_mail_create_its_folder_at_once() {
        let (_d, watchfolder, work) = scratch().await;
        let dir = delivery_dir(&watchfolder, true, "ANNA", Some(("01_X", dec9())), dec9());
        assert!(!dir.exists());
        let a = source(&work, "a.mxf", b"VIDEO_A").await;
        let b = source(&work, "b.mxf", b"VIDEO_B").await;
        let (ra, rb) = tokio::join!(
            WatchfolderDelivery::deliver(&a, &dir, "01_ANNA_A"),
            WatchfolderDelivery::deliver(&b, &dir, "01A_ANNA_B")
        );
        let (ra, rb) = (ra.expect("first delivered"), rb.expect("second delivered"));
        assert_eq!(ra.path, watchfolder.join("ANNA_2026-12-09").join("01_X").join("01_ANNA_A.mxf"));
        assert_eq!(rb.path, dir.join("01A_ANNA_B.mxf"));
        assert_eq!(names(&dir), vec!["01A_ANNA_B.mxf".to_string(), "01_ANNA_A.mxf".to_string()]);
    }

    /// The same name in two mails' folders is no collision; twice in one is `_2` there.
    #[tokio::test]
    async fn two_mails_never_collide_and_a_collision_is_numbered_inside_the_mail_folder() {
        let (_d, watchfolder, work) = scratch().await;
        let one = delivery_dir(&watchfolder, true, "ANNA", Some(("01_X", dec9())), dec9());
        let two = delivery_dir(&watchfolder, true, "ANNA", Some(("02_X", dec9())), dec9());
        let src = source(&work, "out.mxf", b"VIDEO").await;
        let a = WatchfolderDelivery::deliver(&src, &one, "01_ANNA_CLIP").await.unwrap();
        let b = WatchfolderDelivery::deliver(&src, &two, "01_ANNA_CLIP").await.unwrap();
        assert_eq!((a.path, a.suffixed), (one.join("01_ANNA_CLIP.mxf"), false));
        assert_eq!((b.path, b.suffixed), (two.join("01_ANNA_CLIP.mxf"), false));
        let src2 = source(&work, "out2.mxf", b"SECOND").await;
        let c = WatchfolderDelivery::deliver(&src2, &one, "01_ANNA_CLIP").await.unwrap();
        assert_eq!((c.path, c.suffixed), (one.join("01_ANNA_CLIP_2.mxf"), true));
        assert_eq!(std::fs::read(one.join("01_ANNA_CLIP.mxf")).unwrap(), b"VIDEO", "the first video was overwritten");
        assert_eq!(names(&watchfolder.join("ANNA_2026-12-09")), vec!["01_X".to_string(), "02_X".to_string()]);
    }

    #[tokio::test]
    async fn the_sweep_looks_into_mail_folders_one_level_and_no_deeper() {
        let (_d, watchfolder, _work) = scratch().await;
        let day = watchfolder.join("ANNA_2026-12-09");
        let mail = day.join("01_X");
        for sub in [mail.join("sub"), mail.join("Ingested"), day.join("notamail"), watchfolder.join("01_X")] {
            std::fs::create_dir_all(sub).unwrap();
        }
        let stale = old_file(&mail, ".1_ANNA_CLIP.mxf.tmp", b"half a copy");
        let probe = old_file(&mail, ".omni-probe-78.tmp", b"omni");
        let finished = old_file(&mail, "01_ANNA_CLIP.mxf", b"on its way to Dalet");
        let fresh = mail.join(".2_ANNA_CLIP.mxf.tmp");
        std::fs::write(&fresh, b"a copy in progress").unwrap();
        let deep = old_file(&mail.join("sub"), ".3_ANNA_CLIP.mxf.tmp", b"three levels down");
        let ingested = old_file(&mail.join("Ingested"), ".4_ANNA_CLIP.mxf.tmp", b"beside an ingested file");
        let not_mail = old_file(&day.join("notamail"), ".5_ANNA_CLIP.mxf.tmp", b"not a mail folder");
        let at_root = old_file(&watchfolder.join("01_X"), ".6_ANNA_CLIP.mxf.tmp", b"a mail folder outside a day folder");

        assert_eq!(sweep_stale_staging_as_of(&watchfolder, dec9()), 2);

        assert!(!stale.exists(), "an old staging file in a mail folder was left");
        assert!(!probe.exists(), "an old probe file in a mail folder was left");
        assert_eq!(std::fs::read(&finished).unwrap(), b"on its way to Dalet");
        assert!(fresh.exists(), "a fresh staging file was removed");
        for kept in [&deep, &ingested, &not_mail, &at_root] {
            assert!(kept.exists(), "the sweep went where it must not: {kept:?}");
        }
        assert!(mail.is_dir() && mail.join("Ingested").is_dir(), "a folder was removed");
    }

    /// P18.3b: only day folders dated in the last 14 days are looked into, so
    /// the sweep does not grow with every folder ever made.
    #[tokio::test]
    async fn the_sweep_looks_only_into_day_folders_of_the_last_14_days() {
        let (_d, watchfolder, _work) = scratch().await;
        let today = dec9();
        let stale_in = |days_ago: i64| {
            let name = day_folder_name("ANNA", today - chrono::Duration::days(days_ago));
            let dir = watchfolder.join(name);
            std::fs::create_dir_all(&dir).unwrap();
            old_file(&dir, ".1_ANNA_CLIP.mxf.tmp", b"half a copy")
        };
        let three = stale_in(3);
        let fourteen = stale_in(14);
        let fifteen = stale_in(15);
        let twenty = stale_in(20);
        let root = old_file(&watchfolder, ".2_ANNA_CLIP.mxf.tmp", b"root leftover");

        assert_eq!(sweep_stale_staging_as_of(&watchfolder, today), 3);

        assert!(!three.exists(), "a leftover in a 3-day-old folder was left");
        assert!(!fourteen.exists(), "a leftover in a 14-day-old folder was left");
        assert!(!root.exists(), "the root is always swept");
        assert!(fifteen.exists(), "a 15-day-old folder was looked into");
        assert!(twenty.exists(), "a 20-day-old folder was looked into");

        // The public sweep counts from today's local date.
        let now = watchfolder.join(day_folder_name("ANNA", chrono::Local::now().date_naive()));
        std::fs::create_dir_all(&now).unwrap();
        let todays = old_file(&now, ".3_ANNA_CLIP.mxf.tmp", b"today's leftover");
        assert_eq!(sweep_stale_staging(&watchfolder), 1);
        assert!(!todays.exists());
        assert!(fifteen.exists() && twenty.exists());
    }

    // ---- P18.28: «Έγινε ingest» moves files into `Ingested\` ----

    /// The sweep never enters `Ingested\`, in a day folder or at the top
    /// level: old staging-named files and finished files there are left.
    /// Negative control: walk into a top-level `Ingested` as into a day folder.
    #[tokio::test]
    async fn the_sweep_never_enters_ingested() {
        let (_d, watchfolder, _work) = scratch().await;
        let today = chrono::Local::now().date_naive();
        let day_ingested = watchfolder.join(day_folder_name("ANNA", today)).join(INGESTED_DIR);
        let top_ingested = watchfolder.join(INGESTED_DIR);
        let mut kept = Vec::new();
        for dir in [&day_ingested, &top_ingested] {
            std::fs::create_dir_all(dir).unwrap();
            kept.push(old_file(dir, ".1_ANNA_CLIP.mxf.tmp", b"looks like a leftover"));
            kept.push(old_file(dir, ".omni-probe-12.tmp", b"looks like a probe"));
            kept.push(old_file(dir, "1_ANNA_CLIP.mxf", b"taken into Dalet"));
        }
        // Control: the same leftover beside them is swept, so the sweep did run.
        let beside = old_file(&watchfolder.join(day_folder_name("ANNA", today)), ".2_ANNA_CLIP.mxf.tmp", b"x");

        assert_eq!(sweep_stale_staging(&watchfolder), 1);

        assert!(!beside.exists(), "the sweep did not run in the day folder");
        for p in &kept {
            assert!(p.exists(), "the sweep removed {p:?} inside Ingested");
        }
        assert!(day_ingested.is_dir() && top_ingested.is_dir());
    }

    /// Decision 2: a name already in `Ingested\` is taken for a new delivery
    /// into that folder, at the pick and after a clash at the rename.
    /// Negative control: drop the `Ingested` check in `pick_free_name`.
    #[tokio::test]
    async fn a_name_in_ingested_is_taken_for_a_new_delivery() {
        let (_d, watchfolder, work) = scratch().await;
        let day = delivery_dir(&watchfolder, true, "ANNA", None, dec9());
        std::fs::create_dir_all(day.join(INGESTED_DIR)).unwrap();
        std::fs::write(day.join(INGESTED_DIR).join("1_ANNA_CLIP.mxf"), b"ALREADY_IN_DALET").unwrap();
        let src = source(&work, "out.mxf", b"A_SECOND_VIDEO").await;

        let delivered = WatchfolderDelivery::deliver(&src, &day, "1_ANNA_CLIP").await.unwrap();

        assert_eq!(delivered.filename, "1_ANNA_CLIP_2.mxf", "a name in Ingested was used again");
        assert!(delivered.suffixed);
        assert_eq!(std::fs::read(day.join(INGESTED_DIR).join("1_ANNA_CLIP.mxf")).unwrap(), b"ALREADY_IN_DALET");
        assert_eq!(names(&day), vec!["1_ANNA_CLIP_2.mxf".to_string(), INGESTED_DIR.to_string()]);

        // The clash at the rename (top level): `2_ANNA_CLIP.mxf` appears during
        // the copy, and `_2` is in Ingested, so the next name is `_3`.
        std::fs::create_dir_all(watchfolder.join(INGESTED_DIR)).unwrap();
        std::fs::write(watchfolder.join(INGESTED_DIR).join("2_ANNA_CLIP_2.mxf"), b"IN_DALET").unwrap();
        let wf = watchfolder.clone();
        let mut first = true;
        let next = WatchfolderDelivery::deliver_with(&src, &watchfolder, "2_ANNA_CLIP", move |to, _| {
            if first {
                first = false;
                assert!(to.ends_with("2_ANNA_CLIP.mxf"), "{to:?}");
                std::fs::write(wf.join("2_ANNA_CLIP.mxf"), b"SOMEONE_ELSE").unwrap();
            }
            Ok(true)
        })
        .await
        .unwrap();
        assert_eq!(next.filename, "2_ANNA_CLIP_3.mxf", "the name after a clash ignored Ingested");
        assert_eq!(std::fs::read(watchfolder.join(INGESTED_DIR).join("2_ANNA_CLIP_2.mxf")).unwrap(), b"IN_DALET");
    }

    /// Pin: a delivery into a folder with no `Ingested\` is what it was before
    /// P18.28: the same name, the same bytes, and no `Ingested` folder made.
    #[tokio::test]
    async fn a_delivery_with_nothing_in_ingested_is_as_before() {
        let (_d, watchfolder, work) = scratch().await;
        let src = source(&work, "out.mxf", b"PINNED_BYTES").await;
        for (dir, slug) in [(watchfolder.clone(), "1_ANNA_CLIP"), (delivery_dir(&watchfolder, true, "ANNA", None, dec9()), "2_ANNA_CLIP")] {
            let first = WatchfolderDelivery::deliver(&src, &dir, slug).await.unwrap();
            let second = WatchfolderDelivery::deliver(&src, &dir, slug).await.unwrap();
            assert_eq!((first.filename.clone(), first.suffixed), (format!("{slug}.mxf"), false));
            assert_eq!((second.filename.clone(), second.suffixed), (format!("{slug}_2.mxf"), true));
            assert_eq!(std::fs::read(&first.path).unwrap(), b"PINNED_BYTES");
            assert_eq!(std::fs::read(&second.path).unwrap(), b"PINNED_BYTES");
            assert!(!dir.join(INGESTED_DIR).exists(), "a delivery made an Ingested folder");
        }
    }
}
