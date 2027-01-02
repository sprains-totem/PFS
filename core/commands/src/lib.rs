//! Command validation, preview -> commit -> receipt engine, `import_id` idempotency,
//! and single-owner `fs2` advisory lock (TDD v2.5 §6.3, §8.1–§8.2, D14, R02/R02a/R02b, RECEIPT, W01).

pub mod engine;
pub mod lock;
pub mod schema;

pub use engine::{
    apply_normalized_command_in_tx, commit_plan, ensure_operation_and_acceptance_in_tx,
    get_receipt_bundle, list_pending_operations, load_receipt_bundle_conn,
    mark_operation_needs_review, preview_command, record_terminal_receipt_in_tx, submit_command,
    ApplyOutcome, CommandPlan, PlanBlocker, PlanEffect, ReceiptBundle, ReceiptRecord,
    DEFAULT_PLAN_TTL_MS,
};
pub use lock::{is_writer_lock_held, WriterLock, WRITER_LOCK_FILENAME};
pub use schema::{
    build_import_command, validate_and_normalize, validate_entry_name, validate_sha256_hex,
    CommandMode, ImportRelation, ImportSpec, NormalizedCommand, ValidatedCommand,
    COMMAND_SCHEMA_V1, COMMAND_SCHEMA_V2, PAYLOAD_SCHEMA_V2,
};

#[cfg(test)]
mod tests {
    use super::*;
    use pfs_catalog::CatalogDb;
    use pfs_model::{ErrorCode, OperationCommand, OperationState, ReceiptKind};
    use serde_json::json;

    fn setup_db() -> CatalogDb {
        let db = CatalogDb::open_in_memory().unwrap();
        db.ensure_space("sp1", Some("v1")).unwrap();
        db.ensure_namespace_root("sp1", "managed", "dir-a", "DirA", "managed")
            .unwrap();
        db.ensure_namespace_root("sp1", "managed", "dir-b", "DirB", "managed")
            .unwrap();
        db.conn()
            .execute(
                "INSERT INTO assets (asset_id, space_id, kind, lifecycle, display_name, created_seq, changed_seq)
                 VALUES ('a1', 'sp1', 'file', 'active', 'doc.txt', 1, 1)",
                [],
            )
            .unwrap();
        db.conn()
            .execute(
                "INSERT INTO entries (entry_id, space_id, parent_entry_id, asset_id, name, entry_kind, name_rev, parent_rev, lifecycle, namespace_id, name_key, origin)
                 VALUES ('e1', 'sp1', 'dir-a', 'a1', 'doc.txt', 'file', 0, 0, 'active', 'managed', 'doc.txt', 'managed')",
                [],
            )
            .unwrap();
        db
    }

