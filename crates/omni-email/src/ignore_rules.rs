//! Mail ignore rules (P18.13): a mail that matches one makes no job, and its
//! attachments are not saved; MCR finds it under «Αγνοημένα» and can read it
//! normally from there.
//!
//! The owner's rule is "never drop a real video": every rule is explicit and
//! visible, and the guards below hold for each one.
//!
//! * G1, protected sender: a roster address, or an address at or under one of
//!   the station's own domains. No built-in rule ever matches one; a rule a
//!   person made matches one only when it names that exact address.
//! * G2, the valve: a built-in rule never matches a mail from which the
//!   deterministic parser would queue anything (a link of any tier, an
//!   attachment).
//! * G3, delivery: no rule ever matches a transfer service delivering files
//!   to us («X has sent you files»).
//!
//! A rule never matches on a generic word («βίντεο») or a link host alone
//! ([`validate`]). Pure: the watcher reads the rules and the roster, and
//! records which rule ignored a mail, so «Επεξεργασία κανονικά» can undo it.

use std::sync::{LazyLock, OnceLock};

use chrono::{DateTime, Utc};
use regex::Regex;
use serde::Serialize;

use omni_core::models::{Journalist, MailIgnoreRule, NewMailIgnoreRule, RuleCandidate};

use crate::locker_notice::{domain_is, fold, notice_kind, NoticeKind, SERVICE_DOMAINS};
use crate::mail::InboundMail;
use crate::parser::{self, warnings, ParsedEmail};

/// The built-in rules, one row each in `mail_ignore_rules` (migration 44).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Builtin {
    /// (a) A transfer service's notice about files we sent.
    TransferReceipts,
    /// (b) DIGI8's ad-delivery notices.
    AdDelivery,
    /// (c) Pinterest, and bulk mail (`List-Unsubscribe`) from outside.
    SocialBulk,
    /// (d) hamogelo.gr missing-child alerts.
    AlertServices,
}

impl Builtin {
    pub const ALL: [Builtin; 4] = [Self::TransferReceipts, Self::AdDelivery, Self::SocialBulk, Self::AlertServices];

    pub fn code(self) -> &'static str {
        match self {
            Self::TransferReceipts => "transfer_receipts",
            Self::AdDelivery => "ad_delivery",
            Self::SocialBulk => "social_bulk",
            Self::AlertServices => "alert_services",
        }
    }

    pub fn from_code(code: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|b| b.code() == code)
    }
}

/// A subject with one of these is about files sent to us, never a receipt (a).
const RECEIPT_VETOES: &[&str] = &[
    "SENT YOU", "ΣΑΣ ΕΣΤΕΙΛΕ", "RECEIVED", "ΛΑΒΑΤΕ", "RECOVER", "SHARED", "INVITED YOU",
    // «X added 3 files to Clips»: files someone put in a folder we share.
    "ADDED", "ΠΡΟΣΘΕΣΕ", "ΠΡΟΣΤΕΘΗΚ",
];
/// The service's own mail (a) ignores: only the storage alerts the corpus
/// showed (6 Dropbox mails, «your Dropbox is full»). Any other service mail
/// stays for MCR.
const SERVICE_MAIL_SUBJECTS: &[&str] = &["STORAGE", "IS FULL", "STILL FULL", "OUT OF SPACE", "ΑΠΟΘΗΚΕΥΤΙΚ", "ΓΕΜΑΤ"];
/// DIGI8's notices (b).
const AD_PHRASES: &[&str] = &["TV AD SENT TO CHANNEL", "TV AD INGEST OK"];
/// Words that alone never make a phrase specific enough (compared folded).
const GENERIC_WORDS: &[&str] = &[
    "VIDEO", "VIDEOS", "ΒΙΝΤΕΟ", "ΒΙΝΤΕΑΚΙ", "MP4", "MOV", "MXF", "ΠΛΑΝΑ", "ΠΛΑΝΟ", "LINK", "LINKS", "ΣΥΝΔΕΣΜΟΣ",
    "ΑΡΧΕΙΟ", "ΑΡΧΕΙΑ", "FILE", "FILES", "YOUTUBE", "FACEBOOK", "INSTAGRAM", "TIKTOK", "RE", "FW", "FWD", "ΑΠ", "ΠΡ",
    "ΘΕΜΑ",
];
/// Reply and forward prefixes a proposed phrase leaves out.
const SUBJECT_PREFIXES: &[&str] = &["RE:", "FW:", "FWD:", "ΑΠ:", "ΠΡ:"];

pub const MAX_PHRASE_CHARS: usize = 120;
pub const MAX_NAME_CHARS: usize = 80;
const MIN_PHRASE_CHARS: usize = 4;
const PROPOSED_CHARS: usize = 60;

const E_SENDER: &str = "Ο κανόνας χρειάζεται αποστολέα: μια διεύθυνση email ή, για όλο τον τομέα, έναν τομέα όπως example.gr.";
const E_SERVICE: &str = "Για μια υπηρεσία μεταφοράς αρχείων δώστε και μια φράση του θέματος.";

static RE_ADDRESS: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[^@\s<>]+@[a-z0-9](?:[a-z0-9-]*[a-z0-9])?(?:\.[a-z0-9](?:[a-z0-9-]*[a-z0-9])?)+$").unwrap());
static RE_DOMAIN: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[a-z0-9](?:[a-z0-9-]*[a-z0-9])?(?:\.[a-z0-9](?:[a-z0-9-]*[a-z0-9])?)+$").unwrap());
/// A phrase that is only a host (`site.gr`, `youtube.com/`).
static RE_HOST: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[\p{L}0-9-]+(?:\.[\p{L}0-9-]+)+/?$").unwrap());
/// A link in a mail's text.
static RE_URL: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#"(?i)\bhttps?://[^\s<>"'\)\]]+"#).unwrap());

/// An address as compared: trimmed, without angle brackets, lowercase.
fn address(a: &str) -> String {
    a.trim().trim_start_matches('<').trim_end_matches('>').trim().to_lowercase()
}

fn domain_of(addr: &str) -> Option<&str> {
    addr.rsplit_once('@').map(|(_, d)| d).filter(|d| !d.is_empty())
}

