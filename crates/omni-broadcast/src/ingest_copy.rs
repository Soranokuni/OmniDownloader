//! «Ingest στο Dalet» (P27.1, experimental, off by default): MCR's Ingest
//! button first copies the delivered file into a set folder (the target),
//! then does the move of [`crate::ingest`] into `Ingested\`.
//!
//! The order is what keeps a video from being lost or put into Dalet twice.
//! The copy goes through the delivery's own hidden staging file, flush, size
//! check and never-replacing rename; right before the rename its final path
//! and size are recorded (the marker); after it the job says `done`; only then
//! does the original move. A crash at any point leaves a record the next press
//! settles by asking the target, and when the target cannot tell, a person
//! decides (`again`). Nothing here deletes, replaces or renames a finished
//! file, and the target is never created.

use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use omni_core::repository::{ingest_copy as state, CopyMarker, Repository};
use omni_core::selftest::{on_blocking_thread, WATCHFOLDER_PROBE_TIMEOUT};
use tokio::sync::Semaphore;
use tracing::{info, warn};

use crate::delivery::{reclaim_own_staging, staging_left, DeliveryError, LeaseLostBeforeRename, Undelivered, WatchfolderDelivery};
use crate::ingest::{
    cut_move_happened, file_name, is_folder, look, mark_blocking, movable, newer_job_owns, IngestClaim, IngestOutcome, Place, Seen, Step,
    INGEST_TIMEOUT,
};
use crate::pipeline::{same_folder, watchfolder_room};

/// Why a copy or the move after it did not happen. Stable strings.
pub mod codes {
    pub const NO_FOLDER: &str = "NO_FOLDER";
    pub const UNREACHABLE: &str = "UNREACHABLE";
    pub const DENIED: &str = "DENIED";
    pub const NO_SPACE: &str = "NO_SPACE";
    pub const SIZE: &str = "SIZE";
    pub const NAMES: &str = "NAMES";
    pub const SOURCE: &str = "SOURCE";
    pub const CHECK_DALET: &str = "CHECK_DALET";
    pub const INTERNAL: &str = "INTERNAL";
    /// The copy is in Dalet; the original is open in another program.
    pub const MOVE_IN_USE: &str = "MOVE_IN_USE";
    /// The copy is in Dalet; the original did not move.
    pub const MOVE_FAILED: &str = "MOVE_FAILED";
}

/// One copy at a time for the whole process: they share one network path.
static COPY_SLOT: Semaphore = Semaphore::const_new(1);

const END_WAITS: &[Duration] =
    &[Duration::from_secs(1), Duration::from_secs(2), Duration::from_secs(5), Duration::from_secs(10), Duration::from_secs(30)];

/// What a press answered at once.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StartOutcome {
    /// The work goes on in the background; `name`: the delivered file.
    Started { name: String },
    AlreadyIngested,
    /// Not delivered by the system: not COMPLETED, or no file recorded.
    NoFile,
    /// As [`IngestOutcome::OutsideRoot`].
    OutsideRoot,
    /// Another press, copy or undo for this job is running.
    Busy,
    /// The original is not in its folder: nothing copied, nothing marked.
    Missing,
    /// The delivery folder does not answer.
    Unreachable(String),
    /// The target does not answer, and only it knows whether an earlier copy landed.
    TargetUnreachable(String),
    /// Neither said anything in time; nothing was started.
    NoAnswer,
    /// No target is set, it is not a full path, or it overlaps the delivery folder.
    BadFolder,
    /// A copy landed before and the ingest was taken back: `again` copies once more.
    AlreadyCopied { name: String, at: Option<DateTime<Utc>> },
    /// Nobody knows whether an earlier copy landed: `again` copies once more.
    CheckDalet { name: String, at: Option<DateTime<Utc>> },
}

