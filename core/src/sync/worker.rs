//! Durable publisher role for the explicitly configured sync preview worker.
//! The SQLite version distinguishes a Worker-bound journal from older writers.
use super::*;

pub(super) const JOURNAL_VERSION: u32 = 2;
const MAX_QUEUE: usize = 256;

pub(super) fn bound(db: &Connection) -> Result<bool> {
    Ok(db.query_row("PRAGMA user_version", [], |row| row.get::<_, u32>(0))? == JOURNAL_VERSION)
}

pub(super) fn require_unbound(db: &Connection) -> Result<()> {
    ensure!(!bound(db)?, "WORKER_PUBLISHER_BOUND");
    Ok(())
}

fn pin(value: &str) -> Result<()> {
    crate::sync_format::object_key(value).context("INVALID_WORKER_PIN")?;
    Ok(())
}

pub(super) fn apply_handoff_queue(
    tx: &Transaction<'_>,
    space: Uuid,
    scope: &str,
    queue: &[Request],
) -> Result<()> {
    pin(scope)?;
    ensure!(queue.len() <= MAX_QUEUE, "WORKER_QUEUE_LIMIT");
    let mut seen = BTreeSet::new();
    for request in queue {
        request.validate_envelope(space)?;
        ensure!(seen.insert(request.op_id), "WORKER_DUPLICATE_OPERATION");
        // Requests in a handoff may already exist in the local outbox. Reuse
        // the original acceptance and prohibit overwriting a receipt.
        accept(
            tx,
            request,
            &request.fingerprint()?,
            "received_by_publisher",
        )?;
        ensure!(
            tx.query_row(
                "SELECT seq IS NULL FROM sync_operations WHERE id=?1",
                [request.op_id.to_string()],
                |r| r.get::<_, bool>(0)
            )?,
            "OPERATION_ALREADY_DECIDED"
        );
    }
    Ok(())
}

#[cfg(feature = "sync-crypto")]
#[path = "worker_publisher.rs"]
mod publisher;
#[cfg(feature = "sync-crypto")]
pub use publisher::*;
