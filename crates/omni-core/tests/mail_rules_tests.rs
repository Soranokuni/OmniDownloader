//! Mail ignore rules in the database (P18.13): the four built-ins the
//! migration seeds, the rules a person makes, and the per-mail record of
//! which rule ignored a mail.

use omni_core::migrations::target_version;
use omni_core::models::{NewMailIgnoreRule, ProcessedMail};
use omni_core::repository::{Repository, RuleChange};

fn repo() -> (tempfile::TempDir, Repository) {
    let dir = tempfile::tempdir().unwrap();
    let repo = Repository::new(dir.path().join("omni.db")).unwrap();
    (dir, repo)
}

fn new_rule(name: &str, sender: &str) -> NewMailIgnoreRule {
    NewMailIgnoreRule {
        name: name.into(),
        sender: sender.into(),
        sender_is_domain: false,
        subject_phrase: Some("TV Ad Ingest Ok".into()),
        body_phrase: None,
    }
}

fn audit_mentions(repo: &Repository, needle: &str) -> bool {
    repo.get_recent_audit_logs(50).unwrap().iter().any(|a| a.category == "MAIL_RULES" && a.message.contains(needle))
}

#[test]
fn the_migration_seeds_four_enabled_builtins() {
    let (dir, repo) = repo();
    let conn = rusqlite::Connection::open(dir.path().join("omni.db")).unwrap();
    assert_eq!(omni_core::migrations::current_version(&conn).unwrap(), target_version());
    let rules = repo.list_mail_ignore_rules().unwrap();
    let codes: Vec<&str> = rules.iter().filter_map(|r| r.builtin.as_deref()).collect();
    assert_eq!(codes, ["transfer_receipts", "ad_delivery", "social_bulk", "alert_services"]);
    for r in &rules {
        assert!(r.enabled && r.sender.is_none() && r.match_count == 0 && r.last_matched_at.is_none(), "{r:?}");
        assert!(r.created_at.is_some(), "the seed time is not read: {r:?}");
        assert_eq!(r.created_by, "system");
    }
    assert_eq!(rules[0].name, "Ειδοποιήσεις υπηρεσιών μεταφοράς για αρχεία που στείλαμε");
}

#[test]
fn a_builtin_is_switched_but_never_edited_or_deleted() {
    let (_dir, repo) = repo();
    let id = repo.list_mail_ignore_rules().unwrap()[1].id;
    assert_eq!(repo.update_mail_ignore_rule(id, &new_rule("x", "a@letter.example"), "it@example.gr").unwrap(), RuleChange::BuiltIn);
    assert_eq!(repo.delete_mail_ignore_rule(id, "it@example.gr").unwrap(), RuleChange::BuiltIn);
    assert!(repo.set_mail_ignore_rule_enabled(id, false, "it@example.gr").unwrap());
    let r = repo.get_mail_ignore_rule(id).unwrap().unwrap();
    assert!(!r.enabled && r.builtin.as_deref() == Some("ad_delivery") && r.sender.is_none());
    assert!(repo.set_mail_ignore_rule_enabled(id, true, "it@example.gr").unwrap());
    assert!(repo.get_mail_ignore_rule(id).unwrap().unwrap().enabled);
    assert!(!repo.set_mail_ignore_rule_enabled(999, true, "it@example.gr").unwrap());
    assert!(audit_mentions(&repo, "switched off by it@example.gr"));
}

