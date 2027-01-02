//! Complete recovery verifier and human/JSON report builder (TDD v2.5 §9.2).
//!
//! NEVER silently skips missing, corrupted, unreadable, or unresolved items.
//! Returns `Err(RecoveryIncompleteError)` (carrying the full `RecoveryReport`)
//! whenever ANY issue is found unless `allow_partial == true`.

use pfs_catalog::{map_sql_err, CatalogDb};
use pfs_model::{sha256_hex, ErrorCode, PfsError, PfsResult};
use pfs_storage_contract::{StorageProvider, StorageTarget};
use pfs_vault::VaultKeys;
use rusqlite::params;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RecoveryItemIssue {
    pub category: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub asset_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rev_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blob_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub generation_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_instance_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub locator: Option<String>,
    pub detail: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct RecoveryCounts {
    pub expected_assets: usize,
    pub found_assets: usize,
    pub recovered_assets: usize,
    pub expected_revisions: usize,
    pub found_revisions: usize,
    pub recovered_revisions: usize,
    pub expected_blobs: usize,
    pub found_blobs: usize,
    pub recovered_blobs: usize,
    pub expected_collections: usize,
    pub recovered_collections: usize,
    pub expected_views: usize,
    pub recovered_views: usize,
    pub expected_facts: usize,
    pub recovered_facts: usize,
    pub expected_events: usize,
    pub replayed_events: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RecoveryReport {
    pub space_id: String,
    pub vault_id: String,
    pub tool_version: String,
    pub allow_partial: bool,
    pub complete: bool,
    pub counts: RecoveryCounts,
    pub missing_objects: Vec<RecoveryItemIssue>,
    pub duplicate_objects: Vec<RecoveryItemIssue>,
    pub verification_failures: Vec<RecoveryItemIssue>,
    pub unresolved_conflicts: Vec<RecoveryItemIssue>,
    pub disconnected_sources: Vec<RecoveryItemIssue>,
    pub unknown_fields: Vec<RecoveryItemIssue>,
    pub permission_errors: Vec<RecoveryItemIssue>,
    pub skipped_reasons: Vec<String>,
}

impl RecoveryReport {
    pub fn total_issues(&self) -> usize {
        self.missing_objects.len()
            + self.duplicate_objects.len()
            + self.verification_failures.len()
            + self.unresolved_conflicts.len()
            + self.disconnected_sources.len()
            + self.unknown_fields.len()
            + self.permission_errors.len()
    }

    pub fn to_json(&self) -> String {
        serde_json::to_string_pretty(self).unwrap_or_else(|_| "{}".into())
    }

    pub fn to_human_summary(&self) -> String {
        let status = if self.complete {
            "COMPLETE"
        } else if self.allow_partial {
            "PARTIAL (allow_partial=true)"
        } else {
            "INCOMPLETE (FAILED)"
        };
        format!(
            "Recovery Verification [{}] space={} vault={}\n\
             assets={}/{}/{} revisions={}/{}/{} blobs={}/{}/{} collections={}/{} views={}/{} facts={}/{} events={}/{}\n\
             issues: total={} (missing={}, duplicate={}, verify_fail={}, conflicts={}, disconnected_sources={}, unknown_fields={}, permission={})",
            status,
            self.space_id,
            self.vault_id,
            self.counts.recovered_assets,
            self.counts.found_assets,
            self.counts.expected_assets,
            self.counts.recovered_revisions,
            self.counts.found_revisions,
            self.counts.expected_revisions,
            self.counts.recovered_blobs,
            self.counts.found_blobs,
            self.counts.expected_blobs,
            self.counts.recovered_collections,
            self.counts.expected_collections,
            self.counts.recovered_views,
            self.counts.expected_views,
            self.counts.recovered_facts,
            self.counts.expected_facts,
            self.counts.replayed_events,
            self.counts.expected_events,
            self.total_issues(),
            self.missing_objects.len(),
            self.duplicate_objects.len(),
            self.verification_failures.len(),
            self.unresolved_conflicts.len(),
            self.disconnected_sources.len(),
            self.unknown_fields.len(),
            self.permission_errors.len(),
        )
    }
}

/// Returned when `verify_recovery(..., allow_partial = false)` finds any missing, corrupted,
/// unreadable, or unresolved item so CLI/SDK hosts exit non-zero while still emitting the full report.
#[derive(Debug, Clone)]
pub struct RecoveryIncompleteError {
    pub error: PfsError,
    pub report: RecoveryReport,
}

impl std::fmt::Display for RecoveryIncompleteError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.report.to_human_summary())
    }
}

