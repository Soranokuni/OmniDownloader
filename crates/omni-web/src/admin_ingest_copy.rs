//! The setting of «Ingest στο Dalet» (P27.1, experimental, off by default):
//! the test of the Dalet folder and its save. Admin only. It applies at once:
//! every press reads the setting.

use std::path::PathBuf;

use axum::extract::State;
use axum::Json;
use serde::Deserialize;
use serde_json::{json, Value};

use crate::auth::{internal_error, ApiError, RequireAdmin};
use crate::folder_probe::{probe_target_blocking, process_account, run_probe, OwnFolders, ProbeRefusal};
use crate::routes::current_watchfolder;
use crate::state::AppState;

type JsonResult = Result<Json<Value>, ApiError>;

#[derive(Deserialize)]
pub struct FolderPayload {
    path: String,
}

#[derive(Deserialize)]
pub struct IngestCopyPayload {
    enabled: bool,
    #[serde(default)]
    path: String,
}

/// The test of the Dalet folder `raw`, judged as typed: a relative path is
/// refused, never read as a place under the install folder.
async fn test_target(state: &AppState, raw: &str) -> Result<(), ProbeRefusal> {
    let raw = raw.trim();
    if let Some(problem) = omni_core::paths::folder_problem(raw) {
        return Err(ProbeRefusal::Path(problem));
    }
    let own = {
        let in_use = current_watchfolder(state).await;
        let cfg = state.config.read().await;
        let resolve = |p: &str| match &state.delivery {
            Some(live) => live.install.resolve(p),
            None => cfg.resolve_path(p),
        };
        OwnFolders {
            delivery: vec![in_use, resolve(&cfg.watchfolder_path)],
            archive: resolve(&cfg.archive.path),
            temp: state.temp_dir.clone().unwrap_or_else(|| resolve(&cfg.temp_path)),
        }
    };
    let target = PathBuf::from(raw);
    let shown = target.clone();
    run_probe(&shown, move || probe_target_blocking(&target, &own)).await
}

pub async fn api_admin_test_ingest_copy(
    RequireAdmin(_): RequireAdmin,
    State(state): State<AppState>,
    Json(payload): Json<FolderPayload>,
) -> JsonResult {
    let account = process_account();
    Ok(Json(match test_target(&state, &payload.path).await {
        Ok(()) => json!({
            "ok": true,
            "code": "OK",
            "message": format!("OK: this service ({account}) can create, rename and delete files there."),
            "params": {},
            "account": account,
        }),
        Err(why) => json!({
            "ok": false, "code": why.code(), "message": why.message(), "params": why.params(), "account": account,
        }),
    }))
}

/// On only with a folder that passes the test just run again; off always, with
/// the path kept as typed.
pub async fn api_admin_save_ingest_copy(
    RequireAdmin(admin): RequireAdmin,
    State(state): State<AppState>,
    Json(payload): Json<IngestCopyPayload>,
) -> JsonResult {
    if payload.enabled {
        test_target(&state, &payload.path).await.map_err(ProbeRefusal::into_error)?;
    }
    {
        let mut cfg = state.config.write().await;
        let mut next = cfg.clone();
        next.experimental.ingest_copy_enabled = payload.enabled;
        next.experimental.ingest_copy_path = payload.path.clone();
        next.save_to_file(&state.config_path).map_err(internal_error("Could not save the configuration."))?;
        *cfg = next;
    }
    let _ = state.repo.log_audit(
        "WARN",
        "ADMIN",
        &format!(
            "Copy to Dalet on ingest: {}, folder {:?}, by {} (settings)",
            if payload.enabled { "on" } else { "off" },
            payload.path.trim(),
            admin.email
        ),
    );
    Ok(Json(json!({ "status": "ok" })))
}
