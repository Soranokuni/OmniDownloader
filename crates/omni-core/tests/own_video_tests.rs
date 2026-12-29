//! P25.3: a job sent as a post that holds several videos makes one of them. The row's link
//! stays the post, so the video it took is recorded beside it (`queue.own_video`) and the
//! duplicate rules see both: never the same video twice for one journalist.
//!
//! All names, links and ids are invented (the repository is public).

use anyhow::Result;
use chrono::{Duration, Utc};
use rusqlite::params;
use tempfile::TempDir;

use omni_core::clip::ClipDecision;
use omni_core::models::{Enqueued, JobStatus, NewJob};
use omni_core::repository::{Claim, Repository, RunAgain, DEFAULT_DEDUP_WINDOW_HOURS as HOURS};
use omni_core::timestamps;

const POST: &str = "https://www.facebook.com/groups/100200300/permalink/400500600/";
const POST_AGAIN: &str = "https://www.facebook.com/groups/100200300/posts/400500600/";
/// The first video, by its own link and by its key.
const V1: &str = "https://www.facebook.com/watch/?v=11&mibextid=abc";
const K1: &str = "https://www.facebook.com/watch?v=11";
const K2: &str = "https://www.facebook.com/watch?v=22";

fn repo() -> (TempDir, Repository) {
    let dir = TempDir::new().unwrap();
    let repo = Repository::new(dir.path().join("omni.db")).unwrap();
    (dir, repo)
}

fn queue(repo: &Repository, url: &str, journalist: &str) -> Enqueued {
    repo.enqueue(&NewJob::new(url, format!("1_{journalist}_TEST"), journalist), HOURS).unwrap()
}

/// `url` queued for `journalist` and leased by worker `w{id}`.
fn running(repo: &Repository, url: &str, journalist: &str) -> (i64, String) {
    let id = match queue(repo, url, journalist) {
        Enqueued::Created { id } => id,
        other => panic!("{url}: {other:?}"),
    };
    let owner = format!("w{id}");
    assert!(repo.lease_job_by_id(id, &owner, 180).unwrap());
    (id, owner)
}

fn set(dir: &TempDir, text: &str, p: impl rusqlite::Params) {
    rusqlite::Connection::open(dir.path().join("omni.db")).unwrap().execute(text, p).unwrap();
}

/// Job `id` stands as `status`, delivered (if it was) `hours` ago.
fn stands(dir: &TempDir, id: i64, status: &str, hours: i64) {
    let at = timestamps::format(Utc::now() - Duration::hours(hours));
    set(dir, "UPDATE queue SET status = ?1, completed_at = ?2, updated_at = ?2 WHERE id = ?3", params![status, at, id]);
}

/// A post's job that took the first video.
fn post_with_video(repo: &Repository, journalist: &str) -> (i64, String) {
    let (id, owner) = running(repo, POST, journalist);
    assert_eq!(repo.claim_own_video(id, &owner, K1, HOURS).unwrap(), Claim::Taken);
    (id, owner)
}

#[test]
fn a_claimed_video_is_recorded_and_the_link_stays() -> Result<()> {
    let (_d, repo) = repo();
    assert_eq!(omni_core::urlnorm::normalize(V1), K1);
    let (id, owner) = post_with_video(&repo, "ANNA");
    assert_eq!(repo.own_video(id)?.as_deref(), Some(K1));
    assert_eq!(repo.get_job(id)?.unwrap().url, POST);
    assert_eq!(repo.claim_own_video(id, &owner, K1, HOURS)?, Claim::Taken, "asked again");
    assert_eq!(repo.claim_own_video(id, &owner, K2, HOURS)?, Claim::Taken);
    assert_eq!(repo.own_video(id)?.as_deref(), Some(K2), "one video a job");
    Ok(())
}

/// Another job of the journalist has the video, by its link or taken from a post.
/// Negative control: `OR own_video = ?1` out of the two statements of `duplicate_of`.
#[test]
fn a_video_another_job_has_is_refused() -> Result<()> {
    for by_link in [true, false] {
        for (status, hours, held) in [
            ("PENDING", 0, true),
            ("RUNNING", 0, true),
            ("AWAITING_APPROVAL", 0, true),
            ("COMPLETED", 1, true),
            ("COMPLETED_MANUAL", 1, true),
            ("COMPLETED", HOURS + 1, false),
            ("REQUIRES_REVIEW", 0, false),
            ("CANCELLED", 0, false),
        ] {
            let (dir, repo) = repo();
            let other = if by_link { queue(&repo, V1, "ANNA").job_id() } else { post_with_video(&repo, "ANNA").0 };
            stands(&dir, other, status, hours);
            let (id, owner) = running(&repo, POST_AGAIN, "ANNA");
            let (want, own) = if held { (Claim::Held { by: other }, None) } else { (Claim::Taken, Some(K1.to_string())) };
            assert_eq!(repo.claim_own_video(id, &owner, K1, HOURS)?, want, "{status} by_link {by_link}");
            assert_eq!(repo.own_video(id)?, own, "{status} by_link {by_link}");
        }
    }
    Ok(())
}

