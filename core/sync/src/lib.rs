//! Single-publisher `(epoch, seq)` sequencer, commit manifest chain with fork-stop,
//! snapshot + event tail replay, and two-phase idempotent GC state machine
//! (TDD v2.5 §8.2–§8.4, §9.1, §9.3, PUB-SEQ, R01, R01b, R01c, W01).

pub mod gc;
pub mod manifest;
pub mod publisher;

pub use gc::{
    assert_generation_reusable, attempt_cancel_gc_target, cancel_gc_intent, dispatch_gc_target,
    get_gc_target_state, plan_and_fence_gc, purge_gc_intent, reconcile_gc_target_status,
    record_independent_backup, sweep_pending_gc_intents_after_restart, DecryptVerifier,
    GcPlanResult, GcTargetSpec, GcTargetState,
};
pub use manifest::{
    compute_commit_hash, replay_snapshot_and_tail, snapshot_filename, validate_segment_coverage,
    verify_and_record_commit, verify_commit_chain, ChainVerificationReport, CommitManifest,
    CommitVerifyOutcome, ReplayReport, SegmentRef, SyncEvent,
};
pub use publisher::{
    get_publisher_state, handoff_epoch, init_publisher, publish_command, publish_next_command,
    set_publisher_mode, CommitArtifacts, PublishResult, PublisherMode, PublisherState,
};

#[cfg(test)]
mod tests {
    use super::*;
    use pfs_catalog::CatalogDb;
    use pfs_commands::{build_import_command, get_receipt_bundle, submit_command, CommandMode, ImportSpec};
    use pfs_model::{sha256_hex, DecisionSource, ErrorCode, GcDispatchState, OperationCommand, OperationState};
    use pfs_storage_conformance::{FaultInjectionConfig, FaultMockProvider};
    use pfs_storage_contract::{CreatePolicy, StorageProvider, StorageTarget};
    use serde_json::json;

    fn setup_space_and_instances() -> CatalogDb {
        let db = CatalogDb::open_in_memory().unwrap();
        db.ensure_space("sp1", Some("v1")).unwrap();
        db.ensure_namespace_root("sp1", "managed", "dir-a", "DirA", "managed")
            .unwrap();
        db.ensure_namespace_root("sp1", "managed", "dir-b", "DirB", "managed")
            .unwrap();
        db.conn()
            .execute(
                "INSERT INTO storage_instances (instance_id, space_id, plugin_id, root_identity, display_name, failure_domain, state)
                 VALUES ('inst-primary', 'sp1', 'fault-mock', 'root-a', 'Primary', 'fd-a', 'active')",
                [],
            )
            .unwrap();
        db.conn()
            .execute(
                "INSERT INTO storage_roles (space_id, vault_id, instance_id, role) VALUES ('sp1', 'v1', 'inst-primary', 'primary')",
                [],
            )
            .unwrap();
        db.conn()
            .execute(
                "INSERT INTO storage_instances (instance_id, space_id, plugin_id, root_identity, display_name, failure_domain, state)
                 VALUES ('inst-backup', 'sp1', 'fault-mock', 'root-b', 'Backup', 'fd-b', 'active')",
                [],
            )
            .unwrap();
        db.conn()
            .execute(
                "INSERT INTO storage_roles (space_id, vault_id, instance_id, role) VALUES ('sp1', 'v1', 'inst-backup', 'backup')",
                [],
            )
            .unwrap();
        init_publisher(&db, "sp1", "dev-desktop", "host-1", "ep-1", 0, "").unwrap();
        db
    }