/// `domain` is `of` or one of its subdomains.
fn at_or_under(domain: &str, of: &str) -> bool {
    domain == of || domain.ends_with(&format!(".{of}"))
}

fn from_a_service(from: &str) -> bool {
    SERVICE_DOMAINS.iter().any(|d| domain_is(from, d))
}

/// G1: a roster address, or an address at or under the station's own domains
/// (those of the roster's addresses, public mail providers left out). An
/// empty roster protects nobody, so the built-ins work on a fresh install.
pub fn is_protected(from: &str, roster: &[Journalist]) -> bool {
    let from = address(from);
    if roster.iter().flat_map(|j| j.emails.iter()).any(|e| address(e) == from) {
        return true;
    }
    let Some(domain) = domain_of(&from) else { return false };
    parser::own_mail_domains(roster).iter().any(|d| at_or_under(domain, d))
}

/// What `mail` is as transfer-service mail, with the desk's own addresses as
/// the parser passes them (`parser::parse`).
fn notice_of(mail: &InboundMail, roster: &[Journalist]) -> NoticeKind {
    let own: Vec<String> = roster.iter().filter(|j| j.surname == "MCR").flat_map(|j| j.emails.iter().cloned()).collect();
    notice_kind(mail, &own)
}

/// What a mail is, worked out once for every rule.
struct Facts<'a> {
    mail: &'a InboundMail,
    parsed: &'a ParsedEmail,
    roster: &'a [Journalist],
    from: String,
    subject: String,
    body: OnceLock<String>,
    notice: OnceLock<NoticeKind>,
    protected: OnceLock<bool>,
}

impl<'a> Facts<'a> {
    fn new(mail: &'a InboundMail, parsed: &'a ParsedEmail, roster: &'a [Journalist]) -> Self {
        Self {
            mail,
            parsed,
            roster,
            from: address(&mail.from_address),
            subject: fold(&mail.subject),
            body: OnceLock::new(),
            notice: OnceLock::new(),
            protected: OnceLock::new(),
        }
    }
    fn body(&self) -> &str {
        self.body.get_or_init(|| fold(&self.mail.readable_body()))
    }
    fn notice(&self) -> &NoticeKind {
        self.notice.get_or_init(|| notice_of(self.mail, self.roster))
    }
    /// G3: a transfer service delivering files to us.
    fn delivery(&self) -> bool {
        matches!(self.notice(), NoticeKind::Delivery { .. })
    }
    fn protected(&self) -> bool {
        *self.protected.get_or_init(|| is_protected(&self.from, self.roster))
    }
}

/// The first enabled rule `mail` matches: the built-ins first, then the rules
/// people made, each by id. `parsed` is the deterministic parse of `mail`
/// (no LLM); `roster` the journalists.
pub fn first_match<'r>(
    mail: &InboundMail,
    parsed: &ParsedEmail,
    rules: &'r [MailIgnoreRule],
    roster: &[Journalist],
) -> Option<&'r MailIgnoreRule> {
    let facts = Facts::new(mail, parsed, roster);
    let mut ordered: Vec<&MailIgnoreRule> = rules.iter().filter(|r| r.enabled).collect();
    ordered.sort_by_key(|r| (r.builtin.is_none(), r.id));
    ordered.into_iter().find(|r| matches_facts(r, &facts))
}

/// Whether `rule` matches `mail`, enabled or not.
pub fn matches(rule: &MailIgnoreRule, mail: &InboundMail, parsed: &ParsedEmail, roster: &[Journalist]) -> bool {
    matches_facts(rule, &Facts::new(mail, parsed, roster))
}

fn matches_facts(rule: &MailIgnoreRule, f: &Facts) -> bool {
    // G3, for every rule.
    if f.delivery() {
        return false;
    }
    match rule.builtin.as_deref() {
        Some(code) => {
            let Some(b) = Builtin::from_code(code) else { return false };
            // G1 and G2 (a link held for MCR counts as a job, unless all are on the named service).
            if f.protected() || f.parsed.jobs().next().is_some() || (held_for_mcr(f.parsed) && !held_only_on_the_service(b, f)) {
                return false;
            }
            builtin_matches(b, f)
        }
        None => {
            let Some(sender) = rule.sender.as_deref().map(address).filter(|s| !s.is_empty()) else { return false };
            if !sender_and_phrases(
                &sender,
                rule.sender_is_domain,
                rule.subject_phrase.as_deref(),
                rule.body_phrase.as_deref(),
                &f.from,
                &f.subject,
                || f.body(),
            ) {
                return false;
            }
            // G1 for a rule a person made: only the exact address.
            !f.protected() || (!rule.sender_is_domain && sender == f.from)
        }
    }
}


/// Whether the parse left links for MCR to decide (G2, as a job would): an
/// outsider's links to unknown sites (P15.2), links past the per-mail limit
/// (P17.67), or a transfer service's mail no template knew with a file link
/// in it (P15.1).
fn held_for_mcr(parsed: &ParsedEmail) -> bool {
    parsed.has_warning(warnings::OUTSIDER_UNKNOWN_SITES)
        || parsed.has_warning(warnings::TOO_MANY_LINKS)
        || parsed
            .warnings
            .iter()
            .any(|w| w.code == warnings::LOCKER_NOTICE && w.detail.as_deref() == Some(warnings::LOCKER_NOTICE_FILE_LINK))
}

/// The service domain a built-in names and `from` is at: pinterest.com for
/// (c) (its List-Unsubscribe half names none), hamogelo.gr for (d),
/// digi8.gr for (b), the transfer service's domain for (a).
fn named_service_domain(b: Builtin, from: &str) -> Option<&'static str> {
    let named: &[&'static str] = match b {
        Builtin::TransferReceipts => SERVICE_DOMAINS,
        Builtin::AdDelivery => &["digi8.gr"],
        Builtin::SocialBulk => &["pinterest.com"],
        Builtin::AlertServices => &["hamogelo.gr"],
    };
    named.iter().copied().find(|d| domain_is(from, d))
}

