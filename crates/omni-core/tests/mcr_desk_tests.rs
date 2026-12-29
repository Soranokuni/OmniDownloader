//! The MCR desk lists (plan P7.1): paging, clearing finished jobs from the
//! live queue without losing them, and downloading a delivered job again.

use omni_core::models::{JobStatus, JobsFilter, JobsView, LateAfter, NewJob};
use omni_core::repository::{Repository, DEFAULT_DEDUP_WINDOW_HOURS};

fn repo() -> (tempfile::TempDir, Repository) {
    let dir = tempfile::tempdir().unwrap();
    let repo = Repository::new(dir.path().join("omni.db")).unwrap();
    (dir, repo)
}

/// Queue a job and run it to `status` the way a worker would.
fn job(repo: &Repository, n: usize, status: JobStatus) -> i64 {
    let id = repo
        .enqueue(
            &NewJob::new(format!("https://example.gr/v/{n}"), format!("{n}_PAPADAKI_STORY"), "PAPADAKI"),
            DEFAULT_DEDUP_WINDOW_HOURS,
        )
        .unwrap()
        .job_id();
    if status != JobStatus::Pending {
        let leased = repo.lease_job("host:1:0", 120).unwrap().expect("lease");
        assert_eq!(leased.id, id);
        let file = (status == JobStatus::Completed).then(|| format!("W:/watch/{n}_PAPADAKI_STORY.mxf"));
        repo.finish(id, "host:1:0", status, None, None, file.as_deref()).unwrap();
    }
    id
}

fn ids(repo: &Repository, view: JobsView, page: i64, per_page: i64) -> (Vec<i64>, i64) {
    let p = repo.list_jobs_page(view, &JobsFilter::default(), page, per_page).unwrap();
    (p.jobs.iter().map(|j| j.id).collect(), p.total)
}

#[test]
fn each_tab_holds_its_jobs_in_pages() {
    let (_d, repo) = repo();
    let done: Vec<i64> = (0..12).map(|n| job(&repo, n, JobStatus::Completed)).collect();
    let review = job(&repo, 100, JobStatus::RequiresReview);
    let waiting = job(&repo, 101, JobStatus::Pending);

    // Live: what is waiting first, then delivered, newest first.
    let (live, total) = ids(&repo, JobsView::Live, 1, 5);
    assert_eq!(total, 13);
    assert_eq!(live[0], waiting);
    assert_eq!(&live[1..], &[done[11], done[10], done[9], done[8]]);
    let (page3, _) = ids(&repo, JobsView::Live, 3, 5);
    assert_eq!(page3, vec![done[2], done[1], done[0]]);

    assert_eq!(ids(&repo, JobsView::Review, 1, 20), (vec![review], 1));
    assert_eq!(ids(&repo, JobsView::Completed, 1, 20).1, 12);

    let c = repo.job_counts(LateAfter::default()).unwrap();
    assert_eq!((c.active, c.finished, c.review, c.completed), (1, 12, 1, 12));
}

#[test]
fn clearing_finished_jobs_empties_the_live_queue_but_keeps_them_under_completed() {
    let (_d, repo) = repo();
    let done = job(&repo, 1, JobStatus::Completed);
    let waiting = job(&repo, 2, JobStatus::Pending);

    assert_eq!(repo.clear_finished_jobs().unwrap(), 1);
    assert_eq!(ids(&repo, JobsView::Live, 1, 20), (vec![waiting], 1));
    assert_eq!(ids(&repo, JobsView::Completed, 1, 20), (vec![done], 1));
    assert!(repo.get_job(done).unwrap().is_some(), "nothing is deleted");
    assert_eq!(repo.clear_finished_jobs().unwrap(), 0);
}

#[test]
fn a_delivered_job_can_be_downloaded_again_and_comes_back_to_the_live_queue() {
    let (_d, repo) = repo();
    let done = job(&repo, 1, JobStatus::Completed);
    repo.clear_finished_jobs().unwrap();

    assert!(repo.redownload_job(done).unwrap());
    let j = repo.get_job(done).unwrap().unwrap();
    assert_eq!(j.status, JobStatus::Pending);
    assert_eq!(j.attempts, 0);
    assert!(j.file_path.is_none() && j.completed_at.is_none() && j.error_code.is_none());
    assert_eq!(ids(&repo, JobsView::Live, 1, 20), (vec![done], 1));
    // A worker picks it up again.
    assert_eq!(repo.lease_job("host:1:0", 120).unwrap().map(|j| j.id), Some(done));

    // Only a delivered job: a waiting or running one is refused.
    let waiting = job(&repo, 2, JobStatus::Pending);
    assert!(!repo.redownload_job(waiting).unwrap());
}

#[test]
fn search_and_filters_narrow_a_list() {
    let (_d, repo) = repo();
    job(&repo, 1, JobStatus::Completed);
    let other = repo
        .enqueue(&NewJob::new("https://example.gr/seismos", "1_NIKOLAOU_SEISMOS", "NIKOLAOU"), DEFAULT_DEDUP_WINDOW_HOURS)
        .unwrap()
        .job_id();
    let leased = repo.lease_job("host:1:0", 120).unwrap().unwrap();
    assert_eq!(leased.id, other);
    repo.finish(other, "host:1:0", JobStatus::Completed, None, None, None).unwrap();

    let find = |f: JobsFilter| {
        repo.list_jobs_page(JobsView::Completed, &f, 1, 20).unwrap().jobs.into_iter().map(|j| j.id).collect::<Vec<_>>()
    };
    assert_eq!(find(JobsFilter { search: "seism".into(), ..Default::default() }), vec![other]);
    assert_eq!(find(JobsFilter { journalist: "nikolaou".into(), ..Default::default() }), vec![other]);
    // LIKE wildcards in the search box are literal characters.
    assert!(find(JobsFilter { search: "%".into(), ..Default::default() }).is_empty());
    assert_eq!(find(JobsFilter { group: "-".into(), ..Default::default() }).len(), 2);
}

#[test]
fn cancelling_keeps_the_row_and_takes_the_lease_from_a_running_worker() {
    use omni_core::models::JobStage;
    use omni_core::repository::CancelOutcome;
    let (_d, repo) = repo();

    // Waiting: cancelled, row and lease state as specified.
    // Waiting in back-off (not_before set), so the assertion below proves the clear.
    let waiting = job(&repo, 1, JobStatus::Pending);
    repo.lease_job("host:1:0", 120).unwrap().expect("lease");
    assert!(repo.requeue_after(waiting, "host:1:0", chrono::Duration::minutes(5), "E_TEST", "later").unwrap());
    assert!(repo.get_job(waiting).unwrap().unwrap().not_before.is_some());
    assert_eq!(repo.cancel_job(waiting).unwrap(), CancelOutcome::Cancelled);
    let row = repo.get_job(waiting).unwrap().expect("the row is kept");
    assert_eq!(row.status, JobStatus::Cancelled);
    assert!(row.lease_owner.is_none() && row.not_before.is_none() && row.completed_at.is_some());
    assert_eq!(repo.cancel_job(waiting).unwrap(), CancelOutcome::NotCancellable, "twice");

    // Running in DOWNLOAD: the worker loses everything it needs.
    let running = job(&repo, 2, JobStatus::Pending);
    let leased = repo.lease_job("host:1:0", 120).unwrap().expect("lease");
    assert_eq!(leased.id, running);
    assert!(repo.set_stage(running, "host:1:0", JobStage::Download).unwrap());
    assert_eq!(repo.cancel_job(running).unwrap(), CancelOutcome::Cancelled);
    assert!(!repo.owns_lease(running, "host:1:0").unwrap());
    assert!(!repo.set_stage(running, "host:1:0", JobStage::Probe).unwrap());
    assert!(!repo.finish(running, "host:1:0", JobStatus::Completed, None, None, None).unwrap());
    let row = repo.get_job(running).unwrap().unwrap();
    assert_eq!(row.status, JobStatus::Cancelled);
    assert_eq!(row.stage, JobStage::Download, "the stage where it stopped is kept");

    // A cancelled job can be queued again.
    assert!(repo.retry_job(running, None).unwrap());
    assert_eq!(repo.get_job(running).unwrap().unwrap().status, JobStatus::Pending);
}

#[test]
fn a_job_that_is_delivering_or_settled_is_not_cancelled() {
    use omni_core::models::JobStage;
    use omni_core::repository::CancelOutcome;
    let (_d, repo) = repo();

    let delivering = job(&repo, 1, JobStatus::Pending);
    repo.lease_job("host:1:0", 120).unwrap().expect("lease");
    assert!(repo.set_stage(delivering, "host:1:0", JobStage::Deliver).unwrap());
    assert_eq!(repo.cancel_job(delivering).unwrap(), CancelOutcome::TooLate);
    let row = repo.get_job(delivering).unwrap().unwrap();
    assert_eq!((row.status, row.stage), (JobStatus::Running, JobStage::Deliver));
    assert!(repo.owns_lease(delivering, "host:1:0").unwrap(), "the worker keeps its lease");
    // Past delivery the file is in Dalet already: a CANCELLED row would lie.
    assert!(repo.set_stage(delivering, "host:1:0", JobStage::Archive).unwrap());
    assert_eq!(repo.cancel_job(delivering).unwrap(), CancelOutcome::TooLate);

    let review = job(&repo, 2, JobStatus::RequiresReview);
    let done = job(&repo, 3, JobStatus::Completed);
    assert_eq!(repo.cancel_job(review).unwrap(), CancelOutcome::NotCancellable);
    assert_eq!(repo.cancel_job(done).unwrap(), CancelOutcome::NotCancellable);
    assert_eq!(repo.cancel_job(99_999).unwrap(), CancelOutcome::NotCancellable);
    assert_eq!(repo.get_job(done).unwrap().unwrap().status, JobStatus::Completed);
}

