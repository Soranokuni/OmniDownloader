//! MCR's «Έγινε ingest» (P18.28): MCR dragged a delivered video into Dalet by
//! hand, and the file is moved into the sub-folder `Ingested` of the folder
//! it was delivered to (a mail's folder in a journalist's day folder (P21.1),
//! a day folder, or the watchfolder's top level). An operator who opens the
//! folder sees only what still waits.
//!
//! "Never delete or overwrite a file in the watchfolder": the move is only
//! [`rename_no_replace`] (same volume, never replaces; a clash takes the next
//! `_N`), never a copy, a delete or a plain rename. Only the job's own
//! recorded file moves, and only when it lies in the current watchfolder, one
//! day folder of it or one mail folder of such a day folder. The order is:
//! the intent (`ingest_to`) is written, the file is renamed, then the job is
//! marked in one transaction. A crash
//! between the rename and the mark leaves the intent, and the next press
//! finishes it from what the folder shows; nothing is moved twice.

use std::collections::HashSet;
use std::io;
use std::path::{Component, Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use anyhow::Result;
use chrono::{DateTime, Utc};
use omni_core::fsutil::{is_link, rename_no_replace};
use omni_core::repository::Repository;
use tracing::{info, warn};

use crate::pipeline::{in_watchfolder, same_folder};

/// The sub-folder a taken file moves into, beside it.
pub const INGESTED_DIR: &str = "Ingested";

/// How long a press waits for the share before it answers `Pending`; the
/// move then finishes by itself.
pub const INGEST_TIMEOUT: Duration = Duration::from_secs(30);

/// What «Έγινε ingest» did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IngestOutcome {
    /// The file is now under `Ingested\`; `suffixed` when its name was taken there.
    Moved { from: PathBuf, to: PathBuf, suffixed: bool },
    /// The file was not in its folder any more: marked, nothing touched.
    MarkedMissing { path: PathBuf },
    AlreadyIngested,
    /// Not delivered by the system: not COMPLETED, or no file recorded.
    NoFile,
    /// The recorded path is not in the current watchfolder or a day folder of
    /// it, has `..`, is a staging name, or has a link on the way.
    OutsideRoot,
    /// Another press or undo for this job is running.
    Busy,
    /// The rename was refused: the file is open (sharing violation) or access denied.
    InUse(String),
    /// The share does not answer or a folder cannot be read.
    Unreachable(String),
    /// The `Ingested` sub-folder of `folder` cannot be used: it is a file or a
    /// link, or 999 names like this one are in it. A person must look at it.
    FolderUnusable { folder: PathBuf },
    /// No answer within the limit; the move finishes by itself.
    Pending,
    /// The work stopped with a panic; nothing is known to be done.
    Failed(String),
}

/// Why «Αναίρεση» took the mark back with the file left where it is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LeftWhy {
    /// Nothing was moved by the press (the file was not in its folder).
    NothingMoved,
    /// The file is in neither place.
    Gone,
}

/// Why «Αναίρεση» refused: the file stays in `Ingested\` and so does the mark.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeptWhy {
    /// A file has the old name in the old folder again.
    NameTaken,
    /// The paths are no longer in the current watchfolder (its setting changed).
    Outside,
}

/// What «Αναίρεση» of «Έγινε ingest» did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UningestOutcome {
    MovedBack { to: PathBuf },
    /// The mark went; the file stays at `at` (it was never moved, or is gone).
    ClearedLeftInPlace { at: PathBuf, why: LeftWhy },
    /// Refused: the file stays at `at` in `Ingested\`, and the job stays
    /// marked, so the row and the folder agree.
    Kept { at: PathBuf, why: KeptWhy },
    /// The file went back to `to`, but the job changed meanwhile («Νέα λήψη»
    /// took the mark); the audit says so.
    MovedBackJobChanged { to: PathBuf },
    NotIngested,
    Busy,
    InUse(String),
    Unreachable(String),
    Pending,
    /// The work stopped with a panic; nothing is known to be done.
    Failed(String),
}

/// Where a test may pause or fail a press (`mark_ingested_with`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Step {
    /// The intent is written; the rename comes next.
    BeforeRename,
    /// The file is renamed; the job is marked next.
    AfterRename,
}

