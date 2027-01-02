//! Structured JSON-over-FFI / C ABI bridge matching Android's `UniFFiPfsCoreBridge.kt`
//! and `sdk/bindings/pfs.udl` + `sdk/bindings/pfs_sdk.h`.
//!
//! Envelope contract:
//! - Success: `{"ok": <payload>}`
//! - Failure: `{"error": <PfsError>}` (with both snake_case and camelCase keys so both
//!   Rust `pfs_model::PfsError` and Kotlin `dev.pfs.mobile.core.PfsError` decode cleanly).
//!
//! All exported C ABI entrypoints guard against NULL pointers, invalid UTF-8, and Rust
//! panics (`catch_unwind`), and redact sensitive credentials/tokens from error messages (§15).

use crate::{
    CancelToken, ExpectedRevs, PfsSdk, ProbeConsent, ReadPurpose, RestoreTarget, ScanOptions,
    SdkConfig, SourceGrant,
};
use pfs_commands::CommandMode;
use pfs_model::{
    redact_log_text, ErrorCode, JobState, OperationCommand, PfsError, PfsResult, QueryAnchor,
    QueryAst, QueryNode, QueryPredicate, QueryPredicateOp, QueryScope,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::ffi::{CStr, CString};
use std::os::raw::c_char;
use std::panic::{catch_unwind, AssertUnwindSafe};

/// Opaque handle exposed to C / JNI / UniFFI callers.
pub struct PfsSdkHandle {
    pub(crate) sdk: PfsSdk,
}

/// Wire error representation satisfying both Rust (`next_step`/`op_id`) and
/// Kotlin `kotlinx.serialization` (`nextStep`/`opId`) deserializers.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FfiError {
    pub code: ErrorCode,
    pub message: String,
    pub retryable: bool,
    pub next_step: String,
    #[serde(rename = "nextStep")]
    pub next_step_camel: String,
    pub op_id: Option<String>,
    #[serde(rename = "opId")]
    pub op_id_camel: Option<String>,
}

impl From<PfsError> for FfiError {
    fn from(e: PfsError) -> Self {
        let msg = redact_log_text(&e.message);
        let next = redact_log_text(&e.next_step);
        Self {
            code: e.code,
            message: msg,
            retryable: e.retryable,
            next_step: next.clone(),
            next_step_camel: next,
            op_id: e.op_id.clone(),
            op_id_camel: e.op_id,
        }
    }
}

pub fn encode_ok<T: Serialize>(payload: &T) -> String {
    match serde_json::to_value(payload) {
        Ok(val) => json!({ "ok": val }).to_string(),
        Err(e) => encode_err(PfsError::new(
            ErrorCode::InternalError,
            format!("FFI serialization failed: {}", e),
            "Inspect payload schema.",
        )),
    }
}

pub fn encode_err(err: PfsError) -> String {
    let ffi_err: FfiError = err.into();
    json!({ "error": ffi_err }).to_string()
}

pub fn encode_result<T: Serialize>(res: PfsResult<T>) -> String {
    match res {
        Ok(v) => encode_ok(&v),
        Err(e) => encode_err(e),
    }
}

/// Pure-Rust JSON method dispatcher invoked by C ABI, JNI/UniFFI, and Tauri IPC hosts.
pub fn dispatch_json(sdk: &mut PfsSdk, method: &str, request_json: &str) -> String {
    let params: Value = if request_json.trim().is_empty() {
        json!({})
    } else {
        match serde_json::from_str(request_json) {
            Ok(v) => v,
            Err(e) => {
                return encode_err(PfsError::invalid(format!(
                    "malformed JSON request for '{}': {}",
                    method, e
                )));
            }
        }
    };

    match dispatch_inner(sdk, method, params) {
        Ok(val) => encode_ok(&val),
        Err(err) => encode_err(err),
    }
}

