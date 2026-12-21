//! The MCR mail view (plan P7.7): what the desk shows of a mail, which link
//! became which job, and why the others became none.
//!
//! All names and addresses are invented (the repository is public).

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use omni_core::models::{Enqueued, Job, JobStatus, Journalist, NewJob, ProcessedMail};
use omni_core::repository::{Repository, DEFAULT_DEDUP_WINDOW_HOURS};
use omni_email::mail::InboundMail;
use omni_email::mail_view::{self, build, skip_kind, LinkCounts, MailFlags, MailParseSummary, NoteLevel, Segment, SkipKind};
use omni_email::parser::{parse, view_lines, LineRole, ParserConfig};
use omni_email::watcher::QueuedFromMail;

fn roster() -> Vec<Journalist> {
    let j = |surname: &str, full: &str, emails: &[&str], aliases: &[&str]| Journalist {
        id: 0,
        surname: surname.into(),
        full_name: full.into(),
        emails: emails.iter().map(|s| s.to_string()).collect(),
        default_priority: 0,
        aliases: aliases.iter().map(|s| s.to_string()).collect(),
        groups: vec![],
        created_at: None,
    };
    vec![
        j("MCR", "Master Control Room", &["master@example.gr", "flow@example.gr"], &[]),
        j("PAPADAKI", "Anna Papadaki", &["a.papadaki@example.gr"], &["ΠΑΠΑΔΑΚΗ", "ΑΝΝΑ"]),
        j("NIKOLAOU", "Giorgos Nikolaou", &["g.nikolaou@example.gr"], &["ΝΙΚΟΛΑΟΥ", "ΓΙΩΡΓΟΣ"]),
        j("GEORGIOU", "Eleni Georgiou", &["e.georgiou@example.gr"], &["ΓΕΩΡΓΙΟΥ", "ΕΛΕΝΗ"]),
        j("DIMITRIOU", "Kostas Dimitriou", &["k.dimitriou@example.gr"], &["ΔΗΜΗΤΡΙΟΥ", "ΚΩΣΤΑ"]),
    ]
}

fn repo() -> (tempfile::TempDir, Repository) {
    let dir = tempfile::tempdir().unwrap();
    let repo = Repository::new(dir.path().join("omni.db")).unwrap();
    (dir, repo)
}

/// Queue `mail` the way the watcher does and return what the database then
/// holds: the processed_mail row and the mail's jobs.
fn ingest(repo: &Repository, mail: &InboundMail) -> (ProcessedMail, Vec<Job>) {
    let parsed = parse(mail, &roster(), &ParserConfig::default());
    let key = omni_email::watcher::mail_key(mail);
    let mut records = Vec::new();
    for job in parsed.jobs() {
        let slug = format!("{}_{}_{}", job.index_str, parsed.journalist.surname, job.keyword);
        let mut new = NewJob::new(job.url.clone(), slug.clone(), parsed.journalist.surname.clone());
        new.keyword = job.keyword.clone();
        new.index_str = job.index_str.clone();
        new.email_message_id = Some(key.clone());
        let result = repo.enqueue(&new, DEFAULT_DEDUP_WINDOW_HOURS).unwrap();
        records.push(QueuedFromMail {
            index_str: job.index_str.clone(),
            slug,
            url: job.url.clone(),
            status: "PENDING".into(),
            result,
            attachment_id: job.attachment_id.clone(),
        });
    }
    let outcome: String = serde_json::to_value(parsed.outcome).unwrap().as_str().unwrap().into();
    let body = mail_view::stored_text(&mail.readable_body());
    // As the watcher stores it (P19.2): with the offers the summary does not list.
    let summary = MailParseSummary::of(&parsed).with_offers(&body, &mail.subject, &outcome, &records, &ParserConfig::default());
    let row = ProcessedMail {
        internet_message_id: key.clone(),
        outcome,
        subject: Some(mail.subject.clone()),
        jobs_json: serde_json::to_string(&records).unwrap(),
        body_text: Some(body),
        attachments_json: Some(serde_json::to_string(&mail.attachments).unwrap()),
        parse_json: Some(serde_json::to_string(&summary).unwrap()),
        ..Default::default()
    };
    let jobs = repo.jobs_for_mail(&key, &[]).unwrap();
    (row, jobs)
}

fn mail(subject: &str, body: &str) -> InboundMail {
    InboundMail {
        id: "m1".into(),
        internet_message_id: "<m1@example.gr>".into(),
        from_address: "e.georgiou@example.gr".into(),
        subject: subject.into(),
        body_text: body.into(),
        ..Default::default()
    }
}

fn fixtures() -> Vec<PathBuf> {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests").join("fixtures");
    let mut v: Vec<PathBuf> = std::fs::read_dir(dir)
        .unwrap()
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.extension().is_some_and(|x| x == "eml"))
        .collect();
    v.sort();
    v
}