/// G2's one exception: the only thing held for MCR is an outsider's links,
/// and every one of them is on the service domain the built-in named (a pin
/// in a Pinterest mail is not a story from elsewhere). Any held link on
/// another site, links past the limit, or a service mail with a file link
/// keep the mail visible.
fn held_only_on_the_service(b: Builtin, f: &Facts) -> bool {
    let Some(domain) = named_service_domain(b, &f.from) else { return false };
    let p = f.parsed;
    let only_outsider_links = !p.has_warning(warnings::TOO_MANY_LINKS)
        && !p
            .warnings
            .iter()
            .any(|w| w.code == warnings::LOCKER_NOTICE && w.detail.as_deref() == Some(warnings::LOCKER_NOTICE_FILE_LINK));
    only_outsider_links
        && !p.held_urls.is_empty()
        && p.held_urls.iter().all(|u| {
            reqwest::Url::parse(u)
                .ok()
                .and_then(|u| u.host_str().map(|h| h.trim_end_matches('.').to_ascii_lowercase()))
                .is_some_and(|h| at_or_under(&h, domain))
        })
}

fn builtin_matches(b: Builtin, f: &Facts) -> bool {
    let from = f.from.as_str();
    let subject_has = |p: &str| f.subject.contains(&fold(p));
    match b {
        Builtin::TransferReceipts => {
            if !from_a_service(from) || RECEIPT_VETOES.iter().any(|v| subject_has(v)) {
                return false;
            }
            match f.notice() {
                NoticeKind::OwnTransfer => true,
                NoticeKind::ServiceMail => SERVICE_MAIL_SUBJECTS.iter().any(|p| subject_has(p)) && !has_share_link(f),
                _ => false,
            }
        }
        Builtin::AdDelivery => domain_is(from, "digi8.gr") && AD_PHRASES.iter().any(|p| subject_has(p)),
        Builtin::SocialBulk => domain_is(from, "pinterest.com") || (f.mail.list_unsubscribe && !from_a_service(from)),
        Builtin::AlertServices => domain_is(from, "hamogelo.gr") && subject_has("ALERT"),
    }
}

/// A link to files anywhere in the mail: in its text, or among the links the
/// parser saw and did not queue.
fn has_share_link(f: &Facts) -> bool {
    let body = f.mail.readable_body();
    RE_URL.find_iter(&body).any(|m| omni_core::locker::is_share_link(m.as_str()))
        || f.parsed.ignored_urls.iter().any(|u| omni_core::locker::is_share_link(u))
}

/// The sender part and the phrases of a rule a person made, against one mail's
/// sender (an address), folded subject and folded text.
fn sender_and_phrases<'b>(
    sender: &str,
    is_domain: bool,
    subject_phrase: Option<&str>,
    body_phrase: Option<&str>,
    from: &str,
    subject: &str,
    body: impl FnOnce() -> &'b str,
) -> bool {
    let sender_ok = if is_domain {
        domain_of(from).is_some_and(|d| at_or_under(d, sender.trim_start_matches('@')))
    } else {
        from == sender
    };
    if !sender_ok {
        return false;
    }
    let phrase = |p: Option<&str>| p.map(fold).filter(|p| !p.is_empty());
    if let Some(p) = phrase(subject_phrase) {
        if !subject.contains(&p) {
            return false;
        }
    }
    if let Some(p) = phrase(body_phrase) {
        if !body().contains(&p) {
            return false;
        }
    }
    true
}

// ---------------------------------------------------------------------------
// Rules a person makes
// ---------------------------------------------------------------------------

/// Why `phrase` cannot be used, or `None`. `phrase` is trimmed and not empty.
fn phrase_problem(phrase: &str) -> Option<String> {
    if phrase.chars().count() > MAX_PHRASE_CHARS {
        return Some(format!("Η φράση «{phrase}» είναι πολύ μεγάλη: έως {MAX_PHRASE_CHARS} χαρακτήρες."));
    }
    let folded = fold(phrase);
    let generic_words: Vec<String> = GENERIC_WORDS.iter().map(|w| fold(w)).collect();
    let too_short = folded.chars().count() < MIN_PHRASE_CHARS;
    let a_link = folded.contains("://") || folded.contains("WWW.") || RE_HOST.is_match(&folded);
    let specific = folded
        .split(|c: char| !c.is_alphanumeric())
        .any(|w| w.chars().filter(|c| c.is_alphabetic()).count() >= 3 && !generic_words.iter().any(|g| g == w));
    if too_short || a_link || !specific {
        return Some(format!(
            "Η φράση «{phrase}» είναι πολύ γενική (π.χ. «βίντεο» ή μια διεύθυνση site). Γράψτε περισσότερες λέξεις από το θέμα."
        ));
    }
    None
}