fn dispatch_inner(sdk: &mut PfsSdk, method: &str, params: Value) -> PfsResult<Value> {
    match method {
        "sdk.describe" => {
            let v = sdk.describe();
            let mobile_scope = json!({
                "vaultCreation": false,
                "hardlinkOps": cfg!(feature = "filing"),
                "authoritativePublisher": cfg!(feature = "publisher"),
                "remoteGc": cfg!(feature = "publisher"),
            });
            Ok(json!({
                "sdk_api": v.sdk_api,
                "sdkApi": v.sdk_api,
                "plugin_api": v.plugin_api,
                "pluginApi": v.plugin_api,
                "db_schema_version": v.db_schema_version,
                "dbSchemaVersion": v.db_schema_version,
                "vault_format_version": v.vault_format_version,
                "vaultFormatVersion": v.vault_format_version,
                "command_schema_min_read": v.command_schema_min_read,
                "commandSchemaMinRead": v.command_schema_min_read,
                "command_schema_max_write": v.command_schema_max_write,
                "commandSchemaMaxWrite": v.command_schema_max_write,
                "enabled_features": v.enabled_features,
                "enabledFeatures": v.enabled_features,
                "mobileScope": mobile_scope,
                "mobile_scope": mobile_scope,
            }))
        }

        "storage.list_plugins" => to_val(sdk.storage_list_plugins()?),

        "storage.list_instances" => to_val(sdk.storage_list_instances()?),

        "storage.probe" => {
            let instance_id = req_str(&params, "instance_id")?;
            let scope = params
                .get("scope")
                .and_then(|v| v.as_str())
                .unwrap_or_else(|| sdk.space_id())
                .to_string();
            let allow_write_test = params
                .get("allow_write_test")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            let rep = sdk.storage_probe(
                instance_id,
                ProbeConsent {
                    scope,
                    allow_write_test,
                },
            )?;
            to_val(rep)
        }

        "catalog.attach_source" => {
            let grant_val = params
                .get("grant")
                .cloned()
                .ok_or_else(|| PfsError::invalid("missing 'grant' object"))?;
            let grant: SourceGrant = serde_json::from_value(grant_val)
                .map_err(|e| PfsError::invalid(format!("invalid source grant: {}", e)))?;
            let options: ScanOptions = params
                .get("options")
                .cloned()
                .map(|v| {
                    serde_json::from_value(v)
                        .map_err(|e| PfsError::invalid(format!("invalid scan options: {}", e)))
                })
                .transpose()?
                .unwrap_or_default();
            to_val(sdk.catalog_attach_source(grant, options)?)
        }

        "catalog.list_children" => {
            let node_id = req_str(&params, "node_id")?;
            let cursor = opt_str(&params, "cursor");
            let page_size = params
                .get("page_size")
                .and_then(|v| v.as_u64())
                .unwrap_or(50) as usize;
            to_val(sdk.catalog_list_children(node_id, cursor, page_size)?)
        }

        "catalog.query" => {
            let ast = parse_rule_or_ast(params.get("rule"))?;
            let anchor: Option<QueryAnchor> = params
                .get("anchor")
                .filter(|v| !v.is_null())
                .cloned()
                .map(serde_json::from_value)
                .transpose()
                .map_err(|e| PfsError::invalid(format!("invalid query anchor: {}", e)))?;
            let cursor = opt_str(&params, "cursor");
            let page_size = params
                .get("page_size")
                .and_then(|v| v.as_u64())
                .unwrap_or(50) as usize;
            to_val(sdk.catalog_query(&ast, anchor.as_ref(), cursor, page_size)?)
        }

        "catalog.facets" => {
            let ast = parse_rule_or_ast(params.get("rule"))?;
            let dimension = req_str(&params, "dimension")?;
            let cursor = opt_str(&params, "cursor");
            let page_size = params
                .get("page_size")
                .and_then(|v| v.as_u64())
                .unwrap_or(50) as usize;
            to_val(sdk.catalog_facets(&ast, dimension, cursor, page_size)?)
        }

        "catalog.explain" => {
            let view_id = opt_str(&params, "view_id");
            let asset_id = req_str(&params, "asset_id")?;
            let anchor: Option<QueryAnchor> = params
                .get("anchor")
                .filter(|v| !v.is_null())
                .cloned()
                .map(serde_json::from_value)
                .transpose()
                .map_err(|e| PfsError::invalid(format!("invalid anchor: {}", e)))?;
            let rule: Option<QueryAst> = params
                .get("rule")
                .filter(|v| !v.is_null())
                .map(|v| parse_rule_or_ast(Some(v)))
                .transpose()?;
            to_val(sdk.catalog_explain(view_id, asset_id, anchor.as_ref(), rule.as_ref())?)
        }

        "catalog.locations" => {
            let asset_id = req_str(&params, "asset_id")?;
            to_val(sdk.catalog_locations(asset_id)?)
        }

        "commands.preview" => {
            let (cmd, revs, ttl_ms) = if let Some(intent) = params.get("intent") {
                let cmd = parse_operation_command(intent.clone())?;
                let revs: Option<ExpectedRevs> = params
                    .get("expected_revs")
                    .filter(|v| !v.is_null())
                    .cloned()
                    .map(serde_json::from_value)
                    .transpose()
                    .map_err(|e| PfsError::invalid(format!("invalid expected_revs: {}", e)))?;
                let ttl = params.get("ttl_ms").and_then(|v| v.as_i64());
                (cmd, revs, ttl)
            } else {
                let cmd = parse_operation_command(params)?;
                (cmd, None, None)
            };
            to_val(sdk.commands_preview(&cmd, revs, ttl_ms)?)
        }

        "commands.commit" => {
            let plan_id = req_str(&params, "plan_id")?;
            let op_id = params.get("op_id").and_then(|v| v.as_str()).unwrap_or("");
            // Defaults safely to `CommandMode::Synced` (local_acceptance / pending_publish)
            // when `mode` is omitted so remote callers never bypass publisher arbitration.
            let mode = match params.get("mode").and_then(|v| v.as_str()) {
                Some("local") | Some("local_only") => CommandMode::LocalOnly,
                _ => CommandMode::Synced,
            };
            to_val(sdk.commands_commit(plan_id, op_id, mode)?)
        }

        "commands.get_receipt" => {
            let op_id = req_str(&params, "op_id")?;
            to_val(sdk.commands_get_receipt(op_id)?)
        }

        "commands.list_receipts" => {
            let sid = opt_str(&params, "space_id");
            to_val(sdk.commands_list_receipts(sid)?)
        }

        "content.open" => {
            let asset_id = req_str(&params, "asset_id")?;
            let rev_id = opt_str(&params, "rev_id");
            let purpose = match params
                .get("purpose")
                .and_then(|v| v.as_str())
                .unwrap_or("preview")
                .to_ascii_lowercase()
                .as_str()
            {
                "thumbnail" => ReadPurpose::Thumbnail,
                "stream" => ReadPurpose::Stream,
                "export" => ReadPurpose::Export,
                _ => ReadPurpose::Preview,
            };
            to_val(sdk.content_open(asset_id, rev_id, purpose)?)
        }

        "content.read_at" => {
            let handle_id = req_str(&params, "handle_id")?;
            let offset = params
                .get("offset")
                .and_then(|v| v.as_u64())
                .ok_or_else(|| PfsError::invalid("missing non-negative integer 'offset'"))?;
            let length = params
                .get("length")
                .and_then(|v| v.as_u64())
                .ok_or_else(|| PfsError::invalid("missing non-negative integer 'length'"))?;
            let allow_full = params
                .get("allow_full_download")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            let cancelled = params
                .get("cancelled")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            let token = CancelToken::new();
            if cancelled {
                token.cancel();
            }
            to_val(sdk.content_read_at(handle_id, offset, length, allow_full, &token)?)
        }

        "content.close" => {
            let handle_id = req_str(&params, "handle_id")?;
            sdk.content_close(handle_id)?;
            Ok(json!({ "closed": true }))
        }

        "jobs.observe" => {
            let job_id = req_str(&params, "job_id")?;
            to_val(sdk.jobs_observe(job_id)?)
        }

        "jobs.pause" => {
            let job_id = req_str(&params, "job_id")?;
            let reason = opt_str(&params, "reason");
            to_val(sdk.jobs_pause(job_id, reason)?)
        }

        "jobs.resume" => {
            let job_id = req_str(&params, "job_id")?;
            to_val(sdk.jobs_resume(job_id)?)
        }

        "jobs.cancel" => {
            let job_id = req_str(&params, "job_id")?;
            to_val(sdk.jobs_cancel(job_id)?)
        }

        "jobs.list" => {
            let states: Option<Vec<JobState>> = params
                .get("states")
                .filter(|v| !v.is_null())
                .and_then(|v| v.as_array())
                .map(|arr| {
                    arr.iter()
                        .filter_map(|item| item.as_str())
                        .filter_map(|s| JobState::parse(&s.to_ascii_lowercase()))
                        .collect()
                });
            to_val(sdk.jobs_list(states.as_deref())?)
        }

        "restore.inspect" => {
            let root_id = params
                .get("root_id")
                .and_then(|v| v.as_str())
                .unwrap_or("default");
            let target_val = params
                .get("target")
                .cloned()
                .ok_or_else(|| PfsError::invalid("missing 'target' object for restore.inspect"))?;
            let target: RestoreTarget = serde_json::from_value(target_val)
                .map_err(|e| PfsError::invalid(format!("invalid restore target: {}", e)))?;
            to_val(sdk.restore_inspect(root_id, &target)?)
        }

        "restore.verify" => {
            let plan_id = req_str(&params, "plan_id")?;
            match sdk.restore_verify(plan_id) {
                Ok(report) => to_val(report),
                Err(verr) => Err(verr.error),
            }
        }

        "catalog.list_tracked_observations" => {
            let source_id = opt_str(&params, "source_id");
            let mut stmt = sdk
                .db()
                .conn()
                .prepare_cached(
                    "SELECT o.source_id, o.origin_id, o.incarnation, o.name, o.kind,
                            COALESCE(o.size_bytes, 0), COALESCE(o.mtime_ns, 0),
                            COALESCE(o.relative_path, ''), o.content_state, o.observed_scan_rev
                     FROM source_observations o
                     JOIN sources s ON s.source_id = o.source_id
                     WHERE s.space_id = ?1 AND (?2 IS NULL OR o.source_id = ?2)
                     ORDER BY o.source_id, o.origin_id",
                )
                .map_err(pfs_catalog::map_sql_err)?;
            let rows = stmt
                .query_map(rusqlite::params![sdk.space_id(), source_id], |r| {
                    Ok(json!({
                        "sourceId": r.get::<_, String>(0)?,
                        "originId": r.get::<_, String>(1)?,
                        "incarnation": r.get::<_, String>(2)?,
                        "name": r.get::<_, String>(3)?,
                        "kind": r.get::<_, String>(4)?,
                        "sizeBytes": r.get::<_, i64>(5)?,
                        "mtimeMs": r.get::<_, i64>(6)? / 1_000_000,
                        "contentUri": r.get::<_, String>(7)?,
                        "status": r.get::<_, String>(8)?,
                        "observedScanRev": r.get::<_, i64>(9)?,
                    }))
                })
                .map_err(pfs_catalog::map_sql_err)?;
            let items: Vec<Value> = rows
                .collect::<Result<Vec<_>, _>>()
                .map_err(pfs_catalog::map_sql_err)?;
            Ok(Value::Array(items))
        }

        "catalog.sync_source_observation" => {
            let grant_val = params
                .get("grant")
                .cloned()
                .ok_or_else(|| PfsError::invalid("missing 'grant'"))?;
            let grant: SourceGrant = serde_json::from_value(grant_val.clone())
                .map_err(|e| PfsError::invalid(format!("invalid source grant: {}", e)))?;
            let access = grant_val
                .get("accessLevel")
                .or_else(|| grant_val.get("access_level"))
                .and_then(|v| v.as_str())
                .unwrap_or("FULL");
            let revoked_or_denied =
                access.eq_ignore_ascii_case("REVOKED") || access.eq_ignore_ascii_case("DENIED");
            let partial = access.eq_ignore_ascii_case("PARTIAL");

            let scan_rev = sdk.db().next_counter("local_scan_rev")?;
            let status_str = if revoked_or_denied { "paused" } else { "online" };
            sdk.db()
                .conn()
                .execute(
                    "INSERT INTO sources (source_id, space_id, kind, display_name, grant_ref, status, scan_rev)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
                     ON CONFLICT(source_id) DO UPDATE SET status=?6, scan_rev=?7",
                    rusqlite::params![
                        grant.source_id,
                        sdk.space_id(),
                        if grant.source_kind.is_empty() { "mobile_grant" } else { &grant.source_kind },
                        grant.display_name,
                        grant.grant_ref,
                        status_str,
                        scan_rev
                    ],
                )
                .map_err(pfs_catalog::map_sql_err)?;

            let granted_origins: std::collections::BTreeSet<String> = grant_val
                .get("grantedOriginIds")
                .or_else(|| grant_val.get("granted_origin_ids"))
                .and_then(|v| v.as_array())
                .map(|arr| {
                    arr.iter()
                        .filter_map(|x| x.as_str().map(str::to_string))
                        .collect()
                })
                .unwrap_or_default();

            let mut visible_count = 0usize;
            if let Some(arr) = params.get("observations").and_then(|v| v.as_array()) {
                for obs in arr {
                    let origin_id = obs
                        .get("originId")
                        .or_else(|| obs.get("origin_id"))
                        .and_then(|v| v.as_str())
                        .unwrap_or_default();
                    let incarnation = obs
                        .get("incarnation")
                        .and_then(|v| v.as_str())
                        .unwrap_or("v1");
                    let name = obs.get("name").and_then(|v| v.as_str()).unwrap_or("unnamed");
                    let kind = obs.get("kind").and_then(|v| v.as_str()).unwrap_or("file");
                    let size = obs
                        .get("sizeBytes")
                        .or_else(|| obs.get("size_bytes"))
                        .and_then(|v| v.as_i64())
                        .unwrap_or(0);
                    let mtime_ns = obs
                        .get("mtimeNs")
                        .or_else(|| obs.get("mtime_ns"))
                        .and_then(|v| v.as_i64())
                        .unwrap_or_else(|| {
                            obs.get("mtimeMs")
                                .or_else(|| obs.get("mtime_ms"))
                                .and_then(|v| v.as_i64())
                                .unwrap_or(0)
                                .saturating_mul(1_000_000)
                        });
                    let uri = obs
                        .get("contentUri")
                        .or_else(|| obs.get("content_uri"))
                        .and_then(|v| v.as_str())
                        .unwrap_or("");
                    if !origin_id.is_empty() {
                        sdk.db()
                            .conn()
                            .execute(
                                "INSERT INTO source_observations
                                 (source_id, origin_id, incarnation, asset_id, parent_origin_id, relative_path, name, kind, size_bytes, mtime_ns, file_id, content_state, observed_scan_rev)
                                 VALUES (?1, ?2, ?3, NULL, NULL, ?4, ?5, ?6, ?7, ?8, ?2, 'observed', ?9)
                                 ON CONFLICT(source_id, origin_id, incarnation) DO UPDATE SET
                                   name=?5, size_bytes=?7, mtime_ns=?8, content_state='observed', observed_scan_rev=?9",
                                rusqlite::params![grant.source_id, origin_id, incarnation, uri, name, kind, size, mtime_ns, scan_rev],
                            )
                            .map_err(pfs_catalog::map_sql_err)?;
                        visible_count += 1;
                    }
                }
            }

            // Compute hidden ungranted items on PARTIAL grants (NEVER delete — M01 `deletedCount = 0`).
            let mut hidden_ungranted_origins: Vec<String> = Vec::new();
            if partial {
                let mut stmt = sdk
                    .db()
                    .conn()
                    .prepare_cached(
                        "SELECT DISTINCT origin_id FROM source_observations WHERE source_id = ?1",
                    )
                    .map_err(pfs_catalog::map_sql_err)?;
                let all_origins: Vec<String> = stmt
                    .query_map(rusqlite::params![grant.source_id], |r| r.get(0))
                    .map_err(pfs_catalog::map_sql_err)?
                    .collect::<Result<Vec<_>, _>>()
                    .map_err(pfs_catalog::map_sql_err)?;
                for oid in all_origins {
                    if !granted_origins.contains(&oid) {
                        hidden_ungranted_origins.push(oid);
                    }
                }
            }

            // M01 invariant: revoked/denied grants pause all source jobs; partial narrowing pauses jobs
            // targeting ungranted origins; NEVER delete observations (`deletedCount = 0`).
            let mut paused_jobs = Vec::new();
            if revoked_or_denied || (partial && !hidden_ungranted_origins.is_empty()) {
                let jobs = sdk.jobs_list(Some(&[JobState::Queued, JobState::Running]))?;
                for j in jobs {
                    let belongs_to_source = j.dedup_key.contains(&grant.source_id)
                        || j.payload_json.contains(&grant.source_id);
                    if !belongs_to_source {
                        continue;
                    }
                    let should_pause = if revoked_or_denied {
                        true
                    } else {
                        hidden_ungranted_origins.iter().any(|oid| {
                            j.dedup_key.contains(oid) || j.payload_json.contains(oid)
                        })
                    };
                    if should_pause {
                        let _ = sdk.jobs_pause(&j.job_id, Some("permission_required"));
                        paused_jobs.push(j.job_id);
                    }
                }
            }
            Ok(json!({
                "sourceId": grant.source_id,
                "accessLevel": access.to_ascii_uppercase(),
                "visibleCount": visible_count,
                "hiddenUngrantedCount": hidden_ungranted_origins.len(),
                "pausedPermissionCount": paused_jobs.len(),
                "deletedCount": 0,
                "deduplicatedOverlapCount": 0,
                "needsReauthorization": revoked_or_denied || partial,
                "pausedJobIds": paused_jobs,
                "warnings": [],
            }))
        }

        "commands.reconcile_after_restart" => {
            let op_id = req_str(&params, "op_id")?;
            to_val(sdk.commands_get_receipt(op_id)?)
        }

        "commands.apply_terminal_receipt" => {
            let op_id = params
                .get("op_id")
                .or_else(|| params.get("opId"))
                .and_then(|v| v.as_str())
                .ok_or_else(|| PfsError::invalid("missing op_id in terminal receipt"))?;
            let status_raw = params
                .get("status")
                .and_then(|v| v.as_str())
                .ok_or_else(|| PfsError::invalid("missing required 'status' in terminal receipt"))?;
            let status_s = status_raw.to_ascii_lowercase();
            let status = pfs_model::OperationState::parse(&status_s)
                .ok_or_else(|| PfsError::invalid(format!("invalid status '{}'", status_raw)))?;
            let epoch = params
                .get("decision_epoch")
                .or_else(|| params.get("decisionEpoch"))
                .and_then(|v| v.as_str())
                .map(str::to_string);
            let seq = params
                .get("decision_seq")
                .or_else(|| params.get("decisionSeq"))
                .and_then(|v| v.as_i64());
            let source_raw = params
                .get("decision_source")
                .or_else(|| params.get("decisionSource"))
                .and_then(|v| v.as_str())
                .ok_or_else(|| {
                    PfsError::invalid("missing required 'decision_source' ('local' | 'publisher')")
                })?;
            let source = match source_raw.to_ascii_lowercase().as_str() {
                "local" => pfs_model::DecisionSource::Local,
                "publisher" => pfs_model::DecisionSource::Publisher,
                other => {
                    return Err(PfsError::invalid(format!(
                        "invalid decision_source '{}' (expected 'local' or 'publisher')",
                        other
                    )));
                }
            };
            let result_val: Value = params
                .get("result_json")
                .or_else(|| params.get("resultJson"))
                .and_then(|v| v.as_str())
                .and_then(|s| serde_json::from_str(s).ok())
                .unwrap_or_else(|| json!({}));
            let req_json: String = sdk
                .db()
                .conn()
                .query_row(
                    "SELECT request_json FROM operations WHERE op_id = ?1",
                    rusqlite::params![op_id],
                    |r| r.get(0),
                )
                .map_err(pfs_catalog::map_sql_err)?;
            let stored_cmd: OperationCommand = serde_json::from_str(&req_json)
                .map_err(|e| PfsError::integrity(format!("corrupt stored operation: {}", e)))?;
            let vc = pfs_commands::validate_and_normalize(&stored_cmd)?;
            if let Some(req_digest) = params
                .get("request_digest")
                .or_else(|| params.get("requestDigest"))
                .and_then(|v| v.as_str())
            {
                if req_digest != vc.request_digest {
                    return Err(PfsError::rev_conflict(
                        "terminal receipt request_digest does not match stored operation",
                    ));
                }
            }
            let tx = sdk
                .db_mut()
                .conn_mut()
                .transaction()
                .map_err(pfs_catalog::map_sql_err)?;
            pfs_commands::record_terminal_receipt_in_tx(
                &tx,
                &vc,
                status,
                source,
                epoch.as_deref(),
                seq,
                &result_val,
            )?;
            tx.commit().map_err(pfs_catalog::map_sql_err)?;
            to_val(sdk.commands_get_receipt(op_id)?)
        }

        "cache.evict" => Ok(json!({
            "evictedBytes": 0,
            "evictedCount": 0,
            "skippedReasons": [],
        })),

        "jobs.enqueue_collect" => {
            let import_id = params
                .get("import_id")
                .or_else(|| params.get("importId"))
                .and_then(|v| v.as_str())
                .ok_or_else(|| PfsError::invalid("missing import_id"))?;
            let source_id = params
                .get("source_id")
                .or_else(|| params.get("sourceId"))
                .and_then(|v| v.as_str())
                .unwrap_or("mobile");
            let origin_id = params
                .get("origin_id")
                .or_else(|| params.get("originId"))
                .and_then(|v| v.as_str())
                .unwrap_or(import_id);
            let input_rev = params
                .get("input_rev")
                .or_else(|| params.get("inputRev"))
                .and_then(|v| v.as_str())
                .unwrap_or("rev-0");
            let job_id = sdk.db().enqueue_job(
                "collect_upload",
                &format!("{}:{}", source_id, origin_id),
                None,
                None,
                input_rev,
                &params.to_string(),
            )?;
            to_val(sdk.jobs_observe(&job_id)?)
        }

        "jobs.claim_next" => {
            let worker_tag = req_str(&params, "worker_tag")?;
            let allowed: Option<Vec<String>> = params
                .get("allowed_kinds")
                .and_then(|v| v.as_array())
                .map(|a| {
                    a.iter()
                        .filter_map(|x| x.as_str().map(|s| s.to_ascii_lowercase()))
                        .collect()
                });
            let queued = sdk.jobs_list(Some(&[JobState::Queued]))?;
            for job in queued {
                if let Some(ref kinds) = allowed {
                    if !kinds.iter().any(|k| k == &job.kind.to_ascii_lowercase()) {
                        continue;
                    }
                }
                let cp = json!({"claimed_by": worker_tag, "claim_token": pfs_model::new_uuid()})
                    .to_string();
                sdk.db().update_job_state(&job.job_id, "running", Some(&cp))?;
                return to_val(sdk.jobs_observe(&job.job_id)?);
            }
            Ok(Value::Null)
        }

        "jobs.advance_checkpoint" => {
            let job_id = req_str(&params, "job_id")?;
            let claim_token = req_str(&params, "claim_token")?;
            let cp_val = params
                .get("checkpoint")
                .cloned()
                .ok_or_else(|| PfsError::invalid("missing checkpoint"))?;
            let (claimed_by, _) = verify_running_job_claim(sdk, job_id, claim_token)?;
            let merged = json!({
                "claim_token": claim_token,
                "claimed_by": claimed_by,
                "checkpoint": cp_val,
            })
            .to_string();
            sdk.db().update_job_state(job_id, "running", Some(&merged))?;
            to_val(sdk.jobs_observe(job_id)?)
        }

        "jobs.needs_review" => {
            let job_id = req_str(&params, "job_id")?;
            let cp = params
                .get("error")
                .map(|v| json!({"error": v}).to_string());
            sdk.db()
                .update_job_state(job_id, "needs_review", cp.as_deref())?;
            to_val(sdk.jobs_observe(job_id)?)
        }

        "jobs.complete" => {
            let job_id = req_str(&params, "job_id")?;
            let claim_token = req_str(&params, "claim_token")?;
            let receipt_val = params
                .get("receipt")
                .cloned()
                .ok_or_else(|| PfsError::invalid("missing receipt"))?;
            let (claimed_by, _) = verify_running_job_claim(sdk, job_id, claim_token)?;
            let merged = json!({
                "claim_token": claim_token,
                "claimed_by": claimed_by,
                "receipt": receipt_val,
            })
            .to_string();
            sdk.db().update_job_state(job_id, "done", Some(&merged))?;
            to_val(sdk.jobs_observe(job_id)?)
        }

        "jobs.resume_for_source" => {
            let source_id = req_str(&params, "source_id")?;
            let paused = sdk.jobs_list(Some(&[JobState::Paused]))?;
            let mut resumed = Vec::new();
            for j in paused {
                if j.dedup_key.contains(source_id) || j.payload_json.contains(source_id) {
                    resumed.push(sdk.jobs_resume(&j.job_id)?);
                }
            }
            to_val(resumed)
        }

        // Feature-gated high-privilege / desktop / publisher routes: explicitly return FEATURE_DISABLED when uncompiled.
        "vault.create" => {
            #[cfg(feature = "publisher")]
            {
                let vid = params
                    .get("vault_id")
                    .and_then(|v| v.as_str())
                    .map(str::to_string)
                    .unwrap_or_else(|| format!("vault-{}", pfs_model::new_uuid()));
                sdk.set_vault_id(&vid)?;
                Ok(json!({ "vault_id": vid, "space_id": sdk.space_id() }))
            }
            #[cfg(not(feature = "publisher"))]
            {
                Err(crate::feature_disabled("publisher", "vault.create"))
            }
        }
        "filing.dedup" => {
            let source_ids: Vec<String> = params
                .get("authorized_source_ids")
                .or_else(|| params.get("source_ids"))
                .and_then(|v| v.as_array())
                .map(|arr| {
                    arr.iter()
                        .filter_map(|x| x.as_str().map(str::to_string))
                        .collect()
                })
                .unwrap_or_default();
            let backup_roots: Vec<String> = params
                .get("backup_roots")
                .and_then(|v| v.as_array())
                .map(|arr| {
                    arr.iter()
                        .filter_map(|x| x.as_str().map(str::to_string))
                        .collect()
                })
                .unwrap_or_default();
            sdk.filing_dedup_report(&source_ids, &backup_roots)
        }
        "filing.execute" => {
            #[cfg(feature = "filing")]
            {
                let root_id = req_str(&params, "root_id")?;
                let rule_id = req_str(&params, "rule_id")?;
                let asset_id = req_str(&params, "asset_id")?;
                let fact_seq = params
                    .get("fact_seq")
                    .and_then(|v| v.as_i64())
                    .ok_or_else(|| PfsError::invalid("missing integer 'fact_seq'"))?;
                let source_path = std::path::PathBuf::from(req_str(&params, "source_path")?);
                let archive_root = std::path::PathBuf::from(req_str(&params, "archive_root")?);
                let filename = req_str(&params, "filename")?;
                let buckets: Vec<String> = params
                    .get("buckets")
                    .and_then(|v| v.as_array())
                    .map(|arr| {
                        arr.iter()
                            .filter_map(|x| x.as_str().map(str::to_string))
                            .collect()
                    })
                    .unwrap_or_default();
                let advance = params
                    .get("advance_cursor")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                sdk.filing_execute(
                    root_id,
                    rule_id,
                    asset_id,
                    fact_seq,
                    &source_path,
                    &archive_root,
                    filename,
                    &buckets,
                    advance,
                )
            }
            #[cfg(not(feature = "filing"))]
            {
                Err(crate::feature_disabled("filing", "filing.execute"))
            }
        }
        "publisher.status" => sdk.publisher_status_json(),
        "publisher.publish" => {
            let cmd = parse_operation_command(params)?;
            sdk.publisher_publish_command(&cmd)
        }
        "gc.sweep" => to_val(sdk.gc_sweep_after_restart()?),
        "platform.info" => to_val(pfs_platform::platform_info()),
        "platform.capabilities" => {
            let ctx: pfs_platform::NodeCapabilityContext =
                serde_json::from_value(params).map_err(|e| {
                    PfsError::invalid(format!("invalid platform.capabilities params: {}", e))
                })?;
            to_val(pfs_platform::compute_node_capabilities(&ctx))
        }
        "analyzers.run" => {
            #[cfg(feature = "filing")]
            {
                let asset_id = params
                    .get("asset_id")
                    .and_then(Value::as_str)
                    .ok_or_else(|| PfsError::invalid("analyzers.run requires 'asset_id'"))?;
                let file_path = params
                    .get("file_path")
                    .and_then(Value::as_str)
                    .ok_or_else(|| PfsError::invalid("analyzers.run requires 'file_path'"))?;
                let rev_id = params.get("revision_id").and_then(Value::as_str);
                let space_id = sdk.space_id().to_string();
                let report = pfs_analyzers::analyze_asset_file(
                    sdk.db_mut(),
                    &space_id,
                    asset_id,
                    rev_id,
                    std::path::Path::new(file_path),
                )?;
                to_val(report)
            }
            #[cfg(not(feature = "filing"))]
            {
                let _ = params;
                Err(crate::feature_disabled("filing", "analyzers.run"))
            }
        }

        other => Err(PfsError::new(
            ErrorCode::InvalidInput,
            format!("unknown FFI method '{}'", other),
            "Consult sdk/bindings/pfs.udl or sdk/bindings/pfs_sdk.h for supported methods.",
        )),
    }
}

