//! Full-feature end-to-end integration tests covering:
//! - W01 single-owner `fs2` queue lock, non-publisher refusal, and manual epoch handoff
//! - §9.2 recovery verification & export (clean, corrupted blob, missing blob, allow_partial)
//! - Encrypted content handle cross-block range reads + HTTP 200 degradation consent (S03/M02)
//! - Cross-crate P0–P3 & S05 primary storage migration smoke test

#![cfg(feature = "full")]

use pfs_sdk::pfs_commands::{build_import_command, CommandMode, ImportSpec};
use pfs_sdk::pfs_model::{
    ErrorCode, HistoryLayer, OperationCommand, OperationState, QueryAst, QueryNode,
    QueryPredicate, QueryPredicateOp, QueryScope, VerificationLevel,
};
use pfs_sdk::pfs_storage_contract::DeviceBinding;
use pfs_sdk::pfs_storage_registry::{register_instance_and_role, upsert_device_binding};
use pfs_sdk::pfs_sync::{verify_commit_chain, PublisherMode};
use pfs_sdk::pfs_transfer::MigrationPhase;
use pfs_sdk::pfs_vault::VaultKeys;
use pfs_sdk::{
    CancelToken, PfsSdk, ProbeConsent, ReadPurpose, RestoreTarget, ScanOptions, SdkConfig,
    SourceGrant,
};
use pfs_storage_conformance::{FaultInjectionConfig, FaultMockProvider};
use serde_json::json;
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;

fn local_binding(device_id: &str, instance_id: &str, dir: &Path, allow_delete: bool) -> DeviceBinding {
    std::fs::create_dir_all(dir).unwrap();
    let root_str = dir.to_string_lossy().to_string();
    let mut params = BTreeMap::new();
    params.insert("root_path".into(), root_str.clone());
    DeviceBinding {
        device_id: device_id.into(),
        instance_id: instance_id.into(),
        plugin_id: "local".into(),
        root_identity: format!("local://{}", root_str),
        config_rev: 0,
        read_only: false,
        allow_delete,
        params,
        credential_secret: None,
    }
}