/// `rule` checked and normalised: the sender lowercase (a domain without
/// `@`), the phrases trimmed (an empty one is none), the name given or made
/// from the sender and the phrase. `domain_senders(d)` is how many different
/// addresses at or under the domain `d` have sent mail: a whole-domain rule
/// on a domain two or more people send from needs a phrase (an unknown mail
/// provider is such a domain); `None` (it could not be counted) needs a
/// phrase too. The error is for a person, in Greek.
pub fn validate(
    rule: &NewMailIgnoreRule,
    roster: &[Journalist],
    domain_senders: &dyn Fn(&str) -> Option<usize>,
) -> Result<NewMailIgnoreRule, String> {
    let raw = address(&rule.sender);
    let sender = if rule.sender_is_domain {
        let d = raw.rsplit_once('@').map(|(_, d)| d.to_string()).unwrap_or(raw.clone());
        if !RE_DOMAIN.is_match(&d) {
            return Err(E_SENDER.into());
        }
        let labels: Vec<&str> = d.split('.').collect();
        let own = parser::own_mail_domains(roster);
        let shared = |x: &str| at_or_under(&d, x) || at_or_under(x, &d);
        let public_suffix = labels.len() <= omni_core::psl::suffix_labels(&labels);
        if public_suffix
            || parser::is_public_mail_domain(&d)
            || own.iter().any(|o| shared(o))
            || SERVICE_DOMAINS.iter().any(|s| shared(s))
        {
            return Err(format!(
                "Δεν γίνεται κανόνας για όλο τον τομέα {d}: από εκεί στέλνουν και άνθρωποι που μας στέλνουν βίντεο. Δώστε ολόκληρη τη διεύθυνση."
            ));
        }
        d
    } else {
        if !RE_ADDRESS.is_match(&raw) {
            return Err(E_SENDER.into());
        }
        raw
    };
    let clean = |p: &Option<String>| p.as_deref().map(str::trim).filter(|p| !p.is_empty()).map(String::from);
    let subject_phrase = clean(&rule.subject_phrase);
    let body_phrase = clean(&rule.body_phrase);
    if rule.sender_is_domain && subject_phrase.is_none() && body_phrase.is_none() {
        match domain_senders(&sender) {
            None => {
                return Err(format!(
                    "Δεν ήταν δυνατό να μετρηθούν οι αποστολείς του τομέα {sender}· για όλο τον τομέα δώστε και μια φράση του θέματος ή του κειμένου, ή δώστε ολόκληρη τη διεύθυνση."
                ));
            }
            Some(senders) if senders >= 2 => {
                return Err(format!(
                    "Από τον τομέα {sender} ήρθαν email από {senders} διαφορετικές διευθύνσεις. Για όλο τον τομέα δώστε και μια φράση του θέματος ή του κειμένου, ή δώστε ολόκληρη τη διεύθυνση."
                ));
            }
            Some(_) => {}
        }
    }
    if !rule.sender_is_domain && subject_phrase.is_none() && body_phrase.is_none() && from_a_service(&sender) {
        return Err(E_SERVICE.into());
    }
    for p in subject_phrase.iter().chain(body_phrase.iter()) {
        if let Some(why) = phrase_problem(p) {
            return Err(why);
        }
    }
    let name = rule.name.trim();
    let name = if name.is_empty() {
        let made = match subject_phrase.as_deref().or(body_phrase.as_deref()) {
            Some(p) => format!("{sender} · {p}"),
            None => sender.clone(),
        };
        made.chars().take(MAX_NAME_CHARS).collect::<String>().trim().to_string()
    } else if name.chars().count() > MAX_NAME_CHARS {
        return Err(format!("Το όνομα του κανόνα είναι πολύ μεγάλο: έως {MAX_NAME_CHARS} χαρακτήρες."));
    } else {
        name.to_string()
    };
    Ok(NewMailIgnoreRule { name, sender, sender_is_domain: rule.sender_is_domain, subject_phrase, body_phrase })
}

/// A short phrase of `subject` the dialog proposes: the longest run (by
/// characters) of two or more words without digits, `@`, `.`, `_` or `/`,
/// after any `RE:`/`FW:` prefixes, cut to 60 characters. Empty when nothing
/// would pass [`validate`].
pub fn propose_subject_phrase(subject: &str) -> String {
    let mut s = subject.trim();
    'strip: loop {
        for p in SUBJECT_PREFIXES {
            let n = p.chars().count();
            let head: String = s.chars().take(n).collect();
            if head.to_uppercase() == *p || fold(&head) == fold(p) {
                s = s[head.len()..].trim_start();
                continue 'strip;
            }
        }
        break;
    }
    let usable = |token: &str| {
        let core = token.trim_matches(|c: char| !c.is_alphanumeric());
        !core.is_empty() && !core.chars().any(|c| c.is_ascii_digit() || matches!(c, '@' | '.' | '_' | '/'))
    };
    let tokens: Vec<&str> = s.split_whitespace().collect();
    let mut best = String::new();
    let mut i = 0;
    while i < tokens.len() {
        if !usable(tokens[i]) {
            i += 1;
            continue;
        }
        let start = i;
        while i < tokens.len() && usable(tokens[i]) {
            i += 1;
        }
        if i - start < 2 {
            continue;
        }
        let run = tokens[start..i].join(" ");
        let run = run.trim_matches(|c: char| !c.is_alphanumeric()).to_string();
        if run.chars().count() > best.chars().count() {
            best = run;
        }
    }
    if best.chars().count() > PROPOSED_CHARS {
        let cut: String = best.chars().take(PROPOSED_CHARS).collect();
        best = match cut.rfind(' ') {
            Some(at) => cut[..at].to_string(),
            None => cut,
        };
        best = best.trim_matches(|c: char| !c.is_alphanumeric()).to_string();
    }
    if best.is_empty() || phrase_problem(&best).is_some() {
        return String::new();
    }
    best
}

/// One past mail a rule would have matched.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct PreviewExample {
    pub key: String,
    pub subject: Option<String>,
    pub received_at: Option<DateTime<Utc>>,
}

/// How many stored mails a rule a person makes would have matched.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct Preview {
    pub matched: usize,
    /// Of those, the ones that made videos.
    pub with_jobs: usize,
    /// At most ten, newest first.
    pub examples: Vec<PreviewExample>,
}