fn to_val<T: Serialize>(v: T) -> PfsResult<Value> {
    serde_json::to_value(v).map_err(|e| {
        PfsError::new(
            ErrorCode::InternalError,
            format!("serialization error: {}", e),
            "Inspect response schema.",
        )
    })
}

fn req_str<'a>(params: &'a Value, key: &str) -> PfsResult<&'a str> {
    params
        .get(key)
        .and_then(|v| v.as_str())
        .ok_or_else(|| PfsError::invalid(format!("missing required string field '{}'", key)))
}

fn opt_str<'a>(params: &'a Value, key: &str) -> Option<&'a str> {
    params.get(key).and_then(|v| v.as_str())
}

fn verify_running_job_claim(
    sdk: &PfsSdk,
    job_id: &str,
    expected_claim_token: &str,
) -> PfsResult<(Option<String>, String)> {
    let cur = sdk.jobs_observe(job_id)?;
    if cur.state != JobState::Running {
        return Err(PfsError::rev_conflict(format!(
            "job '{}' is in state '{}' (expected 'running')",
            job_id,
            cur.state.as_str()
        )));
    }
    let cp_val: Value = cur
        .checkpoint_json
        .as_deref()
        .and_then(|s| serde_json::from_str(s).ok())
        .unwrap_or(Value::Null);
    let stored_token = cp_val
        .get("claim_token")
        .and_then(|v| v.as_str())
        .ok_or_else(|| {
            PfsError::rev_conflict(format!(
                "job '{}' has no active claim_token in checkpoint",
                job_id
            ))
        })?;
    if stored_token != expected_claim_token {
        return Err(PfsError::rev_conflict(format!(
            "claim_token mismatch for running job '{}'",
            job_id
        )));
    }
    let claimed_by = cp_val
        .get("claimed_by")
        .and_then(|v| v.as_str())
        .map(str::to_string);
    Ok((claimed_by, stored_token.to_string()))
}