#[test]
fn a_rule_a_person_makes_is_created_edited_counted_and_deleted() {
    let (_dir, repo) = repo();
    let id = repo.create_mail_ignore_rule(&new_rule("Διαφημίσεις", " AdTracker@Digi8.gr "), "desk@example.gr").unwrap();
    let r = repo.get_mail_ignore_rule(id).unwrap().unwrap();
    assert_eq!((r.builtin, r.sender.as_deref(), r.enabled, r.created_by.as_str()), (None, Some("adtracker@digi8.gr"), true, "desk@example.gr"));
    assert!(audit_mentions(&repo, "created by desk@example.gr"));

    let mut edit = new_rule("Διαφημίσεις DIGI8", "adtracker@digi8.gr");
    edit.body_phrase = Some("Spot delivered".into());
    assert_eq!(repo.update_mail_ignore_rule(id, &edit, "it@example.gr").unwrap(), RuleChange::Done);
    let r = repo.get_mail_ignore_rule(id).unwrap().unwrap();
    assert_eq!((r.name.as_str(), r.body_phrase.as_deref()), ("Διαφημίσεις DIGI8", Some("Spot delivered")));
    assert!(r.updated_at.is_some());
    assert_eq!(repo.update_mail_ignore_rule(999, &edit, "it@example.gr").unwrap(), RuleChange::Missing);

    let at = chrono::Utc::now();
    repo.note_mail_ignore_rule_match(id, at).unwrap();
    repo.note_mail_ignore_rule_match(id, at).unwrap();
    let r = repo.get_mail_ignore_rule(id).unwrap().unwrap();
    assert_eq!(r.match_count, 2);
    assert!(r.last_matched_at.is_some_and(|t| (t - at).num_seconds().abs() < 2));

    assert_eq!(repo.delete_mail_ignore_rule(id, "it@example.gr").unwrap(), RuleChange::Done);
    assert!(repo.get_mail_ignore_rule(id).unwrap().is_none());
    assert_eq!(repo.delete_mail_ignore_rule(id, "it@example.gr").unwrap(), RuleChange::Missing);
    assert_eq!(repo.list_mail_ignore_rules().unwrap().len(), 4, "only the built-ins are left");
}

fn ignored(key: &str, rule: Option<(i64, &str)>) -> ProcessedMail {
    ProcessedMail {
        internet_message_id: key.into(),
        outcome: if rule.is_some() { "IGNORED".into() } else { "JOBS".into() },
        from_address: Some("adtracker@digi8.gr".into()),
        subject: Some("TV Ad Ingest Ok".into()),
        received_at: Some(chrono::Utc::now()),
        ignored_rule_id: rule.map(|(id, _)| id),
        ignored_rule_name: rule.map(|(_, n)| n.to_string()),
        ..Default::default()
    }
}

/// The ignore mark round-trips, a later normal record clears it (not
/// COALESCE), and deleting the rule leaves the mail's record as it was.
#[test]
fn the_ignore_is_recorded_per_mail_and_survives_the_rule() {
    let (_dir, repo) = repo();
    let id = repo.create_mail_ignore_rule(&new_rule("Διαφημίσεις", "adtracker@digi8.gr"), "desk@example.gr").unwrap();
    repo.record_processed_mail(&ignored("<a@x>", Some((id, "Διαφημίσεις")))).unwrap();
    let m = repo.get_processed_mail("<a@x>").unwrap().unwrap();
    assert_eq!((m.outcome.as_str(), m.ignored_rule_id, m.ignored_rule_name.as_deref()), ("IGNORED", Some(id), Some("Διαφημίσεις")));
    let rows = repo.inbox_mail_rows(chrono::Utc::now() - chrono::Duration::days(1)).unwrap();
    assert_eq!((rows[0].ignored_rule_id, rows[0].ignored_rule_name.as_deref()), (Some(id), Some("Διαφημίσεις")));

    assert_eq!(repo.delete_mail_ignore_rule(id, "it@example.gr").unwrap(), RuleChange::Done);
    let m = repo.get_processed_mail("<a@x>").unwrap().unwrap();
    assert_eq!((m.outcome.as_str(), m.ignored_rule_id, m.ignored_rule_name.as_deref()), ("IGNORED", Some(id), Some("Διαφημίσεις")));

    // Read normally later: the mark goes.
    repo.record_processed_mail(&ignored("<a@x>", None)).unwrap();
    let m = repo.get_processed_mail("<a@x>").unwrap().unwrap();
    assert_eq!((m.outcome.as_str(), m.ignored_rule_id, m.ignored_rule_name), ("JOBS", None, None));
}

#[test]
fn the_preview_candidates_say_which_mails_made_videos() {
    let (_dir, repo) = repo();
    repo.record_processed_mail(&ignored("<none@x>", Some((1, "a")))).unwrap();
    let mut with = ignored("<with@x>", None);
    with.jobs_json = r#"[{"index_str":"1"}]"#.into();
    repo.record_processed_mail(&with).unwrap();
    let mut old = ignored("<old@x>", None);
    old.received_at = Some(chrono::Utc::now() - chrono::Duration::days(40));
    repo.record_processed_mail(&old).unwrap();
    let c = repo.mail_rule_candidates(chrono::Utc::now() - chrono::Duration::days(30)).unwrap();
    let mut got: Vec<(&str, bool)> = c.iter().map(|c| (c.key.as_str(), c.has_jobs)).collect();
    got.sort();
    assert_eq!(got, [("<none@x>", false), ("<with@x>", true)]);
}

