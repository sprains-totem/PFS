//! Source-release safety gate and local cache eviction policy (TDD v2.5 §7.3).

use pfs_catalog::{map_sql_err, CatalogDb};
use pfs_model::PfsResult;
use pfs_storage_contract::roots_overlap;
use rusqlite::{params, OptionalExtension};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SourceReleaseRequest {
    pub space_id: String,
    pub asset_id: String,
    pub rev_id: String,
    pub blob_id: String,
    pub generation_id: String,
    pub local_plain_sha256: String,
    pub expected_plain_sha256: String,
    pub user_confirmed: bool,
    pub recovery_drill_verified: bool,
    pub supports_system_trash: bool,
    pub is_readonly_observed_source: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SourceReleaseAction {
    MoveToSystemTrash,
    ManualGuidanceOnly,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SourceReleaseDecision {
    pub allowed: bool,
    pub action: Option<SourceReleaseAction>,
    pub blocking_reasons: Vec<String>,
    pub verified_primary_instance: Option<String>,
    pub verified_backup_instance: Option<String>,
}

/// Evaluate whether a managed local/mobile original may be released (requested into system trash)
/// per TDD v2.5 §7.3.
///
/// Requires ALL of:
/// - Not a read-only observed source
/// - Explicit user confirmation & completed recovery drill
/// - Local plaintext SHA-256 matches verified expected digest
/// - Revision is current & active for the asset
/// - Generation is healthy `available` with ZERO possibly-dispatched/unknown/completed GC deletes
/// - At least one primary/replica copy verified at `decrypt_plaintext`
/// - At least one independent backup copy on a distinct `failure_domain` and non-overlapping root,
///   verified at `destination_cipher_readback` or `decrypt_plaintext`, covered by a completed
///   `backup_manifests` row with `backups.independent_failure_domain = 1`
pub fn evaluate_source_release(
    db: &CatalogDb,
    req: &SourceReleaseRequest,
) -> PfsResult<SourceReleaseDecision> {
    let mut reasons = Vec::new();
    let conn = db.conn();

    if req.is_readonly_observed_source {
        reasons.push("read-only observed sources never support automatic original deletion".into());
    }
    if !req.user_confirmed {
        reasons.push("explicit user confirmation is required before releasing original".into());
    }
    if !req.recovery_drill_verified {
        reasons.push("recovery drill has not been verified for this vault/backup policy".into());
    }
    if req.local_plain_sha256.len() != 64
        || req.local_plain_sha256 != req.expected_plain_sha256
    {
        reasons.push("local plaintext digest does not match verified expected digest".into());
    }

    // Check current revision belongs to asset and references blob_id.
    let rev_row: Option<(Option<String>, Option<String>, String)> = conn
        .query_row(
            "SELECT a.current_rev_id, r.blob_id, r.state
             FROM assets a
             JOIN asset_revisions r ON r.rev_id = ?2 AND r.asset_id = a.asset_id
             WHERE a.asset_id = ?1 AND a.space_id = ?3",
            params![req.asset_id, req.rev_id, req.space_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()
        .map_err(map_sql_err)?;
    match rev_row {
        None => reasons.push("asset/revision not found in space".into()),
        Some((cur_rev, blob_opt, rev_state)) => {
            if cur_rev.as_deref() != Some(req.rev_id.as_str()) {
                reasons.push("revision is not the asset's current_rev_id".into());
            }
            if blob_opt.as_deref() != Some(req.blob_id.as_str()) {
                reasons.push("revision does not reference the specified blob_id".into());
            }
            if rev_state != "active" {
                reasons.push(format!("revision state is '{}' (expected 'active')", rev_state));
            }
        }
    }

    // Check generation health & GC fence.
    let gen_state: Option<(String, String)> = conn
        .query_row(
            "SELECT blob_id, state FROM blob_generations WHERE generation_id = ?1",
            params![req.generation_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()
        .map_err(map_sql_err)?;
    match gen_state {
        None => reasons.push("blob_generation not found".into()),
        Some((bid, st)) => {
            if bid != req.blob_id {
                reasons.push("generation_id does not belong to blob_id".into());
            }
            if st != "available" {
                reasons.push(format!(
                    "generation state is '{}' (must be 'available', not fenced/deleting/quarantined)",
                    st
                ));
            }
        }
    }
    let gc_active: i64 = conn
        .query_row(
            "SELECT count(*) FROM gc_provider_targets t
             JOIN gc_intents g ON g.intent_id = t.intent_id
             WHERE g.generation_id = ?1
               AND g.state != 'cancelled'
               AND t.dispatch_state IN ('may_be_in_flight','unknown','completed')",
            params![req.generation_id],
            |r| r.get(0),
        )
        .map_err(map_sql_err)?;
    if gc_active > 0 {
        reasons.push("generation has an in-flight, unknown, or completed GC delete".into());
    }

    // Find primary/replica copy verified at `decrypt_plaintext` AND independent backup copy.
    struct ReplicaCand {
        instance_id: String,
        role: Option<String>,
        root_identity: String,
        failure_domain: Option<String>,
        verification_level: String,
        status: String,
    }
    let mut cands = Vec::new();
    {
        let mut stmt = conn
            .prepare_cached(
                "SELECT r.instance_id, sr.role, si.root_identity, si.failure_domain,
                        r.verification_level, r.status
                 FROM object_replicas r
                 JOIN storage_instances si ON si.instance_id = r.instance_id
                 LEFT JOIN storage_roles sr ON sr.space_id = ?3 AND sr.instance_id = r.instance_id
                 WHERE r.blob_id = ?1 AND r.generation_id = ?2",
            )
            .map_err(map_sql_err)?;
        let rows = stmt
            .query_map(params![req.blob_id, req.generation_id, req.space_id], |r| {
                Ok(ReplicaCand {
                    instance_id: r.get(0)?,
                    role: r.get(1)?,
                    root_identity: r.get(2)?,
                    failure_domain: r.get(3)?,
                    verification_level: r.get(4)?,
                    status: r.get(5)?,
                })
            })
            .map_err(map_sql_err)?;
        for r in rows {
            cands.push(r.map_err(map_sql_err)?);
        }
    }

    let non_backup_healthy: Vec<&ReplicaCand> = cands
        .iter()
        .filter(|c| c.role.as_deref() != Some("backup") && c.status == "healthy")
        .collect();
    let primary_copy = non_backup_healthy
        .iter()
        .copied()
        .find(|c| c.verification_level == "decrypt_plaintext");
    if primary_copy.is_none() {
        reasons.push(
            "no healthy primary/replica copy verified at level 'decrypt_plaintext' (stat/transfer/cipher_readback alone are insufficient)".into(),
        );
    }

    let mut verified_backup_instance = None;
    if primary_copy.is_some() {
        for cand in &cands {
            if cand.role.as_deref() != Some("backup") || cand.status != "healthy" {
                continue;
            }
            if !matches!(
                cand.verification_level.as_str(),
                "destination_cipher_readback" | "decrypt_plaintext"
            ) {
                continue;
            }
            let Some(bf) = cand.failure_domain.as_deref().filter(|s| !s.trim().is_empty()) else {
                continue;
            };
            let distinct_from_all = non_backup_healthy.iter().all(|nb| {
                let fd_ok = nb
                    .failure_domain
                    .as_deref()
                    .filter(|s| !s.trim().is_empty())
                    .is_some_and(|pf| pf != bf);
                fd_ok && !roots_overlap(&nb.root_identity, &cand.root_identity)
            });
            if !distinct_from_all {
                continue;
            }
            // Confirm a completed independent backup manifest covers this exact blob/generation.
            let mut stmt = conn
                .prepare_cached(
                    "SELECT bm.manifest_json FROM backup_manifests bm
                     JOIN backups b ON b.backup_id = bm.backup_id
                     WHERE bm.space_id = ?1
                       AND b.instance_id = ?2
                       AND bm.completed = 1
                       AND b.independent_failure_domain = 1
                       AND b.verified_at_ms IS NOT NULL",
                )
                .map_err(map_sql_err)?;
            let manifests = stmt
                .query_map(params![req.space_id, cand.instance_id], |r| {
                    r.get::<_, String>(0)
                })
                .map_err(map_sql_err)?;
            let mut covered = false;
            for m_res in manifests {
                let m_json = m_res.map_err(map_sql_err)?;
                if let Ok(val) = serde_json::from_str::<serde_json::Value>(&m_json) {
                    let has_blob = val
                        .get("blobs")
                        .and_then(serde_json::Value::as_array)
                        .is_some_and(|arr| {
                            arr.iter()
                                .any(|v| v.as_str() == Some(req.blob_id.as_str()))
                        });
                    let has_gen = val
                        .get("generations")
                        .and_then(serde_json::Value::as_array)
                        .is_some_and(|arr| {
                            arr.iter()
                                .any(|v| v.as_str() == Some(req.generation_id.as_str()))
                        });
                    if has_blob && has_gen {
                        covered = true;
                        break;
                    }
                }
            }
            if covered {
                verified_backup_instance = Some(cand.instance_id.clone());
                break;
            }
        }
    }
    if verified_backup_instance.is_none() {
        reasons.push(
            "no completed, verified independent backup in a distinct non-overlapping failure domain covers this version".into(),
        );
    }

    let allowed = reasons.is_empty();
    let action = if allowed {
        if req.supports_system_trash {
            Some(SourceReleaseAction::MoveToSystemTrash)
        } else {
            Some(SourceReleaseAction::ManualGuidanceOnly)
        }
    } else {
        None
    };

    Ok(SourceReleaseDecision {
        allowed,
        action,
        blocking_reasons: reasons,
        verified_primary_instance: primary_copy.map(|p| p.instance_id.clone()),
        verified_backup_instance,
    })
}

/// Evaluate whether a local cache copy may be evicted (§7.3).
/// Pending uploads, conflicts, offline-pinned items, and unique content are NEVER evicted.
pub fn can_evict_local_cache(
    has_pending_upload: bool,
    has_conflict: bool,
    pinned_offline: bool,
    is_unique_content: bool,
    remote_decrypt_verified: bool,
) -> bool {
    !has_pending_upload
        && !has_conflict
        && !pinned_offline
        && !is_unique_content
        && remote_decrypt_verified
}

/// Execute source release safely via the OS Trash / Recycle Bin ONLY after `evaluate_source_release`
/// approves it. Never permanently deletes a file (`fs::remove_file`).
pub fn execute_source_release(
    db: &CatalogDb,
    req: &SourceReleaseRequest,
    local_path: &std::path::Path,
) -> PfsResult<(SourceReleaseDecision, Option<pfs_platform::TrashOutcome>)> {
    let decision = evaluate_source_release(db, req)?;
    if !decision.allowed {
        return Ok((decision, None));
    }
    let outcome = pfs_platform::move_to_system_trash(local_path);
    Ok((decision, Some(outcome)))
}