/// Accept either a full `QueryAst` JSON or Android's simplified `QueryRule` JSON.
fn parse_rule_or_ast(val: Option<&Value>) -> PfsResult<QueryAst> {
    let v = val.ok_or_else(|| PfsError::invalid("missing 'rule' query object"))?;
    if v.get("where").is_some() {
        return serde_json::from_value::<QueryAst>(v.clone())
            .map_err(|e| PfsError::invalid(format!("invalid QueryAst: {}", e)));
    }
    // Translate simplified Mobile QueryRule { queryText, dimensionFilters } -> QueryAst.
    let mut clauses = Vec::new();
    if let Some(q) = v
        .get("queryText")
        .or_else(|| v.get("query_text"))
        .and_then(|x| x.as_str())
        .filter(|s| !s.trim().is_empty())
    {
        clauses.push(QueryNode::Predicate(QueryPredicate {
            field: "core.title".into(),
            op: QueryPredicateOp::Text,
            value: Value::String(q.to_string()),
        }));
    }
    if let Some(map) = v
        .get("dimensionFilters")
        .or_else(|| v.get("dimension_filters"))
        .and_then(|x| x.as_object())
    {
        for (dim, dv) in map {
            if let Some(s) = dv.as_str() {
                if s == "__unknown__" {
                    clauses.push(QueryNode::Predicate(QueryPredicate {
                        field: dim.clone(),
                        op: QueryPredicateOp::IsUnknown,
                        value: Value::Bool(true),
                    }));
                } else {
                    clauses.push(QueryNode::Predicate(QueryPredicate {
                        field: dim.clone(),
                        op: QueryPredicateOp::Eq,
                        value: Value::String(s.to_string()),
                    }));
                }
            }
        }
    }
    let filter = if clauses.is_empty() {
        QueryNode::Predicate(QueryPredicate {
            field: "core.kind".into(),
            op: QueryPredicateOp::Exists,
            value: Value::Bool(true),
        })
    } else if clauses.len() == 1 {
        clauses.pop().unwrap()
    } else {
        QueryNode::All(clauses)
    };
    Ok(QueryAst {
        schema: 1,
        scope: QueryScope::All,
        filter,
        calendar: None,
        group_by: vec![],
        order: vec![("changed_seq".into(), "desc".into())],
    })
}

