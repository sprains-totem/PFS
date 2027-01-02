//! SDK01 feature-matrix integration tests.
//!
//! Compiles and passes under ALL Cargo feature profiles:
//! - `--no-default-features --features base`
//! - `--no-default-features --features vault`
//! - `--no-default-features --features vault,backup`
//! - `--features full` (default)

use pfs_sdk::ffi::{
    dispatch_json, pfs_ffi_describe_static, pfs_ffi_free_string, pfs_ffi_invoke, pfs_sdk_close,
    pfs_sdk_open,
};
use pfs_sdk::pfs_commands::CommandMode;
use pfs_sdk::pfs_model::{
    ErrorCode, JobState, OperationCommand, OperationState, QueryAst, QueryNode, QueryPredicate,
    QueryPredicateOp, QueryScope, DB_SCHEMA_VERSION, PLUGIN_API_VERSION, SDK_API_VERSION,
    VAULT_FORMAT_VERSION,
};
use pfs_sdk::{CancelToken, PfsSdk, ReadPurpose, ScanOptions, SdkConfig, SourceGrant};
#[cfg(not(feature = "vault"))]
use pfs_sdk::ProbeConsent;
#[cfg(not(feature = "backup"))]
use pfs_sdk::RestoreTarget;
use serde_json::{json, Value};
use std::ffi::{CStr, CString};

fn seed_common_catalog(sdk: &mut PfsSdk, local_file: &std::path::Path) {
    let dir = local_file.parent().unwrap();
    let fname = local_file.file_name().unwrap().to_string_lossy().to_string();
    sdk.db()
        .ensure_namespace_root("sp-sdk01", "managed", "dir-a", "DirA", "managed")
        .unwrap();
    sdk.db()
        .ensure_namespace_root("sp-sdk01", "managed", "dir-b", "DirB", "managed")
        .unwrap();
    sdk.db()
        .conn()
        .execute(
            "INSERT INTO sources (source_id, space_id, kind, display_name, grant_ref, status, scan_rev)
             VALUES ('src-1', 'sp-sdk01', 'local_readonly', 'LocalDir', ?1, 'online', 1)",
            rusqlite::params![dir.to_string_lossy().to_string()],
        )
        .unwrap();
    sdk.db()
        .conn()
        .execute(
            "INSERT INTO assets (asset_id, space_id, kind, lifecycle, display_name, current_rev_id, created_seq, changed_seq)
             VALUES ('asset-1', 'sp-sdk01', 'document', 'active', ?1, NULL, 1, 1)",
            rusqlite::params![fname],
        )
        .unwrap();
    sdk.db()
        .conn()
        .execute(
            "INSERT INTO entries (entry_id, space_id, parent_entry_id, asset_id, name, entry_kind, name_rev, parent_rev, lifecycle, namespace_id, name_key, origin)
             VALUES ('ent-1', 'sp-sdk01', 'dir-a', 'asset-1', ?1, 'file', 0, 0, 'active', 'managed', ?2, 'managed')",
            rusqlite::params![fname, pfs_sdk::pfs_model::normalize_name_key(&fname)],
        )
        .unwrap();
    sdk.db()
        .conn()
        .execute(
            "INSERT INTO source_observations (source_id, origin_id, incarnation, asset_id, parent_origin_id, relative_path, name, kind, size_bytes, mtime_ns, file_id, content_state, observed_scan_rev)
             VALUES ('src-1', 'orig-1', 'stable', 'asset-1', NULL, ?1, ?1, 'document', 32, 1000, 'f1', 'observed', 1)",
            rusqlite::params![fname],
        )
        .unwrap();
    sdk.db()
        .conn()
        .execute(
            "INSERT INTO facts (fact_id, asset_id, revision_id, field_key, value_type, value_json, source, confidence, override_state, analyzer_version, changed_seq)
             VALUES ('fact-1', 'asset-1', NULL, 'core.when', 'timestamp', '\"2026-05-15T00:00:00Z\"', 'manual', 1.0, 'confirmed', NULL, 1)",
            [],
        )
        .unwrap();
    sdk.db()
        .index_search_doc("sp-sdk01", "asset-1", &fname, "contract budget 2026")
        .unwrap();
}