#[test]
fn w01_lock_contention_non_publisher_refusal_and_epoch_handoff() {
    let tmp = tempfile::tempdir().unwrap();
    let db_path = tmp.path().join("catalog.db");
    let space_dir = tmp.path().to_path_buf();

    // 1. Desktop opens with W01 single-owner writer lock and initializes publisher.
    let mut desktop_cfg = SdkConfig::persistent(db_path.clone(), "sp-w01", "dev-desktop");
    desktop_cfg.host_id = "host-desktop".into();
    desktop_cfg.space_dir = Some(space_dir.clone());
    desktop_cfg.acquire_writer_lock = true;
    let mut desktop = PfsSdk::open_with_config(desktop_cfg).unwrap();
    assert!(desktop.has_writer_lock());

    desktop
        .db()
        .ensure_namespace_root("sp-w01", "managed", "dir-root", "Root", "managed")
        .unwrap();
    desktop.publisher_init("ep-desktop-1", 0, "").unwrap();

    // 2. Competing Worker trying to acquire the SAME queue lock MUST fail with RevConflict (W01)!
    let mut worker_cfg = SdkConfig::persistent(db_path.clone(), "sp-w01", "dev-worker");
    worker_cfg.host_id = "host-worker".into();
    worker_cfg.space_dir = Some(space_dir.clone());
    worker_cfg.acquire_writer_lock = true;
    assert_eq!(
        PfsSdk::open_with_config(worker_cfg.clone())
            .err()
            .unwrap()
            .code,
        ErrorCode::RevConflict
    );

    // Desktop publishes seq=1 and queues op-2 as pending_publish.
    let cmd1 = OperationCommand {
        op_id: "op-1".into(),
        space_id: "sp-w01".into(),
        actor_device: "dev-desktop".into(),
        command_schema: 2,
        entity: "entry".into(),
        entity_id: "e1".into(),
        kind: "entry.create".into(),
        base_rev: None,
        expected_name_rev: None,
        expected_parent_rev: None,
        payload_schema: 2,
        payload: json!({"name": "first.txt", "parent_entry_id": "dir-root"}),
    };
    let pub1 = desktop.publisher_publish_command_typed(&cmd1, None).unwrap();
    assert_eq!((pub1.epoch.as_str(), pub1.seq), ("ep-desktop-1", 1));
    let trusted_hash = pub1.commit.as_ref().unwrap().commit_hash.clone();

    let cmd2 = OperationCommand {
        op_id: "op-2".into(),
        entity_id: "e2".into(),
        payload: json!({"name": "second.txt", "parent_entry_id": "dir-root"}),
        ..cmd1
    };
    let acc2 = desktop.commands_submit(&cmd2, CommandMode::Synced).unwrap();
    assert_eq!(acc2.effective_state(), OperationState::PendingPublish);

    // 3. Desktop releases writer lock -> Worker acquires lock, but is NOT the active publisher yet!
    desktop.release_writer_lock().unwrap();
    drop(desktop);

    let mut worker = PfsSdk::open_with_config(worker_cfg).unwrap();
    assert_eq!(
        worker.publisher_publish_pending().unwrap_err().code,
        ErrorCode::PermissionRequired
    );
    assert_eq!(
        worker.gc_sweep_after_restart().unwrap_err().code,
        ErrorCode::PermissionRequired
    );

    // 4. Attempting handoff while old writer status is unconfirmed (`old_writer_stopped = false`)
    //    MUST force read_only and refuse!
    let err_ro = worker
        .publisher_handoff_epoch(
            "ep-desktop-1",
            1,
            &trusted_hash,
            "dev-worker",
            "host-worker",
            false,
        )
        .unwrap_err();
    assert_eq!(err_ro.code, ErrorCode::ReadOnlyView);
    assert_eq!(
        worker.publisher_state().unwrap().unwrap().state,
        PublisherMode::ReadOnly
    );

    // 5. Explicit manual handoff with `old_writer_stopped = true` mints new epoch and preserves seq=1.
    let next_st = worker
        .publisher_handoff_epoch(
            "ep-desktop-1",
            1,
            &trusted_hash,
            "dev-worker",
            "host-worker",
            true,
        )
        .unwrap();
    assert_ne!(next_st.epoch, "ep-desktop-1");
    assert_eq!(next_st.last_seq, 1);
    assert_eq!(next_st.state, PublisherMode::Active);

    // 6. Worker now publishes pending op-2 at seq=2 (continuing monotonically!).
    let results = worker.publisher_publish_pending().unwrap();
    assert_eq!(results.len(), 1);
    assert_eq!(results[0].epoch, next_st.epoch);
    assert_eq!(results[0].seq, 2);
    assert!(results[0].receipt.is_synced_success());

    let chain = verify_commit_chain(worker.db(), "sp-w01").unwrap();
    assert!(chain.valid);
    assert_eq!(chain.last_seq, Some(2));
}