/// Accept both Rust snake_case `OperationCommand` and Kotlin camelCase `OperationCommand`.
fn parse_operation_command(val: Value) -> PfsResult<OperationCommand> {
    if let Ok(cmd) = serde_json::from_value::<OperationCommand>(val.clone()) {
        return Ok(cmd);
    }
    let get_s = |snake: &str, camel: &str| -> PfsResult<String> {
        val.get(snake)
            .or_else(|| val.get(camel))
            .and_then(|v| v.as_str())
            .map(str::to_string)
            .ok_or_else(|| PfsError::invalid(format!("missing command field '{}'", snake)))
    };
    let get_opt_i64 = |snake: &str, camel: &str| -> Option<i64> {
        val.get(snake)
            .or_else(|| val.get(camel))
            .and_then(|v| v.as_i64())
    };
    let payload: Value = if let Some(p) = val.get("payload") {
        p.clone()
    } else if let Some(ps) = val
        .get("payloadJson")
        .or_else(|| val.get("payload_json"))
        .and_then(|v| v.as_str())
    {
        serde_json::from_str(ps)
            .map_err(|e| PfsError::invalid(format!("invalid payloadJson: {}", e)))?
    } else {
        json!({})
    };
    Ok(OperationCommand {
        op_id: get_s("op_id", "opId")?,
        space_id: get_s("space_id", "spaceId")?,
        actor_device: get_s("actor_device", "actorDevice")?,
        command_schema: val
            .get("command_schema")
            .or_else(|| val.get("commandSchema"))
            .and_then(|v| v.as_u64())
            .unwrap_or(2) as u32,
        entity: get_s("entity", "entity")?,
        entity_id: get_s("entity_id", "entityId")?,
        kind: get_s("kind", "kind")?,
        base_rev: get_opt_i64("base_rev", "baseRev"),
        expected_name_rev: get_opt_i64("expected_name_rev", "expectedNameRev"),
        expected_parent_rev: get_opt_i64("expected_parent_rev", "expectedParentRev"),
        payload_schema: val
            .get("payload_schema")
            .or_else(|| val.get("payloadSchema"))
            .and_then(|v| v.as_u64())
            .unwrap_or(2) as u32,
        payload,
    })
}

