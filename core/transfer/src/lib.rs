//! Staging, resumable upload/download orchestration, `VerificationLevel` progression,
//! source-release safety gate (§7.3), cross-instance primary storage migration (§15.1 / S05),
//! and complete recovery verification (§9.2).

pub mod migration;
pub mod orchestrator;
pub mod recovery;
pub mod safety;
pub mod staging;

pub use migration::{
    migrate_primary_storage, rollback_migration_role, CopiedGenRecord, MigrationPhase,
    MigrationReport,
};
pub use orchestrator::{
    download_blob_range_or_full, upload_blob_resumable, verify_replica, DownloadResult,
    ReplicaVerification, TransferCheckpoint, TransferContext, TransferResult,
    DEFAULT_MULTIPART_SIZE,
};
pub use recovery::{
    inspect_recovery, verify_recovery, RecoveryCounts, RecoveryIncompleteError, RecoveryItemIssue,
    RecoveryReport,
};
pub use safety::{
    can_evict_local_cache, evaluate_source_release, SourceReleaseAction, SourceReleaseDecision,
    SourceReleaseRequest,
};
pub use staging::{
    object_locator, parse_nonce0_hex, resume_upload_from_offset, StagedObject, StagingArea,
};

#[cfg(test)]
mod tests {
    use super::*;
    use pfs_catalog::CatalogDb;
    use pfs_model::{sha256_hex, ErrorCode, VerificationLevel};
    use pfs_storage_conformance::{FaultInjectionConfig, FaultMockProvider};
    use pfs_storage_contract::{CreatePolicy, StorageProvider, StorageTarget};
    use pfs_sync::{init_publisher, record_independent_backup};
    use pfs_vault::VaultKeys;
    use std::collections::BTreeMap;
    use std::sync::Arc;

    fn test_keys() -> VaultKeys {
        VaultKeys::derive("v1", "ep-1", "correct-horse-battery-staple", None).unwrap()
    }

    fn setup_db() -> CatalogDb {
        let db = CatalogDb::open_in_memory().unwrap();
        db.ensure_space("sp1", Some("v1")).unwrap();
        db.conn()
            .execute(
                "INSERT INTO storage_instances (instance_id, space_id, plugin_id, root_identity, display_name, failure_domain, state)
                 VALUES ('inst-a', 'sp1', 'fault-mock', 'root-a', 'Primary A', 'fd-a', 'active')",
                [],
            )
            .unwrap();
        db.conn()
            .execute(
                "INSERT INTO storage_roles (space_id, vault_id, instance_id, role) VALUES ('sp1', 'v1', 'inst-a', 'primary')",
                [],
            )
            .unwrap();
        db.conn()
            .execute(
                "INSERT INTO storage_instances (instance_id, space_id, plugin_id, root_identity, display_name, failure_domain, state)
                 VALUES ('inst-b', 'sp1', 'fault-mock', 'root-b', 'Target B', 'fd-b', 'active')",
                [],
            )
            .unwrap();
        db.conn()
            .execute(
                "INSERT INTO storage_bindings (device_id, instance_id, config_ref, credential_ref, config_rev, state)
                 VALUES ('dev1', 'inst-a', 'cfg-a', NULL, 0, 'ready')",
                [],
            )
            .unwrap();
        db.conn()
            .execute(
                "INSERT INTO storage_bindings (device_id, instance_id, config_ref, credential_ref, config_rev, state)
                 VALUES ('dev1', 'inst-b', 'cfg-b', NULL, 0, 'ready')",
                [],
            )
            .unwrap();
        db
    }

    fn ctx(scope: &str) -> TransferContext {
        TransferContext {
            space_id: "sp1".into(),
            scope: scope.into(),
            device_id: "dev1".into(),
            binding_rev: 0,
            failure_domain: Some("fd-a".into()),
        }
    }