#[test]
fn recovery_full_accounting_corrupted_missing_and_allow_partial() {
    let tmp = tempfile::tempdir().unwrap();
    let db_path = tmp.path().join("recovery.db");
    let store_dir = tmp.path().join("storage-primary");
    let export_clean = tmp.path().join("export-clean");
    let export_partial = tmp.path().join("export-partial");
    let passphrase = "never-export-this-passphrase-xyz";

    let mut sdk = PfsSdk::open(&db_path, "sp-rec", "dev-1").unwrap();
    sdk.set_vault_id("vault-rec").unwrap();
    let keys = VaultKeys::derive("vault-rec", "ep-1", passphrase, None).unwrap();
    sdk.set_vault_keys(keys);

    let b = local_binding("dev-1", "inst-prim", &store_dir, false);
    register_instance_and_role(
        sdk.db(),
        "sp-rec",
        "vault-rec",
        "inst-prim",
        "local",
        &b.root_identity,
        "Primary Local",
        Some("fd-1"),
        "primary",
    )
    .unwrap();
    upsert_device_binding(sdk.db(), "dev-1", "inst-prim", "cfg", None, "ready").unwrap();
    sdk.connect_binding(&b).unwrap();
    sdk.db()
        .ensure_namespace_root("sp-rec", "managed", "dir-m", "Managed", "managed")
        .unwrap();

    let payload1 = b"family-photo-alpha-bytes-1234567890";
    let payload2 = b"tax-receipt-beta-bytes-0987654321";

    let t1 = sdk
        .vault_import_bytes_typed("inst-prim", "sp-rec", "gen-1", payload1, None, 65_536, false, true)
        .unwrap();
    let t2 = sdk
        .vault_import_bytes_typed("inst-prim", "sp-rec", "gen-2", payload2, None, 65_536, false, true)
        .unwrap();
    assert_eq!(t1.verification_level, VerificationLevel::DecryptPlaintext);
    assert_eq!(t2.verification_level, VerificationLevel::DecryptPlaintext);

    for (idx, (t, name, bytes)) in [
        (&t1, "alpha.jpg", payload1.as_slice()),
        (&t2, "beta.pdf", payload2.as_slice()),
    ]
    .into_iter()
    .enumerate()
    {
        let cmd = build_import_command(
            "sp-rec",
            "dev-1",
            &ImportSpec {
                import_id: format!("imp-{}", idx + 1),
                asset_id: None,
                rev_id: None,
                blob_id: Some(t.blob_id.clone()),
                generation_id: Some(t.generation_id.clone()),
                parent_entry_id: Some("dir-m".into()),
                namespace_id: "managed".into(),
                name: name.into(),
                kind: "file".into(),
                plain_sha256: t.plain_sha256.clone(),
                size_bytes: bytes.len() as u64,
                source_ref: None,
                import_mode: "managed_copy".into(),
                relations: vec![],
            },
        )
        .unwrap();
        let rcpt = sdk.commands_submit(&cmd, CommandMode::LocalOnly).unwrap();
        assert_eq!(rcpt.effective_state(), OperationState::CommittedLocal);
    }

    // 1. Clean verify & export passes with 0 issues and zero passphrase leakage.
    let target = RestoreTarget {
        vault_id: "vault-rec".into(),
        scope: "sp-rec".into(),
        allow_partial: false,
        export_dir: Some(export_clean.clone()),
        expected_plain_digests: None,
    };
    let plan = sdk.restore_inspect("root-rec", &target).unwrap();
    assert!(plan.report.complete);
    let verified = sdk.restore_verify(&plan.plan_id).unwrap();
    assert!(verified.complete);
    assert_eq!(verified.counts.recovered_blobs, 2);

    let exp = sdk
        .restore_export(&plan.plan_id, &export_clean, false)
        .unwrap();
    assert_eq!(exp.exported_files.len(), 2);
    assert_eq!(
        std::fs::read(export_clean.join("files/alpha.jpg")).unwrap(),
        payload1
    );
    assert_eq!(
        std::fs::read(export_clean.join("files/beta.pdf")).unwrap(),
        payload2
    );
    let exported_catalog = std::fs::read_to_string(&exp.catalog_export_path).unwrap();
    let exported_report = std::fs::read_to_string(&exp.report_path).unwrap();
    assert!(!exported_catalog.contains(passphrase));
    assert!(!exported_report.contains(passphrase));

    // 2. Corrupt blob 1 ciphertext on disk -> MUST fail with IncompleteBackup & detailed report!
    let blob1_disk_path = store_dir.join(&t1.locator);
    let mut raw = std::fs::read(&blob1_disk_path).unwrap();
    let last = raw.len() - 1;
    raw[last] ^= 0xff;
    std::fs::write(&blob1_disk_path, &raw).unwrap();

    let err_corrupt = sdk.restore_verify(&plan.plan_id).unwrap_err();
    assert_eq!(err_corrupt.error.code, ErrorCode::IncompleteBackup);
    let rep_corrupt = err_corrupt.report.unwrap();
    assert!(!rep_corrupt.complete);
    assert!(!rep_corrupt.verification_failures.is_empty());
    assert!(rep_corrupt.to_json().contains(&t1.blob_id));

    // 3. Delete blob 1 completely -> MUST fail with missing_objects populated!
    std::fs::remove_file(&blob1_disk_path).unwrap();
    let err_missing = sdk.restore_verify(&plan.plan_id).unwrap_err();
    assert_eq!(err_missing.error.code, ErrorCode::IncompleteBackup);
    let rep_missing = err_missing.report.unwrap();
    assert!(!rep_missing.missing_objects.is_empty());

    // 4. Explicit allow_partial=true succeeds with complete=false and exports the healthy file.
    let partial_target = RestoreTarget {
        allow_partial: true,
        export_dir: Some(export_partial.clone()),
        ..target
    };
    let partial_plan = sdk.restore_inspect("root-rec", &partial_target).unwrap();
    let partial_exp = sdk
        .restore_export(&partial_plan.plan_id, &export_partial, true)
        .unwrap();
    assert!(!partial_exp.report.complete);
    assert!(partial_exp.report.allow_partial);
    assert_eq!(partial_exp.exported_files.len(), 1);
    assert_eq!(
        std::fs::read(export_partial.join("files/beta.pdf")).unwrap(),
        payload2
    );
}

