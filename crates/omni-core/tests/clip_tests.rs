//! A long video that waits for the desk (P23.3): the row it becomes, who may
//! decide it, and what the other job actions do with it.

use omni_core::clip::{ClipDecision, Cut};
use omni_core::models::{Job, JobStatus, NewJob, ProcessedMail};
use omni_core::repository::{Repository, RunAgain, DEFAULT_DEDUP_WINDOW_HOURS};

const OWNER: &str = "host:1:0";
const URL: &str = "https://site.example/long";
const MAX_MS: i64 = 3 * 3600 * 1000;

fn repo() -> (tempfile::TempDir, Repository) {
    let dir = tempfile::tempdir().unwrap();
    let repo = Repository::new(dir.path().join("omni.db")).unwrap();
    (dir, repo)
}

fn running(repo: &Repository, mail: Option<&str>) -> i64 {
    let mut new = NewJob::new(URL, "1_SEED_LONG", "SEED");
    new.email_message_id = mail.map(str::to_string);
    let id = repo.enqueue(&new, DEFAULT_DEDUP_WINDOW_HOURS).unwrap().job_id();
    assert!(repo.lease_job_by_id(id, OWNER, 120).unwrap());
    id
}

fn waiting(repo: &Repository) -> i64 {
    let id = running(repo, None);
    assert!(repo.wait_for_clip(id, OWNER, Some("source.mp4"), 2820.5, "The video is 47 min long").unwrap());
    id
}

fn get(repo: &Repository, id: i64) -> Job {
    repo.get_job(id).unwrap().unwrap()
}

fn piece(in_ms: i64, out_ms: i64) -> ClipDecision {
    ClipDecision::Piece(Cut::new(in_ms, out_ms, MAX_MS).unwrap())
}

type Clip<'a> = (Option<&'a str>, Option<i64>, Option<i64>, Option<&'a str>, Option<f64>);

fn clip(j: &Job) -> Clip<'_> {
    (j.clip_state.as_deref(), j.clip_in_ms, j.clip_out_ms, j.clip_source.as_deref(), j.source_secs)
}

const NOTHING: Clip<'static> = (None, None, None, None, None);

#[test]
fn a_long_video_waits_for_a_person_and_is_no_failure() {
    let (_dir, repo) = repo();
    let id = waiting(&repo);
    let j = get(&repo, id);
    assert_eq!((j.status, j.error_code.as_deref()), (JobStatus::RequiresReview, Some("LONG_VIDEO")));
    assert_eq!(clip(&j), (Some("wait"), None, None, Some("source.mp4"), Some(2820.5)));
    assert_eq!(j.first_error_code, None, "it would count as a job that failed first");
    assert!(repo.owns_lease(id, OWNER).is_ok_and(|own| !own), "the lease is released");
    assert!(repo.jobs_waiting_for_person().unwrap().iter().any(|w| w.id == id));
    let events = repo.get_job_events(id, 50).unwrap();
    assert!(events.iter().any(|e| e.level == "INFO" && e.message.contains("47 min")));
    assert!(events.iter().all(|e| e.level != "ERROR"));
    // Nothing takes it back to the queue on its own.
    let day = chrono::Duration::hours(24);
    for codes in [omni_core::second_chance::SECOND_CHANCE_SITE_CODES, &["LOGIN_REQUIRED", "NETWORK"]] {
        assert!(repo.second_chance(codes, None, day, "ytdlp:1", "x").unwrap().is_empty());
    }
    assert!(repo.lease_job("host:1:1", 60).unwrap().is_none());
}

/// Negative control: without the lease guard this row is written over a cancel.
#[test]
fn a_worker_that_lost_its_lease_writes_nothing() {
    let (_dir, repo) = repo();
    let id = running(&repo, None);
    assert!(!repo.wait_for_clip(id, "host:9:9", Some("source.mp4"), 2820.0, "long").unwrap());
    assert_eq!((get(&repo, id).status, clip(&get(&repo, id))), (JobStatus::Running, NOTHING));
    repo.cancel_job(id).unwrap();
    assert!(!repo.wait_for_clip(id, OWNER, Some("source.mp4"), 2820.0, "long").unwrap());
    assert_eq!((get(&repo, id).status, clip(&get(&repo, id))), (JobStatus::Cancelled, NOTHING));
}