#[test]
fn the_delivered_file_is_recorded_by_the_lease_holder_without_a_status() {
    let (_d, repo) = repo();
    let id = job(&repo, 1, JobStatus::Pending);
    repo.lease_job("host:1:0", 120).unwrap().expect("lease");
    assert!(!repo.set_delivered_file(id, "someone-else", "W:/x.mxf", 12.5).unwrap());
    assert!(repo.set_delivered_file(id, "host:1:0", "W:/x.mxf", 12.5).unwrap());
    let row = repo.get_job(id).unwrap().unwrap();
    assert_eq!((row.status, row.file_path.as_deref(), row.duration_secs), (JobStatus::Running, Some("W:/x.mxf"), 12.5));

    // After a cancel the row is not touched.
    assert_eq!(repo.cancel_job(id).unwrap(), omni_core::repository::CancelOutcome::Cancelled);
    assert!(!repo.set_delivered_file(id, "host:1:0", "W:/y.mxf", 1.0).unwrap());
    assert_eq!(repo.get_job(id).unwrap().unwrap().file_path.as_deref(), Some("W:/x.mxf"));
}

/// Test-only: move a job's timestamp column to `hours` ago.
fn age(dir: &tempfile::TempDir, id: i64, column: &str, hours: i64) {
    let conn = rusqlite::Connection::open(dir.path().join("omni.db")).unwrap();
    let t = omni_core::timestamps::format(chrono::Utc::now() - chrono::Duration::hours(hours));
    conn.execute(&format!("UPDATE queue SET {column} = ? WHERE id = ?"), rusqlite::params![t, id]).unwrap();
}

fn review_ids(repo: &Repository, f: &JobsFilter) -> Vec<i64> {
    repo.list_jobs_page(JobsView::Review, f, 1, 20).unwrap().jobs.into_iter().map(|j| j.id).collect()
}

#[test]
fn the_review_view_can_be_searched_and_filtered_by_journalist() {
    let (_d, repo) = repo();
    let mine = job(&repo, 1, JobStatus::RequiresReview);
    let other = repo
        .enqueue(&NewJob::new("https://example.gr/seismos", "2_NIKOLAOU_SEISMOS", "NIKOLAOU"), DEFAULT_DEDUP_WINDOW_HOURS)
        .unwrap()
        .job_id();
    repo.lease_job("host:1:0", 120).unwrap().unwrap();
    repo.finish(other, "host:1:0", JobStatus::RequiresReview, None, None, None).unwrap();

    assert_eq!(review_ids(&repo, &JobsFilter { search: "seism".into(), ..Default::default() }), vec![other]);
    assert_eq!(review_ids(&repo, &JobsFilter { journalist: "papadaki".into(), ..Default::default() }), vec![mine]);
    assert!(review_ids(&repo, &JobsFilter { search: "seism".into(), journalist: "PAPADAKI".into(), ..Default::default() }).is_empty());
}

#[test]
fn old_review_jobs_can_be_hidden_and_shown_again_and_nothing_is_deleted() {
    let (d, repo) = repo();
    let old = job(&repo, 1, JobStatus::RequiresReview);
    let fresh = job(&repo, 2, JobStatus::Failed);
    let done = job(&repo, 3, JobStatus::Completed);
    age(&d, old, "updated_at", 100);
    age(&d, done, "updated_at", 100);

    assert_eq!(repo.hide_old_review(72).unwrap(), 1, "only the old review row");
    assert_eq!(review_ids(&repo, &JobsFilter::default()), vec![fresh]);
    assert_eq!(review_ids(&repo, &JobsFilter { include_hidden: true, ..Default::default() }), vec![fresh, old]);
    assert!(repo.get_job(old).unwrap().unwrap().cleared_at.is_some());
    assert!(repo.get_job(done).unwrap().unwrap().cleared_at.is_none(), "delivered jobs are not touched");

    let c = repo.job_counts(LateAfter::default()).unwrap();
    assert_eq!((c.review, c.review_hidden), (1, 1));
    assert_eq!(repo.hide_old_review(72).unwrap(), 0, "twice");
}

#[test]
fn a_hidden_job_that_is_retried_or_marked_done_is_no_longer_hidden() {
    let (d, repo) = repo();
    let a = job(&repo, 1, JobStatus::RequiresReview);
    let b = job(&repo, 2, JobStatus::RequiresReview);
    age(&d, a, "updated_at", 100);
    age(&d, b, "updated_at", 100);
    assert_eq!(repo.hide_old_review(72).unwrap(), 2);

    assert!(repo.retry_job(a, None).unwrap());
    assert!(repo.get_job(a).unwrap().unwrap().cleared_at.is_none());
    assert!(repo.mark_completed_manually(b).unwrap());
    assert!(repo.get_job(b).unwrap().unwrap().cleared_at.is_none());
    // The marked job shows on the live queue like any other delivery.
    assert!(ids(&repo, JobsView::Live, 1, 20).0.contains(&b));
    assert_eq!(repo.job_counts(LateAfter::default()).unwrap().review_hidden, 0);
}

#[test]
fn the_completed_badge_counts_only_todays_deliveries() {
    let (d, repo) = repo();
    let today = job(&repo, 1, JobStatus::Completed);
    let yesterday = job(&repo, 2, JobStatus::Completed);
    age(&d, yesterday, "completed_at", 36);
    let _ = today;

    let c = repo.job_counts(LateAfter::default()).unwrap();
    assert_eq!((c.completed, c.completed_today), (2, 1));
}

#[test]
fn the_queue_summary_does_not_count_a_cancelled_video_as_running() {
    let (_d, repo) = repo();
    let to_run = job(&repo, 1, JobStatus::Pending);
    let cancelled = job(&repo, 2, JobStatus::Pending);
    job(&repo, 3, JobStatus::Pending);
    assert_eq!(repo.cancel_job(cancelled).unwrap(), omni_core::repository::CancelOutcome::Cancelled);
    // The oldest ready job is leased: now running.
    assert_eq!(repo.lease_job("host:1:0", 120).unwrap().unwrap().id, to_run);

    let s = repo.queue_summary(LateAfter::default()).unwrap();
    assert_eq!((s.pending, s.running, s.cancelled, s.total), (1, 1, 1, 3));
}

#[test]
fn a_hidden_attachment_job_is_shown_again_once_its_file_is_attached() {
    let (_d, repo) = repo();
    let id = job(&repo, 1, JobStatus::ManualDownload);
    assert_eq!(repo.hide_old_review(0).unwrap(), 1);
    assert!(repo.attach_source(id, "W:/temp/a.mp4").unwrap());
    assert!(repo.get_job(id).unwrap().unwrap().cleared_at.is_none());
}

/// P25.10: nobody has anything left to do only with a delivered, hand-done,
/// cancelled or removed job, or a failed one cleared from the list.
#[test]
fn a_job_is_finished_only_when_nobody_waits_for_it() {
    let (_d, repo) = repo();
    let mut row = repo.get_job(job(&repo, 1, JobStatus::Pending)).unwrap().unwrap();
    let now = Some(chrono::Utc::now());
    for status in JobStatus::ALL {
        let ended = matches!(status, JobStatus::Completed | JobStatus::CompletedManual | JobStatus::Cancelled);
        row.status = status;
        (row.cleared_at, row.removed_at) = (None, None);
        assert_eq!(row.is_finished(), ended, "{status:?}");
        row.cleared_at = now;
        assert_eq!(row.is_finished(), ended || status == JobStatus::Failed, "{status:?} cleared");
        row.removed_at = now;
        assert!(row.is_finished(), "{status:?} removed");
    }
}

