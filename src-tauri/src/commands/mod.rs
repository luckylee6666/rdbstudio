pub mod connections;
pub mod data;
pub mod design;
pub mod dump;
pub mod io;
pub mod iotdb;
pub mod mongodb;
pub mod mcp;
pub mod meta;
pub mod maintenance;
pub mod native_copy;
pub mod navicat;
pub mod query;
pub mod parameters;
pub mod parameter_presets;
pub mod analysis_presets;
pub mod schema;
pub mod schema_objects;
pub mod event_tools;
pub mod sequence_tools;
pub mod snippets;

use crate::error::{AppError, AppResult};
use crate::state::AppState;

/// Server-side gate for the connection-level read-only switch. Every command
/// that mutates data or schema must pass through here — the frontend hiding a
/// button is not a guarantee.
pub(crate) fn ensure_writable(state: &AppState, id: &str) -> AppResult<()> {
    if state.store.get(id).map(|c| c.read_only).unwrap_or(false) {
        return Err(AppError::msg(
            "connection is read-only — writes are blocked (disable read-only mode in the connection settings)",
        ));
    }
    Ok(())
}

#[tauri::command]
pub fn app_version() -> &'static str {
    env!("CARGO_PKG_VERSION")
}

pub mod objects;

pub mod sync;

pub mod redis_tools;

pub mod datagen;

pub mod monitor;


#[tauri::command]
pub fn restart_application<R: tauri::Runtime>(app: tauri::AppHandle<R>) {
    app.restart();
}

pub mod offline_models;
