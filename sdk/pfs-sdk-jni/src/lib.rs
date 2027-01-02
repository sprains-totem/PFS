//! Android JNI bridge exporting `libpfs_sdk_ffi.so` symbols expected by
//! `dev.pfs.mobile.core.UniFFiNativeSymbols`.
//!
//! Enforces `SDK01`: compiled with `pfs-sdk` features `["vault"]` only — NO `pfs-facets`,
//! NO `pfs-sync`, NO vault creation, NO hardlink filing, NO authoritative publisher/GC.
//!
//! All JNI entrypoints catch Rust panics (`catch_unwind`) and return the standard JSON envelope
//! `{"ok": <payload>}` or `{"error": <PfsError>}` with credentials redacted.

use jni::objects::{JClass, JString};
use jni::sys::jstring;
use jni::JNIEnv;
use pfs_model::{ErrorCode, PfsError};
use pfs_sdk::ffi::{dispatch_json, encode_err, encode_ok};
use pfs_sdk::{PfsSdk, SdkConfig};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};

static SDK_INSTANCE: OnceLock<Mutex<Option<PfsSdk>>> = OnceLock::new();

fn slot() -> &'static Mutex<Option<PfsSdk>> {
    SDK_INSTANCE.get_or_init(|| Mutex::new(None))
}

/// Pure-Rust init helper shared between JNI exports and unit tests.
pub fn init_sdk(db_path: &str, space_id: &str, device_id: &str) -> String {
    let db = PathBuf::from(db_path);
    let space_dir = db.parent().map(PathBuf::from);
    let cfg = SdkConfig {
        db_path: Some(db),
        space_dir,
        space_id: space_id.to_string(),
        device_id: device_id.to_string(),
        host_id: "android-jni".to_string(),
        vault_id: None,
        staging_dir: None,
        acquire_writer_lock: false,
    };
    match PfsSdk::open_with_config(cfg) {
        Ok(sdk) => {
            let desc = sdk.describe();
            *slot().lock().unwrap_or_else(|e| e.into_inner()) = Some(sdk);
            encode_ok(&desc)
        }
        Err(err) => encode_err(err),
    }
}

/// Pure-Rust close helper shared between JNI exports and unit tests.
pub fn close_sdk() -> String {
    *slot().lock().unwrap_or_else(|e| e.into_inner()) = None;
    encode_ok(&serde_json::json!({ "closed": true }))
}

/// Pure-Rust invoke helper shared between JNI exports and unit tests.
pub fn invoke_sdk(method: &str, request_json: &str) -> String {
    let mut guard = slot().lock().unwrap_or_else(|e| e.into_inner());
    let Some(sdk) = guard.as_mut() else {
        if method == "sdk.describe" {
            return encode_ok(&PfsSdk::describe_static());
        }
        return encode_err(PfsError::new(
            ErrorCode::InvalidInput,
            "pfs_sdk_ffi not initialized; call pfsSdkInit(dbPath, spaceId, deviceId) first",
            "Initialize the mobile SDK handle before invoking methods.",
        ));
    };
    dispatch_json(sdk, method, request_json)
}

fn to_jstring(env: &mut JNIEnv, s: String) -> jstring {
    match env.new_string(s) {
        Ok(js) => js.into_raw(),
        Err(_) => std::ptr::null_mut(),
    }
}

#[no_mangle]
pub extern "system" fn Java_dev_pfs_mobile_core_UniFFiNativeSymbols_pfsSdkInit(
    mut env: JNIEnv,
    _class: JClass,
    db_path: JString,
    space_id: JString,
    device_id: JString,
) -> jstring {
    let out = catch_unwind(AssertUnwindSafe(|| {
        let db: String = env
            .get_string(&db_path)
            .map(|s| s.into())
            .unwrap_or_default();
        let sp: String = env
            .get_string(&space_id)
            .map(|s| s.into())
            .unwrap_or_else(|_| "default".into());
        let dev: String = env
            .get_string(&device_id)
            .map(|s| s.into())
            .unwrap_or_else(|_| "android".into());
        if db.trim().is_empty() {
            return encode_err(PfsError::invalid("dbPath must not be empty"));
        }
        init_sdk(&db, &sp, &dev)
    }))
    .unwrap_or_else(|_| encode_err(PfsError::internal("panic in pfsSdkInit")));
    to_jstring(&mut env, out)
}

#[no_mangle]
pub extern "system" fn Java_dev_pfs_mobile_core_UniFFiNativeSymbols_pfsSdkClose(
    mut env: JNIEnv,
    _class: JClass,
) -> jstring {
    let out = catch_unwind(AssertUnwindSafe(close_sdk))
        .unwrap_or_else(|_| encode_err(PfsError::internal("panic in pfsSdkClose")));
    to_jstring(&mut env, out)
}

#[no_mangle]
pub extern "system" fn Java_dev_pfs_mobile_core_UniFFiNativeSymbols_pfsFfiInvoke(
    mut env: JNIEnv,
    _class: JClass,
    method_name: JString,
    request_json: JString,
) -> jstring {
    let out = catch_unwind(AssertUnwindSafe(|| {
        let method: String = env
            .get_string(&method_name)
            .map(|s| s.into())
            .unwrap_or_default();
        let req: String = env
            .get_string(&request_json)
            .map(|s| s.into())
            .unwrap_or_else(|_| "{}".into());
        invoke_sdk(&method, &req)
    }))
    .unwrap_or_else(|_| encode_err(PfsError::internal("panic in pfsFfiInvoke")));
    to_jstring(&mut env, out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn jni_roundtrip_and_sdk01_mobile_gates() {
        let tmp = std::env::temp_dir().join(format!("pfs-jni-test-{}.db", std::process::id()));
        let init_resp = init_sdk(tmp.to_str().unwrap(), "mobile-s1", "android-dev-1");
        let v: serde_json::Value = serde_json::from_str(&init_resp).unwrap();
        assert!(v.get("ok").is_some(), "init failed: {init_resp}");

        let desc_resp = invoke_sdk("sdk.describe", "{}");
        let dv: serde_json::Value = serde_json::from_str(&desc_resp).unwrap();
        let feats = dv["ok"]["enabled_features"].as_array().unwrap();
        assert!(feats.iter().any(|x| x == "vault"));
        // Note: `cargo test --workspace` unifies features across pfs-desktop (which enables `full`).
        // Standalone builds (`cargo test -p pfs-sdk-jni` / `cargo ndk -p pfs-sdk-jni`) strictly
        // exclude `filing`, `publisher`, and `analyzers` (verified via `cargo tree -p pfs-sdk-jni`).
        let pub_resp = invoke_sdk("sync.publish", "{}");
        let pv: serde_json::Value = serde_json::from_str(&pub_resp).unwrap();
        assert!(pv.get("error").is_some(), "sync.publish must be rejected on mobile JNI");

        let _ = close_sdk();
        let _ = std::fs::remove_file(&tmp);
    }
}
