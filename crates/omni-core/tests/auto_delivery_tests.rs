//! When a repair recipe may deliver without MCR (P10.16a): `recipe_trusted_on`,
//! and «Λάθος βίντεο» on a video that was delivered that way. Real SQLite files;
//! every name and address is invented.

use anyhow::Result;
use chrono::Utc;
use rusqlite::{params, Connection};
use tempfile::TempDir;

use omni_core::models::{JobStatus, NewJob};
use omni_core::recipe_score::{Event, InsertOutcome, NewRecipe, Origin, ScopeKind};
use omni_core::repository::{AttemptEnd, Repository, WrongVideoOutcome, DEFAULT_DEDUP_WINDOW_HOURS};

const DOMAIN: &str = "news.example";
const URL: &str = "https://cdn.news.example/v/a.mp4?token=abc";

struct Rig {
    _dir: TempDir,
    db: std::path::PathBuf,
    repo: Repository,
}

fn rig() -> Rig {
    let dir = TempDir::new().unwrap();
    let db = dir.path().join("omni.db");
    let repo = Repository::new(&db).unwrap();
    Rig { _dir: dir, db, repo }
}

impl Rig {
    fn raw(&self) -> Connection {
        Connection::open(&self.db).unwrap()
    }

    fn recipe(&self, tag: &str, origin: Origin) -> (i64, String) {
        let new = NewRecipe {
            scope_kind: ScopeKind::Site,
            scope_key: DOMAIN.into(),
            family: None,
            recipe_json: "{}".into(),
            hash: format!("hash-{tag}"),
            steps_hash: format!("steps-{tag}"),
            dsl_version: 1,
            origin,
        };
        match self.repo.insert_recipe(&new, Utc::now()).unwrap() {
            InsertOutcome::Inserted(id) | InsertOutcome::Merged(id) => (id, new.hash),
            other => panic!("recipe not stored: {other:?}"),
        }
    }

    fn approvals(&self, rid: i64, domain: &str, n: usize) {
        for _ in 0..n {
            self.repo.recipe_event(rid, domain, Event::Approval, Utc::now()).unwrap();
        }
    }

    /// A COMPLETED job whose latest repair attempt delivered without approval.
    fn auto_delivered(&self, n: u32, recipe: Option<(i64, &str)>, outcome: &str) -> i64 {
        let id = self
            .repo
            .enqueue(&NewJob::new(format!("https://news.example/story-{n}"), format!("{n}_ANNA_TEST"), "ANNA"), DEFAULT_DEDUP_WINDOW_HOURS)
            .unwrap()
            .job_id();
        assert!(self.repo.lease_job_by_id(id, "w", 180).unwrap());
        let at = self.repo.start_attempt(id, "hold", Utc::now()).unwrap();
        let end = AttemptEnd {
            rung: Some("recipes".into()),
            outcome: Some(outcome.into()),
            recipe_id: recipe.map(|r| r.0),
            recipe_hash: recipe.map(|r| r.1.to_string()),
            domain: Some(DOMAIN.into()),
            held_url: Some(URL.into()),
            ..Default::default()
        };
        self.repo.finish_attempt(at, &end, Utc::now()).unwrap();
        assert!(self.repo.finish(id, "w", JobStatus::Completed, None, None, Some("watch/clip.mxf")).unwrap());
        id
    }
}

#[test]
fn trust_needs_the_approvals_no_rejection_and_an_active_site_row() -> Result<()> {
    let r = rig();
    let (rid, hash) = r.recipe("one", Origin::Admin);
    r.approvals(rid, DOMAIN, 4);
    assert!(!r.repo.recipe_trusted_on(rid, &hash, DOMAIN, 5)?, "4 approvals are not enough");
    r.approvals(rid, DOMAIN, 1);
    assert!(r.repo.recipe_trusted_on(rid, &hash, DOMAIN, 5)?, "5 approvals, no rejection, active");
    assert!(r.repo.recipe_trusted_on(rid, &hash, DOMAIN, 3)?, "a lower bar trusts it too");
    assert!(!r.repo.recipe_trusted_on(rid, &hash, DOMAIN, 0)?, "0 means never");
    assert!(!r.repo.recipe_trusted_on(rid, &hash, DOMAIN, -2)?, "a negative value means never");
    assert!(!r.repo.recipe_trusted_on(rid, &hash, "other.example", 5)?, "another domain");
    assert!(!r.repo.recipe_trusted_on(rid, "hash-other", DOMAIN, 5)?, "another recipe behind a reused id");
    assert!(!r.repo.recipe_trusted_on(rid + 100, &hash, DOMAIN, 5)?, "no such recipe");
    Ok(())
}

#[test]
fn a_model_recipe_is_trusted_the_same_way_after_real_approvals() -> Result<()> {
    let r = rig();
    let (rid, hash) = r.recipe("llm", Origin::Llm);
    assert!(!r.repo.recipe_trusted_on(rid, &hash, DOMAIN, 5)?);
    r.approvals(rid, DOMAIN, 5);
    assert!(r.repo.recipe_trusted_on(rid, &hash, DOMAIN, 5)?);
    Ok(())
}

