//! Two-phase idempotent GC state machine over `gc_intents` and `gc_provider_targets`
//! (`R01`, `R01b`, `R01c`, TDD v2.5 §9.1, §9.3, §10).
//!
//! Guarantees:
//! - Reference check + fence (`available` -> `deleting`) runs atomically under the
//!   publisher serialization boundary (`BEGIN IMMEDIATE` on `publisher_state`).
//! - All target rows are persisted with `not_dispatched` before dispatch.
//! - `not_dispatched` -> `may_be_in_flight` is COMMITTED BEFORE any network call.
//! - Timeouts, dropped responses, and generic errors ALWAYS map to `unknown` + quarantine.
//! - `failed` requires verifiable refusal/execution-failure proof AND object reverification.
//! - `cancelled_terminal` requires verifiable termination proof (cannot execute late)
//!   AND object reverification.
//! - Independent backup instances (`storage_roles.role = 'backup'`) and `backup_manifests`
//!   are strictly preserved from ordinary GC.

use crate::publisher::{get_publisher_state_conn, PublisherMode};
use pfs_catalog::{map_sql_err, CatalogDb};
use pfs_model::{
    canonical_json, new_uuid, now_ms, sha256_hex, BlobGenState, ErrorCode, EvidenceKind,
    GcDispatchState, PfsError, PfsResult,
};
use pfs_storage_contract::{
    DeleteOutcome, DeletePrecondition, DeleteStatusEvidence, StorageProvider, StorageTarget,
};
use rusqlite::{params, OptionalExtension, Transaction, TransactionBehavior};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GcTargetSpec {
    pub instance_id: String,
    pub locator: String,
    pub target_version: String,
    pub attempt_id: String,
    pub expected_etag: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GcPlanResult {
    pub intent_id: String,
    pub blob_id: String,
    pub generation_id: String,
    pub targets: Vec<GcTargetSpec>,
    pub excluded_backup_instances: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GcTargetState {
    pub intent_id: String,
    pub instance_id: String,
    pub locator: String,
    pub target_version: String,
    pub attempt_id: String,
    pub delete_request_id: Option<String>,
    pub dispatch_state: GcDispatchState,
    pub evidence_kind: Option<String>,
    pub termination_proof_json: Option<String>,
    pub reverified_digest: Option<String>,
    pub reverified_at_ms: Option<i64>,
}

/// Optional plaintext decryption verifier invoked during strict GC object reverification.
pub type DecryptVerifier<'a> = &'a dyn Fn(&[u8]) -> PfsResult<()>;

/// Check whether `generation_id` is healthy, `available`, and has no possibly-dispatched delete.
pub fn assert_generation_reusable(conn: &rusqlite::Connection, generation_id: &str) -> PfsResult<()> {
    let state_opt: Option<String> = conn
        .prepare_cached("SELECT state FROM blob_generations WHERE generation_id = ?1")
        .map_err(map_sql_err)?
        .query_row(params![generation_id], |r| r.get(0))
        .optional()
        .map_err(map_sql_err)?;
    let Some(state_str) = state_opt else {
        return Err(PfsError::not_found(format!(
            "generation '{}' not found",
            generation_id
        )));
    };
    let state = BlobGenState::parse(&state_str)
        .ok_or_else(|| PfsError::integrity(format!("unknown blob_generation state '{}'", state_str)))?;
    if state != BlobGenState::Available {
        return Err(PfsError::rev_conflict(format!(
            "generation '{}' is '{}' and fenced from new references (R01)",
            generation_id, state_str
        )));
    }
    let active_del: i64 = conn
        .prepare_cached(
            "SELECT count(*) FROM gc_provider_targets t
             JOIN gc_intents g ON g.intent_id = t.intent_id
             WHERE g.generation_id = ?1
               AND g.state != 'cancelled'
               AND t.dispatch_state IN ('may_be_in_flight','unknown','completed')",
        )
        .map_err(map_sql_err)?
        .query_row(params![generation_id], |r| r.get(0))
        .map_err(map_sql_err)?;
    if active_del > 0 {
        return Err(PfsError::rev_conflict(format!(
            "generation '{}' has a possibly-dispatched/unknown/completed delete and cannot be reused (R01c)",
            generation_id
        )));
    }
    Ok(())
}

fn find_active_references_in_tx(
    tx: &Transaction<'_>,
    blob_id: &str,
    generation_id: &str,
) -> PfsResult<Vec<String>> {
    let mut reasons = Vec::new();

    // 1. Active / retained AssetRevisions.
    let rev_count: i64 = tx
        .prepare_cached(
            "SELECT count(*) FROM asset_revisions
             WHERE blob_id = ?1 AND state NOT IN ('deleted', 'purged')",
        )
        .map_err(map_sql_err)?
        .query_row(params![blob_id], |r| r.get(0))
        .map_err(map_sql_err)?;
    if rev_count > 0 {
        reasons.push(format!("{} retained asset_revision(s) reference blob", rev_count));
    }

    // 2. Pending / in-flight / needs_review operations referencing blob_id or generation_id.
    let pending_ops: i64 = tx
        .prepare_cached(
            "SELECT count(*) FROM operations
             WHERE state IN ('accepted_local', 'pending_publish', 'needs_review')
               AND (instr(payload_json, ?1) > 0 OR instr(payload_json, ?2) > 0)",
        )
        .map_err(map_sql_err)?
        .query_row(params![blob_id, generation_id], |r| r.get(0))
        .map_err(map_sql_err)?;
    if pending_ops > 0 {
        reasons.push(format!("{} in-flight operation(s) reference blob/generation", pending_ops));
    }

    // 3. Independent backup manifests referencing blob_id or generation_id.
    let backup_refs: i64 = tx
        .prepare_cached(
            "SELECT count(*) FROM backup_manifests
             WHERE instr(manifest_json, ?1) > 0 OR instr(manifest_json, ?2) > 0",
        )
        .map_err(map_sql_err)?
        .query_row(params![blob_id, generation_id], |r| r.get(0))
        .map_err(map_sql_err)?;
    if backup_refs > 0 {
        reasons.push(format!("{} backup manifest(s) reference blob/generation", backup_refs));
    }

    // 4. Verified/partial history layers referencing blob_id or generation_id.
    let hist_refs: i64 = tx
        .prepare_cached(
            "SELECT count(*) FROM history_layers
             WHERE state IN ('verified', 'partial')
               AND ((manifest_ref IS NOT NULL AND (instr(manifest_ref, ?1) > 0 OR instr(manifest_ref, ?2) > 0))
                 OR (manifest_digest IS NOT NULL AND instr(manifest_digest, ?1) > 0))",
        )
        .map_err(map_sql_err)?
        .query_row(params![blob_id, generation_id], |r| r.get(0))
        .map_err(map_sql_err)?;
    if hist_refs > 0 {
        reasons.push(format!("{} history layer(s) reference blob/generation", hist_refs));
    }

    // 5. Unconsumed, unexpired command_plans referencing blob_id or generation_id.
    let plan_refs: i64 = tx
        .prepare_cached(
            "SELECT count(*) FROM command_plans
             WHERE consumed = 0 AND expires_at_ms > ?3
               AND (instr(intent_json, ?1) > 0 OR instr(intent_json, ?2) > 0)",
        )
        .map_err(map_sql_err)?
        .query_row(params![blob_id, generation_id, now_ms()], |r| r.get(0))
        .map_err(map_sql_err)?;
    if plan_refs > 0 {
        reasons.push(format!("{} active command plan(s) reference blob/generation", plan_refs));
    }

    // 6. Active durable jobs referencing blob_id or generation_id.
    let job_refs: i64 = tx
        .prepare_cached(
            "SELECT count(*) FROM jobs
             WHERE state IN ('queued', 'running', 'paused', 'needs_review')
               AND (instr(payload_json, ?1) > 0 OR instr(payload_json, ?2) > 0
                 OR (checkpoint_json IS NOT NULL
                     AND (instr(checkpoint_json, ?1) > 0 OR instr(checkpoint_json, ?2) > 0)))",
        )
        .map_err(map_sql_err)?
        .query_row(params![blob_id, generation_id], |r| r.get(0))
        .map_err(map_sql_err)?;
    if job_refs > 0 {
        reasons.push(format!("{} active job(s) reference blob/generation", job_refs));
    }

    Ok(reasons)
}

/// Phase 1 & 2 of GC (§9.3): atomically check references under the publisher serialization
/// boundary, exclude independent backup instances, persist immutable `gc_intents` + all
/// `gc_provider_targets` as `not_dispatched`, and fence `blob_generations` (`available` -> `deleting`).
#[allow(clippy::too_many_arguments)]
pub fn plan_and_fence_gc(
    db: &mut CatalogDb,
    space_id: &str,
    blob_id: &str,
    generation_id: &str,
    policy_json: &str,
) -> PfsResult<GcPlanResult> {
    let tx = Transaction::new_unchecked(db.conn_mut(), TransactionBehavior::Immediate)
        .map_err(map_sql_err)?;

    let Some(pub_state) = get_publisher_state_conn(&tx, space_id)? else {
        return Err(PfsError::not_found(format!(
            "publisher_state not initialized for space '{}'",
            space_id
        )));
    };
    if pub_state.state != PublisherMode::Active {
        return Err(PfsError::fork_detected(format!(
            "cannot run GC while publisher_state is '{}'",
            pub_state.state.as_str()
        )));
    }

    // Confirm generation exists and is currently `available`.
    let gen_row: Option<(String, String)> = tx
        .query_row(
            "SELECT blob_id, state FROM blob_generations WHERE generation_id = ?1",
            params![generation_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()
        .map_err(map_sql_err)?;
    let Some((row_blob, gen_state)) = gen_row else {
        return Err(PfsError::not_found(format!(
            "generation '{}' not found",
            generation_id
        )));
    };
    if row_blob != blob_id {
        return Err(PfsError::invalid("generation_id does not match blob_id"));
    }
    if gen_state != "available" {
        return Err(PfsError::rev_conflict(format!(
            "generation '{}' is '{}' and cannot enter a new GC plan",
            generation_id, gen_state
        )));
    }

    let refs = find_active_references_in_tx(&tx, blob_id, generation_id)?;
    if !refs.is_empty() {
        return Err(PfsError::rev_conflict(format!(
            "GC refused; generation still referenced: {}",
            refs.join("; ")
        )));
    }

    // Gather replicas for (blob_id, generation_id), strictly excluding independent backup role!
    let mut targets = Vec::new();
    let mut excluded_backup_instances = Vec::new();
    {
        let mut stmt = tx
            .prepare_cached(
                "SELECT r.instance_id, r.locator, r.target_version, r.status,
                        (SELECT sr.role FROM storage_roles sr
                         WHERE sr.space_id = ?3 AND sr.instance_id = r.instance_id
                         LIMIT 1) AS role
                 FROM object_replicas r
                 WHERE r.blob_id = ?1 AND r.generation_id = ?2
                 ORDER BY r.instance_id ASC",
            )
            .map_err(map_sql_err)?;
        let rows = stmt
            .query_map(params![blob_id, generation_id, space_id], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, Option<String>>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, Option<String>>(4)?,
                ))
            })
            .map_err(map_sql_err)?;

        for row in rows {
            let (instance_id, locator, target_version, status, role) = row.map_err(map_sql_err)?;
            if role.as_deref() == Some("backup") {
                excluded_backup_instances.push(instance_id);
                continue;
            }
            if status == "deleted" {
                continue;
            }
            let Some(ver) = target_version.filter(|v| !v.trim().is_empty()) else {
                return Err(PfsError::new(
                    ErrorCode::RevConflict,
                    format!(
                        "replica on instance '{}' lacks exact target_version; refusing imprecise GC delete",
                        instance_id
                    ),
                    "Verify exact object version/ETag before scheduling GC.",
                ));
            };
            targets.push(GcTargetSpec {
                instance_id,
                locator,
                target_version: ver,
                attempt_id: new_uuid(),
                expected_etag: None,
            });
        }
    }

    if targets.is_empty() {
        return Err(PfsError::invalid(
            "no eligible non-backup replicas with exact version_id to GC",
        ));
    }

    let intent_id = format!("gc-{}", new_uuid());
    let target_versions_json = canonical_json(&targets);
    let enriched_policy = json!({
        "raw_policy": serde_json::from_str::<Value>(policy_json).unwrap_or_else(|_| json!(policy_json)),
        "excluded_backup_instances": excluded_backup_instances,
        "planned_epoch": pub_state.epoch,
        "planned_seq": pub_state.last_seq,
    });

    tx.execute(
        "INSERT INTO gc_intents
         (intent_id, blob_id, generation_id, policy_json, target_versions_json,
          target_count, eligibility_state, state, changed_seq)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'eligible', 'fenced', ?7)",
        params![
            intent_id,
            blob_id,
            generation_id,
            canonical_json(&enriched_policy),
            target_versions_json,
            targets.len() as i64,
            pub_state.last_seq,
        ],
    )
    .map_err(map_sql_err)?;

    {
        let mut ins = tx
            .prepare_cached(
                "INSERT INTO gc_provider_targets
                 (intent_id, instance_id, locator, target_version, attempt_id,
                  delete_request_id, dispatch_state, evidence_kind, termination_proof_json,
                  reverified_digest, reverified_at_ms)
                 VALUES (?1, ?2, ?3, ?4, ?5, NULL, 'not_dispatched', NULL, NULL, NULL, NULL)",
            )
            .map_err(map_sql_err)?;
        for t in &targets {
            ins.execute(params![
                intent_id,
                t.instance_id,
                t.locator,
                t.target_version,
                t.attempt_id,
            ])
            .map_err(map_sql_err)?;
        }
    }

    // Fence generation atomically under the same publisher serialization boundary!
    let updated_gen = tx
        .execute(
            "UPDATE blob_generations SET state = 'deleting'
             WHERE generation_id = ?1 AND blob_id = ?2 AND state = 'available'",
            params![generation_id, blob_id],
        )
        .map_err(map_sql_err)?;
    if updated_gen != 1 {
        return Err(PfsError::rev_conflict(
            "generation state changed concurrently during GC fence",
        ));
    }

    // Verify publisher_state was not forked or changed concurrently (CAS boundary).
    let cas_ok = tx
        .execute(
            "UPDATE publisher_state SET changed_at_ms = ?1
             WHERE space_id = ?2 AND epoch = ?3 AND last_seq = ?4 AND state = 'active'",
            params![now_ms(), space_id, pub_state.epoch, pub_state.last_seq],
        )
        .map_err(map_sql_err)?;
    if cas_ok != 1 {
        return Err(PfsError::rev_conflict(
            "publisher_state CAS failed during GC fence; rolling back",
        ));
    }

    tx.commit().map_err(map_sql_err)?;
    Ok(GcPlanResult {
        intent_id,
        blob_id: blob_id.to_string(),
        generation_id: generation_id.to_string(),
        targets,
        excluded_backup_instances,
    })
}

