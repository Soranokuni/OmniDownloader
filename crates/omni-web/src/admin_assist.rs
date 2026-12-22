//! The admin's «Ημερολόγιο βοηθού» card (P18.30): the mails where the
//! parser's rules were not enough, as counts and a table of the last 30
//! days, and a CSV of the last 90 for the developer. Admin only. Stable
//! codes, roster surnames, keywords and one bounded word: never a mail key,
//! a subject, an address, a prompt or a model answer.

use std::collections::BTreeMap;

use axum::extract::{Query, State};
use axum::http::header;
use axum::response::{IntoResponse, Response};
use axum::Json;
use chrono::{DateTime, Duration, Utc};
use serde::Deserialize;
use serde_json::{json, Value};

use omni_core::models::{AssistJournalRow, AssistUsage, ASSIST_CALLS, ASSIST_JOURNALIST_OUTCOMES, ASSIST_TRIGGERS};
use omni_core::repository::{ASSIST_JOURNAL_KEEP_DAYS, ASSIST_JOURNAL_MAX_ROWS};

use crate::auth::{internal_error, ApiError, RequireAdmin};
use crate::state::AppState;

type JsonResult = Result<Json<Value>, ApiError>;

/// The card shows this many days.
const VIEW_DAYS: i64 = 30;
const DEFAULT_LIMIT: i64 = 100;
const MAX_LIMIT: i64 = 200;
/// Words in the «ΓΙΑ X» count.
const TOP_WORDS: usize = 20;

#[derive(Debug, Default, Deserialize)]
pub struct JournalQuery {
    pub trigger: Option<String>,
    pub outcome: Option<String>,
    pub limit: Option<i64>,
}

/// A spreadsheet cell that cannot become a formula, quoted when it needs to be.
pub fn csv_cell(s: &str) -> String {
    let guarded = if s.starts_with(['=', '+', '-', '@', '\t', '\r']) { format!("'{s}") } else { s.to_string() };
    if guarded.contains([',', '"', '\r', '\n']) {
        format!("\"{}\"", guarded.replace('"', "\"\""))
    } else {
        guarded
    }
}

fn median(mut v: Vec<u64>) -> Option<u64> {
    if v.is_empty() {
        return None;
    }
    v.sort_unstable();
    let mid = v.len() / 2;
    Some(if v.len().is_multiple_of(2) { (v[mid - 1] + v[mid]) / 2 } else { v[mid] })
}

/// The counts over every row given, unfiltered.
fn counts(rows: &[AssistJournalRow]) -> Value {
    let mut by_trigger: BTreeMap<&str, u64> = BTreeMap::new();
    let mut by_call: BTreeMap<&str, u64> = BTreeMap::new();
    let mut by_journalist_outcome: BTreeMap<&str, u64> = BTreeMap::new();
    let mut by_word: BTreeMap<&str, u64> = BTreeMap::new();
    let mut renames: u64 = 0;
    for r in rows {
        for t in &r.entry.triggers {
            *by_trigger.entry(t).or_default() += 1;
        }
        *by_call.entry(&r.entry.call_outcome).or_default() += 1;
        if let Some(o) = r.entry.journalist_outcome.as_deref() {
            *by_journalist_outcome.entry(o).or_default() += 1;
        }
        if let Some(w) = r.entry.for_word.as_deref() {
            *by_word.entry(w).or_default() += 1;
        }
        renames += u64::from(r.mcr_renames);
    }
    let mut words: Vec<(&str, u64)> = by_word.into_iter().collect();
    words.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(b.0)));
    words.truncate(TOP_WORDS);
    json!({
        "by_trigger": by_trigger,
        "by_call": by_call,
        "by_journalist_outcome": by_journalist_outcome,
        "by_word": words.into_iter().map(|(word, n)| json!({ "word": word, "n": n })).collect::<Vec<_>>(),
        "renames": renames,
        "latency_ms_median": median(rows.iter().filter_map(|r| r.entry.latency_ms).collect()),
    })
}

/// USD per million tokens (P23.1): model id prefix, input, cache read, 1 h
/// cache write, output. An estimate for the admin, never a bill.
const PRICES: &[(&str, f64, f64, f64, f64)] = &[("claude-haiku-5-5", 0.10, 0.01, 0.20, 0.50)];

/// What `u` cost at `model`'s prices; `None` for a model without known prices.
fn cost_usd(model: &str, u: &AssistUsage) -> Option<f64> {
    let (_, input, read, write, output) = PRICES.iter().find(|(id, ..)| model.starts_with(id))?;
    let usd = (u.tokens_in as f64 * input
        + u.tokens_cached as f64 * read
        + u.tokens_cache_write as f64 * write
        + u.tokens_out as f64 * output)
        / 1_000_000.0;
    Some((usd * 10_000.0).round() / 10_000.0)
}

/// The assist's calls, tokens and estimated cost, today and in the last 30
/// local days (today included). The prices are those of the model in use now.
async fn usage(state: &AppState) -> anyhow::Result<Value> {
    let (model, limit) = {
        let cfg = state.config.read().await;
        (cfg.llm.model.clone(), cfg.llm.max_calls_per_day)
    };
    let today = chrono::Local::now().date_naive();
    let day = |d: chrono::NaiveDate| d.format("%Y-%m-%d").to_string();
    let span = |from: chrono::NaiveDate| -> anyhow::Result<Value> {
        let u = state.repo.assist_usage_between(&day(from), &day(today))?;
        let mut v = serde_json::to_value(u)?;
        v["cost_usd"] = json!(cost_usd(&model, &u));
        Ok(v)
    };
    Ok(json!({
        "today": span(today)?,
        "last_30_days": span(today - Duration::days(VIEW_DAYS - 1))?,
        "max_calls_per_day": limit,
    }))
}