fn into_c_string(s: String) -> *mut c_char {
    let clean = s.replace('\0', "\\u0000");
    CString::new(clean)
        .unwrap_or_else(|_| CString::new("{\"error\":{\"code\":\"INTERNAL_ERROR\"}}").unwrap())
        .into_raw()
}

/// Open a new SDK handle from an `SdkConfig` JSON string.
/// Returns NULL on error (use `pfs_ffi_describe_static` or open with valid JSON).
///
/// # Safety
/// `config_json` must be a valid NUL-terminated UTF-8 string (or NULL for default in-memory config).
#[no_mangle]
pub unsafe extern "C" fn pfs_sdk_open(config_json: *const c_char) -> *mut PfsSdkHandle {
    let res = catch_unwind(|| {
        let cfg = if config_json.is_null() {
            SdkConfig::in_memory("default", "ffi-device")
        } else {
            let Ok(raw) = CStr::from_ptr(config_json).to_str() else {
                return None;
            };
            serde_json::from_str::<SdkConfig>(raw).ok()?
        };
        PfsSdk::open_with_config(cfg).ok().map(|sdk| Box::new(PfsSdkHandle { sdk }))
    });
    match res {
        Ok(Some(boxed)) => Box::into_raw(boxed),
        _ => std::ptr::null_mut(),
    }
}

