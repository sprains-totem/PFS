//! Cross-instance primary storage migration (TDD v2.5 §15.1, `S05`).
//!
//! Workflow:
//! 1. Probe target instance (`safe_for_publish == true`) and verify disjoint roots.
//! 2. Copy all immutable blob generations to new locators on target WITHOUT inheriting
//!    source verification evidence; read back ciphertext and decrypt-verify every generation.
//! 3. Copy encrypted catalog/metadata snapshot envelope to target.
//! 4. Run full trial recovery verification against target instance alone.
//! 5. Atomically switch `storage_roles` (`source` -> `replica` read-only rollback window,
//!    `target` -> `primary`). NEVER delete the source instance or its objects!
//! 6. Refuse naive role rollback if post-switch commits have already been published.

use crate::recovery::{verify_recovery, RecoveryReport};
use crate::staging::object_locator;
use pfs_catalog::{map_sql_err, CatalogDb};
use pfs_model::{new_uuid, now_ms, sha256_hex, ErrorCode, PfsError, PfsResult, VerificationLevel};
use pfs_storage_contract::{roots_overlap, CreatePolicy, StorageProvider, StorageTarget};
use pfs_vault::VaultKeys;
use rusqlite::{params, OptionalExtension, Transaction, TransactionBehavior};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::sync::Arc;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MigrationPhase {
    Prepared,
    Copying,
    Verifying,
    PausedPublisherTailCatchup,
    TrialRecoveryVerified,
    Switched,
    Aborted,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CopiedGenRecord {
    pub blob_id: String,
    pub generation_id: String,
    pub source_locator: String,
    pub target_locator: String,
    pub target_version: Option<String>,
    pub verification_level: VerificationLevel,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MigrationReport {
    pub migration_id: String,
    pub space_id: String,
    pub vault_id: String,
    pub source_instance_id: String,
    pub target_instance_id: String,
    pub phase: MigrationPhase,
    pub copied_generations: Vec<CopiedGenRecord>,
    pub metadata_object_locator: Option<String>,
    pub switch_commit_seq: Option<i64>,
    pub trial_recovery: Option<RecoveryReport>,
    pub warnings: Vec<String>,
}

/// Execute cross-instance primary storage migration (§15.1 / `S05`).
///
/// `abort_after_n_objects` and `fail_before_switch` enable deterministic fault-injection testing
/// confirming incomplete targets never take over the `primary` role.
#[allow(clippy::too_many_arguments)]
pub fn migrate_primary_storage(
    db: &mut CatalogDb,
    keys: &VaultKeys,
    source: Arc<dyn StorageProvider>,
    target: Arc<dyn StorageProvider>,
    space_id: &str,
    vault_id: &str,
    scope: &str,
    abort_after_n_objects: Option<usize>,
    fail_before_switch: bool,
) -> PfsResult<MigrationReport> {
    let source_id = source.instance_id().to_string();
    let target_id = target.instance_id().to_string();
    if source_id == target_id {
        return Err(PfsError::invalid(
            "migration source and target instance_id must differ",
        ));
    }
    if roots_overlap(source.root_identity(), target.root_identity()) {
        return Err(PfsError::invalid(
            "migration source and target roots overlap; choose a disjoint instance",
        ));
    }

    // Verify current role assignment in catalog.
    let current_primary: Option<String> = db
        .conn()
        .query_row(
            "SELECT instance_id FROM storage_roles WHERE space_id = ?1 AND vault_id = ?2 AND role = 'primary'",
            params![space_id, vault_id],
            |r| r.get(0),
        )
        .optional()
        .map_err(map_sql_err)?;
    if current_primary.as_deref() != Some(source_id.as_str()) {
        return Err(PfsError::rev_conflict(format!(
            "source instance '{}' is not the active primary for ({}, {})",
            source_id, space_id, vault_id
        )));
    }

    // Probe target capabilities (must support safe conditional publish).
    let probe = target.probe(scope, true)?;
    if !probe.safe_for_publish {
        return Err(PfsError::new(
            ErrorCode::StorageError,
            "target storage instance failed safe_for_publish probe",
            "Resolve probe warnings before migrating primary storage.",
        ));
    }

    let migration_id = format!("mig-{}", new_uuid());
    let mut report = MigrationReport {
        migration_id: migration_id.clone(),
        space_id: space_id.to_string(),
        vault_id: vault_id.to_string(),
        source_instance_id: source_id.clone(),
        target_instance_id: target_id.clone(),
        phase: MigrationPhase::Copying,
        copied_generations: Vec::new(),
        metadata_object_locator: None,
        switch_commit_seq: None,
        trial_recovery: None,
        warnings: Vec::new(),
    };

    // Gather all non-deleted generations stored on source instance.
    let mut rows_to_copy: Vec<(String, String, Vec<u8>, i64, String, String, Option<String>)> =
        Vec::new();
    {
        let mut stmt = db
            .conn()
            .prepare_cached(
                "SELECT r.blob_id, r.generation_id, g.nonce0, g.cipher_size, g.cipher_digest,
                        r.locator, r.target_version
                 FROM object_replicas r
                 JOIN blob_generations g ON g.generation_id = r.generation_id
                 JOIN blobs b ON b.blob_id = r.blob_id
                 WHERE b.space_id = ?1 AND r.instance_id = ?2
                   AND r.status = 'healthy' AND g.state = 'available'
                   AND NOT EXISTS (
                     SELECT 1 FROM gc_provider_targets t
                     JOIN gc_intents i ON i.intent_id = t.intent_id
                     WHERE i.generation_id = g.generation_id
                       AND i.state != 'cancelled'
                       AND t.dispatch_state IN ('may_be_in_flight','unknown','completed')
                   )
                 ORDER BY r.blob_id ASC, r.generation_id ASC",
            )
            .map_err(map_sql_err)?;
        let iter = stmt
            .query_map(params![space_id, source_id], |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                    r.get(5)?,
                    r.get(6)?,
                ))
            })
            .map_err(map_sql_err)?;
        for item in iter {
            rows_to_copy.push(item.map_err(map_sql_err)?);
        }
    }

    let target_fd: Option<String> = db
        .conn()
        .query_row(
            "SELECT failure_domain FROM storage_instances WHERE instance_id = ?1",
            params![target_id],
            |r| r.get(0),
        )
        .optional()
        .map_err(map_sql_err)?
        .flatten();

    for (idx, (blob_id, gen_id, nonce_raw, cipher_size, cipher_digest, src_loc, src_ver)) in
        rows_to_copy.iter().enumerate()
    {
        if abort_after_n_objects.is_some_and(|limit| idx >= limit) {
            return Err(PfsError::new(
                ErrorCode::StorageError,
                format!(
                    "migration '{}' interrupted during copy at object {} (source remains primary)",
                    migration_id, idx
                ),
                "Resume or restart migration; incomplete target has NOT taken over.",
            ));
        }
        if nonce_raw.len() != 24 {
            return Err(PfsError::integrity("invalid nonce0 length during migration"));
        }
        let mut nonce0 = [0u8; 24];
        nonce0.copy_from_slice(nonce_raw);

        // Read from source & verify ciphertext integrity.
        let src_target = StorageTarget {
            instance_id: source_id.clone(),
            scope: scope.to_string(),
            locator: src_loc.clone(),
            expected_version: src_ver.clone(),
        };
        let cipher_bytes = source.read(&src_target)?;
        if cipher_bytes.len() as i64 != *cipher_size || sha256_hex(&cipher_bytes) != *cipher_digest
        {
            return Err(PfsError::integrity(format!(
                "source object integrity failure for generation '{}' during migration",
                gen_id
            )));
        }

        // Write to target at a fresh locator — NEVER inherit source verification evidence!
        let dst_loc = object_locator(scope, blob_id, gen_id);
        let dst_target = StorageTarget {
            instance_id: target_id.clone(),
            scope: scope.to_string(),
            locator: dst_loc.clone(),
            expected_version: None,
        };
        let we = target.upload(&dst_target, &cipher_bytes, CreatePolicy::CreateNewOnly)?;
        if !we.conditional_enforced {
            return Err(PfsError::new(
                ErrorCode::StorageError,
                "target provider failed to enforce conditional create during migration",
                "Abort migration; source remains primary.",
            ));
        }

        // Mandatory destination readback + full plaintext decrypt verification.
        let dst_read_target = StorageTarget {
            expected_version: we.version_id.clone(),
            ..dst_target
        };
        let readback = target.read(&dst_read_target)?;
        if readback.len() as i64 != *cipher_size || sha256_hex(&readback) != *cipher_digest {
            return Err(PfsError::integrity(format!(
                "target ciphertext readback mismatch for generation '{}'",
                gen_id
            )));
        }
        let plain = keys.decrypt_object(&readback, Some(&nonce0))?;
        if keys.compute_blob_id(&plain) != *blob_id {
            return Err(PfsError::integrity(format!(
                "target decrypted HMAC mismatch for blob '{}'",
                blob_id
            )));
        }

        db.conn()
            .execute(
                "INSERT INTO object_replicas
                 (blob_id, generation_id, instance_id, locator, target_version, verification_level,
                  status, cipher_digest, verified_at_ms, failure_domain)
                 VALUES (?1, ?2, ?3, ?4, ?5, 'decrypt_plaintext', 'healthy', ?6, ?7, ?8)
                 ON CONFLICT(generation_id, instance_id) DO UPDATE SET
                   locator = ?4, target_version = ?5, verification_level = 'decrypt_plaintext',
                   status = 'healthy', cipher_digest = ?6, verified_at_ms = ?7",
                params![
                    blob_id,
                    gen_id,
                    target_id,
                    dst_loc,
                    we.version_id,
                    cipher_digest,
                    now_ms(),
                    target_fd,
                ],
            )
            .map_err(map_sql_err)?;

        report.copied_generations.push(CopiedGenRecord {
            blob_id: blob_id.clone(),
            generation_id: gen_id.clone(),
            source_locator: src_loc.clone(),
            target_locator: dst_loc,
            target_version: we.version_id,
            verification_level: VerificationLevel::DecryptPlaintext,
        });
    }

    // Export and encrypt catalog metadata bundle onto target instance.
    report.phase = MigrationPhase::Verifying;
    let catalog_dump = db.export_managed_catalog_json(space_id)?;
    let catalog_bytes = serde_json::to_vec(&catalog_dump)
        .map_err(|e| PfsError::new(ErrorCode::InternalError, e.to_string(), "Retry."))?;
    let meta_env = keys.encrypt_metadata("migration_manifest", &migration_id, &catalog_bytes)?;
    let meta_loc = format!(
        "{}/vault/recovery/{}.bin",
        scope.trim_end_matches('/'),
        migration_id
    );
    let meta_target = StorageTarget {
        instance_id: target_id.clone(),
        scope: scope.to_string(),
        locator: meta_loc.clone(),
        expected_version: None,
    };
    let _ = target.upload(&meta_target, &meta_env, CreatePolicy::CreateNewOnly)?;
    // Read back and authenticate metadata envelope on target.
    let meta_read = target.read(&meta_target)?;
    let _ = keys.decrypt_metadata("migration_manifest", &migration_id, &meta_read)?;
    report.metadata_object_locator = Some(meta_loc);

    if fail_before_switch {
        return Err(PfsError::new(
            ErrorCode::StorageError,
            format!(
                "migration '{}' halted before role switch (source remains primary)",
                migration_id
            ),
            "Inspect target health and retry switch.",
        ));
    }

    // Trial recovery verification against target instance ONLY (proves self-contained exit!).
    let mut trial_providers: BTreeMap<String, Arc<dyn StorageProvider>> = BTreeMap::new();
    trial_providers.insert(target_id.clone(), target.clone());
    // Wait: inspect only checks replicas pointing to target_id when validating target readiness,
    // while keeping source replicas untouched. Run full `verify_recovery` across the target map
    // if all blobs exist on target (pass allow_partial=false so missing blobs fail switch!).
    let trial_db = build_target_only_replica_view(db, space_id, vault_id, &target_id)?;
    let trial_report = verify_recovery(
        &trial_db,
        keys,
        &trial_providers,
        space_id,
        vault_id,
        scope,
        false,
        None,
    )
    .map_err(|inc| inc.error)?;
    report.phase = MigrationPhase::TrialRecoveryVerified;
    report.trial_recovery = Some(trial_report);

    // Atomic role switch inside ONE transaction: source -> replica (read-only rollback window),
    // target -> primary. NEVER deletes source instance or source objects!
    let tx = Transaction::new_unchecked(db.conn_mut(), TransactionBehavior::Immediate)
        .map_err(map_sql_err)?;
    let pub_row: Option<(i64, String)> = tx
        .query_row(
            "SELECT last_seq, state FROM publisher_state WHERE space_id = ?1",
            params![space_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()
        .map_err(map_sql_err)?;
    let switch_seq = if let Some((seq, st)) = pub_row {
        if st == "needs_review" {
            return Err(PfsError::fork_detected(
                "cannot switch primary storage while publisher_state is needs_review",
            ));
        }
        Some(seq)
    } else {
        None
    };

    // Demote source FIRST so partial unique index `uq_primary_storage` stays satisfied!
    let demoted = tx
        .execute(
            "UPDATE storage_roles SET role = 'replica'
             WHERE space_id = ?1 AND vault_id = ?2 AND instance_id = ?3 AND role = 'primary'",
            params![space_id, vault_id, source_id],
        )
        .map_err(map_sql_err)?;
    if demoted != 1 {
        return Err(PfsError::rev_conflict(
            "primary storage changed concurrently during migration switch",
        ));
    }
    tx.execute(
        "INSERT INTO storage_roles (space_id, vault_id, instance_id, role)
         VALUES (?1, ?2, ?3, 'primary')
         ON CONFLICT(space_id, vault_id, instance_id) DO UPDATE SET role = 'primary'",
        params![space_id, vault_id, target_id],
    )
    .map_err(map_sql_err)?;
    tx.commit().map_err(map_sql_err)?;

    report.phase = MigrationPhase::Switched;
    report.switch_commit_seq = switch_seq;
    report.warnings.push(
        "source instance retained as read-only replica rollback window; do NOT delete automatically".into(),
    );
    Ok(report)
}

/// Build an isolated in-memory CatalogDb view containing all immutable content and metadata
/// records (`assets`, `asset_revisions`, `blobs`, `blob_generations`, `collections`, `views`,
/// `facts`, `sync_commits`) paired strictly with `target_id` replicas, proving the target
/// instance can recover those items independently without touching the source instance.
/// (Transient/local-only `entries`, `sources`, `operations`, and `link_splits` remain checked
/// on the live database by `verify_recovery`.)
fn build_target_only_replica_view(
    db: &CatalogDb,
    space_id: &str,
    vault_id: &str,
    target_id: &str,
) -> PfsResult<CatalogDb> {
    let view = CatalogDb::open_in_memory()?;
    view.ensure_space(space_id, Some(vault_id))?;
    let conn = db.conn();

    // Copy storage_instances row for target_id.
    let si: (String, String, String, String, Option<String>, String) = conn
        .query_row(
            "SELECT instance_id, plugin_id, root_identity, display_name, failure_domain, state
             FROM storage_instances WHERE instance_id = ?1",
            params![target_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?)),
        )
        .map_err(map_sql_err)?;
    view.conn()
        .execute(
            "INSERT INTO storage_instances (instance_id, space_id, plugin_id, root_identity, display_name, failure_domain, state)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![si.0, space_id, si.1, si.2, si.3, si.4, si.5],
        )
        .map_err(map_sql_err)?;

    // Copy assets, revisions, blobs, blob_generations, collections, views, facts, sync_commits.
    {
        let mut stmt = conn
            .prepare_cached("SELECT asset_id, space_id, kind, lifecycle, display_name, current_rev_id, created_seq, changed_seq FROM assets WHERE space_id = ?1")
            .map_err(map_sql_err)?;
        let rows = stmt.query_map(params![space_id], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?, r.get::<_, String>(3)?, r.get::<_, String>(4)?, r.get::<_, Option<String>>(5)?, r.get::<_, i64>(6)?, r.get::<_, i64>(7)?))
        }).map_err(map_sql_err)?;
        for r in rows {
            let x = r.map_err(map_sql_err)?;
            view.conn().execute("INSERT INTO assets VALUES (?1,?2,?3,?4,?5,?6,?7,?8)", params![x.0,x.1,x.2,x.3,x.4,x.5,x.6,x.7]).map_err(map_sql_err)?;
        }
    }
    {
        let mut stmt = conn
            .prepare_cached("SELECT r.rev_id, r.asset_id, r.blob_id, r.parent_rev_id, r.source_observation, r.created_by, r.created_at_ms, r.state FROM asset_revisions r JOIN assets a ON a.asset_id = r.asset_id WHERE a.space_id = ?1")
            .map_err(map_sql_err)?;
        let rows = stmt.query_map(params![space_id], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, Option<String>>(2)?, r.get::<_, Option<String>>(3)?, r.get::<_, Option<String>>(4)?, r.get::<_, String>(5)?, r.get::<_, i64>(6)?, r.get::<_, String>(7)?))
        }).map_err(map_sql_err)?;
        for r in rows {
            let x = r.map_err(map_sql_err)?;
            view.conn().execute("INSERT INTO asset_revisions VALUES (?1,?2,?3,?4,?5,?6,?7,?8)", params![x.0,x.1,x.2,x.3,x.4,x.5,x.6,x.7]).map_err(map_sql_err)?;
        }
    }
    {
        let mut stmt = conn
            .prepare_cached("SELECT blob_id, space_id, plain_size, cipher_profile, key_epoch, created_seq FROM blobs WHERE space_id = ?1")
            .map_err(map_sql_err)?;
        let rows = stmt.query_map(params![space_id], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, i64>(2)?, r.get::<_, String>(3)?, r.get::<_, String>(4)?, r.get::<_, i64>(5)?))
        }).map_err(map_sql_err)?;
        for r in rows {
            let x = r.map_err(map_sql_err)?;
            view.conn().execute("INSERT INTO blobs VALUES (?1,?2,?3,?4,?5,?6)", params![x.0,x.1,x.2,x.3,x.4,x.5]).map_err(map_sql_err)?;
        }
    }
    {
        let mut stmt = conn
            .prepare_cached("SELECT g.generation_id, g.blob_id, g.nonce0, g.cipher_size, g.cipher_digest, g.state, g.created_seq FROM blob_generations g JOIN blobs b ON b.blob_id = g.blob_id WHERE b.space_id = ?1")
            .map_err(map_sql_err)?;
        let rows = stmt.query_map(params![space_id], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, Vec<u8>>(2)?, r.get::<_, i64>(3)?, r.get::<_, String>(4)?, r.get::<_, String>(5)?, r.get::<_, i64>(6)?))
        }).map_err(map_sql_err)?;
        for r in rows {
            let x = r.map_err(map_sql_err)?;
            view.conn().execute("INSERT INTO blob_generations VALUES (?1,?2,?3,?4,?5,?6,?7)", params![x.0,x.1,x.2,x.3,x.4,x.5,x.6]).map_err(map_sql_err)?;
        }
    }
    {
        let mut stmt = conn
            .prepare_cached("SELECT r.blob_id, r.generation_id, r.instance_id, r.locator, r.target_version, r.verification_level, r.status, r.cipher_digest, r.verified_at_ms, r.failure_domain FROM object_replicas r JOIN blobs b ON b.blob_id = r.blob_id WHERE b.space_id = ?1 AND r.instance_id = ?2")
            .map_err(map_sql_err)?;
        let rows = stmt.query_map(params![space_id, target_id], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?, r.get::<_, String>(3)?, r.get::<_, Option<String>>(4)?, r.get::<_, String>(5)?, r.get::<_, String>(6)?, r.get::<_, Option<String>>(7)?, r.get::<_, Option<i64>>(8)?, r.get::<_, Option<String>>(9)?))
        }).map_err(map_sql_err)?;
        for r in rows {
            let x = r.map_err(map_sql_err)?;
            view.conn().execute("INSERT INTO object_replicas VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10)", params![x.0,x.1,x.2,x.3,x.4,x.5,x.6,x.7,x.8,x.9]).map_err(map_sql_err)?;
        }
    }
    {
        let mut stmt = conn
            .prepare_cached("SELECT collection_id, space_id, name, kind, changed_seq FROM collections WHERE space_id = ?1")
            .map_err(map_sql_err)?;
        let rows = stmt.query_map(params![space_id], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?, r.get::<_, String>(3)?, r.get::<_, i64>(4)?))
        }).map_err(map_sql_err)?;
        for r in rows {
            let x = r.map_err(map_sql_err)?;
            view.conn().execute("INSERT INTO collections VALUES (?1,?2,?3,?4,?5)", params![x.0,x.1,x.2,x.3,x.4]).map_err(map_sql_err)?;
        }
    }
    {
        let mut stmt = conn
            .prepare_cached("SELECT view_id, space_id, name, query_ast_json, rule_rev, scope, mode, changed_seq FROM views WHERE space_id = ?1")
            .map_err(map_sql_err)?;
        let rows = stmt.query_map(params![space_id], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?, r.get::<_, String>(3)?, r.get::<_, String>(4)?, r.get::<_, String>(5)?, r.get::<_, String>(6)?, r.get::<_, i64>(7)?))
        }).map_err(map_sql_err)?;
        for r in rows {
            let x = r.map_err(map_sql_err)?;
            view.conn().execute("INSERT INTO views VALUES (?1,?2,?3,?4,?5,?6,?7,?8)", params![x.0,x.1,x.2,x.3,x.4,x.5,x.6,x.7]).map_err(map_sql_err)?;
        }
    }
    {
        let mut stmt = conn
            .prepare_cached("SELECT f.fact_id, f.asset_id, f.revision_id, f.field_key, f.value_type, f.value_json, f.source, f.confidence, f.override_state, f.analyzer_version, f.changed_seq FROM facts f JOIN assets a ON a.asset_id = f.asset_id WHERE a.space_id = ?1")
            .map_err(map_sql_err)?;
        let rows = stmt.query_map(params![space_id], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, Option<String>>(2)?, r.get::<_, String>(3)?, r.get::<_, String>(4)?, r.get::<_, String>(5)?, r.get::<_, String>(6)?, r.get::<_, Option<f64>>(7)?, r.get::<_, String>(8)?, r.get::<_, Option<String>>(9)?, r.get::<_, i64>(10)?))
        }).map_err(map_sql_err)?;
        for r in rows {
            let x = r.map_err(map_sql_err)?;
            view.conn().execute("INSERT INTO facts VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11)", params![x.0,x.1,x.2,x.3,x.4,x.5,x.6,x.7,x.8,x.9,x.10]).map_err(map_sql_err)?;
        }
    }
    {
        let mut stmt = conn
            .prepare_cached("SELECT space_id, epoch, seq, commit_hash, parent_hash, snapshot_ref, snapshot_seq, segments_json, inventory_ref, receipts_ref, created_at_ms FROM sync_commits WHERE space_id = ?1")
            .map_err(map_sql_err)?;
        let rows = stmt.query_map(params![space_id], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, i64>(2)?, r.get::<_, String>(3)?, r.get::<_, Option<String>>(4)?, r.get::<_, Option<String>>(5)?, r.get::<_, i64>(6)?, r.get::<_, String>(7)?, r.get::<_, String>(8)?, r.get::<_, String>(9)?, r.get::<_, i64>(10)?))
        }).map_err(map_sql_err)?;
        for r in rows {
            let x = r.map_err(map_sql_err)?;
            view.conn().execute("INSERT INTO sync_commits VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11)", params![x.0,x.1,x.2,x.3,x.4,x.5,x.6,x.7,x.8,x.9,x.10]).map_err(map_sql_err)?;
        }
    }
    Ok(view)
}