/// Validate that a provider proof JSON is non-empty, binds the exact `request_id`,
/// and carries verifiable semantics for either `Refused`/`ExecutionFailed` or `Terminated`.
///
/// NOTE: Production provider adapters MUST authenticate/verify provider-issued proof evidence
/// (e.g. signed/verified API responses over TLS) before returning `Refused`/`CancelledTerminal`,
/// rather than trusting arbitrary unsigned JSON booleans from untrusted storage endpoints.
fn validate_proof_json(
    proof_json: &str,
    expected_request_id: &str,
    kind: EvidenceKind,
) -> bool {
    let Ok(val) = serde_json::from_str::<Value>(proof_json) else {
        return false;
    };
    let Some(obj) = val.as_object() else {
        return false;
    };
    if obj.is_empty() {
        return false;
    }
    let req_matches = obj
        .get("request_id")
        .and_then(Value::as_str)
        .is_some_and(|r| r == expected_request_id);
    if !req_matches {
        return false;
    }
    match kind {
        EvidenceKind::Terminated => {
            let cannot_late = obj
                .get("cannot_execute_late")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let cancelled_before = obj
                .get("cancelled_before_execution")
                .and_then(Value::as_bool)
                .unwrap_or(false)
                || obj
                    .get("terminated")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
            cannot_late && cancelled_before
        }
        EvidenceKind::Refused | EvidenceKind::ExecutionFailed => {
            let reason = obj.get("reason").and_then(Value::as_str).unwrap_or("");
            // "absent" means object is gone, so it cannot verify intact object preservation.
            if reason.eq_ignore_ascii_case("absent") {
                return false;
            }
            !reason.trim().is_empty()
                || obj.get("error_code").and_then(Value::as_str).is_some_and(|s| !s.is_empty())
                || obj.get("not_executed").and_then(Value::as_bool) == Some(true)
        }
    }
}