/// How the background work ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CopyOutcome {
    /// The copy is in Dalet and the job is marked ingested.
    Ingested,
    /// No copy landed (or nobody knows); the original is where it was.
    Failed(&'static str),
    /// The copy is in Dalet; the original is where it was. The next press only moves.
    NotMoved(&'static str),
    /// The job changed meanwhile (downloaded again): nothing more was done for it.
    JobChanged,
}

/// Where a test may look at, stop or break the work.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CopyStep {
    /// The job has the copy slot; nothing is written yet.
    BeforeCopy,
    /// The marker is written; the rename comes next.
    MarkerWritten,
    /// The delivery gave an error; the target is asked next.
    AfterError,
    /// The file has its final name; `done` is written next.
    AfterRename,
    /// `done` is written; the original moves next.
    BeforeMove,
    /// The original is in `Ingested\`; the job is marked next.
    AfterMove,
}

type Hook = Arc<dyn Fn(CopyStep, &Path) -> Result<()> + Send + Sync>;

/// What the tests replace.
#[derive(Clone)]
pub(crate) struct Seams {
    pub(crate) hook: Hook,
    pub(crate) free: fn(&Path) -> Option<u64>,
    pub(crate) limit: Duration,
    /// The waits between the tries of an end the database refuses; the last one repeats.
    pub(crate) waits: &'static [Duration],
}

impl Default for Seams {
    fn default() -> Self {
        Self {
            hook: Arc::new(|_, _| Ok(())),
            free: |dir| omni_core::selftest::disk_space(dir).map(|(free, _)| free),
            limit: INGEST_TIMEOUT,
            waits: END_WAITS,
        }
    }
}

/// Copy job `id`'s delivered file into `target` and then move it into
/// `Ingested\`, for `actor`. Answers as soon as the press is checked; the
/// job's claim is held until the background work ends, so a second press or an
/// undo meanwhile is `Busy`. `again`: the operator confirmed a second copy.
/// `finished` runs once, only after a [`StartOutcome::Started`].
pub async fn start<F>(
    repo: &Repository,
    id: i64,
    actor: &str,
    watchfolder: &Path,
    target: &Path,
    again: bool,
    finished: F,
) -> Result<StartOutcome>
where
    F: FnOnce(&CopyOutcome) + Send + 'static,
{
    start_with(repo, id, actor, watchfolder, target, again, Seams::default(), finished).await
}

/// A path in the target and the size of the file that went there.
type Marker = (String, Option<i64>);

/// What the background work needs to know.
#[derive(Clone)]
struct Work {
    repo: Repository,
    id: i64,
    actor: String,
    watchfolder: PathBuf,
    target: PathBuf,
    /// The delivered file as the job records it.
    file: String,
    name: String,
    /// Where an earlier copy landed or may have, and its size: what a second
    /// copy that does not land gives back.
    earlier: Option<Marker>,
    seams: Seams,
}

