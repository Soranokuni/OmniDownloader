//! P18.18 (owner 2026-12-11): "if john sends a cat video and later george sends
//! the same cat video, do not skip george's video, deliver it again with
//! george's name". Another journalist's job for the same link never blocks a
//! plain `enqueue`; the new job is marked `same_video_as` the earliest one.
//! The same journalist is blocked exactly as before.
//!
//! All names are invented (the repository is public).

use anyhow::Result;
use chrono::{Duration, Utc};
use tempfile::TempDir;

use omni_core::models::{Enqueued, JobStatus, NewJob};
use omni_core::repository::{Repository, DEFAULT_DEDUP_WINDOW_HOURS};
use omni_core::timestamps;

const CAT: &str = "https://www.youtube.com/watch?v=sameCat001";

fn repo() -> (TempDir, Repository) {
    let dir = TempDir::new().unwrap();
    let repo = Repository::new(dir.path().join("omni.db")).unwrap();
    (dir, repo)
}

fn queue(repo: &Repository, journalist: &str) -> Enqueued {
    repo.enqueue(&NewJob::new(CAT, format!("1_{journalist}_CAT"), journalist), DEFAULT_DEDUP_WINDOW_HOURS).unwrap()
}

fn same_video_as(repo: &Repository, id: i64) -> Option<i64> {
    repo.get_job(id).unwrap().unwrap().same_video_as
}

fn job_count(repo: &Repository) -> usize {
    repo.get_all_jobs().unwrap().len()
}

/// Move job `id`'s delivery `hours` back.
fn completed_ago(dir: &TempDir, id: i64, hours: i64) {
    let at = timestamps::format(Utc::now() - Duration::hours(hours));
    let conn = rusqlite::Connection::open(dir.path().join("omni.db")).unwrap();
    conn.execute(
        "UPDATE queue SET status = 'COMPLETED', completed_at = ?1, updated_at = ?1, created_at = ?1 WHERE id = ?2",
        rusqlite::params![at, id],
    )
    .unwrap();
}

/// (1) John's job queued, then running: George's copy of the same link is a
/// job of his own, marked as the same video as John's.
/// Negative control: the old active check (PENDING/RUNNING of any journalist
/// blocks) in `duplicate_of` gives `DuplicateActive`.
#[test]
fn another_journalists_queued_or_running_job_never_blocks() -> Result<()> {
    for running in [false, true] {
        let (_d, repo) = repo();
        let john = queue(&repo, "JOHNSON").job_id();
        if running {
            assert!(repo.lease_job_by_id(john, "w", 180)?);
            assert_eq!(repo.get_job(john)?.unwrap().status, JobStatus::Running);
        }
        let george = queue(&repo, "GEORGES");
        assert!(matches!(george, Enqueued::Created { .. }), "running {running}: {george:?}");
        assert_eq!(same_video_as(&repo, george.job_id()), Some(john));
        assert_eq!(same_video_as(&repo, john), None);
        assert_eq!(repo.get_job(george.job_id())?.unwrap().journalist, "GEORGES");
    }
    Ok(())
}

/// (2) John's copy delivered an hour ago, or waiting for MCR's approval:
/// George gets his own job as before, now marked.
#[test]
fn another_journalists_delivered_or_held_job_gives_a_marked_job() -> Result<()> {
    for state in ["COMPLETED 1 h ago", "AWAITING_APPROVAL"] {
        let (dir, repo) = repo();
        let john = queue(&repo, "JOHNSON").job_id();
        if state == "AWAITING_APPROVAL" {
            repo.update_job_status(john, JobStatus::AwaitingApproval, None, None, None)?;
        } else {
            completed_ago(&dir, john, 1);
        }
        let george = queue(&repo, "GEORGES");
        assert!(matches!(george, Enqueued::Created { .. }), "{state}: {george:?}");
        assert_eq!(same_video_as(&repo, george.job_id()), Some(john), "{state}");
    }
    Ok(())
}

/// (3) John sends his own link again: blocked exactly as before, whatever the
/// first job's state; never marked against himself. Outside the window a new
/// job of his is not marked either.
#[test]
fn the_same_journalist_is_blocked_as_before() -> Result<()> {
    let (dir, repo) = repo();
    let john = queue(&repo, "JOHNSON").job_id();
    assert_eq!(queue(&repo, "JOHNSON"), Enqueued::DuplicateActive { existing_id: john });
    assert!(repo.lease_job_by_id(john, "w", 180)?);
    assert_eq!(queue(&repo, "JOHNSON"), Enqueued::DuplicateActive { existing_id: john });
    completed_ago(&dir, john, 1);
    assert_eq!(queue(&repo, "JOHNSON"), Enqueued::DuplicateRecent { existing_id: john });
    repo.update_job_status(john, JobStatus::AwaitingApproval, None, None, None)?;
    assert_eq!(queue(&repo, "JOHNSON"), Enqueued::DuplicateActive { existing_id: john });
    assert_eq!(job_count(&repo), 1);

    completed_ago(&dir, john, 30);
    let again = queue(&repo, "JOHNSON");
    assert!(matches!(again, Enqueued::Created { .. }), "{again:?}");
    assert_eq!(same_video_as(&repo, again.job_id()), None, "marked against his own job");
    Ok(())
}

