//! The desk's advice to dismiss mail that is no video request, and the ignore
//! rules suggested after MCR dismissed the same kind of mail (P22.1). The
//! rules live in `omni_email::novideo`; here are the routes and what the list
//! and the dismissals read for them.

use axum::extract::State;
use axum::http::StatusCode;
use axum::Json;
use chrono::{Duration, Utc};
use serde::Deserialize;
use serde_json::{json, Value};

use omni_core::models::{InboxJobRow, InboxMailRow};
use omni_core::repository::{ArchiveOutcome, DismissTools, MailAdvice, MailArchive, Repository};
use omni_email::inbox::{self, AdviceContext};
use omni_email::novideo::{self, SuggestFacts, Suggestion};
use omni_email::parser::ParserConfig;

use crate::auth::{internal_error, ApiError, Principal, RequireMcr};
use crate::routes::{after_removal, audit_action};
use crate::state::AppState;

type JsonResult = Result<Json<Value>, ApiError>;

/// The most mails one «dismiss the recommended» request may name.
const MAX_BATCH: usize = 200;

/// The roster, the senders dismissed before and the dismissals of mail
/// received in the last `window_days` days, as they are now.
pub(crate) fn advice_context(repo: &Repository, window_days: i64) -> anyhow::Result<AdviceContext> {
    let since = Utc::now() - Duration::days(window_days);
    let mut ctx = AdviceContext { roster: repo.list_journalists()?, senders: repo.dismissed_senders()?, ..Default::default() };
    // Newest first: the newest of a mail stays.
    for d in repo.mail_dismissals_since(since)? {
        ctx.dismissals.entry(d.key.clone()).or_insert(d);
    }
    Ok(ctx)
}

/// Run `dismiss` with the tools a dismissal needs: the advice there is worked
/// out again on the rows of the dismissal's own transaction, never the list's.
fn with_tools<T>(repo: &Repository, parser: &ParserConfig, dismiss: impl FnOnce(&DismissTools) -> anyhow::Result<T>) -> anyhow::Result<T> {
    // Only the roster and the senders matter to the advice of a listed mail.
    let ctx = advice_context(repo, 0)?;
    let advice = |mail: InboxMailRow, jobs: Vec<InboxJobRow>| {
        inbox::advice_of(mail, jobs, parser, &ctx).map(|a| MailAdvice { code: a.code.as_str().into(), sure: a.sure })
    };
    dismiss(&DismissTools {
        phrase: omni_email::ignore_rules::propose_subject_phrase,
        referenced: inbox::referenced_job_ids,
        advice: &advice,
    })
}

/// «Απόρριψη» of one mail, with its record.
pub(crate) async fn dismiss(state: &AppState, key: &str, principal: &Principal, advised: bool) -> anyhow::Result<ArchiveOutcome> {
    let parser = state.config.read().await.parser.clone();
    with_tools(&state.repo, &parser, |tools| state.repo.dismiss_mail(key, &principal.audit_label(), advised, tools))
}

/// Read what the suggestions need and hand it to `pick`.
fn with_suggest_facts<T>(repo: &Repository, pick: impl FnOnce(&SuggestFacts) -> T) -> anyhow::Result<T> {
    let now = Utc::now();
    let dismissals = repo.mail_dismissals_since(now - Duration::days(novideo::SUGGESTION_DAYS))?;
    let mut senders: Vec<String> = dismissals.iter().filter_map(|d| d.sender.clone()).collect();
    senders.sort_unstable();
    senders.dedup();
    let mails = repo.mails_of_senders(&senders)?;
    let rules = repo.list_mail_ignore_rules()?;
    let declines = repo.mail_suggestion_declines(now - Duration::days(novideo::DECLINE_DAYS))?;
    let roster = repo.list_journalists()?;
    Ok(pick(&SuggestFacts { dismissals: &dismissals, mails: &mails, rules: &rules, declines: &declines, roster: &roster, now }))
}

