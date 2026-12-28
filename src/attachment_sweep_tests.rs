//! P25.10: the nightly sweep of `temp/attachments`. An attachment cannot be
//! downloaded again like a link, so its file stays while anyone may need it.

use super::*;
use omni_core::models::NewJob;
use omni_core::repository::DEFAULT_DEDUP_WINDOW_HOURS;

const KEEP_DAYS: i64 = 7;

struct Rig {
    _dir: tempfile::TempDir,
    root: PathBuf,
    repo: Repository,
}

impl Rig {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let repo = Repository::new(root.join("omni.db")).unwrap();
        Self { _dir: dir, root, repo }
    }

    fn store(&self) -> PathBuf {
        self.root.join("attachments")
    }

    fn sql(&self, sql: &str, id: i64) {
        let conn = rusqlite::Connection::open(self.root.join("omni.db")).unwrap();
        assert_eq!(conn.execute(sql, rusqlite::params![id]).unwrap(), 1, "{sql}");
    }

    /// An attachment job with its saved file.
    fn job(&self, name: &str) -> i64 {
        let new = NewJob::new(format!("attachment://m1@example.gr/{name}"), format!("1_ANNA_{name}"), "ANNA");
        let id = self.repo.enqueue(&new, DEFAULT_DEDUP_WINDOW_HOURS).unwrap().job_id();
        self.folder(id);
        id
    }

    fn folder(&self, id: i64) {
        let dir = self.store().join(id.to_string());
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("source.mp4"), b"video").unwrap();
    }

    /// A job put in `status` directly.
    fn in_status(&self, name: &str, status: &str) -> i64 {
        let id = self.job(name);
        self.sql(&format!("UPDATE queue SET status = '{status}' WHERE id = ?1"), id);
        id
    }

    fn age(&self, id: i64) {
        self.sql("UPDATE queue SET updated_at = '2020-01-01T00:00:00.000Z' WHERE id = ?1", id);
    }
}

/// KEY: every job still waiting for a person keeps its file however old its
/// row is; one nobody has anything to do with loses it after the days given.
#[test]
fn an_attachment_stays_while_its_job_waits_for_a_person() {
    let r = Rig::new();
    let repo = &r.repo;

    // The real paths: a long video in wait, and a normal failure.
    let long = r.job("LONG");
    assert!(repo.lease_job_by_id(long, "w", 600).unwrap());
    assert!(repo.wait_for_clip(long, "w", None, 14_400.0, "a long video waits for the desk").unwrap());
    let review = r.job("REVIEW");
    assert!(repo.lease_job_by_id(review, "w", 600).unwrap());
    assert!(repo.finish(review, "w", JobStatus::RequiresReview, Some("TRANSCODE_FAILED"), Some("x"), None).unwrap());
    let expired = r.in_status("EXPIRED", "REQUIRES_REVIEW");
    r.sql("UPDATE queue SET error_code = 'APPROVAL_EXPIRED' WHERE id = ?1", expired);
    let tidied = r.in_status("TIDIED", "REQUIRES_REVIEW");
    r.sql("UPDATE queue SET cleared_at = '2020-01-01T00:00:00.000Z' WHERE id = ?1", tidied);
    let failed_today = r.in_status("FAILED_CLEARED_TODAY", "FAILED");
    r.sql("UPDATE queue SET cleared_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now') WHERE id = ?1", failed_today);
    let mut kept = vec![
        ("a long video in wait", long),
        ("needs review", review),
        ("expired approval", expired),
        ("needs review, hidden from the list", tidied),
        ("awaiting approval", r.in_status("HELD", "AWAITING_APPROVAL")),
        ("manual download", r.in_status("MANUAL", "MANUAL_DOWNLOAD")),
        ("failed", r.in_status("FAILED", "FAILED")),
        ("queued", r.in_status("PENDING", "PENDING")),
        ("failed, cleared today", failed_today),
    ];

    let cleared = r.in_status("FAILED_CLEARED", "FAILED");
    r.sql("UPDATE queue SET cleared_at = '2020-01-01T00:00:00.000Z' WHERE id = ?1", cleared);
    let removed = r.in_status("REMOVED", "REQUIRES_REVIEW");
    r.sql("UPDATE queue SET cleared_at = '2020-01-01T00:00:00.000Z', removed_at = '2020-01-01T00:00:00.000Z' WHERE id = ?1", removed);
    let gone = [
        ("completed", r.in_status("DONE", "COMPLETED")),
        ("completed by hand", r.in_status("DONE_MANUAL", "COMPLETED_MANUAL")),
        ("cancelled", r.in_status("CANCELLED", "CANCELLED")),
        ("failed, cleared long ago", cleared),
        ("removed", removed),
        ("no such job", 424_242),
    ];
    r.folder(424_242);
    for (_, id) in kept.iter().chain(&gone).filter(|(_, id)| *id != 424_242) {
        r.age(*id);
    }
    kept.push(("completed today", r.in_status("DONE_TODAY", "COMPLETED")));

    let swept = sweep_finished_attachments(repo, &r.store(), KEEP_DAYS);
    let there = |id: i64| r.store().join(id.to_string()).join("source.mp4").is_file();
    let lost: Vec<_> = kept.iter().filter(|(_, id)| !there(*id)).map(|(n, _)| *n).collect();
    let left: Vec<_> = gone.iter().filter(|(_, id)| there(*id)).map(|(n, _)| *n).collect();
    assert!(lost.is_empty() && left.is_empty(), "lost: {lost:?}; left behind: {left:?}");
    assert_eq!(swept, gone.len());
}
