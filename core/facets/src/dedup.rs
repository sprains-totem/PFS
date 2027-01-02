//! Exact duplicate detection, CAS stale-result protection (D12),
//! hardlink zero-redundant-read grouping (D01), and capacity accounting (D02, D13).

use pfs_catalog::{map_sql_err, CatalogDb};
use pfs_model::{now_ms, ErrorCode, PfsError, PfsResult};
use rusqlite::{params, params_from_iter};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FileRecordView {
    pub volume_scope: String,
    pub file_id: String,
    pub incarnation: String,
    pub size_bytes: u64,
    pub entries: Vec<String>,
    pub roles: Vec<String>,
    pub is_backup: bool,
    pub is_pinned_keep: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DedupGroup {
    pub size_bytes: u64,
    pub plain_sha256: String,
    pub working_files: Vec<FileRecordView>,
    pub backup_files: Vec<FileRecordView>,
    pub replaceable_count: usize,
    pub logical_redundant_bytes: u64,
    pub actual_reclaimable_bytes: Option<u64>, // Unknown unless FS/snapshot/trash verified
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DedupReport {
    pub groups: Vec<DedupGroup>,
    pub total_full_reads: usize,
    pub total_prefilter_reads: usize,
    pub total_logical_redundant_bytes: u64,
    pub total_entries_seen: usize,
    pub total_unique_files: usize,
    pub warnings: Vec<String>,
}

/// CAS update protecting against late/stale hash completions (`D12`, Appendix E.3).
pub fn commit_digest_cas(
    db: &CatalogDb,
    volume_scope: &str,
    file_id: &str,
    incarnation: &str,
    scan_gen: i64,
    content_rev: i64,
    digest_hex: &str,
) -> PfsResult<bool> {
    let updated = db
        .conn()
        .execute(
            "UPDATE file_digests
             SET plain_sha256=?6, verified_at_ms=?7, state='verified'
             WHERE volume_scope=?1 AND file_id=?2 AND incarnation=?3
               AND scan_gen=?4 AND content_rev=?5 AND state='pending'",
            params![volume_scope, file_id, incarnation, scan_gen, content_rev, digest_hex, now_ms()],
        )
        .map_err(map_sql_err)?;
    Ok(updated == 1)
}

/// Mark a file record modified: atomically increments `content_rev`, clears old digest, sets `pending` (`D12`).
pub fn mark_file_modified(
    db: &CatalogDb,
    volume_scope: &str,
    file_id: &str,
    incarnation: &str,
    new_size: u64,
    new_scan_gen: i64,
) -> PfsResult<i64> {
    let tx = db.conn().unchecked_transaction().map_err(map_sql_err)?;
    tx.execute(
        "UPDATE file_digests
         SET scan_gen=?4, content_rev=content_rev+1, size_bytes=?5,
             plain_sha256=NULL, verified_at_ms=NULL, state='pending'
         WHERE volume_scope=?1 AND file_id=?2 AND incarnation=?3",
        params![volume_scope, file_id, incarnation, new_scan_gen, new_size as i64],
    )
    .map_err(map_sql_err)?;
    let rev: i64 = tx
        .query_row(
            "SELECT content_rev FROM file_digests WHERE volume_scope=?1 AND file_id=?2 AND incarnation=?3",
            params![volume_scope, file_id, incarnation],
            |r| r.get(0),
        )
        .map_err(map_sql_err)?;
    tx.commit().map_err(map_sql_err)?;
    Ok(rev)
}

/// Compute exact duplicate groups strictly over authorized `source_ids` (`D01`, `D02`, `D03`, `D11`, `D13`).
/// - Groups hardlinks by `(volume_scope, file_id, incarnation)` first.
/// - Unique-size file records (including a single file with 6 hardlinks!) perform **0 full reads**!
/// - Size-colliding stable records perform at most **1 full read** each.
/// - Independent backups NEVER count in `W` or `C`: `replaceable = min(C, max(0, W - 1))`.
pub fn compute_exact_duplicates(
    db: &CatalogDb,
    authorized_source_ids: &[String],
    backup_roots: &[String],
) -> PfsResult<DedupReport> {
    if authorized_source_ids.is_empty() {
        return Ok(DedupReport {
            groups: vec![],
            total_full_reads: 0,
            total_prefilter_reads: 0,
            total_logical_redundant_bytes: 0,
            total_entries_seen: 0,
            total_unique_files: 0,
            warnings: vec!["no authorized sources selected".into()],
        });
    }

    let mut file_map: BTreeMap<(String, String, String), (u64, i64, i64, String, Vec<String>, Option<String>, String)> =
        BTreeMap::new();
    let mut warnings = Vec::new();
    // Exact entry/unique-file totals via single SQL aggregate query, avoiding loading unique-size files into Rust RAM.
    let placeholders = std::iter::repeat("?")
        .take(authorized_source_ids.len())
        .collect::<Vec<_>>()
        .join(",");
    let count_sql = format!(
        "SELECT COUNT(DISTINCT b.volume_scope || '|' || b.file_id || '|' || b.incarnation || '|' || s.grant_ref || '|' || o.relative_path),
                COUNT(DISTINCT b.volume_scope || '|' || b.file_id || '|' || b.incarnation)
         FROM source_observations o
         JOIN sources s ON s.source_id = o.source_id
         JOIN entries e ON e.entry_id = 'ent-' || o.origin_id
                       AND e.namespace_id = o.source_id
                       AND e.lifecycle = 'active'
         JOIN local_bindings b ON b.entry_id = e.entry_id
         JOIN file_digests d ON d.volume_scope = b.volume_scope
                            AND d.file_id = b.file_id
                            AND d.incarnation = b.incarnation
         WHERE o.content_state = 'observed'
           AND s.status IN ('online', 'incomplete')
           AND s.grant_ref IS NOT NULL
           AND o.source_id IN ({})",
        placeholders
    );
    let (total_entries_seen, total_unique_files): (usize, usize) = db
        .conn()
        .query_row(
            &count_sql,
            params_from_iter(authorized_source_ids.iter()),
            |r| Ok((r.get::<_, i64>(0)? as usize, r.get::<_, i64>(1)? as usize)),
        )
        .map_err(map_sql_err)?;

    // Push size-bucket HAVING COUNT(DISTINCT file_record) > 1 into SQL so unique-size files
    // perform 0 full reads AND allocate 0 entries in `file_map`!
    let sql = format!(
        "WITH eligible AS (
            SELECT o.relative_path, s.grant_ref, b.volume_scope, b.file_id, b.incarnation,
                   d.size_bytes, d.scan_gen, d.content_rev, d.plain_sha256, d.state
            FROM source_observations o
            JOIN sources s ON s.source_id = o.source_id
            JOIN entries e ON e.entry_id = 'ent-' || o.origin_id
                          AND e.namespace_id = o.source_id
                          AND e.lifecycle = 'active'
            JOIN local_bindings b ON b.entry_id = e.entry_id
            JOIN file_digests d ON d.volume_scope = b.volume_scope
                               AND d.file_id = b.file_id
                               AND d.incarnation = b.incarnation
            WHERE o.content_state = 'observed'
              AND s.status IN ('online', 'incomplete')
              AND s.grant_ref IS NOT NULL
              AND d.size_bytes > 0
              AND o.source_id IN ({})
         ),
         dup_sizes AS (
            SELECT size_bytes
            FROM eligible
            GROUP BY size_bytes
            HAVING COUNT(DISTINCT volume_scope || '|' || file_id || '|' || incarnation) > 1
         )
         SELECT el.relative_path, el.grant_ref, el.volume_scope, el.file_id, el.incarnation,
                el.size_bytes, el.scan_gen, el.content_rev, el.plain_sha256, el.state
         FROM eligible el
         JOIN dup_sizes ds ON ds.size_bytes = el.size_bytes",
        placeholders
    );
    let mut stmt = db.conn().prepare(&sql).map_err(map_sql_err)?;
    let rows = stmt
        .query_map(params_from_iter(authorized_source_ids.iter()), |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, String>(4)?,
                r.get::<_, i64>(5)? as u64,
                r.get::<_, i64>(6)?,
                r.get::<_, i64>(7)?,
                r.get::<_, Option<String>>(8)?,
                r.get::<_, String>(9)?,
            ))
        })
        .map_err(map_sql_err)?;

    for row in rows {
        let (rel, root_ref, vs, fid, inc, sz, sg, crev, sha, st) = row.map_err(map_sql_err)?;
        let abs = Path::new(&root_ref).join(&rel).to_string_lossy().to_string();
        let entry = file_map
            .entry((vs, fid, inc))
            .or_insert_with(|| (sz, sg, crev, abs.clone(), Vec::new(), sha, st));
        if !entry.4.contains(&abs) {
            entry.4.push(abs);
        }
    }

    let mut size_buckets: BTreeMap<u64, Vec<(String, String, String)>> = BTreeMap::new();
    for (key, val) in &file_map {
        size_buckets.entry(val.0).or_default().push(key.clone());
    }

    let mut total_full_reads = 0usize;
    let mut total_prefilter_reads = 0usize;
    let mut digest_groups: BTreeMap<(u64, String), Vec<(String, String, String)>> = BTreeMap::new();
    let mut pending_cas_commits: Vec<((String, String, String), i64, i64, u64, String)> = Vec::new();
    let mut read_buf = vec![0u8; 65_536];

    for (size, keys) in size_buckets {
        if keys.len() < 2 {
            continue;
        }
        let any_verified = keys
            .iter()
            .any(|k| file_map[k].6 == "verified" && file_map[k].5.is_some());

        let mut pre_buckets: BTreeMap<String, Vec<(String, String, String)>> = BTreeMap::new();
        if !any_verified && size > 131_072 {
            for key in keys {
                let entry = &file_map[&key];
                total_prefilter_reads += 1;
                match sample_head_mid_tail(Path::new(&entry.3), size) {
                    Some(sample) => pre_buckets.entry(sample).or_default().push(key),
                    None => warnings.push("skipped unreadable file during prefilter sample".into()),
                }
            }
        } else {
            pre_buckets.insert("__direct__".into(), keys);
        }

        for (sig, candidates) in pre_buckets {
            if sig != "__direct__" && candidates.len() < 2 {
                continue;
            }
            for key in candidates {
                let (sz, sg, crev, abs, _entries, cached_sha, state) = file_map[&key].clone();
                if state == "verified" {
                    if let Some(d) = cached_sha {
                        digest_groups.entry((sz, d)).or_default().push(key);
                    }
                } else {
                    let full = match sha256_file_stable_buf(Path::new(&abs), &mut read_buf) {
                        Ok(Some(d)) => {
                            total_full_reads += 1;
                            d
                        }
                        Ok(None) => {
                            total_full_reads += 1;
                            warnings.push("skipped unstable file modified during hashing".into());
                            continue;
                        }
                        Err(_) => {
                            warnings.push("skipped unreadable file during full digest".into());
                            continue;
                        }
                    };
                    pending_cas_commits.push((key, sg, crev, sz, full));
                }
            }
        }
    }

    // Batch CAS digest commits in chunked transactions (eliminates N individual fsyncs while preserving D12 CAS!).
    if !pending_cas_commits.is_empty() {
        let now = now_ms();
        for chunk in pending_cas_commits.chunks(256) {
            let tx = db.conn().unchecked_transaction().map_err(map_sql_err)?;
            {
                let mut ustmt = tx
                    .prepare_cached(
                        "UPDATE file_digests
                         SET plain_sha256=?6, verified_at_ms=?7, state='verified'
                         WHERE volume_scope=?1 AND file_id=?2 AND incarnation=?3
                           AND scan_gen=?4 AND content_rev=?5 AND state='pending'",
                    )
                    .map_err(map_sql_err)?;
                for (key, sg, crev, sz, full) in chunk {
                    let updated = ustmt
                        .execute(params![key.0, key.1, key.2, sg, crev, full, now])
                        .map_err(map_sql_err)?;
                    if updated == 1 {
                        digest_groups.entry((*sz, full.clone())).or_default().push(key.clone());
                    }
                }
            }
            tx.commit().map_err(map_sql_err)?;
        }
    }

    // Batch-load all file protections once (avoid N+1 queries).
    let mut protections_map: BTreeMap<(String, String, String), Vec<String>> = BTreeMap::new();
    {
        let mut pstmt = db
            .conn()
            .prepare_cached("SELECT volume_scope, file_id, incarnation, role FROM file_protections")
            .map_err(map_sql_err)?;
        let prows = pstmt
            .query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, String>(3)?,
                ))
            })
            .map_err(map_sql_err)?;
        for pr in prows {
            let (vs, fid, inc, role) = pr.map_err(map_sql_err)?;
            protections_map.entry((vs, fid, inc)).or_default().push(role);
        }
    }

    let mut groups = Vec::new();
    let mut total_logical_redundant_bytes = 0u64;

    for ((size_bytes, plain_sha256), keys) in digest_groups {
        if keys.len() < 2 {
            continue;
        }
        let mut working_files = Vec::new();
        let mut backup_files = Vec::new();

        for key in keys {
            let entry = &file_map[&key];
            let roles = protections_map.remove(&key).unwrap_or_default();
            let in_backup_root = entry
                .4
                .iter()
                .any(|p| backup_roots.iter().any(|br| Path::new(p).starts_with(Path::new(br))));
            let is_backup = in_backup_root || roles.iter().any(|r| r == "independent_backup");
            let is_pinned_keep = roles.iter().any(|r| r == "pinned_keep");

            let view = FileRecordView {
                volume_scope: key.0,
                file_id: key.1,
                incarnation: key.2,
                size_bytes,
                entries: entry.4.clone(),
                roles,
                is_backup,
                is_pinned_keep,
            };
            // Overlap priority: protection/backup wins over working (Appendix E.7)!
            if is_backup {
                backup_files.push(view);
            } else {
                working_files.push(view);
            }
        }

        // Exact Appendix E.7 formula: replaceable = min(C, max(0, W - 1))
        // Non-working protected roles (history/staging/conflict/cache/placeholder) are never candidates for C.
        let is_non_candidate_role = |f: &FileRecordView| {
            f.is_pinned_keep
                || f.roles.iter().any(|r| {
                    matches!(
                        r.as_str(),
                        "pinned_keep" | "history" | "staging" | "conflict" | "cache" | "placeholder"
                    )
                })
        };
        let is_working_record = |f: &FileRecordView| {
            !f.roles
                .iter()
                .any(|r| matches!(r.as_str(), "history" | "staging" | "conflict" | "cache" | "placeholder"))
        };
        let w = working_files.iter().filter(|f| is_working_record(f)).count();
        let c = working_files
            .iter()
            .filter(|f| is_working_record(f) && !is_non_candidate_role(f))
            .count();
        let replaceable_count = c.min(w.saturating_sub(1));
        let logical_redundant_bytes = size_bytes * (replaceable_count as u64);
        total_logical_redundant_bytes += logical_redundant_bytes;

        groups.push(DedupGroup {
            size_bytes,
            plain_sha256,
            working_files,
            backup_files,
            replaceable_count,
            logical_redundant_bytes,
            actual_reclaimable_bytes: None,
        });
    }

    Ok(DedupReport {
        groups,
        total_full_reads,
        total_prefilter_reads,
        total_logical_redundant_bytes,
        total_entries_seen,
        total_unique_files,
        warnings,
    })
}

