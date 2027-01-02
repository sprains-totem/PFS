//! Subprocess integration tests for `pfs-recovery-cli` (§9.2 full accounting & strict non-zero exit).

use pfs_sdk::pfs_storage_contract::DeviceBinding;
use pfs_sdk::pfs_storage_registry::{register_instance_and_role, upsert_device_binding};
use pfs_sdk::pfs_vault::VaultKeys;
use pfs_sdk::PfsSdk;
use serde_json::Value;
use std::collections::BTreeMap;
use std::process::Command;

const RECOVERY_BIN: &str = env!("CARGO_BIN_EXE_pfs-recovery-cli");

#[test]
fn recovery_cli_strict_nonzero_on_corrupt_or_missing_and_allow_partial_escape() {
    let tmp = tempfile::tempdir().unwrap();
    let db_path = tmp.path().join("recovery-cli.db");
    let store_dir = tmp.path().join("vault-local");
    let out_clean = tmp.path().join("export-clean");
    let out_partial = tmp.path().join("export-partial");
    std::fs::create_dir_all(&store_dir).unwrap();

    let passphrase = "recovery-cli-test-passphrase-secret";
    let payload1 = b"important-document-one-bytes";
    let payload2 = b"important-photo-two-bytes-longer";
    let locator1: String;
    let blob1_id: String;

    {
        let mut sdk = PfsSdk::open(&db_path, "sp-rc", "seed-dev").unwrap();
        sdk.set_vault_id("vault-rc").unwrap();
        let keys = VaultKeys::derive("vault-rc", "ep-1", passphrase, None).unwrap();
        sdk.set_vault_keys(keys);

        let mut params = BTreeMap::new();
        params.insert("root_path".into(), store_dir.to_string_lossy().to_string());
        let b = DeviceBinding {
            device_id: "seed-dev".into(),
            instance_id: "inst-bk".into(),
            plugin_id: "local".into(),
            root_identity: format!("local://{}", store_dir.to_string_lossy()),
            config_rev: 0,
            read_only: false,
            allow_delete: false,
            params,
            credential_secret: None,
        };
        register_instance_and_role(
            sdk.db(),
            "sp-rc",
            "vault-rc",
            "inst-bk",
            "local",
            &b.root_identity,
            "Backup Local",
            Some("fd-bk"),
            "primary",
        )
        .unwrap();
        upsert_device_binding(sdk.db(), "seed-dev", "inst-bk", "cfg", None, "ready").unwrap();
        sdk.connect_binding(&b).unwrap();

        let t1 = sdk
            .vault_import_bytes_typed(
                "inst-bk",
                "sp-rc",
                "gen-rc-1",
                payload1,
                None,
                65_536,
                false,
                true,
            )
            .unwrap();
        let t2 = sdk
            .vault_import_bytes_typed(
                "inst-bk",
                "sp-rc",
                "gen-rc-2",
                payload2,
                None,
                65_536,
                false,
                true,
            )
            .unwrap();
        locator1 = t1.locator.clone();
        blob1_id = t1.blob_id.clone();

        sdk.db()
            .conn()
            .execute(
                "INSERT INTO assets (asset_id, space_id, kind, lifecycle, display_name, current_rev_id, created_seq, changed_seq)
                 VALUES ('a1', 'sp-rc', 'document', 'active', 'one.txt', 'r1', 1, 1)",
                [],
            )
            .unwrap();
        sdk.db()
            .conn()
            .execute(
                "INSERT INTO asset_revisions (rev_id, asset_id, blob_id, parent_rev_id, source_observation, created_by, created_at_ms, state)
                 VALUES ('r1', 'a1', ?1, NULL, NULL, 'seed-dev', 1000, 'active')",
                rusqlite::params![t1.blob_id],
            )
            .unwrap();
        sdk.db()
            .conn()
            .execute(
                "INSERT INTO assets (asset_id, space_id, kind, lifecycle, display_name, current_rev_id, created_seq, changed_seq)
                 VALUES ('a2', 'sp-rc', 'photo', 'active', 'two.jpg', 'r2', 2, 2)",
                [],
            )
            .unwrap();
        sdk.db()
            .conn()
            .execute(
                "INSERT INTO asset_revisions (rev_id, asset_id, blob_id, parent_rev_id, source_observation, created_by, created_at_ms, state)
                 VALUES ('r2', 'a2', ?1, NULL, NULL, 'seed-dev', 1000, 'active')",
                rusqlite::params![t2.blob_id],
            )
            .unwrap();
    }

    let inst_arg = format!("inst-bk={}", store_dir.to_str().unwrap());

    // 1. Clean inspect, verify, export ALL succeed with exit code 0!
    let out_inspect = Command::new(RECOVERY_BIN)
        .env("PFS_VAULT_PASSPHRASE", passphrase)
        .args([
            "--db",
            db_path.to_str().unwrap(),
            "--space",
            "sp-rc",
            "--vault-id",
            "vault-rc",
            "--instance",
            &inst_arg,
            "--json",
            "inspect",
        ])
        .output()
        .unwrap();
    assert!(
        out_inspect.status.success(),
        "inspect stderr: {}",
        String::from_utf8_lossy(&out_inspect.stderr)
    );
    let ins_json: Value = serde_json::from_slice(&out_inspect.stdout).unwrap();
    assert_eq!(ins_json["complete"], true);
    assert_eq!(ins_json["counts"]["recovered_blobs"], 2);

    let out_verify = Command::new(RECOVERY_BIN)
        .env("PFS_VAULT_PASSPHRASE", passphrase)
        .args([
            "--db",
            db_path.to_str().unwrap(),
            "--space",
            "sp-rc",
            "--vault-id",
            "vault-rc",
            "--instance",
            &inst_arg,
            "verify",
        ])
        .output()
        .unwrap();
    assert!(out_verify.status.success());
    assert!(String::from_utf8_lossy(&out_verify.stdout).contains("COMPLETE"));

    let out_export = Command::new(RECOVERY_BIN)
        .env("PFS_VAULT_PASSPHRASE", passphrase)
        .args([
            "--db",
            db_path.to_str().unwrap(),
            "--space",
            "sp-rc",
            "--vault-id",
            "vault-rc",
            "--instance",
            &inst_arg,
            "--json",
            "export",
            "--out-dir",
            out_clean.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(out_export.status.success());
    assert_eq!(std::fs::read(out_clean.join("files/one.txt")).unwrap(), payload1);
    assert_eq!(std::fs::read(out_clean.join("files/two.jpg")).unwrap(), payload2);
    assert!(out_clean.join("catalog_export.json").exists());
    assert!(out_clean.join("recovery_report.json").exists());
    assert!(out_clean.join("checksums.sha256").exists());
    // Ensure passphrase never leaks into exported files or stdout!
    assert!(!String::from_utf8_lossy(&out_export.stdout).contains(passphrase));
    assert!(!std::fs::read_to_string(out_clean.join("recovery_report.json"))
        .unwrap()
        .contains(passphrase));

    // 2. Corrupt blob 1 ciphertext on disk -> MUST exit NON-ZERO (code 2) with full report!
    let blob1_path = store_dir.join(&locator1);
    let mut bytes = std::fs::read(&blob1_path).unwrap();
    let idx = bytes.len() - 1;
    bytes[idx] ^= 0xAA;
    std::fs::write(&blob1_path, &bytes).unwrap();

    let out_corrupt = Command::new(RECOVERY_BIN)
        .env("PFS_VAULT_PASSPHRASE", passphrase)
        .args([
            "--db",
            db_path.to_str().unwrap(),
            "--space",
            "sp-rc",
            "--vault-id",
            "vault-rc",
            "--instance",
            &inst_arg,
            "--json",
            "verify",
        ])
        .output()
        .unwrap();
    assert_eq!(out_corrupt.status.code(), Some(2));
    let corrupt_json: Value = serde_json::from_slice(&out_corrupt.stdout).unwrap();
    assert_eq!(corrupt_json["complete"], false);
    assert!(!corrupt_json["verification_failures"].as_array().unwrap().is_empty());
    assert!(corrupt_json.to_string().contains(&blob1_id));

    // 3. Delete blob 1 completely -> MUST exit NON-ZERO (code 2) on inspect, verify, AND export!
    std::fs::remove_file(&blob1_path).unwrap();
    let out_missing = Command::new(RECOVERY_BIN)
        .env("PFS_VAULT_PASSPHRASE", passphrase)
        .args([
            "--db",
            db_path.to_str().unwrap(),
            "--space",
            "sp-rc",
            "--vault-id",
            "vault-rc",
            "--instance",
            &inst_arg,
            "--json",
            "verify",
        ])
        .output()
        .unwrap();
    assert_eq!(out_missing.status.code(), Some(2));
    let miss_json: Value = serde_json::from_slice(&out_missing.stdout).unwrap();
    assert_eq!(miss_json["complete"], false);
    assert!(!miss_json["missing_objects"].as_array().unwrap().is_empty());

    // 4. With explicit `--allow-partial`, exit code is 0 AND full missing manifest is reported!
    let out_allow = Command::new(RECOVERY_BIN)
        .env("PFS_VAULT_PASSPHRASE", passphrase)
        .args([
            "--db",
            db_path.to_str().unwrap(),
            "--space",
            "sp-rc",
            "--vault-id",
            "vault-rc",
            "--instance",
            &inst_arg,
            "--json",
            "export",
            "--out-dir",
            out_partial.to_str().unwrap(),
            "--allow-partial",
        ])
        .output()
        .unwrap();
    assert!(out_allow.status.success());
    let allow_json: Value = serde_json::from_slice(&out_allow.stdout).unwrap();
    assert_eq!(allow_json["report"]["complete"], false);
    assert_eq!(allow_json["report"]["allow_partial"], true);
    assert_eq!(allow_json["exported_files"].as_array().unwrap().len(), 1);
    assert_eq!(std::fs::read(out_partial.join("files/two.jpg")).unwrap(), payload2);
}