/// A job of one database: the daemon has one, a test process has many.
type ClaimKey = (Option<PathBuf>, i64);

/// Jobs a press or an undo of this process is working on.
fn in_work() -> &'static Mutex<HashSet<ClaimKey>> {
    static JOBS: OnceLock<Mutex<HashSet<ClaimKey>>> = OnceLock::new();
    JOBS.get_or_init(|| Mutex::new(HashSet::new()))
}

/// One job held in [`in_work`]; released on drop, so it lasts exactly as long
/// as the blocking work that holds it, even after the caller stopped waiting.
pub(crate) struct IngestClaim(ClaimKey);

impl IngestClaim {
    pub(crate) fn try_new(repo: &Repository, job_id: i64) -> Option<Self> {
        let key = (repo.data_dir(), job_id);
        let mut set = in_work().lock().unwrap_or_else(|e| e.into_inner());
        // Lazily: a claim made and dropped here would re-lock the set and release another's.
        set.insert(key.clone()).then(|| Self(key))
    }
}

impl Drop for IngestClaim {
    fn drop(&mut self) {
        in_work().lock().unwrap_or_else(|e| e.into_inner()).remove(&self.0);
    }
}

/// Whether a press, a copy or an undo of this process is working on the job now.
pub fn in_work_now(repo: &Repository, job_id: i64) -> bool {
    in_work().lock().unwrap_or_else(|e| e.into_inner()).contains(&(repo.data_dir(), job_id))
}

/// How `run_blocking` ended within its limit.
enum Ran<T> {
    Done(T),
    /// Still working; it finishes by itself and then calls its `late`.
    Pending,
    /// It panicked.
    Panicked(String),
}

/// `work` on a blocking thread, waited for at most `limit`. Past the limit
/// the work goes on and `late` gets its outcome when it ends, so the caller
/// can refresh what it shows. A panic is its own answer, never "pending"
/// (unlike `selftest::on_blocking_thread`, which folds both into `None`).
async fn run_blocking<T, W, L>(job_id: i64, limit: Duration, work: W, late: L) -> Result<Ran<T>>
where
    T: Send + 'static,
    W: FnOnce() -> Result<T> + Send + 'static,
    L: FnOnce(&T) + Send + 'static,
{
    let mut handle = tokio::task::spawn_blocking(work);
    match tokio::time::timeout(limit, &mut handle).await {
        Ok(Ok(outcome)) => outcome.map(Ran::Done),
        Ok(Err(join)) => {
            warn!("Job #{job_id}: «Έγινε ingest» stopped with a panic: {join}");
            Ok(Ran::Panicked(join.to_string()))
        }
        Err(_) => {
            tokio::spawn(async move {
                match handle.await {
                    Ok(Ok(outcome)) => late(&outcome),
                    Ok(Err(e)) => warn!("Job #{job_id}: «Έγινε ingest» failed after its answer: {e:#}"),
                    Err(join) => warn!("Job #{job_id}: «Έγινε ingest» stopped with a panic after its answer: {join}"),
                }
            });
            Ok(Ran::Pending)
        }
    }
}

/// Mark job `job_id` ingested by `actor` and move its delivered file into
/// `Ingested\` beside it. `watchfolder`: the one configured now. `late` gets
/// the outcome of a move that answered [`IngestOutcome::Pending`].
pub async fn mark_ingested<L>(repo: &Repository, job_id: i64, actor: &str, watchfolder: &Path, late: L) -> Result<IngestOutcome>
where
    L: FnOnce(&IngestOutcome) + Send + 'static,
{
    mark_ingested_with(repo, job_id, actor, watchfolder, INGEST_TIMEOUT, |_, _| Ok(()), late).await
}

