//! Preview -> Commit -> Receipt command execution engine (TDD v2.5 §6.3, §8.1–§8.2).
//!
//! Guarantees:
//! - Plans bind canonical command intent, target IDs, expected revisions, and TTL.
//! - Commit re-validates live state against previewed expectations, returning `STALE_PLAN` on drift.
//! - `op_id` / `import_id` idempotency with immutable `request_digest` conflict detection (D14).
//! - Strict separation of `local_acceptance` vs `terminal` receipts (RECEIPT).
//! - Atomic joint `entry.update` with normalized `name_key` collision checking (R02, R02a, R02b).

use crate::schema::{validate_and_normalize, CommandMode, NormalizedCommand, ValidatedCommand};
use pfs_catalog::{map_sql_err, CatalogDb};
use pfs_model::{
    canonical_json, new_uuid, now_ms, DecisionSource, ErrorCode, OperationCommand, OperationState,
    PfsError, PfsResult, ReceiptKind,
};
use rusqlite::{params, OptionalExtension, Transaction, TransactionBehavior};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

pub const DEFAULT_PLAN_TTL_MS: i64 = 5 * 60 * 1000;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PlanEffect {
    pub kind: String,
    pub entity: String,
    pub entity_id: String,
    pub summary: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub before: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub after: Option<Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PlanBlocker {
    pub code: ErrorCode,
    pub message: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CommandPlan {
    pub plan_id: String,
    pub space_id: String,
    pub command: OperationCommand,
    pub request_digest: String,
    pub expected_revs: Value,
    pub effects: Vec<PlanEffect>,
    pub blockers: Vec<PlanBlocker>,
    pub expires_at_ms: i64,
}

impl CommandPlan {
    pub fn has_blockers(&self) -> bool {
        !self.blockers.is_empty()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReceiptRecord {
    pub receipt_id: String,
    pub op_id: String,
    pub space_id: String,
    pub request_digest: String,
    pub receipt_kind: ReceiptKind,
    pub status: OperationState,
    pub decision_source: Option<DecisionSource>,
    pub decision_epoch: Option<String>,
    pub decision_seq: Option<i64>,
    pub result: Value,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReceiptBundle {
    pub op_id: String,
    pub request_digest: String,
    pub local_acceptance: Option<ReceiptRecord>,
    pub terminal: Option<ReceiptRecord>,
    pub deduplicated: bool,
}

impl ReceiptBundle {
    /// Effective lifecycle state shown to clients/UIs.
    pub fn effective_state(&self) -> OperationState {
        if let Some(t) = &self.terminal {
            t.status
        } else if let Some(l) = &self.local_acceptance {
            l.status
        } else {
            OperationState::AcceptedLocal
        }
    }

    /// True ONLY when an authoritative publisher terminal receipt confirms `committed_remote`.
    pub fn is_synced_success(&self) -> bool {
        matches!(
            &self.terminal,
            Some(t)
                if t.status == OperationState::CommittedRemote
                    && t.decision_source == Some(DecisionSource::Publisher)
                    && t.decision_epoch.is_some()
                    && t.decision_seq.is_some()
        )
    }

    /// True when either local-only commit or publisher terminal decision has finalized the op.
    pub fn is_terminal(&self) -> bool {
        self.terminal.is_some()
    }
}

/// Outcome of attempting to apply a normalized command inside a caller-owned SQLite transaction.
#[derive(Debug, Clone)]
pub enum ApplyOutcome {
    Applied {
        result: Value,
    },
    Conflict {
        code: ErrorCode,
        message: String,
        details: Value,
    },
    Rejected {
        code: ErrorCode,
        message: String,
        details: Value,
    },
}

#[derive(Debug, Clone)]
struct EntrySnapshot {
    name: String,
    name_key: String,
    entry_kind: String,
    parent_entry_id: Option<String>,
    name_rev: i64,
    parent_rev: i64,
    lifecycle: String,
    namespace_id: String,
    space_id: String,
}

fn load_entry_snapshot(
    conn: &rusqlite::Connection,
    entry_id: &str,
) -> PfsResult<Option<EntrySnapshot>> {
    conn.prepare_cached(
        "SELECT name, name_key, entry_kind, parent_entry_id, name_rev, parent_rev, lifecycle, namespace_id, space_id
         FROM entries WHERE entry_id = ?1",
    )
    .map_err(map_sql_err)?
    .query_row(params![entry_id], |r| {
        Ok(EntrySnapshot {
            name: r.get(0)?,
            name_key: r.get(1)?,
            entry_kind: r.get(2)?,
            parent_entry_id: r.get(3)?,
            name_rev: r.get(4)?,
            parent_rev: r.get(5)?,
            lifecycle: r.get(6)?,
            namespace_id: r.get(7)?,
            space_id: r.get(8)?,
        })
    })
    .optional()
    .map_err(map_sql_err)
}

fn find_active_collision(
    conn: &rusqlite::Connection,
    space_id: &str,
    namespace_id: &str,
    parent_entry_id: &str,
    name_key: &str,
    exclude_entry_id: &str,
) -> PfsResult<Option<(String, String)>> {
    conn.prepare_cached(
        "SELECT entry_id, name FROM entries
         WHERE space_id = ?1 AND namespace_id = ?2 AND parent_entry_id = ?3
           AND name_key = ?4 AND lifecycle = 'active' AND entry_id != ?5
         LIMIT 1",
    )
    .map_err(map_sql_err)?
    .query_row(
        params![
            space_id,
            namespace_id,
            parent_entry_id,
            name_key,
            exclude_entry_id
        ],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )
    .optional()
    .map_err(map_sql_err)
}

fn would_create_cycle(
    conn: &rusqlite::Connection,
    entry_id: &str,
    new_parent_id: &str,
) -> PfsResult<bool> {
    if entry_id == new_parent_id {
        return Ok(true);
    }
    let mut current = Some(new_parent_id.to_string());
    let mut depth = 0usize;
    let mut stmt = conn
        .prepare_cached("SELECT parent_entry_id FROM entries WHERE entry_id = ?1")
        .map_err(map_sql_err)?;
    while let Some(cid) = current {
        if cid == entry_id {
            return Ok(true);
        }
        depth += 1;
        if depth > 4096 {
            return Err(PfsError::integrity("directory tree cycle or depth limit exceeded"));
        }
        current = stmt
            .query_row(params![cid], |r| r.get::<_, Option<String>>(0))
            .optional()
            .map_err(map_sql_err)?
            .flatten();
    }
    Ok(false)
}

fn check_generation_fence_in_tx(
    conn: &rusqlite::Connection,
    space_id: &str,
    blob_id: Option<&str>,
    generation_id: Option<&str>,
) -> PfsResult<Option<(String, Value)>> {
    if let Some(gen_id) = generation_id {
        let row: Option<(String, String, String)> = conn
            .prepare_cached(
                "SELECT g.blob_id, g.state, b.space_id
                 FROM blob_generations g
                 JOIN blobs b ON b.blob_id = g.blob_id
                 WHERE g.generation_id = ?1",
            )
            .map_err(map_sql_err)?
            .query_row(params![gen_id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .optional()
            .map_err(map_sql_err)?;
        let Some((row_blob_id, state, row_space_id)) = row else {
            return Ok(Some((
                format!(
                    "explicit generation '{}' does not exist or is unverified",
                    gen_id
                ),
                json!({"generation_id": gen_id}),
            )));
        };
        if row_space_id != space_id {
            return Ok(Some((
                format!(
                    "generation '{}' belongs to space '{}', not '{}'",
                    gen_id, row_space_id, space_id
                ),
                json!({"generation_id": gen_id, "space_id": row_space_id}),
            )));
        }
        if let Some(bid) = blob_id {
            if bid != row_blob_id {
                return Ok(Some((
                    format!("generation '{}' does not belong to blob '{}'", gen_id, bid),
                    json!({"generation_id": gen_id, "expected_blob_id": bid, "actual_blob_id": row_blob_id}),
                )));
            }
        }
        if state != "available" {
            return Ok(Some((
                format!(
                    "generation '{}' is '{}' and fenced from accepting new references (R01)",
                    gen_id, state
                ),
                json!({"generation_id": gen_id, "blob_id": row_blob_id, "generation_state": state}),
            )));
        }
        // R01c: even if state were still visible, block reuse if any delete was possibly dispatched.
        let active_delete: i64 = conn
            .prepare_cached(
                "SELECT count(*) FROM gc_provider_targets t
                 JOIN gc_intents g ON g.intent_id = t.intent_id
                 WHERE g.generation_id = ?1
                   AND g.state NOT IN ('cancelled')
                   AND t.dispatch_state IN ('may_be_in_flight','unknown','completed')",
            )
            .map_err(map_sql_err)?
            .query_row(params![gen_id], |r| r.get(0))
            .map_err(map_sql_err)?;
        if active_delete > 0 {
            return Ok(Some((
                format!(
                    "generation '{}' has an in-flight, unknown, or completed remote delete (R01c)",
                    gen_id
                ),
                json!({"generation_id": gen_id, "active_delete_targets": active_delete}),
            )));
        }
        return Ok(None);
    }

    // If only blob_id is supplied, check space ownership if blob exists and ensure at least one
    // healthy unfenced generation exists when generations are present.
    if let Some(bid) = blob_id {
        let blob_space: Option<String> = conn
            .prepare_cached("SELECT space_id FROM blobs WHERE blob_id = ?1")
            .map_err(map_sql_err)?
            .query_row(params![bid], |r| r.get(0))
            .optional()
            .map_err(map_sql_err)?;
        if let Some(bs) = blob_space {
            if bs != space_id {
                return Ok(Some((
                    format!("blob '{}' belongs to space '{}', not '{}'", bid, bs, space_id),
                    json!({"blob_id": bid, "space_id": bs}),
                )));
            }
        }
        let total: i64 = conn
            .prepare_cached("SELECT count(*) FROM blob_generations WHERE blob_id = ?1")
            .map_err(map_sql_err)?
            .query_row(params![bid], |r| r.get(0))
            .map_err(map_sql_err)?;
        if total > 0 {
            let healthy: i64 = conn
                .prepare_cached(
                    "SELECT count(*) FROM blob_generations g
                     WHERE g.blob_id = ?1 AND g.state = 'available'
                       AND NOT EXISTS (
                         SELECT 1 FROM gc_provider_targets t
                         JOIN gc_intents i ON i.intent_id = t.intent_id
                         WHERE i.generation_id = g.generation_id
                           AND i.state NOT IN ('cancelled')
                           AND t.dispatch_state IN ('may_be_in_flight','unknown','completed')
                       )",
                )
                .map_err(map_sql_err)?
                .query_row(params![bid], |r| r.get(0))
                .map_err(map_sql_err)?;
            if healthy == 0 {
                return Ok(Some((
                    format!(
                        "all generations for blob '{}' are fenced/deleting/quarantined (R01)",
                        bid
                    ),
                    json!({"blob_id": bid, "total_generations": total, "healthy_generations": 0}),
                )));
            }
        }
    }
    Ok(None)
}

fn compute_preview_state(
    conn: &rusqlite::Connection,
    vc: &ValidatedCommand,
) -> PfsResult<(Value, Vec<PlanEffect>, Vec<PlanBlocker>)> {
    let mut effects = Vec::new();
    let mut blockers = Vec::new();
    let space_id = &vc.raw.space_id;

    let expected_revs = match &vc.normalized {
        NormalizedCommand::EntryRename {
            entry_id,
            name,
            name_key,
            expected_name_rev,
            from_v1,
        } => {
            let Some(cur) = load_entry_snapshot(conn, entry_id)? else {
                blockers.push(PlanBlocker {
                    code: ErrorCode::NotFound,
                    message: format!("entry '{}' not found", entry_id),
                });
                return Ok((json!({"entry_id": entry_id, "exists": false}), effects, blockers));
            };
            if cur.space_id != *space_id || cur.lifecycle != "active" {
                blockers.push(PlanBlocker {
                    code: ErrorCode::RevConflict,
                    message: format!("entry '{}' is not active in space '{}'", entry_id, space_id),
                });
            }
            if cur.name_rev != *expected_name_rev {
                blockers.push(PlanBlocker {
                    code: ErrorCode::RevConflict,
                    message: format!(
                        "name_rev mismatch: expected {}, actual {}",
                        expected_name_rev, cur.name_rev
                    ),
                });
            }
            let collision = if let Some(ref pid) = cur.parent_entry_id {
                find_active_collision(conn, space_id, &cur.namespace_id, pid, name_key, entry_id)?
            } else {
                None
            };
            if let Some((cid, cname)) = &collision {
                blockers.push(PlanBlocker {
                    code: ErrorCode::RevConflict,
                    message: format!(
                        "normalized name collision in directory with entry '{}' ('{}')",
                        cid, cname
                    ),
                });
            }
            effects.push(PlanEffect {
                kind: if *from_v1 {
                    "entry.rename.v1_mapped"
                } else {
                    "entry.rename"
                }
                .into(),
                entity: "entry".into(),
                entity_id: entry_id.clone(),
                summary: format!("Rename '{}' -> '{}'", cur.name, name),
                before: Some(json!({"name": cur.name, "name_rev": cur.name_rev})),
                after: Some(json!({"name": name, "name_rev": cur.name_rev + 1})),
            });
            json!({
                "entry_id": entry_id,
                "name_rev": cur.name_rev,
                "parent_rev": cur.parent_rev,
                "parent_entry_id": cur.parent_entry_id,
                "collision_entry_id": collision.map(|(id, _)| id),
            })
        }
        NormalizedCommand::EntryReparent {
            entry_id,
            parent_entry_id,
            expected_parent_rev,
        } => {
            let Some(cur) = load_entry_snapshot(conn, entry_id)? else {
                blockers.push(PlanBlocker {
                    code: ErrorCode::NotFound,
                    message: format!("entry '{}' not found", entry_id),
                });
                return Ok((json!({"entry_id": entry_id, "exists": false}), effects, blockers));
            };
            if cur.space_id != *space_id || cur.lifecycle != "active" {
                blockers.push(PlanBlocker {
                    code: ErrorCode::RevConflict,
                    message: format!("entry '{}' is not active in space '{}'", entry_id, space_id),
                });
            }
            if cur.parent_rev != *expected_parent_rev {
                blockers.push(PlanBlocker {
                    code: ErrorCode::RevConflict,
                    message: format!(
                        "parent_rev mismatch: expected {}, actual {}",
                        expected_parent_rev, cur.parent_rev
                    ),
                });
            }
            let target_parent = load_entry_snapshot(conn, parent_entry_id)?;
            let parent_ok = target_parent
                .as_ref()
                .is_some_and(|p| p.space_id == *space_id && p.lifecycle == "active" && p.entry_kind == "dir");
            if !parent_ok {
                blockers.push(PlanBlocker {
                    code: ErrorCode::NotFound,
                    message: format!("target parent '{}' not found or inactive", parent_entry_id),
                });
            } else if would_create_cycle(conn, entry_id, parent_entry_id)? {
                blockers.push(PlanBlocker {
                    code: ErrorCode::InvalidInput,
                    message: "cannot move entry into itself or its descendant".into(),
                });
            }
            let collision = find_active_collision(
                conn,
                space_id,
                &cur.namespace_id,
                parent_entry_id,
                &cur.name_key,
                entry_id,
            )?;
            if let Some((cid, cname)) = &collision {
                blockers.push(PlanBlocker {
                    code: ErrorCode::RevConflict,
                    message: format!(
                        "target directory already contains normalized name '{}' (entry '{}')",
                        cname, cid
                    ),
                });
            }
            effects.push(PlanEffect {
                kind: "entry.reparent".into(),
                entity: "entry".into(),
                entity_id: entry_id.clone(),
                summary: format!(
                    "Move '{}' to parent '{}'",
                    cur.name, parent_entry_id
                ),
                before: Some(json!({"parent_entry_id": cur.parent_entry_id, "parent_rev": cur.parent_rev})),
                after: Some(json!({"parent_entry_id": parent_entry_id, "parent_rev": cur.parent_rev + 1})),
            });
            json!({
                "entry_id": entry_id,
                "name_rev": cur.name_rev,
                "parent_rev": cur.parent_rev,
                "target_parent_entry_id": parent_entry_id,
                "target_parent_exists": parent_ok,
                "collision_entry_id": collision.map(|(id, _)| id),
            })
        }
        NormalizedCommand::EntryUpdate {
            entry_id,
            name,
            name_key,
            parent_entry_id,
            expected_name_rev,
            expected_parent_rev,
        } => {
            let Some(cur) = load_entry_snapshot(conn, entry_id)? else {
                blockers.push(PlanBlocker {
                    code: ErrorCode::NotFound,
                    message: format!("entry '{}' not found", entry_id),
                });
                return Ok((json!({"entry_id": entry_id, "exists": false}), effects, blockers));
            };
            if cur.space_id != *space_id || cur.lifecycle != "active" {
                blockers.push(PlanBlocker {
                    code: ErrorCode::RevConflict,
                    message: format!("entry '{}' is not active in space '{}'", entry_id, space_id),
                });
            }
            if cur.name_rev != *expected_name_rev {
                blockers.push(PlanBlocker {
                    code: ErrorCode::RevConflict,
                    message: format!(
                        "name_rev mismatch: expected {}, actual {}",
                        expected_name_rev, cur.name_rev
                    ),
                });
            }
            if cur.parent_rev != *expected_parent_rev {
                blockers.push(PlanBlocker {
                    code: ErrorCode::RevConflict,
                    message: format!(
                        "parent_rev mismatch: expected {}, actual {}",
                        expected_parent_rev, cur.parent_rev
                    ),
                });
            }
            let target_parent = load_entry_snapshot(conn, parent_entry_id)?;
            let parent_ok = target_parent
                .as_ref()
                .is_some_and(|p| p.space_id == *space_id && p.lifecycle == "active" && p.entry_kind == "dir");
            if !parent_ok {
                blockers.push(PlanBlocker {
                    code: ErrorCode::NotFound,
                    message: format!("target parent '{}' not found or inactive", parent_entry_id),
                });
            } else if would_create_cycle(conn, entry_id, parent_entry_id)? {
                blockers.push(PlanBlocker {
                    code: ErrorCode::InvalidInput,
                    message: "cannot move entry into itself or its descendant".into(),
                });
            }
            let collision = find_active_collision(
                conn,
                space_id,
                &cur.namespace_id,
                parent_entry_id,
                name_key,
                entry_id,
            )?;
            if let Some((cid, cname)) = &collision {
                blockers.push(PlanBlocker {
                    code: ErrorCode::RevConflict,
                    message: format!(
                        "target directory already contains normalized name '{}' (entry '{}')",
                        cname, cid
                    ),
                });
            }
            effects.push(PlanEffect {
                kind: "entry.update".into(),
                entity: "entry".into(),
                entity_id: entry_id.clone(),
                summary: format!(
                    "Atomically rename '{}' -> '{}' and move to '{}'",
                    cur.name, name, parent_entry_id
                ),
                before: Some(json!({
                    "name": cur.name,
                    "parent_entry_id": cur.parent_entry_id,
                    "name_rev": cur.name_rev,
                    "parent_rev": cur.parent_rev,
                })),
                after: Some(json!({
                    "name": name,
                    "parent_entry_id": parent_entry_id,
                    "name_rev": cur.name_rev + 1,
                    "parent_rev": cur.parent_rev + 1,
                })),
            });
            json!({
                "entry_id": entry_id,
                "name_rev": cur.name_rev,
                "parent_rev": cur.parent_rev,
                "target_parent_entry_id": parent_entry_id,
                "target_parent_exists": parent_ok,
                "collision_entry_id": collision.map(|(id, _)| id),
            })
        }
        NormalizedCommand::AssetImport {
            spec,
            name_key,
            resolved_asset_id,
            resolved_entry_id,
            ..
        } => {
            if let Some((msg, _)) =
                check_generation_fence_in_tx(conn, space_id, spec.blob_id.as_deref(), spec.generation_id.as_deref())?
            {
                blockers.push(PlanBlocker {
                    code: ErrorCode::RevConflict,
                    message: msg,
                });
            }
            let collision = if let (Some(pid), Some(eid)) =
                (&spec.parent_entry_id, resolved_entry_id)
            {
                find_active_collision(conn, space_id, &spec.namespace_id, pid, name_key, eid)?
            } else {
                None
            };
            if let Some((cid, cname)) = &collision {
                blockers.push(PlanBlocker {
                    code: ErrorCode::RevConflict,
                    message: format!(
                        "import destination contains normalized name '{}' (entry '{}')",
                        cname, cid
                    ),
                });
            }
            effects.push(PlanEffect {
                kind: "asset.import".into(),
                entity: "asset".into(),
                entity_id: resolved_asset_id.clone(),
                summary: format!("Import '{}' (size={})", spec.name, spec.size_bytes),
                before: None,
                after: Some(json!({
                    "asset_id": resolved_asset_id,
                    "name": spec.name,
                    "parent_entry_id": spec.parent_entry_id,
                    "blob_id": spec.blob_id,
                    "generation_id": spec.generation_id,
                })),
            });
            json!({
                "import_id": spec.import_id,
                "blob_id": spec.blob_id,
                "generation_id": spec.generation_id,
                "collision_entry_id": collision.map(|(id, _)| id),
            })
        }
        NormalizedCommand::EntryCreate {
            entry_id,
            parent_entry_id,
            name,
            name_key,
            namespace_id,
            ..
        } => {
            let collision = if let Some(pid) = parent_entry_id {
                find_active_collision(conn, space_id, namespace_id, pid, name_key, entry_id)?
            } else {
                None
            };
            if let Some((cid, cname)) = &collision {
                blockers.push(PlanBlocker {
                    code: ErrorCode::RevConflict,
                    message: format!(
                        "directory already contains normalized name '{}' (entry '{}')",
                        cname, cid
                    ),
                });
            }
            effects.push(PlanEffect {
                kind: "entry.create".into(),
                entity: "entry".into(),
                entity_id: entry_id.clone(),
                summary: format!("Create entry '{}'", name),
                before: None,
                after: Some(json!({"name": name, "parent_entry_id": parent_entry_id})),
            });
            json!({"entry_id": entry_id, "collision_entry_id": collision.map(|(id, _)| id)})
        }
        NormalizedCommand::RevisionCreate {
            asset_id,
            rev_id,
            blob_id,
            generation_id,
            ..
        } => {
            if let Some((msg, _)) =
                check_generation_fence_in_tx(conn, space_id, blob_id.as_deref(), generation_id.as_deref())?
            {
                blockers.push(PlanBlocker {
                    code: ErrorCode::RevConflict,
                    message: msg,
                });
            }
            effects.push(PlanEffect {
                kind: "revision.create".into(),
                entity: "revision".into(),
                entity_id: rev_id.clone(),
                summary: format!("Create revision '{}' for asset '{}'", rev_id, asset_id),
                before: None,
                after: Some(json!({"asset_id": asset_id, "rev_id": rev_id, "blob_id": blob_id})),
            });
            json!({"asset_id": asset_id, "rev_id": rev_id, "generation_id": generation_id})
        }
        NormalizedCommand::PlacementUnlink {
            entry_id,
            expected_parent_rev,
        } => {
            let Some(cur) = load_entry_snapshot(conn, entry_id)? else {
                blockers.push(PlanBlocker {
                    code: ErrorCode::NotFound,
                    message: format!("entry '{}' not found", entry_id),
                });
                return Ok((json!({"entry_id": entry_id, "exists": false}), effects, blockers));
            };
            if let Some(exp) = expected_parent_rev {
                if cur.parent_rev != *exp {
                    blockers.push(PlanBlocker {
                        code: ErrorCode::RevConflict,
                        message: format!(
                            "parent_rev mismatch: expected {}, actual {}",
                            exp, cur.parent_rev
                        ),
                    });
                }
            }
            effects.push(PlanEffect {
                kind: "placement.unlink".into(),
                entity: "entry".into(),
                entity_id: entry_id.clone(),
                summary: format!("Unlink placement '{}' (does not delete global asset)", cur.name),
                before: Some(json!({"lifecycle": cur.lifecycle, "parent_rev": cur.parent_rev})),
                after: Some(json!({"lifecycle": "unlinked"})),
            });
            json!({"entry_id": entry_id, "parent_rev": cur.parent_rev, "lifecycle": cur.lifecycle})
        }
        NormalizedCommand::AssetTrash { asset_id }
        | NormalizedCommand::AssetRestore { asset_id } => {
            let cur_lifecycle: Option<String> = conn
                .prepare_cached("SELECT lifecycle FROM assets WHERE asset_id = ?1 AND space_id = ?2")
                .map_err(map_sql_err)?
                .query_row(params![asset_id, space_id], |r| r.get(0))
                .optional()
                .map_err(map_sql_err)?;
            let target = if matches!(vc.normalized, NormalizedCommand::AssetTrash { .. }) {
                "trash"
            } else {
                "active"
            };
            if cur_lifecycle.is_none() {
                blockers.push(PlanBlocker {
                    code: ErrorCode::NotFound,
                    message: format!("asset '{}' not found", asset_id),
                });
            }
            effects.push(PlanEffect {
                kind: vc.raw.kind.clone(),
                entity: "asset".into(),
                entity_id: asset_id.clone(),
                summary: format!("Transition asset lifecycle -> '{}'", target),
                before: cur_lifecycle.as_ref().map(|l| json!({"lifecycle": l})),
                after: Some(json!({"lifecycle": target})),
            });
            json!({"asset_id": asset_id, "lifecycle": cur_lifecycle})
        }
        _ => {
            effects.push(PlanEffect {
                kind: vc.raw.kind.clone(),
                entity: vc.raw.entity.clone(),
                entity_id: vc.raw.entity_id.clone(),
                summary: format!("Apply {} on {}:{}", vc.raw.kind, vc.raw.entity, vc.raw.entity_id),
                before: None,
                after: Some(vc.raw.payload.clone()),
            });
            json!({"entity": vc.raw.entity, "entity_id": vc.raw.entity_id})
        }
    };

    Ok((expected_revs, effects, blockers))
}

/// Preview a command without mutating any domain table, returning a persisted `CommandPlan`.
pub fn preview_command(
    db: &CatalogDb,
    cmd: &OperationCommand,
    ttl_ms: Option<i64>,
) -> PfsResult<CommandPlan> {
    let vc = validate_and_normalize(cmd)?;
    let (expected_revs, effects, blockers) = compute_preview_state(db.conn(), &vc)?;
    let plan_id = new_uuid();
    let expires_at_ms = now_ms() + ttl_ms.unwrap_or(DEFAULT_PLAN_TTL_MS).max(1);

    db.conn()
        .execute(
            "INSERT INTO command_plans
             (plan_id, space_id, intent_json, expected_revs_json, effects_json, blockers_json, expires_at_ms, consumed)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 0)",
            params![
                plan_id,
                cmd.space_id,
                vc.request_json,
                canonical_json(&expected_revs),
                canonical_json(&effects),
                canonical_json(&blockers),
                expires_at_ms,
            ],
        )
        .map_err(map_sql_err)?;

    Ok(CommandPlan {
        plan_id,
        space_id: cmd.space_id.clone(),
        command: cmd.clone(),
        request_digest: vc.request_digest,
        expected_revs,
        effects,
        blockers,
        expires_at_ms,
    })
}

fn next_change_seq_in_tx(tx: &Transaction<'_>, space_id: &str) -> PfsResult<i64> {
    let key = format!("change_seq:{}", space_id);
    tx.execute(
        "INSERT INTO local_counters (name, val) VALUES (?1, 1)
         ON CONFLICT(name) DO UPDATE SET val = val + 1",
        params![key],
    )
    .map_err(map_sql_err)?;
    tx.query_row(
        "SELECT val FROM local_counters WHERE name = ?1",
        params![key],
        |r| r.get(0),
    )
    .map_err(map_sql_err)
}

/// Apply a validated command to domain tables inside the caller's transaction.
/// Does NOT write `operations`, `operation_receipts`, or `publisher_state`.
pub fn apply_normalized_command_in_tx(
    tx: &Transaction<'_>,
    vc: &ValidatedCommand,
    seq_override: Option<i64>,
) -> PfsResult<ApplyOutcome> {
    let space_id = &vc.raw.space_id;
    let change_seq = match seq_override {
        Some(s) => s,
        None => next_change_seq_in_tx(tx, space_id)?,
    };

    match &vc.normalized {
        NormalizedCommand::EntryCreate {
            entry_id,
            parent_entry_id,
            asset_id,
            name,
            name_key,
            entry_kind,
            namespace_id,
            origin,
        } => {
            if let Some(pid) = parent_entry_id {
                if let Some((cid, cname)) =
                    find_active_collision(tx, space_id, namespace_id, pid, name_key, entry_id)?
                {
                    return Ok(ApplyOutcome::Conflict {
                        code: ErrorCode::RevConflict,
                        message: format!(
                            "directory already contains normalized name '{}' (entry '{}')",
                            cname, cid
                        ),
                        details: json!({"collision_entry_id": cid, "collision_name": cname, "requested_name": name}),
                    });
                }
            }
            tx.execute(
                "INSERT INTO entries
                 (entry_id, space_id, parent_entry_id, asset_id, name, entry_kind, name_rev, parent_rev, lifecycle, namespace_id, name_key, origin)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, 0, 0, 'active', ?7, ?8, ?9)",
                params![entry_id, space_id, parent_entry_id, asset_id, name, entry_kind, namespace_id, name_key, origin],
            )
            .map_err(map_sql_err)?;
            Ok(ApplyOutcome::Applied {
                result: json!({"entry_id": entry_id, "name": name, "name_rev": 0, "parent_rev": 0}),
            })
        }
        NormalizedCommand::EntryRename {
            entry_id,
            name,
            name_key,
            expected_name_rev,
            from_v1,
        } => {
            let Some(cur) = load_entry_snapshot(tx, entry_id)? else {
                return Ok(ApplyOutcome::Rejected {
                    code: ErrorCode::NotFound,
                    message: format!("entry '{}' not found", entry_id),
                    details: json!({"entry_id": entry_id}),
                });
            };
            if cur.space_id != *space_id || cur.lifecycle != "active" {
                return Ok(ApplyOutcome::Conflict {
                    code: ErrorCode::RevConflict,
                    message: format!("entry '{}' is not active in space '{}'", entry_id, space_id),
                    details: json!({"entry_id": entry_id, "lifecycle": cur.lifecycle}),
                });
            }
            if cur.name_rev != *expected_name_rev {
                return Ok(ApplyOutcome::Conflict {
                    code: ErrorCode::RevConflict,
                    message: format!(
                        "name_rev conflict: expected {}, current {}",
                        expected_name_rev, cur.name_rev
                    ),
                    details: json!({
                        "entry_id": entry_id,
                        "expected_name_rev": expected_name_rev,
                        "current_name_rev": cur.name_rev,
                        "current_name": cur.name,
                        "requested_name": name,
                    }),
                });
            }
            if let Some(ref pid) = cur.parent_entry_id {
                if let Some((cid, cname)) =
                    find_active_collision(tx, space_id, &cur.namespace_id, pid, name_key, entry_id)?
                {
                    return Ok(ApplyOutcome::Conflict {
                        code: ErrorCode::RevConflict,
                        message: format!(
                            "normalized name collision in directory with '{}' ('{}')",
                            cname, cid
                        ),
                        details: json!({
                            "entry_id": entry_id,
                            "collision_entry_id": cid,
                            "collision_name": cname,
                            "requested_name": name,
                        }),
                    });
                }
            }
            let updated = tx
                .execute(
                    "UPDATE entries SET name = ?1, name_key = ?2, name_rev = name_rev + 1
                     WHERE entry_id = ?3 AND name_rev = ?4 AND lifecycle = 'active'",
                    params![name, name_key, entry_id, expected_name_rev],
                )
                .map_err(map_sql_err)?;
            if updated != 1 {
                return Ok(ApplyOutcome::Conflict {
                    code: ErrorCode::RevConflict,
                    message: "concurrent name_rev change during rename".into(),
                    details: json!({"entry_id": entry_id}),
                });
            }
            Ok(ApplyOutcome::Applied {
                result: json!({
                    "entry_id": entry_id,
                    "name": name,
                    "name_rev": cur.name_rev + 1,
                    "parent_rev": cur.parent_rev,
                    "mapped_from_v1": from_v1,
                }),
            })
        }
        NormalizedCommand::EntryReparent {
            entry_id,
            parent_entry_id,
            expected_parent_rev,
        } => {
            let Some(cur) = load_entry_snapshot(tx, entry_id)? else {
                return Ok(ApplyOutcome::Rejected {
                    code: ErrorCode::NotFound,
                    message: format!("entry '{}' not found", entry_id),
                    details: json!({"entry_id": entry_id}),
                });
            };
            if cur.space_id != *space_id || cur.lifecycle != "active" {
                return Ok(ApplyOutcome::Conflict {
                    code: ErrorCode::RevConflict,
                    message: format!("entry '{}' is not active in space '{}'", entry_id, space_id),
                    details: json!({"entry_id": entry_id, "lifecycle": cur.lifecycle}),
                });
            }
            if cur.parent_rev != *expected_parent_rev {
                return Ok(ApplyOutcome::Conflict {
                    code: ErrorCode::RevConflict,
                    message: format!(
                        "parent_rev conflict: expected {}, current {}",
                        expected_parent_rev, cur.parent_rev
                    ),
                    details: json!({
                        "entry_id": entry_id,
                        "expected_parent_rev": expected_parent_rev,
                        "current_parent_rev": cur.parent_rev,
                        "current_parent_entry_id": cur.parent_entry_id,
                        "requested_parent_entry_id": parent_entry_id,
                    }),
                });
            }
            let target_parent = load_entry_snapshot(tx, parent_entry_id)?;
            if !target_parent
                .as_ref()
                .is_some_and(|p| p.space_id == *space_id && p.lifecycle == "active" && p.entry_kind == "dir")
            {
                return Ok(ApplyOutcome::Rejected {
                    code: ErrorCode::NotFound,
                    message: format!("target parent '{}' not found or inactive", parent_entry_id),
                    details: json!({"target_parent_entry_id": parent_entry_id}),
                });
            }
            if would_create_cycle(tx, entry_id, parent_entry_id)? {
                return Ok(ApplyOutcome::Rejected {
                    code: ErrorCode::InvalidInput,
                    message: "cannot move entry into itself or its descendant".into(),
                    details: json!({"entry_id": entry_id, "target_parent_entry_id": parent_entry_id}),
                });
            }
            if let Some((cid, cname)) = find_active_collision(
                tx,
                space_id,
                &cur.namespace_id,
                parent_entry_id,
                &cur.name_key,
                entry_id,
            )? {
                return Ok(ApplyOutcome::Conflict {
                    code: ErrorCode::RevConflict,
                    message: format!(
                        "target directory collision with '{}' ('{}')",
                        cname, cid
                    ),
                    details: json!({
                        "entry_id": entry_id,
                        "target_parent_entry_id": parent_entry_id,
                        "collision_entry_id": cid,
                        "collision_name": cname,
                    }),
                });
            }
            let updated = tx
                .execute(
                    "UPDATE entries SET parent_entry_id = ?1, parent_rev = parent_rev + 1
                     WHERE entry_id = ?2 AND parent_rev = ?3 AND lifecycle = 'active'",
                    params![parent_entry_id, entry_id, expected_parent_rev],
                )
                .map_err(map_sql_err)?;
            if updated != 1 {
                return Ok(ApplyOutcome::Conflict {
                    code: ErrorCode::RevConflict,
                    message: "concurrent parent_rev change during reparent".into(),
                    details: json!({"entry_id": entry_id}),
                });
            }
            Ok(ApplyOutcome::Applied {
                result: json!({
                    "entry_id": entry_id,
                    "parent_entry_id": parent_entry_id,
                    "name_rev": cur.name_rev,
                    "parent_rev": cur.parent_rev + 1,
                }),
            })
        }
        NormalizedCommand::EntryUpdate {
            entry_id,
            name,
            name_key,
            parent_entry_id,
            expected_name_rev,
            expected_parent_rev,
        } => {
            // R02b: atomic joint update — if name_rev, parent_rev, parent validity, or normalized
            // target-directory collision fails, NEITHER field nor revision changes.
            let Some(cur) = load_entry_snapshot(tx, entry_id)? else {
                return Ok(ApplyOutcome::Rejected {
                    code: ErrorCode::NotFound,
                    message: format!("entry '{}' not found", entry_id),
                    details: json!({"entry_id": entry_id}),
                });
            };
            if cur.space_id != *space_id || cur.lifecycle != "active" {
                return Ok(ApplyOutcome::Conflict {
                    code: ErrorCode::RevConflict,
                    message: format!("entry '{}' is not active in space '{}'", entry_id, space_id),
                    details: json!({"entry_id": entry_id, "lifecycle": cur.lifecycle}),
                });
            }
            if cur.name_rev != *expected_name_rev || cur.parent_rev != *expected_parent_rev {
                return Ok(ApplyOutcome::Conflict {
                    code: ErrorCode::RevConflict,
                    message: format!(
                        "joint revision conflict: expected (name={}, parent={}), current (name={}, parent={})",
                        expected_name_rev, expected_parent_rev, cur.name_rev, cur.parent_rev
                    ),
                    details: json!({
                        "entry_id": entry_id,
                        "expected_name_rev": expected_name_rev,
                        "current_name_rev": cur.name_rev,
                        "expected_parent_rev": expected_parent_rev,
                        "current_parent_rev": cur.parent_rev,
                        "current_name": cur.name,
                        "current_parent_entry_id": cur.parent_entry_id,
                        "requested_name": name,
                        "requested_parent_entry_id": parent_entry_id,
                    }),
                });
            }
            let target_parent = load_entry_snapshot(tx, parent_entry_id)?;
            if !target_parent
                .as_ref()
                .is_some_and(|p| p.space_id == *space_id && p.lifecycle == "active" && p.entry_kind == "dir")
            {
                return Ok(ApplyOutcome::Rejected {
                    code: ErrorCode::NotFound,
                    message: format!("target parent '{}' not found or inactive", parent_entry_id),
                    details: json!({"target_parent_entry_id": parent_entry_id}),
                });
            }
            if would_create_cycle(tx, entry_id, parent_entry_id)? {
                return Ok(ApplyOutcome::Rejected {
                    code: ErrorCode::InvalidInput,
                    message: "cannot move entry into itself or its descendant".into(),
                    details: json!({"entry_id": entry_id, "target_parent_entry_id": parent_entry_id}),
                });
            }
            if let Some((cid, cname)) = find_active_collision(
                tx,
                space_id,
                &cur.namespace_id,
                parent_entry_id,
                name_key,
                entry_id,
            )? {
                return Ok(ApplyOutcome::Conflict {
                    code: ErrorCode::RevConflict,
                    message: format!(
                        "target directory collision with normalized name '{}' (entry '{}')",
                        cname, cid
                    ),
                    details: json!({
                        "entry_id": entry_id,
                        "target_parent_entry_id": parent_entry_id,
                        "collision_entry_id": cid,
                        "collision_name": cname,
                        "requested_name": name,
                        "requested_name_key": name_key,
                    }),
                });
            }
            let updated = tx
                .execute(
                    "UPDATE entries
                     SET name = ?1, name_key = ?2, parent_entry_id = ?3,
                         name_rev = name_rev + 1, parent_rev = parent_rev + 1
                     WHERE entry_id = ?4 AND name_rev = ?5 AND parent_rev = ?6 AND lifecycle = 'active'",
                    params![
                        name,
                        name_key,
                        parent_entry_id,
                        entry_id,
                        expected_name_rev,
                        expected_parent_rev
                    ],
                )
                .map_err(map_sql_err)?;
            if updated != 1 {
                return Ok(ApplyOutcome::Conflict {
                    code: ErrorCode::RevConflict,
                    message: "concurrent modification aborted joint entry.update".into(),
                    details: json!({"entry_id": entry_id}),
                });
            }
            Ok(ApplyOutcome::Applied {
                result: json!({
                    "entry_id": entry_id,
                    "name": name,
                    "parent_entry_id": parent_entry_id,
                    "name_rev": cur.name_rev + 1,
                    "parent_rev": cur.parent_rev + 1,
                }),
            })
        }
        NormalizedCommand::PlacementUnlink {
            entry_id,
            expected_parent_rev,
        } => {
            let Some(cur) = load_entry_snapshot(tx, entry_id)? else {
                return Ok(ApplyOutcome::Rejected {
                    code: ErrorCode::NotFound,
                    message: format!("entry '{}' not found", entry_id),
                    details: json!({"entry_id": entry_id}),
                });
            };
            if cur.space_id != *space_id {
                return Ok(ApplyOutcome::Rejected {
                    code: ErrorCode::NotFound,
                    message: format!("entry '{}' not found in space '{}'", entry_id, space_id),
                    details: json!({"entry_id": entry_id, "space_id": space_id}),
                });
            }
            if let Some(exp) = expected_parent_rev {
                if cur.parent_rev != *exp {
                    return Ok(ApplyOutcome::Conflict {
                        code: ErrorCode::RevConflict,
                        message: format!(
                            "parent_rev conflict: expected {}, current {}",
                            exp, cur.parent_rev
                        ),
                        details: json!({"entry_id": entry_id, "current_parent_rev": cur.parent_rev}),
                    });
                }
            }
            tx.execute(
                "UPDATE entries SET lifecycle = 'unlinked', parent_rev = parent_rev + 1
                 WHERE entry_id = ?1 AND lifecycle = 'active'",
                params![entry_id],
            )
            .map_err(map_sql_err)?;
            Ok(ApplyOutcome::Applied {
                result: json!({"entry_id": entry_id, "lifecycle": "unlinked"}),
            })
        }
        NormalizedCommand::AssetDisplayName {
            asset_id,
            display_name,
        } => {
            let updated = tx
                .execute(
                    "UPDATE assets SET display_name = ?1, changed_seq = ?2
                     WHERE asset_id = ?3 AND space_id = ?4",
                    params![display_name, change_seq, asset_id, space_id],
                )
                .map_err(map_sql_err)?;
            if updated == 0 {
                return Ok(ApplyOutcome::Rejected {
                    code: ErrorCode::NotFound,
                    message: format!("asset '{}' not found", asset_id),
                    details: json!({"asset_id": asset_id}),
                });
            }
            Ok(ApplyOutcome::Applied {
                result: json!({"asset_id": asset_id, "display_name": display_name}),
            })
        }
        NormalizedCommand::AssetTrash { asset_id } => {
            let updated = tx
                .execute(
                    "UPDATE assets SET lifecycle = 'trash', changed_seq = ?1
                     WHERE asset_id = ?2 AND space_id = ?3",
                    params![change_seq, asset_id, space_id],
                )
                .map_err(map_sql_err)?;
            if updated == 0 {
                return Ok(ApplyOutcome::Rejected {
                    code: ErrorCode::NotFound,
                    message: format!("asset '{}' not found", asset_id),
                    details: json!({"asset_id": asset_id}),
                });
            }
            Ok(ApplyOutcome::Applied {
                result: json!({"asset_id": asset_id, "lifecycle": "trash"}),
            })
        }
        NormalizedCommand::AssetRestore { asset_id } => {
            let updated = tx
                .execute(
                    "UPDATE assets SET lifecycle = 'active', changed_seq = ?1
                     WHERE asset_id = ?2 AND space_id = ?3",
                    params![change_seq, asset_id, space_id],
                )
                .map_err(map_sql_err)?;
            if updated == 0 {
                return Ok(ApplyOutcome::Rejected {
                    code: ErrorCode::NotFound,
                    message: format!("asset '{}' not found", asset_id),
                    details: json!({"asset_id": asset_id}),
                });
            }
            Ok(ApplyOutcome::Applied {
                result: json!({"asset_id": asset_id, "lifecycle": "active"}),
            })
        }
        NormalizedCommand::AssetImport {
            spec,
            name_key,
            resolved_asset_id,
            resolved_rev_id,
            resolved_entry_id,
        } => {
            // R01 / R01c fence check serialized inside the same publisher transaction.
            if let Some((msg, details)) =
                check_generation_fence_in_tx(tx, space_id, spec.blob_id.as_deref(), spec.generation_id.as_deref())?
            {
                return Ok(ApplyOutcome::Conflict {
                    code: ErrorCode::RevConflict,
                    message: msg,
                    details,
                });
            }
            if let (Some(pid), Some(eid)) = (&spec.parent_entry_id, resolved_entry_id) {
                if let Some((cid, cname)) =
                    find_active_collision(tx, space_id, &spec.namespace_id, pid, name_key, eid)?
                {
                    return Ok(ApplyOutcome::Conflict {
                        code: ErrorCode::RevConflict,
                        message: format!(
                            "import destination collision with '{}' ('{}')",
                            cname, cid
                        ),
                        details: json!({"collision_entry_id": cid, "collision_name": cname}),
                    });
                }
            }
            if let Some(ref bid) = spec.blob_id {
                tx.execute(
                    "INSERT OR IGNORE INTO blobs
                     (blob_id, space_id, plain_size, cipher_profile, key_epoch, created_seq)
                     VALUES (?1, ?2, ?3, 'rclone-crypt-xsalsa20poly1305-v1', 'ep-default', ?4)",
                    params![bid, space_id, spec.size_bytes as i64, change_seq],
                )
                .map_err(map_sql_err)?;
            }
            tx.execute(
                "INSERT INTO assets
                 (asset_id, space_id, kind, lifecycle, display_name, current_rev_id, created_seq, changed_seq)
                 VALUES (?1, ?2, ?3, 'active', ?4, ?5, ?6, ?6)",
                params![
                    resolved_asset_id,
                    space_id,
                    spec.kind,
                    spec.name,
                    resolved_rev_id,
                    change_seq
                ],
            )
            .map_err(map_sql_err)?;
            tx.execute(
                "INSERT INTO asset_revisions
                 (rev_id, asset_id, blob_id, parent_rev_id, source_observation, created_by, created_at_ms, state)
                 VALUES (?1, ?2, ?3, NULL, ?4, ?5, ?6, 'active')",
                params![
                    resolved_rev_id,
                    resolved_asset_id,
                    spec.blob_id,
                    spec.source_ref,
                    vc.raw.actor_device,
                    now_ms(),
                ],
            )
            .map_err(map_sql_err)?;
            if let (Some(pid), Some(eid)) = (&spec.parent_entry_id, resolved_entry_id) {
                tx.execute(
                    "INSERT INTO entries
                     (entry_id, space_id, parent_entry_id, asset_id, name, entry_kind, name_rev, parent_rev, lifecycle, namespace_id, name_key, origin)
                     VALUES (?1, ?2, ?3, ?4, ?5, 'file', 0, 0, 'active', ?6, ?7, 'managed')",
                    params![eid, space_id, pid, resolved_asset_id, spec.name, spec.namespace_id, name_key],
                )
                .map_err(map_sql_err)?;
            }
            for rel in &spec.relations {
                match rel.kind.as_str() {
                    "collection" => {
                        tx.execute(
                            "INSERT INTO collection_members (collection_id, asset_id, present, changed_seq)
                             VALUES (?1, ?2, 1, ?3)
                             ON CONFLICT(collection_id, asset_id) DO UPDATE SET present=1, changed_seq=?3",
                            params![rel.target_id, resolved_asset_id, change_seq],
                        )
                        .map_err(map_sql_err)?;
                    }
                    "label" => {
                        tx.execute(
                            "INSERT INTO asset_labels (asset_id, label_id, present, changed_seq)
                             VALUES (?1, ?2, 1, ?3)
                             ON CONFLICT(asset_id, label_id) DO UPDATE SET present=1, changed_seq=?3",
                            params![resolved_asset_id, rel.target_id, change_seq],
                        )
                        .map_err(map_sql_err)?;
                    }
                    _ => {}
                }
            }
            Ok(ApplyOutcome::Applied {
                result: json!({
                    "import_id": spec.import_id,
                    "asset_id": resolved_asset_id,
                    "rev_id": resolved_rev_id,
                    "entry_id": resolved_entry_id,
                    "blob_id": spec.blob_id,
                    "generation_id": spec.generation_id,
                }),
            })
        }
        NormalizedCommand::RevisionCreate {
            asset_id,
            rev_id,
            blob_id,
            generation_id,
            parent_rev_id,
            created_by,
        } => {
            if let Some((msg, details)) =
                check_generation_fence_in_tx(tx, space_id, blob_id.as_deref(), generation_id.as_deref())?
            {
                return Ok(ApplyOutcome::Conflict {
                    code: ErrorCode::RevConflict,
                    message: msg,
                    details,
                });
            }
            let exists: i64 = tx
                .query_row(
                    "SELECT count(*) FROM assets WHERE asset_id = ?1 AND space_id = ?2",
                    params![asset_id, space_id],
                    |r| r.get(0),
                )
                .map_err(map_sql_err)?;
            if exists == 0 {
                return Ok(ApplyOutcome::Rejected {
                    code: ErrorCode::NotFound,
                    message: format!("asset '{}' not found", asset_id),
                    details: json!({"asset_id": asset_id}),
                });
            }
            tx.execute(
                "INSERT INTO asset_revisions
                 (rev_id, asset_id, blob_id, parent_rev_id, source_observation, created_by, created_at_ms, state)
                 VALUES (?1, ?2, ?3, ?4, NULL, ?5, ?6, 'active')",
                params![rev_id, asset_id, blob_id, parent_rev_id, created_by, now_ms()],
            )
            .map_err(map_sql_err)?;
            tx.execute(
                "UPDATE assets SET current_rev_id = ?1, changed_seq = ?2 WHERE asset_id = ?3",
                params![rev_id, change_seq, asset_id],
            )
            .map_err(map_sql_err)?;
            Ok(ApplyOutcome::Applied {
                result: json!({"asset_id": asset_id, "rev_id": rev_id, "blob_id": blob_id}),
            })
        }
        NormalizedCommand::CollectionCreate {
            collection_id,
            name,
            kind,
        } => {
            tx.execute(
                "INSERT INTO collections (collection_id, space_id, name, kind, changed_seq)
                 VALUES (?1, ?2, ?3, ?4, ?5)
                 ON CONFLICT(collection_id) DO UPDATE SET name=?3, kind=?4, changed_seq=?5",
                params![collection_id, space_id, name, kind, change_seq],
            )
            .map_err(map_sql_err)?;
            Ok(ApplyOutcome::Applied {
                result: json!({"collection_id": collection_id, "name": name}),
            })
        }
        NormalizedCommand::MembershipSet {
            collection_id,
            asset_id,
            present,
            expected_changed_seq,
        } => {
            let col_ok: i64 = tx
                .prepare_cached("SELECT count(*) FROM collections WHERE collection_id = ?1 AND space_id = ?2")
                .map_err(map_sql_err)?
                .query_row(params![collection_id, space_id], |r| r.get(0))
                .map_err(map_sql_err)?;
            let asset_ok: i64 = tx
                .prepare_cached("SELECT count(*) FROM assets WHERE asset_id = ?1 AND space_id = ?2")
                .map_err(map_sql_err)?
                .query_row(params![asset_id, space_id], |r| r.get(0))
                .map_err(map_sql_err)?;
            if col_ok == 0 || asset_ok == 0 {
                return Ok(ApplyOutcome::Rejected {
                    code: ErrorCode::NotFound,
                    message: "collection_id or asset_id not found in space".into(),
                    details: json!({"collection_id": collection_id, "asset_id": asset_id, "space_id": space_id}),
                });
            }
            let cur: Option<(i64, i64)> = tx
                .query_row(
                    "SELECT present, changed_seq FROM collection_members WHERE collection_id = ?1 AND asset_id = ?2",
                    params![collection_id, asset_id],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()
                .map_err(map_sql_err)?;
            let target = *present as i64;
            if let Some((cur_present, cur_seq)) = cur {
                if cur_present == target {
                    return Ok(ApplyOutcome::Applied {
                        result: json!({"collection_id": collection_id, "asset_id": asset_id, "present": present, "noop": true}),
                    });
                }
                if let Some(exp) = expected_changed_seq {
                    if cur_seq != *exp {
                        return Ok(ApplyOutcome::Conflict {
                            code: ErrorCode::RevConflict,
                            message: "collection membership changed since expected_changed_seq".into(),
                            details: json!({"collection_id": collection_id, "asset_id": asset_id, "current_changed_seq": cur_seq}),
                        });
                    }
                }
            }
            tx.execute(
                "INSERT INTO collection_members (collection_id, asset_id, present, changed_seq)
                 VALUES (?1, ?2, ?3, ?4)
                 ON CONFLICT(collection_id, asset_id) DO UPDATE SET present=?3, changed_seq=?4",
                params![collection_id, asset_id, target, change_seq],
            )
            .map_err(map_sql_err)?;
            Ok(ApplyOutcome::Applied {
                result: json!({"collection_id": collection_id, "asset_id": asset_id, "present": present, "changed_seq": change_seq}),
            })
        }
        NormalizedCommand::AssetLabelSet {
            asset_id,
            label_id,
            present,
            expected_changed_seq,
        } => {
            let lbl_ok: i64 = tx
                .prepare_cached("SELECT count(*) FROM labels WHERE label_id = ?1 AND space_id = ?2")
                .map_err(map_sql_err)?
                .query_row(params![label_id, space_id], |r| r.get(0))
                .map_err(map_sql_err)?;
            let asset_ok: i64 = tx
                .prepare_cached("SELECT count(*) FROM assets WHERE asset_id = ?1 AND space_id = ?2")
                .map_err(map_sql_err)?
                .query_row(params![asset_id, space_id], |r| r.get(0))
                .map_err(map_sql_err)?;
            if lbl_ok == 0 || asset_ok == 0 {
                return Ok(ApplyOutcome::Rejected {
                    code: ErrorCode::NotFound,
                    message: "label_id or asset_id not found in space".into(),
                    details: json!({"label_id": label_id, "asset_id": asset_id, "space_id": space_id}),
                });
            }
            let cur: Option<(i64, i64)> = tx
                .query_row(
                    "SELECT present, changed_seq FROM asset_labels WHERE asset_id = ?1 AND label_id = ?2",
                    params![asset_id, label_id],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()
                .map_err(map_sql_err)?;
            let target = *present as i64;
            if let Some((cur_present, cur_seq)) = cur {
                if cur_present == target {
                    return Ok(ApplyOutcome::Applied {
                        result: json!({"asset_id": asset_id, "label_id": label_id, "present": present, "noop": true}),
                    });
                }
                if let Some(exp) = expected_changed_seq {
                    if cur_seq != *exp {
                        return Ok(ApplyOutcome::Conflict {
                            code: ErrorCode::RevConflict,
                            message: "asset label changed since expected_changed_seq".into(),
                            details: json!({"asset_id": asset_id, "label_id": label_id, "current_changed_seq": cur_seq}),
                        });
                    }
                }
            }
            tx.execute(
                "INSERT INTO asset_labels (asset_id, label_id, present, changed_seq)
                 VALUES (?1, ?2, ?3, ?4)
                 ON CONFLICT(asset_id, label_id) DO UPDATE SET present=excluded.present, changed_seq=excluded.changed_seq",
                params![asset_id, label_id, target, change_seq],
            )
            .map_err(map_sql_err)?;
            Ok(ApplyOutcome::Applied {
                result: json!({"asset_id": asset_id, "label_id": label_id, "present": present, "changed_seq": change_seq}),
            })
        }
        NormalizedCommand::FactSet {
            fact_id,
            asset_id,
            revision_id,
            field_key,
            value_type,
            value_json,
            source,
            confidence,
            override_state,
        } => {
            let asset_ok: i64 = tx
                .prepare_cached("SELECT count(*) FROM assets WHERE asset_id = ?1 AND space_id = ?2")
                .map_err(map_sql_err)?
                .query_row(params![asset_id, space_id], |r| r.get(0))
                .map_err(map_sql_err)?;
            if asset_ok == 0 {
                return Ok(ApplyOutcome::Rejected {
                    code: ErrorCode::NotFound,
                    message: format!("asset '{}' not found in space '{}'", asset_id, space_id),
                    details: json!({"asset_id": asset_id, "space_id": space_id}),
                });
            }
            // Preserve human overrides against late non-manual analyzer writes (§4.4, §12.1).
            let existing: Option<(String, String, String)> = tx
                .prepare_cached(
                    "SELECT asset_id, source, override_state FROM facts WHERE fact_id = ?1",
                )
                .map_err(map_sql_err)?
                .query_row(params![fact_id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
                .optional()
                .map_err(map_sql_err)?;
            if let Some((ex_asset, ex_src, ex_ovr)) = existing {
                if ex_asset != *asset_id {
                    return Ok(ApplyOutcome::Conflict {
                        code: ErrorCode::RevConflict,
                        message: "fact_id already belongs to a different asset".into(),
                        details: json!({"fact_id": fact_id, "existing_asset_id": ex_asset}),
                    });
                }
                let is_human_protected = matches!(ex_src.as_str(), "manual" | "manual_clear")
                    || matches!(
                        ex_ovr.as_str(),
                        "confirmed" | "override" | "locked" | "rejected" | "manual_clear" | "manual"
                    );
                if is_human_protected && !matches!(source.as_str(), "manual" | "manual_clear") {
                    return Ok(ApplyOutcome::Conflict {
                        code: ErrorCode::RevConflict,
                        message: "cannot overwrite human-protected fact with non-manual source".into(),
                        details: json!({"fact_id": fact_id, "existing_source": ex_src, "existing_override_state": ex_ovr}),
                    });
                }
            }
            tx.execute(
                "INSERT INTO facts
                 (fact_id, asset_id, revision_id, field_key, value_type, value_json, source, confidence, override_state, analyzer_version, changed_seq)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, NULL, ?10)
                 ON CONFLICT(fact_id) DO UPDATE SET
                   value_type=?5, value_json=?6, source=?7, confidence=?8, override_state=?9, changed_seq=?10",
                params![fact_id, asset_id, revision_id, field_key, value_type, value_json, source, confidence, override_state, change_seq],
            )
            .map_err(map_sql_err)?;
            Ok(ApplyOutcome::Applied {
                result: json!({"fact_id": fact_id, "asset_id": asset_id, "field_key": field_key}),
            })
        }
        NormalizedCommand::EntityLink {
            edge_id,
            src_type,
            src_id,
            predicate,
            dst_type,
            dst_id,
            provenance,
            status,
            version_ref,
        } => {
            tx.execute(
                "INSERT INTO entity_edges
                 (edge_id, src_type, src_id, predicate, dst_type, dst_id, provenance, status, version_ref, changed_seq)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
                 ON CONFLICT(edge_id) DO UPDATE SET
                   predicate=?4, provenance=?7, status=?8, version_ref=?9, changed_seq=?10",
                params![edge_id, src_type, src_id, predicate, dst_type, dst_id, provenance, status, version_ref, change_seq],
            )
            .map_err(map_sql_err)?;
            Ok(ApplyOutcome::Applied {
                result: json!({"edge_id": edge_id, "predicate": predicate}),
            })
        }
        NormalizedCommand::ViewUpdateRule {
            view_id,
            name,
            query_ast_json,
            rule_rev,
            scope,
            mode,
        } => {
            let ast: pfs_model::QueryAst = serde_json::from_str(query_ast_json)
                .map_err(|e| PfsError::invalid(format!("invalid query_ast_json: {}", e)))?;
            let mut known_fields = std::collections::BTreeSet::new();
            {
                let mut fstmt = tx
                    .prepare_cached("SELECT field_key FROM field_registry")
                    .map_err(map_sql_err)?;
                let rows = fstmt
                    .query_map([], |r| r.get::<_, String>(0))
                    .map_err(map_sql_err)?;
                for r in rows {
                    known_fields.insert(r.map_err(map_sql_err)?);
                }
            }
            pfs_model::validate_query_ast(&ast, Some(&known_fields))?;
            let ast_scope_str = serde_json::to_value(ast.scope)
                .ok()
                .and_then(|v| v.as_str().map(str::to_string))
                .unwrap_or_else(|| "all".into());
            if let Some(ref req_scope) = scope {
                if req_scope != &ast_scope_str {
                    return Ok(ApplyOutcome::Rejected {
                        code: ErrorCode::InvalidInput,
                        message: format!(
                            "view payload scope '{}' conflicts with query_ast.scope '{}'",
                            req_scope, ast_scope_str
                        ),
                        details: json!({"payload_scope": req_scope, "ast_scope": ast_scope_str}),
                    });
                }
            }
            let existing: Option<(String, String, String)> = tx
                .query_row(
                    "SELECT name, scope, mode FROM views WHERE view_id = ?1",
                    params![view_id],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .optional()
                .map_err(map_sql_err)?;
            let eff_name = name
                .clone()
                .or_else(|| existing.as_ref().map(|e| e.0.clone()))
                .unwrap_or_else(|| view_id.clone());
            let eff_scope = scope.clone().unwrap_or(ast_scope_str);
            let eff_mode = mode
                .clone()
                .or_else(|| existing.as_ref().map(|e| e.2.clone()))
                .unwrap_or_else(|| "dynamic".into());
            tx.execute(
                "INSERT INTO views (view_id, space_id, name, query_ast_json, rule_rev, scope, mode, changed_seq)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
                 ON CONFLICT(view_id) DO UPDATE SET
                   name=?3, query_ast_json=?4, rule_rev=?5, scope=?6, mode=?7, changed_seq=?8",
                params![view_id, space_id, eff_name, query_ast_json, rule_rev, eff_scope, eff_mode, change_seq],
            )
            .map_err(map_sql_err)?;
            Ok(ApplyOutcome::Applied {
                result: json!({"view_id": view_id, "rule_rev": rule_rev}),
            })
        }
    }
}

pub fn load_receipt_bundle_conn(
    conn: &rusqlite::Connection,
    op_id: &str,
) -> PfsResult<Option<ReceiptBundle>> {
    let mut stmt = conn
        .prepare_cached(
            "SELECT receipt_id, op_id, space_id, request_digest, receipt_kind, status,
                    decision_source, decision_epoch, decision_seq, result_json
             FROM operation_receipts WHERE op_id = ?1",
        )
        .map_err(map_sql_err)?;
    let rows = stmt
        .query_map(params![op_id], |r| {
            let kind_str: String = r.get(4)?;
            let status_str: String = r.get(5)?;
            let src_str: Option<String> = r.get(6)?;
            let result_str: String = r.get(9)?;
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
                kind_str,
                status_str,
                src_str,
                r.get::<_, Option<String>>(7)?,
                r.get::<_, Option<i64>>(8)?,
                result_str,
            ))
        })
        .map_err(map_sql_err)?;

    let mut local_acceptance = None;
    let mut terminal = None;
    let mut digest = None;

    for row in rows {
        let (rid, oid, sid, req_digest, kind_s, status_s, src_s, epoch, seq, result_s) =
            row.map_err(map_sql_err)?;
        let kind = match kind_s.as_str() {
            "local_acceptance" => ReceiptKind::LocalAcceptance,
            "terminal" => ReceiptKind::Terminal,
            other => {
                return Err(PfsError::integrity(format!(
                    "unknown receipt_kind '{}'",
                    other
                )));
            }
        };
        let status = OperationState::parse(&status_s).ok_or_else(|| {
            PfsError::integrity(format!("unknown receipt status '{}'", status_s))
        })?;
        let decision_source = match src_s {
            Some(s) => Some(DecisionSource::parse(&s).ok_or_else(|| {
                PfsError::integrity(format!("unknown decision_source '{}'", s))
            })?),
            None => None,
        };
        let result = serde_json::from_str(&result_s).unwrap_or(Value::Null);
        digest = Some(req_digest.clone());
        let rec = ReceiptRecord {
            receipt_id: rid,
            op_id: oid,
            space_id: sid,
            request_digest: req_digest,
            receipt_kind: kind,
            status,
            decision_source,
            decision_epoch: epoch,
            decision_seq: seq,
            result,
        };
        match kind {
            ReceiptKind::LocalAcceptance => local_acceptance = Some(rec),
            ReceiptKind::Terminal => terminal = Some(rec),
        }
    }

    let Some(request_digest) = digest else {
        return Ok(None);
    };
    Ok(Some(ReceiptBundle {
        op_id: op_id.to_string(),
        request_digest,
        local_acceptance,
        terminal,
        deduplicated: false,
    }))
}

pub fn get_receipt_bundle(db: &CatalogDb, op_id: &str) -> PfsResult<Option<ReceiptBundle>> {
    load_receipt_bundle_conn(db.conn(), op_id)
}

/// Persist or verify `operations` row and `local_acceptance` receipt in an active transaction.
pub fn ensure_operation_and_acceptance_in_tx(
    tx: &Transaction<'_>,
    vc: &ValidatedCommand,
    initial_state: OperationState,
    result: &Value,
) -> PfsResult<Option<ReceiptBundle>> {
    if let Some(mut existing) = load_receipt_bundle_conn(tx, &vc.raw.op_id)? {
        if existing.request_digest != vc.request_digest {
            return Err(PfsError::rev_conflict(format!(
                "op_id '{}' reused with conflicting request_digest (expected {}, got {})",
                vc.raw.op_id, existing.request_digest, vc.request_digest
            ))
            .with_op_id(vc.raw.op_id.clone()));
        }
        existing.deduplicated = true;
        return Ok(Some(existing));
    }

    let op_exists: Option<String> = tx
        .query_row(
            "SELECT request_json FROM operations WHERE op_id = ?1",
            params![vc.raw.op_id],
            |r| r.get(0),
        )
        .optional()
        .map_err(map_sql_err)?;
    if let Some(existing_req) = op_exists {
        if existing_req != vc.request_json {
            return Err(PfsError::rev_conflict(format!(
                "op_id '{}' already recorded with different request payload",
                vc.raw.op_id
            ))
            .with_op_id(vc.raw.op_id.clone()));
        }
    } else {
        tx.execute(
            "INSERT INTO operations
             (op_id, space_id, actor_device, command_schema, payload_schema, entity, entity_id, kind,
              legacy_base_rev, expected_name_rev, expected_parent_rev, request_json, payload_json,
              state, terminal_source, applied_epoch, applied_seq)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, NULL, NULL, NULL)",
            params![
                vc.raw.op_id,
                vc.raw.space_id,
                vc.raw.actor_device,
                vc.raw.command_schema as i64,
                vc.raw.payload_schema as i64,
                vc.raw.entity,
                vc.raw.entity_id,
                vc.raw.kind,
                vc.legacy_base_rev,
                vc.resolved_expected_name_rev,
                vc.resolved_expected_parent_rev,
                vc.request_json,
                vc.payload_json,
                initial_state.as_str(),
            ],
        )
        .map_err(map_sql_err)?;
    }

    let acceptance_status = match initial_state {
        OperationState::PendingPublish => OperationState::PendingPublish,
        OperationState::NeedsReview => OperationState::NeedsReview,
        _ => OperationState::AcceptedLocal,
    };
    tx.execute(
        "INSERT INTO operation_receipts
         (receipt_id, op_id, space_id, request_digest, receipt_kind, status,
          decision_source, decision_epoch, decision_seq, result_json)
         VALUES (?1, ?2, ?3, ?4, 'local_acceptance', ?5, NULL, NULL, NULL, ?6)",
        params![
            new_uuid(),
            vc.raw.op_id,
            vc.raw.space_id,
            vc.request_digest,
            acceptance_status.as_str(),
            canonical_json(result),
        ],
    )
    .map_err(map_sql_err)?;

    Ok(None)
}

/// Write a `terminal` receipt and finalize `operations` row inside the caller's transaction.
pub fn record_terminal_receipt_in_tx(
    tx: &Transaction<'_>,
    vc: &ValidatedCommand,
    status: OperationState,
    source: DecisionSource,
    epoch: Option<&str>,
    seq: Option<i64>,
    result: &Value,
) -> PfsResult<()> {
    match (source, epoch, seq, status) {
        (
            DecisionSource::Local,
            None,
            None,
            OperationState::CommittedLocal | OperationState::Conflict | OperationState::Rejected,
        ) => {}
        (
            DecisionSource::Publisher,
            Some(_),
            Some(_),
            OperationState::CommittedRemote | OperationState::Conflict | OperationState::Rejected,
        ) => {}
        _ => {
            return Err(PfsError::invalid(
                "invalid terminal receipt source/epoch/seq/status combination",
            ));
        }
    }

    tx.execute(
        "UPDATE operations
         SET state = ?1, terminal_source = ?2, applied_epoch = ?3, applied_seq = ?4
         WHERE op_id = ?5",
        params![
            status.as_str(),
            source.as_str(),
            epoch,
            seq,
            vc.raw.op_id,
        ],
    )
    .map_err(map_sql_err)?;

    tx.execute(
        "INSERT INTO operation_receipts
         (receipt_id, op_id, space_id, request_digest, receipt_kind, status,
          decision_source, decision_epoch, decision_seq, result_json)
         VALUES (?1, ?2, ?3, ?4, 'terminal', ?5, ?6, ?7, ?8, ?9)",
        params![
            new_uuid(),
            vc.raw.op_id,
            vc.raw.space_id,
            vc.request_digest,
            status.as_str(),
            source.as_str(),
            epoch,
            seq,
            canonical_json(result),
        ],
    )
    .map_err(map_sql_err)?;
    Ok(())
}

/// Commit a previously generated `CommandPlan`, re-validating TTL, consumption state,
/// live revision snapshot (`STALE_PLAN`), and `op_id` idempotency.
pub fn commit_plan(
    db: &mut CatalogDb,
    plan_id: &str,
    mode: CommandMode,
) -> PfsResult<ReceiptBundle> {
    let tx = Transaction::new_unchecked(db.conn_mut(), TransactionBehavior::Immediate)
        .map_err(map_sql_err)?;

    let row: Option<(String, String, String, i64, i64)> = tx
        .query_row(
            "SELECT intent_json, expected_revs_json, blockers_json, expires_at_ms, consumed
             FROM command_plans WHERE plan_id = ?1",
            params![plan_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
        )
        .optional()
        .map_err(map_sql_err)?;

    let Some((intent_json, expected_revs_json, blockers_json, expires_at_ms, consumed)) = row else {
        return Err(PfsError::not_found(format!("command plan '{}' not found", plan_id)));
    };
    let cmd: OperationCommand = serde_json::from_str(&intent_json)
        .map_err(|e| PfsError::integrity(format!("corrupt plan intent_json: {}", e)))?;
    let vc = validate_and_normalize(&cmd)?;

    // Check op_id idempotency before STALE_PLAN so retried commits of an already-executed op
    // cleanly return their original receipt bundle (or digest conflict error).
    if let Some(mut existing) = load_receipt_bundle_conn(&tx, &vc.raw.op_id)? {
        if existing.request_digest != vc.request_digest {
            return Err(PfsError::rev_conflict(format!(
                "op_id '{}' reused with conflicting request_digest",
                vc.raw.op_id
            ))
            .with_op_id(vc.raw.op_id));
        }
        existing.deduplicated = true;
        return Ok(existing);
    }

    if consumed != 0 || expires_at_ms <= now_ms() {
        return Err(PfsError::new(
            ErrorCode::StalePlan,
            "command plan expired or was already consumed",
            "Re-run preview before committing.",
        )
        .with_op_id(vc.raw.op_id));
    }

    let preview_blockers: Vec<PlanBlocker> =
        serde_json::from_str(&blockers_json).unwrap_or_default();
    if let Some(b) = preview_blockers.first() {
        return Err(PfsError::new(
            b.code,
            b.message.clone(),
            "Resolve preview blocker and run preview again.",
        )
        .with_op_id(vc.raw.op_id));
    }

    // Re-evaluate live state and verify it has not drifted from the preview snapshot.
    let (live_revs, _, live_blockers) = compute_preview_state(&tx, &vc)?;
    if canonical_json(&live_revs) != expected_revs_json || !live_blockers.is_empty() {
        return Err(PfsError::new(
            ErrorCode::StalePlan,
            "state changed since command preview",
            "Re-run preview to review updated revisions and conflicts.",
        )
        .with_op_id(vc.raw.op_id));
    }

    let bundle = execute_in_tx(&tx, &vc, mode)?;
    tx.execute(
        "UPDATE command_plans SET consumed = 1 WHERE plan_id = ?1",
        params![plan_id],
    )
    .map_err(map_sql_err)?;
    tx.commit().map_err(map_sql_err)?;
    Ok(bundle)
}

fn execute_in_tx(
    tx: &Transaction<'_>,
    vc: &ValidatedCommand,
    mode: CommandMode,
) -> PfsResult<ReceiptBundle> {
    match mode {
        CommandMode::Synced => {
            let accept_payload = json!({"status": "pending_publish", "op_id": vc.raw.op_id});
            if let Some(existing) = ensure_operation_and_acceptance_in_tx(
                tx,
                vc,
                OperationState::PendingPublish,
                &accept_payload,
            )? {
                return Ok(existing);
            }
            // Enqueue durable job inside the same SQLite transaction (zero second queue).
            let job_id = new_uuid();
            tx.execute(
                "INSERT OR IGNORE INTO jobs
                 (job_id, kind, dedup_key, instance_id, binding_rev, input_rev, payload_json, checkpoint_json, state)
                 VALUES (?1, 'publish_op', ?2, NULL, NULL, ?3, ?4, NULL, 'queued')",
                params![job_id, vc.raw.op_id, vc.request_digest, vc.request_json],
            )
            .map_err(map_sql_err)?;
            load_receipt_bundle_conn(tx, &vc.raw.op_id)?
                .ok_or_else(|| PfsError::new(ErrorCode::InternalError, "missing receipt after insert", "Retry."))
        }
        CommandMode::LocalOnly => {
            let accept_payload = json!({"status": "accepted_local", "op_id": vc.raw.op_id});
            if let Some(existing) = ensure_operation_and_acceptance_in_tx(
                tx,
                vc,
                OperationState::AcceptedLocal,
                &accept_payload,
            )? {
                return Ok(existing);
            }
            match apply_normalized_command_in_tx(tx, vc, None)? {
                ApplyOutcome::Applied { result } => {
                    record_terminal_receipt_in_tx(
                        tx,
                        vc,
                        OperationState::CommittedLocal,
                        DecisionSource::Local,
                        None,
                        None,
                        &result,
                    )?;
                }
                ApplyOutcome::Conflict {
                    code,
                    message,
                    details,
                } => {
                    let res = json!({"code": code, "message": message, "details": details});
                    record_terminal_receipt_in_tx(
                        tx,
                        vc,
                        OperationState::Conflict,
                        DecisionSource::Local,
                        None,
                        None,
                        &res,
                    )?;
                }
                ApplyOutcome::Rejected {
                    code,
                    message,
                    details,
                } => {
                    let res = json!({"code": code, "message": message, "details": details});
                    record_terminal_receipt_in_tx(
                        tx,
                        vc,
                        OperationState::Rejected,
                        DecisionSource::Local,
                        None,
                        None,
                        &res,
                    )?;
                }
            }
            load_receipt_bundle_conn(tx, &vc.raw.op_id)?
                .ok_or_else(|| PfsError::new(ErrorCode::InternalError, "missing receipt after commit", "Retry."))
        }
    }
}

/// Convenience direct submit (validates schema, checks `op_id` idempotency, applies locally
/// or records `pending_publish` atomically in a single transaction).
/// In `LocalOnly` mode, validation conflicts (e.g. stale rev or name collision) record a
/// `conflict` terminal receipt instead of mutating domain rows.
pub fn submit_command(
    db: &mut CatalogDb,
    cmd: &OperationCommand,
    mode: CommandMode,
) -> PfsResult<ReceiptBundle> {
    let vc = validate_and_normalize(cmd)?;
    let tx = Transaction::new_unchecked(db.conn_mut(), TransactionBehavior::Immediate)
        .map_err(map_sql_err)?;
    let bundle = execute_in_tx(&tx, &vc, mode)?;
    tx.commit().map_err(map_sql_err)?;
    Ok(bundle)
}

/// Transition an unfinalized local operation into `needs_review` (e.g. transport `unknown`).
/// Never overwrites a terminal receipt or closes a `pending_publish` operation as succeeded.
pub fn mark_operation_needs_review(
    db: &mut CatalogDb,
    op_id: &str,
    reason: &str,
) -> PfsResult<()> {
    let tx = Transaction::new_unchecked(db.conn_mut(), TransactionBehavior::Immediate)
        .map_err(map_sql_err)?;
    let updated = tx
        .execute(
            "UPDATE operations SET state = 'needs_review'
             WHERE op_id = ?1 AND state IN ('accepted_local', 'pending_publish')",
            params![op_id],
        )
        .map_err(map_sql_err)?;
    if updated == 0 {
        return Err(PfsError::rev_conflict(format!(
            "operation '{}' cannot enter needs_review (missing or already terminal)",
            op_id
        )));
    }
    let result_json = canonical_json(&json!({"status": "needs_review", "reason": reason}));
    tx.execute(
        "UPDATE operation_receipts SET status = 'needs_review', result_json = ?2
         WHERE op_id = ?1 AND receipt_kind = 'local_acceptance'",
        params![op_id, result_json],
    )
    .map_err(map_sql_err)?;
    tx.commit().map_err(map_sql_err)?;
    Ok(())
}

/// List operations awaiting authoritative publisher terminal decision.
pub fn list_pending_operations(db: &CatalogDb, space_id: &str) -> PfsResult<Vec<OperationCommand>> {
    let mut stmt = db
        .conn()
        .prepare_cached(
            "SELECT request_json FROM operations
             WHERE space_id = ?1 AND state IN ('pending_publish', 'accepted_local')
             ORDER BY rowid ASC",
        )
        .map_err(map_sql_err)?;
    let rows = stmt
        .query_map(params![space_id], |r| r.get::<_, String>(0))
        .map_err(map_sql_err)?;
    let mut out = Vec::new();
    for r in rows {
        let raw = r.map_err(map_sql_err)?;
        let cmd: OperationCommand = serde_json::from_str(&raw)
            .map_err(|e| PfsError::integrity(format!("corrupt operation request_json: {}", e)))?;
        out.push(cmd);
    }
    Ok(out)
}