/// P25.10: a failed attachment waits on its job, is final without a next try,
/// and only while the job is parked without its file. A set time is no "late".
#[test]
fn a_failed_attachment_waits_on_its_job_or_is_final() {
    let (d, repo) = repo();
    let bus = omni_core::events::EventBus::new();
    let mut rx = bus.subscribe();
    let repo = repo.with_events(bus);
    let mut told = || std::iter::from_fn(|| rx.try_recv().ok()).filter(|m| m.contains("MANUAL_DOWNLOAD")).count();
    let mail_job = |n: usize| {
        let mut new = NewJob::new("attachment://m1@example.gr/Att1", format!("{n}_ANNA_TEST"), "ANNA");
        new.status = JobStatus::ManualDownload;
        new.email_message_id = Some("<m1@example.gr>".into());
        repo.enqueue(&new, DEFAULT_DEDUP_WINDOW_HOURS).unwrap().job_id()
    };
    let row = |id: i64| repo.get_job(id).unwrap().unwrap();
    let id = mail_job(1);
    assert!(repo.attachments_waiting().unwrap().is_empty(), "a job still downloading waits for nothing");
    told();

    let at = chrono::Utc::now() + chrono::Duration::minutes(30);
    assert!(repo.attachment_try_failed(id, "not yet", Some(at)).unwrap());
    assert_eq!(told(), 1, "the desk is told the wait started");
    assert!(repo.attachment_try_failed(id, "not yet", Some(at)).unwrap());
    assert_eq!(told(), 0, "and not at each try");
    let w = &repo.attachments_waiting().unwrap()[0];
    assert_eq!((w.job_id, w.email_message_id.as_deref(), w.other), (id, Some("<m1@example.gr>"), None));
    assert!(w.created_at.is_some() && w.not_before.is_some());
    assert_eq!((row(id).error_code, row(id).error_message), (None, None));
    assert!(!row(id).is_late(at, LateAfter::default()));
    assert_eq!(repo.queue_summary(LateAfter::default()).unwrap().late, 0);

    // A newer job of the same mail and attachment, unless it was cancelled or removed.
    let newer = mail_job(2);
    assert_ne!(newer, id);
    assert_eq!(repo.attachments_waiting().unwrap()[0].other, Some(newer));
    repo.remove_job(newer).unwrap();
    assert_eq!(repo.attachments_waiting().unwrap()[0].other, None);

    // The file arrives: a worker gets the job at once, whatever the time set.
    assert!(repo.attach_source(id, "W:/a/source.mp4").unwrap());
    assert_eq!(row(id).not_before, None);
    assert_eq!(repo.lease_job("w", 600).unwrap().map(|j| j.id), Some(id));
    assert!(!repo.attachment_try_failed(id, "late news", None).unwrap(), "written on a running job");
    assert_eq!(row(id).status, JobStatus::Running);

    // Removed while its file downloads: nothing written; the file is kept for a restore.
    assert!(!repo.attachment_try_failed(newer, "late news", Some(at)).unwrap());
    assert_eq!(row(newer).not_before, None);
    assert!(repo.restore_job(newer).unwrap());
    told();
    assert!(repo.attachment_try_failed(newer, "by hand", None).unwrap());
    assert_eq!(told(), 1);
    let r = row(newer);
    assert_eq!((r.status, r.not_before, r.error_code.as_deref(), r.first_error_code.as_deref(), r.error_message.as_deref()),
        (JobStatus::ManualDownload, None, Some("MANUAL_DOWNLOAD"), Some("MANUAL_DOWNLOAD"), Some("by hand")));
    // The file after a final failure (the mail read again) clears the error.
    assert!(repo.attach_source(newer, "W:/b/source.mp4").unwrap());
    assert_eq!((row(newer).error_code, row(newer).error_message), (None, None));
    drop(d);
}

#[test]
fn today_starts_at_the_boundary_given_not_at_utc_midnight() {
    let (d, repo) = repo();
    let before = job(&repo, 1, JobStatus::Completed);
    let after = job(&repo, 2, JobStatus::Completed);
    let boundary = chrono::Utc::now() - chrono::Duration::hours(5);
    let set = |id: i64, at: chrono::DateTime<chrono::Utc>| {
        let conn = rusqlite::Connection::open(d.path().join("omni.db")).unwrap();
        conn.execute(
            "UPDATE queue SET completed_at = ? WHERE id = ?",
            rusqlite::params![omni_core::timestamps::format(at), id],
        )
        .unwrap();
    };
    set(before, boundary - chrono::Duration::minutes(1));
    set(after, boundary + chrono::Duration::minutes(1));
    assert_eq!(repo.job_counts_since(boundary, LateAfter::default()).unwrap().completed_today, 1);
    assert_eq!(repo.job_counts_since(boundary - chrono::Duration::minutes(2), LateAfter::default()).unwrap().completed_today, 2);
    assert_eq!(repo.job_counts_since(boundary + chrono::Duration::minutes(2), LateAfter::default()).unwrap().completed_today, 0);
}

/// P17.31: the grouped count and the separate late count give, for every
/// status, cleared state, delivery time and late edge, what the definitions say.
#[test]
fn the_counts_match_their_definitions_for_every_status() {
    use chrono::{Duration, Utc};
    use omni_core::models::{LIVE_STREAM_CODE, URGENT_PRIORITY_BOOST};
    use omni_core::timestamps::format as ts;

    let (d, repo) = repo();
    let conn = rusqlite::Connection::open(d.path().join("omni.db")).unwrap();
    let now = Utc::now();
    let boundary = now - Duration::hours(5);
    let mut n = 0;
    let mut add = |status: JobStatus| {
        n += 1;
        let id = repo
            .enqueue(
                &NewJob::new(format!("https://example.gr/c/{n}"), format!("{n}_PAPADAKI_STORY"), "PAPADAKI"),
                DEFAULT_DEDUP_WINDOW_HOURS,
            )
            .unwrap()
            .job_id();
        conn.execute(
            "UPDATE queue SET status = ?, created_at = ?, priority = 0 WHERE id = ?",
            rusqlite::params![status.as_str(), ts(now), id],
        )
        .unwrap();
        id
    };
    for status in JobStatus::ALL {
        for cleared in [false, true] {
            for completed in [Some(now - Duration::hours(1)), Some(now - Duration::hours(30)), None] {
                let id = add(status);
                conn.execute(
                    "UPDATE queue SET cleared_at = ?, completed_at = ? WHERE id = ?",
                    rusqlite::params![cleared.then(|| ts(now - Duration::hours(2))), completed.map(ts), id],
                )
                .unwrap();
            }
        }
    }
    // One more visible delivery and review row, so cleared and uncleared differ.
    let extra_done = add(JobStatus::Completed);
    conn.execute("UPDATE queue SET completed_at = ? WHERE id = ?", rusqlite::params![ts(now), extra_done]).unwrap();
    add(JobStatus::Failed);
    // The late edges.
    let set = |id: i64, sql: &str, v: rusqlite::types::Value| {
        conn.execute(&format!("UPDATE queue SET {sql} WHERE id = ?2"), rusqlite::params![v, id]).unwrap();
    };
    let past_normal = add(JobStatus::Pending);
    set(past_normal, "created_at = ?1", ts(now - Duration::minutes(30)).into());
    let urgent = add(JobStatus::Pending);
    set(urgent, "created_at = ?1", ts(now - Duration::minutes(7)).into());
    set(urgent, "priority = ?1", (URGENT_PRIORITY_BOOST as i64).into());
    let normal_not_yet = add(JobStatus::Pending);
    set(normal_not_yet, "created_at = ?1", ts(now - Duration::minutes(7)).into());
    let live = add(JobStatus::Pending);
    set(live, "error_code = ?1", LIVE_STREAM_CODE.to_string().into());
    set(live, "not_before = ?1", ts(now + Duration::minutes(10)).into());
    let running_late = add(JobStatus::Running);
    set(running_late, "created_at = ?1", ts(now - Duration::minutes(30)).into());
    let restarted = add(JobStatus::Running);
    set(restarted, "created_at = ?1", ts(now - Duration::minutes(300)).into());
    set(restarted, "retry_from = ?1", ts(now).into());
    let hidden_late = add(JobStatus::Pending);
    set(hidden_late, "created_at = ?1", ts(now - Duration::minutes(30)).into());
    set(hidden_late, "cleared_at = ?1", ts(now).into());
    // The desk's today split (P19.7a): older rows, one of them retried by MCR since.
    let old_failed = add(JobStatus::Failed);
    set(old_failed, "created_at = ?1", ts(boundary - Duration::hours(1)).into());
    let retried = add(JobStatus::RequiresReview);
    set(retried, "created_at = ?1", ts(boundary - Duration::hours(1)).into());
    set(retried, "retry_from = ?1", ts(boundary + Duration::hours(1)).into());
    let old_held = add(JobStatus::AwaitingApproval);
    set(old_held, "created_at = ?1", ts(boundary - Duration::hours(1)).into());

    let late = LateAfter::default();
    let c = repo.job_counts_at(boundary, boundary, late).unwrap();

    let jobs = repo.get_all_jobs().unwrap();
    let is = |j: &omni_core::models::Job, s: &[JobStatus]| s.contains(&j.status);
    let count = |f: &dyn Fn(&omni_core::models::Job) -> bool| jobs.iter().filter(|j| f(j)).count() as i64;
    let done = [JobStatus::Completed, JobStatus::CompletedManual];
    let review = [JobStatus::RequiresReview, JobStatus::ManualDownload, JobStatus::Failed];
    let oracle = (
        count(&|j| is(j, &[JobStatus::Pending, JobStatus::Running])),
        count(&|j| is(j, &done) && j.cleared_at.is_none()),
        count(&|j| is(j, &review) && j.cleared_at.is_none()),
        count(&|j| is(j, &done)),
        count(&|j| is(j, &review) && j.cleared_at.is_some()),
        count(&|j| is(j, &done) && j.completed_at.is_some_and(|t| t >= boundary)),
        count(&|j| is(j, &[JobStatus::AwaitingApproval])),
        count(&|j| j.is_late(now, late)),
    );
    let got = (c.active, c.finished, c.review, c.completed, c.review_hidden, c.completed_today, c.approval, c.late);
    assert_eq!(got, oracle);
    // The fixture reaches every branch: five late rows count, two near-misses do not.
    assert_eq!(oracle, (19, 7, 12, 13, 9, 5, 7, 5));

    // P19.7a: review + approval, neither hidden nor removed, split at the boundary
    // by when it was made or MCR last retried it.
    let waits = |j: &omni_core::models::Job| {
        (is(j, &review) || is(j, &[JobStatus::AwaitingApproval])) && j.cleared_at.is_none() && j.removed_at.is_none()
    };
    let today = |j: &omni_core::models::Job| j.retry_from.or(j.created_at).is_some_and(|t| t >= boundary);
    let split_oracle = (count(&|j| waits(j) && today(j)), count(&|j| waits(j) && !today(j)));
    assert_eq!((c.review_today, c.review_older), split_oracle);
    // 12 visible review rows and 4 visible held ones; the retried row is today's,
    // the old failure and the old held video are not.
    assert_eq!(split_oracle, (14, 2));
}

// ---- P19.7a: the desk's "today" for the sound, the reminder and the tab number ----