    #[test]
    fn resumable_multipart_upload_and_source_change_detection_and_range_consent() {
        let db = setup_db();
        let keys = test_keys();
        let provider = FaultMockProvider::new("inst-a", "root-a");
        let tmp = tempfile::tempdir().unwrap();
        let staging = StagingArea::new(tmp.path().join("stage")).unwrap();

        // 150 KB plaintext crosses 64 KB rclone-crypt block boundary.
        let plaintext: Vec<u8> = (0..150_000).map(|i| (i % 251) as u8).collect();
        let res = upload_blob_resumable(
            &db,
            &ctx("sp1"),
            &provider,
            &keys,
            &staging,
            "gen-mp-1",
            &plaintext,
            None,
            40_000, // forces multipart upload across 4 parts
            true,
            true,
        )
        .unwrap();
        assert_eq!(res.verification_level, VerificationLevel::DecryptPlaintext);
        assert!(res.conditional_enforced);

        // Re-running with same source bytes is idempotent from Done job.
        let res_dup = upload_blob_resumable(
            &db,
            &ctx("sp1"),
            &provider,
            &keys,
            &staging,
            "gen-mp-1",
            &plaintext,
            None,
            40_000,
            true,
            true,
        )
        .unwrap();
        assert_eq!(res_dup.job_id, res.job_id);
        assert_eq!(res_dup.cipher_sha256, res.cipher_sha256);

        // True cross-block range read (block 1 -> block 2!).
        let target = StorageTarget {
            instance_id: "inst-a".into(),
            scope: "sp1".into(),
            locator: res.locator.clone(),
            expected_version: res.target_version.clone(),
        };
        let n0 = parse_nonce0_hex(&res.nonce0_hex).unwrap();
        let slice = download_blob_range_or_full(
            &provider,
            &keys,
            &target,
            &n0,
            res.cipher_size,
            65_500,
            128,
            false,
        )
        .unwrap();
        assert!(!slice.degraded_full_download);
        assert_eq!(slice.bytes, plaintext[65_500..65_628]);

        // S03/M02: Range returning full body MUST error without user consent!
        provider.set_faults(FaultInjectionConfig {
            range_returns_full_body: true,
            ..Default::default()
        });
        let err = download_blob_range_or_full(
            &provider,
            &keys,
            &target,
            &n0,
            res.cipher_size,
            65_500,
            128,
            false,
        )
        .unwrap_err();
        assert_eq!(err.code, ErrorCode::FeatureDisabled);

        // With explicit consent, full download fallback succeeds and flags degradation.
        let fallback = download_blob_range_or_full(
            &provider,
            &keys,
            &target,
            &n0,
            res.cipher_size,
            65_500,
            128,
            true,
        )
        .unwrap();
        assert!(fallback.degraded_full_download);
        assert_eq!(fallback.bytes, plaintext[65_500..65_628]);

        // Source-change detection during resume of an incomplete checkpoint (§7.4.4).
        let p_in = b"original-bytes-for-resume";
        let (staged, _) = staging.stage_encrypted(&keys, "gen-chg", p_in, None).unwrap();
        let cp = TransferCheckpoint {
            instance_id: "inst-a".into(),
            root_identity: "root-a".into(),
            blob_id: staged.blob_id.clone(),
            generation_id: "gen-chg".into(),
            locator: object_locator("sp1", &staged.blob_id, "gen-chg"),
            plain_sha256: staged.plain_sha256.clone(),
            plain_size: staged.plain_size,
            nonce0_hex: staged.nonce0_hex.clone(),
            cipher_size: staged.cipher_size,
            cipher_sha256: staged.cipher_sha256.clone(),
            upload_session: None,
            confirmed_offset: 0,
            confirmed_parts: vec![],
            target_version: None,
            verification_level: VerificationLevel::Unverified,
            conditional_enforced: false,
            warnings: vec![],
        };
        let modified = b"modified-bytes-for-resume";
        // Enqueue checkpoint under same dedup_key manually, then test mismatch check.
        let mod_blob = keys.compute_blob_id(modified);
        let dedup_mod = format!("inst-a:{}:gen-chg", mod_blob);
        let jid = db
            .enqueue_job(
                "upload_blob",
                &dedup_mod,
                Some("inst-a"),
                Some(0),
                &sha256_hex(modified),
                "{}",
            )
            .unwrap();
        db.update_job_state(
            &jid,
            "paused",
            Some(&pfs_model::canonical_json(&cp)),
        )
        .unwrap();
        let chg_err = upload_blob_resumable(
            &db,
            &ctx("sp1"),
            &provider,
            &keys,
            &staging,
            "gen-chg",
            modified,
            None,
            40_000,
            false,
            true,
        )
        .unwrap_err();
        assert_eq!(chg_err.code, ErrorCode::RevConflict);
    }

