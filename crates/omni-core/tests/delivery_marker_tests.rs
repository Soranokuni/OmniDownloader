//! The delivered marker (plan P1.22): a crash after the rename into the
//! watchfolder must finish the job as delivered, never requeue it into a second
//! copy on air. Real SQLite files and real files on disk.

use std::path::{Path, PathBuf};

use chrono::{Duration, Utc};
use omni_core::models::{JobStage, JobStatus, NewJob};
use omni_core::repository::{Repository, DEFAULT_DEDUP_WINDOW_HOURS};
use tempfile::TempDir;

const SHA: &str = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";
const OWNER: &str = "newsroom1:100:0";
const HOST: &str = "newsroom1";

struct Fixture {
    dir: TempDir,
    repo: Repository,
}

impl Fixture {
    fn new() -> Self {
        let dir = TempDir::new().unwrap();
        let repo = Repository::new(dir.path().join("omni.db")).unwrap();
        std::fs::create_dir_all(dir.path().join("watchfolder")).unwrap();
        Self { dir, repo }
    }

    fn watchfolder(&self) -> PathBuf {
        self.dir.path().join("watchfolder")
    }

    fn queue(&self, n: u32) -> i64 {
        self.repo
            .enqueue(
                &NewJob::new(format!("https://example.invalid/v{n}"), format!("{n}_ANNA_TEST"), "ANNA"),
                DEFAULT_DEDUP_WINDOW_HOURS,
            )
            .unwrap()
            .job_id()
    }

    /// A job leased by OWNER and sitting at DELIVER.
    fn at_deliver(&self, n: u32) -> i64 {
        let id = self.queue(n);
        assert_eq!(self.repo.lease_job(OWNER, 3600).unwrap().expect("leased").id, id);
        assert!(self.repo.set_stage(id, OWNER, JobStage::Deliver).unwrap());
        id
    }

    /// A held job, approved and leased for its delivery.
    fn approved_at_deliver(&self, n: u32) -> i64 {
        let id = self.queue(n);
        assert_eq!(self.repo.lease_job(OWNER, 3600).unwrap().expect("leased").id, id);
        let held_until = Utc::now() + Duration::hours(24);
        assert!(self.repo.hold_output(id, OWNER, "temp/held/x/clip.mxf", 1000, SHA, Some(12.5), held_until).unwrap());
        assert!(self.repo.finish(id, OWNER, JobStatus::AwaitingApproval, None, None, None).unwrap());
        assert!(self.repo.approve_held(id, SHA, "desk 1").unwrap());
        assert_eq!(self.repo.lease_approved_held_job(OWNER, 3600).unwrap().expect("leased").id, id);
        assert!(self.repo.set_stage(id, OWNER, JobStage::Deliver).unwrap());
        id
    }

    /// A delivered file of `bytes` bytes under its final name, as a rename leaves it.
    fn delivered_file(&self, name: &str, bytes: usize) -> PathBuf {
        let p = self.watchfolder().join(name);
        std::fs::write(&p, vec![7u8; bytes]).unwrap();
        p
    }

    fn marker(&self, id: i64) -> (Option<String>, Option<i64>) {
        let conn = rusqlite::Connection::open(self.dir.path().join("omni.db")).unwrap();
        conn.query_row("SELECT delivering_to, delivering_bytes FROM queue WHERE id = ?", [id], |r| {
            Ok((r.get(0)?, r.get(1)?))
        })
        .unwrap()
    }

    fn events(&self, id: i64) -> Vec<(String, String)> {
        self.repo
            .get_job_events(id, 100)
            .unwrap()
            .into_iter()
            .map(|e| (e.level, e.message))
            .collect()
    }

    fn audit_count(&self, like: &str) -> i64 {
        let conn = rusqlite::Connection::open(self.dir.path().join("omni.db")).unwrap();
        conn.query_row("SELECT COUNT(*) FROM audit_logs WHERE message LIKE ?", [like], |r| r.get(0)).unwrap()
    }

    fn files_in_watchfolder(&self) -> usize {
        std::fs::read_dir(self.watchfolder()).unwrap().count()
    }
}

