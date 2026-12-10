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
