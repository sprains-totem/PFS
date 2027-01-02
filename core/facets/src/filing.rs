//! Incremental local hardlink filing engine (§3.5, §10.1, R03, R03b).
//!
//! Guarantees:
//! - Compares `K_new - K_prev` against persisted `filing_state` baseline (never disk scan!).
//! - Deleted local entry stays inside `emitted_buckets_json` so re-scanning/re-analyzing NEVER resurrects it!
//! - Serializes per `(device_id, root_id, rule_id, asset_id)` using CAS `(checkpoint_id, state_rev)`.
//! - Separates per-asset progress from contiguous `filing_cursors.last_fact_seq`:
//!   strictly seals `filing_events` + `filing_event_jobs`, never computes `MAX(fact_seq)`.

use pfs_catalog::{map_sql_err, CatalogDb};
use pfs_model::{new_uuid, now_ms, sanitize_filename, ErrorCode, PfsError, PfsResult};
use rusqlite::{params, OptionalExtension, TransactionBehavior};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::fs::{self, File};
use std::path::{Component, Path};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FilingExecutionOutcome {
    pub job_id: String,
    pub created_buckets: Vec<String>,
    pub skipped_already_emitted: Vec<String>,
    pub cas_retried: bool,
    pub state: String, // "done" | "needs_review" | "failed"
}

fn validate_bucket_name(bucket: &str) -> PfsResult<()> {
    if bucket.is_empty() || bucket.contains('/') || bucket.contains('\\') || bucket.contains('\0') {
        return Err(PfsError::invalid(format!("invalid filing bucket '{}'", bucket)));
    }
    let mut comps = Path::new(bucket).components();
    match (comps.next(), comps.next()) {
        (Some(Component::Normal(_)), None) => Ok(()),
        _ => Err(PfsError::invalid(format!("invalid filing bucket '{}'", bucket))),
    }
}

fn sync_parent_dir(path: &Path) {
    if let Some(parent) = path.parent() {
        if let Ok(d) = File::open(parent) {
            let _ = d.sync_all();
        }
    }
}

/// Register a local filing event with its exact job list and seal it atomically (§10.1).
/// Empty events (`job_ids` empty) are also recorded and sealed so cursors advance continuously.
pub fn register_filing_event(
    db: &mut CatalogDb,
    device_id: &str,
    root_id: &str,
    rule_id: &str,
    fact_seq: i64,
    job_ids: &[String],
) -> PfsResult<()> {
    let tx = db
        .conn_mut()
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(map_sql_err)?;
    let existing: Option<i64> = tx
        .query_row(
            "SELECT sealed FROM filing_events WHERE device_id=?1 AND root_id=?2 AND rule_id=?3 AND fact_seq=?4",
            params![device_id, root_id, rule_id, fact_seq],
            |r| r.get(0),
        )
        .optional()
        .map_err(map_sql_err)?;
    if existing == Some(1) {
        return Ok(());
    }
    if existing.is_none() {
        tx.execute(
            "INSERT INTO filing_events (device_id, root_id, rule_id, fact_seq, job_count, sealed)
             VALUES (?1, ?2, ?3, ?4, ?5, 0)",
            params![device_id, root_id, rule_id, fact_seq, job_ids.len() as i64],
        )
        .map_err(map_sql_err)?;
    }
    for jid in job_ids {
        tx.execute(
            "INSERT OR IGNORE INTO filing_event_jobs (device_id, root_id, rule_id, fact_seq, job_id)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![device_id, root_id, rule_id, fact_seq, jid],
        )
        .map_err(map_sql_err)?;
    }
    let actual_count: i64 = tx
        .query_row(
            "SELECT count(*) FROM filing_event_jobs
             WHERE device_id=?1 AND root_id=?2 AND rule_id=?3 AND fact_seq=?4",
            params![device_id, root_id, rule_id, fact_seq],
            |r| r.get(0),
        )
        .map_err(map_sql_err)?;
    tx.execute(
        "UPDATE filing_events SET job_count=?5, sealed=1
         WHERE device_id=?1 AND root_id=?2 AND rule_id=?3 AND fact_seq=?4",
        params![device_id, root_id, rule_id, fact_seq, actual_count],
    )
    .map_err(map_sql_err)?;
    tx.commit().map_err(map_sql_err)?;
    Ok(())
}