/// The mark points at the earliest other journalist's job inside the window,
/// never at a removed one, never at one outside the window.
#[test]
fn the_mark_is_the_earliest_other_job_inside_the_window() -> Result<()> {
    let (dir, repo) = repo();
    let old = queue(&repo, "OLDMAN").job_id();
    completed_ago(&dir, old, 30);
    let removed = queue(&repo, "REMOVED").job_id();
    repo.update_job_status(removed, JobStatus::Failed, None, None, None)?;
    assert!(matches!(repo.remove_job(removed)?, omni_core::repository::RemoveOutcome::Removed { .. }));
    let john = queue(&repo, "JOHNSON").job_id();
    let george = queue(&repo, "GEORGES").job_id();
    let maria = queue(&repo, "MARIAKI").job_id();
    assert_eq!(same_video_as(&repo, john), None);
    assert_eq!(same_video_as(&repo, george), Some(john));
    assert_eq!(same_video_as(&repo, maria), Some(john), "points at the earliest, not at the chain");
    Ok(())
}

/// The `MCR` placeholder of an unresolved mail is nobody known: its queued
/// job blocks everyone and a queued one is blocked by anyone's, as before.
#[test]
fn the_placeholder_keeps_the_old_rule() -> Result<()> {
    let (_d, first) = repo();
    let desk = queue(&first, "MCR").job_id();
    assert_eq!(queue(&first, "GEORGES"), Enqueued::DuplicateActive { existing_id: desk });
    let (_d2, second) = repo();
    let john = queue(&second, "JOHNSON").job_id();
    assert_eq!(queue(&second, "MCR"), Enqueued::DuplicateActive { existing_id: john });
    Ok(())
}

/// (4) The system's own re-read (`enqueue_automatic`, any journalist) keeps
/// today's rule: another journalist's queued, running or delivered job blocks.
#[test]
fn the_any_journalist_rule_is_unchanged() -> Result<()> {
    let (dir, repo) = repo();
    let john = queue(&repo, "JOHNSON").job_id();
    let auto = |repo: &Repository| {
        repo.enqueue_automatic(&NewJob::new(CAT, "1_GEORGES_CAT", "GEORGES"), DEFAULT_DEDUP_WINDOW_HOURS).unwrap()
    };
    assert_eq!(auto(&repo), Enqueued::DuplicateActive { existing_id: john });
    assert!(repo.lease_job_by_id(john, "w", 180)?);
    assert_eq!(auto(&repo), Enqueued::DuplicateActive { existing_id: john });
    completed_ago(&dir, john, 1);
    assert_eq!(auto(&repo), Enqueued::DuplicateRecent { existing_id: john });
    assert_eq!(job_count(&repo), 1);
    Ok(())
}

/// (5) Two enqueues of one link racing: for two journalists, one job each;
/// for the same journalist, one job.
#[test]
fn racing_enqueues_make_one_job_per_journalist() -> Result<()> {
    for round in 0..10 {
        for names in [["JOHNSON", "GEORGES"], ["JOHNSON", "JOHNSON"]] {
            let (_d, repo) = repo();
            let barrier = std::sync::Arc::new(std::sync::Barrier::new(2));
            let threads: Vec<_> = names
                .iter()
                .map(|name| {
                    let (repo, barrier, name) = (repo.clone(), barrier.clone(), name.to_string());
                    std::thread::spawn(move || {
                        barrier.wait();
                        queue(&repo, &name)
                    })
                })
                .collect();
            let results: Vec<Enqueued> = threads.into_iter().map(|t| t.join().unwrap()).collect();
            let mut jobs = repo.get_all_jobs()?;
            jobs.sort_by_key(|j| j.id);
            if names[0] == names[1] {
                assert_eq!(jobs.len(), 1, "round {round}: {results:?}");
            } else {
                let who: Vec<&str> = jobs.iter().map(|j| j.journalist.as_str()).collect();
                assert_eq!(jobs.len(), 2, "round {round}: {results:?}");
                assert!(who.contains(&"JOHNSON") && who.contains(&"GEORGES"), "{who:?}");
                assert_eq!((jobs[0].same_video_as, jobs[1].same_video_as), (None, Some(jobs[0].id)));
            }
        }
    }
    Ok(())
}

/// (7) Migration: the version before this build upgrades, and an old row
/// has no mark.
#[test]
fn an_old_database_upgrades_and_its_rows_have_no_mark() -> Result<()> {
    use omni_core::migrations::{target_version, MIGRATIONS};
    // The migration that adds the mark (a later item's migrations may follow it).
    let (mark, _) = MIGRATIONS
        .iter()
        .find(|(_, sql)| sql.contains("ALTER TABLE queue ADD COLUMN same_video_as INTEGER"))
        .expect("a migration adds same_video_as");
    let mark = *mark;

    let dir = TempDir::new()?;
    let db = dir.path().join("omni.db");
    {
        let conn = rusqlite::Connection::open(&db)?;
        conn.execute_batch("CREATE TABLE schema_version (version INTEGER PRIMARY KEY, applied_at TEXT NOT NULL)")?;
        for (v, sql) in MIGRATIONS.iter().filter(|(v, _)| *v < mark) {
            conn.execute_batch(sql)?;
            conn.execute("INSERT INTO schema_version (version, applied_at) VALUES (?, 'x')", rusqlite::params![v])?;
        }
        conn.execute(
            "INSERT INTO queue (url, url_normalized, slug, journalist, keyword, index_str, priority, status, stage, created_at, updated_at)
             VALUES (?1, ?1, '1_JOHNSON_CAT', 'JOHNSON', 'CAT', '1', 0, 'COMPLETED', 'QUEUED', ?2, ?2)",
            rusqlite::params![CAT, timestamps::now_string()],
        )?;
    }
    let repo = Repository::new(&db)?;
    let conn = rusqlite::Connection::open(&db)?;
    let v: u32 = conn.query_row("SELECT MAX(version) FROM schema_version", [], |r| r.get(0))?;
    assert_eq!(v, target_version());
    let jobs = repo.get_all_jobs()?;
    assert_eq!(jobs.len(), 1);
    assert_eq!(jobs[0].same_video_as, None);
    Ok(())
}
