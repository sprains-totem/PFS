//! Hardlink edit-split detection and resolution tracker (TDD v2.5 §8.5, N05).

use crate::scanner::read_file_identity;
use pfs_catalog::{map_sql_err, CatalogDb};
use pfs_model::{new_uuid, ErrorCode, PfsError, PfsResult};
use rusqlite::{params, OptionalExtension};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::fs::File;
use std::io::Read;
use std::path::Path;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SplitEvidence {
    pub split_id: String,
    pub kind: String, // "inplace_write" | "temp_replace_split" | "unchanged" | "unknown_baseline"
    pub before_file_id: String,
    pub after_file_id: String,
    pub before_sha256: Option<String>,
    pub after_sha256: String,
}

/// Compare an observed path against its expected `(volume_scope, file_id)` to detect
/// in-place writes vs temporary-file replacement splits (§8.5).
pub fn detect_link_split(
    db: &CatalogDb,
    asset_id: &str,
    entry_id: &str,
    expected_file_id: &str,
    expected_sha256: Option<&str>,
    path: &Path,
) -> PfsResult<SplitEvidence> {
    let ident_before = read_file_identity(path)?;
    let after_sha = hash_file_stable(path)?;
    let ident_after = read_file_identity(path)?;
    if ident_before.volume_scope != ident_after.volume_scope
        || ident_before.file_id != ident_after.file_id
        || ident_before.size_bytes != ident_after.size_bytes
        || ident_before.mtime_ns != ident_after.mtime_ns
    {
        return Err(PfsError::new(
            ErrorCode::RetryLater,
            "file changed while capturing split evidence",
            "Retry split detection after writer settles.",
        ));
    }

    let bound_vol: Option<(String, Option<String>)> = db
        .conn()
        .query_row(
            "SELECT b.volume_scope, d.plain_sha256
             FROM local_bindings b
             LEFT JOIN file_digests d
               ON d.volume_scope = b.volume_scope AND d.file_id = b.file_id AND d.incarnation = b.incarnation
             WHERE b.entry_id = ?1",
            params![entry_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()
        .map_err(map_sql_err)?;

    let expected_vol = bound_vol.as_ref().map(|(v, _)| v.as_str());
    let effective_expected_sha = expected_sha256.or_else(|| bound_vol.as_ref().and_then(|(_, s)| s.as_deref()));

    let vol_changed = expected_vol.map(|v| v != ident_after.volume_scope).unwrap_or(false);
    let kind = if vol_changed || ident_after.file_id != expected_file_id {
        "temp_replace_split"
    } else if let Some(exp) = effective_expected_sha {
        if exp != after_sha {
            "inplace_write"
        } else {
            "unchanged"
        }
    } else {
        "unknown_baseline"
    };

    let split_id = new_uuid();
    let ev = SplitEvidence {
        split_id: split_id.clone(),
        kind: kind.into(),
        before_file_id: expected_file_id.into(),
        after_file_id: ident_after.file_id,
        before_sha256: effective_expected_sha.map(str::to_string),
        after_sha256: after_sha.clone(),
    };

    if kind != "unchanged" {
        let ev_json = serde_json::to_string(&ev).unwrap_or_else(|_| "{}".into());
        db.conn()
            .execute(
                "INSERT INTO link_splits (split_id, asset_id, entry_id, before_ref, after_ref, evidence_json, decision, state, progress_json)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, NULL, 'pending_review', '{\"updated_entries\":[],\"disk_applied\":false}')",
                params![split_id, asset_id, entry_id, effective_expected_sha, after_sha, ev_json],
            )
            .map_err(map_sql_err)?;
    }
    Ok(ev)
}

/// Record explicit user decision for a detected split without silently overwriting peers (§8.5).
/// Allowed decisions: `"adopt_b_as_new_version" | "fork_b_independent_asset" | "restore_a_keep_b" | "defer"`.
/// Records decision as `pending_apply` unless `defer`, so callers never mistake recorded intent for completed disk ops (N05).
pub fn resolve_link_split(
    db: &CatalogDb,
    split_id: &str,
    decision: &str,
    selected_paths: &[String],
) -> PfsResult<()> {
    if !matches!(
        decision,
        "adopt_b_as_new_version" | "fork_b_independent_asset" | "restore_a_keep_b" | "defer"
    ) {
        return Err(PfsError::invalid(format!("unknown split decision '{}'", decision)));
    }
    let state = if decision == "defer" { "pending_review" } else { "pending_apply" };
    let progress = serde_json::json!({
        "decision": decision,
        "selected_paths": selected_paths,
        "disk_applied": false,
        "requires_recovery_point": decision != "defer",
    })
    .to_string();
    let updated = db
        .conn()
        .execute(
            "UPDATE link_splits SET decision=?2, state=?3, progress_json=?4
             WHERE split_id=?1 AND state != 'resolved'",
            params![split_id, decision, state, progress],
        )
        .map_err(map_sql_err)?;
    if updated == 0 {
        let exists: bool = db
            .conn()
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM link_splits WHERE split_id=?1)",
                params![split_id],
                |r| r.get(0),
            )
            .map_err(map_sql_err)?;
        if !exists {
            return Err(PfsError::not_found("split_id not found"));
        }
        return Err(PfsError::rev_conflict("split already resolved"));
    }
    Ok(())
}

fn hash_file_stable(path: &Path) -> PfsResult<String> {
    let mut f = File::open(path).map_err(|e| PfsError::new(ErrorCode::SourceOffline, e.to_string(), "Check file availability."))?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 65_536];
    loop {
        let n = f.read(&mut buf).map_err(|e| PfsError::new(ErrorCode::StorageError, e.to_string(), "Retry."))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hex::encode(hasher.finalize()))
}