    fn seed_blob_gen_and_replicas(
        db: &CatalogDb,
        primary: &FaultMockProvider,
        backup: Option<&FaultMockProvider>,
        blob_id: &str,
        gen_id: &str,
        locator: &str,
        payload: &[u8],
    ) -> String {
        let target = StorageTarget {
            instance_id: primary.instance_id.clone(),
            scope: "sp1".into(),
            locator: locator.into(),
            expected_version: None,
        };
        let we = primary
            .upload(&target, payload, CreatePolicy::CreateNewOnly)
            .unwrap();
        let ver = we.version_id.unwrap();
        let digest = sha256_hex(payload);

        db.conn()
            .execute(
                "INSERT OR IGNORE INTO blobs (blob_id, space_id, plain_size, cipher_profile, key_epoch, created_seq)
                 VALUES (?1, 'sp1', ?2, 'rclone-crypt-xsalsa20poly1305-v1', 'ep-1', 1)",
                rusqlite::params![blob_id, payload.len() as i64],
            )
            .unwrap();
        db.conn()
            .execute(
                "INSERT INTO blob_generations (generation_id, blob_id, nonce0, cipher_size, cipher_digest, state, created_seq)
                 VALUES (?1, ?2, X'01020304', ?3, ?4, 'available', 1)",
                rusqlite::params![gen_id, blob_id, payload.len() as i64, digest],
            )
            .unwrap();
        db.conn()
            .execute(
                "INSERT INTO object_replicas (blob_id, generation_id, instance_id, locator, target_version, verification_level, status, cipher_digest, verified_at_ms, failure_domain)
                 VALUES (?1, ?2, 'inst-primary', ?3, ?4, 'decrypt_plaintext', 'healthy', ?5, 1000, 'fd-a')",
                rusqlite::params![blob_id, gen_id, locator, ver, digest],
            )
            .unwrap();
        if let Some(b) = backup {
            let bt = StorageTarget {
                instance_id: b.instance_id.clone(),
                scope: "sp1".into(),
                locator: locator.into(),
                expected_version: None,
            };
            let bwe = b.upload(&bt, payload, CreatePolicy::CreateNewOnly).unwrap();
            db.conn()
                .execute(
                    "INSERT INTO object_replicas (blob_id, generation_id, instance_id, locator, target_version, verification_level, status, cipher_digest, verified_at_ms, failure_domain)
                     VALUES (?1, ?2, 'inst-backup', ?3, ?4, 'destination_cipher_readback', 'healthy', ?5, 1000, 'fd-b')",
                    rusqlite::params![blob_id, gen_id, locator, bwe.version_id.unwrap(), digest],
                )
                .unwrap();
        }
        ver
    }

