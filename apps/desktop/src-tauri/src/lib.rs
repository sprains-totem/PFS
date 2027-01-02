//! Tauri v2 IPC shell exposing typed `pfs-sdk` commands to `apps/desktop/ui/`.
//!
//! Per ADR 0001 and TDD v2.5 §6.1:
//! - Intentionally excluded from root `Cargo.toml` so headless Linux CI stays free of WebKitGTK.
//! - Uses a single shared core boundary (`pfs-sdk`); no duplicate domain logic in JS/TS.
//! - All mutating commands return preview/receipt envelopes separating `local_acceptance`
//!   from publisher `terminal` decisions (`§8.1`).

use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ShellRuntimeInfo {
    pub shell: String,
    pub sdk_api: u32,
    pub plugin_api: u32,
    pub db_schema_version: u32,
    pub live_sdk_connected: bool,
    pub message: String,
}

#[tauri::command]
fn pfs_runtime_info() -> ShellRuntimeInfo {
    ShellRuntimeInfo {
        shell: "tauri-v2".to_string(),
        sdk_api: 1,
        plugin_api: 1,
        db_schema_version: 25,
        live_sdk_connected: false,
        message: "Tauri v2 shell scaffold ready; wire `pfs-sdk` dependency to enable live database and vault calls.".to_string(),
    }
}

/// Placeholder typed IPC dispatcher aligned with `apps/desktop/ui/src/ipc/client.ts`.
/// Returning structured `UNSUPPORTED_IN_SCAFFOLD` prevents the UI from falsely claiming
/// persisted writes before `pfs-sdk` is linked into this shell.
#[tauri::command]
fn pfs_invoke_contract(method: String, _params: Value) -> Result<Value, String> {
    Err(format!(
        "SDK_NOT_WIRED:{method}: enable `pfs-sdk` in apps/desktop/src-tauri/Cargo.toml to execute live core calls"
    ))
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    tauri::Builder::default()
        .invoke_handler(tauri::generate_handler![
            pfs_runtime_info,
            pfs_invoke_contract
        ])
        .run(tauri::generate_context!())
        .expect("error while running Personal Data Space Tauri shell");
}