#[test]
fn only_the_first_of_two_people_decides() {
    let (_dir, repo) = repo();
    let id = waiting(&repo);
    assert!(repo.decide_clip(id, piece(750_000, 945_000), "anna").unwrap());
    assert!(!repo.decide_clip(id, ClipDecision::Whole, "nikos").unwrap());
    let j = get(&repo, id);
    assert_eq!((j.status, j.attempts, j.error_code.as_deref()), (JobStatus::Pending, 0, None));
    assert_eq!(clip(&j), (Some("cut"), Some(750_000), Some(945_000), Some("source.mp4"), Some(2820.5)));
    assert!(j.human_touched);
    let audit = repo.get_recent_audit_logs(20).unwrap();
    assert!(audit.iter().any(|a| a.message.contains("anna") && a.message.contains("750.00") && a.message.contains("945.00")));
    assert!(!audit.iter().any(|a| a.message.contains("nikos")));
}

#[test]
fn only_a_visible_job_that_waits_can_be_decided() {
    let (_dir, repo) = repo();
    let id = running(&repo, None);
    assert!(!repo.decide_clip(id, ClipDecision::Whole, "anna").unwrap(), "running");
    assert!(repo.wait_for_clip(id, OWNER, None, 2820.0, "long").unwrap());
    repo.remove_job(id).unwrap();
    assert!(!repo.decide_clip(id, ClipDecision::Whole, "anna").unwrap(), "removed");
    assert!(repo.restore_job(id).unwrap());
    assert!(repo.decide_clip(id, ClipDecision::Whole, "anna").unwrap(), "restored: it waits as before");
    assert!(!repo.decide_clip(999, ClipDecision::Whole, "anna").unwrap());

    let other = {
        let new = NewJob::new("https://site.example/done", "2_SEED_LONG", "SEED");
        let id = repo.enqueue(&new, DEFAULT_DEDUP_WINDOW_HOURS).unwrap().job_id();
        assert!(repo.lease_job_by_id(id, OWNER, 120).unwrap());
        assert!(repo.wait_for_clip(id, OWNER, None, 2820.0, "long").unwrap());
        id
    };
    repo.mark_job_done(other, "anna").unwrap();
    assert!(!repo.decide_clip(other, ClipDecision::Whole, "nikos").unwrap(), "put into Dalet by hand");
    assert_eq!(get(&repo, other).status, JobStatus::CompletedManual);
}

#[test]
fn a_plain_retry_keeps_the_choice_and_a_new_link_drops_it() {
    let (_dir, repo) = repo();
    let id = waiting(&repo);
    assert!(repo.decide_clip(id, piece(1000, 5000), "anna").unwrap());
    assert!(repo.lease_job_by_id(id, OWNER, 120).unwrap());
    assert!(repo.finish(id, OWNER, JobStatus::RequiresReview, Some("TRANSCODE_FAILED"), Some("x"), None).unwrap());
    assert_eq!(repo.retry_job_outcome(id, None).unwrap(), RunAgain::Queued);
    assert_eq!(clip(&get(&repo, id)), (Some("cut"), Some(1000), Some(5000), Some("source.mp4"), Some(2820.5)));
    assert_eq!(repo.retry_job_outcome(id, Some("https://site.example/other")).unwrap(), RunAgain::Queued);
    assert_eq!(clip(&get(&repo, id)), NOTHING);
}

#[test]
fn a_retry_of_an_undecided_job_asks_again() {
    let (_dir, repo) = repo();
    let id = waiting(&repo);
    assert_eq!(repo.retry_job_outcome(id, None).unwrap(), RunAgain::Queued);
    assert_eq!((get(&repo, id).status, clip(&get(&repo, id))), (JobStatus::Pending, NOTHING));
}

