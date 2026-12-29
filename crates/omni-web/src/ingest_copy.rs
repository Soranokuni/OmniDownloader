//! «Ingest στο Dalet» (P27.1, experimental) on the desk: a press that first
//! copies into the Dalet folder (`omni_broadcast::ingest_copy`), and the states
//! the desk follows afterwards. With the setting off none of it is reached.

use std::path::{Path, PathBuf};

use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::Json;
use omni_broadcast::ingest::{in_work_now, IngestOutcome};
use omni_broadcast::ingest_copy::{start, CopyOutcome, StartOutcome};
use omni_core::repository::{ingest_copy as state_of, IngestCopyState};
use serde::Deserialize;
use serde_json::{json, Value};

use crate::auth::{internal_error, ApiError, Principal, RequireMcr};
use crate::routes::{after_ingest_change, current_watchfolder, file_name_of, ingest_answer, refresh_after_ingest};
use crate::state::AppState;

/// The most ids one question about running copies may name.
const MAX_STATE_IDS: usize = 200;

/// The Dalet folder when the press copies, `None` when the setting is off. A
/// page whose `mode` is not the setting's is refused before anything is
/// touched: a stale one must never copy a file the operator already dragged
/// into Dalet, nor move one that never got there.
pub(crate) async fn target_for(state: &AppState, mode: Option<&str>) -> Result<Option<PathBuf>, ApiError> {
    let experimental = state.config.read().await.experimental.clone();
    let copy = mode == Some("copy");
    if copy != experimental.ingest_copy_enabled {
        return Err(ApiError::new(
            StatusCode::CONFLICT,
            "MODE_CHANGED",
            "Η ρύθμιση του ingest άλλαξε. Ανανεώστε τη σελίδα και πατήστε ξανά.",
        ));
    }
    Ok(copy.then(|| PathBuf::from(experimental.ingest_copy_path.trim())))
}

/// One press on one job: the file's name when the copy was started.
async fn press_one(state: &AppState, principal: &Principal, id: i64, target: &Path, again: bool) -> Result<String, ApiError> {
    let watchfolder = current_watchfolder(state).await;
    let finished = {
        let (state, principal) = (state.clone(), principal.clone());
        move |end: &CopyOutcome| match end {
            CopyOutcome::Ingested => after_ingest_change(&state, &principal, id, "ingest done (copy to Dalet on)"),
            CopyOutcome::Failed(code) => after_ingest_change(&state, &principal, id, &format!("copy to Dalet failed ({code})")),
            CopyOutcome::NotMoved(code) => after_ingest_change(&state, &principal, id, &format!("copied to Dalet, not moved ({code})")),
            CopyOutcome::JobChanged => refresh_after_ingest(&state, id),
        }
    };
    let outcome = start(&state.repo, id, &principal.audit_label(), &watchfolder, target, again, finished)
        .await
        .map_err(internal_error("Could not start the copy to Dalet."))?;
    let old = |o: IngestOutcome| ingest_answer(o, id).map(|(_, name)| name);
    let conflict = |code: &'static str, message: String| ApiError::new(StatusCode::CONFLICT, code, message);
    match outcome {
        StartOutcome::Started { name } => {
            refresh_after_ingest(state, id);
            Ok(name)
        }
        StartOutcome::AlreadyIngested => old(IngestOutcome::AlreadyIngested),
        StartOutcome::NoFile => old(IngestOutcome::NoFile),
        StartOutcome::OutsideRoot => old(IngestOutcome::OutsideRoot),
        StartOutcome::Busy => old(IngestOutcome::Busy),
        StartOutcome::Unreachable(why) => old(IngestOutcome::Unreachable(why)),
        StartOutcome::TargetUnreachable(why) => {
            tracing::warn!("Job #{id}: the Dalet folder did not answer: {why}");
            Err(unreachable("Ο φάκελος του Dalet δεν απαντά. Ελέγξτε το δίκτυο και πατήστε ξανά."))
        }
        StartOutcome::NoAnswer => {
            tracing::warn!("Job #{id}: neither folder answered in time for a copy to Dalet");
            Err(unreachable("Ο φάκελος παράδοσης ή ο φάκελος του Dalet δεν απαντά. Ελέγξτε το δίκτυο και πατήστε ξανά."))
        }
        StartOutcome::Missing => Err(conflict(
            "MISSING",
            "Το αρχείο δεν είναι πια στον φάκελό του, οπότε δεν αντιγράφηκε τίποτα.".into(),
        )),
        StartOutcome::BadFolder => Err(conflict(
            "COPY_FOLDER",
            "Ο φάκελος του Dalet στις Ρυθμίσεις δεν είναι σωστός. Ενημερώστε τον διαχειριστή.".into(),
        )),
        StartOutcome::AlreadyCopied { name, at } => Err(conflict(
            "ALREADY_COPIED",
            format!("Το {name} έχει ήδη αντιγραφεί στο Dalet. Ελέγξτε το Dalet πριν το αντιγράψετε ξανά."),
        )
        .with("name", name)
        .with("at", json!(at))),
        StartOutcome::CheckDalet { name, at } => Err(conflict(
            "CHECK_DALET",
            format!("Δεν είναι σίγουρο ότι το {name} έφτασε στο Dalet. Ελέγξτε το Dalet πριν το αντιγράψετε ξανά."),
        )
        .with("name", name)
        .with("at", json!(at))),
    }
}