/// Sign a provider proof JSON payload with HMAC-SHA256 (returns envelope containing `signature_hmac_sha256`).
pub fn sign_proof_json(proof_json: &str, secret: &[u8]) -> PfsResult<String> {
    use hmac::{Hmac, Mac};
    use sha2::Sha256;
    type HmacSha256 = Hmac<Sha256>;
    let mut val: Value = serde_json::from_str(proof_json)
        .map_err(|e| PfsError::invalid(format!("invalid proof JSON: {}", e)))?;
    let canonical = serde_json::to_string(&val)
        .map_err(|e| PfsError::internal(e.to_string()))?;
    let mut mac = HmacSha256::new_from_slice(secret)
        .map_err(|_| PfsError::invalid("invalid HMAC secret"))?;
    mac.update(canonical.as_bytes());
    let sig = hex::encode(mac.finalize().into_bytes());
    let Some(obj) = val.as_object_mut() else {
        return Err(PfsError::invalid("proof JSON must be an object"));
    };
    obj.insert("signature_hmac_sha256".into(), Value::String(sig));
    serde_json::to_string(&val).map_err(|e| PfsError::internal(e.to_string()))
}

/// Verify an HMAC-SHA256 signed provider proof JSON and its GC semantics (`R01c`).
pub fn verify_signed_proof_json(
    proof_json: &str,
    expected_request_id: &str,
    kind: EvidenceKind,
    secret: &[u8],
) -> bool {
    use hmac::{Hmac, Mac};
    use sha2::Sha256;
    type HmacSha256 = Hmac<Sha256>;
    if !validate_proof_json(proof_json, expected_request_id, kind) {
        return false;
    }
    let Ok(mut val) = serde_json::from_str::<Value>(proof_json) else {
        return false;
    };
    let Some(obj) = val.as_object_mut() else {
        return false;
    };
    let Some(sig_hex) = obj
        .remove("signature_hmac_sha256")
        .and_then(|v| v.as_str().map(str::to_string))
    else {
        return false;
    };
    let Ok(sig_bytes) = hex::decode(sig_hex) else {
        return false;
    };
    let Ok(canonical) = serde_json::to_string(&val) else {
        return false;
    };
    let Ok(mut mac) = HmacSha256::new_from_slice(secret) else {
        return false;
    };
    mac.update(canonical.as_bytes());
    mac.verify_slice(&sig_bytes).is_ok()
}

/// Read back the exact version from `provider`, compare ciphertext SHA-256,
/// and optionally run plaintext decryption verification.
fn reverify_object(
    provider: &dyn StorageProvider,
    target: &StorageTarget,
    expected_version: &str,
    expected_cipher_digest: &str,
    decrypt_verifier: Option<DecryptVerifier<'_>>,
) -> PfsResult<String> {
    let info = provider
        .stat(target)?
        .ok_or_else(|| PfsError::not_found("reverification failed: object missing"))?;
    if info.version_id.as_deref() != Some(expected_version) {
        return Err(PfsError::rev_conflict(format!(
            "reverification failed: version changed (expected {}, got {:?})",
            expected_version, info.version_id
        )));
    }
    if info.is_weak_etag {
        return Err(PfsError::integrity(
            "reverification rejected weak ETag; cannot confirm exact object identity",
        ));
    }
    let read_target = StorageTarget {
        expected_version: Some(expected_version.to_string()),
        ..target.clone()
    };
    let bytes = provider.read(&read_target)?;
    let digest = sha256_hex(&bytes);
    if digest != expected_cipher_digest {
        return Err(PfsError::integrity(format!(
            "reverification digest mismatch: expected {}, got {}",
            expected_cipher_digest, digest
        )));
    }
    if let Some(verify_plain) = decrypt_verifier {
        verify_plain(&bytes)?;
    }
    Ok(digest)
}