/// Close and free an SDK handle. Safe to call with NULL.
///
/// # Safety
/// `handle` must be either NULL or a pointer previously returned by `pfs_sdk_open` and not yet freed.
#[no_mangle]
pub unsafe extern "C" fn pfs_sdk_close(handle: *mut PfsSdkHandle) {
    if !handle.is_null() {
        let _ = catch_unwind(AssertUnwindSafe(|| {
            drop(Box::from_raw(handle));
        }));
    }
}

/// Invoke any SDK method using JSON envelope `{"ok": ...}` / `{"error": PfsError}`.
/// Caller MUST release the returned string via `pfs_ffi_free_string`.
///
/// # Safety
/// `handle` must be a valid non-null pointer from `pfs_sdk_open`.
/// `method` and `request_json` must be valid NUL-terminated UTF-8 C strings.
#[no_mangle]
pub unsafe extern "C" fn pfs_ffi_invoke(
    handle: *mut PfsSdkHandle,
    method: *const c_char,
    request_json: *const c_char,
) -> *mut c_char {
    let res = catch_unwind(AssertUnwindSafe(|| {
        if handle.is_null() {
            return encode_err(PfsError::invalid("null PfsSdkHandle passed to pfs_ffi_invoke"));
        }
        if method.is_null() {
            return encode_err(PfsError::invalid("null method name passed to pfs_ffi_invoke"));
        }
        let method_str = match CStr::from_ptr(method).to_str() {
            Ok(s) => s,
            Err(_) => {
                return encode_err(PfsError::invalid("method name is not valid UTF-8"));
            }
        };
        let req_str = if request_json.is_null() {
            "{}"
        } else {
            match CStr::from_ptr(request_json).to_str() {
                Ok(s) => s,
                Err(_) => {
                    return encode_err(PfsError::invalid("request_json is not valid UTF-8"));
                }
            }
        };
        let sdk = &mut (*handle).sdk;
        dispatch_json(sdk, method_str, req_str)
    }));
    match res {
        Ok(out) => into_c_string(out),
        Err(_) => into_c_string(encode_err(PfsError::new(
            ErrorCode::InternalError,
            "panic intercepted at FFI boundary",
            "Report issue and check input parameters.",
        ))),
    }
}