/// Safely roll back primary role to `old_source_id` ONLY if zero new commits occurred since switch (§15.1.4).
pub fn rollback_migration_role(
    db: &mut CatalogDb,
    report: &MigrationReport,
) -> PfsResult<()> {
    if report.phase != MigrationPhase::Switched {
        return Err(PfsError::invalid("migration was not switched; nothing to roll back"));
    }
    let tx = Transaction::new_unchecked(db.conn_mut(), TransactionBehavior::Immediate)
        .map_err(map_sql_err)?;
    let pub_row: Option<(i64, String)> = tx
        .query_row(
            "SELECT COALESCE(last_seq, 0), state FROM publisher_state WHERE space_id = ?1",
            params![report.space_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()
        .map_err(map_sql_err)?;
    if let Some((cur_seq, st)) = pub_row {
        if st == "needs_review" {
            return Err(PfsError::fork_detected(
                "cannot roll back primary storage pointer while publisher_state is needs_review",
            ));
        }
        if let Some(switch_seq) = report.switch_commit_seq {
            if cur_seq > switch_seq {
                return Err(PfsError::rev_conflict(format!(
                    "cannot roll back primary storage pointer: post-switch commits exist (switch_seq={}, current_seq={}); perform a new forward migration (§15.1.4)",
                    switch_seq, cur_seq
                )));
            }
        }
    }
    let demoted = tx
        .execute(
            "UPDATE storage_roles SET role = 'replica'
             WHERE space_id = ?1 AND vault_id = ?2 AND instance_id = ?3 AND role = 'primary'",
            params![report.space_id, report.vault_id, report.target_instance_id],
        )
        .map_err(map_sql_err)?;
    let promoted = tx
        .execute(
            "UPDATE storage_roles SET role = 'primary'
             WHERE space_id = ?1 AND vault_id = ?2 AND instance_id = ?3",
            params![report.space_id, report.vault_id, report.source_instance_id],
        )
        .map_err(map_sql_err)?;
    if demoted != 1 || promoted != 1 {
        return Err(PfsError::rev_conflict(format!(
            "storage_roles changed concurrently during rollback (demoted={}, promoted={})",
            demoted, promoted
        )));
    }
    tx.commit().map_err(map_sql_err)?;
    Ok(())
}