fn path_str(p: &Path) -> String {
    p.to_string_lossy().into_owned()
}

#[test]
fn a_crash_after_the_rename_finishes_the_job_as_delivered_and_never_requeues_it() {
    let fx = Fixture::new();
    let id = fx.at_deliver(1);
    let file = fx.delivered_file("1_ANNA_TEST.mxf", 4096);
    // What the pipeline writes right before the rename; then the process dies:
    // no set_delivered_file, no finish.
    assert!(fx.repo.mark_delivering(id, OWNER, &path_str(&file), 4096).unwrap());

    let requeued = fx.repo.recover_on_startup(HOST).unwrap();

    assert_eq!(requeued, 0, "a delivered job was requeued");
    let job = fx.repo.get_job(id).unwrap().unwrap();
    assert_eq!(job.status, JobStatus::Completed);
    assert_eq!(job.file_path.as_deref(), Some(path_str(&file).as_str()));
    assert_eq!(job.lease_owner, None);
    assert_eq!(fx.marker(id), (None, None), "the marker outlived the job");
    let events = fx.events(id);
    assert!(
        events.iter().any(|(_, m)| m == "Recovered after a restart: already delivered to the watchfolder as 1_ANNA_TEST.mxf; archive skipped"),
        "{events:?}"
    );
    assert_eq!(fx.audit_count("Job % restart after the rename%1_ANNA_TEST.mxf%"), 1);
    assert!(fx.repo.lease_job("newsroom1:100:1", 60).unwrap().is_none(), "the job is leasable again");
    assert_eq!(fx.files_in_watchfolder(), 1, "exactly one file must be in the watchfolder");
    assert_eq!(std::fs::metadata(&file).unwrap().len(), 4096, "the delivered file was touched");
}

#[test]
fn a_crash_between_the_recorded_file_and_the_finish_is_still_a_delivery() {
    let fx = Fixture::new();
    let id = fx.at_deliver(2);
    let file = fx.delivered_file("2_ANNA_TEST.mxf", 2048);
    assert!(fx.repo.mark_delivering(id, OWNER, &path_str(&file), 2048).unwrap());
    // Archive is off, so the stage stays DELIVER: before P1.22 this requeued.
    assert!(fx.repo.set_delivered_file(id, OWNER, &path_str(&file), 12.5).unwrap());

    assert_eq!(fx.repo.recover_on_startup(HOST).unwrap(), 0);

    assert_eq!(fx.repo.get_job(id).unwrap().unwrap().status, JobStatus::Completed);
    assert_eq!(fx.files_in_watchfolder(), 1);
}

/// P17.68: a marker whose file the watchfolder answers it does not have. The
/// crash may have come before the rename, or after it with Dalet taking the file:
/// nobody can tell, so the job goes to review for MCR to check Dalet, as the
/// waited path does (P11.2a), and is never requeued into a second copy on air.
#[test]
fn a_marker_with_no_file_at_that_path_goes_to_review_to_check_dalet_not_requeued() {
    let fx = Fixture::new();
    let id = fx.at_deliver(3);
    // Only the staging file is there (the rename did not happen, or Dalet took the file).
    std::fs::write(fx.watchfolder().join(".3_ANNA_TEST.mxf.tmp"), b"partial").unwrap();
    let target = fx.watchfolder().join("3_ANNA_TEST.mxf");
    assert!(fx.repo.mark_delivering(id, OWNER, &path_str(&target), 4096).unwrap());
    let attempts = fx.repo.get_job(id).unwrap().unwrap().attempts;

    let report = fx.repo.recover_on_startup_report(HOST).unwrap();
    assert_eq!((report.found, report.requeued, report.reviewed, report.finished), (1, 0, 1, 0), "{report:?}");

    let job = fx.repo.get_job(id).unwrap().unwrap();
    assert_eq!(job.status, JobStatus::RequiresReview, "requeued: a second copy could go on air");
    assert_eq!(job.error_code.as_deref(), Some("DELIVERY_UNCONFIRMED"));
    let msg = "The delivery of 3_ANNA_TEST.mxf was interrupted and the file is not in the watchfolder now. Check Dalet for 3_ANNA_TEST.mxf before retrying";
    assert_eq!(job.error_message.as_deref(), Some(msg));
    assert_eq!((job.lease_owner, job.attempts, job.file_path, job.delivery_wait), (None, attempts, None, false));
    assert_eq!(fx.marker(id), (Some(path_str(&target)), Some(4096)), "the marker MCR needs was cleared");
    let events = fx.events(id);
    assert!(events.iter().any(|(l, m)| l == "ERROR" && m == msg), "{events:?}");
    assert!(events.iter().all(|(_, m)| !m.contains("requeued")), "{events:?}");
    assert_eq!(fx.audit_count("Job % the daemon restarted while delivering 3_ANNA_TEST.mxf; sent to review, not requeued"), 1);
    assert!(fx.repo.lease_job("newsroom1:100:1", 60).unwrap().is_none(), "the job runs again on its own");
}