    #[test]
    fn source_release_safety_gate_enforces_all_requirements() {
        let db = setup_db();
        let keys = test_keys();
        let prim = FaultMockProvider::new("inst-a", "root-a");
        let backup = FaultMockProvider::new("inst-b", "root-b");
        let tmp = tempfile::tempdir().unwrap();
        let staging = StagingArea::new(tmp.path().join("stage")).unwrap();

        let plain = b"important-family-photo";
        let plain_sha = sha256_hex(plain);
        // Upload primary with ONLY destination_cipher_readback first!
        let res = upload_blob_resumable(
            &db,
            &ctx("sp1"),
            &prim,
            &keys,
            &staging,
            "gen-sr-1",
            plain,
            None,
            DEFAULT_MULTIPART_SIZE,
            false,
            false,
        )
        .unwrap();
        assert_eq!(
            res.verification_level,
            VerificationLevel::DestinationCipherReadback
        );

        db.conn()
            .execute(
                "INSERT INTO assets (asset_id, space_id, kind, lifecycle, display_name, current_rev_id, created_seq, changed_seq)
                 VALUES ('a1', 'sp1', 'image', 'active', 'photo.jpg', 'r1', 1, 1)",
                [],
            )
            .unwrap();
        db.conn()
            .execute(
                "INSERT INTO asset_revisions (rev_id, asset_id, blob_id, parent_rev_id, source_observation, created_by, created_at_ms, state)
                 VALUES ('r1', 'a1', ?1, NULL, NULL, 'dev1', 1000, 'active')",
                [&res.blob_id],
            )
            .unwrap();

        let req = SourceReleaseRequest {
            space_id: "sp1".into(),
            asset_id: "a1".into(),
            rev_id: "r1".into(),
            blob_id: res.blob_id.clone(),
            generation_id: "gen-sr-1".into(),
            local_plain_sha256: plain_sha.clone(),
            expected_plain_sha256: plain_sha,
            user_confirmed: true,
            recovery_drill_verified: true,
            supports_system_trash: true,
            is_readonly_observed_source: false,
        };

        // Blocked: primary only at destination_cipher_readback & no independent backup!
        let d1 = evaluate_source_release(&db, &req).unwrap();
        assert!(!d1.allowed);
        assert!(d1.blocking_reasons.len() >= 2);

        // Upgrade primary to decrypt_plaintext.
        let n0 = parse_nonce0_hex(&res.nonce0_hex).unwrap();
        verify_replica(
            &db,
            &prim,
            &keys,
            &res.blob_id,
            "gen-sr-1",
            &StorageTarget {
                instance_id: "inst-a".into(),
                scope: "sp1".into(),
                locator: res.locator.clone(),
                expected_version: res.target_version.clone(),
            },
            res.cipher_size,
            &res.cipher_sha256,
            &n0,
            Some(&res.plain_sha256),
            VerificationLevel::DecryptPlaintext,
        )
        .unwrap();

        // Still blocked: missing independent backup!
        assert!(!evaluate_source_release(&db, &req).unwrap().allowed);

        // Register inst-b as backup role (distinct root & distinct failure_domain 'fd-b').
        db.conn()
            .execute(
                "INSERT INTO storage_roles (space_id, vault_id, instance_id, role) VALUES ('sp1', 'v1', 'inst-b', 'backup')",
                [],
            )
            .unwrap();
        let ct = prim
            .read(&StorageTarget {
                instance_id: "inst-a".into(),
                scope: "sp1".into(),
                locator: res.locator.clone(),
                expected_version: res.target_version.clone(),
            })
            .unwrap();
        let bwe = backup
            .upload(
                &StorageTarget {
                    instance_id: "inst-b".into(),
                    scope: "sp1".into(),
                    locator: res.locator.clone(),
                    expected_version: None,
                },
                &ct,
                CreatePolicy::CreateNewOnly,
            )
            .unwrap();
        db.conn()
            .execute(
                "INSERT INTO object_replicas (blob_id, generation_id, instance_id, locator, target_version, verification_level, status, cipher_digest, verified_at_ms, failure_domain)
                 VALUES (?1, 'gen-sr-1', 'inst-b', ?2, ?3, 'destination_cipher_readback', 'healthy', ?4, 1000, 'fd-b')",
                rusqlite::params![res.blob_id, res.locator, bwe.version_id.unwrap(), res.cipher_sha256],
            )
            .unwrap();
        record_independent_backup(
            &db,
            "bk-1",
            "sp1",
            "snapshot",
            "inst-b",
            "snap-1",
            "ep-1",
            1,
            "h1",
            &serde_json::json!({"blobs": [res.blob_id], "generations": ["gen-sr-1"]}).to_string(),
            true,
        )
        .unwrap();

        // Now allowed -> MoveToSystemTrash!
        let d_ok = evaluate_source_release(&db, &req).unwrap();
        assert!(d_ok.allowed);
        assert_eq!(d_ok.action, Some(SourceReleaseAction::MoveToSystemTrash));

        // Without system trash -> ManualGuidanceOnly!
        let mut req_manual = req.clone();
        req_manual.supports_system_trash = false;
        assert_eq!(
            evaluate_source_release(&db, &req_manual).unwrap().action,
            Some(SourceReleaseAction::ManualGuidanceOnly)
        );

        // Read-only observed source -> ALWAYS blocked!
        let mut req_ro = req;
        req_ro.is_readonly_observed_source = true;
        assert!(!evaluate_source_release(&db, &req_ro).unwrap().allowed);

        // Cache eviction safety helper.
        assert!(can_evict_local_cache(false, false, false, false, true));
        assert!(!can_evict_local_cache(true, false, false, false, true));
        assert!(!can_evict_local_cache(false, false, false, true, true));
        assert!(!can_evict_local_cache(false, false, false, false, false));
    }