#[test]
fn a_new_download_of_a_delivered_piece_asks_again() {
    let (_dir, repo) = repo();
    let id = waiting(&repo);
    assert!(repo.decide_clip(id, piece(1000, 5000), "anna").unwrap());
    assert!(repo.lease_job_by_id(id, OWNER, 120).unwrap());
    assert!(repo.finish(id, OWNER, JobStatus::Completed, None, None, Some("X:/w/1.mxf")).unwrap());
    // Its own delivery is no twin of it.
    assert_eq!(repo.redownload_job_outcome(id).unwrap(), RunAgain::Queued);
    assert_eq!(clip(&get(&repo, id)), NOTHING);
}

/// A shorter file was downloaded after the choice: it waits again, without the old piece.
#[test]
fn waiting_again_drops_the_old_piece() {
    let (_dir, repo) = repo();
    let id = waiting(&repo);
    assert!(repo.decide_clip(id, piece(1000, 5000), "anna").unwrap());
    assert!(repo.lease_job_by_id(id, OWNER, 120).unwrap());
    assert!(repo.wait_for_clip(id, OWNER, None, 3.0, "shorter").unwrap());
    assert_eq!(clip(&get(&repo, id)), (Some("wait"), None, None, None, Some(3.0)));
}

/// The nightly archive leaves the mail of a waiting job on the desk, however old.
#[test]
fn the_nightly_archive_keeps_the_mail_of_a_waiting_job() {
    let (_dir, repo) = repo();
    let key = "<long@site.example>";
    repo.record_processed_mail(&ProcessedMail {
        internet_message_id: key.into(),
        outcome: "JOBS".into(),
        jobs_json: "[]".into(),
        received_at: Some(chrono::Utc::now()),
        ..Default::default()
    })
    .unwrap();
    let id = running(&repo, Some(key));
    assert!(repo.wait_for_clip(id, OWNER, None, 2820.0, "long").unwrap());
    let later = chrono::Utc::now() + chrono::Duration::days(5);
    let kept = repo.archive_finished_before_today(later, "system", |_, _| false).unwrap();
    assert_eq!(kept.kept_open, 1);
    assert!(get(&repo, id).cleared_at.is_none());
    // Once put into Dalet by hand, it goes as any other.
    repo.mark_job_done(id, "anna").unwrap();
    assert_eq!(repo.archive_finished_before_today(later, "system", |_, _| false).unwrap().kept_open, 0);
}

/// A wrong piece is not for ever: a job that ended without a delivery takes
/// another choice, and its kept source is still there for it.
#[test]
fn a_choice_can_be_made_again_after_a_cancel_or_a_failure() {
    let (dir, repo) = repo();
    let open = |id| {
        let job = get(&repo, id);
        repo.desk_extras(&[&job]).unwrap().can_choose_piece.contains(&id)
    };
    let id = waiting(&repo);
    assert!(open(id));
    assert!(repo.decide_clip(id, piece(1000, 5000), "anna").unwrap());
    assert!(!open(id), "queued");
    repo.cancel_job(id).unwrap();
    let temp = dir.path().join("temp");
    let kept = omni_core::clip::clip_dir(&temp, id).join("source.mp4");
    std::fs::create_dir_all(kept.parent().unwrap()).unwrap();
    std::fs::write(&kept, b"x").unwrap();
    omni_core::clip::sweep(&repo, &temp, std::time::SystemTime::now() + std::time::Duration::from_secs(23 * 3600));
    assert!(kept.is_file(), "the kept source went before the desk could choose again");
    assert!(open(id));
    assert!(repo.decide_clip(id, piece(2000, 6000), "anna").unwrap());
    assert_eq!(clip(&get(&repo, id)), (Some("cut"), Some(2000), Some(6000), Some("source.mp4"), Some(2820.5)));

    for status in [JobStatus::RequiresReview, JobStatus::Failed] {
        assert!(repo.lease_job_by_id(id, OWNER, 120).unwrap());
        assert!(!open(id), "running");
        assert!(!repo.decide_clip(id, ClipDecision::Whole, "anna").unwrap());
        assert!(repo.finish(id, OWNER, status, Some("TRANSCODE_FAILED"), Some("x"), None).unwrap());
        assert!(open(id), "{status:?}");
        assert!(repo.decide_clip(id, ClipDecision::Whole, "anna").unwrap());
    }
}