/// What the checks of a press decided.
enum Plan {
    Refuse(StartOutcome),
    /// `left`: file names an earlier try of this job may have left staged in the target.
    /// `earlier`: the marker of a copy that landed or may have.
    Copy { file: String, left: Vec<String>, earlier: Option<Marker> },
    /// An earlier copy is at `to`: recorded, then only the move.
    Adopt { file: String, to: String, bytes: u64 },
    MoveOnly { file: String },
    /// A move of the old way, cut after its rename: finished, nothing copied.
    FinishMove { file: String },
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn start_with<F>(
    repo: &Repository,
    id: i64,
    actor: &str,
    watchfolder: &Path,
    target: &Path,
    again: bool,
    seams: Seams,
    finished: F,
) -> Result<StartOutcome>
where
    F: FnOnce(&CopyOutcome) + Send + 'static,
{
    let Some(claim) = IngestClaim::try_new(repo, id) else {
        return Ok(StartOutcome::Busy);
    };
    let checks = {
        let (repo, wf, target) = (repo.clone(), watchfolder.to_path_buf(), target.to_path_buf());
        // The claim travels with the checks: past the limit it goes when they end.
        tokio::task::spawn_blocking(move || (check(&repo, id, &wf, &target, again), claim))
    };
    let (plan, claim) = match tokio::time::timeout(seams.limit, checks).await {
        Ok(done) => done.context("the checks before a copy to Dalet")?,
        Err(_) => return Ok(StartOutcome::NoAnswer),
    };
    let mut earlier = None;
    let (file, left) = match plan? {
        Plan::Refuse(why) => return Ok(why),
        Plan::Copy { file, left, earlier: before } => {
            if !repo.start_ingest_copy(id, &file, before.is_some())? {
                return changed(repo, id);
            }
            earlier = before;
            (file, Some(left))
        }
        Plan::Adopt { file, to, bytes } => {
            let event = format!("{}; it was found there", landed_event(actor, &file_name(Path::new(&file)), &to, bytes));
            if !repo.adopt_ingest_copy(id, actor, &file, &to, &event)? {
                return changed(repo, id);
            }
            (file, None)
        }
        Plan::MoveOnly { file } => {
            if !repo.retry_ingest_copy_move(id, &file)? {
                return changed(repo, id);
            }
            (file, None)
        }
        Plan::FinishMove { file } => (file, None),
    };
    let name = file_name(Path::new(&file));
    let work = Work {
        repo: repo.clone(),
        id,
        actor: actor.to_string(),
        watchfolder: watchfolder.to_path_buf(),
        target: target.to_path_buf(),
        file,
        name: name.clone(),
        earlier,
        seams,
    };
    tokio::spawn(async move {
        let run = {
            let work = work.clone();
            tokio::spawn(async move {
                if let Some(left) = left {
                    if let Some(end) = work.copy(left).await {
                        return end;
                    }
                }
                work.move_original().await
            })
        };
        let outcome = match run.await {
            Ok(outcome) => outcome,
            Err(join) => work.stopped(&join.to_string()).await,
        };
        // Released first, so what `finished` refreshes shows the end.
        drop(claim);
        finished(&outcome);
    });
    Ok(StartOutcome::Started { name })
}

/// The job changed between the checks and the first write.
fn changed(repo: &Repository, id: i64) -> Result<StartOutcome> {
    Ok(match repo.ingest_candidate(id)? {
        Some(row) if row.ingested => StartOutcome::AlreadyIngested,
        _ => StartOutcome::NoFile,
    })
}

fn landed_event(actor: &str, name: &str, to: &str, bytes: u64) -> String {
    format!("Copied to Dalet by {actor}: {name} -> {to} ({bytes} bytes)")
}

/// Everything a press is judged by. Reads only. Blocking file I/O.
fn check(repo: &Repository, id: i64, watchfolder: &Path, target: &Path, again: bool) -> Result<Plan> {
    use StartOutcome as S;
    let refuse = |why: S| Ok(Plan::Refuse(why));
    let Some(row) = repo.ingest_candidate(id)? else {
        return refuse(S::NoFile);
    };
    if row.ingested {
        return refuse(S::AlreadyIngested);
    }
    let file = row.file_path.clone().filter(|p| !p.trim().is_empty());
    let Some(file) = file.filter(|_| row.status == "COMPLETED" && row.delivered && !row.delivery_wait) else {
        return refuse(S::NoFile);
    };
    let original = PathBuf::from(&file);
    if !movable(&original, watchfolder) {
        return refuse(S::OutsideRoot);
    }
    // In Dalet already: only the move is left (also one a crash cut after its rename).
    if row.copy_state.as_deref() == Some(state::DONE) {
        return Ok(Plan::MoveOnly { file });
    }
    // A move of the old way a crash cut after its rename: the operator had taken the
    // file into Dalet by hand, so it is finished as it began and nothing is copied.
    if let Some(to) = row.ingest_to.as_deref() {
        match cut_move_happened(repo, id, &original, Path::new(to))? {
            Some(true) => return Ok(Plan::FinishMove { file }),
            None => return refuse(S::Unreachable("the delivery folder does not answer".into())),
            Some(false) => {}
        }
    }
    if !target.is_absolute() || omni_core::archive::overlaps(target, watchfolder) {
        return refuse(S::BadFolder);
    }

    // An earlier copy got as far as its rename: the target says what became of it.
    let mut left = Vec::new();
    let mut unsure: Option<(S, Marker)> = None;
    if let Some(marker) = row.copy_to.clone() {
        let (to, undone) = (PathBuf::from(&marker), row.copy_state.as_deref() == Some(state::UNDONE));
        let (name, at) = (file_name(&to), row.copy_at);
        let ask = if undone { S::AlreadyCopied { name, at } } else { S::CheckDalet { name, at } };
        let bytes = row.copy_bytes.and_then(|b| u64::try_from(b).ok());
        let here = to.parent().is_some_and(|dir| same_folder(dir, target));
        match reconcile(repo, id, &to, bytes)? {
            Found::Landed(bytes) => return Ok(Plan::Adopt { file, to: marker, bytes }),
            Found::NoAnswer(why) if here => return refuse(S::TargetUnreachable(why)),
            // A staging file says nothing of an earlier copy once a second one was tried.
            Found::NotLanded if !undone && !row.copy_earlier => {}
            // A folder set before this one that is gone cannot tell either.
            _ => unsure = Some((ask, (marker, row.copy_bytes))),
        }
        if here {
            left.push(file_name(&to));
        }
    }

    match look(&original) {
        // A newer job's file has the name (P18.28b): this job's file is gone.
        Ok(Seen::File) if newer_job_owns(repo, id, row.delivered_at, &original, Place::Delivered)? => return refuse(S::Missing),
        Ok(Seen::File) => {}
        Ok(Seen::Missing) if original.parent().is_some_and(is_folder) => return refuse(S::Missing),
        Ok(Seen::Missing) => return refuse(S::Unreachable("the delivery folder cannot be read".into())),
        Ok(Seen::Other) => return refuse(S::Unreachable(format!("{} is not a file", file_name(&original)))),
        Err(e) => return refuse(S::Unreachable(e)),
    }
    let earlier = match unsure {
        Some((ask, _)) if !again => return refuse(ask),
        unsure => unsure.map(|(_, marker)| marker),
    };
    // Only a job that tried before can have left a staging file of its own.
    if row.copy_state.is_some() {
        left.push(format!("{}.mxf", stem(&original)));
    }
    Ok(Plan::Copy { file, left, earlier })
}

/// The name a copy asks for, without `.mxf`: the delivered file's own.
fn stem(original: &Path) -> String {
    original.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default()
}

/// What the target shows of a copy whose marker was written.
#[derive(Debug, PartialEq, Eq)]
enum Found {
    /// It is there, complete, and it is this job's.
    Landed(u64),
    /// Its staging file is still there: the rename never happened.
    NotLanded,
    /// Dalet may have taken it, or it never landed.
    Unknown,
    NoAnswer(String),
}

/// Ask the folder of the marker `to`. A file of the right size counts only when
/// no other job's copy has the same path and no other delivered job's file has
/// the same name (an operator may have dragged that one in; many files have the
/// same size, and a name is free again once Dalet took the file), and no
/// staging file says the opposite. Blocking file I/O.
fn reconcile(repo: &Repository, id: i64, to: &Path, bytes: Option<u64>) -> Result<Found> {
    let there = match std::fs::metadata(to) {
        Ok(m) => m.is_file().then_some(m.len()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => None,
        Err(e) => return Ok(Found::NoAnswer(e.to_string())),
    };
    let Some(dir) = to.parent().filter(|d| is_folder(d)) else {
        return Ok(Found::NoAnswer("the folder of the copy cannot be read".into()));
    };
    let Some(bytes) = bytes else {
        return Ok(Found::Unknown);
    };
    let name = file_name(to);
    let there = there == Some(bytes);
    // Either of them may be another job's of the same name and size.
    if repo.other_ingest_copies_named(id, &name)?.iter().any(|p| same_folder(Path::new(p), to))
        || repo.another_delivered_job_named(id, &name)?
    {
        return Ok(Found::Unknown);
    }
    Ok(match (there, staging_left(dir, &name, bytes)) {
        (false, true) => Found::NotLanded,
        (true, false) => Found::Landed(bytes),
        _ => Found::Unknown,
    })
}

/// The code of an I/O failure at the target, from its text (a
/// [`DeliveryError`] carries only text). Pure.
fn code_of(refused: bool, text: &str) -> &'static str {
    if refused {
        return if text.contains(": 999 files with that slug") { codes::NAMES } else { codes::SOURCE };
    }
    if text.starts_with("Short write") {
        return codes::SIZE;
    }
    // The last one: a path in the text comes before the error itself.
    let os = text.rsplit_once("(os error ").and_then(|(_, rest)| rest.split(')').next()).and_then(|n| n.parse::<i32>().ok());
    match os {
        Some(5) => codes::DENIED,
        Some(39 | 112) => codes::NO_SPACE,
        Some(2 | 3) => codes::NO_FOLDER,
        _ => codes::UNREACHABLE,
    }
}

impl Work {
    fn step(&self, step: CopyStep, path: &Path) -> Result<()> {
        (self.seams.hook)(step, path)
    }