/// The whole text of a view, as the desk shows it.
fn shown(view: &mail_view::MailView) -> String {
    view.text
        .iter()
        .flatten()
        .flat_map(|b| b.lines.iter())
        .map(|line| {
            line.iter()
                .map(|s| match s {
                    Segment::Text { t } | Segment::Link { t, .. } => t.as_str(),
                })
                .collect::<String>()
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// The drift guard: whatever the parser queued from a mail's text, the view
/// shows as a link in that text, filed with its job. A parser change that
/// finds links the view cannot see (or the reverse) fails here, on every
/// real-world shape the fixtures hold.
#[test]
fn every_job_of_every_fixture_is_filed_under_its_link() {
    let mut failures = Vec::new();
    for eml in fixtures() {
        let (_d, repo) = repo();
        let raw = std::fs::read(&eml).unwrap();
        let mail = InboundMail::from_rfc822("fixture", &raw).unwrap();
        let (row, jobs) = ingest(&repo, &mail);
        let view = build(&row, &jobs, &ParserConfig::default());
        let name = eml.file_name().unwrap().to_string_lossy().to_string();

        let placed: HashSet<i64> = view.jobs.iter().map(|p| p.job_id).collect();
        for j in &jobs {
            if !placed.contains(&j.id) {
                failures.push(format!("{name}: job {} ({}) is not listed", j.id, j.url));
            }
        }
        for p in &view.jobs {
            let job = jobs.iter().find(|j| j.id == p.job_id).unwrap();
            let want = if job.url.starts_with("attachment://") { "a" } else { "l" };
            match &p.link {
                Some(l) if l.starts_with(want) => {}
                other => failures.push(format!("{name}: {} has no place in the text ({other:?})", job.url)),
            }
        }
        for l in &view.links {
            if l.role == LineRole::Read && l.jobs.is_empty() && l.skip.is_none() {
                failures.push(format!("{name}: {} has neither jobs nor a reason", l.url));
            }
        }
        // Nothing of the text is lost on the way.
        let body = mail.readable_body().replace(['\u{200B}', '\u{FEFF}', '\u{00AD}'], "");
        let shown = shown(&view);
        for word in body.split_whitespace().filter(|w| !w.starts_with("[cid:")) {
            if !shown.contains(word) {
                failures.push(format!("{name}: «{word}» is missing from the shown text"));
                break;
            }
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[test]
fn a_reply_shows_its_quoted_history_marked_unread() {
    let body = "Δείτε εδώ:
https://www.youtube.com/watch?v=reply000001

Στις Τρί 6 Οκτ 2026 στις 19:02, ο/η Master Desk έγραψε:
> στείλε τα θέματα
> https://www.youtube.com/watch?v=old00000001";
    let lines = view_lines(body, "RE: θέματα");
    let roles: Vec<(LineRole, &str)> = lines.iter().map(|l| (l.role, l.text.as_str())).collect();
    assert_eq!(roles[0], (LineRole::Read, "Δείτε εδώ:"));
    assert_eq!(roles[1].0, LineRole::Read);
    assert!(roles.iter().any(|(r, t)| *r == LineRole::Quoted && t.contains("έγραψε")), "{roles:?}");
    assert!(roles.iter().any(|(r, t)| *r == LineRole::Quoted && t.contains("old00000001")), "{roles:?}");

    let (_d, repo) = repo();
    let (row, jobs) = ingest(&repo, &mail("RE: θέματα", body));
    let view = build(&row, &jobs, &ParserConfig::default());
    assert_eq!(jobs.len(), 1, "only the new link is queued");
    let old = view.links.iter().find(|l| l.url.contains("old00000001")).unwrap();
    let skip = old.skip.as_ref().unwrap();
    assert!(skip.reason.contains("παλιότερο μήνυμα"), "{skip:?}");
    assert!(skip.can_queue, "MCR may still want a link from the history");
}

#[test]
fn a_signature_is_shown_marked_unread_and_its_links_are_not_offered() {
    let body = "1. ΣΕΙΣΜΟΣ
https://www.youtube.com/watch?v=sign0000001
--
Ελένη Γεωργίου
https://www.facebook.com/example.newsroom";
    let lines = view_lines(body, "ΘΕΜΑΤΑ");
    assert!(lines.iter().any(|l| l.role == LineRole::Signature && l.text.contains("facebook")));
    let (_d, repo) = repo();
    let (row, jobs) = ingest(&repo, &mail("ΘΕΜΑΤΑ", body));
    let view = build(&row, &jobs, &ParserConfig::default());
    let sig = view.links.iter().find(|l| l.url.contains("facebook")).unwrap();
    let skip = sig.skip.as_ref().unwrap();
    assert!(skip.reason.contains("υπογραφή") && !skip.can_queue, "{skip:?}");
    assert_eq!(view.text.as_ref().unwrap().last().unwrap().role, LineRole::Signature);
}

#[test]
fn a_forward_reads_the_forwarded_mail_and_marks_its_headers() {
    let body = "Για το δελτίο.\n\nΑπό: Άννα Παπαδάκη <a.papadaki@example.gr>\nΣτάλθηκε: Τετάρτη, 7 Οκτωβρίου 2026 11:55\nΠρος: Master Desk <master@example.gr>\nΘέμα: VIRAL\n\nhttps://www.instagram.com/reel/DdX8kq2sAbC/";
    let lines = view_lines(body, "ΠΡ: VIRAL");
    let header = lines.iter().find(|l| l.text.starts_with("Στάλθηκε")).unwrap();
    assert_eq!(header.role, LineRole::Forwarded);
    let link = lines.iter().find(|l| l.text.contains("instagram")).unwrap();
    assert_eq!(link.role, LineRole::Read);
}

#[test]
fn a_link_a_client_wrapped_is_one_link_and_one_job() {
    let body = "1. ΣΕΙΣΜΟΣ\nhttps://www.portal-news.gr/ellada/2026/10/07/seismos-4-8-richter-irakleio-kentro-tis-polis-zimies-\nkatastimata-video\n";
    let (_d, repo) = repo();
    let (row, jobs) = ingest(&repo, &mail("ΘΕΜΑΤΑ", body));
    assert_eq!(jobs.len(), 1);
    let view = build(&row, &jobs, &ParserConfig::default());
    assert_eq!(view.links.len(), 1, "{:?}", view.links);
    assert!(view.links[0].url.ends_with("zimies-katastimata-video"));
    assert_eq!(view.links[0].jobs, vec![jobs[0].id]);
}

#[test]
fn a_safe_links_wrapper_is_shown_as_written_and_filed_with_its_target() {
    let body = "Δείτε: https://eur02.safelinks.protection.outlook.com/?url=https%3A%2F%2Fwww.youtube.com%2Fwatch%3Fv%3Dsafe0000001&data=05%7C01&reserved=0.";
    let (_d, repo) = repo();
    let (row, jobs) = ingest(&repo, &mail("ΘΕΜΑ", body));
    assert_eq!(jobs[0].url, "https://www.youtube.com/watch?v=safe0000001");
    let view = build(&row, &jobs, &ParserConfig::default());
    let link = &view.links[0];
    assert_eq!(link.jobs, vec![jobs[0].id]);
    // The chip covers the wrapper as written, without the full stop after it.
    let chip = view.text.as_ref().unwrap()[0].lines[0]
        .iter()
        .find_map(|s| match s {
            Segment::Link { t, .. } => Some(t.clone()),
            _ => None,
        })
        .unwrap();
    assert!(chip.starts_with("https://eur02.safelinks"), "{chip}");
    assert!(chip.ends_with("reserved=0"), "{chip}");
}

#[test]
fn skipped_links_say_why_and_photos_cannot_be_queued() {
    let body = "1. ΕΓΚΑΙΝΙΑ\nhttps://www.youtube.com/watch?v=video000001\nΦωτογραφία: https://www.example.org/press/photo1.jpg\nΚείμενο: https://www.example.org/press/deltio.pdf\nΔείτε και https://www.lasithi-news.example/";
    let (_d, repo) = repo();
    let (row, jobs) = ingest(&repo, &mail("ΘΕΜΑΤΑ", body));
    let view = build(&row, &jobs, &ParserConfig::default());
    let reason = |part: &str| view.links.iter().find(|l| l.url.contains(part)).unwrap().skip.clone().unwrap();
    let photo = reason("photo1.jpg");
    assert!(photo.reason.contains("Φωτογραφία") && !photo.can_queue, "{photo:?}");
    let doc = reason("deltio.pdf");
    assert!(doc.reason.contains("Έγγραφο") && !doc.can_queue, "{doc:?}");
    let front = reason("lasithi-news");
    assert!(front.reason.contains("αρχική σελίδα") && front.can_queue, "{front:?}");
    assert!(view.links.iter().find(|l| l.url.contains("video000001")).unwrap().skip.is_none());
}

/// P15.1: an action link and a transfer service's own page say why they are
/// no job, and MCR is not offered them.
#[test]
fn action_links_and_transfer_service_pages_cannot_be_queued() {
    let body = "1. ΚΑΙΡΟΣ\nhttps://www.youtube.com/watch?v=action00001\nhttps://we.tl/t-Action0001\n\
                Όροι: https://www.transfernow.net/en/legal/terms\n\
                Απεγγραφή: https://newsletter.us1.list-manage.com/unsubscribe?u=ab&id=cd\n\
                Αναφορά: https://www.transfernow.net/en/contact?category=ABUSE&subCat=REPORT\n\
                Διαγραφή: https://www.swisstransfer.com/transfers/0a1b2c3d/delete?delete-signature=x1";
    let (_d, repo) = repo();
    let (row, jobs) = ingest(&repo, &mail("ΘΕΜΑΤΑ", body));
    let urls: Vec<&str> = jobs.iter().map(|j| j.url.as_str()).collect();
    assert_eq!(urls, vec!["https://www.youtube.com/watch?v=action00001", "https://we.tl/t-Action0001"]);
    let view = build(&row, &jobs, &ParserConfig::default());
    let reason = |part: &str| view.links.iter().find(|l| l.url.contains(part)).unwrap().skip.clone().unwrap();
    for part in ["list-manage", "category=ABUSE", "delete-signature"] {
        let skip = reason(part);
        assert!(skip.reason.contains("Σύνδεσμος ενέργειας") && !skip.can_queue, "{part}: {skip:?}");
    }
    let page = reason("legal/terms");
    assert!(page.reason.contains("Σελίδα της υπηρεσίας μεταφοράς") && page.can_queue, "a person decides: {page:?}");
}

/// P15.2: an outsider's link to an unknown site says why it was held, MCR
/// can queue it with one click, and the mail's notes say why nothing went.
#[test]
fn an_outsiders_unknown_site_is_held_and_can_be_queued_by_hand() {
    let body = "Τα πλάνα: https://www.municipality.example/news/egkainia\nΚαι: https://www.youtube.com/watch?v=outsider001";
    let mut m = mail("Εγκαίνια", body);
    m.from_address = "press@municipality.example".into();
    let (_d, repo) = repo();
    let (row, jobs) = ingest(&repo, &m);
    let urls: Vec<&str> = jobs.iter().map(|j| j.url.as_str()).collect();
    assert_eq!(urls, vec!["https://www.youtube.com/watch?v=outsider001"], "the video platform is still queued");
    let view = build(&row, &jobs, &ParserConfig::default());
    let skip = view.links.iter().find(|l| l.url.contains("municipality")).unwrap().skip.clone().unwrap();
    assert!(skip.reason.contains("εκτός σύνταξης") && skip.can_queue, "{skip:?}");
    let note = view.notes.iter().find(|n| n.text.contains("εκτός σύνταξης")).expect("a note about the held links");
    assert_eq!(note.level, NoteLevel::Info);

    // Only the held link: no job, and the note replaces «no link found».
    let mut only = mail("Εγκαίνια", "Τα πλάνα: https://www.municipality.example/news/egkainia");
    only.from_address = "press@municipality.example".into();
    only.internet_message_id = "<m2@example.gr>".into();
    let (row, jobs) = ingest(&repo, &only);
    assert!(jobs.is_empty());
    let view = build(&row, &jobs, &ParserConfig::default());
    assert!(view.notes.iter().any(|n| n.text.contains("εκτός σύνταξης")), "{:?}", view.notes);
    assert!(!view.notes.iter().any(|n| n.text.contains("Δεν βρέθηκε σύνδεσμος")), "{:?}", view.notes);

    // The same link from a colleague is queued, as before.
    let mut colleague = mail("Εγκαίνια", "Τα πλάνα: https://www.municipality.example/news/egkainia-2");
    colleague.internet_message_id = "<m3@example.gr>".into();
    let (row, jobs) = ingest(&repo, &colleague);
    assert_eq!(jobs.len(), 1);
    assert!(!build(&row, &jobs, &ParserConfig::default()).notes.iter().any(|n| n.text.contains("εκτός σύνταξης")));
}

/// P15.2: an outsider's marker still narrows as before (the other links say
/// so), and a front page or profile keeps its own reason and no warning.
#[test]
fn an_outsiders_marker_narrows_as_before_and_non_stories_keep_their_reason() {
    let fixture = |name: &str| {
        let raw = std::fs::read(Path::new(env!("CARGO_MANIFEST_DIR")).join("tests").join("fixtures").join(name)).unwrap();
        InboundMail::from_rfc822("fixture", &raw).unwrap()
    };
    let (_d, repo) = repo();
    let (row, jobs) = ingest(&repo, &fixture("44_outsider_marker_on_unknown_site.eml"));
    assert!(jobs.is_empty());
    let view = build(&row, &jobs, &ParserConfig::default());
    let reason = |view: &mail_view::MailView, part: &str| view.links.iter().find(|l| l.url.contains(part)).unwrap().skip.clone().unwrap();
    let held = reason(&view, "press-site");
    assert!(held.reason.contains("εκτός σύνταξης") && held.can_queue, "{held:?}");
    for part in ["youtube", "neakriti"] {
        let skip = reason(&view, part);
        assert!(skip.reason.contains("ΓΙΑ ΠΛΑΝΑ") && skip.can_queue, "{part}: {skip:?}");
    }

    let (row, jobs) = ingest(&repo, &fixture("45_outsider_front_page_and_profile_only.eml"));
    let view = build(&row, &jobs, &ParserConfig::default());
    for part in ["events.example", "facebook"] {
        let skip = reason(&view, part);
        assert!(skip.reason.contains("Δεν μοιάζει με σελίδα είδησης"), "{part}: {skip:?}");
    }
    assert!(!view.notes.iter().any(|n| n.text.contains("εκτός σύνταξης")), "{:?}", view.notes);
}

/// P15.5: photo links without an extension (fixture 47) make no job; the
/// mail view says they are photos, and since only their server says so (a
/// misread video would otherwise be lost), MCR can still queue them. A link
/// with an image extension stays unqueueable.
#[test]
fn photo_links_without_an_extension_are_skipped_as_photos_but_can_be_queued() {
    let raw = std::fs::read(Path::new(env!("CARGO_MANIFEST_DIR")).join("tests").join("fixtures").join("47_photo_links_without_extension.eml")).unwrap();
    let (_d, repo) = repo();
    let (row, jobs) = ingest(&repo, &InboundMail::from_rfc822("fixture", &raw).unwrap());
    assert_eq!(jobs.iter().map(|j| j.url.as_str()).collect::<Vec<_>>(), ["https://www.youtube.com/watch?v=Ab3dEf6hIjK"]);
    let view = build(&row, &jobs, &ParserConfig::default());
    for part in ["images.openai.com", "encrypted-tbn0.gstatic.com"] {
        let skip = view.links.iter().find(|l| l.url.contains(part)).unwrap().skip.clone().unwrap();
        assert_eq!(skip.reason, "Φωτογραφία: κατεβαίνουν μόνο βίντεο.", "{part}");
        assert!(skip.can_queue, "{part}: a server-matched photo can be queued by MCR");
    }

    let (row, jobs) = ingest(&repo, &mail("ΛΙΜΑΝΙ", "1. ΛΙΜΑΝΙ\nhttps://www.youtube.com/watch?v=video000047\nhttps://www.example.org/press/limani-01.jpg"));
    let view = build(&row, &jobs, &ParserConfig::default());
    let skip = view.links.iter().find(|l| l.url.ends_with(".jpg")).unwrap().skip.clone().unwrap();
    assert_eq!(skip.reason, "Φωτογραφία: κατεβαίνουν μόνο βίντεο.");
    assert!(!skip.can_queue, "a .jpg is a photo for certain");
}

/// P15.1: a service mail no template recognised, with a link to files: no
/// job, but a warning for MCR, and the link can be queued by hand.
#[test]
fn an_unrecognised_service_mail_with_a_file_link_asks_mcr_to_check() {
    let mut m = mail("WeTransfer", "Something about your account.\nhttps://wetransfer.com/downloads/unkn0wn1/abc/def\nhttps://wetransfer.com/plans");
    m.from_address = "noreply@wetransfer.com".into();
    let (_d, repo) = repo();
    let (row, jobs) = ingest(&repo, &m);
    assert!(jobs.is_empty());
    let view = build(&row, &jobs, &ParserConfig::default());
    let warn = view.notes.iter().find(|n| n.text.contains("δεν αναγνωρίστηκε")).expect("a note about the file link");
    assert_eq!(warn.level, NoteLevel::Warn);
    let link = view.links.iter().find(|l| l.url.contains("/downloads/")).unwrap().skip.clone().unwrap();
    assert!(link.can_queue, "{link:?}");

    // Without a file link it is the plain, informational note.
    let mut plain = mail("WeTransfer", "Something about your account.\nhttps://wetransfer.com/plans");
    plain.from_address = "noreply@wetransfer.com".into();
    plain.internet_message_id = "<m2@example.gr>".into();
    let (row, jobs) = ingest(&repo, &plain);
    let view = build(&row, &jobs, &ParserConfig::default());
    assert!(!view.notes.iter().any(|n| n.text.contains("δεν αναγνωρίστηκε")), "{:?}", view.notes);
    let note = view.notes.iter().find(|n| n.text.contains("Ειδοποίηση υπηρεσίας μεταφοράς")).unwrap();
    assert_eq!(note.level, NoteLevel::Info);
}

/// P15.1: a transfer service's notice about our own file says so, once.
#[test]
fn a_transfer_notice_says_why_nothing_was_queued() {
    let mut m = mail("x.mp4 has been downloaded", "x.mp4 has been downloaded by a@studio.example\nhttps://wetransfer.com/downloads/n0t1c3/abc/def");
    m.from_address = "noreply@wetransfer.com".into();
    let (_d, repo) = repo();
    let (row, jobs) = ingest(&repo, &m);
    assert!(jobs.is_empty());
    let view = build(&row, &jobs, &ParserConfig::default());
    let notes: Vec<&str> = view.notes.iter().map(|n| n.text.as_str()).collect();
    assert!(notes.iter().any(|n| n.contains("Ειδοποίηση υπηρεσίας μεταφοράς")), "{notes:?}");
    assert!(!notes.iter().any(|n| n.contains("Δεν βρέθηκε σύνδεσμος")), "{notes:?}");
    let skip = view.links[0].skip.clone().unwrap();
    assert!(skip.reason.contains("Ειδοποίηση της υπηρεσίας μεταφοράς"), "{skip:?}");
}

#[test]
fn videos_found_in_an_article_are_filed_under_its_link() {
    let body = "1. ΗΘΟΠΟΙΟΣ\nhttps://www.iefimerida.gr/zoi/ithopoios-podilato";
    let (_d, repo) = repo();
    let (row, mut jobs) = ingest(&repo, &mail("ΘΕΜΑΤΑ", body));
    let parent = jobs[0].id;
    let mut sibling = NewJob::new("https://x.com/i/status/2101234567890", "1B_GEORGIOU_ITHOPOIOS", "GEORGIOU");
    sibling.index_str = "1B".into();
    sibling.email_message_id = Some(row.internet_message_id.clone());
    sibling.parent_job_id = Some(parent);
    let child = repo.enqueue(&sibling, DEFAULT_DEDUP_WINDOW_HOURS).unwrap().job_id();
    jobs = repo.jobs_for_mail(&row.internet_message_id, &[]).unwrap();

    let view = build(&row, &jobs, &ParserConfig::default());
    assert_eq!(view.links[0].jobs, vec![parent, child], "both are the article link's");
    let places: Vec<(i64, Option<i64>)> = view.jobs.iter().map(|p| (p.job_id, p.parent)).collect();
    assert_eq!(places, vec![(parent, None), (child, Some(parent))]);
    assert_eq!(view.jobs[1].link.as_deref(), Some("l1"));
}

#[test]
fn a_discarded_job_leaves_its_link_queueable_again() {
    let body = "1. ΑΓΩΝΑΣ\nhttps://www.youtube.com/watch?v=gone0000001";
    let (_d, repo) = repo();
    let (row, jobs) = ingest(&repo, &mail("ΘΕΜΑΤΑ", body));
    repo.delete_job(jobs[0].id).unwrap();
    let view = build(&row, &[], &ParserConfig::default());
    let skip = view.links[0].skip.clone().unwrap();
    assert!(skip.reason.contains("Αφαιρέθηκε") && skip.can_queue, "{skip:?}");
    assert!(view.jobs.is_empty());
}

#[test]
fn jobs_recorded_with_a_glued_annotation_stay_filed_under_their_links() {
    // P3.12, from the desk on 2026-10-07: mail handled before P3.9 recorded
    // "…-BINTEO" / "…/-ΒΙΝΤΕΟ" as the links. The text now ends each link
    // before the word, so every job, delivered ones included, was shown as
    // a link nobody downloaded ("Δεν επιλέχθηκε…").
    let body = "https://www.youtube.com/watch?v=fixture3001-BINTEO\nhttps://www.news247.gr/kosmos/fixture3002-arthro/-ΒΙΝΤΕΟ";
    let (_d, repo) = repo();
    let key = "<old@example.gr>".to_string();
    let mut records = Vec::new();
    for (i, url) in body.lines().enumerate() {
        let index = format!("1{}", ['A', 'B'][i]);
        let slug = format!("{index}_GEORGIOU_PLANA");
        let mut new = NewJob::new(url, slug.clone(), "GEORGIOU");
        new.index_str = index.clone();
        new.email_message_id = Some(key.clone());
        let result = repo.enqueue(&new, DEFAULT_DEDUP_WINDOW_HOURS).unwrap();
        records.push(QueuedFromMail {
            index_str: index,
            slug,
            url: url.to_string(),
            status: "PENDING".into(),
            result,
            attachment_id: None,
        });
    }
    let row = ProcessedMail {
        internet_message_id: key.clone(),
        outcome: "JOBS".into(),
        subject: Some("ΥΛΙΚΟ ΓΙΑ ΠΛΑΝΑ".into()),
        jobs_json: serde_json::to_string(&records).unwrap(),
        body_text: Some(body.into()),
        ..Default::default()
    };
    let jobs = repo.jobs_for_mail(&key, &[]).unwrap();
    let view = build(&row, &jobs, &ParserConfig::default());

    assert_eq!(view.links.len(), 2);
    assert_eq!(view.links[0].url, "https://www.youtube.com/watch?v=fixture3001");
    assert_eq!(view.links[1].url, "https://www.news247.gr/kosmos/fixture3002-arthro/");
    for (l, j) in view.links.iter().zip(&jobs) {
        assert_eq!(l.jobs, vec![j.id], "{} lost its job", l.url);
        assert!(l.skip.is_none(), "{} shown as not downloaded: {:?}", l.url, l.skip);
    }
}

#[test]
fn a_link_already_queued_by_another_mail_shows_that_job() {
    let (_d, repo) = repo();
    let first = repo
        .enqueue(&NewJob::new("https://www.youtube.com/watch?v=shared00001", "1_MCR_X", "MCR"), DEFAULT_DEDUP_WINDOW_HOURS)
        .unwrap()
        .job_id();
    let (row, _) = ingest(&repo, &mail("ΘΕΜΑΤΑ", "1. ΑΓΩΝΑΣ\nhttps://www.youtube.com/watch?v=shared00001"));
    let queued: Vec<QueuedFromMail> = serde_json::from_str(&row.jobs_json).unwrap();
    assert_eq!(queued[0].result, Enqueued::DuplicateActive { existing_id: first });
    let jobs = repo.jobs_for_mail(&row.internet_message_id, &[first]).unwrap();
    let view = build(&row, &jobs, &ParserConfig::default());
    assert_eq!(view.links[0].jobs, vec![first]);
    assert!(view.jobs[0].shared, "it is another entry's job");
}

#[test]
fn a_link_mcr_queues_from_the_text_is_named_after_its_neighbours() {
    let body = "1. ΣΕΙΣΜΟΣ\nhttps://www.youtube.com/watch?v=near0000001\nΔείτε και https://www.lasithi-news.example/\n\n2. ΚΑΙΡΟΣ\nhttps://www.youtube.com/watch?v=near0000002";
    let (_d, repo) = repo();
    let (row, jobs) = ingest(&repo, &mail("ΘΕΜΑΤΑ", body));
    let view = build(&row, &jobs, &ParserConfig::default());
    assert_eq!(view.next_index, "3");
    let skipped = view.links.iter().find(|l| l.url.contains("lasithi")).unwrap();
    let (journalist, keyword, index) = mail_view::naming_for_link(&row, &view, &jobs, &skipped.id).unwrap();
    assert_eq!((journalist.as_str(), keyword.as_str(), index.as_str()), ("GEORGIOU", "SEISMOS", "3"));
}

#[test]
fn notes_explain_in_greek_what_the_parser_did() {
    let (_d, repo) = repo();
    let mut m = mail("ΕΚΤΑΚΤΟ: ΘΕΜΑΤΑ", "1. ΑΡΘΡΟ\nhttps://www.iefimerida.gr/zoi/arthro-test\nΓΙΑ ΠΛΑΝΑ: 2 ΠΡΩΤΑ ΒΙΝΤΕΟ");
    m.from_address = "unknown@example.org".into();
    let (row, jobs) = ingest(&repo, &m);
    let view = build(&row, &jobs, &ParserConfig::default());
    let texts: Vec<&str> = view.notes.iter().map(|n| n.text.as_str()).collect();
    assert!(texts.iter().any(|t| t.starts_with("Επείγον")), "{texts:?}");
    assert!(texts.iter().any(|t| t.contains("«2 ΠΡΩΤΑ ΒΙΝΤΕΟ»")), "{texts:?}");
    let unresolved = view.notes.iter().find(|n| n.text.contains("Δεν βρέθηκε δημοσιογράφος")).unwrap();
    assert_eq!(unresolved.level, NoteLevel::Warn);
}

/// P18.2: a subject's name two people share, and the recipients do not
/// decide: the note names them, and does not say the name is missing from
/// the roster.
#[test]
fn an_open_tie_note_says_who_the_name_could_be() {
    let (_d, repo) = repo();
    let m = InboundMail {
        from_address: "master@example.gr".into(),
        ..mail("ΘΕΜΑΤΑ ΑΝΝΑΣ", "1. ΑΓΩΝΑΣ\nhttps://www.youtube.com/watch?v=annatie0001")
    };
    let (mut row, jobs) = ingest(&repo, &m);
    let mut two_annas = roster();
    two_annas.push(Journalist {
        id: 0,
        surname: "KOSTAKI".into(),
        full_name: "Anna Kostaki".into(),
        emails: vec!["a.kostaki@example.gr".into()],
        default_priority: 0,
        aliases: vec![],
        groups: vec![],
        created_at: None,
    });
    let parsed = parse(&m, &two_annas, &ParserConfig::default());
    row.parse_json = Some(serde_json::to_string(&MailParseSummary::of(&parsed)).unwrap());
    let view = build(&row, &jobs, &ParserConfig::default());
    let texts: Vec<&str> = view.notes.iter().map(|n| n.text.as_str()).collect();
    assert!(
        texts.contains(&"«ΑΝΝΑΣ» ταιριάζει σε περισσότερους από έναν δημοσιογράφους: Anna Kostaki, Anna Papadaki. Ελέγξτε ποιος είναι."),
        "{texts:?}"
    );
    assert!(!texts.iter().any(|t| t.contains("δεν είναι στη λίστα")), "{texts:?}");
}

/// The text goes out as data. A mail whose body is markup is shown as that
/// markup, character for character, in text runs.
#[test]
fn a_hostile_body_comes_out_as_plain_text() {
    let body = "<img src=x onerror=alert(1)> https://www.youtube.com/watch?v=xss00000001\"><script>alert(2)</script>";
    let (_d, repo) = repo();
    let (row, jobs) = ingest(&repo, &mail("ΘΕΜΑ", body));
    let view = build(&row, &jobs, &ParserConfig::default());
    assert_eq!(shown(&view), body);
    let link = view.text.as_ref().unwrap()[0].lines[0]
        .iter()
        .find_map(|s| match s {
            Segment::Link { t, .. } => Some(t.clone()),
            _ => None,
        })
        .unwrap();
    assert!(!link.contains('<') && !link.contains('"'), "{link}");
}

#[test]
fn a_mail_without_kept_text_still_lists_its_jobs() {
    let (_d, repo) = repo();
    let (mut row, jobs) = ingest(&repo, &mail("ΘΕΜΑΤΑ", "1. ΑΓΩΝΑΣ\nhttps://www.youtube.com/watch?v=notext00001"));
    row.body_text = None;
    let view = build(&row, &jobs, &ParserConfig::default());
    assert!(view.text.is_none());
    assert_eq!(view.jobs.len(), 1);
    assert_eq!(view.jobs[0].link, None);
}

/// P17.7: a mail given up on whose readings queued videos does not say that
/// none was queued; one that queued nothing still does.
#[test]
fn a_failed_mail_says_no_video_was_queued_only_when_it_lists_none() {
    let (_d, repo) = repo();
    let (mut row, jobs) = ingest(&repo, &mail("ΘΕΜΑΤΑ", "1. ΑΓΩΝΑΣ\nhttps://www.youtube.com/watch?v=failed00001"));
    row.outcome = "FAILED".into();
    row.body_text = None;
    let only_note = |row: &ProcessedMail, jobs: &[Job]| {
        let view = build(row, jobs, &ParserConfig::default());
        assert_eq!(view.notes.len(), 1, "{:?}", view.notes);
        assert_eq!(view.notes[0].level, NoteLevel::Warn);
        view.notes[0].text.clone()
    };

    let with_jobs = only_note(&row, &jobs);
    assert_eq!(
        with_jobs,
        "Το σύστημα δεν μπόρεσε να διαβάσει ολόκληρο αυτό το email μετά από επανειλημμένες προσπάθειες. \
         Τα βίντεο που πρόλαβαν να μπουν στην ουρά φαίνονται εδώ· ελέγξτε αν λείπει κάποιο."
    );
    assert!(!with_jobs.contains("Δεν μπήκε κανένα βίντεο"), "{with_jobs}");

    for empty in ["[]", "not json"] {
        row.jobs_json = empty.into();
        assert_eq!(
            only_note(&row, &[]),
            "Το σύστημα δεν μπόρεσε να διαβάσει αυτό το email μετά από επανειλημμένες προσπάθειες. \
             Δεν μπήκε κανένα βίντεο στην ουρά.",
            "jobs_json {empty}"
        );
    }
}

#[test]
fn the_preview_is_the_text_the_parser_read_with_short_links() {
    let body = "Καλησπέρα,\n1. ΣΕΙΣΜΟΣ\nhttps://www.youtube.com/watch?v=prev0000001\n--\nΕλένη Γεωργίου\nΤμήμα Ειδήσεων";
    let p = mail_view::preview(body, "ΘΕΜΑΤΑ", 200);
    assert_eq!(p, "Καλησπέρα, 1. ΣΕΙΣΜΟΣ youtube.com/watch?v=prev0000001");
    let short = mail_view::preview(&"λέξη ".repeat(100), "", 20);
    assert!(short.chars().count() <= 21 && short.ends_with('…'), "{short}");
}

#[test]
fn indices_sort_as_a_journalist_numbers_them() {
    let mut v = vec!["10", "2", "1B", "1", "1A", "1AA"];
    v.sort_by(|a, b| mail_view::index_order(a, b));
    assert_eq!(v, vec!["1", "1A", "1B", "1AA", "2", "10"]);
}

#[test]
fn jobs_keep_their_statuses_in_the_view_input() {
    // `build` reads statuses only through the jobs it is given; a job the
    // desk shows as delivered is a delivered row.
    let (_d, repo) = repo();
    let (row, jobs) = ingest(&repo, &mail("ΘΕΜΑΤΑ", "1. Α\nhttps://www.youtube.com/watch?v=status00001"));
    let leased = repo.lease_job("host:1:0", 60).unwrap().unwrap();
    repo.finish(leased.id, "host:1:0", JobStatus::Completed, None, None, Some("W:/x.mxf")).unwrap();
    let jobs_now = repo.jobs_for_mail(&row.internet_message_id, &[]).unwrap();
    assert_eq!(jobs_now[0].status, JobStatus::Completed);
    let view = build(&row, &jobs_now, &ParserConfig::default());
    assert_eq!(view.links[0].jobs, vec![jobs[0].id]);
}

#[test]
fn keyword_notes_say_what_was_named_from_titles_and_what_is_still_unsure() {
    // P4.34: MCR sees which names came from the videos' own titles and which
    // are still unsure, so it knows which file names to check.
    let (_d, repo) = repo();
    let (mut row, jobs) = ingest(&repo, &mail("τρέιλερ", "https://youtu.be/kwnote00001\nhttps://youtu.be/kwnote00002"));
    let mut summary: serde_json::Value = serde_json::from_str(row.parse_json.as_deref().unwrap()).unwrap();
    summary["warnings"] = serde_json::json!([
        {"code": "KEYWORD_FROM_TITLES", "detail": "1A=DUNEPART"},
        {"code": "KEYWORD_UNCERTAIN", "detail": "1B TREILER (generic, shared by 2 links)"}
    ]);
    row.parse_json = Some(summary.to_string());
    let view = build(&row, &jobs, &ParserConfig::default());
    let titles = view.notes.iter().find(|n| n.text.contains("τίτλους των ίδιων των βίντεο")).expect("titles note");
    assert!(titles.text.contains("1A=DUNEPART") && titles.level == NoteLevel::Info);
    let unsure = view.notes.iter().find(|n| n.text.starts_with("Λέξη-κλειδί αβέβαιη")).expect("uncertain note");
    assert!(unsure.text.contains("1B TREILER") && unsure.level == NoteLevel::Warn);
}

#[test]
fn a_cut_body_tells_mcr_to_look_further_down() {
    // P17.39: the parser read only the first 1 MiB; MCR checks the rest.
    let (_d, repo) = repo();
    let (mut row, jobs) = ingest(&repo, &mail("ΘΕΜΑΤΑ", "https://youtu.be/cutnote0001"));
    let mut summary: serde_json::Value = serde_json::from_str(row.parse_json.as_deref().unwrap()).unwrap();
    summary["warnings"] = serde_json::json!([{"code": "BODY_TRUNCATED"}]);
    row.parse_json = Some(summary.to_string());
    let view = build(&row, &jobs, &ParserConfig::default());
    let note = view.notes.iter().find(|n| n.text.contains("ξεπερνούσε το 1 MB")).expect("cut note");
    assert_eq!(note.level, NoteLevel::Warn);
    assert!(note.text.contains("συνδέσμους πιο κάτω"));
}

/// P17.67: a mail with 105 video links and a front page.
fn over_limit_mail() -> InboundMail {
    let mut body: Vec<String> = (1..=105).map(|i| format!("https://www.youtube.com/watch?v=v{i:010}")).collect();
    body.push("https://events.example/".into());
    mail("ΘΕΜΑΤΑ", &body.join("\n"))
}

/// P17.67: the links past the limit say why and can be queued from the mail;
/// the first 100 have their jobs, and a non-story link keeps its own reason.
#[test]
fn links_past_the_limit_say_why_and_can_be_queued() {
    let (_d, repo) = repo();
    let (row, jobs) = ingest(&repo, &over_limit_mail());
    assert_eq!(jobs.len(), 100);
    let view = build(&row, &jobs, &ParserConfig::default());
    let videos: Vec<&mail_view::LinkView> = view.links.iter().filter(|l| l.url.contains("youtube")).collect();
    assert_eq!(videos.len(), 105);
    for l in &videos[..100] {
        assert_eq!(l.jobs.len(), 1, "{l:?}");
        assert!(l.skip.is_none(), "{l:?}");
    }
    for l in &videos[100..] {
        assert!(l.jobs.is_empty());
        let skip = l.skip.clone().expect("a reason");
        assert!(skip.reason.contains("πάνω από 100 συνδέσμους") && skip.can_queue, "{skip:?}");
    }
    let front = view.links.iter().find(|l| l.url.contains("events.example")).unwrap().skip.clone().unwrap();
    assert!(front.reason.contains("Δεν μοιάζει με σελίδα είδησης"), "{front:?}");
    let note = view.notes.iter().find(|n| n.text.contains("όριο 100 ανά email")).expect("a note about the limit");
    assert!(note.text.starts_with("5 σύνδεσμοι"), "{note:?}");
    assert_eq!(note.level, NoteLevel::Warn);
}

/// P17.67: a summary stored before the limit (no `over_limit`) still reads,
/// and no link is said to be past the limit.
#[test]
fn a_summary_stored_before_the_limit_still_reads() {
    let (_d, repo) = repo();
    let (mut row, jobs) = ingest(&repo, &over_limit_mail());
    let mut v: serde_json::Value = serde_json::from_str(row.parse_json.as_deref().unwrap()).unwrap();
    assert!(v.as_object_mut().unwrap().remove("over_limit").is_some(), "the field is stored");
    v["warnings"] = serde_json::json!([]);
    row.parse_json = Some(v.to_string());
    assert!(MailParseSummary::stored(&row).is_some_and(|s| s.over_limit.is_empty()));
    let view = build(&row, &jobs, &ParserConfig::default());
    assert!(!view.links.iter().filter_map(|l| l.skip.as_ref()).any(|s| s.reason.contains("πάνω από 100")), "{:?}", view.links);
    assert!(!view.notes.iter().any(|n| n.text.contains("όριο 100")));
}

/// P17.67: links past the limit that the kept text no longer shows (cut, or
/// dropped after the retention period) are still listed and can be queued.
#[test]
fn links_past_the_limit_missing_from_the_kept_text_can_still_be_queued() {
    let (_d, repo) = repo();
    let (mut row, jobs) = ingest(&repo, &over_limit_mail());
    let body = row.body_text.clone().unwrap();
    let cut = body.find("\nhttps://www.youtube.com/watch?v=v0000000101").expect("link 101 is in the text");
    row.body_text = Some(body[..cut].to_string());
    for text in [row.body_text.clone(), None] {
        row.body_text = text;
        let view = build(&row, &jobs, &ParserConfig::default());
        let waiting: Vec<&mail_view::LinkView> = view.links.iter().filter(|l| l.jobs.is_empty() && l.skip.is_some()).collect();
        let urls: Vec<String> = waiting.iter().map(|l| l.url.clone()).filter(|u| u.contains("youtube")).collect();
        let want: Vec<String> = (101..=105).map(|i| format!("https://www.youtube.com/watch?v=v{i:010}")).collect();
        assert_eq!(urls, want, "text kept: {}", row.body_text.is_some());
        for l in waiting.iter().filter(|l| l.url.contains("youtube")) {
            let skip = l.skip.as_ref().unwrap();
            assert!(skip.can_queue && skip.reason.contains("πάνω από 100"), "{skip:?}");
            assert_eq!(l.role, LineRole::Read);
        }
        let ids: HashSet<&str> = view.links.iter().map(|l| l.id.as_str()).collect();
        assert_eq!(ids.len(), view.links.len(), "link ids are unique");
    }
}

/// P18.13: an ignored mail's view says which rule ignored it, first; a video
/// link in it can be queued by hand; an action link still cannot.
#[test]
fn an_ignored_mail_shows_its_rule_and_its_links_can_be_queued() {
    let m = InboundMail {
        from_address: "news@letter.example".into(),
        ..mail(
            "Εβδομαδιαίο δελτίο",
            "Η εκδήλωση: https://www.youtube.com/watch?v=ig0000003\nΔιαγραφή: https://letter.example/unsubscribe?u=1",
        )
    };
    let parsed = parse(&m, &roster(), &ParserConfig::default());
    let row = ProcessedMail {
        internet_message_id: "<ign@letter.example>".into(),
        outcome: "IGNORED".into(),
        subject: Some(m.subject.clone()),
        jobs_json: "[]".into(),
        body_text: Some(m.readable_body()),
        parse_json: Some(serde_json::to_string(&MailParseSummary::of(&parsed)).unwrap()),
        ignored_rule_id: Some(5),
        ignored_rule_name: Some("Δελτία του φορέα".into()),
        ..Default::default()
    };
    let view = build(&row, &[], &ParserConfig::default());
    let first = view.notes.first().expect("a note");
    assert_eq!(first.level, NoteLevel::Info);
    assert!(first.text.contains("«Δελτία του φορέα»") && first.text.contains("Επεξεργασία κανονικά"), "{first:?}");
    let link = |needle: &str| view.links.iter().find(|l| l.url.contains(needle)).unwrap_or_else(|| panic!("{needle}: {:?}", view.links));
    let video = link("ig0000003").skip.clone().expect("not a job");
    assert!(video.can_queue && video.reason.contains("αγνοήθηκε από κανόνα"), "{video:?}");
    assert!(!link("unsubscribe").skip.clone().expect("not a job").can_queue);

    // The same mail recorded normally has no such note.
    let normal = ProcessedMail { outcome: "JOBS".into(), ignored_rule_id: None, ignored_rule_name: None, ..row };
    assert!(!build(&normal, &[], &ParserConfig::default()).notes.iter().any(|n| n.text.contains("Αγνοήθηκε")));
}

/// The forward of fixture 50 recorded with both its links already queued by
/// the earlier mail (P18.18), `at` the earlier mail's time.
fn forward_with_both_links_earlier(at: Option<chrono::DateTime<chrono::Utc>>) -> ProcessedMail {
    let raw = std::fs::read(Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/50_same_story_forwarded_by_a_colleague.eml")).unwrap();
    let mail = InboundMail::from_rfc822("fixture", &raw).unwrap();
    let parsed = parse(&mail, &roster(), &ParserConfig::default());
    let earlier = |url: &str, job_id: i64| mail_view::SameAsEarlier {
        url: Some(url.into()),
        attachment_id: None,
        job_id,
        mail: "<fixture-49@example.gr>".into(),
        from: Some("Anna Papadaki".into()),
        at,
    };
    let summary = MailParseSummary {
        origin: omni_email::parser::mail_origin(&mail, &roster()),
        same_as_earlier: vec![
            earlier("https://www.youtube.com/watch?v=Fixture4901", 7),
            earlier("https://we.tl/t-Fixture4902", 8),
        ],
        ..MailParseSummary::of(&parsed)
    };
    ProcessedMail {
        internet_message_id: "<fixture-50@example.gr>".into(),
        outcome: "JOBS".into(),
        subject: Some(mail.subject.clone()),
        jobs_json: "[]".into(),
        body_text: Some(mail_view::stored_text(&mail.readable_body())),
        parse_json: Some(serde_json::to_string(&summary).unwrap()),
        ..Default::default()
    }
}

/// P18.18 (T11): each link a forward did not queue because the earlier mail
/// had, says so with the earlier job's number and keeps «Λήψη και αυτού»;
/// the note names the earlier sender, with its time only when it is known.
#[test]
fn a_link_that_came_with_an_earlier_mail_says_so_and_can_be_queued() {
    use chrono::TimeZone;
    let at = chrono::Utc.with_ymd_and_hms(2026, 12, 10, 7, 10, 0).unwrap();
    let view = build(&forward_with_both_links_earlier(Some(at)), &[], &ParserConfig::default());
    let read: Vec<&mail_view::LinkView> = view.links.iter().filter(|l| l.role == LineRole::Read).collect();
    assert_eq!(read.len(), 2, "{:?}", view.links);
    for (l, id) in read.iter().zip([7, 8]) {
        let skip = l.skip.clone().expect("not a job of this mail");
        assert_eq!(
            skip.reason,
            format!("Ίδιο με προηγούμενο email: υπάρχει ήδη η εργασία #{id}. Δεν μπήκε ξανά στην ουρά."),
            "{}",
            l.url
        );
        assert!(skip.can_queue, "{}", l.url);
    }
    let local = at.with_timezone(&chrono::Local).format("%d/%m %H:%M").to_string();
    let expected = format!("Ίδιο με το email από Anna Papadaki ({local}): δεν μπήκε κανένα νέο βίντεο στην ουρά.");
    assert!(view.notes.iter().any(|n| n.level == NoteLevel::Info && n.text == expected), "{:?}", view.notes);

    // No time known: none is shown, never "now".
    let view = build(&forward_with_both_links_earlier(None), &[], &ParserConfig::default());
    let expected = "Ίδιο με το email από Anna Papadaki: δεν μπήκε κανένα νέο βίντεο στην ουρά.";
    assert!(view.notes.iter().any(|n| n.text == expected), "{:?}", view.notes);
}

/// P18.18 review B2: with no kept text (cut, or past the retention period)
/// the links that came with the earlier mail are still listed, with their
/// reason and «Λήψη και αυτού».
#[test]
fn a_link_that_came_with_an_earlier_mail_is_listed_without_the_text() {
    let row = ProcessedMail { body_text: None, ..forward_with_both_links_earlier(None) };
    let view = build(&row, &[], &ParserConfig::default());
    let urls: Vec<&str> = view.links.iter().map(|l| l.url.as_str()).collect();
    assert_eq!(urls, ["https://www.youtube.com/watch?v=Fixture4901", "https://we.tl/t-Fixture4902"]);
    for (l, id) in view.links.iter().zip([7, 8]) {
        let skip = l.skip.clone().expect("not a job of this mail");
        assert!(skip.can_queue && skip.reason.contains(&format!("εργασία #{id}")), "{skip:?}");
    }
}

/// P18.27: a journalist found by «ΓΙΑ X» in the text is stored as `body_for`
/// and shown so; the older values read as before.
#[test]
fn a_journalist_named_by_gia_in_the_text_says_so() {
    let stored = r#"{"journalist":"STAVRAKAKI","how":"body_for","outcome":"JOBS","sections":[{"index_str":"1"}]}"#;
    let summary: MailParseSummary = serde_json::from_str(stored).unwrap();
    assert_eq!(mail_view::how_el(summary.how), "από το κείμενο («ΓΙΑ …»)");
    assert_eq!(serde_json::to_value(&summary).unwrap()["how"], "body_for");
    for (old, label) in [("subject", "από το θέμα του email"), ("body_override", "από το κείμενο («ΣΤΟ ΟΝΟΜΑ …»)")] {
        let s: MailParseSummary = serde_json::from_str(&stored.replace("body_for", old)).unwrap();
        assert_eq!(mail_view::how_el(s.how), label);
    }
}

/// P18.18 (T13): a summary stored before this item has neither field, and
/// one without them is stored exactly as before: old rows read and view as
/// they did.
#[test]
fn a_summary_stored_before_origins_reads_as_before() {
    let (_d, repo) = repo();
    let raw = std::fs::read(Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/49_story_from_a_journalist.eml")).unwrap();
    let mail = InboundMail::from_rfc822("fixture", &raw).unwrap();
    let (row, jobs) = ingest(&repo, &mail);
    let stored: serde_json::Value = serde_json::from_str(row.parse_json.as_deref().unwrap()).unwrap();
    assert!(stored.get("origin").is_none() && stored.get("same_as_earlier").is_none(), "{stored}");
    let old = r#"{"journalist":"PAPADAKI","how":"sender","outcome":"JOBS","sections":[{"index_str":"1"},{"index_str":"2"}]}"#;
    let summary: MailParseSummary = serde_json::from_str(old).unwrap();
    assert!(summary.origin.is_none() && summary.same_as_earlier.is_empty());
    let view = build(&row, &jobs, &ParserConfig::default());
    let old_row = ProcessedMail { parse_json: Some(old.into()), ..row };
    let old_view = build(&old_row, &jobs, &ParserConfig::default());
    assert_eq!(view.links, old_view.links);
    assert!(view.links.iter().filter(|l| l.role == LineRole::Read).all(|l| !l.jobs.is_empty() && l.skip.is_none()));
    assert!(!old_view.notes.iter().any(|n| n.text.contains("Ίδιο με")), "{:?}", old_view.notes);
}

// ---------------------------------------------------------------------------
// P19.2: a skipped link's kind, shared by the mail view and the Email tab's list
// ---------------------------------------------------------------------------

/// The kind of `url` in the stored `row`, as the list reads it.
fn list_kind(row: &ProcessedMail, url: &str, cfg: &ParserConfig) -> SkipKind {
    let s = MailParseSummary::stored(row);
    let over = s.as_ref().is_some_and(|s| s.over_limit.iter().any(|u| u == url));
    skip_kind(url, false, over, MailFlags::of(s.as_ref(), &row.outcome), cfg)
}

/// The list's counts for the stored `row`.
fn list_counts(row: &ProcessedMail, cfg: &ParserConfig) -> LinkCounts {
    let s = MailParseSummary::stored(row).expect("a stored summary");
    let queued: Vec<QueuedFromMail> = serde_json::from_str(&row.jobs_json).unwrap();
    mail_view::link_counts(&s, &row.outcome, &queued, cfg)
}

/// The links the view of `row` offers («Λήψη και αυτού»: no job, `can_queue`).
fn offered(row: &ProcessedMail, jobs: &[Job], cfg: &ParserConfig) -> Vec<(String, LineRole)> {
    build(row, jobs, cfg)
        .links
        .into_iter()
        .filter(|l| l.skip.as_ref().is_some_and(|s| s.can_queue))
        .map(|l| (l.url, l.role))
        .collect()
}

/// Every kind keeps the words and the «can queue» the view had before the
/// split (P19.2). THE rule: a kind the view offers (`can_queue`) is counted by
/// the list (`open` if worth a look, else `other`); one it does not is not.
#[test]
fn every_skip_kind_keeps_its_words_and_whatever_the_view_offers_is_counted() {
    let max = omni_email::parser::MAX_AUTO_JOBS_PER_MAIL;
    let over = format!("Το email είχε πάνω από {max} συνδέσμους: αυτός ήταν μετά τον {max}ό και δεν μπήκε αυτόματα στην ουρά.");
    let (open, other) = (Some(true), Some(false));
    let table: Vec<(SkipKind, &str, bool, Option<bool>)> = vec![
        (SkipKind::Removed, "Αφαιρέθηκε από το MCR.", true, open),
        (SkipKind::OverLimit, over.as_str(), true, open),
        (SkipKind::MailClient, "Σύνδεσμος του προγράμματος email, όχι του αποστολέα.", false, None),
        (SkipKind::Action, "Σύνδεσμος ενέργειας (διαγραφή, απεγγραφή, λογαριασμός): δεν ανοίγει ποτέ.", false, None),
        (SkipKind::TransferPage, "Σελίδα της υπηρεσίας μεταφοράς, όχι αρχείο.", true, open),
        (SkipKind::Photo, "Φωτογραφία: κατεβαίνουν μόνο βίντεο.", false, None),
        (SkipKind::PhotoByServer, "Φωτογραφία: κατεβαίνουν μόνο βίντεο.", true, open),
        (SkipKind::Document, "Έγγραφο, όχι σελίδα με βίντεο.", false, None),
        (SkipKind::IgnoredByRule, "Το email αγνοήθηκε από κανόνα: δεν μπήκε αυτόματα στην ουρά.", true, open),
        (
            SkipKind::TransferNotice,
            "Ειδοποίηση της υπηρεσίας μεταφοράς για αρχεία που στείλαμε εμείς ή μήνυμα της υπηρεσίας.",
            true,
            open,
        ),
        (SkipKind::NotAStory, "Δεν μοιάζει με σελίδα είδησης: αρχική σελίδα, προφίλ, χάρτης ή φόρμα.", true, other),
        (SkipKind::UnknownSiteHeld, "Σύνδεσμος σε άγνωστο site από αποστολέα εκτός σύνταξης: δεν ανοίγει αυτόματα.", true, open),
        (SkipKind::NotChosen, "Δεν επιλέχθηκε, π.χ. επειδή το «ΓΙΑ ΠΛΑΝΑ» έδειξε άλλους συνδέσμους.", true, open),
    ];
    assert_eq!(table.iter().map(|t| t.0).collect::<Vec<_>>(), SkipKind::ALL.to_vec(), "every kind, once");
    for (kind, reason, can_queue, counted) in table {
        let skip = kind.skip();
        assert_eq!((skip.reason.as_str(), skip.can_queue), (reason, can_queue), "{kind:?}");
        assert_eq!(kind.counted(), counted, "{kind:?}");
        assert_eq!(kind.counted().is_some(), skip.can_queue, "{kind:?}: the view offers it and the list does not count it");
    }
}

/// THE rule over real mail, every role: the list counts (open + other) exactly
/// the links the view offers, link by link of the read text by one function,
/// under two parser settings. A read story link (queued), a front page, a
/// photo, an unsubscribe link, a signature's link, a quoted reply's link and a
/// forwarded header's link.
#[test]
fn the_list_counts_exactly_what_the_view_offers_in_every_role() {
    let reply = "1. ΕΓΚΑΙΝΙΑ\nhttps://www.youtube.com/watch?v=agree000001\n\
                 Δείτε και https://www.lasithi-agree.example/\n\
                 Φωτογραφία: https://www.example.org/press/agree-1.jpg\n\
                 Απεγγραφή: https://newsletter.us1.list-manage.com/unsubscribe?u=ab&id=cd\n\
                 Όροι: https://www.transfernow.net/en/legal/terms\n\n\
                 Στις Τρί 6 Οκτ 2026 στις 19:02, ο/η Master Desk έγραψε:\n\
                 > στείλε και αυτό\n\
                 > https://www.youtube.com/watch?v=quoted00002";
    let signed = "1. ΣΕΙΣΜΟΣ\nhttps://www.youtube.com/watch?v=sign0000002\n--\nΕλένη Γεωργίου\nhttps://www.facebook.com/example.newsroom";
    let forward = "Για το δελτίο.\n\nΑπό: Άννα Παπαδάκη <a.papadaki@example.gr>\nΣτάλθηκε: Τετάρτη, 7 Οκτωβρίου 2026 11:55\n\
                   Προς: Master Desk <master@example.gr>\nΘέμα: VIRAL https://www.youtube.com/watch?v=fwdhead0001\n\n\
                   https://www.instagram.com/reel/DdX9kq2sAbC/";
    let (_d, repo) = repo();
    let mut roles: Vec<LineRole> = Vec::new();
    for (n, (subject, body)) in [("RE: θέματα", reply), ("ΘΕΜΑΤΑ", signed), ("FW: VIRAL", forward)].into_iter().enumerate() {
        let mut m = mail(subject, body);
        m.internet_message_id = format!("<every-role-{n}@example.gr>");
        let (row, jobs) = ingest(&repo, &m);
        let mut known = ParserConfig::default();
        known.tier2_domains.push("lasithi-agree.example".into());
        for cfg in [ParserConfig::default(), known] {
            let view = build(&row, &jobs, &cfg);
            roles.extend(view.links.iter().map(|l| l.role).filter(|r| !roles.contains(r)).collect::<Vec<_>>());
            for l in view.links.iter().filter(|l| l.role == LineRole::Read) {
                let Some(skip) = &l.skip else { continue };
                assert_eq!(list_kind(&row, &l.url, &cfg).skip(), *skip, "{}: the view and the list disagree", l.url);
            }
            let offers = offered(&row, &jobs, &cfg);
            let counts = list_counts(&row, &cfg);
            assert_eq!(counts.open + counts.other, offers.len(), "{subject}: {offers:?} {counts:?}");
        }
    }
    for role in [LineRole::Read, LineRole::Quoted, LineRole::Forwarded, LineRole::Signature] {
        assert!(roles.contains(&role), "no {role:?} link in the test mail: {roles:?}");
    }
}

/// A journalist-less «δείτε παρακάτω» reply whose only video link is in the
/// quoted part, or a forward whose only one is in a header line: the parser
/// read none, the view offers it, and the list counts it as one to check.
#[test]
fn a_link_only_in_a_quoted_reply_or_a_forwarded_header_is_counted() {
    let (_d, repo) = repo();
    let cfg = ParserConfig::default();
    for (n, (subject, body, role)) in [
        ("RE: θέματα", "Δείτε παρακάτω.\n\nΣτις Τρί 6 Οκτ 2026 στις 19:02, ο/η Master Desk έγραψε:\n> https://www.youtube.com/watch?v=quoted00003", LineRole::Quoted),
        (
            "FW: VIRAL",
            "Για το δελτίο.\n\nΑπό: Άννα Παπαδάκη <a.papadaki@example.gr>\nΣτάλθηκε: Τετάρτη, 7 Οκτωβρίου 2026 11:55\nΘέμα: VIRAL https://www.youtube.com/watch?v=fwdhead0002\n\nΚαλησπέρα.",
            LineRole::Forwarded,
        ),
    ]
    .into_iter()
    .enumerate()
    {
        let mut m = mail(subject, body);
        m.from_address = "someone@elsewhere.example".into();
        m.internet_message_id = format!("<only-{n}@example.gr>");
        let (row, jobs) = ingest(&repo, &m);
        assert!(jobs.is_empty(), "{subject}");
        assert_eq!(offered(&row, &jobs, &cfg).iter().map(|o| o.1).collect::<Vec<_>>(), [role], "{subject}");
        assert_eq!(MailParseSummary::stored(&row).unwrap().unread_offers, Some(1), "{subject}");
        assert!(list_counts(&row, &cfg).open >= 1, "{subject}: the list calls it nothing to see");
    }
}

/// A summary stored before the count existed: unknown, so never folded; the 1
/// goes to the quiet count, so the row claims no missed link.
#[test]
fn a_summary_stored_before_the_offer_count_is_never_nothing_to_see() {
    let old: MailParseSummary = serde_json::from_str(r#"{"journalist":"MCR","how":"unresolved","outcome":"NO_LINKS"}"#).unwrap();
    assert_eq!(old.unread_offers, None);
    assert_eq!(mail_view::link_counts(&old, "NO_LINKS", &[], &ParserConfig::default()), LinkCounts { open: 0, other: 1 });
    // And the field does not trouble a reader that does not know it (no `deny_unknown_fields`).
    #[derive(serde::Deserialize)]
    struct Older {
        journalist: String,
    }
    let new = serde_json::to_string(&MailParseSummary { unread_offers: Some(2), ..old }).unwrap();
    assert!(new.contains("\"unread_offers\":2"), "{new}");
    assert_eq!(serde_json::from_str::<Older>(&new).unwrap().journalist, "MCR");
}

/// A kind that depends on the parser's settings: an unknown site's front page
/// is offered but unlikely (`other`), the same address on a known news site
/// is one MCR may well want (`open`). Neither is nothing to see.
#[test]
fn a_front_page_is_counted_as_unlikely_and_a_known_site_as_open() {
    let (_d, repo) = repo();
    let (row, jobs) = ingest(&repo, &mail("Καλησπέρα", "Δείτε https://www.portal-twocfg.example/"));
    assert!(jobs.is_empty());
    let mut known = ParserConfig::default();
    known.tier2_domains.push("portal-twocfg.example".into());
    let url = "https://www.portal-twocfg.example/";
    assert_eq!(list_kind(&row, url, &ParserConfig::default()), SkipKind::NotAStory);
    assert_eq!(list_counts(&row, &ParserConfig::default()), LinkCounts { open: 0, other: 1 });
    assert_eq!(list_kind(&row, url, &known), SkipKind::NotChosen);
    assert_eq!(list_counts(&row, &known), LinkCounts { open: 1, other: 0 });
}

/// One mail per side: an outsider's held link, links past the limit, a photo
/// by its server only are open; photos with an extension, documents and
/// action links are not offered and not counted; a link with a job is not.
#[test]
fn the_list_counts_only_the_links_the_view_offers() {
    let (_d, repo) = repo();
    let cfg = ParserConfig::default();
    // An outsider's link to an unknown site, held (P15.2).
    let mut held = mail("Εγκαίνια", "Τα πλάνα: https://www.municipality.example/news/egkainia");
    held.from_address = "press@municipality.example".into();
    held.internet_message_id = "<held@example.gr>".into();
    let (row, jobs) = ingest(&repo, &held);
    assert!(jobs.is_empty());
    assert_eq!(list_kind(&row, "https://www.municipality.example/news/egkainia", &cfg), SkipKind::UnknownSiteHeld);
    assert_eq!(list_counts(&row, &cfg), LinkCounts { open: 1, other: 0 }, "a held link is worth a look");

    // Past the limit: the 5 links are open; the front page is other; the 100 with a job are not counted.
    let mut over = over_limit_mail();
    over.internet_message_id = "<over@example.gr>".into();
    let (row, _) = ingest(&repo, &over);
    assert_eq!(list_counts(&row, &cfg), LinkCounts { open: 5, other: 1 });

    // Photos by their server only (P15.5): a misread video stays worth a look.
    let raw = std::fs::read(Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/47_photo_links_without_extension.eml")).unwrap();
    let (row, _) = ingest(&repo, &InboundMail::from_rfc822("fixture", &raw).unwrap());
    assert!(list_counts(&row, &cfg).open >= 1);

    // Nothing offered: a .jpg, a .pdf, an unsubscribe link.
    let mut none = mail(
        "Δελτίο",
        "https://www.example.org/press/none-1.jpg\nhttps://www.example.org/press/none-1.pdf\n\
         https://newsletter.us1.list-manage.com/unsubscribe?u=ab&id=none",
    );
    none.internet_message_id = "<none@example.gr>".into();
    let (row, jobs) = ingest(&repo, &none);
    assert!(jobs.is_empty());
    assert!(offered(&row, &jobs, &cfg).is_empty());
    assert_eq!(list_counts(&row, &cfg), LinkCounts::default(), "{:?}", MailParseSummary::stored(&row).map(|s| s.ignored_urls));
}
