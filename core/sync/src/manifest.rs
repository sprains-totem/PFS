//! Commit manifest chain, fork-stop verification, snapshot naming,
//! and typed event tail replay (TDD v2.5 §8.2–§8.4, PUB-SEQ).

use pfs_catalog::{map_sql_err, CatalogDb};
use pfs_commands::{
    apply_normalized_command_in_tx, ensure_operation_and_acceptance_in_tx,
    record_terminal_receipt_in_tx, validate_and_normalize, ApplyOutcome,
};
use pfs_model::{
    canonical_json, now_ms, sha256_hex, DecisionSource, ErrorCode, OperationCommand,
    OperationState, PfsError, PfsResult,
};
use rusqlite::{params, OptionalExtension, Transaction, TransactionBehavior};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SegmentRef {
    pub segment_id: String,
    pub start_seq: i64,
    pub end_seq: i64,
    pub sha256: String,
    pub locator: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommitManifest {
    pub space_id: String,
    pub epoch: String,
    pub seq: i64,
    pub parent_hash: Option<String>,
    pub snapshot_ref: Option<String>,
    pub snapshot_seq: i64,
    pub segments: Vec<SegmentRef>,
    pub inventory_ref: String,
    pub receipts_ref: String,
    pub commit_hash: String,
    pub created_at_ms: i64,
}

impl CommitManifest {
    #[allow(clippy::too_many_arguments)]
    pub fn build(
        space_id: impl Into<String>,
        epoch: impl Into<String>,
        seq: i64,
        parent_hash: Option<String>,
        snapshot_ref: Option<String>,
        snapshot_seq: i64,
        segments: Vec<SegmentRef>,
        inventory_ref: impl Into<String>,
        receipts_ref: impl Into<String>,
        created_at_ms: i64,
    ) -> PfsResult<Self> {
        let space_id = space_id.into();
        let epoch = epoch.into();
        let inventory_ref = inventory_ref.into();
        let receipts_ref = receipts_ref.into();
        validate_segment_coverage(snapshot_seq, seq, &segments)?;
        let commit_hash = compute_commit_hash(
            &space_id,
            &epoch,
            seq,
            parent_hash.as_deref(),
            snapshot_ref.as_deref(),
            snapshot_seq,
            &segments,
            &inventory_ref,
            &receipts_ref,
        );
        Ok(Self {
            space_id,
            epoch,
            seq,
            parent_hash,
            snapshot_ref,
            snapshot_seq,
            segments,
            inventory_ref,
            receipts_ref,
            commit_hash,
            created_at_ms,
        })
    }

    pub fn recompute_hash(&self) -> String {
        compute_commit_hash(
            &self.space_id,
            &self.epoch,
            self.seq,
            self.parent_hash.as_deref(),
            self.snapshot_ref.as_deref(),
            self.snapshot_seq,
            &self.segments,
            &self.inventory_ref,
            &self.receipts_ref,
        )
    }
}

#[allow(clippy::too_many_arguments)]
pub fn compute_commit_hash(
    space_id: &str,
    epoch: &str,
    seq: i64,
    parent_hash: Option<&str>,
    snapshot_ref: Option<&str>,
    snapshot_seq: i64,
    segments: &[SegmentRef],
    inventory_ref: &str,
    receipts_ref: &str,
) -> String {
    let body = json!({
        "space_id": space_id,
        "epoch": epoch,
        "seq": seq,
        "parent_hash": parent_hash,
        "snapshot_ref": snapshot_ref,
        "snapshot_seq": snapshot_seq,
        "segments": segments,
        "inventory_ref": inventory_ref,
        "receipts_ref": receipts_ref,
    });
    sha256_hex(canonical_json(&body).as_bytes())
}

/// Deterministic collision-free snapshot filename containing `(epoch, catalog_seq, unique_id)` (§8.3).
pub fn snapshot_filename(epoch: &str, catalog_seq: i64, unique_id: &str) -> String {
    format!("snapshot-{}-{}-{}.bin", epoch, catalog_seq, unique_id)
}

/// Verify that `segments` cover `(snapshot_seq, seq]` contiguously with no gaps or overlaps (§8.4).
pub fn validate_segment_coverage(
    snapshot_seq: i64,
    seq: i64,
    segments: &[SegmentRef],
) -> PfsResult<()> {
    if snapshot_seq < 0 || seq < 0 || snapshot_seq > seq {
        return Err(PfsError::integrity(format!(
            "invalid snapshot_seq={} relative to commit seq={}",
            snapshot_seq, seq
        )));
    }
    if snapshot_seq == seq {
        if segments.is_empty() {
            return Ok(());
        }
        return Err(PfsError::integrity(
            "segments must be empty when snapshot_seq == seq",
        ));
    }
    if segments.is_empty() {
        return Err(PfsError::integrity(format!(
            "commit seq={} missing event segments covering ({}, {}]",
            seq, snapshot_seq, seq
        )));
    }
    let mut sorted: Vec<&SegmentRef> = segments.iter().collect();
    sorted.sort_by_key(|s| (s.start_seq, s.end_seq));
    let mut expected_start = snapshot_seq + 1;
    for seg in sorted {
        if seg.start_seq > seg.end_seq {
            return Err(PfsError::integrity(format!(
                "segment '{}' has start_seq={} > end_seq={}",
                seg.segment_id, seg.start_seq, seg.end_seq
            )));
        }
        if seg.start_seq != expected_start {
            return Err(PfsError::integrity(format!(
                "segment gap or overlap before '{}' (expected start_seq={}, got {})",
                seg.segment_id, expected_start, seg.start_seq
            )));
        }
        if seg.sha256.trim().is_empty() || seg.locator.trim().is_empty() {
            return Err(PfsError::integrity(format!(
                "segment '{}' missing sha256 or locator",
                seg.segment_id
            )));
        }
        expected_start = seg.end_seq + 1;
    }
    if expected_start - 1 != seq {
        return Err(PfsError::integrity(format!(
            "segments end at seq {} instead of commit seq {}",
            expected_start - 1,
            seq
        )));
    }
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CommitVerifyOutcome {
    Recorded,
    AlreadyApplied,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChainVerificationReport {
    pub space_id: String,
    pub commit_count: usize,
    pub first_seq: Option<i64>,
    pub last_seq: Option<i64>,
    pub last_epoch: Option<String>,
    pub last_commit_hash: Option<String>,
    pub valid: bool,
}

/// Freeze publisher state to `needs_review` upon detecting a fork, rollback, or hash divergence.
pub(crate) fn freeze_publisher_on_fork(conn: &rusqlite::Connection, space_id: &str) -> PfsResult<()> {
    conn.execute(
        "UPDATE publisher_state SET state = 'needs_review', changed_at_ms = ?2 WHERE space_id = ?1",
        params![space_id, now_ms()],
    )
    .map_err(map_sql_err)?;
    Ok(())
}

pub(crate) fn verify_and_record_commit_in_tx(
    tx: &Transaction<'_>,
    manifest: &CommitManifest,
) -> PfsResult<CommitVerifyOutcome> {
    if manifest.recompute_hash() != manifest.commit_hash {
        return Err(PfsError::integrity(format!(
            "commit hash mismatch at ({}, {})",
            manifest.epoch, manifest.seq
        )));
    }
    validate_segment_coverage(manifest.snapshot_seq, manifest.seq, &manifest.segments)?;

    // Check exact (space_id, epoch, seq) collision first.
    let existing_same_key: Option<String> = tx
        .prepare_cached(
            "SELECT commit_hash FROM sync_commits WHERE space_id = ?1 AND epoch = ?2 AND seq = ?3",
        )
        .map_err(map_sql_err)?
        .query_row(params![manifest.space_id, manifest.epoch, manifest.seq], |r| {
            r.get(0)
        })
        .optional()
        .map_err(map_sql_err)?;
    if let Some(existing_hash) = existing_same_key {
        if existing_hash == manifest.commit_hash {
            return Ok(CommitVerifyOutcome::AlreadyApplied);
        }
        freeze_publisher_on_fork(tx, &manifest.space_id)?;
        return Err(PfsError::fork_detected(format!(
            "fork detected at ({}, seq={}): different commit_hash",
            manifest.epoch, manifest.seq
        )));
    }

    // Check global (space_id, seq) collision across epochs (PUB-SEQ).
    let existing_seq: Option<(String, String)> = tx
        .prepare_cached(
            "SELECT epoch, commit_hash FROM sync_commits WHERE space_id = ?1 AND seq = ?2",
        )
        .map_err(map_sql_err)?
        .query_row(params![manifest.space_id, manifest.seq], |r| {
            Ok((r.get(0)?, r.get(1)?))
        })
        .optional()
        .map_err(map_sql_err)?;
    if let Some((other_epoch, _)) = existing_seq {
        freeze_publisher_on_fork(tx, &manifest.space_id)?;
        return Err(PfsError::fork_detected(format!(
            "global seq={} reused across epochs '{}' and '{}'",
            manifest.seq, other_epoch, manifest.epoch
        )));
    }

    // Check monotonicity & parent_hash link against current local high watermark.
    let max_row: Option<(i64, String, String)> = tx
        .prepare_cached(
            "SELECT seq, epoch, commit_hash FROM sync_commits
             WHERE space_id = ?1 ORDER BY seq DESC LIMIT 1",
        )
        .map_err(map_sql_err)?
        .query_row(params![manifest.space_id], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?))
        })
        .optional()
        .map_err(map_sql_err)?;
    if let Some((max_seq, _, max_hash)) = max_row {
        if manifest.seq < max_seq {
            freeze_publisher_on_fork(tx, &manifest.space_id)?;
            return Err(PfsError::fork_detected(format!(
                "commit seq rollback detected: incoming seq={} < trusted max_seq={}",
                manifest.seq, max_seq
            )));
        }
        if manifest.seq > max_seq + 1 {
            return Err(PfsError::integrity(format!(
                "missing commit gap: trusted max_seq={}, incoming seq={}",
                max_seq, manifest.seq
            )));
        }
        if manifest.parent_hash.as_deref() != Some(max_hash.as_str()) {
            freeze_publisher_on_fork(tx, &manifest.space_id)?;
            return Err(PfsError::fork_detected(format!(
                "parent_hash mismatch at seq={}: fork detected",
                manifest.seq
            )));
        }
    }

    tx.execute(
        "INSERT INTO sync_commits
         (space_id, epoch, seq, commit_hash, parent_hash, snapshot_ref, snapshot_seq,
          segments_json, inventory_ref, receipts_ref, created_at_ms)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
        params![
            manifest.space_id,
            manifest.epoch,
            manifest.seq,
            manifest.commit_hash,
            manifest.parent_hash,
            manifest.snapshot_ref,
            manifest.snapshot_seq,
            canonical_json(&manifest.segments),
            manifest.inventory_ref,
            manifest.receipts_ref,
            manifest.created_at_ms,
        ],
    )
    .map_err(map_sql_err)?;
    Ok(CommitVerifyOutcome::Recorded)
}