/// Write one column of a job directly (the fixture's clock).
fn set_col(d: &tempfile::TempDir, id: i64, col: &str, at: Option<chrono::DateTime<chrono::Utc>>) {
    let conn = rusqlite::Connection::open(d.path().join("omni.db")).unwrap();
    // `col` is a constant of the test, never input.
    conn.execute(
        &format!("UPDATE queue SET {col} = ? WHERE id = ?"),
        rusqlite::params![at.map(omni_core::timestamps::format), id],
    )
    .unwrap();
}

/// A waiting video is today's only when it was made, or MCR retried it, since
/// the desk's day began; an automatic retry keeps it older; hidden, removed
/// and archived videos (one by one or with their mail) count nowhere.
/// Negative controls: `COALESCE(retry_from, created_at, '')` reduced to
/// `created_at` fails on (c); dropping `cleared_at IS NULL` fails on (e).
#[test]
fn a_waiting_video_is_today_s_only_when_made_or_retried_by_mcr_since_the_day_began() {
    use chrono::{Duration, Utc};
    let (d, repo) = repo();
    let since = Utc::now() - Duration::hours(5);
    let late = LateAfter::default();
    let before = Some(since - Duration::hours(1));
    let after = Some(since + Duration::hours(1));

    // (a) made before the day began: older.
    let a = job(&repo, 1, JobStatus::RequiresReview);
    set_col(&d, a, "created_at", before);
    // (b) made since: today.
    let b = job(&repo, 2, JobStatus::RequiresReview);
    set_col(&d, b, "created_at", after);
    // (c) made before, failed, then MCR's «Δοκιμή ξανά» and it failed again: today.
    let c = job(&repo, 3, JobStatus::Failed);
    set_col(&d, c, "created_at", before);
    assert!(repo.retry_job(c, None).unwrap());
    assert_eq!(repo.lease_job("host:1:0", 120).unwrap().map(|j| j.id), Some(c));
    assert!(repo.finish(c, "host:1:0", JobStatus::Failed, None, None, None).unwrap());
    // (d) made before, the worker's own retry, then failed: still older.
    let dd = job(&repo, 4, JobStatus::Pending);
    set_col(&d, dd, "created_at", before);
    assert_eq!(repo.lease_job("host:1:0", 120).unwrap().map(|j| j.id), Some(dd));
    assert!(repo.requeue_retry(dd, "host:1:0", Duration::seconds(-1), "NETWORK", "test", 5).unwrap());
    assert_eq!(repo.lease_job("host:1:0", 120).unwrap().map(|j| j.id), Some(dd));
    assert!(repo.finish(dd, "host:1:0", JobStatus::Failed, None, None, None).unwrap());
    assert_eq!(repo.get_job(dd).unwrap().unwrap().retry_from, None, "an automatic retry is not MCR's");
    // (e) made since, failed, and then out of sight: removed, archived, hidden,
    // and one whose mail MCR archived.
    let removed = job(&repo, 5, JobStatus::Failed);
    assert!(matches!(repo.remove_job(removed).unwrap(), omni_core::repository::RemoveOutcome::Removed { .. }));
    let archived = job(&repo, 6, JobStatus::Failed);
    assert!(matches!(repo.archive_job(archived).unwrap(), omni_core::repository::JobArchiveOutcome::Archived { .. }));
    let hidden = job(&repo, 7, JobStatus::Failed);
    set_col(&d, hidden, "cleared_at", Some(Utc::now()));
    let mut from_mail = NewJob::new("https://example.gr/v/8", "8_PAPADAKI_STORY", "PAPADAKI");
    from_mail.email_message_id = Some("<arch@example.gr>".into());
    let mailed = repo.enqueue(&from_mail, DEFAULT_DEDUP_WINDOW_HOURS).unwrap().job_id();
    assert_eq!(repo.lease_job("host:1:0", 120).unwrap().map(|j| j.id), Some(mailed));
    assert!(repo.finish(mailed, "host:1:0", JobStatus::Failed, None, None, None).unwrap());
    repo.record_processed_mail(&omni_core::models::ProcessedMail {
        internet_message_id: "<arch@example.gr>".into(),
        outcome: "JOBS".into(),
        received_at: after,
        ..Default::default()
    })
    .unwrap();
    assert!(matches!(
        repo.archive_mail("<arch@example.gr>", "mcr-test").unwrap(),
        omni_core::repository::ArchiveOutcome::Archived(_)
    ));
    for id in [removed, archived, hidden, mailed] {
        set_col(&d, id, "created_at", after);
    }
    // (f) held for MCR's approval, made since: in the tab number, not in the sound.
    let f = job(&repo, 9, JobStatus::Pending);
    let conn = rusqlite::Connection::open(d.path().join("omni.db")).unwrap();
    conn.execute("UPDATE queue SET status = 'AWAITING_APPROVAL' WHERE id = ?", [f]).unwrap();
    set_col(&d, f, "created_at", after);

    let s = repo.queue_summary_at(late, since).unwrap();
    assert_eq!((s.waiting_today, s.waiting_older), (2, 2), "{s:?}");
    let updated = |id: i64| repo.get_job(id).unwrap().unwrap().updated_at.expect("updated_at");
    assert_eq!(s.oldest_today_at, Some(updated(b).min(updated(c))));
    // The field echoes the start it was given, not one of its own.
    let other = since - Duration::hours(3);
    let s2 = repo.queue_summary_at(late, other).unwrap();
    assert_eq!((s.today_since, s2.today_since), (Some(since), Some(other)));
    assert_eq!((s2.waiting_today, s2.waiting_older), (4, 0), "{s2:?}");

    let counts = repo.job_counts_at(since, since, late).unwrap();
    assert_eq!((counts.review_today, counts.review_older), (3, 2), "{counts:?}");
}

/// The two hours after midnight still count yesterday's late evening as today's.
#[test]
fn the_two_hour_margin_after_midnight_counts_late_evening_jobs_as_today() {
    use chrono::{Local, TimeZone, Utc};
    use omni_core::timestamps::desk_today_since;
    let (d, repo) = repo();
    let local = |day: u32, h: u32, m: u32| Local.with_ymd_and_hms(2026, 12, day, h, m, 0).single().unwrap().with_timezone(&Utc);
    let evening = job(&repo, 1, JobStatus::RequiresReview);
    set_col(&d, evening, "created_at", Some(local(16, 23, 50)));
    let earlier = job(&repo, 2, JobStatus::RequiresReview);
    set_col(&d, earlier, "created_at", Some(local(16, 21, 0)));

    let since = desk_today_since(local(17, 0, 5));
    assert_eq!(since, local(16, 22, 5));
    let s = repo.queue_summary_at(LateAfter::default(), since).unwrap();
    assert_eq!((s.waiting_today, s.waiting_older), (1, 1), "00:05: 23:50 is today's, 21:00 is not");

    let since = desk_today_since(local(17, 3, 0));
    assert_eq!(since, local(17, 0, 0));
    let s = repo.queue_summary_at(LateAfter::default(), since).unwrap();
    assert_eq!((s.waiting_today, s.waiting_older), (0, 2), "03:00: the margin is over");
}

/// Nothing waits today: no time is invented for it.
#[test]
fn oldest_today_at_is_none_when_nothing_waits_today() {
    use chrono::{Duration, Utc};
    let (d, repo) = repo();
    let since = Utc::now() - Duration::hours(5);
    let s = repo.queue_summary_at(LateAfter::default(), since).unwrap();
    assert_eq!((s.waiting_today, s.waiting_older, s.oldest_today_at, s.today_since), (0, 0, None, Some(since)));

    let old = job(&repo, 1, JobStatus::Failed);
    set_col(&d, old, "created_at", Some(since - Duration::hours(1)));
    let s = repo.queue_summary_at(LateAfter::default(), since).unwrap();
    assert_eq!((s.waiting_today, s.waiting_older, s.oldest_today_at, s.today_since), (0, 1, None, Some(since)));
    // The summary the status panel reads carries the desk's start for the moment it was asked.
    let first = omni_core::timestamps::desk_today_since(Utc::now());
    let s = repo.queue_summary(LateAfter::default()).unwrap();
    let last = omni_core::timestamps::desk_today_since(Utc::now());
    assert!(s.today_since.is_some_and(|t| first <= t && t <= last), "{s:?} not in [{first}, {last}]");
}

/// P17.33 fixture: 48 jobs, six per status, with deliberate ties. Every
/// timestamp falls in groups of four that share it, and a later id gets an
/// earlier time, so only the `id` tie-break orders a group. Every fifth
/// delivered row has no `completed_at`, so the COALESCE matters. Pending and
/// running rows are days old, so all of them are late.
fn tied_fixture() -> (tempfile::TempDir, Repository, rusqlite::Connection) {
    use chrono::{Duration, Utc};
    use omni_core::models::URGENT_PRIORITY_BOOST;
    use omni_core::timestamps::format as ts;

    let (d, repo) = repo();
    let conn = rusqlite::Connection::open(d.path().join("omni.db")).unwrap();
    let base = Utc::now() - Duration::days(3);
    let statuses = JobStatus::ALL;
    for i in 0..48usize {
        let status = statuses[i % statuses.len()];
        let (journalist, word) = if i % 4 == 1 { ("MARKAKIS", "STORM") } else { ("PAPADAKI", "STORY") };
        let id = repo
            .enqueue(
                &NewJob::new(format!("https://example.gr/t/{i}"), format!("{i}_{journalist}_{word}"), journalist),
                DEFAULT_DEDUP_WINDOW_HOURS,
            )
            .unwrap()
            .job_id();
        let t = |shift: i64| ts(base + Duration::minutes(((48 - i as i64) / 4) * 10 + shift));
        let completed = (i % 5 != 0).then(|| t(3));
        let retry_from = (i % 3 == 0).then(|| t(1));
        let cleared = (i % 3 == 1).then(|| t(4));
        let priority = if i % 7 == 0 { URGENT_PRIORITY_BOOST as i64 } else { 0 };
        conn.execute(
            "UPDATE queue SET status = ?1, created_at = ?2, updated_at = ?3, completed_at = ?4,
                              retry_from = ?5, cleared_at = ?6, priority = ?7 WHERE id = ?8",
            rusqlite::params![status.as_str(), t(0), t(2), completed, retry_from, cleared, priority, id],
        )
        .unwrap();
    }
    (d, repo, conn)
}