#[test]
fn sdk01_describe_and_uncompiled_feature_gates() {
    #[allow(unused_mut)]
    let mut sdk = PfsSdk::open_in_memory("sp-sdk01", "dev-sdk01").unwrap();
    let v = sdk.describe();
    assert_eq!(v.sdk_api, SDK_API_VERSION);
    assert_eq!(v.plugin_api, PLUGIN_API_VERSION);
    assert_eq!(v.db_schema_version, DB_SCHEMA_VERSION);
    assert_eq!(v.vault_format_version, VAULT_FORMAT_VERSION);
    assert_eq!(v.command_schema_min_read, 1);
    assert_eq!(v.command_schema_max_write, 2);
    assert!(v.enabled_features.contains(&"base".to_string()));

    // Vault feature gating
    #[cfg(feature = "vault")]
    {
        assert!(v.enabled_features.contains(&"vault".to_string()));
        let plugins = sdk.storage_list_plugins().unwrap();
        let ids: Vec<&str> = plugins.iter().map(|p| p.plugin_id.as_str()).collect();
        assert!(ids.contains(&"local"));
        assert!(ids.contains(&"s3"));
        assert!(ids.contains(&"webdav"));
    }
    #[cfg(not(feature = "vault"))]
    {
        assert!(!v.enabled_features.contains(&"vault".to_string()));
        assert_eq!(
            sdk.storage_list_plugins().unwrap_err().code,
            ErrorCode::FeatureDisabled
        );
        assert_eq!(
            sdk.storage_probe("inst-1", ProbeConsent::read_only("sp-sdk01"))
                .unwrap_err()
                .code,
            ErrorCode::FeatureDisabled
        );
        assert_eq!(
            sdk.vault_import_bytes("inst-1", "sp-sdk01", "g1", b"abc", None, 4096, false, false)
                .unwrap_err()
                .code,
            ErrorCode::FeatureDisabled
        );
    }

    // Filing feature gating
    #[cfg(not(feature = "filing"))]
    {
        assert!(!v.enabled_features.contains(&"filing".to_string()));
        assert_eq!(
            sdk.filing_dedup_report(&["src-1".into()], &[])
                .unwrap_err()
                .code,
            ErrorCode::FeatureDisabled
        );
        let err = sdk
            .catalog_attach_source(
                SourceGrant {
                    source_id: "src-local".into(),
                    source_kind: "local_readonly".into(),
                    display_name: "Local".into(),
                    grant_ref: "/tmp".into(),
                    root_path: Some(std::path::PathBuf::from("/tmp")),
                    read_only: true,
                },
                ScanOptions {
                    execute_local_scan: true,
                    ..Default::default()
                },
            )
            .unwrap_err();
        assert_eq!(err.code, ErrorCode::FeatureDisabled);
    }

    // Publisher feature gating
    #[cfg(not(feature = "publisher"))]
    {
        assert!(!v.enabled_features.contains(&"publisher".to_string()));
        assert_eq!(
            sdk.publisher_status_json().unwrap_err().code,
            ErrorCode::FeatureDisabled
        );
        assert_eq!(
            sdk.gc_sweep_after_restart().unwrap_err().code,
            ErrorCode::FeatureDisabled
        );
    }

    // Backup feature gating
    #[cfg(not(feature = "backup"))]
    {
        assert!(!v.enabled_features.contains(&"backup".to_string()));
        let target = RestoreTarget {
            vault_id: "v1".into(),
            scope: "sp-sdk01".into(),
            allow_partial: false,
            export_dir: None,
            expected_plain_digests: None,
        };
        assert_eq!(
            sdk.restore_inspect("root-1", &target).unwrap_err().code,
            ErrorCode::FeatureDisabled
        );
        assert_eq!(
            sdk.restore_verify("rplan-none").unwrap_err().error.code,
            ErrorCode::FeatureDisabled
        );
    }
}