    /// The copy: `None` when it landed and `done` is written, else how the work ends.
    async fn copy(&self, left: Vec<String>) -> Option<CopyOutcome> {
        let _one = COPY_SLOT.acquire().await;
        // It may have waited behind other copies: not started for a job that changed meanwhile.
        match self.repo.ingest_candidate(self.id) {
            Ok(Some(row)) if row.copy_state.as_deref() == Some(state::RUNNING) && row.file_path.as_deref() == Some(self.file.as_str()) => {}
            Ok(_) => return Some(CopyOutcome::JobChanged),
            Err(e) => return Some(self.failed(codes::INTERNAL, &format!("{e:#}"), false).await),
        }
        let original = PathBuf::from(&self.file);
        if let Err(e) = self.step(CopyStep::BeforeCopy, &original) {
            return Some(self.failed(codes::INTERNAL, &format!("{e:#}"), false).await);
        }
        let ready = {
            let (original, target, free) = (original.clone(), self.target.clone(), self.seams.free);
            on_blocking_thread(WATCHFOLDER_PROBE_TIMEOUT, move || ready(&original, &target, free, &left)).await
        };
        match ready {
            Some(Ok(())) => {}
            Some(Err((code, why))) => return Some(self.failed(code, &why, false).await),
            None => {
                let why = format!("the folder did not answer within {} s", WATCHFOLDER_PROBE_TIMEOUT.as_secs());
                return Some(self.failed(codes::UNREACHABLE, &why, false).await);
            }
        }

        let mut marker: Option<(PathBuf, u64)> = None;
        let delivered = WatchfolderDelivery::deliver_into(&original, &self.target, &stem(&original), |to, bytes| {
            // `false`: downloaded again or taken back meanwhile; nothing lands.
            if !self.repo.set_ingest_copy_marker(self.id, &self.file, &to.to_string_lossy(), bytes)? {
                return Ok(false);
            }
            marker = Some((to.to_path_buf(), bytes));
            self.step(CopyStep::MarkerWritten, to)?;
            Ok(true)
        })
        .await;
        let Undelivered { error, nothing_landed } = match delivered {
            Ok(d) => return self.landed(&d.path, d.bytes).await,
            Err(e) => e,
        };
        if error.is::<LeaseLostBeforeRename>() {
            info!("Job #{}: it changed while its file was copied to Dalet; nothing landed there", self.id);
            return Some(CopyOutcome::JobChanged);
        }
        let text = format!("{error:#}");
        let code = match error.downcast_ref::<DeliveryError>() {
            Some(e) => code_of(matches!(e, DeliveryError::Refused(_)), &text),
            None => codes::INTERNAL,
        };
        // Before the marker nothing can have landed; after it only when the delivery is certain.
        let Some((to, bytes)) = marker.filter(|_| !nothing_landed) else {
            // The original gone or unreadable during the copy reads like a missing folder.
            let code = if code == codes::NO_FOLDER && !original.is_file() { codes::SOURCE } else { code };
            return Some(self.failed(code, &text, false).await);
        };
        if let Err(e) = self.step(CopyStep::AfterError, &to) {
            return Some(self.failed(codes::INTERNAL, &format!("{e:#}"), true).await);
        }
        let found = {
            let (repo, id, to) = (self.repo.clone(), self.id, to.clone());
            on_blocking_thread(WATCHFOLDER_PROBE_TIMEOUT, move || {
                let found = reconcile(&repo, id, &to, Some(bytes));
                if let (Ok(Found::NotLanded), Some(dir)) = (&found, to.parent()) {
                    reclaim_own_staging(dir, &file_name(&to), SystemTime::now());
                }
                found
            })
            .await
        };
        match found {
            Some(Ok(Found::Landed(bytes))) => self.landed(&to, bytes).await,
            Some(Ok(Found::NotLanded)) => Some(self.failed(code, &text, false).await),
            Some(Ok(Found::Unknown)) => Some(self.failed(codes::CHECK_DALET, &text, true).await),
            Some(Ok(Found::NoAnswer(_))) | None => Some(self.failed(codes::UNREACHABLE, &text, true).await),
            Some(Err(e)) => Some(self.failed(codes::INTERNAL, &format!("{e:#}"), true).await),
        }
    }