/// Query static compiled SDK versions and features without opening a catalog.
/// Caller MUST release the returned string via `pfs_ffi_free_string`.
#[no_mangle]
pub extern "C" fn pfs_ffi_describe_static() -> *mut c_char {
    let v = PfsSdk::describe_static();
    let mobile_scope = json!({
        "vaultCreation": false,
        "hardlinkOps": cfg!(feature = "filing"),
        "authoritativePublisher": cfg!(feature = "publisher"),
        "remoteGc": cfg!(feature = "publisher"),
    });
    let payload = json!({
        "sdk_api": v.sdk_api,
        "sdkApi": v.sdk_api,
        "plugin_api": v.plugin_api,
        "pluginApi": v.plugin_api,
        "db_schema_version": v.db_schema_version,
        "dbSchemaVersion": v.db_schema_version,
        "vault_format_version": v.vault_format_version,
        "vaultFormatVersion": v.vault_format_version,
        "command_schema_min_read": v.command_schema_min_read,
        "commandSchemaMinRead": v.command_schema_min_read,
        "command_schema_max_write": v.command_schema_max_write,
        "commandSchemaMaxWrite": v.command_schema_max_write,
        "enabled_features": v.enabled_features,
        "enabledFeatures": v.enabled_features,
        "mobileScope": mobile_scope,
        "mobile_scope": mobile_scope,
    });
    into_c_string(encode_ok(&payload))
}

/// Free a string previously returned by `pfs_ffi_invoke` or `pfs_ffi_describe_static`.
/// Safe to call with NULL.
///
/// # Safety
/// `ptr` must be NULL or a pointer previously allocated by `pfs_ffi_invoke` / `pfs_ffi_describe_static`.
#[no_mangle]
pub unsafe extern "C" fn pfs_ffi_free_string(ptr: *mut c_char) {
    if !ptr.is_null() {
        let _ = catch_unwind(AssertUnwindSafe(|| {
            drop(CString::from_raw(ptr));
        }));
    }
}