/// P18.13: the different addresses that have sent from a domain or under it,
/// case and spaces aside; a look-alike domain does not count.
#[test]
fn the_senders_of_a_domain_are_counted_once_each() {
    let (_dir, repo) = repo();
    for (key, from) in [
        ("<1@x>", "a@two.example"),
        ("<2@x>", " A@Two.Example "),
        ("<3@x>", "b@news.two.example"),
        ("<4@x>", "c@nottwo.example"),
        ("<5@x>", "d@other.example"),
    ] {
        let mut m = ignored(key, None);
        m.from_address = Some(from.into());
        repo.record_processed_mail(&m).unwrap();
    }
    assert_eq!(repo.mail_senders_in_domain("two.example").unwrap(), 2);
    assert_eq!(repo.mail_senders_in_domain("Other.Example").unwrap(), 1);
    assert_eq!(repo.mail_senders_in_domain("none.example").unwrap(), 0);
}

// ---- P19.5a: the desk takes back the rule it has just made ----

fn taken_back(repo: &Repository) -> usize {
    repo.get_recent_audit_logs(200).unwrap().iter().filter(|a| a.category == "MAIL_RULES" && a.message.contains("taken back")).count()
}

/// Only the maker (its audit label, an IP for a desk without a session), and
/// only within the limit; a second undo finds nothing.
/// Negative control: dropping the `created_by` check fails the first assertion.
#[test]
fn the_desk_takes_back_only_its_own_fresh_rule() {
    use chrono::{Duration, Utc};
    use omni_core::repository::{RuleUndo, DESK_RULE_UNDO_MINS};
    let (_dir, repo) = repo();
    let me = "desk@example.gr (#1)";
    let id = repo.create_mail_ignore_rule(&new_rule("Διαφημίσεις", "ads@letter.example"), me).unwrap();
    let now = Utc::now();

    assert_eq!(repo.undo_mail_ignore_rule(id, "other@example.gr (#2)", now).unwrap(), RuleUndo::NotYours);
    assert!(repo.get_mail_ignore_rule(id).unwrap().is_some(), "another user's undo deleted it");
    let by_ip = repo.create_mail_ignore_rule(&new_rule("Δελτία", "news@letter.example"), "open-mcr 10.0.0.8").unwrap();
    assert_eq!(repo.undo_mail_ignore_rule(by_ip, "open-mcr 10.0.0.9", now).unwrap(), RuleUndo::NotYours);
    assert!(repo.get_mail_ignore_rule(by_ip).unwrap().is_some());

    let late = now + Duration::minutes(DESK_RULE_UNDO_MINS + 1);
    assert_eq!(repo.undo_mail_ignore_rule(id, me, late).unwrap(), RuleUndo::TooOld);
    assert!(repo.get_mail_ignore_rule(id).unwrap().is_some());
    assert_eq!(taken_back(&repo), 0);

    let got = repo.undo_mail_ignore_rule(id, me, now + Duration::minutes(1)).unwrap();
    assert_eq!(got, RuleUndo::Done { name: "Διαφημίσεις".into(), matched: 0 });
    assert!(repo.get_mail_ignore_rule(id).unwrap().is_none());
    assert!(audit_mentions(&repo, &format!("Mail rule #{id} 'Διαφημίσεις' taken back by {me}")));
    assert_eq!(repo.undo_mail_ignore_rule(id, me, now).unwrap(), RuleUndo::Missing);
    assert_eq!(taken_back(&repo), 1);
}