fn load_generation_digest(conn: &rusqlite::Connection, generation_id: &str) -> PfsResult<String> {
    conn.query_row(
        "SELECT cipher_digest FROM blob_generations WHERE generation_id = ?1",
        params![generation_id],
        |r| r.get(0),
    )
    .map_err(map_sql_err)
}

fn mark_target_unknown_and_quarantine(
    db: &mut CatalogDb,
    intent_id: &str,
    instance_id: &str,
    locator: &str,
    target_version: &str,
    reason_json: Option<&str>,
) -> PfsResult<()> {
    let tx = Transaction::new_unchecked(db.conn_mut(), TransactionBehavior::Immediate)
        .map_err(map_sql_err)?;
    tx.execute(
        "UPDATE gc_provider_targets
         SET dispatch_state = 'unknown',
             termination_proof_json = COALESCE(?5, termination_proof_json)
         WHERE intent_id = ?1 AND instance_id = ?2 AND locator = ?3 AND target_version = ?4
           AND dispatch_state NOT IN ('completed')",
        params![intent_id, instance_id, locator, target_version, reason_json],
    )
    .map_err(map_sql_err)?;
    let gen_id: String = tx
        .query_row(
            "SELECT generation_id FROM gc_intents WHERE intent_id = ?1",
            params![intent_id],
            |r| r.get(0),
        )
        .map_err(map_sql_err)?;
    tx.execute(
        "UPDATE gc_intents SET state = 'quarantined'
         WHERE intent_id = ?1 AND state NOT IN ('cancelled', 'purged')",
        params![intent_id],
    )
    .map_err(map_sql_err)?;
    tx.execute(
        "UPDATE blob_generations SET state = 'quarantined'
         WHERE generation_id = ?1 AND state != 'deleted'",
        params![gen_id],
    )
    .map_err(map_sql_err)?;
    tx.execute(
        "UPDATE object_replicas SET status = 'quarantined'
         WHERE generation_id = ?1 AND instance_id = ?2 AND status != 'deleted'",
        params![gen_id, instance_id],
    )
    .map_err(map_sql_err)?;
    tx.commit().map_err(map_sql_err)?;
    Ok(())
}

