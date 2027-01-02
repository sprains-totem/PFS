//! Single-publisher `(epoch, seq)` sequencer with global non-resetting `seq`,
//! conditional CAS on `publisher_state`, and manual epoch handoff (`PUB-SEQ`, `W01`, §8.3).

use crate::manifest::{verify_and_record_commit_in_tx, CommitManifest, SegmentRef, SyncEvent};
use pfs_catalog::{map_sql_err, CatalogDb};
use pfs_commands::{
    apply_normalized_command_in_tx, ensure_operation_and_acceptance_in_tx,
    load_receipt_bundle_conn, record_terminal_receipt_in_tx, validate_and_normalize, ApplyOutcome,
    ReceiptBundle,
};
use pfs_model::{
    canonical_json, new_uuid, now_ms, sha256_hex, DecisionSource, ErrorCode, OperationCommand,
    OperationState, PfsError, PfsResult,
};
use rusqlite::{params, OptionalExtension, Transaction, TransactionBehavior};
use serde::{Deserialize, Serialize};
use serde_json::json;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PublisherMode {
    Active,
    ReadOnly,
    NeedsReview,
}

impl PublisherMode {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::ReadOnly => "read_only",
            Self::NeedsReview => "needs_review",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "active" => Some(Self::Active),
            "read_only" => Some(Self::ReadOnly),
            "needs_review" => Some(Self::NeedsReview),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PublisherState {
    pub space_id: String,
    pub epoch: String,
    pub publisher_device_id: String,
    pub publisher_host_id: String,
    pub last_seq: i64,
    pub trusted_commit_hash: String,
    pub state: PublisherMode,
    pub changed_at_ms: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CommitArtifacts {
    pub snapshot_ref: Option<String>,
    pub snapshot_seq: i64,
    #[serde(default)]
    pub prior_segments: Vec<SegmentRef>,
    pub inventory_ref: String,
    pub receipts_ref: String,
    pub segment_locator_prefix: String,
}

impl CommitArtifacts {
    pub fn default_for_seq(space_id: &str, snapshot_seq: i64) -> Self {
        Self {
            snapshot_ref: None,
            snapshot_seq,
            prior_segments: Vec::new(),
            inventory_ref: format!("vault/metadata/inventory/{}.bin", space_id),
            receipts_ref: format!("vault/metadata/receipts/{}.bin", space_id),
            segment_locator_prefix: format!("vault/metadata/events/{}", space_id),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PublishResult {
    pub epoch: String,
    pub seq: i64,
    pub receipt: ReceiptBundle,
    pub commit: Option<CommitManifest>,
    pub event: Option<SyncEvent>,
    pub deduplicated: bool,
}

pub fn get_publisher_state(db: &CatalogDb, space_id: &str) -> PfsResult<Option<PublisherState>> {
    get_publisher_state_conn(db.conn(), space_id)
}

pub(crate) fn get_publisher_state_conn(
    conn: &rusqlite::Connection,
    space_id: &str,
) -> PfsResult<Option<PublisherState>> {
    conn.prepare_cached(
        "SELECT space_id, epoch, publisher_device_id, publisher_host_id,
                last_seq, trusted_commit_hash, state, changed_at_ms
         FROM publisher_state WHERE space_id = ?1",
    )
    .map_err(map_sql_err)?
    .query_row(params![space_id], |r| {
        let state_str: String = r.get(6)?;
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, String>(2)?,
            r.get::<_, String>(3)?,
            r.get::<_, i64>(4)?,
            r.get::<_, String>(5)?,
            state_str,
            r.get::<_, i64>(7)?,
        ))
    })
    .optional()
    .map_err(map_sql_err)?
    .map(
        |(sid, epoch, dev, host, last_seq, hash, state_s, changed_at_ms)| {
            let state = PublisherMode::parse(&state_s).ok_or_else(|| {
                PfsError::integrity(format!("invalid publisher_state.state '{}'", state_s))
            })?;
            Ok(PublisherState {
                space_id: sid,
                epoch,
                publisher_device_id: dev,
                publisher_host_id: host,
                last_seq,
                trusted_commit_hash: hash,
                state,
                changed_at_ms,
            })
        },
    )
    .transpose()
}

/// Initialize the single authoritative publisher for `space_id`.
pub fn init_publisher(
    db: &CatalogDb,
    space_id: &str,
    device_id: &str,
    host_id: &str,
    epoch: impl Into<String>,
    initial_seq: i64,
    genesis_commit_hash: impl Into<String>,
) -> PfsResult<PublisherState> {
    let epoch = epoch.into();
    let genesis_commit_hash = genesis_commit_hash.into();
    if epoch.trim().is_empty() {
        return Err(PfsError::invalid("publisher epoch must not be empty"));
    }
    if initial_seq < 0 {
        return Err(PfsError::invalid("initial_seq must be >= 0"));
    }
    let now = now_ms();
    db.conn()
        .execute(
            "INSERT INTO publisher_state
             (space_id, epoch, publisher_device_id, publisher_host_id, last_seq, trusted_commit_hash, state, changed_at_ms)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'active', ?7)",
            params![space_id, epoch, device_id, host_id, initial_seq, genesis_commit_hash, now],
        )
        .map_err(map_sql_err)?;
    Ok(PublisherState {
        space_id: space_id.to_string(),
        epoch,
        publisher_device_id: device_id.to_string(),
        publisher_host_id: host_id.to_string(),
        last_seq: initial_seq,
        trusted_commit_hash: genesis_commit_hash,
        state: PublisherMode::Active,
        changed_at_ms: now,
    })
}

/// Explicitly transition publisher mode (e.g. `ReadOnly` before handoff or `NeedsReview` on alert).
pub fn set_publisher_mode(
    db: &CatalogDb,
    space_id: &str,
    expected_epoch: &str,
    mode: PublisherMode,
) -> PfsResult<()> {
    let updated = db
        .conn()
        .execute(
            "UPDATE publisher_state SET state = ?1, changed_at_ms = ?2
             WHERE space_id = ?3 AND epoch = ?4",
            params![mode.as_str(), now_ms(), space_id, expected_epoch],
        )
        .map_err(map_sql_err)?;
    if updated != 1 {
        return Err(PfsError::rev_conflict(
            "publisher_state epoch mismatch while updating mode",
        ));
    }
    Ok(())
}

/// Manual epoch handoff (§8.3, `PUB-SEQ`, `W01`).
///
/// Generates a brand new non-reusable `epoch`, NEVER resets `last_seq`, and keeps the space
/// `read_only` if the old writer is not confirmed stopped.
#[allow(clippy::too_many_arguments)]
pub fn handoff_epoch(
    db: &mut CatalogDb,
    space_id: &str,
    old_epoch: &str,
    verified_last_seq: i64,
    verified_commit_hash: &str,
    new_device_id: &str,
    new_host_id: &str,
    old_writer_stopped: bool,
) -> PfsResult<PublisherState> {
    let tx = Transaction::new_unchecked(db.conn_mut(), TransactionBehavior::Immediate)
        .map_err(map_sql_err)?;
    let Some(cur) = get_publisher_state_conn(&tx, space_id)? else {
        return Err(PfsError::not_found(format!(
            "publisher_state not initialized for space '{}'",
            space_id
        )));
    };
    if cur.state == PublisherMode::NeedsReview {
        return Err(PfsError::fork_detected(
            "cannot hand off epoch while publisher_state is needs_review; complete manual fork audit first",
        ));
    }
    if !old_writer_stopped {
        tx.execute(
            "UPDATE publisher_state SET state = 'read_only', changed_at_ms = ?2
             WHERE space_id = ?1 AND epoch = ?3",
            params![space_id, now_ms(), cur.epoch],
        )
        .map_err(map_sql_err)?;
        let _ = tx.commit();
        return Err(PfsError::new(
            ErrorCode::ReadOnlyView,
            "cannot hand off epoch while old publisher may still be running; space set to read_only",
            "Stop the old publisher host, verify its last trusted commit, and retry handoff.",
        ));
    }
    if cur.epoch != old_epoch {
        return Err(PfsError::rev_conflict(format!(
            "epoch handoff mismatch: expected '{}', current '{}'",
            old_epoch, cur.epoch
        )));
    }
    if cur.last_seq != verified_last_seq || cur.trusted_commit_hash != verified_commit_hash {
        tx.execute(
            "UPDATE publisher_state SET state = 'read_only', changed_at_ms = ?2
             WHERE space_id = ?1 AND epoch = ?3",
            params![space_id, now_ms(), cur.epoch],
        )
        .map_err(map_sql_err)?;
        let _ = tx.commit();
        return Err(PfsError::new(
            ErrorCode::ReadOnlyView,
            "verified high watermark or commit hash does not match current publisher_state; space set to read_only",
            "Audit trusted commit chain before manually retrying epoch handoff.",
        ));
    }

    let max_commit_seq: i64 = tx
        .query_row(
            "SELECT COALESCE(MAX(seq), 0) FROM sync_commits WHERE space_id = ?1",
            params![space_id],
            |r| r.get(0),
        )
        .map_err(map_sql_err)?;
    if max_commit_seq > verified_last_seq {
        return Err(PfsError::fork_detected(format!(
            "local sync_commits has seq={} beyond verified_last_seq={}",
            max_commit_seq, verified_last_seq
        )));
    }

    let mut new_epoch = format!("ep-{}", new_uuid());
    while new_epoch == old_epoch {
        new_epoch = format!("ep-{}", new_uuid());
    }
    let prior_use: i64 = tx
        .query_row(
            "SELECT count(*) FROM sync_commits WHERE space_id = ?1 AND epoch = ?2",
            params![space_id, new_epoch],
            |r| r.get(0),
        )
        .map_err(map_sql_err)?;
    if prior_use > 0 {
        return Err(PfsError::integrity("generated epoch collided with historical commit epoch"));
    }

    let now = now_ms();
    let updated = tx
        .execute(
            "UPDATE publisher_state
             SET epoch = ?1, publisher_device_id = ?2, publisher_host_id = ?3,
                 last_seq = ?4, trusted_commit_hash = ?5, state = 'active', changed_at_ms = ?6
             WHERE space_id = ?7 AND epoch = ?8 AND last_seq = ?4 AND trusted_commit_hash = ?5",
            params![
                new_epoch,
                new_device_id,
                new_host_id,
                verified_last_seq,
                verified_commit_hash,
                now,
                space_id,
                old_epoch,
            ],
        )
        .map_err(map_sql_err)?;
    if updated != 1 {
        return Err(PfsError::rev_conflict(
            "conditional CAS failed during epoch handoff; transaction rolled back",
        ));
    }
    tx.commit().map_err(map_sql_err)?;
    Ok(PublisherState {
        space_id: space_id.to_string(),
        epoch: new_epoch,
        publisher_device_id: new_device_id.to_string(),
        publisher_host_id: new_host_id.to_string(),
        last_seq: verified_last_seq,
        trusted_commit_hash: verified_commit_hash.to_string(),
        state: PublisherMode::Active,
        changed_at_ms: now,
    })
}

/// Publish a single command using strict conditional CAS on `(expected_epoch, expected_seq)`.
/// Atomically executes the domain change, records authoritative terminal receipt,
/// inserts the `sync_commits` manifest, and updates `publisher_state.last_seq`.
pub fn publish_command(
    db: &mut CatalogDb,
    expected_epoch: &str,
    expected_seq: i64,
    cmd: &OperationCommand,
    artifacts: Option<&CommitArtifacts>,
) -> PfsResult<PublishResult> {
    let vc = validate_and_normalize(cmd)?;
    let tx = Transaction::new_unchecked(db.conn_mut(), TransactionBehavior::Immediate)
        .map_err(map_sql_err)?;
    let res = publish_in_tx(&tx, expected_epoch, expected_seq, &vc, artifacts)?;
    tx.commit().map_err(map_sql_err)?;
    Ok(res)
}

/// Publish a command by reading the active `publisher_state` inside the `IMMEDIATE` transaction
/// and still performing strict conditional CAS on `(epoch, last_seq, state='active')`.
pub fn publish_next_command(
    db: &mut CatalogDb,
    cmd: &OperationCommand,
    artifacts: Option<&CommitArtifacts>,
) -> PfsResult<PublishResult> {
    let vc = validate_and_normalize(cmd)?;
    let tx = Transaction::new_unchecked(db.conn_mut(), TransactionBehavior::Immediate)
        .map_err(map_sql_err)?;
    let Some(cur) = get_publisher_state_conn(&tx, &cmd.space_id)? else {
        return Err(PfsError::not_found(format!(
            "publisher_state not initialized for space '{}'",
            cmd.space_id
        )));
    };
    if cur.state != PublisherMode::Active {
        return Err(match cur.state {
            PublisherMode::NeedsReview => PfsError::fork_detected(
                "publisher_state is needs_review; publishing is frozen",
            ),
            PublisherMode::ReadOnly => PfsError::new(
                ErrorCode::ReadOnlyView,
                "publisher_state is read_only; publishing is paused",
                "Complete manual epoch handoff before publishing.",
            ),
            PublisherMode::Active => unreachable!(),
        });
    }
    let res = publish_in_tx(&tx, &cur.epoch, cur.last_seq, &vc, artifacts)?;
    tx.commit().map_err(map_sql_err)?;
    Ok(res)
}

fn publish_in_tx(
    tx: &Transaction<'_>,
    expected_epoch: &str,
    expected_seq: i64,
    vc: &pfs_commands::ValidatedCommand,
    artifacts_opt: Option<&CommitArtifacts>,
) -> PfsResult<PublishResult> {
    let space_id = &vc.raw.space_id;
    let Some(cur) = get_publisher_state_conn(tx, space_id)? else {
        return Err(PfsError::not_found(format!(
            "publisher_state not initialized for space '{}'",
            space_id
        )));
    };
    if cur.state != PublisherMode::Active {
        return Err(match cur.state {
            PublisherMode::NeedsReview => PfsError::fork_detected(
                "publisher_state is needs_review; publishing is frozen",
            ),
            PublisherMode::ReadOnly => PfsError::new(
                ErrorCode::ReadOnlyView,
                "publisher_state is read_only; publishing is paused",
                "Complete manual epoch handoff before publishing.",
            ),
            PublisherMode::Active => unreachable!(),
        });
    }
    if cur.epoch != expected_epoch || cur.last_seq != expected_seq {
        return Err(PfsError::rev_conflict(format!(
            "publisher_state CAS precondition mismatch: expected ({}, {}), current ({}, {})",
            expected_epoch, expected_seq, cur.epoch, cur.last_seq
        )));
    }

    // Check op_id idempotency before allocating a new sequence number!
    if let Some(mut existing) = load_receipt_bundle_conn(tx, &vc.raw.op_id)? {
        if existing.request_digest != vc.request_digest {
            return Err(PfsError::rev_conflict(format!(
                "op_id '{}' reused with conflicting request_digest",
                vc.raw.op_id
            ))
            .with_op_id(vc.raw.op_id.clone()));
        }
        if let Some(ref term) = existing.terminal {
            if term.decision_source != Some(DecisionSource::Publisher)
                || term.decision_epoch.is_none()
                || term.decision_seq.is_none()
            {
                return Err(PfsError::rev_conflict(format!(
                    "op_id '{}' was already finalized with a local-only receipt and cannot be attributed to publisher",
                    vc.raw.op_id
                ))
                .with_op_id(vc.raw.op_id.clone()));
            }
            existing.deduplicated = true;
            return Ok(PublishResult {
                epoch: term.decision_epoch.clone().unwrap(),
                seq: term.decision_seq.unwrap(),
                receipt: existing,
                commit: None,
                event: None,
                deduplicated: true,
            });
        }
    } else {
        let _ = ensure_operation_and_acceptance_in_tx(
            tx,
            vc,
            OperationState::PendingPublish,
            &json!({"status": "pending_publish", "op_id": vc.raw.op_id}),
        )?;
    }

    let next_seq = expected_seq
        .checked_add(1)
        .ok_or_else(|| PfsError::integrity("publisher seq overflow"))?;

    let (terminal_status, result_val) =
        match apply_normalized_command_in_tx(tx, vc, Some(next_seq))? {
            ApplyOutcome::Applied { result } => (OperationState::CommittedRemote, result),
            ApplyOutcome::Conflict {
                code,
                message,
                details,
            } => (
                OperationState::Conflict,
                json!({"code": code, "message": message, "details": details}),
            ),
            ApplyOutcome::Rejected {
                code,
                message,
                details,
            } => (
                OperationState::Rejected,
                json!({"code": code, "message": message, "details": details}),
            ),
        };

    record_terminal_receipt_in_tx(
        tx,
        vc,
        terminal_status,
        DecisionSource::Publisher,
        Some(expected_epoch),
        Some(next_seq),
        &result_val,
    )?;

    let result_json = canonical_json(&result_val);
    let event = SyncEvent {
        space_id: space_id.clone(),
        epoch: expected_epoch.to_string(),
        seq: next_seq,
        op_id: vc.raw.op_id.clone(),
        request_digest: vc.request_digest.clone(),
        command: vc.raw.clone(),
        terminal_status,
        result_json,
    };

    let default_artifacts = CommitArtifacts::default_for_seq(space_id, expected_seq);
    let art = artifacts_opt.unwrap_or(&default_artifacts);
    let eff_snap_seq = if art.snapshot_seq <= expected_seq {
        art.snapshot_seq
    } else {
        expected_seq
    };
    let event_digest = sha256_hex(canonical_json(&event).as_bytes());
    let mut segments = if eff_snap_seq < expected_seq {
        art.prior_segments.clone()
    } else {
        Vec::new()
    };
    segments.push(SegmentRef {
        segment_id: format!("seg-{}", next_seq),
        start_seq: next_seq,
        end_seq: next_seq,
        sha256: event_digest,
        locator: format!("{}/{}-{}.bin", art.segment_locator_prefix, expected_epoch, next_seq),
    });
    let parent_hash = if cur.trusted_commit_hash.is_empty() {
        None
    } else {
        Some(cur.trusted_commit_hash.clone())
    };
    let commit = CommitManifest::build(
        space_id,
        expected_epoch,
        next_seq,
        parent_hash,
        art.snapshot_ref.clone(),
        eff_snap_seq,
        segments,
        &art.inventory_ref,
        &art.receipts_ref,
        now_ms(),
    )?;
    let _ = verify_and_record_commit_in_tx(tx, &commit)?;

    // Conditional CAS on publisher_state high watermark (PUB-SEQ).
    let updated = tx
        .execute(
            "UPDATE publisher_state
             SET last_seq = ?1, trusted_commit_hash = ?2, changed_at_ms = ?3
             WHERE space_id = ?4 AND epoch = ?5 AND last_seq = ?6 AND state = 'active'",
            params![
                next_seq,
                commit.commit_hash,
                now_ms(),
                space_id,
                expected_epoch,
                expected_seq
            ],
        )
        .map_err(map_sql_err)?;
    if updated != 1 {
        return Err(PfsError::rev_conflict(
            "publisher_state conditional CAS affected != 1 row; rolling back adjudication",
        ));
    }

    // Mark matching publish_op job done if queued in `jobs`.
    let _ = tx.execute(
        "UPDATE jobs SET state = 'done' WHERE kind = 'publish_op' AND dedup_key = ?1",
        params![vc.raw.op_id],
    );

    let receipt = load_receipt_bundle_conn(tx, &vc.raw.op_id)?.ok_or_else(|| {
        PfsError::new(
            ErrorCode::InternalError,
            "missing receipt bundle after publish",
            "Retry.",
        )
    })?;

    Ok(PublishResult {
        epoch: expected_epoch.to_string(),
        seq: next_seq,
        receipt,
        commit: Some(commit),
        event: Some(event),
        deduplicated: false,
    })
}