/// `GET /api/admin/assist-journal?trigger=&outcome=&limit=`: the last 30
/// days' rows (filtered, newest first) and the counts over all of them.
pub async fn api_admin_assist_journal(
    RequireAdmin(_): RequireAdmin,
    State(state): State<AppState>,
    Query(q): Query<JournalQuery>,
) -> JsonResult {
    let trigger = q.trigger.filter(|t| !t.is_empty());
    let outcome = q.outcome.filter(|o| !o.is_empty());
    if trigger.as_deref().is_some_and(|t| !ASSIST_TRIGGERS.contains(&t)) {
        return Err(ApiError::bad_request("Unknown trigger."));
    }
    if outcome.as_deref().is_some_and(|o| !ASSIST_CALLS.contains(&o) && !ASSIST_JOURNALIST_OUTCOMES.contains(&o)) {
        return Err(ApiError::bad_request("Unknown outcome."));
    }
    let limit = q.limit.unwrap_or(DEFAULT_LIMIT).clamp(1, MAX_LIMIT) as usize;
    let all = state
        .repo
        .assist_journal(Utc::now() - Duration::days(VIEW_DAYS), ASSIST_JOURNAL_MAX_ROWS)
        .map_err(internal_error("Could not read the assist journal."))?;
    let rows: Vec<&AssistJournalRow> = all
        .iter()
        .filter(|r| trigger.as_deref().is_none_or(|t| r.entry.triggers.iter().any(|x| x == t)))
        .filter(|r| {
            outcome.as_deref().is_none_or(|o| r.entry.call_outcome == o || r.entry.journalist_outcome.as_deref() == Some(o))
        })
        .take(limit)
        .collect();
    let usage = usage(&state).await.map_err(internal_error("Could not read the assist's usage."))?;
    Ok(Json(json!({ "days": VIEW_DAYS, "rows": rows, "counts": counts(&all), "usage": usage })))
}

fn time(t: Option<DateTime<Utc>>) -> String {
    t.map(|t| t.to_rfc3339_opts(chrono::SecondsFormat::Secs, true)).unwrap_or_default()
}

/// The CSV of `rows`: a UTF-8 BOM, the header line, one line per row.
pub fn journal_csv(rows: &[AssistJournalRow]) -> String {
    let mut out = String::from("\u{feff}");
    out.push_str(
        "id,recorded_at,triggers,rules_how,rules_journalist,call_outcome,journalist_outcome,llm_journalist,\
         keywords_set,rejected,latency_ms,for_word,mcr_renames,mcr_keyword_from,mcr_keyword_to,mcr_at\r\n",
    );
    let opt = |s: &Option<String>| s.clone().unwrap_or_default();
    for r in rows {
        let e = &r.entry;
        let cells = [
            r.id.to_string(),
            time(r.recorded_at),
            e.triggers.join(";"),
            opt(&e.rules_how),
            opt(&e.rules_journalist),
            e.call_outcome.clone(),
            opt(&e.journalist_outcome),
            opt(&e.llm_journalist),
            e.keywords_set.to_string(),
            e.rejected.to_string(),
            e.latency_ms.map(|v| v.to_string()).unwrap_or_default(),
            opt(&e.for_word),
            r.mcr_renames.to_string(),
            opt(&r.mcr_keyword_from),
            opt(&r.mcr_keyword_to),
            time(r.mcr_at),
        ];
        out.push_str(&cells.iter().map(|c| csv_cell(c)).collect::<Vec<_>>().join(","));
        out.push_str("\r\n");
    }
    out
}

/// `GET /api/admin/assist-journal.csv`: every row of the last 90 days.
pub async fn api_admin_assist_journal_csv(
    RequireAdmin(admin): RequireAdmin,
    State(state): State<AppState>,
) -> Result<Response, ApiError> {
    let rows = state
        .repo
        .assist_journal(Utc::now() - Duration::days(ASSIST_JOURNAL_KEEP_DAYS), ASSIST_JOURNAL_MAX_ROWS)
        .map_err(internal_error("Could not read the assist journal."))?;
    let _ = state.repo.log_audit(
        "INFO",
        "ADMIN",
        &format!("Assist journal exported by {} ({} rows)", admin.email, rows.len()),
    );
    let name = format!("assist-journal-{}.csv", chrono::Local::now().format("%Y%m%d"));
    Ok((
        [
            (header::CONTENT_TYPE, "text/csv; charset=utf-8".to_string()),
            (header::CONTENT_DISPOSITION, format!("attachment; filename=\"{name}\"")),
            (header::CACHE_CONTROL, "no-store".to_string()),
        ],
        journal_csv(&rows),
    )
        .into_response())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Negative control: without the formula guard the first five fail.
    #[test]
    fn a_cell_never_becomes_a_formula_and_is_quoted_when_it_must() {
        assert_eq!(csv_cell("=1+1"), "'=1+1");
        for s in ["+A", "-A", "@A", "\tA"] {
            assert_eq!(csv_cell(s), format!("'{s}"), "{s:?}");
        }
        assert_eq!(csv_cell("\rA"), "\"'\rA\"");
        assert_eq!(csv_cell("a,b"), "\"a,b\"");
        assert_eq!(csv_cell("a\"b"), "\"a\"\"b\"");
        assert_eq!(csv_cell("a\nb"), "\"a\nb\"");
        assert_eq!(csv_cell("ΑΒ"), "ΑΒ");
        assert_eq!(csv_cell(""), "");
    }

    #[test]
    fn the_median_of_an_even_count_is_the_mean_of_the_middle_two() {
        assert_eq!(median(vec![]), None);
        assert_eq!(median(vec![30, 10, 20]), Some(20));
        assert_eq!(median(vec![40, 10, 20, 30]), Some(25));
    }
}