/// The single statement `list_jobs_page` used before P17.33, kept as the oracle:
/// the same scope, filters and order, `SELECT *`, one page.
fn old_page(conn: &rusqlite::Connection, view: JobsView, f: &JobsFilter, page: i64, per_page: i64) -> (Vec<(i64, String, String)>, i64) {
    let (scope, order) = match view {
        // Every waiting or running row of the fixture is days old, so the late
        // rule reduces to its status scope here; the totals below prove it.
        JobsView::Late => ("status IN ('PENDING','RUNNING')", "COALESCE(retry_from, created_at) ASC, id ASC"),
        JobsView::Live => (
            "(status IN ('PENDING','RUNNING') OR (status IN ('COMPLETED','COMPLETED_MANUAL') AND cleared_at IS NULL))",
            "CASE WHEN status = 'RUNNING' THEN 0 WHEN status = 'PENDING' THEN 1 ELSE 2 END, \
             CASE WHEN status IN ('RUNNING','PENDING') THEN -priority ELSE 0 END, \
             CASE WHEN status IN ('RUNNING','PENDING') THEN created_at END ASC, \
             COALESCE(completed_at, updated_at) DESC, id DESC",
        ),
        JobsView::Review => (
            if f.include_hidden {
                "status IN ('REQUIRES_REVIEW','MANUAL_DOWNLOAD','FAILED')"
            } else {
                "status IN ('REQUIRES_REVIEW','MANUAL_DOWNLOAD','FAILED') AND cleared_at IS NULL"
            },
            "updated_at DESC, id DESC",
        ),
        JobsView::Approval => ("status = 'AWAITING_APPROVAL'", "created_at ASC, id ASC"),
        JobsView::Completed => ("status IN ('COMPLETED','COMPLETED_MANUAL')", "COALESCE(completed_at, updated_at) DESC, id DESC"),
    };
    let mut clauses = vec![scope.to_string()];
    let mut values: Vec<String> = Vec::new();
    if !f.search.is_empty() {
        clauses.push("(slug LIKE ? OR url LIKE ? OR keyword LIKE ? OR journalist LIKE ?)".into());
        values.extend(std::iter::repeat_n(format!("%{}%", f.search), 4));
    }
    if !f.journalist.is_empty() {
        clauses.push("journalist = ?".into());
        values.push(f.journalist.clone());
    }
    let where_sql = clauses.join(" AND ");
    let total = conn
        .query_row(&format!("SELECT COUNT(*) FROM queue WHERE {where_sql}"), rusqlite::params_from_iter(values.iter()), |r| r.get(0))
        .unwrap();
    let mut stmt = conn
        .prepare(&format!(
            "SELECT * FROM queue WHERE {where_sql} ORDER BY {order} LIMIT {per_page} OFFSET {}",
            (page - 1) * per_page
        ))
        .unwrap();
    let rows = stmt
        .query_map(rusqlite::params_from_iter(values.iter()), |r| Ok((r.get("id")?, r.get("slug")?, r.get("status")?)))
        .unwrap()
        .collect::<rusqlite::Result<Vec<_>>>()
        .unwrap();
    (rows, total)
}

/// P17.33: the two-phase read gives, for every view, filter and page, the rows
/// and the order the old single statement gave.
#[test]
fn every_view_pages_in_the_same_order_as_before() {
    let (_d, repo, conn) = tied_fixture();
    let filters = [
        JobsFilter::default(),
        JobsFilter { search: "STORM".into(), ..Default::default() },
        JobsFilter { journalist: "PAPADAKI".into(), ..Default::default() },
    ];
    let views = [JobsView::Late, JobsView::Live, JobsView::Review, JobsView::Approval, JobsView::Completed];
    let mut compared = 0;
    for view in views {
        let mut cases: Vec<JobsFilter> = filters.to_vec();
        if view == JobsView::Review {
            cases.push(JobsFilter { include_hidden: true, ..Default::default() });
        }
        for f in &cases {
            for page in 1..=3 {
                let got = repo.list_jobs_page(view, f, page, 5).unwrap();
                let rows: Vec<(i64, String, String)> =
                    got.jobs.iter().map(|j| (j.id, j.slug.clone(), j.status.as_str().to_string())).collect();
                let (want, total) = old_page(&conn, view, f, page, 5);
                assert_eq!(rows, want, "{view:?} {f:?} page {page}");
                assert_eq!(got.total, total, "{view:?} {f:?}");
                compared += rows.len();
            }
        }
    }
    // The pages are not trivially empty: the comparison saw real rows.
    assert!(compared > 100, "only {compared} rows compared");
    // The fixture is not in plain id order either way, so an id-ordered
    // result cannot pass by chance.
    let all: Vec<i64> = repo.list_jobs_page(JobsView::Live, &JobsFilter::default(), 1, 100).unwrap().jobs.iter().map(|j| j.id).collect();
    let mut sorted = all.clone();
    sorted.sort();
    assert_ne!(all, sorted);
    sorted.reverse();
    assert_ne!(all, sorted);
}

/// P17.33: a page past the end is empty and still carries the total (the
/// early return when phase 1 finds no id).
#[test]
fn a_page_past_the_end_is_empty_and_keeps_the_total() {
    let (_d, repo, conn) = tied_fixture();
    for view in [JobsView::Live, JobsView::Completed, JobsView::Review] {
        let first = repo.list_jobs_page(view, &JobsFilter::default(), 1, 5).unwrap();
        let past = repo.list_jobs_page(view, &JobsFilter::default(), 99, 5).unwrap();
        assert!(past.jobs.is_empty(), "{view:?}");
        assert!(first.total > 0, "{view:?}");
        assert_eq!(past.total, first.total, "{view:?}");
        assert_eq!(past.total, old_page(&conn, view, &JobsFilter::default(), 99, 5).1);
        assert_eq!((past.page, past.per_page), (99, 5));
    }
}

// ---- P18.12: «Αφαίρεση» is cancel and hide, restorable ----

/// Queue a job that ends in review with `code` the way a worker would.
fn review_job(repo: &Repository, n: usize, code: &str) -> i64 {
    let id = job(repo, n, JobStatus::Pending);
    assert_eq!(repo.lease_job("host:1:0", 120).unwrap().map(|j| j.id), Some(id));
    assert!(repo.finish(id, "host:1:0", JobStatus::RequiresReview, Some(code), Some("needs cookies"), None).unwrap());
    id
}

#[test]
fn removing_stops_a_running_job_and_hides_it() {
    use omni_core::models::JobStage;
    use omni_core::repository::RemoveOutcome;
    let (_d, repo) = repo();

    // Waiting in back-off: cancelled and hidden, lease and back-off gone.
    let waiting = job(&repo, 1, JobStatus::Pending);
    repo.lease_job("host:1:0", 120).unwrap().expect("lease");
    assert!(repo.requeue_after(waiting, "host:1:0", chrono::Duration::minutes(5), "E_TEST", "later").unwrap());
    assert_eq!(repo.remove_job(waiting).unwrap(), RemoveOutcome::Removed { was: JobStatus::Pending });
    let row = repo.get_job(waiting).unwrap().expect("the row is kept");
    assert_eq!(row.status, JobStatus::Cancelled);
    assert!(row.cleared_at.is_some() && row.removed_at.is_some());
    assert!(row.lease_owner.is_none() && row.not_before.is_none());
    assert_eq!(repo.remove_job(waiting).unwrap(), RemoveOutcome::NotRemovable, "twice");

    // Running in DOWNLOAD: the worker can never record a delivery.
    let running = job(&repo, 2, JobStatus::Pending);
    assert_eq!(repo.lease_job("host:1:0", 120).unwrap().map(|j| j.id), Some(running));
    assert!(repo.set_stage(running, "host:1:0", JobStage::Download).unwrap());
    assert_eq!(repo.remove_job(running).unwrap(), RemoveOutcome::Removed { was: JobStatus::Running });
    assert!(!repo.owns_lease(running, "host:1:0").unwrap(), "the worker keeps its lease");
    assert!(!repo.set_stage(running, "host:1:0", JobStage::Probe).unwrap());
    assert!(!repo.set_delivered_file(running, "host:1:0", "W:/x.mxf", 1.0).unwrap());
    assert!(!repo.finish(running, "host:1:0", JobStatus::Completed, None, None, None).unwrap());
    let row = repo.get_job(running).unwrap().unwrap();
    assert_eq!(row.status, JobStatus::Cancelled);
    assert!(row.removed_at.is_some() && row.file_path.is_none());
    assert!(ids(&repo, JobsView::Live, 1, 20).0.is_empty(), "a removed job is not on the live list");
}