/// Execute incremental hardlink filing for `(device_id, root_id, rule_id, asset_id)` using `state_rev` CAS.
/// Acquires an `IMMEDIATE` transaction BEFORE any `fs::hard_link` so stale/racing workers never mutate disk.
#[allow(clippy::too_many_arguments)]
pub fn execute_filing_asset(
    db: &mut CatalogDb,
    device_id: &str,
    root_id: &str,
    rule_id: &str,
    asset_id: &str,
    fact_seq: i64,
    job_id: &str,
    source_path: &Path,
    archive_root: &Path,
    target_filename: &str,
    new_buckets: &[String],
    simulate_missing_or_corrupt_baseline: bool,
) -> PfsResult<FilingExecutionOutcome> {
    if simulate_missing_or_corrupt_baseline {
        db.update_job_state(job_id, "needs_review", Some("{\"reason\":\"corrupt_baseline\"}"))?;
        return Ok(FilingExecutionOutcome {
            job_id: job_id.into(),
            created_buckets: vec![],
            skipped_already_emitted: vec![],
            cas_retried: false,
            state: "needs_review".into(),
        });
    }

    for bucket in new_buckets {
        validate_bucket_name(bucket)?;
    }

    let mut cas_retried = false;
    loop {
        let tx = db
            .conn_mut()
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(map_sql_err)?;

        // Verify job exists before creating any filesystem entry.
        let job_state: Option<String> = tx
            .query_row("SELECT state FROM jobs WHERE job_id=?1", params![job_id], |r| r.get(0))
            .optional()
            .map_err(map_sql_err)?;
        let Some(_js) = job_state else {
            return Err(PfsError::not_found("filing job_id not found"));
        };

        let row: Option<(String, String, i64, String)> = tx
            .query_row(
                "SELECT emitted_buckets_json, checkpoint_id, state_rev, state FROM filing_state
                 WHERE device_id=?1 AND root_id=?2 AND rule_id=?3 AND asset_id=?4",
                params![device_id, root_id, rule_id, asset_id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .optional()
            .map_err(map_sql_err)?;

        let (prev_json, expected_ckpt, expected_rev, st) = match row {
            Some(v) => v,
            None => {
                // Guard against silently resetting a previously filed asset whose baseline row vanished (§3.5).
                let prior_done: bool = tx
                    .query_row(
                        "SELECT EXISTS (
                           SELECT 1 FROM filing_event_jobs ej
                           JOIN jobs j ON j.job_id = ej.job_id
                           WHERE ej.device_id=?1 AND ej.root_id=?2 AND ej.rule_id=?3
                             AND j.state='done' AND j.dedup_key=?4 AND ej.fact_seq < ?5
                         )",
                        params![device_id, root_id, rule_id, asset_id, fact_seq],
                        |r| r.get(0),
                    )
                    .map_err(map_sql_err)?;
                if prior_done {
                    tx.execute(
                        "UPDATE jobs SET state='needs_review', checkpoint_json='{\"reason\":\"missing_baseline_after_prior_job\"}' WHERE job_id=?1",
                        params![job_id],
                    )
                    .map_err(map_sql_err)?;
                    tx.commit().map_err(map_sql_err)?;
                    return Ok(FilingExecutionOutcome {
                        job_id: job_id.into(),
                        created_buckets: vec![],
                        skipped_already_emitted: vec![],
                        cas_retried,
                        state: "needs_review".into(),
                    });
                }

                let ckpt = new_uuid();
                let inserted = tx
                    .execute(
                        "INSERT OR IGNORE INTO filing_state
                         (device_id, root_id, rule_id, asset_id, emitted_buckets_json, checkpoint_id, state_rev, last_success_fact_seq, state, changed_at_ms)
                         VALUES (?1, ?2, ?3, ?4, '[]', ?5, 0, 0, 'active', ?6)",
                        params![device_id, root_id, rule_id, asset_id, ckpt, now_ms()],
                    )
                    .map_err(map_sql_err)?;
                if inserted == 0 {
                    drop(tx);
                    cas_retried = true;
                    continue;
                }
                ("[]".to_string(), ckpt, 0i64, "active".to_string())
            }
        };

        if st != "active" {
            tx.execute(
                "UPDATE jobs SET state='needs_review', checkpoint_json='{\"reason\":\"baseline_paused\"}' WHERE job_id=?1",
                params![job_id],
            )
            .map_err(map_sql_err)?;
            tx.commit().map_err(map_sql_err)?;
            return Ok(FilingExecutionOutcome {
                job_id: job_id.into(),
                created_buckets: vec![],
                skipped_already_emitted: vec![],
                cas_retried,
                state: "needs_review".into(),
            });
        }

        let prev_buckets: BTreeSet<String> = match serde_json::from_str(&prev_json) {
            Ok(s) => s,
            Err(_) => {
                tx.execute(
                    "UPDATE jobs SET state='needs_review', checkpoint_json='{\"reason\":\"corrupt_emitted_json\"}' WHERE job_id=?1",
                    params![job_id],
                )
                .map_err(map_sql_err)?;
                tx.commit().map_err(map_sql_err)?;
                return Ok(FilingExecutionOutcome {
                    job_id: job_id.into(),
                    created_buckets: vec![],
                    skipped_already_emitted: vec![],
                    cas_retried,
                    state: "needs_review".into(),
                });
            }
        };

        // Load explicit exceptions (rule/bucket/asset_bucket)
        let mut exceptions = BTreeSet::new();
        {
            let mut stmt = tx
                .prepare_cached(
                    "SELECT scope_kind, target_id FROM filing_exceptions
                     WHERE device_id=?1 AND root_id=?2 AND rule_id=?3",
                )
                .map_err(map_sql_err)?;
            let rows = stmt
                .query_map(params![device_id, root_id, rule_id], |r| {
                    Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
                })
                .map_err(map_sql_err)?;
            for r in rows {
                let (sk, tid) = r.map_err(map_sql_err)?;
                exceptions.insert((sk, tid));
            }
        }

        // Compute K_new - K_prev strictly while holding IMMEDIATE write lock (prevents stale disk mutation)!
        let mut created_buckets = Vec::new();
        let mut skipped = Vec::new();
        let mut updated_prev = prev_buckets.clone();
        let safe_name = sanitize_filename(target_filename, 180);

        for bucket in new_buckets {
            if prev_buckets.contains(bucket) {
                skipped.push(bucket.clone());
                continue;
            }
            if exceptions.contains(&("rule".into(), rule_id.into()))
                || exceptions.contains(&("bucket".into(), bucket.clone()))
                || exceptions.contains(&("asset_bucket".into(), format!("{}:{}", asset_id, bucket)))
            {
                skipped.push(bucket.clone());
                continue;
            }
            let dir = archive_root.join(bucket);
            fs::create_dir_all(&dir).map_err(|e| {
                PfsError::new(ErrorCode::StorageError, format!("mkdir failed: {}", e), "Check permissions.")
            })?;
            let dest = dir.join(&safe_name);
            if fs::symlink_metadata(&dest).is_ok() {
                // Idempotent if same inode; otherwise preserve both and escalate
                if same_inode(source_path, &dest) {
                    updated_prev.insert(bucket.clone());
                    continue;
                }
                tx.execute(
                    "UPDATE jobs SET state='needs_review', checkpoint_json='{\"reason\":\"name_collision_different_file\"}' WHERE job_id=?1",
                    params![job_id],
                )
                .map_err(map_sql_err)?;
                tx.commit().map_err(map_sql_err)?;
                return Ok(FilingExecutionOutcome {
                    job_id: job_id.into(),
                    created_buckets,
                    skipped_already_emitted: skipped,
                    cas_retried,
                    state: "needs_review".into(),
                });
            }
            fs::hard_link(source_path, &dest).map_err(|e| {
                PfsError::new(
                    ErrorCode::StorageError,
                    format!("hard_link failed: {}", e),
                    "Ensure same volume and hardlink support.",
                )
            })?;
            sync_parent_dir(&dest);
            created_buckets.push(bucket.clone());
            updated_prev.insert(bucket.clone());
        }

        // CAS commit updating emitted_buckets_json + state_rev + job done atomically!
        let new_json = serde_json::to_string(&updated_prev).map_err(|e| {
            PfsError::new(ErrorCode::InternalError, e.to_string(), "Failed to encode emitted buckets.")
        })?;
        let rows_affected = tx
            .execute(
                "UPDATE filing_state
                 SET emitted_buckets_json=?5, state_rev=state_rev+1,
                     last_success_fact_seq=MAX(last_success_fact_seq, ?6), changed_at_ms=?7
                 WHERE device_id=?1 AND root_id=?2 AND rule_id=?3 AND asset_id=?4
                   AND checkpoint_id=?8 AND state_rev=?9",
                params![
                    device_id,
                    root_id,
                    rule_id,
                    asset_id,
                    new_json,
                    fact_seq,
                    now_ms(),
                    expected_ckpt,
                    expected_rev
                ],
            )
            .map_err(map_sql_err)?;
        if rows_affected != 1 {
            drop(tx);
            cas_retried = true;
            continue;
        }
        let job_updated = tx
            .execute("UPDATE jobs SET state='done' WHERE job_id=?1", params![job_id])
            .map_err(map_sql_err)?;
        if job_updated != 1 {
            return Err(PfsError::not_found("filing job disappeared before commit"));
        }
        tx.commit().map_err(map_sql_err)?;

        let _ = advance_filing_cursor(db, device_id, root_id, rule_id)?;
        return Ok(FilingExecutionOutcome {
            job_id: job_id.into(),
            created_buckets,
            skipped_already_emitted: skipped,
            cas_retried,
            state: "done".into(),
        });
    }
}

/// Mark a job done (or repaired after review) and try to advance the contiguous cursor.
pub fn complete_filing_job(
    db: &CatalogDb,
    device_id: &str,
    root_id: &str,
    rule_id: &str,
    job_id: &str,
    state: &str,
) -> PfsResult<i64> {
    db.update_job_state(job_id, state, None)?;
    advance_filing_cursor(db, device_id, root_id, rule_id)
}

/// Strictly advance `filing_cursors.last_fact_seq` one contiguous event at a time (`R03b`, §10.1).
/// Stops immediately before any gap, unsealed event, missing job, failed job, or `needs_review` job!
pub fn advance_filing_cursor(
    db: &CatalogDb,
    device_id: &str,
    root_id: &str,
    rule_id: &str,
) -> PfsResult<i64> {
    let tx = db.conn().unchecked_transaction().map_err(map_sql_err)?;
    let mut cur: i64 = tx
        .query_row(
            "SELECT last_fact_seq FROM filing_cursors WHERE device_id=?1 AND root_id=?2 AND rule_id=?3",
            params![device_id, root_id, rule_id],
            |r| r.get(0),
        )
        .optional()
        .map_err(map_sql_err)?
        .unwrap_or(0);
    let start_cur = cur;

    {
        let mut ev_stmt = tx
            .prepare_cached(
                "SELECT job_count, sealed FROM filing_events
                 WHERE device_id=?1 AND root_id=?2 AND rule_id=?3 AND fact_seq=?4",
            )
            .map_err(map_sql_err)?;
        let mut cnt_stmt = tx
            .prepare_cached(
                "SELECT count(*) FROM filing_event_jobs
                 WHERE device_id=?1 AND root_id=?2 AND rule_id=?3 AND fact_seq=?4",
            )
            .map_err(map_sql_err)?;
        let mut not_done_stmt = tx
            .prepare_cached(
                "SELECT count(*) FROM filing_event_jobs ej
                 JOIN jobs j ON j.job_id = ej.job_id
                 WHERE ej.device_id=?1 AND ej.root_id=?2 AND ej.rule_id=?3 AND ej.fact_seq=?4
                   AND j.state != 'done'",
            )
            .map_err(map_sql_err)?;

        loop {
            let next_seq = cur + 1;
            let ev: Option<(i64, i64)> = ev_stmt
                .query_row(params![device_id, root_id, rule_id, next_seq], |r| {
                    Ok((r.get(0)?, r.get(1)?))
                })
                .optional()
                .map_err(map_sql_err)?;
            let Some((job_count, sealed)) = ev else {
                break; // Gap! Stop here.
            };
            if sealed != 1 {
                break;
            }
            let actual_count: i64 = cnt_stmt
                .query_row(params![device_id, root_id, rule_id, next_seq], |r| r.get(0))
                .map_err(map_sql_err)?;
            if actual_count != job_count {
                break;
            }
            let not_done: i64 = not_done_stmt
                .query_row(params![device_id, root_id, rule_id, next_seq], |r| r.get(0))
                .map_err(map_sql_err)?;
            if not_done > 0 {
                break; // Unresolved job blocks cursor!
            }
            cur = next_seq;
        }
    }

    if cur > start_cur {
        tx.execute(
            "INSERT INTO filing_cursors (device_id, root_id, rule_id, last_fact_seq, checkpoint_id, policy)
             VALUES (?1, ?2, ?3, ?4, ?5, 'incremental')
             ON CONFLICT(device_id, root_id, rule_id) DO UPDATE SET last_fact_seq=?4
             WHERE filing_cursors.last_fact_seq < ?4",
            params![device_id, root_id, rule_id, cur, new_uuid()],
        )
        .map_err(map_sql_err)?;
    }
    tx.commit().map_err(map_sql_err)?;
    Ok(cur)
}

#[cfg(unix)]
fn same_inode(a: &Path, b: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    if let (Ok(ma), Ok(mb)) = (fs::symlink_metadata(a), fs::symlink_metadata(b)) {
        ma.dev() == mb.dev() && ma.ino() == mb.ino()
    } else {
        false
    }
}

#[cfg(not(unix))]
fn same_inode(_a: &Path, _b: &Path) -> bool {
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn r03_and_r03b_no_resurrection_and_contiguous_cursor() {
        let tmp = tempdir().unwrap();
        let src = tmp.path().join("photo.jpg");
        let arch = tmp.path().join("archive");
        fs::write(&src, b"img").unwrap();
        fs::create_dir_all(&arch).unwrap();

        let mut db = CatalogDb::open_in_memory().unwrap();
        db.conn()
            .execute(
                "INSERT INTO filing_cursors VALUES ('d1','r1','rule1',100,'ck0','incremental')",
                [],
            )
            .unwrap();

        let j101 = db.enqueue_job("filing", "a1", None, None, "101", "{}").unwrap();
        let j102 = db.enqueue_job("filing", "a2", None, None, "102", "{}").unwrap();
        let j103 = db.enqueue_job("filing", "a1", None, None, "103", "{}").unwrap();

        register_filing_event(&mut db, "d1", "r1", "rule1", 101, &[j101.clone()]).unwrap();
        register_filing_event(&mut db, "d1", "r1", "rule1", 102, &[j102.clone()]).unwrap();
        register_filing_event(&mut db, "d1", "r1", "rule1", 103, &[j103.clone()]).unwrap();

        // 103 finishes before 101/102: cursor must stay at 100!
        let o103 = execute_filing_asset(
            &mut db, "d1", "r1", "rule1", "a1", 103, &j103, &src, &arch, "photo.jpg",
            &["mom".into(), "hangzhou".into()], false,
        ).unwrap();
        assert_eq!(o103.state, "done");
        assert_eq!(advance_filing_cursor(&db, "d1", "r1", "rule1").unwrap(), 100);

        // User deletes hangzhou entry; re-running with mom+dad+hangzhou must NOT resurrect hangzhou!
        fs::remove_file(arch.join("hangzhou/photo.jpg")).unwrap();
        let o101 = execute_filing_asset(
            &mut db, "d1", "r1", "rule1", "a1", 101, &j101, &src, &arch, "photo.jpg",
            &["mom".into(), "dad".into(), "hangzhou".into()], false,
        ).unwrap();
        assert_eq!(o101.created_buckets, vec!["dad".to_string()]);
        assert!(!arch.join("hangzhou/photo.jpg").exists());
        // 101 done, 102 still queued -> cursor stops at 101!
        assert_eq!(advance_filing_cursor(&db, "d1", "r1", "rule1").unwrap(), 101);

        // Complete 102 -> cursor advances through 102 and 103!
        let cur = complete_filing_job(&db, "d1", "r1", "rule1", &j102, "done").unwrap();
        assert_eq!(cur, 103);

        // Path traversal bucket must be rejected
        let jbad = db.enqueue_job("filing", "a1", None, None, "104", "{}").unwrap();
        assert!(execute_filing_asset(
            &mut db, "d1", "r1", "rule1", "a1", 104, &jbad, &src, &arch, "photo.jpg",
            &["../escape".into()], false,
        ).is_err());
    }
}