/// The suggestion there is now for the sender of one of `keys` (the first that
/// has one). The dismissal is done already: a failure here is only logged.
pub(crate) fn suggestion_after(state: &AppState, keys: &[String]) -> Option<Suggestion> {
    let found = with_suggest_facts(&state.repo, |f| {
        let senders: Vec<&str> =
            keys.iter().filter_map(|k| f.dismissals.iter().find(|d| d.key == *k)?.sender.as_deref()).collect();
        novideo::suggest_for(f, &senders)
    });
    found.unwrap_or_else(|e| {
        tracing::warn!("The rule suggestions could not be read after a dismissal: {e:#}");
        None
    })
}

/// What an archive leaves to do for each video it removed: its tool stops
/// now, and the workspace of a job no worker holds goes.
pub(crate) async fn after_archive(state: &AppState, principal: &Principal, report: &MailArchive) {
    for j in &report.removed {
        after_removal(state, principal, j.id, j.was, "Removed with its email").await;
    }
}

#[derive(Deserialize)]
pub struct DismissAdvisedPayload {
    keys: Vec<String>,
}

/// Dismiss every mail of `keys` the desk is still sure about. The page's
/// advice may be seconds old: each mail is judged again in the transaction
/// that archives it, and one that is not sure any more is `skipped`.
/// «Αναίρεση» is the batch restore (`/api/mails/unarchive-batch`).
pub async fn api_mail_dismiss_advised(
    RequireMcr(principal): RequireMcr,
    State(state): State<AppState>,
    Json(payload): Json<DismissAdvisedPayload>,
) -> JsonResult {
    if payload.keys.len() > MAX_BATCH {
        return Err(ApiError::new(
            StatusCode::BAD_REQUEST,
            "TOO_MANY",
            format!("Έως {MAX_BATCH} email τη φορά."),
        ));
    }
    let keys: Vec<String> = payload.keys.iter().map(|k| k.trim().to_string()).collect();
    let parser = state.config.read().await.parser.clone();
    let batch = with_tools(&state.repo, &parser, |tools| {
        state.repo.dismiss_advised_mails(&keys, &principal.audit_label(), tools)
    })
    .map_err(internal_error("Could not dismiss the mail."))?;
    state.inbox.invalidate();
    for (_, report) in &batch.done {
        after_archive(&state, &principal, report).await;
    }
    let done: Vec<String> = batch.done.into_iter().map(|(key, _)| key).collect();
    if !done.is_empty() {
        audit_action(&state, &principal, &format!("Recommended dismissals: {} emails archived", done.len()));
    }
    let suggestion = suggestion_after(&state, &done);
    Ok(Json(json!({ "status": "ok", "done": done, "skipped": batch.skipped, "suggestion": suggestion })))
}

/// The ignore rules worth offering now. One is accepted by making the rule
/// from its `last_key` (`/api/mails/ignore-rule`), never here.
pub async fn api_mail_suggestions(RequireMcr(_): RequireMcr, State(state): State<AppState>) -> JsonResult {
    let suggestions =
        with_suggest_facts(&state.repo, novideo::suggest).map_err(internal_error("Could not read the suggestions."))?;
    Ok(Json(json!({ "suggestions": suggestions })))
}

#[derive(Deserialize)]
pub struct DeclinePayload {
    sender: String,
    /// As the suggestion had it; none for the sender alone.
    #[serde(default)]
    phrase: Option<String>,
}

/// «Όχι» to a suggestion: it stays away for [`novideo::DECLINE_DAYS`] days.
pub async fn api_mail_suggestion_decline(
    RequireMcr(principal): RequireMcr,
    State(state): State<AppState>,
    Json(payload): Json<DeclinePayload>,
) -> JsonResult {
    let sender = payload.sender.trim();
    let phrase = payload.phrase.as_deref().unwrap_or("").trim();
    // The longest address there is (RFC 5321), and the longest phrase of a rule.
    if !sender.contains('@')
        || sender.chars().count() > 254
        || phrase.chars().count() > omni_email::ignore_rules::MAX_PHRASE_CHARS
    {
        return Err(ApiError::bad_request("Αυτή η πρόταση δεν υπάρχει."));
    }
    state
        .repo
        .decline_mail_suggestion(sender, phrase, &principal.audit_label())
        .map_err(internal_error("Could not save the answer."))?;
    Ok(Json(json!({ "status": "ok" })))
}