impl std::error::Error for RecoveryIncompleteError {}

impl From<RecoveryIncompleteError> for PfsError {
    fn from(val: RecoveryIncompleteError) -> Self {
        val.error
    }
}

/// Inspect and verify every expected entity, blob generation, replica, source, fact field,
/// and conflict record in `space_id`, returning the full `RecoveryReport` regardless of completeness.
pub fn inspect_recovery(
    db: &CatalogDb,
    keys: &VaultKeys,
    providers: &BTreeMap<String, Arc<dyn StorageProvider>>,
    space_id: &str,
    vault_id: &str,
    scope: &str,
    allow_partial: bool,
    expected_plain_digests: Option<&BTreeMap<String, String>>,
) -> PfsResult<RecoveryReport> {
    let conn = db.conn();
    let known_fields = db.known_fields()?;

    let mut report = RecoveryReport {
        space_id: space_id.to_string(),
        vault_id: vault_id.to_string(),
        tool_version: env!("CARGO_PKG_VERSION").to_string(),
        allow_partial,
        complete: false,
        counts: RecoveryCounts::default(),
        missing_objects: Vec::new(),
        duplicate_objects: Vec::new(),
        verification_failures: Vec::new(),
        unresolved_conflicts: Vec::new(),
        disconnected_sources: Vec::new(),
        unknown_fields: Vec::new(),
        permission_errors: Vec::new(),
        skipped_reasons: Vec::new(),
    };

    // Verify collections (non-empty name).
    {
        let mut stmt = conn
            .prepare_cached("SELECT collection_id, name FROM collections WHERE space_id = ?1")
            .map_err(map_sql_err)?;
        let rows = stmt
            .query_map(params![space_id], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
            })
            .map_err(map_sql_err)?;
        for r in rows {
            let (cid, name) = r.map_err(map_sql_err)?;
            report.counts.expected_collections += 1;
            if name.trim().is_empty() {
                report.verification_failures.push(RecoveryItemIssue {
                    category: "corrupted_collection".into(),
                    asset_id: None,
                    rev_id: None,
                    blob_id: None,
                    generation_id: None,
                    provider_instance_id: None,
                    locator: None,
                    detail: format!("collection '{}' has empty name", cid),
                });
            } else {
                report.counts.recovered_collections += 1;
            }
        }
    }

    // Verify views (parse and validate query_ast_json against known_fields).
    {
        let mut stmt = conn
            .prepare_cached("SELECT view_id, query_ast_json FROM views WHERE space_id = ?1")
            .map_err(map_sql_err)?;
        let rows = stmt
            .query_map(params![space_id], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
            })
            .map_err(map_sql_err)?;
        for r in rows {
            let (vid, ast_json) = r.map_err(map_sql_err)?;
            report.counts.expected_views += 1;
            match serde_json::from_str::<pfs_model::QueryAst>(&ast_json)
                .map_err(|e| e.to_string())
                .and_then(|ast| {
                    pfs_model::validate_query_ast(&ast, Some(&known_fields))
                        .map_err(|e| e.message)
                }) {
                Ok(()) => report.counts.recovered_views += 1,
                Err(msg) => report.verification_failures.push(RecoveryItemIssue {
                    category: "invalid_view_ast".into(),
                    asset_id: None,
                    rev_id: None,
                    blob_id: None,
                    generation_id: None,
                    provider_instance_id: None,
                    locator: None,
                    detail: format!("view '{}' invalid query AST: {}", vid, msg),
                }),
            }
        }
    }

    // Verify sync_commits chain continuity, parent_hash links, and segments JSON structure.
    {
        let mut stmt = conn
            .prepare_cached(
                "SELECT seq, commit_hash, parent_hash, segments_json
                 FROM sync_commits WHERE space_id = ?1 ORDER BY seq ASC",
            )
            .map_err(map_sql_err)?;
        let rows = stmt
            .query_map(params![space_id], |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, Option<String>>(2)?,
                    r.get::<_, String>(3)?,
                ))
            })
            .map_err(map_sql_err)?;
        let mut prev_seq: Option<i64> = None;
        let mut prev_hash: Option<String> = None;
        for r in rows {
            let (seq, commit_hash, parent_hash, segs_json) = r.map_err(map_sql_err)?;
            report.counts.expected_events += 1;
            let mut ok = !commit_hash.trim().is_empty()
                && serde_json::from_str::<Vec<serde_json::Value>>(&segs_json).is_ok();
            if let Some(ps) = prev_seq {
                if seq != ps + 1 || parent_hash.as_deref() != prev_hash.as_deref() {
                    ok = false;
                }
            }
            if ok {
                report.counts.replayed_events += 1;
            } else {
                report.verification_failures.push(RecoveryItemIssue {
                    category: "broken_commit_chain".into(),
                    asset_id: None,
                    rev_id: None,
                    blob_id: None,
                    generation_id: None,
                    provider_instance_id: None,
                    locator: None,
                    detail: format!(
                        "sync_commits chain integrity error at seq={} (prev_seq={:?})",
                        seq, prev_seq
                    ),
                });
            }
            prev_seq = Some(seq);
            prev_hash = Some(commit_hash);
        }
    }

    // Assets & revisions accounting.
    let mut asset_rev_refs: Vec<(String, String, Option<String>)> = Vec::new();
    let mut expected_assets_set = BTreeSet::new();
    {
        let mut stmt = conn
            .prepare_cached(
                "SELECT asset_id FROM assets WHERE space_id = ?1 AND lifecycle != 'purged'",
            )
            .map_err(map_sql_err)?;
        let rows = stmt
            .query_map(params![space_id], |r| r.get::<_, String>(0))
            .map_err(map_sql_err)?;
        for r in rows {
            expected_assets_set.insert(r.map_err(map_sql_err)?);
        }
    }
    report.counts.expected_assets = expected_assets_set.len();
    report.counts.found_assets = expected_assets_set.len();

    {
        let mut stmt = conn
            .prepare_cached(
                "SELECT r.asset_id, r.rev_id, r.blob_id
                 FROM asset_revisions r
                 JOIN assets a ON a.asset_id = r.asset_id
                 WHERE a.space_id = ?1 AND a.lifecycle != 'purged' AND r.state NOT IN ('deleted', 'purged')
                 ORDER BY r.rev_id ASC",
            )
            .map_err(map_sql_err)?;
        let rows = stmt
            .query_map(params![space_id], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, Option<String>>(2)?,
                ))
            })
            .map_err(map_sql_err)?;
        for r in rows {
            asset_rev_refs.push(r.map_err(map_sql_err)?);
        }
    }
    report.counts.expected_revisions = asset_rev_refs.len();
    report.counts.found_revisions = asset_rev_refs.len();

    // Map blob_id -> first (asset_id, rev_id) for precise缺件 attribution.
    let mut blob_to_ref: BTreeMap<String, (String, String)> = BTreeMap::new();
    for (aid, rid, bid_opt) in &asset_rev_refs {
        if let Some(bid) = bid_opt {
            blob_to_ref
                .entry(bid.clone())
                .or_insert_with(|| (aid.clone(), rid.clone()));
        }
    }

    // Enumerate expected blobs.
    let mut expected_blobs = Vec::new();
    {
        let mut stmt = conn
            .prepare_cached("SELECT blob_id FROM blobs WHERE space_id = ?1 ORDER BY blob_id ASC")
            .map_err(map_sql_err)?;
        let rows = stmt
            .query_map(params![space_id], |r| r.get::<_, String>(0))
            .map_err(map_sql_err)?;
        for r in rows {
            expected_blobs.push(r.map_err(map_sql_err)?);
        }
    }
    // Also ensure any blob_id referenced by an active revision is included even if missing from `blobs`.
    let expected_blob_set: BTreeSet<String> = expected_blobs.iter().cloned().collect();
    for (aid, rid, bid_opt) in &asset_rev_refs {
        if let Some(bid) = bid_opt {
            if !expected_blob_set.contains(bid) {
                report.missing_objects.push(RecoveryItemIssue {
                    category: "missing_blob".into(),
                    asset_id: Some(aid.clone()),
                    rev_id: Some(rid.clone()),
                    blob_id: Some(bid.clone()),
                    generation_id: None,
                    provider_instance_id: None,
                    locator: None,
                    detail: "revision references blob_id absent from blobs table".into(),
                });
            }
        }
    }
    report.counts.expected_blobs = expected_blobs.len();

    // Detect duplicate object locators across distinct generations on the same instance.
    let mut seen_locators: BTreeMap<(String, String), String> = BTreeMap::new();
    {
        let mut stmt = conn
            .prepare_cached(
                "SELECT r.instance_id, r.locator, r.generation_id, r.blob_id
                 FROM object_replicas r
                 JOIN blobs b ON b.blob_id = r.blob_id
                 WHERE b.space_id = ?1
                 ORDER BY r.instance_id, r.locator, r.generation_id",
            )
            .map_err(map_sql_err)?;
        let rows = stmt
            .query_map(params![space_id], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, String>(3)?,
                ))
            })
            .map_err(map_sql_err)?;
        for r in rows {
            let (inst, loc, gid, bid) = r.map_err(map_sql_err)?;
            if let Some(prev_gid) = seen_locators.insert((inst.clone(), loc.clone()), gid.clone()) {
                if prev_gid != gid {
                    let ref_pair = blob_to_ref.get(&bid);
                    report.duplicate_objects.push(RecoveryItemIssue {
                        category: "duplicate_object".into(),
                        asset_id: ref_pair.map(|p| p.0.clone()),
                        rev_id: ref_pair.map(|p| p.1.clone()),
                        blob_id: Some(bid),
                        generation_id: Some(gid),
                        provider_instance_id: Some(inst),
                        locator: Some(loc),
                        detail: format!(
                            "multiple generations ({} and current) share the same locator",
                            prev_gid
                        ),
                    });
                }
            }
        }
    }

    // Verify every single expected blob & its replicas (NO silent skips!).
    let mut recovered_blob_set = BTreeSet::new();
    let mut gen_stmt = conn
        .prepare_cached(
            "SELECT generation_id, nonce0, cipher_size, cipher_digest, state
             FROM blob_generations WHERE blob_id = ?1 ORDER BY created_seq ASC",
        )
        .map_err(map_sql_err)?;
    let mut rep_stmt = conn
        .prepare_cached(
            "SELECT instance_id, locator, target_version, status
             FROM object_replicas WHERE blob_id = ?1 AND generation_id = ?2
             ORDER BY instance_id ASC",
        )
        .map_err(map_sql_err)?;

    for bid in &expected_blobs {
        let ref_pair = blob_to_ref.get(bid);
        let gens: Vec<(String, Vec<u8>, i64, String, String)> = gen_stmt
            .query_map(params![bid], |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                ))
            })
            .map_err(map_sql_err)?
            .collect::<Result<Vec<_>, _>>()
            .map_err(map_sql_err)?;

        if gens.is_empty() {
            report.missing_objects.push(RecoveryItemIssue {
                category: "missing_blob".into(),
                asset_id: ref_pair.map(|p| p.0.clone()),
                rev_id: ref_pair.map(|p| p.1.clone()),
                blob_id: Some(bid.clone()),
                generation_id: None,
                provider_instance_id: None,
                locator: None,
                detail: "blob has zero blob_generations records".into(),
            });
            continue;
        }
        report.counts.found_blobs += 1;

        let mut blob_verified_ok = false;
        let mut had_any_replica = false;

        for (gid, nonce_raw, cipher_size, expected_cipher_digest, gen_state) in gens {
            if nonce_raw.len() != 24 {
                report.verification_failures.push(RecoveryItemIssue {
                    category: "corrupted_blob".into(),
                    asset_id: ref_pair.map(|p| p.0.clone()),
                    rev_id: ref_pair.map(|p| p.1.clone()),
                    blob_id: Some(bid.clone()),
                    generation_id: Some(gid),
                    provider_instance_id: None,
                    locator: None,
                    detail: format!("invalid nonce0 length {} (expected 24)", nonce_raw.len()),
                });
                continue;
            }
            let mut nonce0 = [0u8; 24];
            nonce0.copy_from_slice(&nonce_raw);

            let reps: Vec<(String, String, Option<String>, String)> = rep_stmt
                .query_map(params![bid, gid], |r| {
                    Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
                })
                .map_err(map_sql_err)?
                .collect::<Result<Vec<_>, _>>()
                .map_err(map_sql_err)?;

            if reps.is_empty() {
                let detail = format!(
                    "generation '{}' (state={}) has zero object_replicas",
                    gid, gen_state
                );
                report.missing_objects.push(RecoveryItemIssue {
                    category: "missing_replica".into(),
                    asset_id: ref_pair.map(|p| p.0.clone()),
                    rev_id: ref_pair.map(|p| p.1.clone()),
                    blob_id: Some(bid.clone()),
                    generation_id: Some(gid),
                    provider_instance_id: None,
                    locator: None,
                    detail,
                });
                continue;
            }

            for (inst_id, locator, target_ver, rep_status) in reps {
                had_any_replica = true;
                if rep_status == "deleted" {
                    report.missing_objects.push(RecoveryItemIssue {
                        category: "missing_replica".into(),
                        asset_id: ref_pair.map(|p| p.0.clone()),
                        rev_id: ref_pair.map(|p| p.1.clone()),
                        blob_id: Some(bid.clone()),
                        generation_id: Some(gid.clone()),
                        provider_instance_id: Some(inst_id),
                        locator: Some(locator),
                        detail: "replica is marked deleted".into(),
                    });
                    continue;
                }
                let Some(provider) = providers.get(&inst_id) else {
                    report.permission_errors.push(RecoveryItemIssue {
                        category: "permission_denied".into(),
                        asset_id: ref_pair.map(|p| p.0.clone()),
                        rev_id: ref_pair.map(|p| p.1.clone()),
                        blob_id: Some(bid.clone()),
                        generation_id: Some(gid.clone()),
                        provider_instance_id: Some(inst_id.clone()),
                        locator: Some(locator),
                        detail: format!("storage provider instance '{}' is not connected", inst_id),
                    });
                    continue;
                };
                let target = StorageTarget {
                    instance_id: inst_id.clone(),
                    scope: scope.to_string(),
                    locator: locator.clone(),
                    expected_version: target_ver,
                };
                let bytes = match provider.read(&target) {
                    Ok(b) => b,
                    Err(err) => {
                        let issue = RecoveryItemIssue {
                            category: match err.code {
                                ErrorCode::PermissionRequired => "permission_denied",
                                ErrorCode::NotFound => "missing_blob",
                                _ => "corrupted_blob",
                            }
                            .into(),
                            asset_id: ref_pair.map(|p| p.0.clone()),
                            rev_id: ref_pair.map(|p| p.1.clone()),
                            blob_id: Some(bid.clone()),
                            generation_id: Some(gid.clone()),
                            provider_instance_id: Some(inst_id),
                            locator: Some(locator),
                            detail: err.message,
                        };
                        match err.code {
                            ErrorCode::PermissionRequired => report.permission_errors.push(issue),
                            ErrorCode::NotFound => report.missing_objects.push(issue),
                            _ => report.verification_failures.push(issue),
                        }
                        continue;
                    }
                };
                if bytes.len() as i64 != cipher_size {
                    report.verification_failures.push(RecoveryItemIssue {
                        category: "digest_mismatch".into(),
                        asset_id: ref_pair.map(|p| p.0.clone()),
                        rev_id: ref_pair.map(|p| p.1.clone()),
                        blob_id: Some(bid.clone()),
                        generation_id: Some(gid.clone()),
                        provider_instance_id: Some(inst_id),
                        locator: Some(locator),
                        detail: format!(
                            "ciphertext size mismatch: expected {}, got {}",
                            cipher_size,
                            bytes.len()
                        ),
                    });
                    continue;
                }
                let actual_cipher_digest = sha256_hex(&bytes);
                if actual_cipher_digest != expected_cipher_digest {
                    report.verification_failures.push(RecoveryItemIssue {
                        category: "digest_mismatch".into(),
                        asset_id: ref_pair.map(|p| p.0.clone()),
                        rev_id: ref_pair.map(|p| p.1.clone()),
                        blob_id: Some(bid.clone()),
                        generation_id: Some(gid.clone()),
                        provider_instance_id: Some(inst_id),
                        locator: Some(locator),
                        detail: "ciphertext SHA-256 mismatch".into(),
                    });
                    continue;
                }
                let plain = match keys.decrypt_object(&bytes, Some(&nonce0)) {
                    Ok(p) => p,
                    Err(err) => {
                        report.verification_failures.push(RecoveryItemIssue {
                            category: "decrypt_failed".into(),
                            asset_id: ref_pair.map(|p| p.0.clone()),
                            rev_id: ref_pair.map(|p| p.1.clone()),
                            blob_id: Some(bid.clone()),
                            generation_id: Some(gid.clone()),
                            provider_instance_id: Some(inst_id),
                            locator: Some(locator),
                            detail: err.message,
                        });
                        continue;
                    }
                };
                if keys.compute_blob_id(&plain) != *bid {
                    report.verification_failures.push(RecoveryItemIssue {
                        category: "digest_mismatch".into(),
                        asset_id: ref_pair.map(|p| p.0.clone()),
                        rev_id: ref_pair.map(|p| p.1.clone()),
                        blob_id: Some(bid.clone()),
                        generation_id: Some(gid.clone()),
                        provider_instance_id: Some(inst_id),
                        locator: Some(locator),
                        detail: "decrypted plaintext HMAC-SHA256 does not match expected blob_id".into(),
                    });
                    continue;
                }
                if let Some(map) = expected_plain_digests {
                    if let Some(exp_plain) = map.get(bid) {
                        if sha256_hex(&plain) != *exp_plain {
                            report.verification_failures.push(RecoveryItemIssue {
                                category: "digest_mismatch".into(),
                                asset_id: ref_pair.map(|p| p.0.clone()),
                                rev_id: ref_pair.map(|p| p.1.clone()),
                                blob_id: Some(bid.clone()),
                                generation_id: Some(gid.clone()),
                                provider_instance_id: Some(inst_id),
                                locator: Some(locator),
                                detail: "decrypted plaintext SHA-256 mismatch against expected manifest".into(),
                            });
                            continue;
                        }
                    }
                }
                blob_verified_ok = true;
            }
        }

        if blob_verified_ok {
            recovered_blob_set.insert(bid.clone());
        } else if !had_any_replica {
            report.skipped_reasons.push(format!(
                "blob '{}' could not be recovered (zero replicas)",
                bid
            ));
        } else {
            report.skipped_reasons.push(format!(
                "blob '{}' had no replica passing full decrypt & digest verification",
                bid
            ));
        }
    }
    report.counts.recovered_blobs = recovered_blob_set.len();

    // Compute recovered assets & revisions based on blob verification.
    let mut recovered_assets_set = BTreeSet::new();
    let mut failed_assets_set = BTreeSet::new();
    for (aid, _rid, bid_opt) in &asset_rev_refs {
        match bid_opt {
            None => {
                report.counts.recovered_revisions += 1;
            }
            Some(bid) if recovered_blob_set.contains(bid) => {
                report.counts.recovered_revisions += 1;
            }
            Some(_) => {
                failed_assets_set.insert(aid.clone());
            }
        }
    }
    for aid in &expected_assets_set {
        if !failed_assets_set.contains(aid) {
            recovered_assets_set.insert(aid.clone());
        }
    }
    report.counts.recovered_assets = recovered_assets_set.len();

    // Facts & unknown fields check.
    {
        let mut stmt = conn
            .prepare_cached(
                "SELECT f.asset_id, f.field_key
                 FROM facts f JOIN assets a ON a.asset_id = f.asset_id
                 WHERE a.space_id = ?1",
            )
            .map_err(map_sql_err)?;
        let rows = stmt
            .query_map(params![space_id], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
            })
            .map_err(map_sql_err)?;
        for r in rows {
            let (aid, fk) = r.map_err(map_sql_err)?;
            report.counts.expected_facts += 1;
            if known_fields.contains(&fk) {
                report.counts.recovered_facts += 1;
            } else {
                report.unknown_fields.push(RecoveryItemIssue {
                    category: "unknown_field".into(),
                    asset_id: Some(aid),
                    rev_id: None,
                    blob_id: None,
                    generation_id: None,
                    provider_instance_id: None,
                    locator: None,
                    detail: format!("fact uses unregistered field_key '{}'", fk),
                });
            }
        }
    }

    // Disconnected/revoked sources.
    {
        let mut stmt = conn
            .prepare_cached(
                "SELECT source_id, status FROM sources
                 WHERE space_id = ?1 AND status NOT IN ('active', 'ready', 'connected', 'online')",
            )
            .map_err(map_sql_err)?;
        let rows = stmt
            .query_map(params![space_id], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
            })
            .map_err(map_sql_err)?;
        for r in rows {
            let (src_id, status) = r.map_err(map_sql_err)?;
            report.disconnected_sources.push(RecoveryItemIssue {
                category: "unlinked_source".into(),
                asset_id: None,
                rev_id: None,
                blob_id: None,
                generation_id: None,
                provider_instance_id: Some(src_id),
                locator: None,
                detail: format!("observed source status is '{}'", status),
            });
        }
    }

    // Unresolved conflicts (operations, link_splits, quarantined GC intents).
    {
        let mut stmt = conn
            .prepare_cached(
                "SELECT op_id, entity_id, state FROM operations
                 WHERE space_id = ?1 AND state IN ('conflict', 'needs_review')",
            )
            .map_err(map_sql_err)?;
        let rows = stmt
            .query_map(params![space_id], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                ))
            })
            .map_err(map_sql_err)?;
        for r in rows {
            let (op_id, ent_id, st) = r.map_err(map_sql_err)?;
            report.unresolved_conflicts.push(RecoveryItemIssue {
                category: "unresolved_conflict".into(),
                asset_id: Some(ent_id),
                rev_id: None,
                blob_id: None,
                generation_id: None,
                provider_instance_id: None,
                locator: None,
                detail: format!("operation '{}' is in state '{}'", op_id, st),
            });
        }
    }
    {
        let mut stmt = conn
            .prepare_cached(
                "SELECT ls.split_id, ls.asset_id, ls.state
                 FROM link_splits ls JOIN assets a ON a.asset_id = ls.asset_id
                 WHERE a.space_id = ?1 AND ls.state NOT IN ('resolved', 'dismissed')",
            )
            .map_err(map_sql_err)?;
        let rows = stmt
            .query_map(params![space_id], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                ))
            })
            .map_err(map_sql_err)?;
        for r in rows {
            let (split_id, aid, st) = r.map_err(map_sql_err)?;
            report.unresolved_conflicts.push(RecoveryItemIssue {
                category: "unresolved_conflict".into(),
                asset_id: Some(aid),
                rev_id: None,
                blob_id: None,
                generation_id: None,
                provider_instance_id: None,
                locator: None,
                detail: format!("link_split '{}' is in state '{}'", split_id, st),
            });
        }
    }

    report.complete = report.total_issues() == 0;
    Ok(report)
}