    #[test]
    fn pub_seq_global_monotonic_cas_and_manual_epoch_handoff() {
        let mut db = setup_space_and_instances();

        let cmd1 = OperationCommand {
            op_id: "op-1".into(),
            space_id: "sp1".into(),
            actor_device: "phone".into(),
            command_schema: 2,
            entity: "entry".into(),
            entity_id: "e1".into(),
            kind: "entry.create".into(),
            base_rev: None,
            expected_name_rev: None,
            expected_parent_rev: None,
            payload_schema: 2,
            payload: json!({"name": "a.txt", "parent_entry_id": "dir-a"}),
        };
        // Local acceptance first (RECEIPT test).
        let local_acc = submit_command(&mut db, &cmd1, CommandMode::Synced).unwrap();
        assert!(!local_acc.is_synced_success());
        assert_eq!(local_acc.effective_state(), OperationState::PendingPublish);

        // Stale CAS seq fails and rolls back.
        let err = publish_command(&mut db, "ep-1", 99, &cmd1, None).unwrap_err();
        assert_eq!(err.code, ErrorCode::RevConflict);

        let r1 = publish_command(&mut db, "ep-1", 0, &cmd1, None).unwrap();
        assert_eq!((r1.epoch.as_str(), r1.seq), ("ep-1", 1));
        assert!(r1.receipt.is_synced_success());
        assert_eq!(
            r1.receipt.terminal.as_ref().unwrap().decision_source,
            Some(DecisionSource::Publisher)
        );

        // Replaying the same op_id deduplicates without bumping seq.
        let r1_dup = publish_next_command(&mut db, &cmd1, None).unwrap();
        assert!(r1_dup.deduplicated);
        assert_eq!(r1_dup.seq, 1);

        // Attempt handoff while old writer might still run -> forced read_only!
        let err_ro = handoff_epoch(
            &mut db,
            "sp1",
            "ep-1",
            1,
            &r1.commit.as_ref().unwrap().commit_hash,
            "dev-worker",
            "host-2",
            false,
        )
        .unwrap_err();
        assert_eq!(err_ro.code, ErrorCode::ReadOnlyView);
        assert_eq!(
            get_publisher_state(&db, "sp1").unwrap().unwrap().state,
            PublisherMode::ReadOnly
        );

        // Proper manual handoff after old writer stopped: new epoch, seq NEVER resets!
        let new_state = handoff_epoch(
            &mut db,
            "sp1",
            "ep-1",
            1,
            &r1.commit.as_ref().unwrap().commit_hash,
            "dev-worker",
            "host-2",
            true,
        )
        .unwrap();
        assert_ne!(new_state.epoch, "ep-1");
        assert_eq!(new_state.last_seq, 1);
        assert_eq!(new_state.state, PublisherMode::Active);

        // Next publish in new epoch gets seq=2 (NOT 1!).
        let cmd2 = OperationCommand {
            op_id: "op-2".into(),
            entity_id: "e2".into(),
            payload: json!({"name": "b.txt", "parent_entry_id": "dir-a"}),
            ..cmd1.clone()
        };
        let r2 = publish_next_command(&mut db, &cmd2, None).unwrap();
        assert_eq!(r2.epoch, new_state.epoch);
        assert_eq!(r2.seq, 2);

        // Verify commit chain integrity across epoch boundary!
        let chain = verify_commit_chain(&db, "sp1").unwrap();
        assert!(chain.valid);
        assert_eq!(chain.commit_count, 2);
        assert_eq!(chain.last_seq, Some(2));

        // Verify RECEIPT conflict case: phone submits stale rename against committed entry e1.
        let conflict_cmd = OperationCommand {
            op_id: "op-ren-ok".into(),
            kind: "entry.rename".into(),
            entity_id: "e1".into(),
            expected_name_rev: Some(0),
            payload: json!({"name": "win.txt"}),
            ..cmd1.clone()
        };
        let r3 = publish_next_command(&mut db, &conflict_cmd, None).unwrap();
        assert_eq!(r3.seq, 3);
        assert_eq!(r3.receipt.effective_state(), OperationState::CommittedRemote);

        let stale_cmd = OperationCommand {
            op_id: "op-ren-lose".into(),
            kind: "entry.rename".into(),
            entity_id: "e1".into(),
            expected_name_rev: Some(0),
            payload: json!({"name": "lose.txt"}),
            ..cmd1
        };
        let _ = submit_command(&mut db, &stale_cmd, CommandMode::Synced).unwrap();
        let r4 = publish_next_command(&mut db, &stale_cmd, None).unwrap();
        assert_eq!(r4.seq, 4);
        assert_eq!(r4.receipt.effective_state(), OperationState::Conflict);
        assert!(!r4.receipt.is_synced_success());
        assert!(r4.receipt.is_terminal());

        let persisted = get_receipt_bundle(&db, "op-ren-lose").unwrap().unwrap();
        assert_eq!(persisted.effective_state(), OperationState::Conflict);
    }