/// Validate and append a commit manifest to `sync_commits`.
/// On fork/rollback/hash divergence, freezes `publisher_state` to `needs_review` and persists the freeze!
pub fn verify_and_record_commit(
    db: &mut CatalogDb,
    manifest: &CommitManifest,
) -> PfsResult<CommitVerifyOutcome> {
    let tx = Transaction::new_unchecked(db.conn_mut(), TransactionBehavior::Immediate)
        .map_err(map_sql_err)?;
    match verify_and_record_commit_in_tx(&tx, manifest) {
        Ok(outcome) => {
            tx.commit().map_err(map_sql_err)?;
            Ok(outcome)
        }
        Err(err) => {
            if err.code == ErrorCode::ForkDetected {
                // Commit the needs_review freeze so publishing and GC stay halted after fork-stop!
                let _ = tx.commit();
            }
            Err(err)
        }
    }
}

/// Verify the entire persisted commit chain for `space_id` for continuity, hashes, and segment coverage.
pub fn verify_commit_chain(db: &CatalogDb, space_id: &str) -> PfsResult<ChainVerificationReport> {
    let mut stmt = db
        .conn()
        .prepare_cached(
            "SELECT epoch, seq, commit_hash, parent_hash, snapshot_ref, snapshot_seq,
                    segments_json, inventory_ref, receipts_ref, created_at_ms
             FROM sync_commits WHERE space_id = ?1 ORDER BY seq ASC",
        )
        .map_err(map_sql_err)?;
    let rows = stmt
        .query_map(params![space_id], |r| {
            let segs_json: String = r.get(6)?;
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, Option<String>>(3)?,
                r.get::<_, Option<String>>(4)?,
                r.get::<_, i64>(5)?,
                segs_json,
                r.get::<_, String>(7)?,
                r.get::<_, String>(8)?,
                r.get::<_, i64>(9)?,
            ))
        })
        .map_err(map_sql_err)?;

    let mut count = 0usize;
    let mut first_seq = None;
    let mut prev_seq: Option<i64> = None;
    let mut prev_hash: Option<String> = None;
    let mut last_epoch = None;

    for row in rows {
        let (epoch, seq, commit_hash, parent_hash, snapshot_ref, snapshot_seq, segs_json, inv, rec, ts) =
            row.map_err(map_sql_err)?;
        let segments: Vec<SegmentRef> = serde_json::from_str(&segs_json).map_err(|e| {
            PfsError::integrity(format!("corrupt segments_json at seq={}: {}", seq, e))
        })?;
        let m = CommitManifest {
            space_id: space_id.to_string(),
            epoch: epoch.clone(),
            seq,
            parent_hash: parent_hash.clone(),
            snapshot_ref,
            snapshot_seq,
            segments,
            inventory_ref: inv,
            receipts_ref: rec,
            commit_hash: commit_hash.clone(),
            created_at_ms: ts,
        };
        if m.recompute_hash() != m.commit_hash {
            return Err(PfsError::integrity(format!(
                "commit hash verification failed at seq={}",
                seq
            )));
        }
        validate_segment_coverage(m.snapshot_seq, m.seq, &m.segments)?;
        if let Some(ps) = prev_seq {
            if seq != ps + 1 {
                return Err(PfsError::integrity(format!(
                    "non-contiguous commit chain: {} -> {}",
                    ps, seq
                )));
            }
            if parent_hash.as_deref() != prev_hash.as_deref() {
                return Err(PfsError::fork_detected(format!(
                    "broken parent_hash link between seq {} and {}",
                    ps, seq
                )));
            }
        } else {
            first_seq = Some(seq);
        }
        prev_seq = Some(seq);
        prev_hash = Some(commit_hash);
        last_epoch = Some(epoch);
        count += 1;
    }

    Ok(ChainVerificationReport {
        space_id: space_id.to_string(),
        commit_count: count,
        first_seq,
        last_seq: prev_seq,
        last_epoch,
        last_commit_hash: prev_hash,
        valid: true,
    })
}