/// Permission/ownership safety check before any local hardlink merge (D15).
/// Note: checks uid/gid/POSIX mode bits; callers on systems with ACLs/xattrs must verify those separately.
#[cfg(unix)]
pub fn check_merge_permissions(a: &Path, b: &Path) -> PfsResult<bool> {
    use std::os::unix::fs::MetadataExt;
    let ma = std::fs::metadata(a).map_err(|e| PfsError::new(ErrorCode::PermissionRequired, e.to_string(), "Skip merge."))?;
    let mb = std::fs::metadata(b).map_err(|e| PfsError::new(ErrorCode::PermissionRequired, e.to_string(), "Skip merge."))?;
    Ok(ma.uid() == mb.uid() && ma.gid() == mb.gid() && (ma.mode() & 0o7777) == (mb.mode() & 0o7777))
}

#[cfg(not(unix))]
pub fn check_merge_permissions(_a: &Path, _b: &Path) -> PfsResult<bool> {
    Ok(false)
}

#[cfg(unix)]
fn file_stat_sig(f: &File) -> PfsResult<(u64, u64, u64, i64, i64)> {
    use std::os::unix::fs::MetadataExt;
    let m = f.metadata().map_err(|e| PfsError::new(ErrorCode::SourceOffline, e.to_string(), "Retry."))?;
    Ok((m.dev(), m.ino(), m.len(), m.mtime(), m.mtime_nsec()))
}