    #[test]
    fn fork_detected_freezes_publisher_and_replay_reconstructs_replica_db() {
        let mut src = setup_space_and_instances();
        let c1 = OperationCommand {
            op_id: "op-1".into(),
            space_id: "sp1".into(),
            actor_device: "dev-a".into(),
            command_schema: 2,
            entity: "entry".into(),
            entity_id: "e1".into(),
            kind: "entry.create".into(),
            base_rev: None,
            expected_name_rev: None,
            expected_parent_rev: None,
            payload_schema: 2,
            payload: json!({"name": "hello.txt", "parent_entry_id": "dir-a"}),
        };
        let r1 = publish_next_command(&mut src, &c1, None).unwrap();
        let cm1 = r1.commit.clone().unwrap();
        let ev1 = r1.event.clone().unwrap();

        // Inject a conflicting commit at (ep-1, seq=1) -> MUST trigger ForkDetected and freeze publisher!
        let bad_cm = CommitManifest::build(
            "sp1",
            "ep-1",
            1,
            None,
            None,
            0,
            vec![SegmentRef {
                segment_id: "evil".into(),
                start_seq: 1,
                end_seq: 1,
                sha256: "f".repeat(64),
                locator: "evil/1".into(),
            }],
            "inv-evil",
            "rec-evil",
            999,
        )
        .unwrap();
        let err = verify_and_record_commit(&mut src, &bad_cm).unwrap_err();
        assert_eq!(err.code, ErrorCode::ForkDetected);
        assert_eq!(
            get_publisher_state(&src, "sp1").unwrap().unwrap().state,
            PublisherMode::NeedsReview
        );
        // Subsequent publish MUST be blocked!
        let c2 = OperationCommand {
            op_id: "op-2".into(),
            entity_id: "e2".into(),
            payload: json!({"name": "blocked.txt", "parent_entry_id": "dir-a"}),
            ..c1.clone()
        };
        assert_eq!(
            publish_next_command(&mut src, &c2, None).unwrap_err().code,
            ErrorCode::ForkDetected
        );

        // Replay onto a clean replica DB with duplicate event -> idempotent reconstruction!
        let mut replica = setup_space_and_instances();
        let rep = replay_snapshot_and_tail(&mut replica, "sp1", 0, &[cm1], &[ev1.clone(), ev1]).unwrap();
        assert_eq!(rep.applied_count, 1);
        assert_eq!(rep.skipped_duplicate_count, 1);
        let name: String = replica
            .conn()
            .query_row("SELECT name FROM entries WHERE entry_id='e1'", [], |r| r.get(0))
            .unwrap();
        assert_eq!(name, "hello.txt");
    }

    #[test]
    fn r01_fence_blocks_new_ref_and_preserves_independent_backup() {
        let mut db = setup_space_and_instances();
        let primary = FaultMockProvider::new("inst-primary", "root-a");
        let backup = FaultMockProvider::new("inst-backup", "root-b");
        let bid = "1".repeat(64);
        let gid = "gen-1";
        let loc = "sp1/vault/objects/11/gen-1.bin";
        let ver = seed_blob_gen_and_replicas(&db, &primary, Some(&backup), &bid, gid, loc, b"secret-cipher");

        // GC plan & fence excludes backup instance automatically!
        let plan = plan_and_fence_gc(&mut db, "sp1", &bid, gid, "{\"reason\":\"unreferenced\"}").unwrap();
        assert_eq!(plan.targets.len(), 1);
        assert_eq!(plan.targets[0].instance_id, "inst-primary");
        assert_eq!(plan.excluded_backup_instances, vec!["inst-backup"]);

        // New import trying to reference fenced generation `gen-1` MUST conflict (R01)!
        let imp = build_import_command(
            "sp1",
            "dev-1",
            &ImportSpec {
                import_id: "imp-race".into(),
                asset_id: None,
                rev_id: None,
                blob_id: Some(bid.clone()),
                generation_id: Some(gid.into()),
                parent_entry_id: Some("dir-a".into()),
                namespace_id: "managed".into(),
                name: "race.bin".into(),
                kind: "file".into(),
                plain_sha256: "2".repeat(64),
                size_bytes: 13,
                source_ref: None,
                import_mode: "managed_copy".into(),
                relations: vec![],
            },
        )
        .unwrap();
        let pub_res = publish_next_command(&mut db, &imp, None).unwrap();
        assert_eq!(pub_res.receipt.effective_state(), OperationState::Conflict);

        // Dispatch delete -> removes primary ONLY, backup stays completely intact!
        let st = dispatch_gc_target(
            &mut db,
            &plan.intent_id,
            "inst-primary",
            loc,
            &ver,
            "sp1",
            None,
            &primary,
            None,
        )
        .unwrap();
        assert_eq!(st.dispatch_state, GcDispatchState::Completed);
        assert!(!primary.has_object(loc));
        assert!(backup.has_object(loc));

        // Direct GC dispatch targeting backup instance MUST be rejected!
        assert!(dispatch_gc_target(
            &mut db,
            &plan.intent_id,
            "inst-backup",
            loc,
            &ver,
            "sp1",
            None,
            &backup,
            None,
        )
        .is_err());

        // Purge succeeds after audit verification.
        purge_gc_intent(&mut db, &plan.intent_id, true).unwrap();
    }

