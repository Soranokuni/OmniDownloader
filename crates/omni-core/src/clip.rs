//! A long video waits for the desk (P23.3): the piece a person chose
//! ([`Cut`]), where the source is kept meanwhile (`temp/clip/{id}`), and the
//! sweep of those folders. The video is only ever read here; what goes on air
//! is made by the pipeline from it.

use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use crate::models::{Job, JobStatus};
use crate::repository::Repository;

/// `clip_state` of a job that waits for the desk's choice.
pub const WAIT: &str = "wait";
/// `clip_state` of a job of which a piece was chosen.
pub const CUT: &str = "cut";
/// `clip_state` of a job chosen whole.
pub const WHOLE: &str = "whole";

/// One frame of the on-air format, in milliseconds.
pub const FRAME_MS: i64 = 40;
/// The shortest piece.
pub const MIN_LEN_MS: i64 = 1000;
/// How far past the source's end a chosen out may lie: it is then moved to the end.
pub const END_SLACK_MS: i64 = 1000;

/// Why a piece cannot be cut.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum CutError {
    #[error("the start of the piece is before the start of the video")]
    NegativeIn,
    #[error("the end of the piece is not after its start")]
    OutNotAfterIn,
    #[error("the piece is shorter than 1 s")]
    TooShort,
    #[error("the piece is longer than {} min", .max_ms / 60_000)]
    TooLong { max_ms: i64 },
    #[error("the piece ends after the end of the video ({:.1} s)", *.end_ms as f64 / 1000.0)]
    PastTheEnd { end_ms: i64 },
}

/// A piece of a video, on whole 40 ms frames. Made only by [`Cut::new`], so
/// its start and length are always usable.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Cut {
    in_ms: i64,
    len_ms: i64,
}

fn nearest_frame(ms: i64) -> i64 {
    (ms + FRAME_MS / 2) / FRAME_MS * FRAME_MS
}

impl Cut {
    /// The piece `in_ms..out_ms`, its start and its length each moved to the
    /// nearest frame; at most `max_ms` long.
    pub fn new(in_ms: i64, out_ms: i64, max_ms: i64) -> Result<Self, CutError> {
        if in_ms < 0 {
            return Err(CutError::NegativeIn);
        }
        if out_ms <= in_ms {
            return Err(CutError::OutNotAfterIn);
        }
        let raw = out_ms - in_ms;
        if raw < MIN_LEN_MS {
            return Err(CutError::TooShort);
        }
        if raw > max_ms {
            return Err(CutError::TooLong { max_ms });
        }
        // A year of milliseconds: nothing below overflows.
        if in_ms > 366 * 24 * 3600 * 1000 {
            return Err(CutError::PastTheEnd { end_ms: in_ms });
        }
        Ok(Self { in_ms: nearest_frame(in_ms), len_ms: nearest_frame(raw).min(max_ms / FRAME_MS * FRAME_MS) })
    }

    pub fn in_ms(&self) -> i64 {
        self.in_ms
    }

    pub fn len_ms(&self) -> i64 {
        self.len_ms
    }

    pub fn out_ms(&self) -> i64 {
        self.in_ms + self.len_ms
    }

    pub fn len_secs(&self) -> f64 {
        self.len_ms as f64 / 1000.0
    }

    /// The start as ffmpeg's `-ss` value: a frame is a multiple of 0.04 s, so
    /// two decimals state it exactly.
    pub fn in_arg(&self) -> String {
        format!("{:.2}", self.in_ms as f64 / 1000.0)
    }

    /// The length as ffmpeg's `-t` value.
    pub fn len_arg(&self) -> String {
        format!("{:.2}", self.len_ms as f64 / 1000.0)
    }

    /// The piece inside a source `source_secs` long: as it is, or with its end
    /// moved to the source's when it lies at most [`END_SLACK_MS`] past it.
    pub fn within(self, source_secs: f64) -> Result<Self, CutError> {
        let end_ms = (source_secs * 1000.0).round() as i64;
        if self.out_ms() <= end_ms {
            return Ok(self);
        }
        if self.out_ms() > end_ms + END_SLACK_MS {
            return Err(CutError::PastTheEnd { end_ms });
        }
        let len_ms = (end_ms - self.in_ms) / FRAME_MS * FRAME_MS;
        if len_ms < MIN_LEN_MS {
            return Err(CutError::PastTheEnd { end_ms });
        }
        Ok(Self { in_ms: self.in_ms, len_ms })
    }
}

/// What the desk chose for a long video.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClipDecision {
    Whole,
    Piece(Cut),
}