fn update_intent_after_completion(tx: &Transaction<'_>, intent_id: &str) -> PfsResult<()> {
    let (gen_id, target_count): (String, i64) = tx
        .query_row(
            "SELECT generation_id, target_count FROM gc_intents WHERE intent_id = ?1",
            params![intent_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .map_err(map_sql_err)?;
    let completed_count: i64 = tx
        .query_row(
            "SELECT count(*) FROM gc_provider_targets WHERE intent_id = ?1 AND dispatch_state = 'completed'",
            params![intent_id],
            |r| r.get(0),
        )
        .map_err(map_sql_err)?;
    if completed_count == target_count {
        tx.execute(
            "UPDATE gc_intents SET state = 'completed'
             WHERE intent_id = ?1 AND state NOT IN ('cancelled', 'purged')",
            params![intent_id],
        )
        .map_err(map_sql_err)?;
        tx.execute(
            "UPDATE blob_generations SET state = 'deleted' WHERE generation_id = ?1",
            params![gen_id],
        )
        .map_err(map_sql_err)?;
    } else {
        tx.execute(
            "UPDATE gc_intents SET state = 'quarantined'
             WHERE intent_id = ?1 AND state NOT IN ('cancelled', 'purged')",
            params![intent_id],
        )
        .map_err(map_sql_err)?;
        tx.execute(
            "UPDATE blob_generations SET state = 'quarantined'
             WHERE generation_id = ?1 AND state != 'deleted'",
            params![gen_id],
        )
        .map_err(map_sql_err)?;
    }
    Ok(())
}

/// Phase 3 of GC (§9.3, R01c):
/// 1. Commits `not_dispatched` -> `may_be_in_flight` + `delete_request_id` BEFORE network call.
/// 2. Calls `provider.delete_exact(...)`.
/// 3. Records `completed`, verified `failed` (only with proof + reverification), or `unknown` + quarantine.
#[allow(clippy::too_many_arguments)]
pub fn dispatch_gc_target(
    db: &mut CatalogDb,
    intent_id: &str,
    instance_id: &str,
    locator: &str,
    target_version: &str,
    scope: &str,
    expected_etag: Option<String>,
    provider: &dyn StorageProvider,
    decrypt_verifier: Option<DecryptVerifier<'_>>,
) -> PfsResult<GcTargetState> {
    if provider.instance_id() != instance_id {
        return Err(PfsError::invalid(
            "provider instance_id does not match GC target instance_id",
        ));
    }

    // Refuse to dispatch against an independent backup role instance even if invoked directly!
    let is_backup: i64 = db
        .conn()
        .query_row(
            "SELECT count(*) FROM storage_roles WHERE instance_id = ?1 AND role = 'backup'",
            params![instance_id],
            |r| r.get(0),
        )
        .map_err(map_sql_err)?;
    if is_backup > 0 {
        return Err(PfsError::rev_conflict(
            "ordinary GC MUST NEVER dispatch delete against an independent backup instance (§9.1/§9.3)",
        ));
    }

    // Phase A: DURABLY persist `may_be_in_flight` BEFORE touching the network!
    let (delete_request_id, generation_id, expected_cipher_digest) = {
        let tx = Transaction::new_unchecked(db.conn_mut(), TransactionBehavior::Immediate)
            .map_err(map_sql_err)?;
        let (intent_state, gen_id): (String, String) = tx
            .query_row(
                "SELECT state, generation_id FROM gc_intents WHERE intent_id = ?1",
                params![intent_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .map_err(map_sql_err)?;
        if matches!(intent_state.as_str(), "cancelled" | "purged") {
            return Err(PfsError::rev_conflict(format!(
                "GC intent '{}' is already terminal ('{}')",
                intent_id, intent_state
            )));
        }
        let cur_dispatch: String = tx
            .query_row(
                "SELECT dispatch_state FROM gc_provider_targets
                 WHERE intent_id = ?1 AND instance_id = ?2 AND locator = ?3 AND target_version = ?4",
                params![intent_id, instance_id, locator, target_version],
                |r| r.get(0),
            )
            .map_err(map_sql_err)?;
        if cur_dispatch != "not_dispatched" {
            return Err(PfsError::rev_conflict(format!(
                "GC target is already '{}'; refusing blind re-dispatch",
                cur_dispatch
            )));
        }
        let req_id = format!("gc-del-{}", new_uuid());
        let updated = tx
            .execute(
                "UPDATE gc_provider_targets
                 SET dispatch_state = 'may_be_in_flight', delete_request_id = ?1
                 WHERE intent_id = ?2 AND instance_id = ?3 AND locator = ?4 AND target_version = ?5
                   AND dispatch_state = 'not_dispatched'",
                params![req_id, intent_id, instance_id, locator, target_version],
            )
            .map_err(map_sql_err)?;
        if updated != 1 {
            return Err(PfsError::rev_conflict(
                "failed to transition GC target to may_be_in_flight",
            ));
        }
        tx.execute(
            "UPDATE gc_intents SET state = 'dispatched'
             WHERE intent_id = ?1 AND state = 'fenced'",
            params![intent_id],
        )
        .map_err(map_sql_err)?;
        let cipher_digest = load_generation_digest(&tx, &gen_id)?;
        tx.commit().map_err(map_sql_err)?;
        (req_id, gen_id, cipher_digest)
    };

    // Phase B: Network call occurs strictly AFTER `may_be_in_flight` is durable on disk.
    let target = StorageTarget {
        instance_id: instance_id.to_string(),
        scope: scope.to_string(),
        locator: locator.to_string(),
        expected_version: Some(target_version.to_string()),
    };
    let pre = DeletePrecondition {
        expected_version: target_version.to_string(),
        expected_etag,
        allow_weak_etag: false,
    };

    match provider.delete_exact(&target, &pre, &delete_request_id) {
        Ok(DeleteOutcome::Completed { .. }) => {
            let tx = Transaction::new_unchecked(db.conn_mut(), TransactionBehavior::Immediate)
                .map_err(map_sql_err)?;
            tx.execute(
                "UPDATE gc_provider_targets SET dispatch_state = 'completed'
                 WHERE intent_id = ?1 AND instance_id = ?2 AND locator = ?3 AND target_version = ?4",
                params![intent_id, instance_id, locator, target_version],
            )
            .map_err(map_sql_err)?;
            tx.execute(
                "UPDATE object_replicas SET status = 'deleted'
                 WHERE generation_id = ?1 AND instance_id = ?2",
                params![generation_id, instance_id],
            )
            .map_err(map_sql_err)?;
            update_intent_after_completion(&tx, intent_id)?;
            tx.commit().map_err(map_sql_err)?;
        }
        Ok(DeleteOutcome::Refused {
            delete_request_id: resp_id,
            evidence_kind,
            proof_json,
        }) => {
            let proof_ok = matches!(
                evidence_kind,
                EvidenceKind::Refused | EvidenceKind::ExecutionFailed
            ) && resp_id == delete_request_id
                && validate_proof_json(&proof_json, &delete_request_id, evidence_kind);
            if proof_ok {
                if let Ok(reverified_digest) = reverify_object(
                    provider,
                    &target,
                    target_version,
                    &expected_cipher_digest,
                    decrypt_verifier,
                ) {
                    db.conn()
                        .execute(
                            "UPDATE gc_provider_targets
                             SET dispatch_state = 'failed',
                                 evidence_kind = ?5,
                                 termination_proof_json = ?6,
                                 reverified_digest = ?7,
                                 reverified_at_ms = ?8
                             WHERE intent_id = ?1 AND instance_id = ?2 AND locator = ?3 AND target_version = ?4",
                            params![
                                intent_id,
                                instance_id,
                                locator,
                                target_version,
                                evidence_kind.as_str(),
                                proof_json,
                                reverified_digest,
                                now_ms(),
                            ],
                        )
                        .map_err(map_sql_err)?;
                } else {
                    mark_target_unknown_and_quarantine(
                        db,
                        intent_id,
                        instance_id,
                        locator,
                        target_version,
                        Some(&proof_json),
                    )?;
                }
            } else {
                mark_target_unknown_and_quarantine(
                    db,
                    intent_id,
                    instance_id,
                    locator,
                    target_version,
                    Some(&proof_json),
                )?;
            }
        }
        Ok(DeleteOutcome::Unknown { reason, .. }) => {
            let note = json!({"reason": reason, "request_id": delete_request_id}).to_string();
            mark_target_unknown_and_quarantine(
                db,
                intent_id,
                instance_id,
                locator,
                target_version,
                Some(&note),
            )?;
        }
        Err(err) => {
            // Generic error / timeout / network failure ALWAYS maps to `unknown` + quarantine (R01c)!
            let note = json!({"error_code": err.code, "message": err.message, "request_id": delete_request_id}).to_string();
            mark_target_unknown_and_quarantine(
                db,
                intent_id,
                instance_id,
                locator,
                target_version,
                Some(&note),
            )?;
        }
    }

    get_gc_target_state(db, intent_id, instance_id, locator, target_version)
}

fn apply_status_evidence(
    db: &mut CatalogDb,
    intent_id: &str,
    instance_id: &str,
    locator: &str,
    target_version: &str,
    scope: &str,
    delete_request_id: &str,
    generation_id: &str,
    expected_cipher_digest: &str,
    evidence: PfsResult<DeleteStatusEvidence>,
    provider: &dyn StorageProvider,
    decrypt_verifier: Option<DecryptVerifier<'_>>,
) -> PfsResult<GcTargetState> {
    let target = StorageTarget {
        instance_id: instance_id.to_string(),
        scope: scope.to_string(),
        locator: locator.to_string(),
        expected_version: Some(target_version.to_string()),
    };

    match evidence {
        Ok(DeleteStatusEvidence::Completed { .. }) => {
            let tx = Transaction::new_unchecked(db.conn_mut(), TransactionBehavior::Immediate)
                .map_err(map_sql_err)?;
            tx.execute(
                "UPDATE gc_provider_targets SET dispatch_state = 'completed'
                 WHERE intent_id = ?1 AND instance_id = ?2 AND locator = ?3 AND target_version = ?4",
                params![intent_id, instance_id, locator, target_version],
            )
            .map_err(map_sql_err)?;
            tx.execute(
                "UPDATE object_replicas SET status = 'deleted'
                 WHERE generation_id = ?1 AND instance_id = ?2",
                params![generation_id, instance_id],
            )
            .map_err(map_sql_err)?;
            update_intent_after_completion(&tx, intent_id)?;
            tx.commit().map_err(map_sql_err)?;
        }
        Ok(DeleteStatusEvidence::CancelledTerminal {
            delete_request_id: resp_id,
            proof_json,
            ..
        }) => {
            let proof_ok = resp_id == delete_request_id
                && validate_proof_json(&proof_json, delete_request_id, EvidenceKind::Terminated);
            if proof_ok {
                if let Ok(reverified_digest) = reverify_object(
                    provider,
                    &target,
                    target_version,
                    expected_cipher_digest,
                    decrypt_verifier,
                ) {
                    db.conn()
                        .execute(
                            "UPDATE gc_provider_targets
                             SET dispatch_state = 'cancelled_terminal',
                                 evidence_kind = 'terminated',
                                 termination_proof_json = ?5,
                                 reverified_digest = ?6,
                                 reverified_at_ms = ?7
                             WHERE intent_id = ?1 AND instance_id = ?2 AND locator = ?3 AND target_version = ?4",
                            params![
                                intent_id,
                                instance_id,
                                locator,
                                target_version,
                                proof_json,
                                reverified_digest,
                                now_ms(),
                            ],
                        )
                        .map_err(map_sql_err)?;
                } else {
                    mark_target_unknown_and_quarantine(
                        db,
                        intent_id,
                        instance_id,
                        locator,
                        target_version,
                        Some(&proof_json),
                    )?;
                }
            } else {
                mark_target_unknown_and_quarantine(
                    db,
                    intent_id,
                    instance_id,
                    locator,
                    target_version,
                    Some(&proof_json),
                )?;
            }
        }
        Ok(DeleteStatusEvidence::ExecutionFailedNoEffect {
            delete_request_id: resp_id,
            evidence_kind,
            proof_json,
            ..
        }) => {
            let proof_ok = matches!(
                evidence_kind,
                EvidenceKind::Refused | EvidenceKind::ExecutionFailed
            ) && resp_id == delete_request_id
                && validate_proof_json(&proof_json, delete_request_id, evidence_kind);
            if proof_ok {
                if let Ok(reverified_digest) = reverify_object(
                    provider,
                    &target,
                    target_version,
                    expected_cipher_digest,
                    decrypt_verifier,
                ) {
                    db.conn()
                        .execute(
                            "UPDATE gc_provider_targets
                             SET dispatch_state = 'failed',
                                 evidence_kind = ?5,
                                 termination_proof_json = ?6,
                                 reverified_digest = ?7,
                                 reverified_at_ms = ?8
                             WHERE intent_id = ?1 AND instance_id = ?2 AND locator = ?3 AND target_version = ?4",
                            params![
                                intent_id,
                                instance_id,
                                locator,
                                target_version,
                                evidence_kind.as_str(),
                                proof_json,
                                reverified_digest,
                                now_ms(),
                            ],
                        )
                        .map_err(map_sql_err)?;
                } else {
                    mark_target_unknown_and_quarantine(
                        db,
                        intent_id,
                        instance_id,
                        locator,
                        target_version,
                        Some(&proof_json),
                    )?;
                }
            } else {
                mark_target_unknown_and_quarantine(
                    db,
                    intent_id,
                    instance_id,
                    locator,
                    target_version,
                    Some(&proof_json),
                )?;
            }
        }
        Ok(DeleteStatusEvidence::StillInFlightOrUnknown { reason, .. }) => {
            let note = json!({"reason": reason, "request_id": delete_request_id}).to_string();
            mark_target_unknown_and_quarantine(
                db,
                intent_id,
                instance_id,
                locator,
                target_version,
                Some(&note),
            )?;
        }
        Err(err) => {
            let note = json!({"error_code": err.code, "message": err.message, "request_id": delete_request_id}).to_string();
            mark_target_unknown_and_quarantine(
                db,
                intent_id,
                instance_id,
                locator,
                target_version,
                Some(&note),
            )?;
        }
    }

    get_gc_target_state(db, intent_id, instance_id, locator, target_version)
}

/// Request terminal cancellation for a `may_be_in_flight` or `unknown` target (R01c).
#[allow(clippy::too_many_arguments)]
pub fn attempt_cancel_gc_target(
    db: &mut CatalogDb,
    intent_id: &str,
    instance_id: &str,
    locator: &str,
    target_version: &str,
    scope: &str,
    provider: &dyn StorageProvider,
    decrypt_verifier: Option<DecryptVerifier<'_>>,
) -> PfsResult<GcTargetState> {
    let cur = get_gc_target_state(db, intent_id, instance_id, locator, target_version)?;
    if cur.dispatch_state == GcDispatchState::NotDispatched {
        return Ok(cur);
    }
    let Some(req_id) = cur.delete_request_id.clone() else {
        return Err(PfsError::integrity(
            "may_be_in_flight/unknown GC target missing delete_request_id",
        ));
    };
    let gen_id: String = db
        .conn()
        .query_row(
            "SELECT generation_id FROM gc_intents WHERE intent_id = ?1",
            params![intent_id],
            |r| r.get(0),
        )
        .map_err(map_sql_err)?;
    let cipher_digest = load_generation_digest(db.conn(), &gen_id)?;
    let ev = provider.cancel_delete(&req_id);
    apply_status_evidence(
        db,
        intent_id,
        instance_id,
        locator,
        target_version,
        scope,
        &req_id,
        &gen_id,
        &cipher_digest,
        ev,
        provider,
        decrypt_verifier,
    )
}

/// Reconcile a `may_be_in_flight` or `unknown` target via `provider.delete_status(...)` (R01b).
#[allow(clippy::too_many_arguments)]
pub fn reconcile_gc_target_status(
    db: &mut CatalogDb,
    intent_id: &str,
    instance_id: &str,
    locator: &str,
    target_version: &str,
    scope: &str,
    provider: &dyn StorageProvider,
    decrypt_verifier: Option<DecryptVerifier<'_>>,
) -> PfsResult<GcTargetState> {
    let cur = get_gc_target_state(db, intent_id, instance_id, locator, target_version)?;
    if cur.dispatch_state == GcDispatchState::NotDispatched
        || cur.dispatch_state == GcDispatchState::Completed
    {
        return Ok(cur);
    }
    let Some(req_id) = cur.delete_request_id.clone() else {
        return Err(PfsError::integrity(
            "GC target missing delete_request_id during reconciliation",
        ));
    };
    let gen_id: String = db
        .conn()
        .query_row(
            "SELECT generation_id FROM gc_intents WHERE intent_id = ?1",
            params![intent_id],
            |r| r.get(0),
        )
        .map_err(map_sql_err)?;
    let cipher_digest = load_generation_digest(db.conn(), &gen_id)?;
    let ev = provider.delete_status(&req_id);
    apply_status_evidence(
        db,
        intent_id,
        instance_id,
        locator,
        target_version,
        scope,
        &req_id,
        &gen_id,
        &cipher_digest,
        ev,
        provider,
        decrypt_verifier,
    )
}

/// Cancel a GC intent and lift the generation fence ONLY when every single planned target is
/// in `not_dispatched`, or `failed` / `cancelled_terminal` with proof + reverification (§9.3).
pub fn cancel_gc_intent(db: &mut CatalogDb, intent_id: &str) -> PfsResult<()> {
    let tx = Transaction::new_unchecked(db.conn_mut(), TransactionBehavior::Immediate)
        .map_err(map_sql_err)?;
    let (gen_id, target_count): (String, i64) = tx
        .query_row(
            "SELECT generation_id, target_count FROM gc_intents WHERE intent_id = ?1",
            params![intent_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .map_err(map_sql_err)?;
    let actual_count: i64 = tx
        .query_row(
            "SELECT count(*) FROM gc_provider_targets WHERE intent_id = ?1",
            params![intent_id],
            |r| r.get(0),
        )
        .map_err(map_sql_err)?;
    if actual_count != target_count {
        return Err(PfsError::rev_conflict(
            "cannot cancel GC intent: not all planned targets are accounted for",
        ));
    }

    let unsafe_count: i64 = tx
        .query_row(
            "SELECT count(*) FROM gc_provider_targets
             WHERE intent_id = ?1
               AND (dispatch_state NOT IN ('not_dispatched', 'failed', 'cancelled_terminal')
                 OR (dispatch_state IN ('failed', 'cancelled_terminal')
                     AND (evidence_kind IS NULL OR termination_proof_json IS NULL
                          OR reverified_digest IS NULL OR reverified_at_ms IS NULL)))",
            params![intent_id],
            |r| r.get(0),
        )
        .map_err(map_sql_err)?;
    if unsafe_count > 0 {
        return Err(PfsError::rev_conflict(
            "cannot cancel GC intent: one or more targets may still be in flight, unknown, deleted, or unverified (R01c)",
        ));
    }

    tx.execute(
        "UPDATE gc_intents SET eligibility_state = 'cancelled', state = 'cancelled'
         WHERE intent_id = ?1",
        params![intent_id],
    )
    .map_err(map_sql_err)?;

    // Restore generation to `available` only if NO other non-cancelled GC intent references it.
    let other_active: i64 = tx
        .query_row(
            "SELECT count(*) FROM gc_intents
             WHERE generation_id = ?1 AND intent_id != ?2 AND state != 'cancelled'",
            params![gen_id, intent_id],
            |r| r.get(0),
        )
        .map_err(map_sql_err)?;
    if other_active == 0 {
        tx.execute(
            "UPDATE blob_generations SET state = 'available'
             WHERE generation_id = ?1 AND state IN ('deleting', 'quarantined')",
            params![gen_id],
        )
        .map_err(map_sql_err)?;
        tx.execute(
            "UPDATE object_replicas SET status = 'healthy'
             WHERE generation_id = ?1 AND status = 'quarantined'
               AND instance_id IN (SELECT instance_id FROM gc_provider_targets WHERE intent_id = ?2)",
            params![gen_id, intent_id],
        )
        .map_err(map_sql_err)?;
    }
    tx.commit().map_err(map_sql_err)?;
    Ok(())
}

/// Finalize a completed GC intent to `purged` once audit, tombstone, and backup consistency pass.
pub fn purge_gc_intent(db: &mut CatalogDb, intent_id: &str, audit_verified: bool) -> PfsResult<()> {
    if !audit_verified {
        return Err(PfsError::rev_conflict(
            "cannot purge GC intent before audit and backup consistency are verified",
        ));
    }
    let tx = Transaction::new_unchecked(db.conn_mut(), TransactionBehavior::Immediate)
        .map_err(map_sql_err)?;
    let (blob_id, gen_id, state, target_count): (String, String, String, i64) = tx
        .query_row(
            "SELECT blob_id, generation_id, state, target_count FROM gc_intents WHERE intent_id = ?1",
            params![intent_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .map_err(map_sql_err)?;
    if state != "completed" {
        return Err(PfsError::rev_conflict(format!(
            "cannot purge GC intent in state '{}' (expected 'completed')",
            state
        )));
    }
    let completed_count: i64 = tx
        .query_row(
            "SELECT count(*) FROM gc_provider_targets WHERE intent_id = ?1 AND dispatch_state = 'completed'",
            params![intent_id],
            |r| r.get(0),
        )
        .map_err(map_sql_err)?;
    let total_targets: i64 = tx
        .query_row(
            "SELECT count(*) FROM gc_provider_targets WHERE intent_id = ?1",
            params![intent_id],
            |r| r.get(0),
        )
        .map_err(map_sql_err)?;
    if total_targets != target_count || completed_count != target_count {
        return Err(PfsError::rev_conflict(format!(
            "cannot purge GC intent '{}': completed {}/{} of {} planned targets",
            intent_id, completed_count, total_targets, target_count
        )));
    }
    tx.execute(
        "UPDATE gc_intents SET state = 'purged' WHERE intent_id = ?1",
        params![intent_id],
    )
    .map_err(map_sql_err)?;
    tx.execute(
        "INSERT OR IGNORE INTO tombstones (tombstone_id, entity, entity_id, deleted_ver, retention_until_ms, state)
         VALUES (?1, 'blob_generation', ?2, ?3, NULL, 'purged')",
        params![format!("ts-{}", intent_id), gen_id, blob_id],
    )
    .map_err(map_sql_err)?;
    tx.commit().map_err(map_sql_err)?;
    Ok(())
}

/// Crash-recovery sweep for all non-terminal GC intents (`R01b`).
/// Leaves any `may_be_in_flight` target quarantined (NEVER reverts to `not_dispatched`)!
pub fn sweep_pending_gc_intents_after_restart(db: &mut CatalogDb) -> PfsResult<Vec<String>> {
    let tx = Transaction::new_unchecked(db.conn_mut(), TransactionBehavior::Immediate)
        .map_err(map_sql_err)?;
    let mut intent_ids = Vec::new();
    {
        let mut stmt = tx
            .prepare_cached(
                "SELECT intent_id FROM gc_intents WHERE state NOT IN ('cancelled', 'purged')",
            )
            .map_err(map_sql_err)?;
        let rows = stmt
            .query_map([], |r| r.get::<_, String>(0))
            .map_err(map_sql_err)?;
        for r in rows {
            intent_ids.push(r.map_err(map_sql_err)?);
        }
    }
    let mut quarantined = Vec::new();
    for iid in intent_ids {
        let in_flight: i64 = tx
            .query_row(
                "SELECT count(*) FROM gc_provider_targets
                 WHERE intent_id = ?1 AND dispatch_state IN ('may_be_in_flight', 'unknown')",
                params![iid],
                |r| r.get(0),
            )
            .map_err(map_sql_err)?;
        if in_flight > 0 {
            let gen_id: String = tx
                .query_row(
                    "SELECT generation_id FROM gc_intents WHERE intent_id = ?1",
                    params![iid],
                    |r| r.get(0),
                )
                .map_err(map_sql_err)?;
            tx.execute(
                "UPDATE gc_intents SET state = 'quarantined' WHERE intent_id = ?1",
                params![iid],
            )
            .map_err(map_sql_err)?;
            tx.execute(
                "UPDATE blob_generations SET state = 'quarantined'
                 WHERE generation_id = ?1 AND state != 'deleted'",
                params![gen_id],
            )
            .map_err(map_sql_err)?;
            quarantined.push(iid);
        }
    }
    tx.commit().map_err(map_sql_err)?;
    Ok(quarantined)
}

pub fn get_gc_target_state(
    db: &CatalogDb,
    intent_id: &str,
    instance_id: &str,
    locator: &str,
    target_version: &str,
) -> PfsResult<GcTargetState> {
    db.conn()
        .query_row(
            "SELECT intent_id, instance_id, locator, target_version, attempt_id,
                    delete_request_id, dispatch_state, evidence_kind,
                    termination_proof_json, reverified_digest, reverified_at_ms
             FROM gc_provider_targets
             WHERE intent_id = ?1 AND instance_id = ?2 AND locator = ?3 AND target_version = ?4",
            params![intent_id, instance_id, locator, target_version],
            |r| {
                let ds: String = r.get(6)?;
                Ok(GcTargetState {
                    intent_id: r.get(0)?,
                    instance_id: r.get(1)?,
                    locator: r.get(2)?,
                    target_version: r.get(3)?,
                    attempt_id: r.get(4)?,
                    delete_request_id: r.get(5)?,
                    dispatch_state: GcDispatchState::parse(&ds)
                        .unwrap_or(GcDispatchState::Unknown),
                    evidence_kind: r.get(7)?,
                    termination_proof_json: r.get(8)?,
                    reverified_digest: r.get(9)?,
                    reverified_at_ms: r.get(10)?,
                })
            },
        )
        .map_err(map_sql_err)
}

/// Record a verified independent backup set & manifest (§8.4, §9.1).
/// Rejects instances that are not assigned the `backup` role or fail domain independence.
#[allow(clippy::too_many_arguments)]
pub fn record_independent_backup(
    db: &CatalogDb,
    backup_id: &str,
    space_id: &str,
    kind: &str,
    instance_id: &str,
    snapshot_ref: &str,
    commit_epoch: &str,
    commit_seq: i64,
    commit_hash: &str,
    manifest_json: &str,
    completed: bool,
) -> PfsResult<()> {
    let role_opt: Option<String> = db
        .conn()
        .query_row(
            "SELECT role FROM storage_roles WHERE space_id = ?1 AND instance_id = ?2 LIMIT 1",
            params![space_id, instance_id],
            |r| r.get(0),
        )
        .optional()
        .map_err(map_sql_err)?;
    if role_opt.as_deref() != Some("backup") {
        return Err(PfsError::invalid(format!(
            "instance '{}' does not have role 'backup' in space '{}'",
            instance_id, space_id
        )));
    }
    let (backup_fd, backup_root): (Option<String>, String) = db
        .conn()
        .query_row(
            "SELECT failure_domain, root_identity FROM storage_instances WHERE instance_id = ?1",
            params![instance_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .map_err(map_sql_err)?;
    let mut independent = backup_fd
        .as_deref()
        .is_some_and(|fd| !fd.trim().is_empty());
    if independent {
        let mut stmt = db
            .conn()
            .prepare_cached(
                "SELECT si.failure_domain, si.root_identity
                 FROM storage_instances si
                 JOIN storage_roles sr ON sr.instance_id = si.instance_id AND sr.space_id = si.space_id
                 WHERE si.space_id = ?1 AND sr.role IN ('primary', 'replica')",
            )
            .map_err(map_sql_err)?;
        let rows = stmt
            .query_map(params![space_id], |r| {
                Ok((r.get::<_, Option<String>>(0)?, r.get::<_, String>(1)?))
            })
            .map_err(map_sql_err)?;
        for row in rows {
            let (other_fd, other_root) = row.map_err(map_sql_err)?;
            if other_fd.as_deref() == backup_fd.as_deref()
                || pfs_storage_contract::roots_overlap(&backup_root, &other_root)
            {
                independent = false;
                break;
            }
        }
    }
    let independent = if independent { 1i64 } else { 0i64 };
    let now = now_ms();
    db.conn()
        .execute(
            "INSERT INTO backups (backup_id, kind, instance_id, snapshot_ref, retention_json, independent_failure_domain, verified_at_ms)
             VALUES (?1, ?2, ?3, ?4, '{}', ?5, ?6)
             ON CONFLICT(backup_id) DO UPDATE SET
               independent_failure_domain = ?5,
               verified_at_ms = COALESCE(?6, backups.verified_at_ms)",
            params![
                backup_id,
                kind,
                instance_id,
                snapshot_ref,
                independent,
                if completed { Some(now) } else { None::<i64> },
            ],
        )
        .map_err(map_sql_err)?;
    db.conn()
        .execute(
            "INSERT INTO backup_manifests
             (backup_id, space_id, commit_epoch, commit_seq, commit_hash, manifest_json, completed, completed_at_ms)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
             ON CONFLICT(backup_id) DO UPDATE SET
               manifest_json = ?6, completed = ?7, completed_at_ms = ?8",
            params![
                backup_id,
                space_id,
                commit_epoch,
                commit_seq,
                commit_hash,
                manifest_json,
                completed as i64,
                if completed { Some(now) } else { None::<i64> },
            ],
        )
        .map_err(map_sql_err)?;
    Ok(())
}

#[cfg(test)]
mod signed_proof_tests {
    use super::*;

    #[test]
    fn signed_gc_termination_proof_verifies_and_rejects_tampering() {
        let raw = r#"{"request_id":"req-1","terminated":true,"cannot_execute_late":true}"#;
        let secret = b"provider-hmac-secret-key-v1";
        let signed = sign_proof_json(raw, secret).unwrap();
        assert!(verify_signed_proof_json(&signed, "req-1", EvidenceKind::Terminated, secret));
        // Unsigned proof must fail signed verification.
        assert!(!verify_signed_proof_json(raw, "req-1", EvidenceKind::Terminated, secret));
        // Wrong request ID or wrong secret must fail.
        assert!(!verify_signed_proof_json(&signed, "req-2", EvidenceKind::Terminated, secret));
        assert!(!verify_signed_proof_json(&signed, "req-1", EvidenceKind::Terminated, b"wrong"));
        // Tampered payload must fail.
        let tampered = signed.replace("req-1", "req-X");
        assert!(!verify_signed_proof_json(&tampered, "req-X", EvidenceKind::Terminated, secret));
    }
}