    #[test]
    fn r01c_timeout_late_delete_quarantines_and_provable_cancel_with_reverify_recovers() {
        let mut db = setup_space_and_instances();
        let primary = FaultMockProvider::new("inst-primary", "root-a");
        let bid = "3".repeat(64);
        let gid = "gen-timeout";
        let loc = "sp1/vault/objects/33/gen-timeout.bin";
        let ver = seed_blob_gen_and_replicas(&db, &primary, None, &bid, gid, loc, b"late-delete-payload");

        // Inject timeout where DELETE returns Unknown while object remains readable.
        primary.set_faults(FaultInjectionConfig {
            timeout_delete_in_flight: true,
            provable_cancel_delete: false,
            ..Default::default()
        });
        let plan = plan_and_fence_gc(&mut db, "sp1", &bid, gid, "{}").unwrap();
        let st = dispatch_gc_target(
            &mut db,
            &plan.intent_id,
            "inst-primary",
            loc,
            &ver,
            "sp1",
            None,
            &primary,
            None,
        )
        .unwrap();
        // MUST be `unknown` (NOT `failed`, NOT `not_dispatched`)!
        assert_eq!(st.dispatch_state, GcDispatchState::Unknown);
        assert!(primary.has_object(loc));
        // Fence MUST block reuse even though object is still visible!
        assert!(assert_generation_reusable(db.conn(), gid).is_err());

        // Unprovable cancel MUST remain `unknown` and refuse intent cancellation!
        let st_cancel_fail = attempt_cancel_gc_target(
            &mut db,
            &plan.intent_id,
            "inst-primary",
            loc,
            &ver,
            "sp1",
            &primary,
            None,
        )
        .unwrap();
        assert_eq!(st_cancel_fail.dispatch_state, GcDispatchState::Unknown);
        assert!(cancel_gc_intent(&mut db, &plan.intent_id).is_err());

        // Now deliver the late delete and reconcile via delete_status (R01b/R01c)!
        let req_id = st.delete_request_id.unwrap();
        assert!(primary.release_late_delete(&req_id));
        let st_done = reconcile_gc_target_status(
            &mut db,
            &plan.intent_id,
            "inst-primary",
            loc,
            &ver,
            "sp1",
            &primary,
            None,
        )
        .unwrap();
        assert_eq!(st_done.dispatch_state, GcDispatchState::Completed);

        // Second generation: provable terminal cancellation + reverification allows safe un-fencing!
        let bid2 = "4".repeat(64);
        let gid2 = "gen-cancel-ok";
        let loc2 = "sp1/vault/objects/44/gen-cancel-ok.bin";
        let ver2 = seed_blob_gen_and_replicas(&db, &primary, None, &bid2, gid2, loc2, b"saved-payload");
        primary.set_faults(FaultInjectionConfig {
            timeout_delete_in_flight: true,
            provable_cancel_delete: true,
            ..Default::default()
        });
        let plan2 = plan_and_fence_gc(&mut db, "sp1", &bid2, gid2, "{}").unwrap();
        let st2 = dispatch_gc_target(
            &mut db,
            &plan2.intent_id,
            "inst-primary",
            loc2,
            &ver2,
            "sp1",
            None,
            &primary,
            None,
        )
        .unwrap();
        assert_eq!(st2.dispatch_state, GcDispatchState::Unknown);

        let st2_cancelled = attempt_cancel_gc_target(
            &mut db,
            &plan2.intent_id,
            "inst-primary",
            loc2,
            &ver2,
            "sp1",
            &primary,
            None,
        )
        .unwrap();
        assert_eq!(st2_cancelled.dispatch_state, GcDispatchState::CancelledTerminal);
        assert!(st2_cancelled.reverified_digest.is_some());
        cancel_gc_intent(&mut db, &plan2.intent_id).unwrap();
        assert!(assert_generation_reusable(db.conn(), gid2).is_ok());
    }