#[test]
fn a_file_of_the_wrong_size_is_not_claimed_and_the_job_is_requeued_with_a_warning() {
    let fx = Fixture::new();
    let id = fx.at_deliver(4);
    // Somebody else's file under that name, a different length.
    let other = fx.delivered_file("4_ANNA_TEST.mxf", 100);
    assert!(fx.repo.mark_delivering(id, OWNER, &path_str(&other), 4096).unwrap());

    assert_eq!(fx.repo.recover_on_startup(HOST).unwrap(), 1);

    assert_eq!(fx.repo.get_job(id).unwrap().unwrap().status, JobStatus::Pending);
    let events = fx.events(id);
    let warn = events
        .iter()
        .find(|(l, m)| l == "WARN" && m.contains("100 bytes") && m.contains("4096"))
        .unwrap_or_else(|| panic!("no size warning in {events:?}"));
    assert!(warn.1.contains("4_ANNA_TEST.mxf"));
    assert_eq!(std::fs::metadata(&other).unwrap().len(), 100, "the other file was touched");
}

/// P11.2b: the share cannot say whether the rename landed. The job neither goes
/// to review nor runs again from its link: it waits for the watchfolder with its
/// marker, and the delivery after the wait asks the marker first.
#[test]
fn an_unreachable_watchfolder_at_start_up_makes_the_job_wait_for_it_with_its_marker() {
    let fx = Fixture::new();
    let id = fx.at_deliver(5);
    // The folder itself cannot be read (an unplugged share): "not found" proves nothing.
    let gone = fx.dir.path().join("share-that-is-down").join("5_ANNA_TEST.mxf");
    assert!(fx.repo.mark_delivering(id, OWNER, &path_str(&gone), 4096).unwrap());
    let attempts = fx.repo.get_job(id).unwrap().unwrap().attempts;

    assert_eq!(fx.repo.recover_on_startup(HOST).unwrap(), 1, "back in the queue, waiting");

    let job = fx.repo.get_job(id).unwrap().unwrap();
    assert_ne!(job.status, JobStatus::RequiresReview);
    assert_eq!((job.status, job.stage), (JobStatus::Pending, JobStage::Queued));
    assert!(job.delivery_wait, "requeued to run from its link: a second copy could go on air");
    assert_eq!(job.lease_owner, None);
    assert_eq!(job.attempts, attempts, "the wait spent or gave back an attempt");
    assert_eq!((job.ready_path.as_deref(), job.ready_at), (None, None), "the crashed run's workspace was trusted");
    assert!(job.not_before.is_some_and(|nb| nb > Utc::now() + Duration::seconds(20)));
    assert_eq!(job.error_code.as_deref(), Some("DELIVERY_FAILED"));
    let line = "The daemon restarted while delivering 5_ANNA_TEST.mxf; waiting for the watchfolder to answer";
    assert_eq!(job.error_message.as_deref(), Some(line));
    assert_eq!(fx.marker(id), (Some(path_str(&gone)), Some(4096)), "the marker the wait asks first was cleared");
    let events = fx.events(id);
    assert_eq!(events.iter().filter(|(l, m)| l == "WARN" && m == line).count(), 1, "{events:?}");
    assert_eq!(fx.audit_count("Job % restarted while delivering 5_ANNA_TEST.mxf; waiting for the watchfolder%"), 1);
    // Waiting, not leasable before its delay, and never by the scope that takes new work only.
    assert!(fx.repo.lease_job("newsroom1:100:1", 60).unwrap().is_none(), "leased before its 30 s");
}