#[test]
fn one_rejection_or_a_suspension_ends_the_trust() -> Result<()> {
    let r = rig();
    let (rid, hash) = r.recipe("rej", Origin::Admin);
    r.approvals(rid, DOMAIN, 5);
    assert!(r.repo.recipe_trusted_on(rid, &hash, DOMAIN, 5)?);
    r.repo.recipe_event(rid, DOMAIN, Event::Rejection, Utc::now())?;
    assert!(!r.repo.recipe_trusted_on(rid, &hash, DOMAIN, 5)?, "5 approvals and 1 rejection");

    // Suspended for failing (no rejection) is not trusted either.
    let (fid, fhash) = r.recipe("fail", Origin::Admin);
    r.approvals(fid, DOMAIN, 5);
    for _ in 0..3 {
        r.repo.recipe_event(fid, DOMAIN, Event::CanaryFail, Utc::now())?;
    }
    let state: String = r.raw().query_row("SELECT state FROM recipe_sites WHERE recipe_id = ?", params![fid], |x| x.get(0))?;
    assert_eq!(state, "suspended");
    assert!(!r.repo.recipe_trusted_on(fid, &fhash, DOMAIN, 5)?, "suspended");
    Ok(())
}

#[test]
fn a_retired_recipe_or_barred_steps_are_not_trusted() -> Result<()> {
    let r = rig();
    let (rid, hash) = r.recipe("old", Origin::Admin);
    r.approvals(rid, DOMAIN, 5);
    r.raw().execute("UPDATE recipes SET state = 'retired' WHERE id = ?", params![rid])?;
    assert!(!r.repo.recipe_trusted_on(rid, &hash, DOMAIN, 5)?, "retired");

    let (bid, bhash) = r.recipe("bar", Origin::Admin);
    r.approvals(bid, DOMAIN, 5);
    assert!(r.repo.recipe_trusted_on(bid, &bhash, DOMAIN, 5)?);
    r.raw().execute(
        "INSERT INTO recipe_bars (steps_hash, domain, at) VALUES ('steps-bar', ?, ?)",
        params![DOMAIN, omni_core::timestamps::format(Utc::now())],
    )?;
    assert!(r.repo.recipe_steps_barred("steps-bar", DOMAIN)?);
    assert!(!r.repo.recipe_trusted_on(bid, &bhash, DOMAIN, 5)?, "barred steps");
    Ok(())
}

#[test]
fn an_auto_delivery_is_a_use_not_an_approval() -> Result<()> {
    let r = rig();
    let (rid, hash) = r.recipe("use", Origin::Admin);
    r.approvals(rid, DOMAIN, 5);
    r.repo.recipe_event(rid, DOMAIN, Event::AutoDelivered, Utc::now())?;
    assert_eq!(r.repo.recipe_site_approvals(rid, DOMAIN)?, 5);
    assert!(r.repo.recipe_trusted_on(rid, &hash, DOMAIN, 5)?);
    Ok(())
}

#[test]
fn wrong_video_revokes_the_trust_once_and_skips_the_address() -> Result<()> {
    let r = rig();
    let (rid, hash) = r.recipe("wv", Origin::Admin);
    r.approvals(rid, DOMAIN, 5);
    let id = r.auto_delivered(1, Some((rid, &hash)), "auto_delivered");

    assert_eq!(r.repo.wrong_video_after_auto_delivery(id, "desk", Utc::now())?, WrongVideoOutcome::Recorded);
    assert!(!r.repo.recipe_trusted_on(rid, &hash, DOMAIN, 5)?, "trust is gone at once");
    let (state, rejections, reason): (String, i64, Option<String>) = r.raw().query_row(
        "SELECT state, rejections, suspended_reason FROM recipe_sites WHERE recipe_id = ? AND domain = ?",
        params![rid, DOMAIN],
        |x| Ok((x.get(0)?, x.get(1)?, x.get(2)?)),
    )?;
    assert_eq!((state.as_str(), rejections, reason.as_deref()), ("suspended", 1, Some("rejected")));
    assert_eq!(r.repo.repair_skip_patterns(DOMAIN, Utc::now())?, vec!["cdn.news.example/v/a.mp4".to_string()]);
    assert_eq!(r.repo.get_job(id)?.unwrap().status, JobStatus::Completed, "the job and its file are not touched");
    let events = r.repo.get_job_events(id, 50)?;
    assert!(events.iter().any(|e| e.message.contains("φάκελο παράδοσης")), "a job event says where the file is");

    // A second press does nothing.
    assert_eq!(r.repo.wrong_video_after_auto_delivery(id, "desk", Utc::now())?, WrongVideoOutcome::AlreadyDone);
    let rejections: i64 = r.raw().query_row("SELECT rejections FROM recipe_sites WHERE recipe_id = ?", params![rid], |x| x.get(0))?;
    assert_eq!(rejections, 1, "one rejection, not two");
    assert_eq!(r.repo.get_job_events(id, 50)?.len(), events.len(), "and no second event");
    Ok(())
}