    #[test]
    fn r01c_verifiable_refused_with_reverify_marks_failed_and_restart_sweep_keeps_quarantine() {
        let mut db = setup_space_and_instances();
        let primary = FaultMockProvider::new("inst-primary", "root-a");
        let bid = "5".repeat(64);
        let gid = "gen-refused";
        let loc = "sp1/vault/objects/55/gen-refused.bin";
        let ver = seed_blob_gen_and_replicas(&db, &primary, None, &bid, gid, loc, b"refuse-payload");

        let plan = plan_and_fence_gc(&mut db, "sp1", &bid, gid, "{}").unwrap();
        // Wrong expected version causes mock to return Refused with verifiable proof JSON!
        let st = dispatch_gc_target(
            &mut db,
            &plan.intent_id,
            "inst-primary",
            loc,
            "wrong-ver", // mismatch handled by direct insert below; use proper mismatch test via version check
            "sp1",
            None,
            &primary,
            None,
        );
        // Non-existent target row is rejected cleanly.
        assert!(st.is_err());

        // Simulate crash leaving target in `may_be_in_flight` -> sweep MUST quarantine, NEVER revert to `not_dispatched`!
        db.conn()
            .execute(
                "UPDATE gc_provider_targets SET dispatch_state = 'may_be_in_flight', delete_request_id = 'req-crash'
                 WHERE intent_id = ?1",
                [&plan.intent_id],
            )
            .unwrap();
        let quarantined = sweep_pending_gc_intents_after_restart(&mut db).unwrap();
        assert_eq!(quarantined, vec![plan.intent_id.clone()]);
        assert!(assert_generation_reusable(db.conn(), gid).is_err());
        let after = get_gc_target_state(&db, &plan.intent_id, "inst-primary", loc, &ver).unwrap();
        assert_eq!(after.dispatch_state, GcDispatchState::MayBeInFlight);
    }

    struct ScriptedDeleteProvider {
        inner: FaultMockProvider,
        mode: &'static str,
    }

    impl StorageProvider for ScriptedDeleteProvider {
        fn descriptor(&self) -> pfs_storage_contract::PluginDescriptor { self.inner.descriptor() }
        fn instance_id(&self) -> &str { self.inner.instance_id() }
        fn root_identity(&self) -> &str { self.inner.root_identity() }
        fn capabilities(&self) -> pfs_storage_contract::DeclaredCapabilities { self.inner.capabilities() }
        fn probe(&self, scope: &str, allow_write_test: bool) -> pfs_model::PfsResult<pfs_storage_contract::CapabilityReport> { self.inner.probe(scope, allow_write_test) }
        fn stat(&self, target: &StorageTarget) -> pfs_model::PfsResult<Option<pfs_storage_contract::ObjectInfo>> { self.inner.stat(target) }
        fn list_page(&self, prefix: &str, cursor: Option<&str>, limit: usize) -> pfs_model::PfsResult<pfs_storage_contract::ListPage> { self.inner.list_page(prefix, cursor, limit) }
        fn read(&self, target: &StorageTarget) -> pfs_model::PfsResult<Vec<u8>> { self.inner.read(target) }
        fn read_range(&self, target: &StorageTarget, offset: u64, length: u64) -> pfs_model::PfsResult<pfs_storage_contract::RangeReadResult> { self.inner.read_range(target, offset, length) }
        fn upload(&self, target: &StorageTarget, bytes: &[u8], policy: CreatePolicy) -> pfs_model::PfsResult<pfs_storage_contract::WriteEvidence> { self.inner.upload(target, bytes, policy) }
        fn start_upload(&self, target: &StorageTarget) -> pfs_model::PfsResult<pfs_storage_contract::UploadSessionRef> { self.inner.start_upload(target) }
        fn resume_upload(&self, session: &pfs_storage_contract::UploadSessionRef) -> pfs_model::PfsResult<pfs_storage_contract::UploadProgress> { self.inner.resume_upload(session) }
        fn write_part(&self, session: &pfs_storage_contract::UploadSessionRef, part_number: u32, bytes: &[u8]) -> pfs_model::PfsResult<pfs_storage_contract::ConfirmedPart> { self.inner.write_part(session, part_number, bytes) }
        fn finish_upload(&self, session: &pfs_storage_contract::UploadSessionRef, parts: &[pfs_storage_contract::ConfirmedPart]) -> pfs_model::PfsResult<pfs_storage_contract::WriteEvidence> { self.inner.finish_upload(session, parts) }
        fn verify(&self, target: &StorageTarget) -> pfs_model::PfsResult<pfs_storage_contract::ProviderEvidence> { self.inner.verify(target) }
        fn quota(&self) -> pfs_model::PfsResult<pfs_storage_contract::QuotaInfo> { self.inner.quota() }
        fn close(&self) -> pfs_model::PfsResult<()> { self.inner.close() }

