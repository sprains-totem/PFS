//! Tauri v2 IPC shell exposing typed `pfs-sdk` commands to `apps/desktop/ui/`.
//!
//! Per ADR 0001 and TDD v2.5 §6.1:
//! - Intentionally excluded from root `Cargo.toml` so headless Linux CI stays free of WebKitGTK.
//! - Uses a single shared core boundary (`pfs-sdk`); no duplicate domain logic in JS/TS.
//! - All mutating commands return preview/receipt envelopes separating `local_acceptance`
//!   from publisher `terminal` decisions (`§8.1`).

use pfs_sdk::{ffi::dispatch_json, PfsSdk, SdkConfig};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::path::PathBuf;
use std::sync::Mutex;
use tauri::State;

/// Thread-safe holder for the active desktop `PfsSdk` session.
#[derive(Default)]
pub struct SdkState {
    pub inner: Mutex<Option<PfsSdk>>,
    pub space_dir: Mutex<Option<PathBuf>>,
}

impl SdkState {
    fn from_env() -> Self {
        let space_dir = std::env::var_os("PFS_SPACE_DIR").map(PathBuf::from);
        let db_path = std::env::var_os("PFS_DB_PATH").map(PathBuf::from);
        let (sdk, resolved_dir) = if let Some(dir) = space_dir {
            let db = db_path.unwrap_or_else(|| dir.join("catalog.db"));
            let cfg = SdkConfig {
                db_path: Some(db),
                space_dir: Some(dir.clone()),
                device_id: std::env::var("PFS_DEVICE_ID").unwrap_or_else(|_| "desktop-tauri".into()),
                host_id: std::env::var("PFS_HOST_ID").unwrap_or_else(|_| "tauri-shell".into()),
                space_id: std::env::var("PFS_SPACE_ID").unwrap_or_else(|_| "default".into()),
                vault_id: std::env::var("PFS_VAULT_ID").ok(),
                staging_dir: None,
                acquire_writer_lock: true,
            };
            (PfsSdk::open_with_config(cfg).ok(), Some(dir))
        } else {
            (None, None)
        };
        Self {
            inner: Mutex::new(sdk),
            space_dir: Mutex::new(resolved_dir),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ShellRuntimeInfo {
    pub shell: String,
    pub sdk_api: u32,
    pub plugin_api: u32,
    pub db_schema_version: u32,
    pub live_sdk_connected: bool,
    pub workspace_open: bool,
    pub message: String,
}

#[tauri::command]
fn pfs_runtime_info(state: State<'_, SdkState>) -> ShellRuntimeInfo {
    let guard = state.inner.lock().unwrap_or_else(|e| e.into_inner());
    let (sdk_api, plugin_api, db_schema_version, workspace_open, message) =
        if let Some(sdk) = guard.as_ref() {
            let v = sdk.describe();
            (
                v.sdk_api,
                v.plugin_api,
                v.db_schema_version,
                true,
                "Tauri v2 shell connected to live pfs-sdk workspace.".to_string(),
            )
        } else {
            (
                1,
                1,
                25,
                false,
                "Tauri v2 shell linked to live pfs-sdk; call workspace.open or set PFS_SPACE_DIR to open a catalog.".to_string(),
            )
        };

    ShellRuntimeInfo {
        shell: "tauri-v2".to_string(),
        sdk_api,
        plugin_api,
        db_schema_version,
        live_sdk_connected: true,
        workspace_open,
        message,
    }
}

/// Typed IPC dispatcher routed directly through `pfs_sdk::ffi::dispatch_json`.
///
/// Supports `workspace.open` (`{ "space_dir": "...", "db_path"?: "...", "space_id"?: "..." }`)
/// in addition to every method handled by `pfs_sdk::ffi::dispatch_json`.
#[tauri::command]
fn pfs_invoke_contract(
    state: State<'_, SdkState>,
    method: String,
    params: Value,
) -> Result<Value, String> {
    if method == "workspace.open" {
        let space_dir = params
            .get("space_dir")
            .and_then(|v| v.as_str())
            .ok_or_else(|| "INVALID_INPUT: workspace.open requires 'space_dir'".to_string())?;
        let dir = PathBuf::from(space_dir);
        let db = params
            .get("db_path")
            .and_then(|v| v.as_str())
            .map(PathBuf::from)
            .unwrap_or_else(|| dir.join("catalog.db"));
        let cfg = SdkConfig {
            db_path: Some(db),
            space_dir: Some(dir.clone()),
            device_id: params
                .get("device_id")
                .and_then(|v| v.as_str())
                .unwrap_or("desktop-tauri")
                .to_string(),
            host_id: params
                .get("host_id")
                .and_then(|v| v.as_str())
                .unwrap_or("tauri-shell")
                .to_string(),
            space_id: params
                .get("space_id")
                .and_then(|v| v.as_str())
                .unwrap_or("default")
                .to_string(),
            vault_id: params
                .get("vault_id")
                .and_then(|v| v.as_str())
                .map(str::to_string),
            staging_dir: None,
            acquire_writer_lock: params
                .get("acquire_writer_lock")
                .and_then(|v| v.as_bool())
                .unwrap_or(true),
        };
        let sdk = PfsSdk::open_with_config(cfg)
            .map_err(|e| format!("{:?}: {}", e.code, e.message))?;
        let desc = serde_json::to_value(sdk.describe()).map_err(|e| e.to_string())?;
        *state.inner.lock().unwrap_or_else(|e| e.into_inner()) = Some(sdk);
        *state.space_dir.lock().unwrap_or_else(|e| e.into_inner()) = Some(dir);
        return Ok(serde_json::json!({ "ok": desc }));
    }

    let mut guard = state.inner.lock().unwrap_or_else(|e| e.into_inner());
    let sdk = guard.as_mut().ok_or_else(|| {
        format!("WORKSPACE_NOT_OPEN:{method}: call workspace.open or set PFS_SPACE_DIR first")
    })?;
    let req_json = serde_json::to_string(&params).map_err(|e| e.to_string())?;
    let resp_json = dispatch_json(sdk, &method, &req_json);
    let parsed: Value = serde_json::from_str(&resp_json).map_err(|e| e.to_string())?;
    if let Some(err) = parsed.get("error") {
        let code = err.get("code").and_then(|v| v.as_str()).unwrap_or("ERROR");
        let msg = err
            .get("message")
            .and_then(|v| v.as_str())
            .unwrap_or("unknown pfs-sdk error");
        return Err(format!("{code}: {msg}"));
    }
    Ok(parsed.get("ok").cloned().unwrap_or(Value::Null))
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    tauri::Builder::default()
        .manage(SdkState::from_env())
        .invoke_handler(tauri::generate_handler![
            pfs_runtime_info,
            pfs_invoke_contract
        ])
        .run(tauri::generate_context!())
        .expect("error while running Personal Data Space Tauri shell");
}
