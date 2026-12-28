//! P18.29: an X post with several videos, against a real queue: every video is
//! its own job, a retry or the same post sent again queues nothing twice.

use omni_broadcast::article::{queue_post_items, queued_children, x_post_others};
use omni_core::models::{Enqueued, Job, JobStatus, NewJob};
use omni_core::repository::{Repository, DEFAULT_DEDUP_WINDOW_HOURS};

const SENT: &str = "https://x.com/NewsDeskOne/status/1900000000000000001?s=20";
const POST: &str = "https://x.com/i/status/1900000000000000001";
const OWNER: &str = "host:1:1";

fn item(k: u32) -> String {
    format!("{POST}#omni-item={k}")
}

fn leased_post_job() -> (tempfile::TempDir, Repository, Job) {
    let dir = tempfile::tempdir().unwrap();
    let repo = Repository::new(dir.path().join("omni.db")).unwrap();
    let mut j = NewJob::new(SENT, "1_MCR_SEISMOS", "MCR");
    j.keyword = "SEISMOS".into();
    j.priority = 3;
    j.email_message_id = Some("<m1@example.gr>".into());
    j.group_code = Some("NEWS".into());
    repo.enqueue(&j, DEFAULT_DEDUP_WINDOW_HOURS).unwrap();
    let job = repo.lease_job(OWNER, 180).unwrap().unwrap();
    (dir, repo, job)
}

fn children(repo: &Repository, id: i64) -> Vec<Job> {
    let mut jobs: Vec<Job> = repo.get_all_jobs().unwrap().into_iter().filter(|j| j.parent_job_id == Some(id)).collect();
    jobs.sort_by_key(|j| j.id);
    jobs
}

/// Ends every PENDING child in `status`, as a worker that took it would.
fn end_children(repo: &Repository, status: JobStatus) {
    while let Some(c) = repo.lease_job("host:2:1", 180).unwrap() {
        assert!(repo.finish(c.id, "host:2:1", status, Some("NO_STREAM_FOUND"), Some("test"), None).unwrap());
    }
}

/// T10 KEY: a post with three videos is three jobs, each its own key.
#[test]
fn a_post_with_three_videos_is_three_jobs() {
    let (_dir, repo, mut job) = leased_post_job();
    let planned = queue_post_items(&repo, OWNER, &mut job, &x_post_others(POST, 3), &[]);
    assert_eq!(planned, vec![item(2), item(3)]);

    assert_eq!((job.index_str.as_str(), job.slug.as_str()), ("1A", "01A_MCR_SEISMOS"));
    let row = repo.get_job(job.id).unwrap().unwrap();
    assert_eq!((row.index_str.as_str(), row.slug.as_str()), ("1A", "01A_MCR_SEISMOS"));

    let kids = children(&repo, job.id);
    let summary: Vec<(&str, &str, JobStatus)> = kids.iter().map(|j| (j.url.as_str(), j.slug.as_str(), j.status)).collect();
    assert_eq!(
        summary,
        vec![(item(2).as_str(), "01B_MCR_SEISMOS", JobStatus::Pending), (item(3).as_str(), "01C_MCR_SEISMOS", JobStatus::Pending)]
    );
    assert!(kids.iter().all(|j| j.priority == 3 && j.email_message_id.as_deref() == Some("<m1@example.gr>")), "{kids:?}");
    assert!(kids.iter().all(|j| j.group_code.as_deref() == Some("NEWS") && j.max_videos.is_none() && j.extraction_method.is_none()));

    let mut keys: Vec<String> = repo.get_all_jobs().unwrap().into_iter().map(|j| j.url_normalized.unwrap_or_default()).collect();
    keys.sort();
    keys.dedup();
    assert_eq!(keys.len(), 3, "three distinct dedup keys: {keys:?}");

    let events = repo.get_job_events(job.id, 100).unwrap();
    assert!(events.iter().any(|e| e.message.contains("The post holds 3 videos") && e.message.contains("1B, 1C")), "{events:?}");
}