/// P14.3c: a «Λάθος βίντεο» skip saved before the `url` 2.5.9 upgrade (a `^`
/// in the path as sent) still bars the same video, whose pattern today has
/// `%5E`; one saved today is read as it was saved.
#[test]
fn a_skip_saved_before_the_url_upgrade_still_bars_the_video() -> Result<()> {
    let r = rig();
    let until = omni_core::timestamps::format(Utc::now() + chrono::Duration::days(7));
    r.raw().execute("INSERT INTO repair_skips (domain, pattern, until) VALUES (?, ?, ?)", params![DOMAIN, "cdn.news.example/clips/a^b.mp4", until])?;
    r.raw().execute("INSERT INTO repair_skips (domain, pattern, until) VALUES (?, ?, ?)", params![DOMAIN, "cdn.news.example/clips/c%5Ed.mp4", until])?;
    let skips = r.repo.repair_skip_patterns(DOMAIN, Utc::now())?;
    let same = omni_core::urlnorm::skip_pattern("https://cdn.news.example/clips/a^b.mp4?token=9").unwrap();
    assert!(skips.contains(&same), "{same} not in {skips:?}");
    let today = omni_core::urlnorm::skip_pattern("https://cdn.news.example/clips/c^d.mp4").unwrap();
    assert!(skips.contains(&today), "{today} not in {skips:?}");
    assert_eq!(skips.len(), 2);
    Ok(())
}

#[test]
fn wrong_video_on_a_job_that_was_not_auto_delivered_changes_nothing() -> Result<()> {
    let r = rig();
    let (rid, hash) = r.recipe("held", Origin::Admin);
    r.approvals(rid, DOMAIN, 5);
    let id = r.auto_delivered(1, Some((rid, &hash)), "held");
    assert_eq!(r.repo.wrong_video_after_auto_delivery(id, "desk", Utc::now())?, WrongVideoOutcome::NotAutoDelivered);
    assert_eq!(r.repo.wrong_video_after_auto_delivery(9999, "desk", Utc::now())?, WrongVideoOutcome::NotAutoDelivered, "no such job");
    assert!(r.repo.recipe_trusted_on(rid, &hash, DOMAIN, 5)?, "trust untouched");
    assert!(r.repo.repair_skip_patterns(DOMAIN, Utc::now())?.is_empty());
    Ok(())
}

#[test]
fn a_site_row_with_a_rejection_is_not_trusted_even_when_active_with_five_approvals() -> Result<()> {
    let r = rig();
    let (rid, hash) = r.recipe("raw", Origin::Admin);
    r.approvals(rid, DOMAIN, 5);
    assert!(r.repo.recipe_trusted_on(rid, &hash, DOMAIN, 5)?);
    r.raw().execute("UPDATE recipe_sites SET rejections = 1, state = 'active' WHERE recipe_id = ?", params![rid])?;
    assert!(!r.repo.recipe_trusted_on(rid, &hash, DOMAIN, 5)?);
    Ok(())
}

#[test]
fn any_mcr_rejection_of_the_recipes_video_on_the_site_ends_the_trust() -> Result<()> {
    let r = rig();
    let (rid, hash) = r.recipe("na", Origin::Admin);
    r.approvals(rid, DOMAIN, 5);
    // MCR rejected a video of this recipe as "not usable": the site row learns nothing (rejections stay 0).
    let id = r.auto_delivered(1, Some((rid, &hash)), "held");
    r.raw().execute(
        "UPDATE repair_attempts SET mcr_decision = 'rejected', mcr_reason = 'not_usable' WHERE job_id = ?",
        params![id],
    )?;
    let (state, rejections): (String, i64) =
        r.raw().query_row("SELECT state, rejections FROM recipe_sites WHERE recipe_id = ?", params![rid], |x| Ok((x.get(0)?, x.get(1)?)))?;
    assert_eq!((state.as_str(), rejections), ("active", 0));
    assert!(!r.repo.recipe_trusted_on(rid, &hash, DOMAIN, 5)?, "not usable ends the trust");
    // Another domain's rejection does not.
    let (oid, ohash) = r.recipe("na2", Origin::Admin);
    r.approvals(oid, DOMAIN, 5);
    let other = r.auto_delivered(2, Some((oid, &ohash)), "held");
    r.raw().execute(
        "UPDATE repair_attempts SET mcr_decision = 'rejected', mcr_reason = 'other', domain = 'else.example' WHERE job_id = ?",
        params![other],
    )?;
    assert!(r.repo.recipe_trusted_on(oid, &ohash, DOMAIN, 5)?, "a rejection on another site is not this site's");
    Ok(())
}