#[test]
fn removing_a_delivering_or_delivered_job_is_refused() {
    use omni_core::models::JobStage;
    use omni_core::repository::RemoveOutcome;
    let (_d, repo) = repo();

    let delivering = job(&repo, 1, JobStatus::Pending);
    repo.lease_job("host:1:0", 120).unwrap().expect("lease");
    for stage in [JobStage::Deliver, JobStage::Archive] {
        assert!(repo.set_stage(delivering, "host:1:0", stage).unwrap());
        assert_eq!(repo.remove_job(delivering).unwrap(), RemoveOutcome::TooLate);
        let row = repo.get_job(delivering).unwrap().unwrap();
        assert_eq!((row.status, row.stage), (JobStatus::Running, stage));
        assert!(row.removed_at.is_none() && row.cleared_at.is_none());
        assert!(repo.owns_lease(delivering, "host:1:0").unwrap(), "the worker keeps its lease");
    }
    let done = job(&repo, 2, JobStatus::Completed);
    assert_eq!(repo.remove_job(done).unwrap(), RemoveOutcome::NotRemovable);
    assert!(repo.get_job(done).unwrap().unwrap().removed_at.is_none());
    assert_eq!(repo.remove_job(99_999).unwrap(), RemoveOutcome::NotRemovable);
}

#[test]
fn removing_a_review_job_keeps_its_status_and_restore_is_exact() {
    use omni_core::repository::RemoveOutcome;
    let (_d, repo) = repo();
    let hidden = JobsFilter { include_hidden: true, ..Default::default() };

    for (n, status) in [(1, JobStatus::RequiresReview), (2, JobStatus::ManualDownload), (3, JobStatus::Failed)] {
        let id = job(&repo, n, status);
        let before = repo.job_counts(LateAfter::default()).unwrap().review_hidden;
        assert_eq!(repo.remove_job(id).unwrap(), RemoveOutcome::Removed { was: status });
        let row = repo.get_job(id).unwrap().unwrap();
        assert_eq!(row.status, status, "the status is kept");
        assert!(row.cleared_at.is_some() && row.removed_at.is_some());
        assert!(!review_ids(&repo, &JobsFilter::default()).contains(&id), "{status:?} still on the review list");
        assert!(review_ids(&repo, &hidden).contains(&id), "{status:?} not under «Εμφάνιση κρυμμένων»");
        assert_eq!(repo.job_counts(LateAfter::default()).unwrap().review_hidden, before + 1);

        assert!(repo.restore_job(id).unwrap());
        let row = repo.get_job(id).unwrap().unwrap();
        assert_eq!(row.status, status);
        assert!(row.cleared_at.is_none() && row.removed_at.is_none());
        assert!(review_ids(&repo, &JobsFilter::default()).contains(&id), "{status:?} not back on the review list");
        assert!(!repo.restore_job(id).unwrap(), "a second restore changes nothing");
    }

    // A removed review job is not given a second chance; the same job not removed is.
    let removed = review_job(&repo, 10, "LOGIN_REQUIRED");
    let kept = review_job(&repo, 11, "LOGIN_REQUIRED");
    assert!(matches!(repo.remove_job(removed).unwrap(), RemoveOutcome::Removed { .. }));
    let moved = repo
        .second_chance(&["LOGIN_REQUIRED"], None, chrono::Duration::hours(2), "cookies:example.gr:20261210", "νέα cookies")
        .unwrap();
    assert_eq!(moved, vec![kept]);
    assert_eq!(repo.get_job(removed).unwrap().unwrap().status, JobStatus::RequiresReview);
}

/// Regression (P18.12): the attachment of a removed job arrives after the
/// removal. Without the guard the job became PENDING, shown, and was delivered.
#[test]
fn a_removed_attachment_job_is_not_revived_by_its_file() {
    let (_d, repo) = repo();
    let id = job(&repo, 1, JobStatus::ManualDownload);
    assert!(matches!(repo.remove_job(id).unwrap(), omni_core::repository::RemoveOutcome::Removed { .. }));
    assert!(!repo.attach_source(id, "W:/temp/a.mp4").unwrap());
    let row = repo.get_job(id).unwrap().unwrap();
    assert_eq!(row.status, JobStatus::ManualDownload);
    assert!(row.removed_at.is_some() && row.cleared_at.is_some());
    assert!(repo.lease_job("host:1:0", 120).unwrap().is_none(), "no worker can take it");
}

#[test]
fn retry_after_remove_clears_removed_at() {
    let (_d, repo) = repo();
    let id = job(&repo, 1, JobStatus::Pending);
    assert!(matches!(repo.remove_job(id).unwrap(), omni_core::repository::RemoveOutcome::Removed { .. }));
    assert!(repo.retry_job(id, None).unwrap());
    let row = repo.get_job(id).unwrap().unwrap();
    assert_eq!(row.status, JobStatus::Pending);
    assert!(row.removed_at.is_none() && row.cleared_at.is_none());
}

/// P18.12: the file of a removed parked attachment job is remembered, and nothing else
/// changes; after «Επαναφορά» and «Δοκιμή ξανά» the job runs from that file.
#[test]
fn a_removed_attachment_job_keeps_its_file_for_a_later_retry() {
    let (_d, repo) = repo();
    let id = job(&repo, 1, JobStatus::ManualDownload);
    assert!(matches!(repo.remove_job(id).unwrap(), omni_core::repository::RemoveOutcome::Removed { .. }));
    let before = repo.get_job(id).unwrap().unwrap();

    assert!(!repo.attach_source(id, "W:/attachments/1/source.mp4").unwrap(), "the job is not revived");
    let row = repo.get_job(id).unwrap().unwrap();
    assert_eq!(row.source_path.as_deref(), Some("W:/attachments/1/source.mp4"));
    assert_eq!((row.status, row.stage), (before.status, before.stage));
    assert_eq!((row.removed_at, row.cleared_at, row.updated_at), (before.removed_at, before.cleared_at, before.updated_at));
    assert!(row.lease_owner.is_none());
    assert!(repo.lease_job("host:1:0", 120).unwrap().is_none(), "nothing is queued");

    assert!(repo.restore_job(id).unwrap());
    assert!(repo.retry_job(id, None).unwrap());
    let leased = repo.lease_job("host:1:0", 120).unwrap().expect("the retry runs");
    assert_eq!((leased.id, leased.source_path.as_deref()), (id, Some("W:/attachments/1/source.mp4")));
}

// ---- P18.17: «Ολοκληρώθηκε» and «Αρχειοθέτηση» ----