#[test]
fn sdk01_shared_query_commands_jobs_and_content_semantics() {
    let tmp = tempfile::tempdir().unwrap();
    let sample_path = tmp.path().join("contract.txt");
    let sample_bytes = b"0123456789abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ";
    std::fs::write(&sample_path, sample_bytes).unwrap();

    let mut sdk = PfsSdk::open_in_memory("sp-sdk01", "dev-sdk01").unwrap();
    seed_common_catalog(&mut sdk, &sample_path);

    // 1. list_children (root, managed, dir-a)
    let roots = sdk.catalog_list_children("root", None, 2).unwrap();
    assert_eq!(roots.items.len(), 2);
    assert!(roots.next_cursor.is_some());
    let roots_p2 = sdk
        .catalog_list_children("root", roots.next_cursor.as_deref(), 10)
        .unwrap();
    assert_eq!(roots_p2.items.len(), 3);

    let dir_a = sdk.catalog_list_children("dir-a", None, 50).unwrap();
    assert_eq!(dir_a.items.len(), 1);
    assert_eq!(dir_a.items[0].asset_id.as_deref(), Some("asset-1"));

    // 2. query, facets, explain, locations
    let ast = QueryAst {
        schema: 1,
        scope: QueryScope::All,
        filter: QueryNode::Predicate(QueryPredicate {
            field: "core.kind".into(),
            op: QueryPredicateOp::Eq,
            value: json!("document"),
        }),
        calendar: None,
        group_by: vec![],
        order: vec![("changed_seq".into(), "desc".into())],
    };
    let q = sdk.catalog_query(&ast, None, None, 20).unwrap();
    assert_eq!(q.items.len(), 1);
    assert_eq!(q.items[0].asset_id, "asset-1");

    let f = sdk.catalog_facets(&ast, "core.year", None, 20).unwrap();
    assert_eq!(f.items.len(), 1);
    assert_eq!(f.items[0].bucket_id, "2026");

    let ex = sdk
        .catalog_explain(None, "asset-1", q.anchor.as_ref(), Some(&ast))
        .unwrap();
    assert!(ex.matched);

    let locs = sdk.catalog_locations("asset-1").unwrap();
    assert_eq!(locs.known_entry_count, 1);
    assert!(locs.is_managed);

    // 3. Commands preview -> commit (R02a v1 move rejected; v2 rename succeeds; stale rev conflicts)
    let v1_move = OperationCommand {
        op_id: "op-v1-move".into(),
        space_id: "sp-sdk01".into(),
        actor_device: "dev-legacy".into(),
        command_schema: 1,
        entity: "entry".into(),
        entity_id: "ent-1".into(),
        kind: "entry.reparent".into(),
        base_rev: Some(0),
        expected_name_rev: None,
        expected_parent_rev: None,
        payload_schema: 1,
        payload: json!({"parent_entry_id": "dir-b"}),
    };
    assert_eq!(
        sdk.commands_preview(&v1_move, None, None).unwrap_err().code,
        ErrorCode::UnsupportedCommandSchema
    );

    let v2_rename = OperationCommand {
        op_id: "op-v2-ren".into(),
        space_id: "sp-sdk01".into(),
        actor_device: "dev-sdk01".into(),
        command_schema: 2,
        entity: "entry".into(),
        entity_id: "ent-1".into(),
        kind: "entry.rename".into(),
        base_rev: None,
        expected_name_rev: Some(0),
        expected_parent_rev: None,
        payload_schema: 2,
        payload: json!({"name": "contract-v2.txt"}),
    };
    let plan = sdk.commands_preview(&v2_rename, None, None).unwrap();
    assert!(!plan.has_blockers());
    let receipt = sdk
        .commands_commit(&plan.plan_id, "op-v2-ren", CommandMode::LocalOnly)
        .unwrap();
    assert_eq!(receipt.effective_state(), OperationState::CommittedLocal);

    // 4. Jobs attach_source -> observe / pause / resume / cancel
    let scan_job = sdk
        .catalog_attach_source(
            SourceGrant {
                source_id: "src-mobile-grant".into(),
                source_kind: "saf_tree".into(),
                display_name: "SAF Docs".into(),
                grant_ref: "content://saf/docs".into(),
                root_path: None,
                read_only: true,
            },
            ScanOptions::default(),
        )
        .unwrap();
    assert_eq!(scan_job.state, JobState::Queued);
    assert_eq!(sdk.jobs_observe(&scan_job.job_id).unwrap().state, JobState::Queued);
    assert_eq!(
        sdk.jobs_pause(&scan_job.job_id, Some("wait_for_wifi"))
            .unwrap()
            .state,
        JobState::Paused
    );
    assert_eq!(
        sdk.jobs_resume(&scan_job.job_id).unwrap().state,
        JobState::Queued
    );
    assert_eq!(
        sdk.jobs_cancel(&scan_job.job_id).unwrap().state,
        JobState::Cancelled
    );

    // 5. Content open / read_at / cancel / idempotent close
    let handle = sdk
        .content_open("asset-1", None, ReadPurpose::Preview)
        .unwrap();
    assert!(handle.served_from_cache);
    assert_eq!(handle.total_plain_bytes, sample_bytes.len() as u64);

    let ok_token = CancelToken::new();
    let slice = sdk
        .content_read_at(&handle.handle_id, 10, 16, false, &ok_token)
        .unwrap();
    assert_eq!(slice.bytes, &sample_bytes[10..26]);
    assert!(!slice.eof);

    let cancelled = CancelToken::new();
    cancelled.cancel();
    assert_eq!(
        sdk.content_read_at(&handle.handle_id, 0, 16, false, &cancelled)
            .unwrap_err()
            .code,
        ErrorCode::RetryLater
    );

    // Idempotent double close
    sdk.content_close(&handle.handle_id).unwrap();
    sdk.content_close(&handle.handle_id).unwrap();
    assert_eq!(
        sdk.content_read_at(&handle.handle_id, 0, 8, false, &ok_token)
            .unwrap_err()
            .code,
        ErrorCode::InvalidInput
    );
}