/// [`mark_ingested`] with the time limit and a hook at each [`Step`] (tests).
/// An `Err` at `BeforeRename` abandons the move (the intent goes); one at
/// `AfterRename` stops as a crash would, leaving the intent.
pub(crate) async fn mark_ingested_with<F, L>(
    repo: &Repository,
    job_id: i64,
    actor: &str,
    watchfolder: &Path,
    limit: Duration,
    hook: F,
    late: L,
) -> Result<IngestOutcome>
where
    F: FnMut(Step, &Path) -> Result<()> + Send + 'static,
    L: FnOnce(&IngestOutcome) + Send + 'static,
{
    let Some(claim) = IngestClaim::try_new(repo, job_id) else {
        return Ok(IngestOutcome::Busy);
    };
    let (repo, actor, watchfolder) = (repo.clone(), actor.to_string(), watchfolder.to_path_buf());
    let work = move || {
        let _claim = claim;
        mark_blocking(&repo, job_id, &actor, &watchfolder, hook)
    };
    Ok(match run_blocking(job_id, limit, work, late).await? {
        Ran::Done(outcome) => outcome,
        Ran::Pending => IngestOutcome::Pending,
        Ran::Panicked(why) => IngestOutcome::Failed(why),
    })
}

/// «Αναίρεση»: the file goes back to the name it had, if it is still under
/// `Ingested\` and that name is free. When it cannot go back (the name is
/// taken, the watchfolder changed) the answer is a refusal and the mark
/// stays. Never overwrites, never removes a folder. `late` as for
/// [`mark_ingested`].
pub async fn unmark_ingested<L>(repo: &Repository, job_id: i64, actor: &str, watchfolder: &Path, late: L) -> Result<UningestOutcome>
where
    L: FnOnce(&UningestOutcome) + Send + 'static,
{
    unmark_ingested_with(repo, job_id, actor, watchfolder, INGEST_TIMEOUT, |_, _| Ok(()), late).await
}

/// [`unmark_ingested`] with the time limit and a hook before the rename back (tests).
pub(crate) async fn unmark_ingested_with<F, L>(
    repo: &Repository,
    job_id: i64,
    actor: &str,
    watchfolder: &Path,
    limit: Duration,
    hook: F,
    late: L,
) -> Result<UningestOutcome>
where
    F: FnMut(Step, &Path) -> Result<()> + Send + 'static,
    L: FnOnce(&UningestOutcome) + Send + 'static,
{
    let Some(claim) = IngestClaim::try_new(repo, job_id) else {
        return Ok(UningestOutcome::Busy);
    };
    let (repo, actor, watchfolder) = (repo.clone(), actor.to_string(), watchfolder.to_path_buf());
    let work = move || {
        let _claim = claim;
        unmark_blocking(&repo, job_id, &actor, &watchfolder, hook)
    };
    Ok(match run_blocking(job_id, limit, work, late).await? {
        Ran::Done(outcome) => outcome,
        Ran::Pending => UningestOutcome::Pending,
        Ran::Panicked(why) => UningestOutcome::Failed(why),
    })
}

/// What the folder shows at a path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Seen {
    File,
    Missing,
    /// Something that is not a file (a folder) has the name.
    Other,
}

/// [`Seen`] for `path`; `Err` when the folder could not be asked (share down).
pub(crate) fn look(path: &Path) -> std::result::Result<Seen, String> {
    match std::fs::metadata(path) {
        Ok(m) if m.is_file() => Ok(Seen::File),
        Ok(_) => Ok(Seen::Other),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Seen::Missing),
        Err(e) => Err(e.to_string()),
    }
}

/// Whether `path` is a readable real folder.
pub(crate) fn is_folder(path: &Path) -> bool {
    std::fs::metadata(path).is_ok_and(|m| m.is_dir())
}

/// Nothing exists at `path` (not even a broken link); `Err` when the folder could not be asked.
fn free(path: &Path) -> std::result::Result<bool, String> {
    match std::fs::symlink_metadata(path) {
        Ok(_) => Ok(false),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(true),
        Err(e) => Err(e.to_string()),
    }
}

/// `name`, then `stem_2.ext` … : the numbering of a delivery's `_N`.
fn numbered(name: &str, n: u32) -> String {
    if n == 1 {
        return name.to_string();
    }
    match name.rsplit_once('.') {
        Some((stem, ext)) if !stem.is_empty() => format!("{stem}_{n}.{ext}"),
        _ => format!("{name}_{n}"),
    }
}

pub(crate) fn file_name(path: &Path) -> String {
    path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()
}