/// The stored mails `rule` (validated) matches, by its sender and phrases
/// only: G2 and `List-Unsubscribe` are not known for stored mail, so this is
/// for rules a person makes; the built-ins show their real `match_count`.
pub fn preview(rule: &NewMailIgnoreRule, candidates: &[RuleCandidate]) -> Preview {
    let sender = address(&rule.sender);
    let mut matched: Vec<&RuleCandidate> = candidates
        .iter()
        .filter(|c| {
            let from = address(c.from_address.as_deref().unwrap_or(""));
            let body = std::cell::OnceCell::new();
            sender_and_phrases(
                &sender,
                rule.sender_is_domain,
                rule.subject_phrase.as_deref(),
                rule.body_phrase.as_deref(),
                &from,
                &fold(c.subject.as_deref().unwrap_or("")),
                || body.get_or_init(|| fold(c.body_text.as_deref().unwrap_or(""))).as_str(),
            )
        })
        .collect();
    matched.sort_by_key(|c| std::cmp::Reverse(c.received_at));
    Preview {
        matched: matched.len(),
        with_jobs: matched.iter().filter(|c| c.has_jobs).count(),
        examples: matched
            .iter()
            .take(10)
            .map(|c| PreviewExample { key: c.key.clone(), subject: c.subject.clone(), received_at: c.received_at })
            .collect(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mail::AttachmentMeta;
    use crate::parser::ParserConfig;

    fn journalist(surname: &str, emails: &[&str]) -> Journalist {
        Journalist {
            id: 0,
            surname: surname.into(),
            full_name: surname.into(),
            emails: emails.iter().map(|e| e.to_string()).collect(),
            default_priority: 0,
            aliases: Vec::new(),
            groups: Vec::new(),
            created_at: None,
        }
    }

    /// Invented staff at example.gr; the desk's own address on MCR.
    fn roster() -> Vec<Journalist> {
        vec![journalist("PAPADAKI", &["a.papadaki@example.gr"]), journalist("MCR", &["desk@example.gr"])]
    }

    fn rule(id: i64, builtin: Option<&str>) -> MailIgnoreRule {
        MailIgnoreRule {
            id,
            builtin: builtin.map(String::from),
            name: builtin.unwrap_or("user rule").into(),
            sender: None,
            sender_is_domain: false,
            subject_phrase: None,
            body_phrase: None,
            enabled: true,
            created_at: None,
            created_by: "system".into(),
            updated_at: None,
            match_count: 0,
            last_matched_at: None,
        }
    }

    fn builtins() -> Vec<MailIgnoreRule> {
        Builtin::ALL.iter().enumerate().map(|(i, b)| rule(i as i64 + 1, Some(b.code()))).collect()
    }

    fn user_rule(id: i64, sender: &str, domain: bool, subject: Option<&str>) -> MailIgnoreRule {
        MailIgnoreRule {
            sender: Some(sender.into()),
            sender_is_domain: domain,
            subject_phrase: subject.map(String::from),
            ..rule(id, None)
        }
    }

    fn mail(from: &str, subject: &str, body: &str) -> InboundMail {
        InboundMail { from_address: from.into(), subject: subject.into(), body_text: body.into(), ..Default::default() }
    }

    fn bulk(from: &str, subject: &str, body: &str) -> InboundMail {
        InboundMail { list_unsubscribe: true, ..mail(from, subject, body) }
    }

    /// The code of the first rule `m` matches, among `rules`.
    fn hit(m: &InboundMail, rules: &[MailIgnoreRule]) -> Option<String> {
        let roster = roster();
        let parsed = parser::parse(m, &roster, &ParserConfig::default());
        first_match(m, &parsed, rules, &roster).map(|r| r.builtin.clone().unwrap_or_else(|| format!("user#{}", r.id)))
    }

    fn the_owners_mails() -> Vec<(InboundMail, Option<&'static str>)> {
        vec![
            (mail("adtracker@digi8.gr", "TV Ad sent to channel", "Spot delivered."), Some("ad_delivery")),
            (mail("adtracker@digi8.gr", "TV Ad Ingest Ok", "Ingest ok."), Some("ad_delivery")),
            (mail("noreply@wetransfer.com", "A transfer you sent is about to expire", "Your transfer expires tomorrow."), Some("transfer_receipts")),
            (
                mail(
                    "noreply@wetransfer.com",
                    "874984_KUZINA -ΚΑΛΟ ΜΕΣ 07122026.mp4 sent successfully to desk@news.example",
                    "Your files were sent successfully\nhttps://wetransfer.com/downloads/abc123/def456",
                ),
                Some("transfer_receipts"),
            ),
            (mail("missing@hamogelo.gr", "Απενεργοποίηση Missing Kid Alert | Α. Π. 9", "Η ειδοποίηση απενεργοποιήθηκε."), Some("alert_services")),
            (mail("recommendations@discover.pinterest.com", "Boards you might like", "New ideas for your boards."), Some("social_bulk")),
            (
                mail(
                    "noreply@mail.myairbridge.com",
                    "Your transfer was sent",
                    "Your transfer was sent to desk@news.example\nIt expires in 7 days\nhttps://mab.to/t/Ab12/eu1",
                ),
                Some("transfer_receipts"),
            ),
            (
                mail(
                    "noreply@transfernow.net",
                    "Petros Example has sent you files via TransferNow",
                    "Petros Example <p.example@studio.example> sent you 2 files\nhttps://www.transfernow.net/dl/20261209abc/xyz",
                ),
                None,
            ),
            (
                mail("studio.example@gmail.com", "Re: 643 ΠΛΑΝΑ", "Τα πλάνα εδώ:\nhttps://wetransfer.com/downloads/abc643/def"),
                None,
            ),
        ]
    }

    /// Spec test 1: The owner's screenshot mails (2026-12-09). Negative control: each
    /// built-in switched off, its mails no longer match it.
    #[test]
    fn the_owners_screenshot_mails() {
        let rules = builtins();
        for (m, want) in the_owners_mails() {
            assert_eq!(hit(&m, &rules).as_deref(), want, "{}", m.subject);
        }
        for b in Builtin::ALL {
            let mut off = builtins();
            off.iter_mut().find(|r| r.builtin.as_deref() == Some(b.code())).unwrap().enabled = false;
            for (m, want) in the_owners_mails() {
                if want == Some(b.code()) {
                    assert_eq!(hit(&m, &off), None, "{} still matches with {} off", m.subject, b.code());
                }
            }
        }
    }

    fn deliveries() -> Vec<InboundMail> {
        vec![
            mail(
                "noreply@transfernow.net",
                "Ο Πέτρος Παράδειγμα σας έστειλε αρχεία μέσω της TransferNow",
                "Πέτρος Παράδειγμα <p.example@studio.example> σας έστειλε 2 αρχεία\nhttps://www.transfernow.net/dl/2026x/abc",
            ),
            mail("noreply@wetransfer.com", "x@studio.example sent you KATASTROFI via WeTransfer", "x@studio.example sent you 1 item"),
            mail("noreply@swisstransfer.com", "You have received 3 files", "3 files\nFrom p.example@studio.example\nDownload files"),
            mail("noreply@mail.myairbridge.com", "☁ ΠΛΗΜΜΥΡΑ", "Sender: p.example@studio.example\nDownload: https://mab.to/t/AbC123/eu1"),
        ]
    }

    /// Spec test 2: No rule ever matches a transfer service delivering files to us (G3),
    /// a person's rule on that very sender included. Negative control: without
    /// G3 the user rule matches the TransferNow delivery.
    #[test]
    fn a_transfer_delivery_is_never_ignored() {
        let mut rules = builtins();
        rules.push(user_rule(10, "noreply@transfernow.net", false, Some("via TransferNow")));
        rules.push(user_rule(11, "noreply@transfernow.net", false, Some("μέσω της TransferNow")));
        for m in deliveries() {
            assert_eq!(hit(&m, &rules), None, "{}", m.subject);
        }
        // A bulk header does not change that (all TransferNow mail carries one).
        for mut m in deliveries() {
            m.list_unsubscribe = true;
            assert_eq!(hit(&m, &rules), None, "{}", m.subject);
        }
        // The same rule does match the service's own receipt: G3 alone kept the deliveries.
        let receipt = mail("noreply@transfernow.net", "Your file \"x.mp4\" was sent via TransferNow", "Sent successfully.");
        assert_eq!(hit(&receipt, &rules[4..]).as_deref(), Some("user#10"));
    }

    /// Spec test 3: WeTransfer's «The transfer you received expired» is about a transfer
    /// sent to us. Negative control: without the vetoes (a) matches.
    #[test]
    fn a_received_transfer_that_expired_is_not_a_receipt() {
        let m = mail(
            "noreply@wetransfer.com",
            "The transfer you received expired, but you can still recover it!",
            "The transfer expired. Recover it here.",
        );
        assert_eq!(hit(&m, &builtins()), None);
    }

    /// Spec test 4: G1: a roster address and an own-domain address are never ignored by a
    /// built-in, nor a staff forward of an alert. A person's rule naming the
    /// exact roster address matches; a whole-domain rule on the own domain is
    /// refused, and inserted directly it does not match. Negative control: skip
    /// G1 and (c) matches the first.
    #[test]
    fn the_roster_is_protected() {
        let rules = builtins();
        let staff = bulk("a.papadaki@example.gr", "Newsletter της σύνταξης", "Το εβδομαδιαίο ενημερωτικό.");
        let colleague = bulk("k.nikolaou@example.gr", "Newsletter της σύνταξης", "Το εβδομαδιαίο ενημερωτικό.");
        let forward = mail(
            "a.papadaki@example.gr",
            "FW: Ενεργοποίηση Missing Kid Alert",
            "-------- Forwarded message --------\nFrom: missing@hamogelo.gr\nΕνεργοποίηση Missing Kid Alert",
        );
        for m in [&staff, &colleague, &forward] {
            assert_eq!(hit(m, &rules), None, "{}", m.from_address);
        }
        assert!(is_protected("A.Papadaki@Example.gr", &roster()));
        assert!(is_protected("someone@mail.example.gr", &roster()));
        assert!(!is_protected("news@letter.example", &roster()));
        // An empty roster protects nobody.
        assert!(!is_protected("a.papadaki@example.gr", &[]));

        let exact = user_rule(10, "a.papadaki@example.gr", false, None);
        assert_eq!(hit(&staff, &[exact]).as_deref(), Some("user#10"));
        let new = NewMailIgnoreRule { sender: "example.gr".into(), sender_is_domain: true, ..Default::default() };
        assert!(validate(&new, &roster(), &|_| Some(0)).is_err());
        let domain = user_rule(11, "example.gr", true, None);
        assert_eq!(hit(&staff, std::slice::from_ref(&domain)), None);
        assert_eq!(hit(&colleague, &[domain]), None);
        // An address rule on someone else's address at the own domain does not match the staff member.
        assert_eq!(hit(&staff, &[user_rule(12, "k.nikolaou@example.gr", false, None)]), None);
    }

    /// Spec test 5: G2: a newsletter from outside with a video link is not ignored; the
    /// same without the link is. Negative control: without G2 the first is ignored.
    #[test]
    fn the_valve_keeps_a_newsletter_with_a_video() {
        let rules = builtins();
        let with_video = bulk("news@letter.example", "Τα νέα της εβδομάδας", "Δείτε: https://www.youtube.com/watch?v=abc123DEF45");
        assert_eq!(hit(&with_video, &rules), None);
        let without = bulk("news@letter.example", "Τα νέα της εβδομάδας", "Καλή εβδομάδα σε όλους.");
        assert_eq!(hit(&without, &rules).as_deref(), Some("social_bulk"));
        // An attached video is a job too.
        let mut attached = without.clone();
        attached.id = "m1".into();
        attached.internet_message_id = "<m1@letter.example>".into();
        attached.attachments = vec![AttachmentMeta { id: "a1".into(), name: "clip.mp4".into(), content_type: "video/mp4".into(), size: 10 }];
        assert_eq!(hit(&attached, &rules), None);
        // A story link to a site the parser does not know is held for MCR (P15.2), not ignored.
        let held = bulk(
            "news@letter.example",
            "Τα νέα της εβδομάδας",
            "Η πλημμύρα στο χωριό: https://www.topiko-portal.example/eidiseis/2026/12/plimmyra-sto-xorio-video",
        );
        let parsed = parser::parse(&held, &roster(), &ParserConfig::default());
        assert!(parsed.has_warning(warnings::OUTSIDER_UNKNOWN_SITES) && parsed.jobs().next().is_none(), "{:?}", parsed.warnings);
        assert_eq!(hit(&held, &rules), None);
    }

    /// G2's exception: links held for MCR that are all on the service domain
    /// the built-in names do not keep the mail; one held link elsewhere does.
    /// Negative control: without the all-on-the-service check the second is ignored.
    #[test]
    fn a_held_link_off_the_service_keeps_a_pinterest_mail() {
        let rules = builtins();
        let pin = bulk("recommendations@explore.pinterest.com", "Ideas for your board", "https://www.pinterest.com/pin/123456789/");
        let parsed = parser::parse(&pin, &roster(), &ParserConfig::default());
        assert_eq!(parsed.held_urls, ["https://www.pinterest.com/pin/123456789/"], "{:?}", parsed.warnings);
        assert_eq!(hit(&pin, &rules).as_deref(), Some("social_bulk"));
        let elsewhere = bulk(
            "recommendations@explore.pinterest.com",
            "Ideas for your board",
            "https://www.pinterest.com/pin/123456789/\nhttps://www.topiko-portal.example/eidiseis/2026/12/plimmyra-sto-xorio-video",
        );
        let parsed = parser::parse(&elsewhere, &roster(), &ParserConfig::default());
        assert_eq!(parsed.held_urls.len(), 2, "{:?}", parsed.held_urls);
        assert_eq!(hit(&elsewhere, &rules), None);
    }

    /// A transfer service's own mail is ignored only for a storage alert;
    /// «X added 3 files to Clips» is files for us. Negative control: without
    /// the subject list the Dropbox-style mail without a link is ignored.
    #[test]
    fn only_a_storage_alert_of_a_service_is_ignored() {
        let rules = builtins();
        let full = mail("no-reply@dropbox.com", "Your Dropbox is full", "Upgrade to get more space.");
        assert_eq!(hit(&full, &rules).as_deref(), Some("transfer_receipts"));
        // The corpus's six Dropbox storage subjects, the mailbox name invented.
        for subject in [
            "Storage alert: desk, your Dropbox account is out of space",
            "desk, you\u{2019}re out of storage space\u{2014}see what\u{2019}s next",
            "desk, you've hit your storage limit.",
            "desk, you are over your storage limit",
            "desk, your Dropbox account is out of space.",
            "desk, your Dropbox account is still full\u{2014}here's what to do.",
        ] {
            let alert = mail("no-reply@dropbox.com", subject, "Upgrade to get more space.");
            assert_eq!(hit(&alert, &rules).as_deref(), Some("transfer_receipts"), "{subject}");
        }
        for (subject, body) in [
            ("Petros Example added 3 files to Clips", "See what changed in the folder Clips."),
            ("Ο Petros Example πρόσθεσε 3 αρχεία στο Clips", "Δείτε τι άλλαξε."),
            ("Changes in the folder Clips", "3 new files."),
            // A folder named like a storage alert: the veto decides.
            ("Petros Example added 3 files to Storage", "See what changed."),
            ("Ο Petros Example πρόσθεσε 3 αρχεία στο Storage", "Δείτε τι άλλαξε."),
        ] {
            assert_eq!(hit(&mail("no-reply@dropbox.com", subject, body), &rules), None, "{subject}");
        }
    }

    /// Spec test 6: Bulk needs the header and a sender from outside, and never a transfer service.
    #[test]
    fn bulk_needs_the_header_and_an_outsider() {
        let rules = builtins();
        assert_eq!(hit(&mail("news@letter.example", "Τα νέα της εβδομάδας", "Καλή εβδομάδα."), &rules), None);
        let delivery = bulk(
            "noreply@transfernow.net",
            "Petros Example has sent you files via TransferNow",
            "Petros Example <p.example@studio.example> sent you 2 files\nhttps://www.transfernow.net/dl/20261209abc/xyz",
        );
        assert_eq!(hit(&delivery, &rules), None);
    }

    /// Spec test 7: Mail from the same senders that is not a notice stays.
    #[test]
    fn near_misses_stay() {
        let rules = builtins();
        let mut decision = mail("info@digi8.gr", "ΑΠΟΦΑΣΗ ΕΣΡ για τη μετάδοση", "Σας στέλνουμε την απόφαση.");
        decision.id = "m7".into();
        decision.internet_message_id = "<m7@digi8.gr>".into();
        decision.attachments = vec![AttachmentMeta { id: "a1".into(), name: "apofasi.pdf".into(), content_type: "application/pdf".into(), size: 10 }];
        assert_eq!(hit(&decision, &rules), None);
        let press = mail("press@hamogelo.gr", "ΑΙΣΙΟ ΤΕΛΟΣ ΣΤΗΝ ΠΕΡΙΠΕΤΕΙΑ ΤΟΥ ΑΝΗΛΙΚΟΥ", "Δελτίο τύπου.");
        assert_eq!(hit(&press, &rules), None);
    }

    /// Spec test 8: A rule never matches on a generic word or a link host alone.
    #[test]
    fn validate_refuses_generic_rules() {
        let r = roster();
        let with_phrase = |p: &str| NewMailIgnoreRule {
            sender: "news@letter.example".into(),
            subject_phrase: Some(p.into()),
            ..Default::default()
        };
        for p in ["video", "ΒΙΝΤΕΟ", "Βίντεο", "mp4", "youtube.com", "https://a.example/x", "www.site.gr", "abc", "Re: βίντεο", "ΠΛΑΝΑ ΒΙΝΤΕΟ"] {
            let e = validate(&with_phrase(p), &r, &|_| Some(0)).unwrap_err();
            assert!(e.contains("πολύ γενική"), "{p}: {e}");
        }
        // The body phrase too.
        let body = NewMailIgnoreRule { sender: "news@letter.example".into(), body_phrase: Some("video".into()), ..Default::default() };
        assert!(validate(&body, &r, &|_| Some(0)).is_err());
        let ok = validate(&with_phrase("  TV Ad Ingest Ok "), &r, &|_| Some(0)).unwrap();
        assert_eq!(ok.subject_phrase.as_deref(), Some("TV Ad Ingest Ok"));
        assert_eq!(ok.name, "news@letter.example · TV Ad Ingest Ok");

        let no_sender = NewMailIgnoreRule { subject_phrase: Some("TV Ad Ingest Ok".into()), ..Default::default() };
        assert!(validate(&no_sender, &r, &|_| Some(0)).unwrap_err().contains("χρειάζεται αποστολέα"));
        assert!(validate(&NewMailIgnoreRule { sender: "not an address".into(), ..Default::default() }, &r, &|_| Some(0)).is_err());
        for d in ["gmail.com", "example.gr", "wetransfer.com", "mail.example.gr", "com.gr"] {
            let whole = NewMailIgnoreRule { sender: d.into(), sender_is_domain: true, ..Default::default() };
            let e = validate(&whole, &r, &|_| Some(0)).unwrap_err();
            assert!(e.contains("όλο τον τομέα"), "{d}: {e}");
        }
        // The domain of a mail's address is taken when the whole domain is asked for.
        let whole = NewMailIgnoreRule { sender: "News@Letter.Example".into(), sender_is_domain: true, ..Default::default() };
        assert_eq!(validate(&whole, &r, &|_| Some(0)).unwrap().sender, "letter.example");
        // A Greek mail provider is public; a domain two people have sent from needs a phrase.
        for d in ["hol.gr", "cosmotemail.gr", "gmx.de", "mail.ru"] {
            let whole = NewMailIgnoreRule { sender: d.into(), sender_is_domain: true, ..Default::default() };
            assert!(validate(&whole, &r, &|_| Some(0)).unwrap_err().contains("όλο τον τομέα"), "{d}");
        }
        let two = |d: &str| Some(if d == "letter.example" { 2 } else { 0 });
        let e = validate(&whole, &r, &two).unwrap_err();
        assert!(e.contains("2 διαφορετικές διευθύνσεις") && e.contains("φράση"), "{e}");
        assert!(validate(&whole, &r, &|_| Some(1)).is_ok(), "one sender is one sender");
        // The count failed: a phrase is still needed, and the message shows no number.
        let e = validate(&whole, &r, &|_| None).unwrap_err();
        assert!(e.starts_with("Δεν ήταν δυνατό να μετρηθούν οι αποστολείς του τομέα letter.example") && e.contains("φράση"), "{e}");
        assert!(!e.contains("διαφορετικές διευθύνσεις") && !e.chars().any(|c| c.is_ascii_digit()), "{e}");
        let phrased_unknown = NewMailIgnoreRule { subject_phrase: Some("Εβδομαδιαίο δελτίο".into()), ..whole.clone() };
        assert!(validate(&phrased_unknown, &r, &|_| None).is_ok());
        let phrased = NewMailIgnoreRule { subject_phrase: Some("Εβδομαδιαίο δελτίο".into()), ..whole.clone() };
        assert!(validate(&phrased, &r, &two).is_ok(), "with a phrase it is specific enough");
        let one_address = NewMailIgnoreRule { sender: "news@letter.example".into(), ..Default::default() };
        assert!(validate(&one_address, &r, &two).is_ok(), "an exact address needs no phrase");
        let service = NewMailIgnoreRule { sender: "noreply@wetransfer.com".into(), ..Default::default() };
        assert!(validate(&service, &r, &|_| Some(0)).unwrap_err().contains("υπηρεσία μεταφοράς"));
        let service_phrase = NewMailIgnoreRule { subject_phrase: Some("sent successfully to".into()), ..service };
        assert!(validate(&service_phrase, &r, &|_| Some(0)).is_ok());
        let long_name = NewMailIgnoreRule { name: "x".repeat(81), ..with_phrase("TV Ad Ingest Ok") };
        assert!(validate(&long_name, &r, &|_| Some(0)).is_err());
        assert!(validate(&with_phrase(&"λέξη ".repeat(30)), &r, &|_| Some(0)).is_err(), "a phrase over 120 characters");
    }

    /// Spec test 9: Phrases are compared folded: accents, case and Greek letters that look Latin.
    #[test]
    fn phrases_fold() {
        let r = user_rule(10, "news@letter.example", false, Some("αγνόηση"));
        assert_eq!(hit(&mail("news@letter.example", "ΑΓΝΟΗΣΗ ΤΟΥ ΘΕΜΑΤΟΣ", ""), &[r]).as_deref(), Some("user#10"));
        let greek_t = user_rule(11, "news@letter.example", false, Some("\u{03a4}ransfer report"));
        assert_eq!(hit(&mail("News@Letter.Example", "Weekly transfer REPORT", ""), &[greek_t]).as_deref(), Some("user#11"));
        let body = MailIgnoreRule { body_phrase: Some("εβδομαδιαίο δελτίο".into()), ..user_rule(12, "letter.example", true, None) };
        assert_eq!(hit(&mail("a@news.letter.example", "x", "Το ΕΒΔΟΜΑΔΙΑΙΟ   δελτίο."), std::slice::from_ref(&body)).as_deref(), Some("user#12"));
        assert_eq!(hit(&mail("a@news.letter.example", "x", "Άλλο κείμενο."), std::slice::from_ref(&body)), None);
        assert_eq!(hit(&mail("a@otherletter.example", "x", "Το εβδομαδιαίο δελτίο."), &[body]), None);
    }

    /// Spec test 10: The phrase the dialog proposes.
    #[test]
    fn propose_subject_phrase_pins() {
        assert_eq!(propose_subject_phrase("874984_KUZINA -ΚΑΛΟ ΜΕΣ 07122026.mp4 sent successfully to desk@news.example"), "sent successfully to");
        assert_eq!(propose_subject_phrase("TV Ad Ingest Ok"), "TV Ad Ingest Ok");
        assert_eq!(propose_subject_phrase("RE: FW: Εβδομαδιαίο δελτίο τύπου, 9/12"), "Εβδομαδιαίο δελτίο τύπου");
        assert_eq!(propose_subject_phrase("Βίντεο"), "");
        assert_eq!(propose_subject_phrase("ΑΠ: Βίντεο πλάνα"), "");
        assert_eq!(propose_subject_phrase("12345 a.b@c.example"), "");
        let long = propose_subject_phrase(&"μακριά λέξη ".repeat(20));
        assert!(!long.is_empty() && long.chars().count() <= 60, "{long}");
    }

    /// The preview counts stored mails by sender and phrase, newest first.
    #[test]
    fn the_preview_counts_stored_mail() {
        let at = |d: i64| Some(chrono::Utc::now() - chrono::Duration::days(d));
        let c = |key: &str, from: &str, subject: &str, days: i64, has_jobs: bool| RuleCandidate {
            key: key.into(),
            from_address: Some(from.into()),
            subject: Some(subject.into()),
            body_text: Some("κείμενο".into()),
            received_at: at(days),
            outcome: if has_jobs { "JOBS".into() } else { "NO_LINKS".into() },
            has_jobs,
        };
        let all = vec![
            c("<1@x>", "adtracker@digi8.gr", "TV Ad Ingest Ok", 3, false),
            c("<2@x>", "adtracker@digi8.gr", "TV AD INGEST OK", 1, true),
            c("<3@x>", "adtracker@digi8.gr", "ΑΠΟΦΑΣΗ", 1, false),
            c("<4@x>", "other@digi8.gr", "TV Ad Ingest Ok", 1, false),
        ];
        let rule = NewMailIgnoreRule { sender: "adtracker@digi8.gr".into(), subject_phrase: Some("TV Ad Ingest Ok".into()), ..Default::default() };
        let p = preview(&rule, &all);
        assert_eq!((p.matched, p.with_jobs), (2, 1));
        assert_eq!(p.examples.iter().map(|e| e.key.as_str()).collect::<Vec<_>>(), ["<2@x>", "<1@x>"]);
        let domain = NewMailIgnoreRule { sender: "digi8.gr".into(), sender_is_domain: true, ..Default::default() };
        assert_eq!(preview(&domain, &all).matched, 4);
    }
}