/// Complete recovery verifier (§9.2): returns `Err(RecoveryIncompleteError)` carrying the
/// full `RecoveryReport` on ANY missing/corrupted/unresolved item unless `allow_partial == true`.
#[allow(clippy::too_many_arguments)]
pub fn verify_recovery(
    db: &CatalogDb,
    keys: &VaultKeys,
    providers: &BTreeMap<String, Arc<dyn StorageProvider>>,
    space_id: &str,
    vault_id: &str,
    scope: &str,
    allow_partial: bool,
    expected_plain_digests: Option<&BTreeMap<String, String>>,
) -> Result<RecoveryReport, RecoveryIncompleteError> {
    let report = match inspect_recovery(
        db,
        keys,
        providers,
        space_id,
        vault_id,
        scope,
        allow_partial,
        expected_plain_digests,
    ) {
        Ok(r) => r,
        Err(error) => {
            let empty_report = RecoveryReport {
                space_id: space_id.to_string(),
                vault_id: vault_id.to_string(),
                tool_version: env!("CARGO_PKG_VERSION").to_string(),
                allow_partial,
                complete: false,
                counts: RecoveryCounts::default(),
                missing_objects: Vec::new(),
                duplicate_objects: Vec::new(),
                verification_failures: vec![RecoveryItemIssue {
                    category: "internal_error".into(),
                    asset_id: None,
                    rev_id: None,
                    blob_id: None,
                    generation_id: None,
                    provider_instance_id: None,
                    locator: None,
                    detail: error.message.clone(),
                }],
                unresolved_conflicts: Vec::new(),
                disconnected_sources: Vec::new(),
                unknown_fields: Vec::new(),
                permission_errors: Vec::new(),
                skipped_reasons: vec![error.message.clone()],
            };
            return Err(RecoveryIncompleteError {
                error,
                report: empty_report,
            });
        }
    };

    if !report.complete && !allow_partial {
        let error = PfsError::new(
            ErrorCode::IncompleteBackup,
            format!(
                "recovery verification incomplete: {} issue(s) detected",
                report.total_issues()
            ),
            "Inspect RecoveryReport JSON to resolve missing/corrupted/unresolved items, or re-run with allow_partial=true.",
        );
        return Err(RecoveryIncompleteError { error, report });
    }
    Ok(report)
}