/// Where a path lies, which says by which time its owner is weighed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Place {
    /// The watchfolder or a day folder: the time the file was delivered.
    Delivered,
    /// `Ingested\`: the time the job was marked; only a job still marked counts.
    Ingested,
}

/// Whether a job newer than job `id` records `path` as its file (P18.28b).
/// Delivery never overwrites and a move into `Ingested\` never replaces, so a
/// name is reused only after the earlier file is gone: the file at a path is
/// the newest job's. `mine`: job `id`'s time for `place`. Newer: a later
/// time, or on a tie the higher id. A time missing or unreadable on either
/// side: for `Delivered`, the higher id (old rows have no delivery time, and
/// a reused name must not stop the newest job); for `Ingested`, the other job
/// counts as newer (a marked row always has its time; none means damage, so
/// nothing is moved or adopted).
pub(crate) fn newer_job_owns(repo: &Repository, id: i64, mine: Option<DateTime<Utc>>, path: &Path, place: Place) -> Result<bool> {
    let others = repo.other_jobs_files_named(id, &file_name(path), place == Place::Ingested)?;
    Ok(others.iter().filter(|o| same_folder(Path::new(&o.file_path), path)).any(|o| {
        let theirs = match place {
            Place::Delivered => o.delivered_at,
            Place::Ingested => o.ingested_at,
        };
        match (mine, theirs) {
            (Some(m), Some(t)) => t > m || (t == m && o.id > id),
            // Accepted: a job between `set_delivered_file` and `finish` has a
            // path and no time yet; a stale higher-id job with the same name,
            // pressed in those milliseconds, could move that job's file.
            _ if place == Place::Delivered => o.id > id,
            _ => true,
        }
    }))
}

/// A delivered file the press may move: a plain, absolute-or-not path with
/// no `..` or `.`, not a staging or probe name, in the watchfolder itself, one
/// day folder of it or one mail folder of such a day folder (P21.1), with no
/// link on the way (the file, its folder, and the day folder above a mail
/// folder). Asks the share (links).
pub(crate) fn movable(path: &Path, watchfolder: &Path) -> bool {
    if path.components().any(|c| matches!(c, Component::ParentDir | Component::CurDir)) {
        return false;
    }
    let name = file_name(path);
    if name.is_empty() || name.starts_with('.') || name.to_ascii_lowercase().ends_with(".tmp") {
        return false;
    }
    let Some(parent) = path.parent() else {
        return false;
    };
    // Above a mail folder is its day folder, below the watchfolder: not a link either.
    let day_above = parent.parent().filter(|day| !same_folder(parent, watchfolder) && !same_folder(day, watchfolder));
    in_watchfolder(parent, watchfolder) && !is_link(parent) && !day_above.is_some_and(is_link) && !is_link(path)
}

/// An error kind a rename gives when the file is open or the account may not move it.
fn in_use(e: &io::Error) -> bool {
    matches!(e.raw_os_error(), Some(32) | Some(5)) || e.kind() == io::ErrorKind::PermissionDenied
}

/// Whether the move of `old` to its recorded intent `to` happened before a
/// crash cut it, from what the folders show; `None` when one does not answer.
/// Blocking file I/O.
pub(crate) fn cut_move_happened(repo: &Repository, id: i64, old: &Path, to: &Path) -> Result<Option<bool>> {
    let ours = to.parent().is_some_and(|p| old.parent().is_some_and(|dir| same_folder(p, &dir.join(INGESTED_DIR))))
        && !to.components().any(|c| matches!(c, Component::ParentDir | Component::CurDir));
    let old_seen = look(old).ok();
    let to_seen = if ours { look(to).ok() } else { Some(Seen::Missing) };
    Ok(match (old_seen, to_seen) {
        // Only when no newer job records the file there: a name the press
        // never took may hold another job's file (P18.28b). This job is
        // not marked, so it has no ingest time: any marked job counts.
        (Some(Seen::Missing), Some(Seen::File)) if !newer_job_owns(repo, id, None, to, Place::Ingested)? => Some(true),
        (None, _) | (_, None) => None,
        _ => Some(false),
    })
}