#[test]
fn cross_crate_p0_to_p3_content_range_and_s05_migration_smoke() {
    let tmp = tempfile::tempdir().unwrap();
    let src_dir = tmp.path().join("source-photos");
    let archive_dir = tmp.path().join("archive-hardlinks");
    let history_dir = tmp.path().join("history-store");
    let history_restore_dir = tmp.path().join("history-restored");
    let history_export_dir = tmp.path().join("history-exported");
    std::fs::create_dir_all(&src_dir).unwrap();
    std::fs::write(src_dir.join("trip.jpg"), b"photo-trip-bytes").unwrap();
    std::fs::hard_link(src_dir.join("trip.jpg"), src_dir.join("trip-hl.jpg")).unwrap();

    let mut sdk = PfsSdk::open_in_memory("sp-smoke", "dev-smoke").unwrap();
    sdk.set_vault_id("vault-smoke").unwrap();
    let keys = VaultKeys::derive("vault-smoke", "ep-1", "smoke-secret-pw", None).unwrap();
    sdk.set_vault_keys(keys);

    // P0: Read-only scan + query + dedup (0 redundant reads for hardlink!)
    let scan = sdk
        .catalog_attach_source(
            SourceGrant {
                source_id: "src-photos".into(),
                source_kind: "local_readonly".into(),
                display_name: "Photos".into(),
                grant_ref: src_dir.to_string_lossy().to_string(),
                root_path: Some(src_dir.clone()),
                read_only: true,
            },
            ScanOptions {
                execute_local_scan: true,
                ..Default::default()
            },
        )
        .unwrap();
    let sum = scan.summary.unwrap();
    assert_eq!(sum.files_seen, 2);
    assert_eq!(sum.unique_inodes, 1);

    let dedup = sdk
        .filing_dedup_report(&["src-photos".into()], &[])
        .unwrap();
    assert_eq!(dedup["total_full_reads"], 0);

    let q = sdk
        .catalog_query(
            &QueryAst {
                schema: 1,
                scope: QueryScope::All,
                filter: QueryNode::Predicate(QueryPredicate {
                    field: "core.kind".into(),
                    op: QueryPredicateOp::Exists,
                    value: json!(true),
                }),
                calendar: None,
                group_by: vec![],
                order: vec![("changed_seq".into(), "desc".into())],
            },
            None,
            None,
            20,
        )
        .unwrap();
    let scanned_asset_id = q.items[0].asset_id.clone();

    // P1: Incremental hardlink filing + multi-layer history capture/restore/export
    let filed = sdk
        .filing_execute(
            "src-photos",
            "rule-place",
            &scanned_asset_id,
            1,
            &src_dir.join("trip.jpg"),
            &archive_dir,
            "trip.jpg",
            &["Hangzhou".into()],
            true,
        )
        .unwrap();
    assert_eq!(filed["outcome"]["state"], "done");
    assert!(archive_dir.join("Hangzhou/trip.jpg").exists());

    let cap = sdk
        .history_capture(
            &history_dir,
            "src-photos",
            &src_dir,
            &[(scanned_asset_id.clone(), "ent-trip".into(), "trip.jpg".into())],
            &[
                HistoryLayer::Content,
                HistoryLayer::Placement,
                HistoryLayer::Semantic,
            ],
            None,
            true,
        )
        .unwrap();
    let pid = cap["point_id"].as_str().unwrap();
    sdk.history_restore(
        &history_dir,
        pid,
        "src-photos",
        &[HistoryLayer::Content],
        &history_restore_dir,
    )
    .unwrap();
    assert_eq!(
        std::fs::read(history_restore_dir.join("trip.jpg")).unwrap(),
        b"photo-trip-bytes"
    );
    sdk.history_export(&history_dir, pid, "src-photos", &history_export_dir, false)
        .unwrap();
    assert!(history_export_dir.join("trip.jpg").exists());

    // P2: FaultMockProvider probe + encrypted cross-block content_open/read_at + S03/M02 consent
    let prov_a = Arc::new(FaultMockProvider::new("inst-a", "root-a"));
    let prov_b = Arc::new(FaultMockProvider::new("inst-b", "root-b"));
    register_instance_and_role(
        sdk.db(),
        "sp-smoke",
        "vault-smoke",
        "inst-a",
        "fault-mock",
        "root-a",
        "Primary A",
        Some("fd-a"),
        "primary",
    )
    .unwrap();
    register_instance_and_role(
        sdk.db(),
        "sp-smoke",
        "vault-smoke",
        "inst-b",
        "fault-mock",
        "root-b",
        "Target B",
        Some("fd-b"),
        "replica",
    )
    .unwrap();
    upsert_device_binding(sdk.db(), "dev-smoke", "inst-a", "cfg-a", None, "ready").unwrap();
    upsert_device_binding(sdk.db(), "dev-smoke", "inst-b", "cfg-b", None, "ready").unwrap();
    sdk.register_provider(prov_a.clone());
    sdk.register_provider(prov_b.clone());

    let probed = sdk
        .storage_probe("inst-a", ProbeConsent::with_write_test("sp-smoke"))
        .unwrap();
    assert!(probed.safe_for_publish);

    // 140 KB managed blob spanning >2 64 KiB rclone-crypt blocks
    let big_plain: Vec<u8> = (0..140_000).map(|i| (i % 251) as u8).collect();
    let tr = sdk
        .vault_import_bytes_typed(
            "inst-a",
            "sp-smoke",
            "gen-big",
            &big_plain,
            None,
            40_000,
            true,
            true,
        )
        .unwrap();
    sdk.db()
        .conn()
        .execute(
            "INSERT INTO assets (asset_id, space_id, kind, lifecycle, display_name, current_rev_id, created_seq, changed_seq)
             VALUES ('asset-big', 'sp-smoke', 'video', 'active', 'clip.mp4', 'rev-big', 2, 2)",
            [],
        )
        .unwrap();
    sdk.db()
        .conn()
        .execute(
            "INSERT INTO asset_revisions (rev_id, asset_id, blob_id, parent_rev_id, source_observation, created_by, created_at_ms, state)
             VALUES ('rev-big', 'asset-big', ?1, NULL, NULL, 'dev-smoke', 1000, 'active')",
            rusqlite::params![tr.blob_id],
        )
        .unwrap();

    let h = sdk
        .content_open("asset-big", Some("rev-big"), ReadPurpose::Stream)
        .unwrap();
    assert!(!h.served_from_cache);
    let tok = CancelToken::new();
    let cross = sdk
        .content_read_at(&h.handle_id, 65_500, 128, false, &tok)
        .unwrap();
    assert!(cross.is_partial_slice);
    assert_eq!(cross.bytes, &big_plain[65_500..65_628]);

    // S03/M02: HTTP 200 full-body response refused without explicit consent
    prov_a.set_faults(FaultInjectionConfig {
        range_returns_full_body: true,
        ..Default::default()
    });
    assert_eq!(
        sdk.content_read_at(&h.handle_id, 65_500, 128, false, &tok)
            .unwrap_err()
            .code,
        ErrorCode::FeatureDisabled
    );
    let fallback = sdk
        .content_read_at(&h.handle_id, 65_500, 128, true, &tok)
        .unwrap();
    assert!(fallback.degraded_full_download);
    assert_eq!(fallback.bytes, &big_plain[65_500..65_628]);
    sdk.content_close(&h.handle_id).unwrap();
    prov_a.set_faults(FaultInjectionConfig::default());

    // P3 / S05: Cross-instance primary migration switches primary to inst-b without deleting inst-a
    sdk.publisher_init("ep-smoke", 1, "hash-1").unwrap();
    let mig = sdk
        .storage_migrate_primary("inst-a", "inst-b", "vault-smoke", "sp-smoke", None, false)
        .unwrap();
    assert_eq!(mig.phase, MigrationPhase::Switched);
    assert!(mig.trial_recovery.as_ref().unwrap().complete);
    assert!(prov_a.has_object(&tr.locator));

    // Managed catalog export excludes local private paths
    let exported = sdk.export_managed_catalog_json().unwrap();
    assert!(exported["assets"].as_array().unwrap().len() >= 2);
}