/// A built-in, a rule the administrator switched since, an unreadable
/// creation time (too old, never "now"); a rule that already matched is
/// taken back and says how many mails it ignored.
#[test]
fn the_desk_cannot_take_back_a_builtin_or_a_rule_the_administrator_changed() {
    use chrono::Utc;
    use omni_core::repository::RuleUndo;
    let (dir, repo) = repo();
    let me = "desk@example.gr (#1)";
    let now = Utc::now();
    assert_eq!(repo.undo_mail_ignore_rule(1, "system", now).unwrap(), RuleUndo::BuiltIn);
    assert_eq!(repo.undo_mail_ignore_rule(1, me, now).unwrap(), RuleUndo::BuiltIn);

    let switched = repo.create_mail_ignore_rule(&new_rule("Α", "a@letter.example"), me).unwrap();
    assert!(repo.set_mail_ignore_rule_enabled(switched, false, "it@example.gr").unwrap());
    assert!(repo.set_mail_ignore_rule_enabled(switched, true, "it@example.gr").unwrap());
    assert_eq!(repo.undo_mail_ignore_rule(switched, me, now).unwrap(), RuleUndo::Changed);
    assert!(repo.get_mail_ignore_rule(switched).unwrap().is_some());

    let unreadable = repo.create_mail_ignore_rule(&new_rule("Β", "b@letter.example"), me).unwrap();
    let conn = rusqlite::Connection::open(dir.path().join("omni.db")).unwrap();
    conn.execute("UPDATE mail_ignore_rules SET created_at = 'x' WHERE id = ?", [unreadable]).unwrap();
    assert_eq!(repo.undo_mail_ignore_rule(unreadable, me, now).unwrap(), RuleUndo::TooOld);
    assert!(repo.get_mail_ignore_rule(unreadable).unwrap().is_some());

    let matched = repo.create_mail_ignore_rule(&new_rule("Γ", "c@letter.example"), me).unwrap();
    repo.note_mail_ignore_rule_match(matched, now).unwrap();
    assert_eq!(repo.undo_mail_ignore_rule(matched, me, now).unwrap(), RuleUndo::Done { name: "Γ".into(), matched: 1 });
    assert_eq!(taken_back(&repo), 1);
}

/// Two undo clicks at once: one takes the rule back, the other finds nothing;
/// one audit row. An administrator's switch at the same moment: either the
/// undo wins (the switch finds no rule) or the switch does (the undo is `Changed`).
#[test]
fn racing_undos_and_an_administrator_edit_never_both_win() {
    use omni_core::repository::RuleUndo;
    use std::sync::{Arc, Barrier};
    let (_dir, repo) = repo();
    const ME: &str = "desk@example.gr (#1)";
    // Both threads start together; each runs `f` on its own clone of the repository.
    fn race<A: Send + 'static, B: Send + 'static>(
        repo: &Repository,
        a: impl FnOnce(Repository) -> A + Send + 'static,
        b: impl FnOnce(Repository) -> B + Send + 'static,
    ) -> (A, B) {
        let barrier = Arc::new(Barrier::new(2));
        let (ra, ba) = (repo.clone(), barrier.clone());
        let ta = std::thread::spawn(move || {
            ba.wait();
            a(ra)
        });
        let (rb, bb) = (repo.clone(), barrier);
        let tb = std::thread::spawn(move || {
            bb.wait();
            b(rb)
        });
        (ta.join().unwrap(), tb.join().unwrap())
    }
    let undo = |id: i64| move |r: Repository| r.undo_mail_ignore_rule(id, ME, chrono::Utc::now()).unwrap();

    let mut audit_rows = 0;
    for round in 0..10 {
        let id = repo.create_mail_ignore_rule(&new_rule("Δ", &format!("d{round}@letter.example")), ME).unwrap();
        let (x, y) = race(&repo, undo(id), undo(id));
        let mut got = [x, y];
        got.sort_by_key(|o| matches!(o, RuleUndo::Missing));
        assert_eq!(got, [RuleUndo::Done { name: "Δ".into(), matched: 0 }, RuleUndo::Missing], "round {round}");
        audit_rows += 1;
        assert_eq!(taken_back(&repo), audit_rows, "round {round}: one audit row per rule taken back");

        let id = repo.create_mail_ignore_rule(&new_rule("Δ", &format!("e{round}@letter.example")), ME).unwrap();
        let switch = move |r: Repository| r.set_mail_ignore_rule_enabled(id, false, "it@example.gr").unwrap();
        let (undone, switched) = race(&repo, undo(id), switch);
        match undone {
            RuleUndo::Done { .. } => {
                assert!(!switched && repo.get_mail_ignore_rule(id).unwrap().is_none(), "round {round}");
                audit_rows += 1;
            }
            RuleUndo::Changed => assert!(switched && repo.get_mail_ignore_rule(id).unwrap().is_some(), "round {round}"),
            other => panic!("round {round}: {other:?}"),
        }
        assert_eq!(taken_back(&repo), audit_rows, "round {round}");
    }
}