pub(crate) fn mark_blocking<F>(repo: &Repository, id: i64, actor: &str, watchfolder: &Path, mut hook: F) -> Result<IngestOutcome>
where
    F: FnMut(Step, &Path) -> Result<()>,
{
    let Some(row) = repo.ingest_candidate(id)? else {
        return Ok(IngestOutcome::NoFile);
    };
    if row.ingested {
        return Ok(IngestOutcome::AlreadyIngested);
    }
    let file = row.file_path.clone().filter(|p| !p.trim().is_empty());
    let Some(file) = file.filter(|_| row.status == "COMPLETED" && row.delivered && !row.delivery_wait) else {
        return Ok(IngestOutcome::NoFile);
    };
    let old = PathBuf::from(&file);
    if !movable(&old, watchfolder) {
        return Ok(IngestOutcome::OutsideRoot);
    }
    let Some(parent) = old.parent().map(Path::to_path_buf) else {
        return Ok(IngestOutcome::OutsideRoot);
    };
    let dest_dir = parent.join(INGESTED_DIR);
    let name = file_name(&old);

    // A move a crash cut short after its rename: finished from what the folder shows.
    if let Some(intent) = row.ingest_to.as_deref() {
        let to = PathBuf::from(intent);
        match cut_move_happened(repo, id, &old, &to)? {
            Some(true) => {
                let suffixed = file_name(&to) != name;
                return finish_moved(repo, id, actor, &old, &to, suffixed);
            }
            None => {
                return Ok(IngestOutcome::Unreachable("the delivery folder does not answer".into()));
            }
            Some(false) => {
                // Not moved after all (or not ours): the intent goes; the press goes on.
                repo.clear_ingest_intent(id, intent)?;
            }
        }
    }

    let seen = match look(&old) {
        // A newer job's file took the name after this job's file was gone
        // (P18.28b): this job's file is missing; the other one is never moved.
        Ok(Seen::File) if newer_job_owns(repo, id, row.delivered_at, &old, Place::Delivered)? => Ok(Seen::Missing),
        seen => seen,
    };
    match seen {
        Ok(Seen::File) => {}
        Ok(Seen::Missing) if is_folder(&parent) => {
            // Moved or deleted by hand: marked, nothing touched.
            let event = format!("{name} was not in its folder any more; marked as ingested, nothing moved");
            if repo.finish_ingest(id, actor, &file, None, &event)? {
                info!("Job #{id}: ingest done by {actor}; {name} was not in its folder, nothing moved");
                return Ok(IngestOutcome::MarkedMissing { path: old });
            }
            return reread(repo, id);
        }
        Ok(Seen::Other) => return Ok(IngestOutcome::Unreachable(format!("{name} is not a file"))),
        Ok(Seen::Missing) => return Ok(IngestOutcome::Unreachable("the delivery folder cannot be read".into())),
        Err(e) => return Ok(IngestOutcome::Unreachable(e)),
    }

    match std::fs::create_dir(&dest_dir) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
        Err(e) => return Ok(IngestOutcome::Unreachable(format!("{INGESTED_DIR} could not be created: {e}"))),
    }
    let real_dir = std::fs::symlink_metadata(&dest_dir).is_ok_and(|m| m.is_dir()) && !is_link(&dest_dir);
    if !real_dir {
        warn!("Job #{id}: {INGESTED_DIR} in its folder is a file or a link; nothing moved");
        return Ok(IngestOutcome::FolderUnusable { folder: parent });
    }

    let mut n = 1u32;
    let to = loop {
        if n > 999 {
            warn!("Job #{id}: 999 files named like {name} are in {INGESTED_DIR} already; nothing moved");
            return Ok(IngestOutcome::FolderUnusable { folder: parent });
        }
        let to = dest_dir.join(numbered(&name, n));
        match free(&to) {
            Ok(true) => {}
            Ok(false) => {
                n += 1;
                continue;
            }
            Err(e) => return Ok(IngestOutcome::Unreachable(e)),
        }
        let to_str = to.to_string_lossy().into_owned();
        if !repo.set_ingest_intent(id, &file, &to_str)? {
            return reread(repo, id);
        }
        if let Err(e) = hook(Step::BeforeRename, &to) {
            repo.clear_ingest_intent(id, &to_str)?;
            return Err(e);
        }
        match rename_no_replace(&old, &to) {
            Ok(()) => break to,
            // Taken since the look: the next name; the intent follows it.
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => n += 1,
            Err(e) if in_use(&e) => {
                repo.clear_ingest_intent(id, &to_str)?;
                return Ok(IngestOutcome::InUse(e.to_string()));
            }
            Err(e) => {
                repo.clear_ingest_intent(id, &to_str)?;
                return Ok(IngestOutcome::Unreachable(e.to_string()));
            }
        }
    };
    hook(Step::AfterRename, &to)?;
    finish_moved(repo, id, actor, &old, &to, n > 1)
}