#[cfg(not(unix))]
fn file_stat_sig(f: &File) -> PfsResult<(u64, u64, u64, i64, i64)> {
    let m = f.metadata().map_err(|e| PfsError::new(ErrorCode::SourceOffline, e.to_string(), "Retry."))?;
    let mt = m
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    Ok((0, 0, m.len(), mt, 0))
}

fn sha256_file_stable_buf(path: &Path, buf: &mut [u8]) -> PfsResult<Option<String>> {
    let mut f = File::open(path).map_err(|e| {
        PfsError::new(
            ErrorCode::SourceOffline,
            format!("cannot read file for digest: {}", e),
            "Ensure file is accessible and retry.",
        )
    })?;
    let before = file_stat_sig(&f)?;
    let mut hasher = Sha256::new();
    let mut total_read = 0u64;
    loop {
        let n = f.read(buf).map_err(|e| PfsError::new(ErrorCode::StorageError, e.to_string(), "Retry."))?;
        if n == 0 {
            break;
        }
        total_read += n as u64;
        hasher.update(&buf[..n]);
    }
    let after = file_stat_sig(&f)?;
    if before != after || total_read != before.2 {
        return Ok(None);
    }
    Ok(Some(hex::encode(hasher.finalize())))
}

fn sample_head_mid_tail(path: &Path, size: u64) -> Option<String> {
    let mut f = File::open(path).ok()?;
    let mut hasher = Sha256::new();
    let sample_len = 4096usize;
    let mut buf = vec![0u8; sample_len];
    for pos in [0u64, size / 2, size.saturating_sub(sample_len as u64)] {
        f.seek(SeekFrom::Start(pos)).ok()?;
        let n = f.read(&mut buf).ok()?;
        hasher.update(&buf[..n]);
    }
    Some(hex::encode(hasher.finalize()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scanner::attach_and_scan_readonly;
    use std::fs;
    use tempfile::tempdir;

    #[test]
    fn d01_d13_hardlinks_zero_full_reads_and_backup_prefix_safe() {
        let tmp = tempdir().unwrap();
        let src_dir = tmp.path().join("work");
        let bak_dir = tmp.path().join("backup");
        let work2_dir = tmp.path().join("backup2");
        fs::create_dir_all(&src_dir).unwrap();
        fs::create_dir_all(&bak_dir).unwrap();
        fs::create_dir_all(&work2_dir).unwrap();

        let payload = vec![42u8; 4096];
        let orig = src_dir.join("p0.bin");
        fs::write(&orig, &payload).unwrap();
        for i in 1..6 {
            fs::hard_link(&orig, src_dir.join(format!("p{}.bin", i))).unwrap();
        }

        let mut db = CatalogDb::open_in_memory().unwrap();
        db.ensure_space("sp1", None).unwrap();
        attach_and_scan_readonly(&mut db, "sp1", "s-work", &src_dir).unwrap();

        // D01: 6 hardlinks to 1 file -> 1 unique inode -> 0 full reads!
        let r0 = compute_exact_duplicates(&db, &["s-work".into()], &[]).unwrap();
        assert_eq!(r0.total_unique_files, 1);
        assert_eq!(r0.total_entries_seen, 6);
        assert_eq!(r0.total_full_reads, 0);
        assert!(r0.groups.is_empty());

        // Add backup copy + backup2 working copy (must NOT match /backup!)
        fs::write(bak_dir.join("bak.bin"), &payload).unwrap();
        fs::write(work2_dir.join("w2.bin"), &payload).unwrap();
        attach_and_scan_readonly(&mut db, "sp1", "s-bak", &bak_dir).unwrap();
        attach_and_scan_readonly(&mut db, "sp1", "s-w2", &work2_dir).unwrap();

        let r1 = compute_exact_duplicates(
            &db,
            &["s-work".into(), "s-bak".into(), "s-w2".into()],
            &[bak_dir.to_string_lossy().to_string()],
        )
        .unwrap();
        assert_eq!(r1.total_unique_files, 3);
        assert_eq!(r1.total_full_reads, 3);
        assert_eq!(r1.groups.len(), 1);
        assert_eq!(r1.groups[0].backup_files.len(), 1);
        assert_eq!(r1.groups[0].working_files.len(), 2);
        assert_eq!(r1.groups[0].replaceable_count, 1);
        assert_eq!(r1.groups[0].logical_redundant_bytes, 4096);

        // Second run reuses verified digests: 0 full reads!
        let r2 = compute_exact_duplicates(
            &db,
            &["s-work".into(), "s-bak".into(), "s-w2".into()],
            &[bak_dir.to_string_lossy().to_string()],
        )
        .unwrap();
        assert_eq!(r2.total_full_reads, 0);
    }

    #[test]
    fn d03_large_file_prefilter_collision_and_verified_peer() {
        let tmp = tempdir().unwrap();
        let dir = tmp.path().join("big");
        fs::create_dir_all(&dir).unwrap();
        let mut a = vec![1u8; 200_000];
        let mut b = a.clone();
        b[30_000] = 2; // Same head/mid/tail sample, different interior!
        fs::write(dir.join("a.bin"), &a).unwrap();
        fs::write(dir.join("b.bin"), &b).unwrap();

        let mut db = CatalogDb::open_in_memory().unwrap();
        db.ensure_space("sp1", None).unwrap();
        attach_and_scan_readonly(&mut db, "sp1", "s1", &dir).unwrap();
        let rep = compute_exact_duplicates(&db, &["s1".into()], &[]).unwrap();
        assert_eq!(rep.total_prefilter_reads, 2);
        assert_eq!(rep.total_full_reads, 2);
        assert!(rep.groups.is_empty());

        // Add exact copy of a.bin when a.bin is already verified -> must still match!
        a[0] = 1;
        fs::write(dir.join("a2.bin"), &a).unwrap();
        attach_and_scan_readonly(&mut db, "sp1", "s1", &dir).unwrap();
        let rep2 = compute_exact_duplicates(&db, &["s1".into()], &[]).unwrap();
        assert_eq!(rep2.total_full_reads, 1);
        assert_eq!(rep2.groups.len(), 1);
        assert_eq!(rep2.groups[0].working_files.len(), 2);
    }

    #[test]
    fn d12_stale_cas_commit_rejected() {
        let db = CatalogDb::open_in_memory().unwrap();
        db.conn()
            .execute(
                "INSERT INTO file_digests VALUES ('dev:1','ino:1','b:1',1,1,100,NULL,NULL,'pending')",
                [],
            )
            .unwrap();
        let new_rev = mark_file_modified(&db, "dev:1", "ino:1", "b:1", 120, 2).unwrap();
        assert_eq!(new_rev, 2);
        // Stale task with (scan_gen=1, content_rev=1) must affect 0 rows
        let old_ok = commit_digest_cas(&db, "dev:1", "ino:1", "b:1", 1, 1, &"a".repeat(64)).unwrap();
        assert!(!old_ok);
        let cur_ok = commit_digest_cas(&db, "dev:1", "ino:1", "b:1", 2, 2, &"b".repeat(64)).unwrap();
        assert!(cur_ok);
    }
}