#[test]
fn without_a_marker_a_deliver_stage_job_is_requeued_as_before() {
    let fx = Fixture::new();
    let id = fx.at_deliver(6);
    fx.delivered_file("6_ANNA_TEST.mxf", 10);

    assert_eq!(fx.repo.recover_on_startup(HOST).unwrap(), 1);

    assert_eq!(fx.repo.get_job(id).unwrap().unwrap().status, JobStatus::Pending);
}

#[test]
fn the_held_approval_delivery_recovers_from_the_same_crash() {
    let fx = Fixture::new();
    let id = fx.approved_at_deliver(7);
    let file = fx.delivered_file("7_ANNA_TEST.mxf", 3000);
    // Crash after the rename, before record_held_delivery.
    assert!(fx.repo.mark_delivering(id, OWNER, &path_str(&file), 3000).unwrap());

    assert_eq!(fx.repo.recover_on_startup(HOST).unwrap(), 0);

    let job = fx.repo.get_job(id).unwrap().unwrap();
    assert_eq!(job.status, JobStatus::Completed);
    assert_eq!(job.file_path.as_deref(), Some(path_str(&file).as_str()));
    let held = fx.repo.get_held(id).unwrap().unwrap();
    assert_eq!(held.decision.as_deref(), Some("delivered"), "the held row stayed approved and would deliver again");
    assert_eq!(held.delivered_path.as_deref(), Some(path_str(&file).as_str()));
    assert!(fx.repo.lease_job("newsroom1:100:1", 60).unwrap().is_none());
    assert_eq!(fx.files_in_watchfolder(), 1);
}

#[test]
fn the_held_delivery_crashed_after_its_record_is_recovered_too() {
    let fx = Fixture::new();
    let id = fx.approved_at_deliver(8);
    let file = fx.delivered_file("8_ANNA_TEST.mxf", 3000);
    assert!(fx.repo.mark_delivering(id, OWNER, &path_str(&file), 3000).unwrap());
    assert!(fx.repo.record_held_delivery(id, OWNER, &path_str(&file), 12.5).unwrap());

    assert_eq!(fx.repo.recover_on_startup(HOST).unwrap(), 0);

    assert_eq!(fx.repo.get_job(id).unwrap().unwrap().status, JobStatus::Completed);
    assert_eq!(fx.repo.get_held(id).unwrap().unwrap().decision.as_deref(), Some("delivered"));
}

/// P17.68: an approved held delivery cut with its file not in the watchfolder
/// goes to review like any other, the held row untouched; neither the job nor
/// the approved delivery runs again on its own.
#[test]
fn a_held_delivery_with_no_file_goes_to_review_with_its_approval_kept() {
    let fx = Fixture::new();
    let id = fx.approved_at_deliver(9);
    let target = fx.watchfolder().join("9_ANNA_TEST.mxf");
    assert!(fx.repo.mark_delivering(id, OWNER, &path_str(&target), 3000).unwrap());

    assert_eq!(fx.repo.recover_on_startup(HOST).unwrap(), 0, "requeued");

    let job = fx.repo.get_job(id).unwrap().unwrap();
    assert_eq!((job.status, job.error_code.as_deref()), (JobStatus::RequiresReview, Some("DELIVERY_UNCONFIRMED")));
    assert_eq!(fx.repo.get_held(id).unwrap().unwrap().decision.as_deref(), Some("approved"));
    assert!(fx.repo.lease_approved_held_job("newsroom1:100:1", 60).unwrap().is_none(), "delivered again on its own");
}