/// The row write after the rename (or after a crash found it done).
fn finish_moved(repo: &Repository, id: i64, actor: &str, old: &Path, to: &Path, suffixed: bool) -> Result<IngestOutcome> {
    let (name, to_name) = (file_name(old), file_name(to));
    let event = format!("{name} moved to {INGESTED_DIR}\\{to_name}");
    let (old_s, to_s) = (old.to_string_lossy().into_owned(), to.to_string_lossy().into_owned());
    if repo.finish_ingest(id, actor, &old_s, Some(&to_s), &event)? {
        info!("Job #{id}: ingest done by {actor}; {name} moved to {INGESTED_DIR}\\{to_name}");
        return Ok(IngestOutcome::Moved { from: old.to_path_buf(), to: to.to_path_buf(), suffixed });
    }
    // The job changed while the file moved (downloaded again): the file stays
    // in `Ingested\`, which is what MCR asked for, and the audit says so.
    warn!("Job #{id}: {name} was moved to {INGESTED_DIR} but the job changed meanwhile; it was not marked");
    let _ = repo.log_audit(
        "WARN",
        "QUEUE",
        &format!("Ingest of Job #{id} by {actor}: {old_s} moved to {to_s}, but the job changed meanwhile and was not marked"),
    );    reread(repo, id)
}

/// What a press that found the job changed under it answers.
fn reread(repo: &Repository, id: i64) -> Result<IngestOutcome> {
    Ok(match repo.ingest_candidate(id)? {
        Some(row) if row.ingested => IngestOutcome::AlreadyIngested,
        _ => IngestOutcome::NoFile,
    })
}