    fn get_entry(db: &CatalogDb, entry_id: &str) -> (String, String, i64, i64) {
        db.conn()
            .query_row(
                "SELECT name, parent_entry_id, name_rev, parent_rev FROM entries WHERE entry_id = ?1",
                [entry_id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .unwrap()
    }

    #[test]
    fn r02a_v1_rename_maps_base_rev_and_v1_move_reparent_update_always_rejected() {
        let mut db = setup_db();

        // v1 move, reparent, update MUST always be rejected with UNSUPPORTED_COMMAND_SCHEMA.
        for kind in ["entry.move", "entry.reparent", "entry.update"] {
            let cmd = OperationCommand {
                op_id: format!("op-v1-{}", kind),
                space_id: "sp1".into(),
                actor_device: "dev-legacy".into(),
                command_schema: 1,
                entity: "entry".into(),
                entity_id: "e1".into(),
                kind: kind.into(),
                base_rev: Some(0),
                expected_name_rev: None,
                expected_parent_rev: None,
                payload_schema: 1,
                payload: json!({"parent_entry_id": "dir-b", "name": "x.txt"}),
            };
            let err = preview_command(&db, &cmd, None).unwrap_err();
            assert_eq!(err.code, ErrorCode::UnsupportedCommandSchema);
            let err2 = submit_command(&mut db, &cmd, CommandMode::LocalOnly).unwrap_err();
            assert_eq!(err2.code, ErrorCode::UnsupportedCommandSchema);
        }
        assert_eq!(get_entry(&db, "e1"), ("doc.txt".into(), "dir-a".into(), 0, 0));

        // v1 rename succeeds when base_rev == current name_rev.
        let v1_rename = OperationCommand {
            op_id: "op-v1-ren-ok".into(),
            space_id: "sp1".into(),
            actor_device: "dev-legacy".into(),
            command_schema: 1,
            entity: "entry".into(),
            entity_id: "e1".into(),
            kind: "entry.rename".into(),
            base_rev: Some(0),
            expected_name_rev: None,
            expected_parent_rev: None,
            payload_schema: 1,
            payload: json!({"name": "renamed.txt"}),
        };
        let bundle = submit_command(&mut db, &v1_rename, CommandMode::LocalOnly).unwrap();
        assert_eq!(bundle.effective_state(), OperationState::CommittedLocal);
        assert_eq!(get_entry(&db, "e1"), ("renamed.txt".into(), "dir-a".into(), 1, 0));

        // Verify legacy_base_rev and resolved expected_name_rev are both persisted.
        let (legacy, exp_name, exp_parent): (Option<i64>, Option<i64>, Option<i64>) = db
            .conn()
            .query_row(
                "SELECT legacy_base_rev, expected_name_rev, expected_parent_rev FROM operations WHERE op_id='op-v1-ren-ok'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        assert_eq!((legacy, exp_name, exp_parent), (Some(0), Some(0), None));

        // v1 rename with stale base_rev conflicts and leaves name_rev unchanged.
        let v1_stale = OperationCommand {
            op_id: "op-v1-ren-stale".into(),
            base_rev: Some(0),
            payload: json!({"name": "bad.txt"}),
            ..v1_rename
        };
        let bundle2 = submit_command(&mut db, &v1_stale, CommandMode::LocalOnly).unwrap();
        assert_eq!(bundle2.effective_state(), OperationState::Conflict);
        assert_eq!(get_entry(&db, "e1"), ("renamed.txt".into(), "dir-a".into(), 1, 0));
    }

    #[test]
    fn r02_and_r02b_independent_revs_and_atomic_joint_update_with_unicode_collision() {
        let mut db = setup_db();
        // Put NFD "cafe\u{0301}.txt" inside dir-b to test Unicode NFC + case-fold collision!
        db.conn()
            .execute(
                "INSERT INTO entries (entry_id, space_id, parent_entry_id, asset_id, name, entry_kind, name_rev, parent_rev, lifecycle, namespace_id, name_key, origin)
                 VALUES ('e-collide', 'sp1', 'dir-b', NULL, 'cafe\u{0301}.txt', 'file', 0, 0, 'active', 'managed', ?1, 'managed')",
                [pfs_model::normalize_name_key("cafe\u{0301}.txt")],
            )
            .unwrap();

        // Joint update with stale name_rev -> neither field nor rev changes.
        let bad_name_rev = OperationCommand {
            op_id: "op-upd-bad-nr".into(),
            space_id: "sp1".into(),
            actor_device: "dev1".into(),
            command_schema: 2,
            entity: "entry".into(),
            entity_id: "e1".into(),
            kind: "entry.update".into(),
            base_rev: None,
            expected_name_rev: Some(9),
            expected_parent_rev: Some(0),
            payload_schema: 2,
            payload: json!({"name": "new.txt", "parent_entry_id": "dir-b"}),
        };
        let b1 = submit_command(&mut db, &bad_name_rev, CommandMode::LocalOnly).unwrap();
        assert_eq!(b1.effective_state(), OperationState::Conflict);
        assert_eq!(get_entry(&db, "e1"), ("doc.txt".into(), "dir-a".into(), 0, 0));

        // Joint update with stale parent_rev -> neither field nor rev changes.
        let bad_parent_rev = OperationCommand {
            op_id: "op-upd-bad-pr".into(),
            expected_name_rev: Some(0),
            expected_parent_rev: Some(5),
            ..bad_name_rev.clone()
        };
        let b2 = submit_command(&mut db, &bad_parent_rev, CommandMode::LocalOnly).unwrap();
        assert_eq!(b2.effective_state(), OperationState::Conflict);
        assert_eq!(get_entry(&db, "e1"), ("doc.txt".into(), "dir-a".into(), 0, 0));

        // Joint update hitting NFC + case collision in dir-b ("CAFÉ.TXT") -> atomic reject!
        let colliding = OperationCommand {
            op_id: "op-upd-collide".into(),
            expected_name_rev: Some(0),
            expected_parent_rev: Some(0),
            payload: json!({"name": "CAFÉ.TXT", "parent_entry_id": "dir-b"}),
            ..bad_name_rev.clone()
        };
        let b3 = submit_command(&mut db, &colliding, CommandMode::LocalOnly).unwrap();
        assert_eq!(b3.effective_state(), OperationState::Conflict);
        assert_eq!(get_entry(&db, "e1"), ("doc.txt".into(), "dir-a".into(), 0, 0));

        // Missing expected_parent_rev on entry.update MUST fail validation.
        let missing_rev = OperationCommand {
            op_id: "op-upd-missing".into(),
            expected_name_rev: Some(0),
            expected_parent_rev: None,
            ..bad_name_rev.clone()
        };
        assert_eq!(
            validate_and_normalize(&missing_rev).unwrap_err().code,
            ErrorCode::InvalidInput
        );

        // Concurrent-style rename (name_rev=0) followed by reparent (parent_rev=0) both succeed!
        let ren = OperationCommand {
            op_id: "op-ren".into(),
            space_id: "sp1".into(),
            actor_device: "dev1".into(),
            command_schema: 2,
            entity: "entry".into(),
            entity_id: "e1".into(),
            kind: "entry.rename".into(),
            base_rev: None,
            expected_name_rev: Some(0),
            expected_parent_rev: None,
            payload_schema: 2,
            payload: json!({"name": "clean.txt"}),
        };
        assert_eq!(
            submit_command(&mut db, &ren, CommandMode::LocalOnly)
                .unwrap()
                .effective_state(),
            OperationState::CommittedLocal
        );
        let rep = OperationCommand {
            op_id: "op-rep".into(),
            kind: "entry.reparent".into(),
            expected_name_rev: None,
            expected_parent_rev: Some(0),
            payload: json!({"parent_entry_id": "dir-b"}),
            ..ren
        };
        assert_eq!(
            submit_command(&mut db, &rep, CommandMode::LocalOnly)
                .unwrap()
                .effective_state(),
            OperationState::CommittedLocal
        );
        assert_eq!(get_entry(&db, "e1"), ("clean.txt".into(), "dir-b".into(), 1, 1));

        // Valid joint update now matches (1, 1) and atomically bumps both to (2, 2).
        let ok_joint = OperationCommand {
            op_id: "op-upd-ok".into(),
            expected_name_rev: Some(1),
            expected_parent_rev: Some(1),
            payload: json!({"name": "final.txt", "parent_entry_id": "dir-a"}),
            ..bad_name_rev
        };
        assert_eq!(
            submit_command(&mut db, &ok_joint, CommandMode::LocalOnly)
                .unwrap()
                .effective_state(),
            OperationState::CommittedLocal
        );
        assert_eq!(get_entry(&db, "e1"), ("final.txt".into(), "dir-a".into(), 2, 2));
    }

    #[test]
    fn preview_commit_stale_plan_and_receipt_separation() {
        let mut db = setup_db();
        let cmd = OperationCommand {
            op_id: "op-sync-1".into(),
            space_id: "sp1".into(),
            actor_device: "phone".into(),
            command_schema: 2,
            entity: "entry".into(),
            entity_id: "e1".into(),
            kind: "entry.rename".into(),
            base_rev: None,
            expected_name_rev: Some(0),
            expected_parent_rev: None,
            payload_schema: 2,
            payload: json!({"name": "phone-edit.txt"}),
        };
        let plan = preview_command(&db, &cmd, None).unwrap();
        assert!(!plan.has_blockers());

        // Synced commit creates local_acceptance(pending_publish) ONLY — NOT terminal, NOT synced success.
        let bundle = commit_plan(&mut db, &plan.plan_id, CommandMode::Synced).unwrap();
        assert_eq!(bundle.effective_state(), OperationState::PendingPublish);
        assert!(!bundle.is_synced_success());
        assert!(!bundle.is_terminal());
        assert_eq!(
            bundle.local_acceptance.as_ref().unwrap().receipt_kind,
            ReceiptKind::LocalAcceptance
        );
        assert!(bundle.terminal.is_none());
        // Authoritative entry has NOT mutated yet in synced mode.
        assert_eq!(get_entry(&db, "e1"), ("doc.txt".into(), "dir-a".into(), 0, 0));

        // Transitioning to needs_review on unknown transport error does not produce terminal receipt.
        mark_operation_needs_review(&mut db, "op-sync-1", "timeout").unwrap();
        let after_nr = get_receipt_bundle(&db, "op-sync-1").unwrap().unwrap();
        assert_eq!(after_nr.effective_state(), OperationState::NeedsReview);
        assert!(!after_nr.is_terminal());
        assert!(!after_nr.is_synced_success());

        // Drift after preview yields STALE_PLAN on commit.
        let p2 = preview_command(
            &db,
            &OperationCommand {
                op_id: "op-drift".into(),
                payload: json!({"name": "drift.txt"}),
                ..cmd.clone()
            },
            None,
        )
        .unwrap();
        db.conn()
            .execute("UPDATE entries SET name_rev = 1 WHERE entry_id = 'e1'", [])
            .unwrap();
        let err = commit_plan(&mut db, &p2.plan_id, CommandMode::LocalOnly).unwrap_err();
        assert_eq!(err.code, ErrorCode::StalePlan);
    }

    #[test]
    fn d14_import_id_idempotency_and_digest_conflict() {
        let mut db = setup_db();
        let digest = "a".repeat(64);
        let spec = ImportSpec {
            import_id: "imp-001".into(),
            asset_id: None,
            rev_id: None,
            blob_id: Some("b".repeat(64)),
            generation_id: None,
            parent_entry_id: Some("dir-a".into()),
            namespace_id: "managed".into(),
            name: "photo.jpg".into(),
            kind: "image".into(),
            plain_sha256: digest.clone(),
            size_bytes: 1234,
            source_ref: Some("src://camera/1".into()),
            import_mode: "managed_copy".into(),
            relations: vec![],
        };
        let cmd = build_import_command("sp1", "dev1", &spec).unwrap();
        let r1 = submit_command(&mut db, &cmd, CommandMode::LocalOnly).unwrap();
        assert!(!r1.deduplicated);
        assert_eq!(r1.effective_state(), OperationState::CommittedLocal);

        // Retry exact same import_id + same digest -> idempotent, no duplicate asset.
        let r2 = submit_command(&mut db, &cmd, CommandMode::LocalOnly).unwrap();
        assert!(r2.deduplicated);
        assert_eq!(r2.request_digest, r1.request_digest);
        let count: i64 = db
            .conn()
            .query_row("SELECT count(*) FROM assets WHERE asset_id='asset-imp-001'", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(count, 1);

        // Reuse same import_id with changed content digest -> rejected with RevConflict, original untouched!
        let mut tampered_spec = spec;
        tampered_spec.plain_sha256 = "c".repeat(64);
        let tampered_cmd = build_import_command("sp1", "dev1", &tampered_spec).unwrap();
        let err = submit_command(&mut db, &tampered_cmd, CommandMode::LocalOnly).unwrap_err();
        assert_eq!(err.code, ErrorCode::RevConflict);
        let stored = get_receipt_bundle(&db, "imp-001").unwrap().unwrap();
        assert_eq!(stored.request_digest, r1.request_digest);
    }

    #[test]
    fn w01_single_owner_writer_lock_blocks_competing_holder() {
        let dir = tempfile::tempdir().unwrap();
        assert!(!is_writer_lock_held(dir.path()));

        let lock1 = WriterLock::acquire(dir.path(), "desktop").unwrap();
        assert!(is_writer_lock_held(dir.path()));
        let err = WriterLock::acquire(dir.path(), "worker").err().unwrap();
        assert_eq!(err.code, ErrorCode::RevConflict);

        lock1.release().unwrap();
        assert!(!is_writer_lock_held(dir.path()));

        let lock2 = WriterLock::acquire(dir.path(), "worker").unwrap();
        assert_eq!(lock2.owner_id(), "worker");
    }

    #[test]
    fn unexpected_revs_cycle_prevention_and_expired_plan() {
        let mut db = setup_db();
        // Unexpected expected_parent_rev on entry.rename -> rejected.
        let bad_ren = OperationCommand {
            op_id: "op-bad-ren".into(),
            space_id: "sp1".into(),
            actor_device: "dev1".into(),
            command_schema: 2,
            entity: "entry".into(),
            entity_id: "e1".into(),
            kind: "entry.rename".into(),
            base_rev: None,
            expected_name_rev: Some(0),
            expected_parent_rev: Some(0),
            payload_schema: 2,
            payload: json!({"name": "x.txt"}),
        };
        assert_eq!(
            validate_and_normalize(&bad_ren).unwrap_err().code,
            ErrorCode::InvalidInput
        );
        // Unexpected expected_name_rev on entry.reparent -> rejected.
        let bad_rep = OperationCommand {
            op_id: "op-bad-rep".into(),
            kind: "entry.reparent".into(),
            payload: json!({"parent_entry_id": "dir-b"}),
            ..bad_ren.clone()
        };
        assert_eq!(
            validate_and_normalize(&bad_rep).unwrap_err().code,
            ErrorCode::InvalidInput
        );

        // Moving directory into its own child directory -> cycle rejected!
        db.conn()
            .execute(
                "INSERT INTO entries (entry_id, space_id, parent_entry_id, asset_id, name, entry_kind, name_rev, parent_rev, lifecycle, namespace_id, name_key, origin)
                 VALUES ('dir-child', 'sp1', 'dir-a', NULL, 'sub', 'dir', 0, 0, 'active', 'managed', 'sub', 'managed')",
                [],
            )
            .unwrap();
        let cycle_cmd = OperationCommand {
            op_id: "op-cycle".into(),
            entity_id: "dir-a".into(),
            kind: "entry.reparent".into(),
            expected_name_rev: None,
            expected_parent_rev: Some(0),
            payload: json!({"parent_entry_id": "dir-child"}),
            ..bad_ren.clone()
        };
        let cycle_plan = preview_command(&db, &cycle_cmd, None).unwrap();
        assert!(cycle_plan.has_blockers());
        assert_eq!(
            submit_command(&mut db, &cycle_cmd, CommandMode::LocalOnly)
                .unwrap()
                .effective_state(),
            OperationState::Rejected
        );

        // Expired plan returns STALE_PLAN on commit.
        let ok_cmd = OperationCommand {
            op_id: "op-exp".into(),
            expected_parent_rev: None,
            ..bad_ren
        };
        let plan = preview_command(&db, &ok_cmd, Some(1)).unwrap();
        db.conn()
            .execute(
                "UPDATE command_plans SET expires_at_ms = 1 WHERE plan_id = ?1",
                [&plan.plan_id],
            )
            .unwrap();
        assert_eq!(
            commit_plan(&mut db, &plan.plan_id, CommandMode::LocalOnly)
                .unwrap_err()
                .code,
            ErrorCode::StalePlan
        );
    }

    #[test]
    fn fact_set_protects_human_override_states() {
        let mut db = setup_db();
        for (idx, (src, ovr)) in [
            ("manual", "none"),
            ("manual_clear", "none"),
            ("analyzer", "confirmed"),
            ("analyzer", "override"),
            ("analyzer", "locked"),
            ("analyzer", "rejected"),
            ("analyzer", "manual_clear"),
            ("analyzer", "manual"),
        ]
        .iter()
        .enumerate()
        {
            let fid = format!("f-{}", idx);
            let set_cmd = OperationCommand {
                op_id: format!("op-set-{}", idx),
                space_id: "sp1".into(),
                actor_device: "dev1".into(),
                command_schema: 2,
                entity: "fact".into(),
                entity_id: fid.clone(),
                kind: "fact.set".into(),
                base_rev: None,
                expected_name_rev: None,
                expected_parent_rev: None,
                payload_schema: 2,
                payload: json!({
                    "asset_id": "a1",
                    "field_key": "core.title",
                    "value_type": "text",
                    "value": "human",
                    "source": src,
                    "override_state": ovr,
                }),
            };
            assert_eq!(
                submit_command(&mut db, &set_cmd, CommandMode::LocalOnly)
                    .unwrap()
                    .effective_state(),
                OperationState::CommittedLocal
            );

            // Non-manual analyzer overwrite MUST conflict.
            let overwrite_cmd = OperationCommand {
                op_id: format!("op-ovr-{}", idx),
                payload: json!({
                    "asset_id": "a1",
                    "field_key": "core.title",
                    "value_type": "text",
                    "value": "stale-ai",
                    "source": "analyzer",
                    "override_state": "suggested",
                }),
                ..set_cmd
            };
            assert_eq!(
                submit_command(&mut db, &overwrite_cmd, CommandMode::LocalOnly)
                    .unwrap()
                    .effective_state(),
                OperationState::Conflict,
                "src={}, ovr={}",
                src,
                ovr
            );
        }
    }
}