#[test]
fn only_the_lease_holder_can_write_the_marker() {
    let fx = Fixture::new();
    let id = fx.at_deliver(10);
    assert!(!fx.repo.mark_delivering(id, "other-host:1:0", "C:/x/10.mxf", 5).unwrap(), "a stranger wrote the marker");
    assert_eq!(fx.marker(id), (None, None));
    assert!(fx.repo.mark_delivering(id, OWNER, "C:/x/10.mxf", 5).unwrap());
    assert_eq!(fx.marker(id), (Some("C:/x/10.mxf".to_string()), Some(5)));

    // After a finish the lease is gone: refused, and the marker is cleared.
    assert!(fx.repo.finish(id, OWNER, JobStatus::Completed, None, None, Some("C:/x/10.mxf")).unwrap());
    assert_eq!(fx.marker(id), (None, None), "finish left the marker behind");
    assert!(!fx.repo.mark_delivering(id, OWNER, "C:/x/10.mxf", 5).unwrap());
}

#[test]
fn a_normal_finish_of_a_held_delivery_clears_the_marker() {
    let fx = Fixture::new();
    let id = fx.approved_at_deliver(11);
    let file = fx.delivered_file("11_ANNA_TEST.mxf", 50);
    assert!(fx.repo.mark_delivering(id, OWNER, &path_str(&file), 50).unwrap());
    assert!(fx.repo.record_held_delivery(id, OWNER, &path_str(&file), 1.0).unwrap());
    assert!(fx.marker(id).0.is_some(), "the marker must survive until the finish");
    assert!(fx.repo.finish_held_delivery(id, OWNER).unwrap());
    assert_eq!(fx.marker(id), (None, None));
}

#[test]
fn the_reaper_finishes_a_job_by_marker_and_a_new_lease_clears_a_stale_one() {
    let fx = Fixture::new();
    let id = fx.queue(12);
    // A lease that has already run out, with the marker and a matching file:
    // delivered, so finished, never requeued into a second copy (P17.6).
    assert_eq!(fx.repo.lease_job(OWNER, -5).unwrap().expect("leased").id, id);
    let file = fx.delivered_file("12_ANNA_TEST.mxf", 64);
    assert!(fx.repo.mark_delivering(id, OWNER, &path_str(&file), 64).unwrap());

    assert_eq!(fx.repo.reap_expired_leases().unwrap(), (0, 0));
    let job = fx.repo.get_job(id).unwrap().unwrap();
    assert_eq!(job.status, JobStatus::Completed, "a delivered video was requeued by the reaper");
    assert_eq!(job.file_path.as_deref(), Some(path_str(&file).as_str()));
    assert_eq!(fx.files_in_watchfolder(), 1);

    // The marker's file is not there and the folder answers: Dalet may have taken it,
    // so review for MCR to check Dalet, never a requeue (P17.68). After MCR's retry,
    // the next lease clears the stale marker.
    let id = fx.queue(14);
    assert_eq!(fx.repo.lease_job(OWNER, -5).unwrap().expect("leased").id, id);
    let gone = fx.watchfolder().join("14_ANNA_TEST.mxf");
    assert!(fx.repo.mark_delivering(id, OWNER, &path_str(&gone), 64).unwrap());

    assert_eq!(fx.repo.reap_expired_leases().unwrap(), (0, 1));
    let job = fx.repo.get_job(id).unwrap().unwrap();
    assert_eq!((job.status, job.error_code.as_deref()), (JobStatus::RequiresReview, Some("DELIVERY_UNCONFIRMED")));
    assert!(fx.repo.lease_job("newsroom1:100:2", 60).unwrap().is_none(), "requeued by the reaper");

    assert!(fx.repo.retry_job(id, None).unwrap());
    assert_eq!(fx.repo.lease_job("newsroom1:100:2", 60).unwrap().expect("leased again").id, id);
    assert_eq!(fx.marker(id), (None, None), "a stale marker survived a new lease");
}