fn unmark_blocking<F>(repo: &Repository, id: i64, actor: &str, watchfolder: &Path, mut hook: F) -> Result<UningestOutcome>
where
    F: FnMut(Step, &Path) -> Result<()>,
{
    let Some(row) = repo.ingest_candidate(id)? else {
        return Ok(UningestOutcome::NotIngested);
    };
    if !row.ingested {
        return Ok(UningestOutcome::NotIngested);
    }
    let Some(cur) = row.file_path.clone().filter(|p| !p.trim().is_empty()) else {
        return Ok(UningestOutcome::NotIngested);
    };
    let at = PathBuf::from(&cur);
    // The mark goes; the file stays at `at`.
    let leave = |why: LeftWhy, event: String| -> Result<UningestOutcome> {
        if !repo.clear_ingest(id, actor, &cur, None, &event)? {
            return Ok(UningestOutcome::NotIngested);
        }
        info!("Job #{id}: ingest undone by {actor}; the file stays where it is");
        Ok(UningestOutcome::ClearedLeftInPlace { at: at.clone(), why })
    };
    // Refused: the file stays in `Ingested\` and the job stays marked.
    let keep = |why: KeptWhy| -> Result<UningestOutcome> {
        info!("Job #{id}: ingest not undone by {actor} ({why:?}); the file stays in {INGESTED_DIR}");
        Ok(UningestOutcome::Kept { at: at.clone(), why })
    };
    // The mark goes; the file is at `back` again. `renamed`: this undo moved it.
    let moved_back = |back: &str, renamed: bool, event: String| -> Result<UningestOutcome> {
        if repo.clear_ingest(id, actor, &cur, Some(back), &event)? {
            info!("Job #{id}: ingest undone by {actor}; the file is back in its folder");
            return Ok(UningestOutcome::MovedBack { to: PathBuf::from(back) });
        }
        if !renamed {
            return Ok(UningestOutcome::NotIngested);
        }
        // The job changed while the file moved back («Νέα λήψη» took the mark):
        // the file is back where it was delivered, and the audit says so.
        warn!("Job #{id}: the file was moved back out of {INGESTED_DIR} but the job changed meanwhile");
        let _ = repo.log_audit(
            "WARN",
            "QUEUE",
            &format!("Ingest undo of Job #{id} by {actor}: {cur} moved back to {back}, but the job changed meanwhile"),
        );        Ok(UningestOutcome::MovedBackJobChanged { to: PathBuf::from(back) })
    };
    let name = file_name(&at);
    let Some(from) = row.ingest_from.clone() else {
        return leave(LeftWhy::NothingMoved, format!("mark taken back; {name} was not moved"));
    };
    let back = PathBuf::from(&from);
    // Both ends checked as the press checked them: `back` a delivered file of
    // the current watchfolder, `at` in `Ingested\` beside it.
    let paired = movable(&back, watchfolder)
        && at.parent().is_some_and(|p| back.parent().is_some_and(|bp| same_folder(p, &bp.join(INGESTED_DIR))))
        && !at.components().any(|c| matches!(c, Component::ParentDir | Component::CurDir))
        && at.parent().is_some_and(|p| !is_link(p));
    if !paired {
        return keep(KeptWhy::Outside);
    }
    let back_name = file_name(&back);
    let (cur_seen, back_seen) = match (look(&at), look(&back)) {
        (Ok(c), Ok(b)) => (c, b),
        (Err(e), _) | (_, Err(e)) => return Ok(UningestOutcome::Unreachable(e)),
    };
    match (cur_seen, back_seen) {
        // The file in `Ingested\` is a newer job's that took the same name
        // there after this job's file left it by hand: never moved back as
        // this one's; this job's file is in neither place (P18.28b).
        (Seen::File, Seen::Missing) if newer_job_owns(repo, id, row.ingested_at, &at, Place::Ingested)? => leave(
            LeftWhy::Gone,
            format!("mark taken back; {name} is in neither folder; {name} in {INGESTED_DIR} is another job's file"),
        ),
        (Seen::File, Seen::Missing) => {
            hook(Step::BeforeRename, &back)?;
            match rename_no_replace(&at, &back) {
                Ok(()) => moved_back(&from, true, format!("{name} moved back as {back_name}")),
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => keep(KeptWhy::NameTaken),
                Err(e) if in_use(&e) => Ok(UningestOutcome::InUse(e.to_string())),
                Err(e) => Ok(UningestOutcome::Unreachable(e.to_string())),
            }
        }
        // A newer job's file took the old name after this job's file left
        // `Ingested\` by hand: this job's file is in neither place, and the
        // other job's file is never taken as this one's (P18.28b).
        (Seen::Missing, Seen::File) if newer_job_owns(repo, id, row.delivered_at, &back, Place::Delivered)? => {
            let folder = at.parent().map(Path::to_path_buf).unwrap_or_default();
            if !is_folder(&folder) {
                return Ok(UningestOutcome::Unreachable(format!("{INGESTED_DIR} cannot be read")));
            }
            leave(
                LeftWhy::Gone,
                format!("mark taken back; {name} is in neither folder; {back_name} in its folder is another job's file"),
            )
        }
        // Moved back before a crash cut the write short.
        (Seen::Missing, Seen::File) => moved_back(&from, false, format!("{back_name} is back in its folder")),
        (_, Seen::File) | (_, Seen::Other) => keep(KeptWhy::NameTaken),
        (Seen::Missing, Seen::Missing) => {
            let folder = at.parent().map(Path::to_path_buf).unwrap_or_default();
            if !is_folder(&folder) {
                return Ok(UningestOutcome::Unreachable(format!("{INGESTED_DIR} cannot be read")));
            }
            leave(LeftWhy::Gone, format!("mark taken back; {name} is in neither folder"))
        }
        (Seen::Other, Seen::Missing) => Ok(UningestOutcome::Unreachable(format!("{name} is not a file"))),
    }
}

#[cfg(test)]
#[path = "ingest_tests.rs"]
mod tests;
