//! Subprocess integration tests for `pfs-worker` (W01 single-owner fs2 lock,
//! non-publisher refusal on publish/gc-sweep, manual epoch handoff, and verify-backup).

use pfs_sdk::pfs_commands::{CommandMode, WriterLock};
use pfs_sdk::pfs_model::{OperationCommand, OperationState};
use pfs_sdk::pfs_storage_contract::DeviceBinding;
use pfs_sdk::pfs_storage_registry::{register_instance_and_role, upsert_device_binding};
use pfs_sdk::pfs_sync::PublisherMode;
use pfs_sdk::pfs_vault::VaultKeys;
use pfs_sdk::PfsSdk;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::process::Command;

const WORKER_BIN: &str = env!("CARGO_BIN_EXE_pfs-worker");

#[test]
fn worker_cli_enforces_w01_lock_non_publisher_refusal_and_manual_handoff() {
    let tmp = tempfile::tempdir().unwrap();
    let db_path = tmp.path().join("space.db");
    let store_dir = tmp.path().join("vault-store");
    std::fs::create_dir_all(&store_dir).unwrap();

    // Seed catalog as Desktop (active publisher) with 1 committed op + 1 pending op + 1 verified blob.
    let trusted_hash: String;
    {
        let mut desktop = PfsSdk::open(&db_path, "sp-w01", "desktop-dev").unwrap();
        desktop.set_host_id("desktop-host");
        desktop.set_vault_id("vault-w01").unwrap();
        desktop
            .db()
            .ensure_namespace_root("sp-w01", "managed", "dir-a", "DirA", "managed")
            .unwrap();
        desktop.publisher_init("ep-1", 0, "").unwrap();

        let cmd1 = OperationCommand {
            op_id: "op-1".into(),
            space_id: "sp-w01".into(),
            actor_device: "desktop-dev".into(),
            command_schema: 2,
            entity: "entry".into(),
            entity_id: "e1".into(),
            kind: "entry.create".into(),
            base_rev: None,
            expected_name_rev: None,
            expected_parent_rev: None,
            payload_schema: 2,
            payload: json!({"name": "doc1.txt", "parent_entry_id": "dir-a"}),
        };
        let pub1 = desktop.publisher_publish_command_typed(&cmd1, None).unwrap();
        trusted_hash = pub1.commit.as_ref().unwrap().commit_hash.clone();

        // Queue op-2 as pending_publish
        let cmd2 = OperationCommand {
            op_id: "op-2".into(),
            entity_id: "e2".into(),
            payload: json!({"name": "doc2.txt", "parent_entry_id": "dir-a"}),
            ..cmd1
        };
        let acc = desktop.commands_submit(&cmd2, CommandMode::Synced).unwrap();
        assert_eq!(acc.effective_state(), OperationState::PendingPublish);

        // Also seed a valid encrypted blob for verify-backup
        let keys = VaultKeys::derive("vault-w01", "ep-1", "worker-pw-123", None).unwrap();
        desktop.set_vault_keys(keys);
        let mut params = BTreeMap::new();
        params.insert("root_path".into(), store_dir.to_string_lossy().to_string());
        let b = DeviceBinding {
            device_id: "desktop-dev".into(),
            instance_id: "inst-1".into(),
            plugin_id: "local".into(),
            root_identity: format!("local://{}", store_dir.to_string_lossy()),
            config_rev: 0,
            read_only: false,
            allow_delete: false,
            params,
            credential_secret: None,
        };
        register_instance_and_role(
            desktop.db(),
            "sp-w01",
            "vault-w01",
            "inst-1",
            "local",
            &b.root_identity,
            "Primary",
            Some("fd-1"),
            "primary",
        )
        .unwrap();
        upsert_device_binding(desktop.db(), "desktop-dev", "inst-1", "cfg", None, "ready").unwrap();
        desktop.connect_binding(&b).unwrap();
        desktop
            .vault_import_bytes_typed(
                "inst-1",
                "sp-w01",
                "gen-w01",
                b"backup-verified-bytes",
                None,
                65_536,
                false,
                true,
            )
            .unwrap();
    }

    // 1. Desktop holds W01 WriterLock -> Worker `publish` MUST exit non-zero with REV_CONFLICT!
    let desktop_lock = WriterLock::acquire(tmp.path(), "desktop-dev:desktop-host").unwrap();
    let out_locked = Command::new(WORKER_BIN)
        .args([
            "--db",
            db_path.to_str().unwrap(),
            "--space",
            "sp-w01",
            "--device",
            "worker-dev",
            "--host",
            "worker-host",
            "--json",
            "publish",
            "--pending",
        ])
        .output()
        .unwrap();
    assert!(!out_locked.status.success());
    let err_locked: Value = serde_json::from_slice(&out_locked.stderr).unwrap();
    assert_eq!(err_locked["error"]["code"], "REV_CONFLICT");
    desktop_lock.release().unwrap();

    // 2. Lock released, but Worker is NOT active publisher -> `publish` and `gc-sweep` MUST refuse!
    for subcmd in ["publish", "gc-sweep"] {
        let out = Command::new(WORKER_BIN)
            .args([
                "--db",
                db_path.to_str().unwrap(),
                "--space",
                "sp-w01",
                "--device",
                "worker-dev",
                "--host",
                "worker-host",
                "--json",
                subcmd,
            ])
            .output()
            .unwrap();
        assert!(!out.status.success(), "subcmd={} must fail for non-publisher", subcmd);
        let err_v: Value = serde_json::from_slice(&out.stderr).unwrap();
        assert_eq!(err_v["error"]["code"], "PERMISSION_REQUIRED");
    }

    // 3. Non-publisher `run-once` does NOT arbitrate or GC; `verify-backup` succeeds read-only!
    let out_ro = Command::new(WORKER_BIN)
        .args([
            "--db",
            db_path.to_str().unwrap(),
            "--space",
            "sp-w01",
            "--device",
            "worker-dev",
            "--host",
            "worker-host",
            "--json",
            "run-once",
        ])
        .output()
        .unwrap();
    assert!(out_ro.status.success());
    let ro_v: Value = serde_json::from_slice(&out_ro.stdout).unwrap();
    assert_eq!(ro_v["role"], "non_publisher_observer");
    assert_eq!(ro_v["published_count"], 0);

    let out_vb = Command::new(WORKER_BIN)
        .args([
            "--db",
            db_path.to_str().unwrap(),
            "--space",
            "sp-w01",
            "--vault-id",
            "vault-w01",
            "--device",
            "worker-dev",
            "--host",
            "worker-host",
            "--json",
            "verify-backup",
            "--passphrase",
            "worker-pw-123",
            "--instance",
            &format!("inst-1={}", store_dir.to_str().unwrap()),
        ])
        .output()
        .unwrap();
    assert!(
        out_vb.status.success(),
        "verify-backup stderr: {}",
        String::from_utf8_lossy(&out_vb.stderr)
    );
    let vb_v: Value = serde_json::from_slice(&out_vb.stdout).unwrap();
    assert_eq!(vb_v["complete"], true);

    // 4. Handoff WITHOUT `--old-writer-stopped` MUST fail & flip space to `read_only`!
    let out_ho_fail = Command::new(WORKER_BIN)
        .args([
            "--db",
            db_path.to_str().unwrap(),
            "--space",
            "sp-w01",
            "--device",
            "worker-dev",
            "--host",
            "worker-host",
            "--json",
            "handoff",
            "--old-epoch",
            "ep-1",
            "--verified-last-seq",
            "1",
            "--verified-commit-hash",
            &trusted_hash,
        ])
        .output()
        .unwrap();
    assert!(!out_ho_fail.status.success());
    let ho_err: Value = serde_json::from_slice(&out_ho_fail.stderr).unwrap();
    assert_eq!(ho_err["error"]["code"], "READ_ONLY_VIEW");
    {
        let check = PfsSdk::open(&db_path, "sp-w01", "worker-dev").unwrap();
        assert_eq!(
            check.publisher_state().unwrap().unwrap().state,
            PublisherMode::ReadOnly
        );
    }

    // 5. Explicit manual handoff WITH `--old-writer-stopped` -> new epoch, seq preserved at 1!
    let out_ho_ok = Command::new(WORKER_BIN)
        .args([
            "--db",
            db_path.to_str().unwrap(),
            "--space",
            "sp-w01",
            "--device",
            "worker-dev",
            "--host",
            "worker-host",
            "--json",
            "handoff",
            "--old-epoch",
            "ep-1",
            "--verified-last-seq",
            "1",
            "--verified-commit-hash",
            &trusted_hash,
            "--old-writer-stopped",
        ])
        .output()
        .unwrap();
    assert!(
        out_ho_ok.status.success(),
        "handoff stderr: {}",
        String::from_utf8_lossy(&out_ho_ok.stderr)
    );
    let ho_ok: Value = serde_json::from_slice(&out_ho_ok.stdout).unwrap();
    assert_ne!(ho_ok["epoch"], "ep-1");
    assert_eq!(ho_ok["last_seq"], 1);

    // 6. Worker is now active publisher -> `publish --pending` commits op-2 at seq=2!
    let out_pub = Command::new(WORKER_BIN)
        .args([
            "--db",
            db_path.to_str().unwrap(),
            "--space",
            "sp-w01",
            "--device",
            "worker-dev",
            "--host",
            "worker-host",
            "--json",
            "publish",
            "--pending",
        ])
        .output()
        .unwrap();
    assert!(
        out_pub.status.success(),
        "publish stderr: {}",
        String::from_utf8_lossy(&out_pub.stderr)
    );
    let pub_v: Value = serde_json::from_slice(&out_pub.stdout).unwrap();
    assert_eq!(pub_v["published_count"], 1);
    assert_eq!(pub_v["results"][0]["seq"], 2);
}