#[test]
fn a_redownload_takes_the_wrong_video_button_away() -> Result<()> {
    let r = rig();
    let (rid, hash) = r.recipe("redo", Origin::Admin);
    r.approvals(rid, DOMAIN, 5);
    let id = r.auto_delivered(1, Some((rid, &hash)), "auto_delivered");
    assert!(r.repo.redownload_job(id)?);
    assert_eq!(r.repo.wrong_video_after_auto_delivery(id, "desk", Utc::now())?, WrongVideoOutcome::NotAutoDelivered);
    assert!(r.repo.recipe_trusted_on(rid, &hash, DOMAIN, 5)?, "the recipe is untouched");
    let at = r.repo.latest_attempt(id)?.unwrap();
    assert_eq!(at.mcr_decision.as_deref(), Some("superseded"));
    Ok(())
}

// ------------------- the marker written before the delivery, and the purge (P10.16b) --

#[test]
fn the_purge_keeps_an_automatic_delivery_of_a_job_that_still_exists() -> Result<()> {
    let r = rig();
    let (rid, hash) = r.recipe("purge", Origin::Admin);
    let delivered = r.auto_delivered(1, Some((rid, &hash)), "auto_delivered");
    let delivering = r.auto_delivered(2, Some((rid, &hash)), "auto_delivering");
    let held = r.auto_delivered(3, Some((rid, &hash)), "held");
    r.raw().execute("UPDATE repair_attempts SET started_at = '2020-01-01T00:00:00.000Z'", [])?;

    assert_eq!(r.repo.purge_repair_attempts(90)?, 1, "only the held one is old news");
    assert!(r.repo.latest_attempt(delivered)?.is_some(), "the card and the «Νέα λήψη» guard stay");
    assert!(r.repo.latest_attempt(delivering)?.is_some());
    assert!(r.repo.latest_attempt(held)?.is_none());
    // The guard still works after the purge.
    assert!(r.repo.redownload_job(delivered)?);
    assert!(r.repo.job_auto_delivery_superseded(delivered)?);
    // Once the job is gone, so is the row.
    r.repo.delete_job(delivering)?;
    let left: i64 = r.raw().query_row("SELECT COUNT(*) FROM repair_attempts WHERE job_id = ?", params![delivering], |x| x.get(0))?;
    assert_eq!(left, 0);
    Ok(())
}

#[test]
fn an_auto_delivering_marker_on_a_completed_job_is_an_automatic_delivery() -> Result<()> {
    let r = rig();
    let (rid, hash) = r.recipe("marker", Origin::Admin);
    r.approvals(rid, DOMAIN, 5);
    let id = r.auto_delivered(1, Some((rid, &hash)), "auto_delivering");
    assert_eq!(r.repo.wrong_video_after_auto_delivery(id, "desk", Utc::now())?, WrongVideoOutcome::Recorded);
    assert!(!r.repo.recipe_trusted_on(rid, &hash, DOMAIN, 5)?);
    assert_eq!(r.repo.wrong_video_after_auto_delivery(id, "desk", Utc::now())?, WrongVideoOutcome::AlreadyDone);

    // A redownload supersedes it like an 'auto_delivered' one.
    let (oid, ohash) = r.recipe("marker2", Origin::Admin);
    let other = r.auto_delivered(2, Some((oid, &ohash)), "auto_delivering");
    assert!(r.repo.redownload_job(other)?);
    assert!(r.repo.job_auto_delivery_superseded(other)?);
    Ok(())
}

#[test]
fn an_auto_delivering_marker_on_a_job_that_is_not_completed_shows_nothing() -> Result<()> {
    let r = rig();
    let (rid, hash) = r.recipe("running", Origin::Admin);
    r.approvals(rid, DOMAIN, 5);
    let id = r.repo.enqueue(&NewJob::new("https://news.example/story-9", "9_ANNA_TEST", "ANNA"), DEFAULT_DEDUP_WINDOW_HOURS)?.job_id();
    assert!(r.repo.lease_job_by_id(id, "w", 180)?);
    let at = r.repo.start_attempt(id, "hold", Utc::now())?;
    r.repo.mark_attempt_auto_delivering(at, rid, &hash, DOMAIN, URL)?;
    assert_eq!(r.repo.wrong_video_after_auto_delivery(id, "desk", Utc::now())?, WrongVideoOutcome::NotAutoDelivered);
    assert!(r.repo.recipe_trusted_on(rid, &hash, DOMAIN, 5)?, "nothing was learned");
    Ok(())
}