    /// The file is in the target under its final name: `None` once that is written.
    async fn landed(&self, to: &Path, bytes: u64) -> Option<CopyOutcome> {
        if let Err(e) = self.step(CopyStep::AfterRename, to) {
            return Some(self.failed(codes::INTERNAL, &format!("{e:#}"), true).await);
        }
        let to = to.to_string_lossy().into_owned();
        let event = landed_event(&self.actor, &self.name, &to, bytes);
        // It is there, so this is never given up for `failed`.
        let written = {
            let (id, actor, file, to) = (self.id, self.actor.clone(), self.file.clone(), to.clone());
            self.written(move |repo| repo.finish_ingest_copy(id, &actor, &file, &to, &event)).await
        };
        if written {
            info!("Job #{}: {} copied to Dalet by {}", self.id, self.name, self.actor);
            return None;
        }
        warn!("Job #{}: {} was copied to Dalet but the job changed meanwhile", self.id, self.name);
        let _ = self.repo.log_audit(
            "WARN",
            "QUEUE",
            &format!("Copy to Dalet of Job #{} by {}: {} is at {to}, but the job changed meanwhile", self.id, self.actor, self.file),
        );
        Some(CopyOutcome::JobChanged)
    }

    /// The move and the mark of today's «Έγινε ingest», now that the copy is in Dalet.
    async fn move_original(&self) -> CopyOutcome {
        if let Err(e) = self.step(CopyStep::BeforeMove, Path::new(&self.file)) {
            return self.not_moved(codes::MOVE_FAILED, &format!("{e:#}")).await;
        }
        let work = self.clone();
        let moved = tokio::task::spawn_blocking(move || {
            mark_blocking(&work.repo, work.id, &work.actor, &work.watchfolder, |step, to| match step {
                Step::BeforeRename => Ok(()),
                Step::AfterRename => work.step(CopyStep::AfterMove, to),
            })
        })
        .await;
        use IngestOutcome as O;
        match moved {
            Ok(Ok(O::Moved { .. } | O::MarkedMissing { .. } | O::AlreadyIngested)) => CopyOutcome::Ingested,
            Ok(Ok(O::InUse(why))) => self.not_moved(codes::MOVE_IN_USE, &why).await,
            Ok(Ok(O::Unreachable(why) | O::Failed(why))) => self.not_moved(codes::MOVE_FAILED, &why).await,
            Ok(Ok(O::FolderUnusable { .. })) => self.not_moved(codes::MOVE_FAILED, "the Ingested folder cannot be used").await,
            Ok(Ok(O::OutsideRoot)) => self.not_moved(codes::MOVE_FAILED, "the file is not in the delivery folder").await,
            Ok(Ok(O::NoFile | O::Busy | O::Pending)) => self.not_moved(codes::MOVE_FAILED, "the job changed").await,
            Ok(Err(e)) => self.not_moved(codes::MOVE_FAILED, &format!("{e:#}")).await,
            Err(join) => self.not_moved(codes::MOVE_FAILED, &join.to_string()).await,
        }
    }