/// Where the sources that wait for the desk are kept, below temp. Outside
/// `temp/jobs`, so neither a failed run nor the start-up sweep takes them.
pub const CLIP_DIR: &str = "clip";
/// Where the previews of other jobs' sources are made, below temp.
pub const PREVIEW_SRC_DIR: &str = "preview_src";
/// The previews' folder inside a job's clip folder.
pub const PREVIEW_SUBDIR: &str = "preview";
/// Written beside a kept source: its time is when the source was kept (the
/// source's own time can be the site's upload date).
const KEPT_MARK: &str = ".kept";
/// Written in a preview folder: its time is when the preview was last used.
const USED_MARK: &str = ".used";

/// A kept source older than this goes, whatever the job waits for: a later
/// choice downloads the video again.
pub const KEEP_SOURCE: Duration = Duration::from_secs(3 * 24 * 3600);
/// A cancelled, closed or removed job's source stays this long, for «Αναίρεση».
const KEEP_AFTER_END: chrono::Duration = chrono::Duration::hours(24);
/// A preview nobody has asked for in this long goes.
pub const KEEP_PREVIEW: Duration = Duration::from_secs(24 * 3600);

/// `temp/clip/{id}`.
pub fn clip_dir(temp: &Path, job_id: i64) -> PathBuf {
    temp.join(CLIP_DIR).join(job_id.to_string())
}

/// The file `job` keeps in its clip folder: its recorded plain name, still
/// there with content.
pub fn kept_source(temp: &Path, job: &Job) -> Option<PathBuf> {
    let name = job.clip_source.as_deref()?;
    let mut parts = Path::new(name).components();
    if !matches!((parts.next(), parts.next()), (Some(std::path::Component::Normal(_)), None)) {
        return None;
    }
    let file = clip_dir(temp, job.id).join(name);
    std::fs::symlink_metadata(&file).ok().filter(|m| m.is_file() && m.len() > 0).map(|_| file)
}

/// Move `source` (on temp's volume) into job `job_id`'s clip folder as
/// `source.{ext}` and return its name there. What an earlier run kept goes;
/// a file of it still in use stays and the new one takes another name.
pub fn keep_source(temp: &Path, job_id: i64, source: &Path) -> std::io::Result<String> {
    let dir = clip_dir(temp, job_id);
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir)?;
    let ext = source
        .extension()
        .and_then(|e| e.to_str())
        .filter(|e| !e.is_empty() && e.len() <= 8 && e.bytes().all(|b| b.is_ascii_alphanumeric()))
        .map_or_else(|| "bin".to_string(), str::to_ascii_lowercase);
    let name = (1..100)
        .map(|n| if n == 1 { format!("source.{ext}") } else { format!("source_{n}.{ext}") })
        .find(|name| !dir.join(name).exists())
        .ok_or_else(|| std::io::Error::other("no free name for the kept source"))?;
    // Before the move: a source without its mark would look older than it is.
    std::fs::write(dir.join(KEPT_MARK), b"")?;
    std::fs::rename(source, dir.join(&name))?;
    Ok(name)
}

/// Remove job `job_id`'s clip folder. A file still being read (a preview, a
/// player) can refuse it on Windows: the sweep tries again.
pub fn discard(temp: &Path, job_id: i64) {
    let dir = clip_dir(temp, job_id);
    if let Err(e) = std::fs::remove_dir_all(&dir) {
        if e.kind() != std::io::ErrorKind::NotFound {
            tracing::info!("Job #{job_id}: the kept source could not be removed yet ({e}); the sweep removes it");
        }
    }
}

/// The preview folder `dir` is used now.
pub fn note_used(dir: &Path) {
    let _ = std::fs::write(dir.join(USED_MARK), b"");
}

fn older_than(path: &Path, limit: Duration, now: SystemTime) -> bool {
    std::fs::metadata(path)
        .and_then(|m| m.modified())
        .is_ok_and(|at| now.duration_since(at).is_ok_and(|age| age > limit))
}

/// Whether the mark `name` in `dir` (the folder itself without one) is older than `limit`.
fn stale(dir: &Path, name: &str, limit: Duration, now: SystemTime) -> bool {
    let mark = dir.join(name);
    older_than(if mark.is_file() { &mark } else { dir }, limit, now)
}

/// Whether the clip folder of `job` (`None`: no such job) is not needed any more.
fn done_with(job: Option<&Job>, too_old: bool, now: chrono::DateTime<chrono::Utc>) -> bool {
    let Some(job) = job else { return true };
    let decided = matches!(job.clip_state.as_deref(), Some(CUT | WHOLE));
    match job.status {
        // A run reads it, or can start to at any moment.
        JobStatus::Running => return false,
        JobStatus::Pending if decided => return false,
        JobStatus::Completed => return true,
        _ => {}
    }
    let ended = job.removed_at.is_some()
        || job.done_at.is_some()
        || matches!(job.status, JobStatus::Cancelled | JobStatus::CompletedManual);
    too_old || (ended && job.updated_at.is_some_and(|at| now - at > KEEP_AFTER_END))
}