#[test]
fn a_crash_after_the_watchfolder_rename_leaves_an_automatic_delivery_and_tells_mcr() -> Result<()> {
    let r = rig();
    let (rid, hash) = r.recipe("crash", Origin::Admin);
    let owner = "mcr-pc:1:0";
    let id = r.repo.enqueue(&NewJob::new("https://news.example/story-7", "7_ANNA_TEST", "ANNA"), DEFAULT_DEDUP_WINDOW_HOURS)?.job_id();
    assert!(r.repo.lease_job_by_id(id, owner, 3600)?);
    let at = r.repo.start_attempt(id, "hold", Utc::now())?;
    r.repo.mark_attempt_auto_delivering(at, rid, &hash, DOMAIN, URL)?;
    let row = r.repo.latest_attempt(id)?.unwrap();
    assert_eq!((row.outcome.as_deref(), row.recipe_id, row.domain.as_deref(), row.held_url.as_deref()), (Some("auto_delivering"), Some(rid), Some(DOMAIN), Some(URL)));
    assert!(r.repo.set_stage(id, owner, omni_core::models::JobStage::Archive)?);
    // A control: a job in the same state with a plain attempt gets no such note.
    let plain = r.repo.enqueue(&NewJob::new("https://news.example/story-8", "8_ANNA_TEST", "ANNA"), DEFAULT_DEDUP_WINDOW_HOURS)?.job_id();
    assert!(r.repo.lease_job_by_id(plain, "mcr-pc:1:1", 3600)?);
    r.repo.start_attempt(plain, "hold", Utc::now())?;
    assert!(r.repo.set_stage(plain, "mcr-pc:1:1", omni_core::models::JobStage::Archive)?);

    assert_eq!(r.repo.recover_on_startup("mcr-pc")?, 0, "both are finished, none requeued");
    assert_eq!(r.repo.get_job(id)?.unwrap().status, JobStatus::Completed);
    assert_eq!(r.repo.latest_attempt(id)?.unwrap().outcome.as_deref(), Some("auto_delivered"));
    let msg = |j: i64| r.repo.get_job_events(j, 50).unwrap().iter().any(|e| e.message.contains("ανάκτηση μετά από διακοπή"));
    assert!(msg(id), "the job log says so");
    assert!(!msg(plain));
    let audit = r.repo.get_recent_audit_logs(20)?;
    assert!(audit.iter().any(|a| a.category == "REPAIR" && a.message.contains(&format!("Job {id}"))), "an audit row says so");
    // And MCR can call it the wrong video.
    assert_eq!(r.repo.wrong_video_after_auto_delivery(id, "desk", Utc::now())?, WrongVideoOutcome::Recorded);
    Ok(())
}

#[test]
fn a_crash_before_the_rename_never_reads_as_an_automatic_delivery_later() -> Result<()> {
    let r = rig();
    let (rid, hash) = r.recipe("early", Origin::Admin);
    r.approvals(rid, DOMAIN, 5);
    let owner = "mcr-pc:1:0";
    let id = r.repo.enqueue(&NewJob::new("https://news.example/story-9", "9_ANNA_TEST", "ANNA"), DEFAULT_DEDUP_WINDOW_HOURS)?.job_id();
    assert!(r.repo.lease_job_by_id(id, owner, 3600)?);
    let at = r.repo.start_attempt(id, "hold", Utc::now())?;
    r.repo.mark_attempt_auto_delivering(at, rid, &hash, DOMAIN, URL)?;
    // The daemon dies while transcoding: nothing reached the watchfolder.
    assert!(r.repo.set_stage(id, owner, omni_core::models::JobStage::Transcode)?);
    assert_eq!(r.repo.recover_on_startup("mcr-pc")?, 1, "requeued");
    assert_eq!(r.repo.latest_attempt(id)?.unwrap().outcome.as_deref(), Some("interrupted"));

    // The next run delivers on the normal path, writing no attempt of its own.
    assert!(r.repo.lease_job_by_id(id, "mcr-pc:2:0", 3600)?);
    assert!(r.repo.finish(id, "mcr-pc:2:0", JobStatus::Completed, None, None, Some("watch/clip.mxf"))?);
    assert_eq!(r.repo.wrong_video_after_auto_delivery(id, "desk", Utc::now())?, WrongVideoOutcome::NotAutoDelivered);
    assert!(r.repo.recipe_trusted_on(rid, &hash, DOMAIN, 5)?, "the recipe that did not deliver is not punished");
    let skips = r.repo.repair_skip_patterns(DOMAIN, Utc::now())?;
    assert!(skips.is_empty(), "no skip for an address that never went on air");
    Ok(())
}

#[test]
fn a_new_lease_ends_a_marker_the_earlier_run_left_behind() -> Result<()> {
    let r = rig();
    let (rid, hash) = r.recipe("lease", Origin::Admin);
    let id = r.repo.enqueue(&NewJob::new("https://news.example/story-10", "10_ANNA_TEST", "ANNA"), DEFAULT_DEDUP_WINDOW_HOURS)?.job_id();
    assert!(r.repo.lease_job_by_id(id, "mcr-pc:1:0", 3600)?);
    let at = r.repo.start_attempt(id, "hold", Utc::now())?;
    r.repo.mark_attempt_auto_delivering(at, rid, &hash, DOMAIN, URL)?;
    // MCR cancelled it and the daemon died before the worker settled the attempt; later it is retried.
    r.raw().execute("UPDATE queue SET status = 'PENDING', lease_owner = NULL WHERE id = ?", params![id])?;
    assert!(r.repo.lease_job_by_id(id, "mcr-pc:2:0", 3600)?);
    assert_eq!(r.repo.latest_attempt(id)?.unwrap().outcome.as_deref(), Some("interrupted"));
    Ok(())
}