#[test]
fn sdk01_ffi_json_envelope_and_c_abi_roundtrip() {
    // 1. Static describe via C ABI
    unsafe {
        let raw_ptr = pfs_ffi_describe_static();
        assert!(!raw_ptr.is_null());
        let text = CStr::from_ptr(raw_ptr).to_str().unwrap().to_string();
        pfs_ffi_free_string(raw_ptr);
        let env: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(env["ok"]["sdk_api"], SDK_API_VERSION);
        assert_eq!(env["ok"]["sdkApi"], SDK_API_VERSION);
    }

    // 2. Open handle, invoke methods, verify {"ok"} & {"error": PfsError} envelopes
    let cfg = SdkConfig::in_memory("sp-ffi", "android-1");
    let cfg_c = CString::new(serde_json::to_string(&cfg).unwrap()).unwrap();
    unsafe {
        let handle = pfs_sdk_open(cfg_c.as_ptr());
        assert!(!handle.is_null());

        let m_desc = CString::new("sdk.describe").unwrap();
        let req_empty = CString::new("{}").unwrap();
        let out_ptr = pfs_ffi_invoke(handle, m_desc.as_ptr(), req_empty.as_ptr());
        let out_str = CStr::from_ptr(out_ptr).to_str().unwrap().to_string();
        pfs_ffi_free_string(out_ptr);
        let desc_env: Value = serde_json::from_str(&out_str).unwrap();
        assert!(desc_env.get("ok").is_some());
        assert!(desc_env.get("error").is_none());

        // Unknown method returns structured PfsError with BOTH snake_case & camelCase keys
        let m_bad = CString::new("nonexistent.method").unwrap();
        let err_ptr = pfs_ffi_invoke(handle, m_bad.as_ptr(), req_empty.as_ptr());
        let err_str = CStr::from_ptr(err_ptr).to_str().unwrap().to_string();
        pfs_ffi_free_string(err_ptr);
        let err_env: Value = serde_json::from_str(&err_str).unwrap();
        assert_eq!(err_env["error"]["code"], "INVALID_INPUT");
        assert!(err_env["error"]["next_step"].is_string());
        assert!(err_env["error"]["nextStep"].is_string());

        // Close & NULL-safety checks
        pfs_sdk_close(handle);
        pfs_sdk_close(std::ptr::null_mut());
        pfs_ffi_free_string(std::ptr::null_mut());
    }

    // 3. Direct Rust dispatch_json secret redaction check (§15)
    let mut sdk = PfsSdk::open_in_memory("sp-ffi", "android-1").unwrap();
    let resp = dispatch_json(
        &mut sdk,
        "unknown_authorization: Bearer super-secret-token-123",
        "{}",
    );
    assert!(!resp.contains("super-secret-token-123"));
    assert!(resp.contains("[REDACTED]"));
}