fn unreachable(message: &str) -> ApiError {
    ApiError::new(StatusCode::SERVICE_UNAVAILABLE, "UNREACHABLE", message)
}

/// `POST /api/jobs/:id/ingested?mode=copy[&again=1]`: 202, and the work goes on.
pub(crate) async fn press(
    state: &AppState,
    principal: &Principal,
    id: i64,
    target: &Path,
    again: bool,
) -> Result<(StatusCode, Json<Value>), ApiError> {
    let name = press_one(state, principal, id, target, again).await?;
    Ok((StatusCode::ACCEPTED, Json(json!({ "status": "started", "kind": "started", "name": name }))))
}

/// The mail's button in copy mode: each of `ids` answers for itself; one
/// already in work is left out. A refusal names the video's file too.
pub(crate) async fn press_mail(state: &AppState, principal: &Principal, ids: Vec<i64>, target: &Path) -> Vec<Value> {
    let mut jobs = Vec::with_capacity(ids.len());
    for id in ids {
        if in_work_now(&state.repo, id) {
            continue;
        }
        jobs.push(match press_one(state, principal, id, target, false).await {
            Ok(name) => json!({ "id": id, "kind": "started", "name": name }),
            Err(e) => {
                let mut answer = e.extra;
                answer.insert("id".into(), json!(id));
                answer.insert("code".into(), json!(e.code));
                answer.insert("message".into(), json!(e.message));
                if !answer.contains_key("name") {
                    if let Some(name) = recorded_name(state, id) {
                        answer.insert("name".into(), json!(name));
                    }
                }
                Value::Object(answer)
            }
        });
    }
    jobs
}

/// The name of job `id`'s delivered file; `None` when it has none.
fn recorded_name(state: &AppState, id: i64) -> Option<String> {
    let file = state.repo.ingest_candidate(id).ok().flatten()?.file_path?;
    Some(file_name_of(Path::new(&file))).filter(|name| !name.is_empty())
}

/// Whether a copy of job `id` stays in Dalet after its ingest was taken back.
pub(crate) fn copy_stays(state: &AppState, id: i64) -> bool {
    matches!(state.repo.ingest_candidate(id), Ok(Some(row)) if row.copy_state.as_deref() == Some(state_of::UNDONE))
}

#[derive(Deserialize)]
pub struct StateQuery {
    #[serde(default)]
    ids: String,
}

/// `GET /api/jobs/ingest-state?ids=1,2,3`: how the copies the desk started go.
/// Work not quite ended is `running` whatever the row says by now (the copy landed
/// and the original is on its move, or a new press would still be `BUSY`),
/// so a desk that waits for the end never sees the half of it. `copied_as`: the
/// name a `done` copy got in the Dalet folder, never its path.
pub async fn api_ingest_state(
    RequireMcr(_): RequireMcr,
    State(state): State<AppState>,
    Query(q): Query<StateQuery>,
) -> Result<Json<Value>, ApiError> {
    let ids: Vec<i64> = q
        .ids
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::parse)
        .collect::<Result<_, _>>()
        .map_err(|_| ApiError::bad_request("ids: job numbers separated by commas."))?;
    if ids.len() > MAX_STATE_IDS {
        return Err(ApiError::bad_request(format!("At most {MAX_STATE_IDS} ids at once.")));
    }
    // Asked before the rows are read: work that ends in between shows its end.
    let working: Vec<i64> = ids.iter().copied().filter(|id| in_work_now(&state.repo, *id)).collect();
    let rows = state.repo.ingest_copy_states(&ids).map_err(internal_error("Could not read the copies."))?;
    let jobs: Vec<Value> = rows
        .into_iter()
        .map(|r| {
            let working = working.contains(&r.id);
            told(r, working)
        })
        .collect();
    Ok(Json(json!({ "jobs": jobs })))
}

/// One copy as the desk is told of it; `working`: its work is not quite ended.
fn told(r: IngestCopyState, working: bool) -> Value {
    // No state yet not ingested: a cut move of the old way being finished, with no copy.
    let going = (r.state.is_some() || !r.ingested) && working;
    // An ingested one is the end for the desk, in work or not: it has its name in Dalet by then.
    let landed = r.state.as_deref() == Some(state_of::DONE) && (r.ingested || !going);
    let copied_as = r.copy_to.as_deref().filter(|_| landed).map(|p| file_name_of(Path::new(p)));
    let (shown, code) = if going { (Some(state_of::RUNNING.to_string()), None) } else { (r.state, r.code) };
    let name = r.file_path.as_deref().map(|p| file_name_of(Path::new(p)));
    json!({ "id": r.id, "state": shown, "code": code, "ingested": r.ingested, "name": name, "copied_as": copied_as })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The ingest is written a moment before its work ends, and the desk takes that answer as the
    /// last: it must carry the name the copy got, not leave the desk to name the clip that had it.
    #[test]
    fn an_ingest_whose_work_is_just_ending_has_its_name_in_dalet() {
        let row = |ingested| IngestCopyState {
            id: 1,
            state: Some(state_of::DONE.into()),
            code: None,
            ingested,
            file_path: Some(r"D:\watch\X.mxf".into()),
            copy_to: Some(r"D:\dalet\X_2.mxf".into()),
        };
        assert_eq!(told(row(true), true)["copied_as"], "X_2.mxf");
        assert_eq!(told(row(true), false)["copied_as"], "X_2.mxf");
        let moving = told(row(false), true);
        assert_eq!((&moving["state"], &moving["copied_as"]), (&json!("running"), &Value::Null));
    }
}