#[test]
fn a_crash_at_deliver_warns_mcr_that_the_video_may_be_on_air() -> Result<()> {
    let r = rig();
    let (rid, hash) = r.recipe("deliver", Origin::Admin);
    let owner = "mcr-pc:1:0";
    let id = r.repo.enqueue(&NewJob::new("https://news.example/story-11", "11_ANNA_TEST", "ANNA"), DEFAULT_DEDUP_WINDOW_HOURS)?.job_id();
    assert!(r.repo.lease_job_by_id(id, owner, 3600)?);
    let at = r.repo.start_attempt(id, "hold", Utc::now())?;
    r.repo.mark_attempt_auto_delivering(at, rid, &hash, DOMAIN, URL)?;
    assert!(r.repo.set_stage(id, owner, omni_core::models::JobStage::Deliver)?);
    // A control at TRANSCODE gets no such warning.
    let early = r.repo.enqueue(&NewJob::new("https://news.example/story-12", "12_ANNA_TEST", "ANNA"), DEFAULT_DEDUP_WINDOW_HOURS)?.job_id();
    assert!(r.repo.lease_job_by_id(early, "mcr-pc:1:1", 3600)?);
    let at2 = r.repo.start_attempt(early, "hold", Utc::now())?;
    r.repo.mark_attempt_auto_delivering(at2, rid, &hash, DOMAIN, URL)?;
    assert!(r.repo.set_stage(early, "mcr-pc:1:1", omni_core::models::JobStage::Transcode)?);

    assert_eq!(r.repo.recover_on_startup("mcr-pc")?, 2, "both requeued");
    let warned = |j: i64| r.repo.get_job_events(j, 50).unwrap().iter().any(|e| e.message.contains("ελέγξτε αν το βίντεο είναι ήδη στο Dalet"));
    assert!(warned(id));
    assert!(!warned(early));
    let audit = r.repo.get_recent_audit_logs(20)?;
    assert!(audit.iter().any(|a| a.category == "REPAIR" && a.message.contains(&format!("Job {id}: interrupted at DELIVER"))));
    assert_eq!(r.repo.latest_attempt(id)?.unwrap().outcome.as_deref(), Some("interrupted"));
    Ok(())
}

// ---- a video of an unnamed player delivered without approval (P28.2) ----

const PLAYER: &str = "player.example-video.test";

impl Rig {
    /// A job leased by `owner`.
    fn leased(&self, n: u32, owner: &str) -> i64 {
        let new = NewJob::new(format!("https://news.example/player-{n}"), format!("{n}_ANNA_TEST"), "ANNA");
        let id = self.repo.enqueue(&new, DEFAULT_DEDUP_WINDOW_HOURS).unwrap().job_id();
        assert!(self.repo.lease_job_by_id(id, owner, 3600).unwrap());
        id
    }

    /// A COMPLETED job whose video the player at `host` gave.
    fn delivered_from_player(&self, n: u32, host: &str) -> i64 {
        let id = self.leased(n, "w");
        assert!(self.repo.set_auto_player(id, "w", host).unwrap());
        assert!(self.repo.finish(id, "w", JobStatus::Completed, None, None, Some("watch/clip.mxf")).unwrap());
        id
    }

    fn player_of(&self, id: i64) -> Option<String> {
        self.raw().query_row("SELECT auto_player_host FROM queue WHERE id = ?", params![id], |r| r.get(0)).unwrap()
    }

    /// What the desk's card reads.
    fn card(&self, id: i64) -> Option<omni_core::repository::PlayerDelivery> {
        let job = self.repo.get_job(id).unwrap().unwrap();
        self.repo.desk_extras(&[&job]).unwrap().players.get(&id).cloned()
    }
}

#[test]
fn a_player_delivery_is_recorded_and_cleared_only_under_the_lease() -> Result<()> {
    let r = rig();
    let id = r.leased(1, "w");
    assert!(!r.repo.set_auto_player(id, "another", PLAYER)?, "another worker's word counts for nothing");
    assert_eq!(r.player_of(id), None);
    assert!(r.repo.set_auto_player(id, "w", PLAYER)?);
    r.repo.clear_auto_player(id, "another")?;
    assert_eq!(r.player_of(id).as_deref(), Some(PLAYER));
    r.repo.clear_auto_player(id, "w")?;
    assert_eq!(r.player_of(id), None);
    // After a cancel the run holds nothing.
    r.repo.cancel_job(id)?;
    assert!(!r.repo.set_auto_player(id, "w", PLAYER)?);
    Ok(())
}

/// A new download run has delivered nothing yet; a finished video that waits for the watchfolder
/// is still the player's.
#[test]
fn a_new_run_forgets_the_player_but_a_wait_for_the_watchfolder_does_not() -> Result<()> {
    let r = rig();
    for (n, waits) in [(1, true), (2, false)] {
        let id = r.leased(n, "w");
        assert!(r.repo.set_auto_player(id, "w", PLAYER)?);
        r.raw().execute("UPDATE queue SET delivery_wait = ?, status = 'PENDING', lease_owner = NULL WHERE id = ?", params![waits, id])?;
        assert!(r.repo.lease_job_by_id(id, "w2", 180)?);
        assert_eq!(r.player_of(id).is_some(), waits, "waits: {waits}");
        r.repo.clear_auto_player(id, "w2")?;
        assert_eq!(r.player_of(id).is_some(), waits, "waits: {waits}");
    }
    Ok(())
}