/// T11: a retry of job 1 queues nothing new, even when its items ended in
/// review (dedup alone would not stop that). The control: without the children
/// passed in, the same call queues them again.
#[test]
fn a_retry_never_queues_the_items_again() {
    for pass_children in [true, false] {
        let (_dir, repo, mut job) = leased_post_job();
        queue_post_items(&repo, OWNER, &mut job, &x_post_others(POST, 3), &[]);
        end_children(&repo, JobStatus::RequiresReview);
        let before = repo.get_all_jobs().unwrap().len();
        assert_eq!(before, 3);

        let mut again = repo.get_job(job.id).unwrap().unwrap();
        let queued = if pass_children { queued_children(&repo.jobs_with_children(job.id).unwrap(), job.id) } else { Vec::new() };
        let planned = queue_post_items(&repo, OWNER, &mut again, &x_post_others(POST, 3), &queued);
        assert_eq!(planned, vec![item(2), item(3)], "the items stay out of job 1's own extraction");
        assert_eq!(again.index_str, "1A");
        let after = repo.get_all_jobs().unwrap().len();
        if pass_children {
            assert_eq!(after, before, "a retry queued an item again");
        } else {
            assert_eq!(after, before + 2, "the control: without the children the items are queued again");
        }
    }
}

/// T12: the same post sent again by the same journalist is deduplicated item by item.
#[test]
fn the_same_post_sent_again_is_deduplicated_item_by_item() {
    let (_dir, repo, mut job) = leased_post_job();
    queue_post_items(&repo, OWNER, &mut job, &x_post_others(POST, 3), &[]);
    let second = children(&repo, job.id)[0].clone();

    let again = repo.enqueue(&NewJob::new("https://twitter.com/NewsDeskOne/status/1900000000000000001", "1_MCR_SEISMOS", "MCR"), DEFAULT_DEDUP_WINDOW_HOURS).unwrap();
    assert_eq!(again, Enqueued::DuplicateActive { existing_id: job.id });
    let again = repo.enqueue(&NewJob::new(item(2), "1B_MCR_SEISMOS", "MCR"), DEFAULT_DEDUP_WINDOW_HOURS).unwrap();
    assert_eq!(again, Enqueued::DuplicateActive { existing_id: second.id });

    let leased = repo.lease_job("host:2:1", 180).unwrap().unwrap();
    assert_eq!(leased.id, second.id);
    assert!(repo.finish(second.id, "host:2:1", JobStatus::Completed, None, None, Some("C:/watch/1B_MCR_SEISMOS.mxf")).unwrap());
    let again = repo.enqueue(&NewJob::new(item(2), "1B_MCR_SEISMOS", "MCR"), DEFAULT_DEDUP_WINDOW_HOURS).unwrap();
    assert_eq!(again, Enqueued::DuplicateRecent { existing_id: second.id });
}

/// T13: a job that is no longer ours queues nothing and is not renamed.
#[test]
fn a_lost_lease_queues_nothing() {
    let (_dir, repo, mut job) = leased_post_job();
    assert!(queue_post_items(&repo, "host:9:9", &mut job, &x_post_others(POST, 3), &[]).is_empty());
    assert_eq!(repo.get_all_jobs().unwrap().len(), 1);
    assert_eq!((job.index_str.as_str(), job.slug.as_str()), ("1", "1_MCR_SEISMOS"));
    assert_eq!(repo.get_job(job.id).unwrap().unwrap().slug, "1_MCR_SEISMOS");
}

/// T14: a post with one video is left exactly as it was.
#[test]
fn a_single_video_post_is_left_exactly_as_it_was() {
    let (_dir, repo, mut job) = leased_post_job();
    assert!(queue_post_items(&repo, OWNER, &mut job, &x_post_others(POST, 1), &[]).is_empty());
    assert_eq!(repo.get_all_jobs().unwrap().len(), 1);
    assert_eq!((job.index_str.as_str(), job.slug.as_str()), ("1", "1_MCR_SEISMOS"));
    let row = repo.get_job(job.id).unwrap().unwrap();
    assert_eq!((row.index_str.as_str(), row.slug.as_str()), ("1", "1_MCR_SEISMOS"));
    assert!(repo.get_job_events(job.id, 100).unwrap().iter().all(|e| !e.message.contains("The post holds")));
}