#[test]
fn a_recorded_delivery_is_delivered_even_when_mcr_already_took_the_file() {
    let fx = Fixture::new();
    let id = fx.at_deliver(13);
    let file = fx.delivered_file("13_ANNA_TEST.mxf", 777);
    assert!(fx.repo.mark_delivering(id, OWNER, &path_str(&file), 777).unwrap());
    assert!(fx.repo.set_delivered_file(id, OWNER, &path_str(&file), 12.5).unwrap());
    // MCR moves the file into Dalet by hand before the daemon comes back.
    std::fs::remove_file(&file).unwrap();

    assert_eq!(fx.repo.recover_on_startup(HOST).unwrap(), 0, "a delivered job was requeued");

    let job = fx.repo.get_job(id).unwrap().unwrap();
    assert_eq!(job.status, JobStatus::Completed);
    assert_eq!(job.file_path.as_deref(), Some(path_str(&file).as_str()));
    let events = fx.events(id);
    assert!(
        events.iter().any(|(_, m)| m == "Recovered after a restart: already delivered as 13_ANNA_TEST.mxf; archive skipped"),
        "{events:?}"
    );
    assert_eq!(fx.files_in_watchfolder(), 0);
    assert!(fx.repo.lease_job("newsroom1:100:1", 60).unwrap().is_none());
}

#[test]
fn a_recorded_held_delivery_is_delivered_even_when_the_file_is_gone() {
    let fx = Fixture::new();
    let id = fx.approved_at_deliver(14);
    let file = fx.delivered_file("14_ANNA_TEST.mxf", 900);
    assert!(fx.repo.mark_delivering(id, OWNER, &path_str(&file), 900).unwrap());
    assert!(fx.repo.record_held_delivery(id, OWNER, &path_str(&file), 12.5).unwrap());
    std::fs::remove_file(&file).unwrap();

    assert_eq!(fx.repo.recover_on_startup(HOST).unwrap(), 0);

    assert_eq!(fx.repo.get_job(id).unwrap().unwrap().status, JobStatus::Completed);
    assert_eq!(fx.repo.get_held(id).unwrap().unwrap().decision.as_deref(), Some("delivered"));
    assert!(fx.repo.lease_job("newsroom1:100:1", 60).unwrap().is_none());
}

#[test]
fn an_earlier_attempts_recorded_path_never_counts_for_a_later_attempt() {
    let fx = Fixture::new();
    let id = fx.at_deliver(15);
    let file = fx.delivered_file("15_ANNA_TEST.mxf", 500);
    // Attempt 1 delivered and recorded the path, then the job failed and MCR retried it.
    assert!(fx.repo.mark_delivering(id, OWNER, &path_str(&file), 500).unwrap());
    assert!(fx.repo.set_delivered_file(id, OWNER, &path_str(&file), 1.0).unwrap());
    assert!(fx.repo.finish(id, OWNER, JobStatus::Failed, Some("X"), Some("later failure"), None).unwrap());
    assert!(fx.repo.retry_job(id, None).unwrap());
    // Dalet took that file, so the name is free again.
    std::fs::remove_file(&file).unwrap();

    // Attempt 2: a new lease, then a crash before the marker is even written.
    assert_eq!(fx.repo.lease_job(OWNER, 3600).unwrap().expect("leased").id, id);
    assert!(fx.repo.set_stage(id, OWNER, JobStage::Deliver).unwrap());
    assert_eq!(fx.repo.recover_on_startup(HOST).unwrap(), 1, "a stale file_path counted as a delivery");
    assert_eq!(fx.repo.get_job(id).unwrap().unwrap().status, JobStatus::Pending);

    // Attempt 3: the marker is written for the very same path, then the crash comes
    // before the rename. The old "recorded" state must not survive the new marker:
    // not delivered, but review to check Dalet (P17.68), not a requeue.
    assert_eq!(fx.repo.lease_job(OWNER, 3600).unwrap().expect("leased").id, id);
    assert!(fx.repo.mark_delivering(id, OWNER, &path_str(&file), 500).unwrap());
    assert_eq!(fx.repo.recover_on_startup(HOST).unwrap(), 0);
    let job = fx.repo.get_job(id).unwrap().unwrap();
    assert_eq!(job.status, JobStatus::RequiresReview, "an earlier attempt's record counted");
    assert_eq!(job.error_code.as_deref(), Some("DELIVERY_UNCONFIRMED"));
}