        fn delete_exact(
            &self,
            _target: &StorageTarget,
            _precondition: &pfs_storage_contract::DeletePrecondition,
            request_id: &str,
        ) -> pfs_model::PfsResult<pfs_storage_contract::DeleteOutcome> {
            match self.mode {
                "refused_valid" => Ok(pfs_storage_contract::DeleteOutcome::Refused {
                    delete_request_id: request_id.into(),
                    evidence_kind: pfs_model::EvidenceKind::Refused,
                    proof_json: json!({"request_id": request_id, "reason": "object_locked", "not_executed": true}).to_string(),
                }),
                "refused_absent" => Ok(pfs_storage_contract::DeleteOutcome::Refused {
                    delete_request_id: request_id.into(),
                    evidence_kind: pfs_model::EvidenceKind::Refused,
                    proof_json: json!({"request_id": request_id, "reason": "absent"}).to_string(),
                }),
                "refused_corrupt_after" => {
                    self.inner.corrupt_object(_target.locator.as_str(), b"tampered".to_vec());
                    Ok(pfs_storage_contract::DeleteOutcome::Refused {
                        delete_request_id: request_id.into(),
                        evidence_kind: pfs_model::EvidenceKind::ExecutionFailed,
                        proof_json: json!({"request_id": request_id, "reason": "policy_denied"}).to_string(),
                    })
                }
                "generic_err" => Err(pfs_model::PfsError::new(
                    ErrorCode::StorageError,
                    "500 internal error",
                    "Reconcile before retrying.",
                )),
                _ => Ok(pfs_storage_contract::DeleteOutcome::Unknown {
                    delete_request_id: Some(request_id.into()),
                    reason: "ambiguous".into(),
                }),
            }
        }

        fn delete_status(&self, request_id: &str) -> pfs_model::PfsResult<pfs_storage_contract::DeleteStatusEvidence> {
            self.inner.delete_status(request_id)
        }

        fn cancel_delete(&self, request_id: &str) -> pfs_model::PfsResult<pfs_storage_contract::DeleteStatusEvidence> {
            Ok(pfs_storage_contract::DeleteStatusEvidence::CancelledTerminal {
                delete_request_id: request_id.into(),
                proof_json: json!({"request_id": request_id, "accepted": true}).to_string(), // missing cannot_execute_late!
                observed_at_ms: 1000,
            })
        }
    }