/// The folders of `root` named by a plain job id, with the id. Links are left alone.
fn job_dirs(root: &Path) -> Vec<(i64, PathBuf)> {
    let Ok(entries) = std::fs::read_dir(root) else { return Vec::new() };
    entries
        .flatten()
        .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
        .filter_map(|e| {
            let name = e.file_name().into_string().ok()?;
            let id: i64 = name.parse().ok()?;
            (id.to_string() == name).then(|| (id, e.path()))
        })
        .collect()
}

/// The start-up and nightly sweep of `temp/clip` and `temp/preview_src`: kept
/// sources nothing will come back for ([`KEEP_SOURCE`], or an ended job), and
/// previews unused for [`KEEP_PREVIEW`]. Never the folder of a job that runs.
/// Blocking. Returns how many folders went.
pub fn sweep(repo: &Repository, temp: &Path, now: SystemTime) -> usize {
    let mut removed = 0;
    let mut remove = |dir: &Path| removed += usize::from(std::fs::remove_dir_all(dir).is_ok());
    let at = chrono::DateTime::<chrono::Utc>::from(now);
    for (id, dir) in job_dirs(&temp.join(CLIP_DIR)) {
        let too_old = stale(&dir, KEPT_MARK, KEEP_SOURCE, now);
        // Read last, right before the removal. An unreadable row keeps its folder.
        match repo.get_job(id) {
            Ok(job) if done_with(job.as_ref(), too_old, at) => remove(&dir),
            Ok(_) => {
                let preview = dir.join(PREVIEW_SUBDIR);
                if preview.is_dir() && stale(&preview, USED_MARK, KEEP_PREVIEW, now) {
                    remove(&preview);
                }
            }
            Err(e) => tracing::warn!("Job #{id}: its kept source was not judged ({e:#})"),
        }
    }
    for (_, dir) in job_dirs(&temp.join(PREVIEW_SRC_DIR)) {
        if stale(&dir, USED_MARK, KEEP_PREVIEW, now) {
            remove(&dir);
        }
    }
    removed
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::NewJob;
    use crate::repository::DEFAULT_DEDUP_WINDOW_HOURS;

    const MAX: i64 = 3 * 3600 * 1000;

    #[test]
    fn a_piece_is_snapped_to_frames_and_checked() {
        let cut = |i, o| Cut::new(i, o, MAX).map(|c| (c.in_ms(), c.len_ms()));
        assert_eq!(cut(0, 1000), Ok((0, 1000)));
        assert_eq!(cut(12_345, 15_678), Ok((12_360, 3_320)));
        assert_eq!(cut(19, 1019), Ok((0, 1000)));
        assert_eq!(cut(0, MAX), Ok((0, MAX)));
        assert_eq!(cut(-1, 5000), Err(CutError::NegativeIn));
        assert_eq!(cut(5000, 5000), Err(CutError::OutNotAfterIn));
        assert_eq!(cut(5000, 4000), Err(CutError::OutNotAfterIn));
        assert_eq!(cut(0, 999), Err(CutError::TooShort));
        assert_eq!(cut(0, MAX + 1), Err(CutError::TooLong { max_ms: MAX }));
        assert!(Cut::new(i64::MAX - 5000, i64::MAX, MAX).is_err());
        let c = Cut::new(750_000, 945_040, MAX).unwrap();
        assert_eq!((c.in_arg().as_str(), c.len_arg().as_str(), c.out_ms()), ("750.00", "195.04", 945_040));
    }

    #[test]
    fn a_piece_past_the_end_is_moved_to_it_only_within_a_second() {
        let c = Cut::new(2000, 10_000, MAX).unwrap();
        assert_eq!(c.within(10.0), Ok(c));
        assert_eq!(c.within(9.99).map(|c| (c.in_ms(), c.len_ms())), Ok((2000, 7960)));
        assert_eq!(c.within(9.0).map(|c| c.out_ms()), Ok(9000));
        assert_eq!(c.within(8.99), Err(CutError::PastTheEnd { end_ms: 8990 }));
        let short = Cut::new(9000, 10_000, MAX).unwrap();
        assert_eq!(short.within(9.9), Err(CutError::PastTheEnd { end_ms: 9900 }), "under 1 s would be left");
    }

    struct Bench {
        temp: tempfile::TempDir,
        repo: Repository,
    }

    fn bench() -> Bench {
        let temp = tempfile::tempdir().unwrap();
        let repo = Repository::new(temp.path().join("omni.db")).unwrap();
        Bench { temp, repo }
    }

    impl Bench {
        /// A job waiting for the desk, with a kept source.
        fn waiting(&self, n: i64) -> i64 {
            let url = format!("https://site.example/{n}");
            let id = self.repo.enqueue(&NewJob::new(url, "1_ANNA_X", "ANNA"), DEFAULT_DEDUP_WINDOW_HOURS).unwrap().job_id();
            assert!(self.repo.lease_job_by_id(id, "w", 60).unwrap());
            let file = self.temp.path().join("made.MP4");
            std::fs::write(&file, b"video").unwrap();
            let name = keep_source(self.temp.path(), id, &file).unwrap();
            assert_eq!(name, "source.mp4");
            assert!(self.repo.wait_for_clip(id, "w", Some(&name), 4000.0, "long").unwrap());
            id
        }
        fn there(&self, id: i64) -> bool {
            clip_dir(self.temp.path(), id).is_dir()
        }
        fn sweep_in(&self, hours: u64) -> usize {
            sweep(&self.repo, self.temp.path(), SystemTime::now() + Duration::from_secs(hours * 3600))
        }
    }

    #[test]
    fn the_sweep_keeps_a_waiting_source_three_days_and_an_ended_one_a_day() {
        let b = bench();
        let (waits, removed) = (b.waiting(1), b.waiting(2));
        b.repo.remove_job(removed).unwrap();
        for odd in ["007", "x", "1x", "-0"] {
            std::fs::create_dir_all(b.temp.path().join(CLIP_DIR).join(odd)).unwrap();
        }
        assert_eq!(b.sweep_in(23), 0);
        assert_eq!(b.sweep_in(25), 1);
        assert!(b.there(waits) && !b.there(removed), "a removed job can be restored for a day");
        assert_eq!(b.sweep_in(73), 1);
        assert!(!b.there(waits));
        assert_eq!(b.repo.get_job(waits).unwrap().unwrap().clip_state.as_deref(), Some(WAIT), "the job waits on");
        assert!(b.temp.path().join(CLIP_DIR).join("007").is_dir(), "only plain ids");
    }

    #[test]
    fn the_sweep_never_takes_a_running_jobs_source_and_takes_an_orphan() {
        let b = bench();
        let id = b.waiting(1);
        assert!(b.repo.decide_clip(id, ClipDecision::Whole, "mcr").unwrap());
        assert_eq!(b.sweep_in(24 * 9), 0, "decided and queued: a worker can take it now");
        assert!(b.repo.lease_job_by_id(id, "w2", 60).unwrap());
        assert_eq!(b.sweep_in(24 * 9), 0);
        let orphan = clip_dir(b.temp.path(), 999);
        std::fs::create_dir_all(&orphan).unwrap();
        assert_eq!(b.sweep_in(0), 1);
        assert!(!orphan.exists() && b.there(id));
        assert!(b.repo.finish(id, "w2", JobStatus::Completed, None, None, None).unwrap());
        assert_eq!(b.sweep_in(0), 1, "delivered");
    }

    #[test]
    fn unused_previews_go_after_a_day_and_the_source_stays() {
        let b = bench();
        let id = b.waiting(1);
        let own = clip_dir(b.temp.path(), id).join(PREVIEW_SUBDIR);
        let other = b.temp.path().join(PREVIEW_SRC_DIR).join("5");
        for d in [&own, &other] {
            std::fs::create_dir_all(d).unwrap();
            note_used(d);
        }
        assert_eq!(b.sweep_in(23), 0);
        assert_eq!(b.sweep_in(25), 2);
        assert!(!own.exists() && !other.exists());
        assert!(kept_source(b.temp.path(), &b.repo.get_job(id).unwrap().unwrap()).is_some());
    }

    #[test]
    fn only_a_plain_recorded_name_is_a_kept_source() {
        let b = bench();
        let id = b.waiting(1);
        std::fs::write(b.temp.path().join("clip").join("secret.txt"), b"x").unwrap();
        let mut job = b.repo.get_job(id).unwrap().unwrap();
        assert!(kept_source(b.temp.path(), &job).is_some());
        for bad in ["../secret.txt", "..\\secret.txt", "..", "", "nothing.mp4", "C:\\Windows\\win.ini", "/etc/passwd"] {
            job.clip_source = Some(bad.to_string());
            assert_eq!(kept_source(b.temp.path(), &job), None, "{bad}");
        }
        job.clip_source = None;
        assert_eq!(kept_source(b.temp.path(), &job), None);
    }

    /// A crash between the move and the row: the next run's source replaces it.
    #[test]
    fn a_source_left_by_a_cut_run_is_replaced() {
        let b = bench();
        let id = b.waiting(1);
        let again = b.temp.path().join("again.webm");
        std::fs::write(&again, b"second").unwrap();
        assert_eq!(keep_source(b.temp.path(), id, &again).unwrap(), "source.webm");
        assert!(!clip_dir(b.temp.path(), id).join("source.mp4").exists());
        assert!(!again.exists(), "moved, not copied");
    }
}