#[test]
fn recording_a_different_path_than_the_marker_does_not_count_as_recorded() {
    let fx = Fixture::new();
    let id = fx.at_deliver(16);
    let target = fx.watchfolder().join("16_ANNA_TEST.mxf");
    assert!(fx.repo.mark_delivering(id, OWNER, &path_str(&target), 100).unwrap());
    assert!(fx.repo.set_delivered_file(id, OWNER, "C:/elsewhere/16.mxf", 1.0).unwrap());
    // No file at the marker's path: the file check applies; not delivered, so
    // review to check Dalet (P17.68).
    assert_eq!(fx.repo.recover_on_startup(HOST).unwrap(), 0);
    let job = fx.repo.get_job(id).unwrap().unwrap();
    assert_eq!((job.status, job.error_code.as_deref()), (JobStatus::RequiresReview, Some("DELIVERY_UNCONFIRMED")));
}

#[test]
fn the_held_sweep_removes_the_directory_of_a_job_recovered_as_delivered() {
    let fx = Fixture::new();
    let id = fx.approved_at_deliver(17);
    let temp = fx.dir.path().join("temp");
    let held = omni_core::held::held_dir(&temp, id);
    std::fs::create_dir_all(&held).unwrap();
    std::fs::write(held.join("17_ANNA_TEST.mxf"), b"held copy").unwrap();
    let file = fx.delivered_file("17_ANNA_TEST.mxf", 300);
    assert!(fx.repo.mark_delivering(id, OWNER, &path_str(&file), 300).unwrap());
    assert!(fx.repo.record_held_delivery(id, OWNER, &path_str(&file), 1.0).unwrap());
    assert_eq!(fx.repo.recover_on_startup(HOST).unwrap(), 0);
    assert!(held.exists(), "recovery itself must not delete anything");

    let report = omni_core::held::sweep(&fx.repo, &temp, Utc::now()).unwrap();

    assert!(!held.exists(), "the existing sweep left the held directory of a delivered job");
    assert_eq!(report.dirs_removed, 1);
}

/// P18.3: a video delivered into a per-journalist day folder is found by the
/// restart's marker check at the full path it was renamed to, and the job
/// finishes with that path (the desk's «Άνοιγμα» and «check Dalet» read it).
#[test]
fn a_crash_after_the_rename_into_a_day_folder_finishes_the_job_with_the_full_path() {
    let fx = Fixture::new();
    let id = fx.at_deliver(18);
    let day = fx.watchfolder().join("ANNA_2026-12-09");
    std::fs::create_dir_all(&day).unwrap();
    let file = day.join("18_ANNA_TEST.mxf");
    std::fs::write(&file, vec![7u8; 512]).unwrap();
    assert!(fx.repo.mark_delivering(id, OWNER, &path_str(&file), 512).unwrap());

    assert_eq!(fx.repo.recover_on_startup(HOST).unwrap(), 0, "a video in a day folder was requeued");

    let job = fx.repo.get_job(id).unwrap().unwrap();
    assert_eq!(job.status, JobStatus::Completed);
    assert_eq!(job.file_path.as_deref(), Some(path_str(&file).as_str()));
    assert_eq!(std::fs::metadata(&file).unwrap().len(), 512, "the delivered file was touched");
}

/// P18.3: MCR moved the files to Dalet by hand and removed the empty day
/// folder. The watchfolder above it answers, so the file is gone, not the share
/// down: review to check Dalet, never an endless wait for a share that is up.
/// A missing folder that is not a day folder still reads as a share that is down
/// (`an_unreachable_watchfolder_at_start_up_makes_the_job_wait_for_it_with_its_marker`).
#[test]
fn a_removed_day_folder_reads_as_a_missing_file_not_a_share_that_is_down() {
    let fx = Fixture::new();
    let id = fx.at_deliver(19);
    let gone = fx.watchfolder().join("ANNA_2026-12-09").join("19_ANNA_TEST.mxf");
    assert!(fx.repo.mark_delivering(id, OWNER, &path_str(&gone), 4096).unwrap());

    let report = fx.repo.recover_on_startup_report(HOST).unwrap();
    assert_eq!((report.requeued, report.reviewed), (0, 1), "{report:?}");
    let job = fx.repo.get_job(id).unwrap().unwrap();
    assert_eq!((job.status, job.error_code.as_deref()), (JobStatus::RequiresReview, Some("DELIVERY_UNCONFIRMED")));
    assert!(!job.delivery_wait, "it waits for a watchfolder that answers");
}