    #[test]
    fn s05_cross_instance_migration_faults_and_complete_recovery_verifier() {
        let mut db = setup_db();
        init_publisher(&db, "sp1", "dev1", "host1", "ep-1", 1, "hash-1").unwrap();
        let keys = test_keys();
        let src = Arc::new(FaultMockProvider::new("inst-a", "root-a"));
        let dst = Arc::new(FaultMockProvider::new("inst-b", "root-b"));
        let tmp = tempfile::tempdir().unwrap();
        let staging = StagingArea::new(tmp.path().join("stage")).unwrap();

        let p1 = b"migration-blob-one";
        let p2 = b"migration-blob-two";
        let r1 = upload_blob_resumable(&db, &ctx("sp1"), src.as_ref(), &keys, &staging, "g1", p1, None, DEFAULT_MULTIPART_SIZE, false, true).unwrap();
        let r2 = upload_blob_resumable(&db, &ctx("sp1"), src.as_ref(), &keys, &staging, "g2", p2, None, DEFAULT_MULTIPART_SIZE, false, true).unwrap();

        db.conn().execute("INSERT INTO assets VALUES ('a1','sp1','file','active','one.bin','rv1',1,1)", []).unwrap();
        db.conn().execute("INSERT INTO asset_revisions VALUES ('rv1','a1',?1,NULL,NULL,'dev1',1000,'active')", [&r1.blob_id]).unwrap();
        db.conn().execute("INSERT INTO assets VALUES ('a2','sp1','file','active','two.bin','rv2',2,2)", []).unwrap();
        db.conn().execute("INSERT INTO asset_revisions VALUES ('rv2','a2',?1,NULL,NULL,'dev1',1000,'active')", [&r2.blob_id]).unwrap();

        // 1. Crash mid-copy -> source MUST remain primary!
        assert!(migrate_primary_storage(&mut db, &keys, src.clone(), dst.clone(), "sp1", "v1", "sp1", Some(1), false).is_err());
        let prim_after_mid: String = db.conn().query_row("SELECT instance_id FROM storage_roles WHERE role='primary'", [], |r| r.get(0)).unwrap();
        assert_eq!(prim_after_mid, "inst-a");

        // 2. Crash before switch -> source MUST remain primary!
        let dst2 = Arc::new(FaultMockProvider::new("inst-b", "root-b"));
        assert!(migrate_primary_storage(&mut db, &keys, src.clone(), dst2.clone(), "sp1", "v1", "sp1", None, true).is_err());
        let prim_after_pre: String = db.conn().query_row("SELECT instance_id FROM storage_roles WHERE role='primary'", [], |r| r.get(0)).unwrap();
        assert_eq!(prim_after_pre, "inst-a");

        // 3. Full migration -> target becomes primary, source stays replica (objects NOT deleted)!
        let dst3 = Arc::new(FaultMockProvider::new("inst-b", "root-b"));
        let mig = migrate_primary_storage(&mut db, &keys, src.clone(), dst3.clone(), "sp1", "v1", "sp1", None, false).unwrap();
        assert_eq!(mig.phase, MigrationPhase::Switched);
        assert!(mig.trial_recovery.as_ref().unwrap().complete);
        let prim_final: String = db.conn().query_row("SELECT instance_id FROM storage_roles WHERE role='primary'", [], |r| r.get(0)).unwrap();
        assert_eq!(prim_final, "inst-b");
        assert!(src.has_object(&r1.locator));
        assert!(src.has_object(&r2.locator));

        // 4. Advance publisher past switch_seq -> rollback_migration_role MUST refuse naive rollback!
        db.conn().execute("UPDATE publisher_state SET last_seq = 5 WHERE space_id = 'sp1'", []).unwrap();
        assert_eq!(rollback_migration_role(&mut db, &mig).unwrap_err().code, ErrorCode::RevConflict);

        // 5. Complete recovery verifier (§9.2): clean state (including 'online' scanned source) passes!
        db.conn().execute("INSERT INTO sources VALUES ('src-ok','sp1','local','Photos',NULL,'online',1,1000)", []).unwrap();
        let mut providers: BTreeMap<String, Arc<dyn StorageProvider>> = BTreeMap::new();
        providers.insert("inst-a".into(), src.clone());
        providers.insert("inst-b".into(), dst3.clone());
        let ok_rep = verify_recovery(&db, &keys, &providers, "sp1", "v1", "sp1", false, None).unwrap();
        assert!(ok_rep.complete);
        assert_eq!(ok_rep.counts.recovered_blobs, 2);
        assert!(ok_rep.disconnected_sources.is_empty());

        // 6. Corrupt one object on target AND remove from source AND insert unknown fact field ->
        //    allow_partial=false MUST return Err with detailed RecoveryReport!
        dst3.corrupt_object(&r1.locator, b"corrupted-bytes-xxxx".to_vec());
        src.remove_object_raw(&r1.locator);
        db.conn().execute("INSERT INTO facts VALUES ('f-unk','a1','rv1','custom.unknown_field','text','\"x\"','manual',1.0,'confirmed',NULL,1)", []).unwrap();

        let inc_err = verify_recovery(&db, &keys, &providers, "sp1", "v1", "sp1", false, None).unwrap_err();
        assert_eq!(inc_err.error.code, ErrorCode::IncompleteBackup);
        assert!(!inc_err.report.complete);
        assert!(!inc_err.report.missing_objects.is_empty());
        assert!(!inc_err.report.verification_failures.is_empty());
        assert_eq!(inc_err.report.unknown_fields.len(), 1);
        assert!(inc_err.report.to_json().contains(&r1.blob_id));
        assert!(inc_err.report.to_human_summary().contains("INCOMPLETE"));

        // allow_partial=true returns Ok with incomplete report & full缺件 manifest!
        let partial_rep = verify_recovery(&db, &keys, &providers, "sp1", "v1", "sp1", true, None).unwrap();
        assert!(!partial_rep.complete);
        assert!(partial_rep.allow_partial);
        assert_eq!(partial_rep.counts.recovered_blobs, 1);
        assert_eq!(partial_rep.counts.recovered_assets, 1);
    }