#[test]
fn sdk01_ffi_strict_receipt_job_claim_and_partial_grant_guards() {
    let mut sdk = PfsSdk::open_in_memory("sp-ffi-2", "android-2").unwrap();

    // 1. commands.apply_terminal_receipt MUST reject missing status or invalid decision_source!
    let r_no_status: Value = serde_json::from_str(&dispatch_json(
        &mut sdk,
        "commands.apply_terminal_receipt",
        &json!({"op_id": "op-x", "decision_source": "publisher"}).to_string(),
    ))
    .unwrap();
    assert_eq!(r_no_status["error"]["code"], "INVALID_INPUT");

    let r_bad_src: Value = serde_json::from_str(&dispatch_json(
        &mut sdk,
        "commands.apply_terminal_receipt",
        &json!({"op_id": "op-x", "status": "committed_remote", "decision_source": "mystery"}).to_string(),
    ))
    .unwrap();
    assert_eq!(r_bad_src["error"]["code"], "INVALID_INPUT");

    let r_no_src: Value = serde_json::from_str(&dispatch_json(
        &mut sdk,
        "commands.apply_terminal_receipt",
        &json!({"op_id": "op-x", "status": "committed_remote"}).to_string(),
    ))
    .unwrap();
    assert_eq!(r_no_src["error"]["code"], "INVALID_INPUT");

    // 2. jobs.claim_next + advance_checkpoint + complete strictly validate claim_token and 'running' state!
    let enq: Value = serde_json::from_str(&dispatch_json(
        &mut sdk,
        "jobs.enqueue_collect",
        &json!({
            "import_id": "imp-j1",
            "source_id": "src-m",
            "origin_id": "orig-1",
            "input_rev": "rev-1"
        })
        .to_string(),
    ))
    .unwrap();
    let job_id = enq["ok"]["job_id"].as_str().unwrap().to_string();

    // Advancing an unclaimed (queued) job MUST fail with REV_CONFLICT!
    let adv_unclaimed: Value = serde_json::from_str(&dispatch_json(
        &mut sdk,
        "jobs.advance_checkpoint",
        &json!({"job_id": job_id, "claim_token": "tok-fake", "checkpoint": {"confirmedCipherOffset": 10}}).to_string(),
    ))
    .unwrap();
    assert_eq!(adv_unclaimed["error"]["code"], "REV_CONFLICT");

    let claimed: Value = serde_json::from_str(&dispatch_json(
        &mut sdk,
        "jobs.claim_next",
        &json!({"worker_tag": "w-1", "allowed_kinds": ["collect_upload"]}).to_string(),
    ))
    .unwrap();
    let cp_str = claimed["ok"]["checkpoint_json"].as_str().unwrap();
    let cp_obj: Value = serde_json::from_str(cp_str).unwrap();
    let claim_token = cp_obj["claim_token"].as_str().unwrap().to_string();

    // Wrong claim_token MUST fail with REV_CONFLICT!
    let adv_wrong: Value = serde_json::from_str(&dispatch_json(
        &mut sdk,
        "jobs.advance_checkpoint",
        &json!({"job_id": job_id, "claim_token": "wrong-token", "checkpoint": {"confirmedCipherOffset": 50}}).to_string(),
    ))
    .unwrap();
    assert_eq!(adv_wrong["error"]["code"], "REV_CONFLICT");

    // Matching claim_token succeeds and preserves claim_token for subsequent complete!
    let adv_ok: Value = serde_json::from_str(&dispatch_json(
        &mut sdk,
        "jobs.advance_checkpoint",
        &json!({"job_id": job_id, "claim_token": claim_token, "checkpoint": {"confirmedCipherOffset": 50}}).to_string(),
    ))
    .unwrap();
    assert_eq!(adv_ok["ok"]["state"], "running");

    // Cancel the job -> subsequent jobs.complete with old claim_token MUST NOT resurrect/complete it!
    let _: Value = serde_json::from_str(&dispatch_json(
        &mut sdk,
        "jobs.cancel",
        &json!({"job_id": job_id}).to_string(),
    ))
    .unwrap();
    let comp_cancelled: Value = serde_json::from_str(&dispatch_json(
        &mut sdk,
        "jobs.complete",
        &json!({"job_id": job_id, "claim_token": claim_token, "receipt": {"ok": true}}).to_string(),
    ))
    .unwrap();
    assert_eq!(comp_cancelled["error"]["code"], "REV_CONFLICT");

    // 3. catalog.sync_source_observation preserves mtimeMs, counts hiddenUngrantedCount on PARTIAL
    //    narrowing, pauses only ungranted origin jobs, and keeps deletedCount == 0!
    let enq2: Value = serde_json::from_str(&dispatch_json(
        &mut sdk,
        "jobs.enqueue_collect",
        &json!({
            "import_id": "imp-j2",
            "source_id": "src-m",
            "origin_id": "orig-2",
            "input_rev": "rev-1"
        })
        .to_string(),
    ))
    .unwrap();
    let job2_id = enq2["ok"]["job_id"].as_str().unwrap().to_string();

    let sync_full: Value = serde_json::from_str(&dispatch_json(
        &mut sdk,
        "catalog.sync_source_observation",
        &json!({
            "grant": {
                "sourceId": "src-m",
                "kind": "MEDIA_STORE",
                "displayName": "Photos",
                "treeUriOrBucket": "media://photos",
                "accessLevel": "FULL",
                "grantedOriginIds": ["orig-1", "orig-2"]
            },
            "observations": [
                {"originId": "orig-1", "incarnation": "v1", "name": "a.jpg", "kind": "photo", "sizeBytes": 100, "mtimeMs": 1700000123, "contentUri": "content://1"},
                {"originId": "orig-2", "incarnation": "v1", "name": "b.jpg", "kind": "photo", "sizeBytes": 200, "mtimeMs": 1700000456, "contentUri": "content://2"}
            ]
        })
        .to_string(),
    ))
    .unwrap();
    assert_eq!(sync_full["ok"]["visibleCount"], 2);
    assert_eq!(sync_full["ok"]["deletedCount"], 0);

    let tracked: Value = serde_json::from_str(&dispatch_json(
        &mut sdk,
        "catalog.list_tracked_observations",
        &json!({"source_id": "src-m"}).to_string(),
    ))
    .unwrap();
    assert_eq!(tracked["ok"][0]["mtimeMs"], 1700000123);
    assert_eq!(tracked["ok"][1]["mtimeMs"], 1700000456);

    // Narrow to PARTIAL granting only orig-1 -> orig-2 is hiddenUngrantedCount=1, deletedCount=0, job2 paused!
    let sync_partial: Value = serde_json::from_str(&dispatch_json(
        &mut sdk,
        "catalog.sync_source_observation",
        &json!({
            "grant": {
                "sourceId": "src-m",
                "kind": "MEDIA_STORE",
                "displayName": "Photos",
                "treeUriOrBucket": "media://photos",
                "accessLevel": "PARTIAL",
                "grantedOriginIds": ["orig-1"]
            },
            "observations": [
                {"originId": "orig-1", "incarnation": "v1", "name": "a.jpg", "kind": "photo", "sizeBytes": 100, "mtimeMs": 1700000123, "contentUri": "content://1"}
            ]
        })
        .to_string(),
    ))
    .unwrap();
    assert_eq!(sync_partial["ok"]["hiddenUngrantedCount"], 1);
    assert_eq!(sync_partial["ok"]["deletedCount"], 0);
    assert_eq!(sync_partial["ok"]["pausedPermissionCount"], 1);
    assert_eq!(sdk.jobs_observe(&job2_id).unwrap().state, JobState::Paused);

    // 4. filing.dedup forwards authorized_source_ids (or returns FEATURE_DISABLED when filing off)
    let dedup_resp: Value = serde_json::from_str(&dispatch_json(
        &mut sdk,
        "filing.dedup",
        &json!({"authorized_source_ids": ["src-m"], "backup_roots": []}).to_string(),
    ))
    .unwrap();
    #[cfg(feature = "filing")]
    assert!(dedup_resp.get("ok").is_some());
    #[cfg(not(feature = "filing"))]
    assert_eq!(dedup_resp["error"]["code"], "FEATURE_DISABLED");
}