    /// The copy ends as `failed`. `unsure`: it may have landed, so its marker
    /// stays; else the job is as it was, with the marker of an earlier copy if any.
    async fn failed(&self, code: &'static str, why: &str, unsure: bool) -> CopyOutcome {
        warn!("Job #{}: the copy to Dalet failed ({code}): {why}", self.id);
        let event = format!("Copy to Dalet failed ({code}) for {}: {}: {why}", self.actor, self.name);
        let (id, file, earlier) = (self.id, self.file.clone(), self.earlier.clone());
        let written = self.written(move |repo| {
            let earlier = earlier.as_ref().map(|(to, bytes)| (to.as_str(), *bytes));
            let marker = if unsure { CopyMarker::Keep } else { CopyMarker::Earlier(earlier) };
            repo.fail_ingest_copy(id, &file, code, &event, marker)
        });
        if written.await { CopyOutcome::Failed(code) } else { CopyOutcome::JobChanged }
    }

    async fn not_moved(&self, code: &'static str, why: &str) -> CopyOutcome {
        warn!("Job #{}: copied to Dalet but not moved ({code}): {why}", self.id);
        let event = format!("Copied to Dalet but not moved ({code}): {}: {why}", self.name);
        let (id, file) = (self.id, self.file.clone());
        let written = self.written(move |repo| repo.ingest_copy_not_moved(id, &file, code, &event));
        if written.await { CopyOutcome::NotMoved(code) } else { CopyOutcome::JobChanged }
    }