/// P21.1: a video delivered into a mail's folder inside a day folder is found by
/// the restart's marker check at its full path; the job finishes with it.
#[test]
fn a_crash_after_the_rename_into_a_mail_folder_finishes_the_job_with_the_full_path() {
    let fx = Fixture::new();
    let id = fx.at_deliver(20);
    let mail = fx.watchfolder().join("ANNA_2026-12-09").join("01_X");
    std::fs::create_dir_all(&mail).unwrap();
    let file = mail.join("20_ANNA_TEST.mxf");
    std::fs::write(&file, vec![7u8; 512]).unwrap();
    assert!(fx.repo.mark_delivering(id, OWNER, &path_str(&file), 512).unwrap());

    assert_eq!(fx.repo.recover_on_startup(HOST).unwrap(), 0, "a video in a mail folder was requeued");

    let job = fx.repo.get_job(id).unwrap().unwrap();
    assert_eq!(job.status, JobStatus::Completed);
    assert_eq!(job.file_path.as_deref(), Some(path_str(&file).as_str()));
    assert_eq!(std::fs::metadata(&file).unwrap().len(), 512, "the delivered file was touched");
}

/// P21.1: MCR removed an emptied mail folder (its day folder still there), or
/// the whole day folder with it: the folder above answers, so the file is gone,
/// not the share down. Negative control: the mail-folder level removed from
/// `folder_answers` → the job waits for a share that is up.
#[test]
fn a_removed_mail_folder_reads_as_a_missing_file_with_or_without_its_day_folder() {
    let fx = Fixture::new();
    std::fs::create_dir_all(fx.watchfolder().join("ANNA_2026-12-09")).unwrap();
    let cases = [
        (21, fx.watchfolder().join("ANNA_2026-12-09").join("01_X").join("21_ANNA_TEST.mxf")),
        (22, fx.watchfolder().join("ANNA_2026-12-10").join("02_X").join("22_ANNA_TEST.mxf")),
    ];
    for (n, gone) in cases {
        let id = fx.at_deliver(n);
        assert!(fx.repo.mark_delivering(id, OWNER, &path_str(&gone), 4096).unwrap());

        let report = fx.repo.recover_on_startup_report(HOST).unwrap();
        assert_eq!((report.requeued, report.reviewed), (0, 1), "{gone:?}: {report:?}");
        let job = fx.repo.get_job(id).unwrap().unwrap();
        assert_eq!((job.status, job.error_code.as_deref()), (JobStatus::RequiresReview, Some("DELIVERY_UNCONFIRMED")), "{gone:?}");
        assert!(!job.delivery_wait, "{gone:?}: it waits for a watchfolder that answers");
    }
}

/// P21.1: only a mail folder's name inside a day folder's name is walked up
/// through; any other missing folder still reads as a share that may be down.
#[test]
fn a_removed_folder_that_is_not_a_mail_folder_is_not_taken_as_missing() {
    let fx = Fixture::new();
    std::fs::create_dir_all(fx.watchfolder().join("ANNA_2026-12-09")).unwrap();
    let cases = [
        (23, fx.watchfolder().join("ANNA_2026-12-09").join("notamail").join("23_ANNA_TEST.mxf")),
        (24, fx.watchfolder().join("01_X").join("24_ANNA_TEST.mxf")),
    ];
    for (n, gone) in cases {
        let id = fx.at_deliver(n);
        assert!(fx.repo.mark_delivering(id, OWNER, &path_str(&gone), 4096).unwrap());
        let report = fx.repo.recover_on_startup_report(HOST).unwrap();
        assert_eq!(report.reviewed, 0, "{gone:?}: {report:?}");
    }
}