/// Never while a file of the run may be in Dalet, waits for the watchfolder or
/// for approval, and never for a job somebody closed or hid.
#[test]
fn no_new_choice_while_a_file_of_the_run_may_be_on_its_way() {
    let (dir, repo) = repo();
    let id = waiting(&repo);
    assert!(repo.decide_clip(id, piece(1000, 5000), "anna").unwrap());
    assert!(repo.lease_job_by_id(id, OWNER, 120).unwrap());
    assert!(repo.finish(id, OWNER, JobStatus::RequiresReview, Some("TRANSCODE_FAILED"), Some("x"), None).unwrap());
    let sql = |s: &str| rusqlite::Connection::open(dir.path().join("omni.db")).unwrap().execute(s, []).unwrap();
    let allowed = || {
        let job = get(&repo, id);
        repo.desk_extras(&[&job]).unwrap().can_choose_piece.contains(&id)
    };
    assert!(allowed());
    for (set, back) in [
        ("delivery_wait = 1", "delivery_wait = 0"),
        ("error_code = 'DELIVERY_UNCONFIRMED'", "error_code = NULL"),
        ("delivering_to = 'x.mxf'", "delivering_to = NULL"),
        ("file_path = 'x.mxf'", "file_path = NULL"),
        ("delivered_at = '2026-12-22T10:00:00Z'", "delivered_at = NULL"),
        ("done_at = '2026-12-22T10:00:00Z'", "done_at = NULL"),
        ("removed_at = '2026-12-22T10:00:00Z'", "removed_at = NULL"),
        ("lease_owner = 'host:2:0'", "lease_owner = NULL"),
        ("status = 'COMPLETED'", "status = 'REQUIRES_REVIEW'"),
        ("clip_state = NULL", "clip_state = 'cut'"),
    ] {
        sql(&format!("UPDATE queue SET {set}"));
        assert!(!allowed() && !repo.decide_clip(id, ClipDecision::Whole, "anna").unwrap(), "{set}");
        sql(&format!("UPDATE queue SET {back}"));
        assert!(allowed(), "{back}");
    }
    sql(&format!("INSERT INTO held_outputs (job_id, path, bytes, sha256, created_at, expires_at) VALUES ({id}, 'x', 1, 'x', '', '')"));
    assert!(!allowed() && !repo.decide_clip(id, ClipDecision::Whole, "anna").unwrap(), "held");
    sql("DELETE FROM held_outputs");

    // Cancelled, then the same link was sent again: two files of it would go on air.
    assert_eq!(repo.retry_job_outcome(id, None).unwrap(), RunAgain::Queued);
    repo.cancel_job(id).unwrap();
    let again = repo.enqueue(&NewJob::new(URL, "2_SEED_LONG", "SEED"), DEFAULT_DEDUP_WINDOW_HOURS).unwrap().job_id();
    assert_ne!(again, id);
    assert_eq!(repo.decide_clip_outcome(id, ClipDecision::Whole, "anna").unwrap(), RunAgain::Twin(again));
    assert_eq!(get(&repo, id).status, JobStatus::Cancelled);
}

#[test]
fn only_the_lease_holder_drops_the_kept_source_and_once() {
    let (_dir, repo) = repo();
    let id = waiting(&repo);
    assert!(repo.decide_clip(id, piece(1000, 5000), "anna").unwrap());
    assert!(repo.lease_job_by_id(id, OWNER, 120).unwrap());
    assert!(!repo.forget_kept_source(id, "host:9:9").unwrap());
    assert!(repo.forget_kept_source(id, OWNER).unwrap());
    assert!(!repo.forget_kept_source(id, OWNER).unwrap());
    assert_eq!(clip(&get(&repo, id)), (Some("cut"), Some(1000), Some(5000), None, Some(2820.5)));
}