    /// The write of an end, tried until the database takes it: a job left
    /// `running` with nobody at work would keep its button off for ever. The
    /// job's claim is held all the while. `false`: the job changed meanwhile. A
    /// service stop ends the tries, and the next start settles the job.
    async fn written<F>(&self, write: F) -> bool
    where
        F: Fn(&Repository) -> Result<bool> + Clone + Send + 'static,
    {
        let mut waits = self.seams.waits.iter();
        let mut wait = Duration::ZERO;
        loop {
            // A locked database holds its thread for the whole busy timeout.
            let (repo, once) = (self.repo.clone(), write.clone());
            let why = match tokio::task::spawn_blocking(move || once(&repo)).await {
                Ok(Ok(written)) => return written,
                Ok(Err(e)) => format!("{e:#}"),
                Err(join) => join.to_string(),
            };
            wait = waits.next().copied().unwrap_or(wait);
            warn!("Job #{}: how its copy to Dalet ended could not be written; again in {wait:?}: {why}", self.id);
            tokio::time::sleep(wait).await;
        }
    }

    /// The work stopped with a panic: never left `running`. The marker stays,
    /// so the next press asks the target.
    async fn stopped(&self, why: &str) -> CopyOutcome {
        match self.failed(codes::INTERNAL, why, true).await {
            CopyOutcome::JobChanged => self.not_moved(codes::MOVE_FAILED, why).await,
            end => end,
        }
    }
}

/// The last look before the copy: the target is a folder (never made here)
/// with room for the file, and the staging files this job left are gone.
/// Blocking file I/O.
fn ready(original: &Path, target: &Path, free: fn(&Path) -> Option<u64>, left: &[String]) -> std::result::Result<(), (&'static str, String)> {
    match std::fs::metadata(target) {
        Ok(m) if m.is_dir() => {}
        Ok(_) => return Err((codes::NO_FOLDER, format!("{} is not a folder", target.display()))),
        Err(e) => return Err((code_of(false, &e.to_string()), format!("{}: {e}", target.display()))),
    }
    let bytes = std::fs::metadata(original).map_err(|e| (codes::SOURCE, format!("the original cannot be read: {e}")))?.len();
    // Before the room is judged: a cut copy's own bytes are given back first.
    for name in left {
        reclaim_own_staging(target, name, SystemTime::now());
    }
    watchfolder_room(free(target), bytes).map_err(|why| (codes::NO_SPACE, why.replace("the watchfolder", "the Dalet folder")))
}

#[cfg(test)]
#[path = "ingest_copy_tests.rs"]
mod tests;