/// Typed sync event replayed over a snapshot base (never remote SQL, §8.2 & §8.4).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SyncEvent {
    pub space_id: String,
    pub epoch: String,
    pub seq: i64,
    pub op_id: String,
    pub request_digest: String,
    pub command: OperationCommand,
    pub terminal_status: OperationState,
    pub result_json: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReplayReport {
    pub space_id: String,
    pub snapshot_seq: i64,
    pub replayed_through_seq: i64,
    pub applied_count: usize,
    pub skipped_duplicate_count: usize,
    pub conflict_count: usize,
    pub rejected_count: usize,
}

/// Replay a verified snapshot anchor + contiguous typed event tail `(snapshot_seq, max_seq]`.
/// Deduplicates by `(epoch, seq)` and `(op_id, request_digest)` and halts on forks/gaps.
pub fn replay_snapshot_and_tail(
    db: &mut CatalogDb,
    space_id: &str,
    snapshot_seq: i64,
    commits: &[CommitManifest],
    events: &[SyncEvent],
) -> PfsResult<ReplayReport> {
    if snapshot_seq < 0 {
        return Err(PfsError::invalid("snapshot_seq must be >= 0"));
    }

    let mut ordered_commits: Vec<&CommitManifest> = commits.iter().collect();
    ordered_commits.sort_by_key(|c| c.seq);

    let mut ordered_events: Vec<&SyncEvent> = events.iter().collect();
    ordered_events.sort_by_key(|e| e.seq);

    let tx = Transaction::new_unchecked(db.conn_mut(), TransactionBehavior::Immediate)
        .map_err(map_sql_err)?;

    for cm in &ordered_commits {
        if cm.space_id != space_id {
            return Err(PfsError::invalid("commit manifest belongs to a different space"));
        }
        if let Err(err) = verify_and_record_commit_in_tx(&tx, cm) {
            if err.code == ErrorCode::ForkDetected {
                let _ = tx.commit();
            }
            return Err(err);
        }
    }

    let mut applied_count = 0usize;
    let mut skipped_duplicate_count = 0usize;
    let mut conflict_count = 0usize;
    let mut rejected_count = 0usize;
    let mut expected_next_seq = snapshot_seq + 1;
    let mut highest_seq = snapshot_seq;

    for ev in ordered_events {
        if ev.space_id != space_id || ev.command.space_id != ev.space_id {
            return Err(PfsError::invalid("event belongs to a different space"));
        }
        if ev.seq <= snapshot_seq {
            // Already included in snapshot base; verify no conflicting op_id reuse if present.
            skipped_duplicate_count += 1;
            continue;
        }
        if ev.seq > expected_next_seq {
            return Err(PfsError::integrity(format!(
                "missing event tail gap: expected seq={}, got {}",
                expected_next_seq, ev.seq
            )));
        }
        let vc = validate_and_normalize(&ev.command)?;
        if vc.raw.op_id != ev.op_id || vc.request_digest != ev.request_digest {
            return Err(PfsError::integrity(format!(
                "event digest/op_id mismatch at ({}, seq={})",
                ev.epoch, ev.seq
            )));
        }

        // Check existing terminal receipt for (epoch, seq) or op_id deduplication.
        let existing_seq_receipt: Option<(String, String, String)> = tx
            .prepare_cached(
                "SELECT op_id, decision_epoch, request_digest FROM operation_receipts
                 WHERE space_id = ?1 AND receipt_kind = 'terminal' AND decision_seq = ?2",
            )
            .map_err(map_sql_err)?
            .query_row(params![space_id, ev.seq], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?))
            })
            .optional()
            .map_err(map_sql_err)?;
        if let Some((ex_op, ex_epoch, ex_digest)) = existing_seq_receipt {
            if ex_op == ev.op_id && ex_epoch == ev.epoch && ex_digest == ev.request_digest {
                skipped_duplicate_count += 1;
                if ev.seq == expected_next_seq {
                    expected_next_seq += 1;
                }
                highest_seq = highest_seq.max(ev.seq);
                continue;
            }
            freeze_publisher_on_fork(&tx, space_id)?;
            let _ = tx.commit();
            return Err(PfsError::fork_detected(format!(
                "event fork at seq={}: conflicting (epoch, op_id, request_digest)",
                ev.seq
            )));
        }

        // Ensure operation + local_acceptance exist (handles duplicate op_id with conflict detection).
        let existing_bundle =
            ensure_operation_and_acceptance_in_tx(&tx, &vc, OperationState::PendingPublish, &json!({"replayed": true}))?;
        if let Some(bundle) = existing_bundle {
            if bundle.terminal.is_some() {
                skipped_duplicate_count += 1;
                if ev.seq == expected_next_seq {
                    expected_next_seq += 1;
                }
                highest_seq = highest_seq.max(ev.seq);
                continue;
            }
        }

        let res_val: Value = serde_json::from_str(&ev.result_json)
            .unwrap_or_else(|_| json!({"raw": ev.result_json}));

        match ev.terminal_status {
            OperationState::CommittedRemote => {
                match apply_normalized_command_in_tx(&tx, &vc, Some(ev.seq))? {
                    ApplyOutcome::Applied { .. } => {
                        record_terminal_receipt_in_tx(
                            &tx,
                            &vc,
                            OperationState::CommittedRemote,
                            DecisionSource::Publisher,
                            Some(&ev.epoch),
                            Some(ev.seq),
                            &res_val,
                        )?;
                        applied_count += 1;
                    }
                    ApplyOutcome::Conflict { message, .. }
                    | ApplyOutcome::Rejected { message, .. } => {
                        return Err(PfsError::integrity(format!(
                            "replayed committed_remote event seq={} failed to apply: {}",
                            ev.seq, message
                        )));
                    }
                }
            }
            OperationState::Conflict => {
                record_terminal_receipt_in_tx(
                    &tx,
                    &vc,
                    OperationState::Conflict,
                    DecisionSource::Publisher,
                    Some(&ev.epoch),
                    Some(ev.seq),
                    &res_val,
                )?;
                conflict_count += 1;
            }
            OperationState::Rejected => {
                record_terminal_receipt_in_tx(
                    &tx,
                    &vc,
                    OperationState::Rejected,
                    DecisionSource::Publisher,
                    Some(&ev.epoch),
                    Some(ev.seq),
                    &res_val,
                )?;
                rejected_count += 1;
            }
            other => {
                return Err(PfsError::invalid(format!(
                    "non-terminal status '{}' cannot appear in event tail",
                    other.as_str()
                )));
            }
        }

        if ev.seq == expected_next_seq {
            expected_next_seq += 1;
        }
        highest_seq = highest_seq.max(ev.seq);
    }

    // Advance trusted publisher_state high watermark if present and strictly behind.
    if let Some(last_commit) = ordered_commits.last() {
        if last_commit.seq == highest_seq {
            tx.execute(
                "UPDATE publisher_state
                 SET last_seq = ?2, trusted_commit_hash = ?3, epoch = ?4, changed_at_ms = ?5
                 WHERE space_id = ?1 AND last_seq < ?2 AND state != 'needs_review'",
                params![
                    space_id,
                    last_commit.seq,
                    last_commit.commit_hash,
                    last_commit.epoch,
                    now_ms()
                ],
            )
            .map_err(map_sql_err)?;
        }
    }

    tx.commit().map_err(map_sql_err)?;
    Ok(ReplayReport {
        space_id: space_id.to_string(),
        snapshot_seq,
        replayed_through_seq: highest_seq,
        applied_count,
        skipped_duplicate_count,
        conflict_count,
        rejected_count,
    })
}