/// Each journalist gets the video in their own folder; the `MCR` placeholder of an
/// unresolved mail blocks while it is queued or running, as it does in `enqueue`.
#[test]
fn another_journalists_video_is_not_refused() -> Result<()> {
    for (theirs, held) in [("JOHNSON", false), ("MCR", true)] {
        let (_d, repo) = repo();
        let (other, _) = post_with_video(&repo, theirs);
        let (id, owner) = running(&repo, POST_AGAIN, "ANNA");
        let want = if held { Claim::Held { by: other } } else { Claim::Taken };
        assert_eq!(repo.claim_own_video(id, &owner, K1, HOURS)?, want, "{theirs}");
    }
    Ok(())
}

/// A job another worker has, one the reaper gave back, and a cancelled one: nothing is written.
#[test]
fn only_the_worker_with_the_lease_claims() -> Result<()> {
    for change in [
        "UPDATE queue SET lease_owner = 'other' WHERE id = ?1",
        "UPDATE queue SET status = 'PENDING', lease_owner = NULL WHERE id = ?1",
        "UPDATE queue SET status = 'CANCELLED' WHERE id = ?1",
    ] {
        let (dir, repo) = repo();
        let (id, owner) = running(&repo, POST, "ANNA");
        set(&dir, change, [id]);
        assert_eq!(repo.claim_own_video(id, &owner, K1, HOURS)?, Claim::NotOurs, "{change}");
        assert_eq!(repo.own_video(id)?, None, "{change}");
    }
    Ok(())
}

/// The video's own link, sent after the post: no second job while the post's job is active or
/// has delivered; a job in review keeps nobody from the video.
#[test]
fn the_videos_own_link_is_a_duplicate_of_the_posts_job() -> Result<()> {
    for (status, hours) in [("PENDING", 0), ("RUNNING", 0), ("COMPLETED", 1), ("COMPLETED", HOURS + 1), ("REQUIRES_REVIEW", 0)] {
        let (dir, repo) = repo();
        let (id, _) = post_with_video(&repo, "ANNA");
        stands(&dir, id, status, hours);
        let got = queue(&repo, V1, "ANNA");
        match (status, hours) {
            ("PENDING" | "RUNNING", _) => assert_eq!(got, Enqueued::DuplicateActive { existing_id: id }, "{status}"),
            ("COMPLETED", 1) => assert_eq!(got, Enqueued::DuplicateRecent { existing_id: id }),
            _ => assert!(matches!(got, Enqueued::Created { .. }), "{status}: {got:?}"),
        }
    }
    Ok(())
}

/// The video belongs to the row's link. Negative control: `own_video` left alone by
/// `retry_job_outcome` and `set_leased_job_url`.
#[test]
fn a_new_link_forgets_the_video_and_a_plain_retry_keeps_it() -> Result<()> {
    let (dir, repo) = repo();
    let (id, _) = post_with_video(&repo, "ANNA");
    stands(&dir, id, "REQUIRES_REVIEW", 0);
    assert!(repo.retry_job(id, None)?);
    assert_eq!(repo.own_video(id)?.as_deref(), Some(K1), "a retry of the same link");
    assert!(repo.retry_job(id, Some(POST))?);
    assert_eq!(repo.own_video(id)?.as_deref(), Some(K1), "the same link given by hand");
    assert!(repo.retry_job(id, Some("https://news.example/story"))?);
    assert_eq!(repo.own_video(id)?, None, "another link");

    let (id, owner) = post_with_video(&repo, "ANNA");
    assert!(repo.set_leased_job_url(id, &owner, "https://news.example/other")?);
    assert_eq!(repo.own_video(id)?, None, "a corrected link");
    Ok(())
}

/// Two posts' jobs on two connections ask for one video at the same moment: exactly one
/// gets it, and the other is told whose it is.
#[test]
fn of_two_claims_at_once_one_wins() -> Result<()> {
    for round in 0..20 {
        let (dir, repo) = repo();
        let jobs = [running(&repo, POST, "ANNA"), running(&repo, POST_AGAIN, "ANNA")];
        let gate = std::sync::Barrier::new(2);
        let got: Vec<Claim> = std::thread::scope(|s| {
            let ask = |(id, owner): (i64, String)| {
                let (gate, db) = (&gate, dir.path().join("omni.db"));
                s.spawn(move || {
                    let repo = Repository::new(db).unwrap();
                    gate.wait();
                    repo.claim_own_video(id, &owner, K1, HOURS).unwrap()
                })
            };
            let threads = jobs.clone().map(ask);
            threads.map(|t| t.join().unwrap()).to_vec()
        });
        let want = [[Claim::Taken, Claim::Held { by: jobs[0].0 }], [Claim::Held { by: jobs[1].0 }, Claim::Taken]];
        assert!(want.iter().any(|w| got == w), "round {round}: {got:?}");
    }
    Ok(())
}