    #[test]
    fn s01_checkpoint_isolation_and_extra_recovery_and_resume_math_checks() {
        let db = setup_db();
        let keys = test_keys();
        let prov_b = FaultMockProvider::new("inst-b", "root-b");
        let tmp = tempfile::tempdir().unwrap();
        let staging = StagingArea::new(tmp.path().join("stage")).unwrap();

        // Resume math edge checks delegated to pfs-vault.
        let plain = b"0123456789abcdef";
        let (ct, n0, _) = keys.encrypt_object(plain);
        assert_eq!(
            resume_upload_from_offset(&keys, plain, n0, ct.len() as u64).unwrap(),
            pfs_vault::ResumeStep::VerifyReadback
        );
        assert!(resume_upload_from_offset(&keys, plain, n0, ct.len() as u64 + 1).is_err());

        // S01: checkpoint recorded for inst-a/root-a must be rejected on inst-b/root-b!
        let (staged, _) = staging.stage_encrypted(&keys, "gen-s01", plain, Some(n0)).unwrap();
        let cp = TransferCheckpoint {
            instance_id: "inst-a".into(),
            root_identity: "root-a".into(),
            blob_id: staged.blob_id.clone(),
            generation_id: "gen-s01".into(),
            locator: object_locator("sp1", &staged.blob_id, "gen-s01"),
            plain_sha256: staged.plain_sha256.clone(),
            plain_size: staged.plain_size,
            nonce0_hex: staged.nonce0_hex.clone(),
            cipher_size: staged.cipher_size,
            cipher_sha256: staged.cipher_sha256.clone(),
            upload_session: None,
            confirmed_offset: 0,
            confirmed_parts: vec![],
            target_version: None,
            verification_level: VerificationLevel::Unverified,
            conditional_enforced: false,
            warnings: vec![],
        };
        let dedup_b = format!("inst-b:{}:gen-s01", staged.blob_id);
        let jid = db
            .enqueue_job(
                "upload_blob",
                &dedup_b,
                Some("inst-b"),
                Some(0),
                &staged.plain_sha256,
                "{}",
            )
            .unwrap();
        db.update_job_state(&jid, "paused", Some(&pfs_model::canonical_json(&cp)))
            .unwrap();
        let err = upload_blob_resumable(
            &db,
            &ctx("sp1"),
            &prov_b,
            &keys,
            &staging,
            "gen-s01",
            plain,
            Some(n0),
            DEFAULT_MULTIPART_SIZE,
            false,
            true,
        )
        .unwrap_err();
        assert_eq!(err.code, ErrorCode::RevConflict);

        // Recovery verifier catches unresolved conflicts, disconnected sources, and duplicate locators.
        db.conn().execute("INSERT INTO sources VALUES ('src-off','sp1','local','USB',NULL,'offline',1,NULL)", []).unwrap();
        db.conn().execute(
            "INSERT INTO operations (op_id,space_id,actor_device,command_schema,payload_schema,entity,entity_id,kind,request_json,payload_json,state,terminal_source,applied_epoch,applied_seq)
             VALUES ('op-nr','sp1','d1',2,2,'entry','e1','entry.rename','{}','{}','needs_review',NULL,NULL,NULL)",
            [],
        ).unwrap();
        let inc = verify_recovery(&db, &keys, &BTreeMap::new(), "sp1", "v1", "sp1", false, None).unwrap_err();
        assert_eq!(inc.report.disconnected_sources.len(), 1);
        assert_eq!(inc.report.unresolved_conflicts.len(), 1);
    }
}