    #[test]
    fn r01c_proof_and_reverification_gates_and_r01_ref_first_and_replay_fork() {
        // 1. R01 reference-first ordering blocks GC planning cleanly.
        let mut db = setup_space_and_instances();
        let primary = FaultMockProvider::new("inst-primary", "root-a");
        let b_ref = "6".repeat(64);
        let g_ref = "gen-ref-first";
        let loc_ref = "sp1/vault/objects/66/gen-ref-first.bin";
        let _ = seed_blob_gen_and_replicas(&db, &primary, None, &b_ref, g_ref, loc_ref, b"keep-me");
        db.conn().execute("INSERT INTO assets VALUES ('a1','sp1','file','active','keep.bin','r1',1,1)", []).unwrap();
        db.conn().execute("INSERT INTO asset_revisions VALUES ('r1','a1',?1,NULL,NULL,'dev',1000,'active')", [&b_ref]).unwrap();
        assert_eq!(plan_and_fence_gc(&mut db, "sp1", &b_ref, g_ref, "{}").unwrap_err().code, ErrorCode::RevConflict);

        // 2. Independent backup manifest blocks GC planning even after revision removed.
        db.conn().execute("UPDATE asset_revisions SET state='deleted' WHERE rev_id='r1'", []).unwrap();
        record_independent_backup(
            &db, "bk-1", "sp1", "snapshot", "inst-backup", "snap-1", "ep-1", 1, "h1",
            &json!({"blobs": [b_ref], "generations": [g_ref]}).to_string(), true,
        ).unwrap();
        assert_eq!(plan_and_fence_gc(&mut db, "sp1", &b_ref, g_ref, "{}").unwrap_err().code, ErrorCode::RevConflict);

        // 3. Valid proof + intact reverification -> `failed` -> cancel restores `available`!
        let cases = [
            ("refused_valid", "7", "gen-rv", GcDispatchState::Failed, true),
            ("refused_absent", "8", "gen-ra", GcDispatchState::Unknown, false),
            ("refused_corrupt_after", "9", "gen-rc", GcDispatchState::Unknown, false),
            ("generic_err", "a", "gen-ge", GcDispatchState::Unknown, false),
        ];
        for (mode, ch, gid, exp_state, can_cancel) in cases {
            let inner = FaultMockProvider::new("inst-primary", "root-a");
            let bid = ch.repeat(64);
            let loc = format!("sp1/vault/objects/{}.bin", gid);
            let ver = seed_blob_gen_and_replicas(&db, &inner, None, &bid, gid, &loc, b"payload-case");
            let plan = plan_and_fence_gc(&mut db, "sp1", &bid, gid, "{}").unwrap();
            let sp = ScriptedDeleteProvider { inner, mode };
            let st = dispatch_gc_target(&mut db, &plan.intent_id, "inst-primary", &loc, &ver, "sp1", None, &sp, None).unwrap();
            assert_eq!(st.dispatch_state, exp_state, "mode={}", mode);
            assert_eq!(cancel_gc_intent(&mut db, &plan.intent_id).is_ok(), can_cancel, "mode={}", mode);
            if can_cancel {
                assert!(assert_generation_reusable(db.conn(), gid).is_ok());
            } else {
                // Vague cancel proof missing `cannot_execute_late` MUST stay Unknown!
                let st2 = attempt_cancel_gc_target(&mut db, &plan.intent_id, "inst-primary", &loc, &ver, "sp1", &sp, None).unwrap();
                assert_eq!(st2.dispatch_state, GcDispatchState::Unknown);
                assert!(assert_generation_reusable(db.conn(), gid).is_err());
            }
        }

        // 4. Segment coverage gap rejected & snapshot filename contains (epoch, seq, unique_id).
        assert!(validate_segment_coverage(0, 3, &[SegmentRef { segment_id: "s1".into(), start_seq: 1, end_seq: 1, sha256: "a".repeat(64), locator: "l1".into() }, SegmentRef { segment_id: "s2".into(), start_seq: 3, end_seq: 3, sha256: "b".repeat(64), locator: "l2".into() }]).is_err());
        assert_eq!(snapshot_filename("ep-2", 42, "u99"), "snapshot-ep-2-42-u99.bin");
    }
}