/// MCR runs the video's own job again: the post's job that has it, or that may have put it in
/// Dalet, is its twin.
#[test]
fn a_rerun_of_the_videos_own_job_sees_the_posts_job() -> Result<()> {
    for (change, twin) in [
        ("UPDATE queue SET status = 'PENDING' WHERE id = ?1", true),
        ("UPDATE queue SET status = 'REQUIRES_REVIEW', error_code = 'DELIVERY_UNCONFIRMED' WHERE id = ?1", true),
        ("UPDATE queue SET status = 'REQUIRES_REVIEW', error_code = 'HTTP_403' WHERE id = ?1", false),
    ] {
        let (dir, repo) = repo();
        let direct = queue(&repo, V1, "ANNA").job_id();
        stands(&dir, direct, "REQUIRES_REVIEW", 0);
        let (id, _) = post_with_video(&repo, "ANNA");
        set(&dir, change, [id]);
        let want = if twin { RunAgain::Twin(id) } else { RunAgain::Queued };
        assert_eq!(repo.retry_job_outcome(direct, None)?, want, "{change}");
    }
    Ok(())
}

/// The desk chose what of a post's long video goes to Dalet: such a run is made from the kept
/// file and does not claim the video again, so running it again asks for the video's twin here.
#[test]
fn a_decided_long_video_of_a_post_is_not_run_again_beside_a_twin() -> Result<()> {
    for (state, refused) in [(Some("whole"), true), (None, false)] {
        let (dir, repo) = repo();
        let (id, _) = post_with_video(&repo, "ANNA");
        set(
            &dir,
            "UPDATE queue SET status = 'REQUIRES_REVIEW', lease_owner = NULL, lease_expires_at = NULL, error_code = 'NETWORK', clip_state = ?1 WHERE id = ?2",
            params![state, id],
        );
        let by_hand = queue(&repo, V1, "ANNA").job_id();
        assert_ne!(by_hand, id);
        stands(&dir, by_hand, "COMPLETED", 1);
        if refused {
            assert_eq!(repo.decide_clip_outcome(id, ClipDecision::Whole, "mcr")?, RunAgain::Twin(by_hand));
            assert_eq!(repo.retry_job_outcome(id, None)?, RunAgain::Twin(by_hand));
        }
        let moved = repo.second_chance(&["NETWORK"], None, Duration::hours(2), "ytdlp:2026.12.28", "νέο yt-dlp")?;
        assert_eq!(moved.is_empty(), refused, "{state:?}: {moved:?}");
        if !refused {
            // Any other run asks for the video itself.
            stands(&dir, id, "REQUIRES_REVIEW", 0);
            assert_eq!(repo.retry_job_outcome(id, None)?, RunAgain::Queued);
        }
    }
    Ok(())
}

/// Another journalist sent the same post: their job reads the post itself, since the first
/// one's file is one video of it.
#[test]
fn a_posts_file_is_not_reused_for_another_journalists_post() -> Result<()> {
    for own in [true, false] {
        let (_d, repo) = repo();
        let (john, owner) = if own { post_with_video(&repo, "JOHNSON") } else { running(&repo, POST, "JOHNSON") };
        assert!(repo.set_archived_source(john, &owner, r"C:\archive\1.mp4")?);
        assert!(repo.finish(john, &owner, JobStatus::Completed, None, None, None)?);
        let (george, _) = running(&repo, POST, "GEORGES");
        assert_eq!(repo.get_job(george)?.unwrap().same_video_as, Some(john));
        assert_eq!(repo.reusable_source(george)?.is_none(), own);
    }
    Ok(())
}

/// A mail read again by itself: its link to the video the post's job took has a job already.
#[test]
fn a_mail_read_again_finds_the_job_that_took_the_video() -> Result<()> {
    let (_d, repo) = repo();
    let mut new = NewJob::new(POST, "1_ANNA_TEST", "ANNA");
    new.email_message_id = Some("<post@mail.example>".into());
    let id = repo.enqueue(&new, HOURS)?.job_id();
    assert!(repo.lease_job_by_id(id, "w", 180)?);
    assert_eq!(repo.job_of_mail("<post@mail.example>", V1)?, None);
    assert_eq!(repo.claim_own_video(id, "w", K1, HOURS)?, Claim::Taken);
    assert_eq!(repo.job_of_mail("<post@mail.example>", V1)?.map(|j| j.0), Some(id));
    assert_eq!(repo.job_of_mail("<another@mail.example>", V1)?, None);
    Ok(())
}

/// When the rules of the keys change, the videos taken from posts are brought up too.
#[test]
fn a_new_rule_for_the_keys_covers_the_videos_of_posts() -> Result<()> {
    let (dir, repo) = repo();
    let (id, _) = post_with_video(&repo, "ANNA");
    drop(repo);
    set(&dir, "UPDATE queue SET own_video = ?1 WHERE id = ?2", params![V1, id]);
    set(&dir, "UPDATE app_meta SET value = '1' WHERE key = 'url_normalize_version'", []);
    let repo = Repository::new(dir.path().join("omni.db"))?;
    assert_eq!(repo.own_video(id)?.as_deref(), Some(K1));
    Ok(())
}