/// The `job_outcomes` rows of a job.
fn outcome_rows(dir: &tempfile::TempDir, id: i64) -> Vec<(String, Option<String>)> {
    let conn = rusqlite::Connection::open(dir.path().join("omni.db")).unwrap();
    let mut stmt = conn.prepare("SELECT outcome, touch_reason FROM job_outcomes WHERE job_id = ? ORDER BY id").unwrap();
    let rows = stmt.query_map([id], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
    rows.collect::<rusqlite::Result<_>>().unwrap()
}

/// A job leased by `host:1:0` and moved to `stage`.
fn running_at(repo: &Repository, n: usize, stage: omni_core::models::JobStage) -> i64 {
    let id = job(repo, n, JobStatus::Pending);
    assert!(repo.lease_job_by_id(id, "host:1:0", 120).unwrap());
    assert!(repo.set_stage(id, "host:1:0", stage).unwrap());
    id
}

/// Concurrency risk 1 and 11: the worker holding the lease loses it in the
/// same transaction as the mark, and every guarded write it tries after is
/// refused; a second press changes nothing.
/// Negative control: skipping the `cancel_in` call in `mark_job_done` lets
/// `finish` succeed and this test fails.
#[test]
fn marking_done_stops_a_running_job_and_the_worker_can_write_nothing() {
    use omni_core::models::JobStage;
    use omni_core::repository::DoneOutcome;
    let (_d, repo) = repo();
    let id = running_at(&repo, 1, JobStage::Download);
    assert_eq!(repo.mark_job_done(id, "mcr-test").unwrap(), DoneOutcome::Closed { was: JobStatus::Running });
    assert!(!repo.owns_lease(id, "host:1:0").unwrap(), "the worker keeps its lease");
    assert!(!repo.set_stage(id, "host:1:0", JobStage::Probe).unwrap());
    assert!(!repo.set_delivered_file(id, "host:1:0", "W:/x.mxf", 1.0).unwrap());
    assert!(!repo.finish(id, "host:1:0", JobStatus::Completed, None, None, Some("W:/x.mxf")).unwrap());
    let row = repo.get_job(id).unwrap().unwrap();
    assert_eq!(row.status, JobStatus::Cancelled);
    assert!(row.done_at.is_some());
    assert_eq!(row.done_by.as_deref(), Some("mcr-test"));
    assert!(row.removed_at.is_none() && row.cleared_at.is_none(), "it leaves the desk");
    assert!(row.file_path.is_none());
    assert_eq!(row.touch_reason.as_deref(), Some("marked_done"));
    assert_eq!(repo.mark_job_done(id, "mcr-test").unwrap(), DoneOutcome::NotMarkable, "twice");
}

/// Concurrency risk 2: the file goes to the watchfolder, or is there.
#[test]
fn marking_done_while_delivering_or_after_delivery_is_refused() {
    use omni_core::models::JobStage;
    use omni_core::repository::{DoneOutcome, RemoveOutcome};
    let (_d, repo) = repo();
    let delivering = running_at(&repo, 1, JobStage::Deliver);
    assert_eq!(repo.mark_job_done(delivering, "mcr-test").unwrap(), DoneOutcome::TooLate);
    let row = repo.get_job(delivering).unwrap().unwrap();
    assert_eq!((row.status, row.stage), (JobStatus::Running, JobStage::Deliver));
    assert!(row.done_at.is_none() && row.removed_at.is_none());
    assert!(repo.owns_lease(delivering, "host:1:0").unwrap(), "the worker keeps its lease");

    for (n, status) in [(10, JobStatus::Completed), (11, JobStatus::CompletedManual)] {
        let id = job(&repo, n, status);
        assert_eq!(repo.mark_job_done(id, "mcr-test").unwrap(), DoneOutcome::NotMarkable, "{status:?}");
        let row = repo.get_job(id).unwrap().unwrap();
        assert_eq!(row.status, status);
        assert!(row.done_at.is_none());
    }
    let removed = review_job(&repo, 20, "LOGIN_REQUIRED");
    assert!(matches!(repo.remove_job(removed).unwrap(), RemoveOutcome::Removed { .. }));
    assert_eq!(repo.mark_job_done(removed, "mcr-test").unwrap(), DoneOutcome::NotMarkable);
    assert_eq!(repo.get_job(removed).unwrap().unwrap().status, JobStatus::RequiresReview);
    assert_eq!(repo.mark_job_done(99_999, "mcr-test").unwrap(), DoneOutcome::NotMarkable);
}

/// One button, two meanings (lead decision 2): a job that waits for a person
/// is put into Dalet by hand (COMPLETED_MANUAL); one that waits in the queue
/// or was cancelled is closed (CANCELLED + done_at). Either way it leaves the
/// review, approval, live and late lists and the "waiting now" count.
#[test]
fn marking_done_ends_a_job_that_waits_for_a_person() {
    use omni_core::repository::DoneOutcome;
    let (_d, repo) = repo();
    let hidden = JobsFilter { include_hidden: true, ..Default::default() };

    let backoff = job(&repo, 1, JobStatus::Pending);
    repo.lease_job("host:1:0", 120).unwrap().expect("lease");
    assert!(repo.requeue_after(backoff, "host:1:0", chrono::Duration::minutes(5), "E_TEST", "later").unwrap());
    let cancelled = job(&repo, 2, JobStatus::Pending);
    assert_eq!(repo.cancel_job(cancelled).unwrap(), omni_core::repository::CancelOutcome::Cancelled);
    for (id, was) in [(backoff, JobStatus::Pending), (cancelled, JobStatus::Cancelled)] {
        assert_eq!(repo.mark_job_done(id, "mcr-test").unwrap(), DoneOutcome::Closed { was });
        let row = repo.get_job(id).unwrap().unwrap();
        assert_eq!(row.status, JobStatus::Cancelled, "{was:?}");
        assert!(row.done_at.is_some() && row.not_before.is_none());
    }

    let mut by_hand = Vec::new();
    for (n, status) in [
        (3, JobStatus::AwaitingApproval),
        (4, JobStatus::RequiresReview),
        (5, JobStatus::ManualDownload),
        (6, JobStatus::Failed),
    ] {
        let id = job(&repo, n, status);
        assert_eq!(repo.mark_job_done(id, "mcr-test").unwrap(), DoneOutcome::ManualDelivery { was: status });
        let row = repo.get_job(id).unwrap().unwrap();
        assert_eq!(row.status, JobStatus::CompletedManual, "{status:?}");
        assert!(row.done_at.is_none(), "put into Dalet by hand has no undo");
        assert_eq!(row.touch_reason.as_deref(), Some("manual_done"));
        by_hand.push(id);
    }

    for view in [JobsView::Approval, JobsView::Late] {
        assert!(ids(&repo, view, 1, 50).0.is_empty(), "{view:?} still lists a marked job");
    }
    assert!(review_ids(&repo, &JobsFilter::default()).is_empty());
    assert!(review_ids(&repo, &hidden).is_empty());
    let live = ids(&repo, JobsView::Live, 1, 50).0;
    for id in [backoff, cancelled] {
        assert!(!live.contains(&id), "a closed job is still live");
    }
    let counts = repo.job_counts(LateAfter::default()).unwrap();
    assert_eq!((counts.review, counts.review_hidden, counts.approval, counts.active), (0, 0, 0, 0));
    assert_eq!(repo.autonomy_report(chrono::Utc::now() - chrono::Duration::hours(1)).unwrap().waiting_now, 0);
}

/// Concurrency risks 3-7 and 13: a daemon restart with a marked job in
/// every prior status. Nothing automatic runs it again: start-up recovery,
/// the reaper, a lease, a second chance, a late attachment, a retry; only
/// «Αναίρεση» and then «Δοκιμή ξανά» do.
/// Negative control: dropping `AND done_at IS NULL` from `retry_job_outcome`
/// fails at the retry step.
#[test]
fn a_marked_done_job_is_never_run_again_after_a_restart() {
    use omni_core::models::JobStage;
    use omni_core::repository::DoneOutcome;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("omni.db");
    let (closed, by_hand, code) = {
        let repo = Repository::new(&path).unwrap();
        // The helpers that run a job lease the next one: those first, the waiting ones last.
        let review = review_job(&repo, 4, "LOGIN_REQUIRED");
        let parked = job(&repo, 5, JobStatus::ManualDownload);
        let failed = job(&repo, 6, JobStatus::Failed);
        let approval = job(&repo, 7, JobStatus::AwaitingApproval);
        let backoff = job(&repo, 2, JobStatus::Pending);
        assert!(repo.lease_job_by_id(backoff, "host:1:0", 120).unwrap());
        assert!(repo.requeue_after(backoff, "host:1:0", chrono::Duration::minutes(5), "E_TEST", "later").unwrap());
        let running = running_at(&repo, 3, JobStage::Transcode);
        let pending = job(&repo, 1, JobStatus::Pending);
        for id in [pending, backoff, running] {
            assert!(matches!(repo.mark_job_done(id, "mcr-test").unwrap(), DoneOutcome::Closed { .. }), "#{id}");
        }
        for id in [review, parked, failed, approval] {
            assert!(matches!(repo.mark_job_done(id, "mcr-test").unwrap(), DoneOutcome::ManualDelivery { .. }), "#{id}");
        }
        (vec![pending, backoff, running], vec![review, parked, failed, approval], "LOGIN_REQUIRED")
    };

    let repo = Repository::new(&path).unwrap();
    repo.recover_on_startup_report("host").unwrap();
    repo.reap_expired_leases().unwrap();
    assert!(repo.lease_job("host:2:0", 120).unwrap().is_none(), "a marked job was leased");
    for &id in closed.iter().chain(&by_hand) {
        assert!(!repo.lease_job_by_id(id, "host:2:0", 120).unwrap(), "#{id} leased by id");
    }
    let moved = repo.second_chance(&[code], None, chrono::Duration::hours(2), "test-cause", "x").unwrap();
    assert!(moved.is_empty(), "second chance revived {moved:?}");
    let parked = by_hand[1];
    assert!(!repo.attach_source(parked, "C:/a/source.mp4").unwrap(), "the attachment revived it");
    for &id in closed.iter().chain(&by_hand) {
        assert!(!repo.retry_job(id, None).unwrap(), "#{id} retried while marked");
    }
    repo.hide_old_review(0).unwrap();
    for &id in &closed {
        let row = repo.get_job(id).unwrap().unwrap();
        assert_eq!(row.status, JobStatus::Cancelled, "#{id}");
        assert!(row.done_at.is_some() && row.lease_owner.is_none(), "#{id}");
    }
    for &id in &by_hand {
        assert_eq!(repo.get_job(id).unwrap().unwrap().status, JobStatus::CompletedManual, "#{id}");
    }

    let id = closed[0];
    assert!(repo.unmark_job_done(id, "mcr-test").unwrap());
    assert!(repo.retry_job(id, None).unwrap(), "«Αναίρεση» then «Δοκιμή ξανά» runs it");
    assert_eq!(repo.get_job(id).unwrap().unwrap().status, JobStatus::Pending);
}

/// The autonomy report: a closed job counts as cancelled and touched
/// (`marked_done`), never as delivered untouched, with exactly one outcome row.
/// Negative control: writing the touch after `cancel_in` gives the reason
/// `cancel` and this test fails.
#[test]
fn autonomy_counts_a_marked_done_job_as_touched_never_as_delivered_untouched() {
    use omni_core::models::JobStage;
    let (dir, repo) = repo();
    let since = chrono::Utc::now() - chrono::Duration::hours(1);
    let review = review_job(&repo, 3, "LOGIN_REQUIRED");
    let running = running_at(&repo, 1, JobStage::Download);
    let pending = job(&repo, 2, JobStatus::Pending);
    for id in [running, pending, review] {
        repo.mark_job_done(id, "mcr-test").unwrap();
    }
    let cancelled_first = job(&repo, 4, JobStatus::Pending);
    repo.cancel_job(cancelled_first).unwrap();
    repo.mark_job_done(cancelled_first, "mcr-test").unwrap();

    let rep = repo.autonomy_report(since).unwrap();
    assert_eq!(rep.totals.delivered_untouched, 0);
    assert_eq!(rep.totals.cancelled, 3);
    assert_eq!(rep.totals.delivered_manual, 1);
    let reason = |k: &str| rep.by_touch_reason.iter().find(|c| c.key == k).map(|c| c.count).unwrap_or(0);
    assert_eq!(reason("marked_done"), 2, "{:?}", rep.by_touch_reason);
    for id in [running, pending] {
        assert_eq!(outcome_rows(&dir, id), vec![("cancelled".to_string(), Some("marked_done".to_string()))], "#{id}");
    }
    assert_eq!(outcome_rows(&dir, review), vec![("delivered_manual".to_string(), Some("manual_done".to_string()))]);
    assert_eq!(outcome_rows(&dir, cancelled_first), vec![("cancelled".to_string(), Some("cancel".to_string()))]);
}

#[test]
fn unmarking_done_keeps_the_job_stopped() {
    use omni_core::repository::RemoveOutcome;
    let (_d, repo) = repo();
    let id = job(&repo, 1, JobStatus::Pending);
    repo.mark_job_done(id, "mcr-test").unwrap();
    assert!(repo.unmark_job_done(id, "mcr-test").unwrap());
    let row = repo.get_job(id).unwrap().unwrap();
    assert_eq!(row.status, JobStatus::Cancelled);
    assert!(row.done_at.is_none() && row.done_by.is_none());
    assert!(!repo.unmark_job_done(id, "mcr-test").unwrap(), "twice");

    let hidden = job(&repo, 2, JobStatus::Pending);
    repo.mark_job_done(hidden, "mcr-test").unwrap();
    assert_eq!(repo.remove_job(hidden).unwrap(), RemoveOutcome::Removed { was: JobStatus::Cancelled });
    assert!(!repo.unmark_job_done(hidden, "mcr-test").unwrap(), "a hidden job is restored first");
    assert!(repo.restore_job(hidden).unwrap());
    assert!(repo.get_job(hidden).unwrap().unwrap().done_at.is_some(), "restore keeps the mark");
    assert!(repo.unmark_job_done(hidden, "mcr-test").unwrap());
}

/// Concurrency risks 10 and 11: archive reads and writes in one transaction;
/// a job in work is refused and left exactly as it was.
/// Negative control: deleting the InWork arm of `archive_job` archives the
/// PENDING job and this test fails.
#[test]
fn archive_refuses_a_job_in_work_and_hides_a_finished_one() {
    use omni_core::models::JobStage;
    use omni_core::repository::JobArchiveOutcome;
    let (_d, repo) = repo();
    let marked = job(&repo, 5, JobStatus::Pending);
    repo.mark_job_done(marked, "mcr-test").unwrap();
    let cases = [
        (job(&repo, 6, JobStatus::Completed), JobStatus::Completed),
        (job(&repo, 7, JobStatus::CompletedManual), JobStatus::CompletedManual),
        (job(&repo, 8, JobStatus::Cancelled), JobStatus::Cancelled),
        (marked, JobStatus::Cancelled),
        (job(&repo, 9, JobStatus::Failed), JobStatus::Failed),
        (job(&repo, 10, JobStatus::RequiresReview), JobStatus::RequiresReview),
        (job(&repo, 11, JobStatus::ManualDownload), JobStatus::ManualDownload),
    ];

    // In work: refused and left exactly as it was (created after the finished ones,
    // whose helper leases the next waiting job).
    let approval = job(&repo, 4, JobStatus::AwaitingApproval);
    let downloading = running_at(&repo, 2, JobStage::Download);
    let delivering = running_at(&repo, 3, JobStage::Deliver);
    let pending = job(&repo, 1, JobStatus::Pending);
    for id in [pending, downloading, delivering, approval] {
        let before = repo.get_job(id).unwrap().unwrap();
        assert_eq!(repo.archive_job(id).unwrap(), JobArchiveOutcome::InWork, "#{id}");
        let row = repo.get_job(id).unwrap().unwrap();
        assert_eq!((row.status, row.stage, row.lease_owner.clone()), (before.status, before.stage, before.lease_owner.clone()));
        assert!(row.removed_at.is_none() && row.cleared_at.is_none() && row.removed_kind.is_none());
    }

    for (id, status) in cases {
        let touched_before = repo.get_job(id).unwrap().unwrap().human_touched;
        assert_eq!(repo.archive_job(id).unwrap(), JobArchiveOutcome::Archived { was: status }, "#{id}");
        let row = repo.get_job(id).unwrap().unwrap();
        assert_eq!(row.status, status, "the status is kept");
        assert!(row.removed_at.is_some() && row.removed_at == row.cleared_at);
        assert_eq!(row.removed_kind.as_deref(), Some("archive"));
        if matches!(status, JobStatus::Failed | JobStatus::RequiresReview | JobStatus::ManualDownload) {
            assert!(row.human_touched);
            assert_eq!(row.touch_reason.as_deref(), Some("archive"));
        } else {
            assert_eq!(row.human_touched, touched_before, "archive touched a finished job");
        }
        assert_eq!(repo.archive_job(id).unwrap(), JobArchiveOutcome::NotArchivable, "twice");
        assert!(repo.restore_job(id).unwrap());
        let row = repo.get_job(id).unwrap().unwrap();
        assert!(row.removed_at.is_none() && row.removed_kind.is_none());
        assert_eq!(row.status, status);
        assert_eq!(row.done_at.is_some(), id == marked, "restore keeps the mark");
    }
    assert_eq!(repo.archive_job(99_999).unwrap(), JobArchiveOutcome::NotArchivable);
}

/// Concurrency risks 6 and 7: an archived job waiting for a person is not
/// revived by a second chance nor by its attachment.
#[test]
fn an_archived_review_job_is_not_revived() {
    use omni_core::repository::JobArchiveOutcome;
    let (_d, repo) = repo();
    let review = review_job(&repo, 1, "LOGIN_REQUIRED");
    assert!(matches!(repo.archive_job(review).unwrap(), JobArchiveOutcome::Archived { .. }));
    let moved = repo
        .second_chance(&["LOGIN_REQUIRED"], None, chrono::Duration::hours(2), "cookies:example.gr:20261211", "νέα cookies")
        .unwrap();
    assert!(moved.is_empty(), "{moved:?}");
    assert_eq!(repo.get_job(review).unwrap().unwrap().status, JobStatus::RequiresReview);

    let parked = job(&repo, 2, JobStatus::ManualDownload);
    assert!(matches!(repo.archive_job(parked).unwrap(), JobArchiveOutcome::Archived { .. }));
    assert!(!repo.attach_source(parked, "W:/attachments/2/source.mp4").unwrap());
    let row = repo.get_job(parked).unwrap().unwrap();
    assert_eq!(row.status, JobStatus::ManualDownload);
    assert_eq!(row.source_path.as_deref(), Some("W:/attachments/2/source.mp4"));
    assert!(repo.lease_job("host:1:0", 120).unwrap().is_none());
}

// ---- R2: a delivery whose result is unknown is left alone ----

/// A job whose rename into the watchfolder was tried and whose result the
/// share could not tell: waiting (PENDING, delivery_wait = 1) with its marker.
fn delivery_unknown(dir: &tempfile::TempDir, repo: &Repository, n: usize) -> i64 {
    use omni_core::models::JobStage;
    let id = running_at(repo, n, JobStage::Deliver);
    let watch = dir.path().join("watch").join(format!("{n}_PAPADAKI_STORY.mxf"));
    assert!(repo.mark_delivering(id, "host:1:0", &watch.to_string_lossy(), 4096).unwrap());
    let ready = dir.path().join("temp").join("jobs").join(id.to_string()).join("out.mxf");
    assert!(repo.park_for_delivery(id, "host:1:0", &ready.to_string_lossy(), 4096, "00", 1.0).unwrap());
    assert!(repo.requeue_waiting_delivery(id, "host:1:0", chrono::Duration::zero(), "waits").unwrap());
    id
}

/// R2: «Αφαίρεση», «Ακύρωση» and «Ολοκληρώθηκε» refuse a job whose file may
/// already be in Dalet; one that waits with nothing renamed yet is removable.
/// Negative control: dropping the R2 predicate from `remove_in` fails the
/// remove step.
#[test]
fn a_job_whose_delivery_result_is_unknown_is_not_removed_cancelled_or_closed() {
    use omni_core::repository::{CancelOutcome, DoneOutcome, RemoveOutcome};
    let (dir, repo) = repo();
    let id = delivery_unknown(&dir, &repo, 1);
    let before = repo.get_job(id).unwrap().unwrap();
    assert_eq!((before.status, before.delivery_wait), (JobStatus::Pending, true));
    assert_eq!(repo.remove_job(id).unwrap(), RemoveOutcome::TooLate);
    assert_eq!(repo.cancel_job(id).unwrap(), CancelOutcome::TooLate);
    assert_eq!(repo.mark_job_done(id, "mcr-test").unwrap(), DoneOutcome::TooLate);
    let row = repo.get_job(id).unwrap().unwrap();
    assert_eq!((row.status, row.delivery_wait), (JobStatus::Pending, true));
    assert!(row.removed_at.is_none() && row.cleared_at.is_none() && row.done_at.is_none());
    assert_eq!(row.ready_path, before.ready_path, "the waiting file is kept");

    // Waiting for the share with nothing renamed yet (no marker): removable as before.
    let plain = running_at(&repo, 2, omni_core::models::JobStage::Deliver);
    let ready = dir.path().join("temp").join("jobs").join(plain.to_string()).join("out.mxf");
    assert!(repo.park_for_delivery(plain, "host:1:0", &ready.to_string_lossy(), 4096, "00", 1.0).unwrap());
    assert!(repo.requeue_waiting_delivery(plain, "host:1:0", chrono::Duration::zero(), "waits").unwrap());
    assert!(repo.get_job(plain).unwrap().unwrap().delivery_wait);
    assert_eq!(repo.remove_job(plain).unwrap(), RemoveOutcome::Removed { was: JobStatus::Pending });
    assert_eq!(repo.get_job(plain).unwrap().unwrap().status, JobStatus::Cancelled);
}