/// A crash after the watchfolder rename: recovery completes the job, and the player is still on it.
#[test]
fn a_crash_after_the_rename_leaves_the_player_for_wrong_video() -> Result<()> {
    let r = rig();
    let id = r.leased(1, "mcr-pc:1:0");
    assert!(r.repo.set_auto_player(id, "mcr-pc:1:0", PLAYER)?);
    assert!(r.repo.set_stage(id, "mcr-pc:1:0", omni_core::models::JobStage::Archive)?);
    assert_eq!(r.repo.recover_on_startup("mcr-pc")?, 0);
    assert_eq!(r.repo.get_job(id)?.unwrap().status, JobStatus::Completed);
    assert_eq!(r.card(id).map(|c| c.host).as_deref(), Some(PLAYER));
    assert_eq!(r.repo.wrong_video_after_auto_delivery(id, "desk", Utc::now())?, WrongVideoOutcome::Recorded);
    assert_eq!(r.repo.player_host_approved(PLAYER)?, Some(false));
    Ok(())
}

/// KEY: the player's next videos wait; pressing again changes nothing, not even an approval since.
#[test]
fn wrong_video_on_a_players_delivery_rejects_its_host_once() -> Result<()> {
    let r = rig();
    let (rid, _) = r.recipe("beside", Origin::Admin);
    r.approvals(rid, DOMAIN, 5);
    let id = r.delivered_from_player(1, PLAYER);
    let card = r.card(id).unwrap();
    assert_eq!((card.host.as_str(), card.wrong_video, card.approved), (PLAYER, false, false));
    assert_eq!(r.repo.player_host_approved(PLAYER)?, None, "a delivery is no approval");

    assert_eq!(r.repo.wrong_video_after_auto_delivery(id, "desk", Utc::now())?, WrongVideoOutcome::Recorded);
    assert_eq!(r.repo.player_host_approved(PLAYER)?, Some(false));
    assert!(r.card(id).unwrap().wrong_video);
    assert!(r.repo.job_had_wrong_video(id)?);
    let job = r.repo.get_job(id)?.unwrap();
    assert_eq!((job.status, job.file_path.as_deref()), (JobStatus::Completed, Some("watch/clip.mxf")));
    let touched: (i64, String) = r.raw().query_row("SELECT human_touched, touch_reason FROM queue WHERE id = ?", params![id], |x| Ok((x.get(0)?, x.get(1)?)))?;
    assert_eq!(touched, (1, "wrong_video".to_string()));
    let approvals: i64 = r.raw().query_row("SELECT approvals FROM recipe_sites WHERE recipe_id = ? AND rejections = 0", params![rid], |x| x.get(0))?;
    assert_eq!(approvals, 5, "no recipe learned it");

    let events = r.repo.get_job_events(id, 100)?.len();
    r.raw().execute("UPDATE player_hosts SET last_decision = 'approved', approvals = 1", [])?;
    assert_eq!(r.repo.wrong_video_after_auto_delivery(id, "desk", Utc::now())?, WrongVideoOutcome::AlreadyDone);
    assert_eq!(r.repo.player_host_approved(PLAYER)?, Some(true), "the second press rejected it again");
    assert_eq!(r.repo.get_job_events(id, 100)?.len(), events);
    assert!(r.card(id).unwrap().approved);
    Ok(())
}

/// KEY: «Λάθος βίντεο» stays with the job through «Νέα λήψη» and the next run, so its video is
/// shown to MCR; once MCR approves that one, the desk says nothing of the old press.
#[test]
fn a_wrong_video_is_remembered_through_the_next_run_and_not_said_of_the_approved_one() -> Result<()> {
    let r = rig();
    let id = r.delivered_from_player(1, PLAYER);
    assert_eq!(r.repo.wrong_video_after_auto_delivery(id, "desk", Utc::now())?, WrongVideoOutcome::Recorded);
    assert!(r.repo.redownload_job(id)?);
    assert!(r.repo.lease_job_by_id(id, "w2", 180)?);
    assert_eq!(r.player_of(id), None, "the new run has delivered nothing");
    assert!(r.repo.job_had_wrong_video(id)?);
    assert!(r.repo.set_auto_player(id, "w2", PLAYER)?);
    assert!(r.repo.job_had_wrong_video(id)?, "a run forgot what MCR said of the job");
    r.repo.clear_auto_player(id, "w2")?;

    let sha = "ab".repeat(32);
    assert!(r.repo.hold_output(id, "w2", "temp/held/x/clip.mxf", 10, &sha, Some(9.0), Utc::now() + chrono::Duration::hours(24))?);
    assert!(r.repo.mark_held_frame(id, "w2", PLAYER)?);
    assert!(r.repo.finish(id, "w2", JobStatus::AwaitingApproval, None, None, None)?);
    assert!(r.repo.approve_held(id, &sha, "desk")?);
    assert!(r.repo.lease_job_by_id(id, "w3", 180)?);
    assert!(r.repo.finish(id, "w3", JobStatus::Completed, None, None, Some("watch/clip_2.mxf"))?);
    assert_eq!(r.repo.player_host_approved(PLAYER)?, Some(true));
    assert!(r.card(id).is_none(), "the approved video is shown as the wrong one");
    assert_eq!(r.repo.wrong_video_after_auto_delivery(id, "desk", Utc::now())?, WrongVideoOutcome::NotAutoDelivered);
    Ok(())
}

/// An address learns nothing, but the press counts; a job that is not finished has no such delivery.
#[test]
fn wrong_video_on_a_player_with_no_name_and_on_a_job_that_runs() -> Result<()> {
    let r = rig();
    let id = r.delivered_from_player(1, "::1");
    assert_eq!(r.repo.wrong_video_after_auto_delivery(id, "desk", Utc::now())?, WrongVideoOutcome::Recorded);
    assert_eq!(r.repo.wrong_video_after_auto_delivery(id, "desk", Utc::now())?, WrongVideoOutcome::AlreadyDone);
    assert!(r.repo.list_player_hosts()?.is_empty());
    let running = r.leased(2, "w");
    assert!(r.repo.set_auto_player(running, "w", PLAYER)?);
    assert_eq!(r.repo.wrong_video_after_auto_delivery(running, "desk", Utc::now())?, WrongVideoOutcome::NotAutoDelivered);
    assert!(r.repo.list_player_hosts()?.is_empty());
    Ok(())
}

/// A repaired video's «Λάθος βίντεο» is still its recipe's, never a player's.
#[test]
fn wrong_video_on_a_repaired_video_teaches_no_player() -> Result<()> {
    let r = rig();
    let (rid, hash) = r.recipe("own", Origin::Admin);
    let id = r.auto_delivered(1, Some((rid, &hash)), "auto_delivered");
    assert!(r.card(id).is_none());
    assert_eq!(r.repo.recipe_record_on(rid, &hash, DOMAIN)?.map(|x| (x.by_model, x.rejected)), Some((false, false)));
    assert_eq!(r.repo.wrong_video_after_auto_delivery(id, "desk", Utc::now())?, WrongVideoOutcome::Recorded);
    assert!(r.repo.list_player_hosts()?.is_empty());
    assert_eq!(r.repo.latest_attempt(id)?.unwrap().mcr_decision.as_deref(), Some("rejected"));
    assert!(r.repo.job_had_wrong_video(id)?);
    assert!(r.repo.recipe_record_on(rid, &hash, DOMAIN)?.unwrap().rejected);
    Ok(())
}

#[test]
fn the_record_of_a_recipe_says_who_wrote_it_and_what_mcr_refused_there() -> Result<()> {
    let r = rig();
    let (model, model_hash) = r.recipe("model", Origin::Llm);
    assert_eq!(r.repo.recipe_record_on(model, &model_hash, DOMAIN)?.map(|x| (x.by_model, x.rejected)), Some((true, false)));
    let (rid, hash) = r.recipe("one", Origin::Admin);
    assert!(r.repo.recipe_record_on(rid, "hash-other", DOMAIN)?.is_none(), "another recipe behind a reused id");
    r.repo.recipe_event(rid, DOMAIN, Event::Rejection, Utc::now())?;
    assert!(r.repo.recipe_record_on(rid, &hash, DOMAIN)?.unwrap().rejected);
    assert!(!r.repo.recipe_record_on(rid, &hash, "other.example")?.unwrap().rejected, "a rejection is of one site");
    r.raw().execute("UPDATE recipes SET state = 'retired' WHERE id = ?", params![rid])?;
    assert!(r.repo.recipe_record_on(rid, &hash, DOMAIN)?.is_none());
    Ok(())
}

/// Why a video waits is the lease holder's to say, and belongs to that hold alone.
#[test]
fn why_a_video_waits_is_of_one_hold() -> Result<()> {
    let r = rig();
    let id = r.leased(1, "w");
    assert!(!r.repo.set_held_why(id, "w", "short")?, "nothing is held");
    let hold = || r.repo.hold_output(id, "w", "temp/held/x/clip.mxf", 10, "ab", Some(9.0), Utc::now()).unwrap();
    assert!(hold());
    assert!(!r.repo.set_held_why(id, "another", "short")?);
    assert!(r.repo.set_held_why(id, "w", "no_sound")?);
    assert_eq!(r.repo.get_held(id)?.unwrap().why.as_deref(), Some("no_sound"));
    assert!(hold());
    assert_eq!(r.repo.get_held(id)?.unwrap().why, None, "the new hold has the old one's reason");
    Ok(())
}
