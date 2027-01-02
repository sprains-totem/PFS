use pfs_catalog::{map_sql_err, CatalogDb};
use pfs_model::{
    new_uuid, normalize_name_key, now_ms, ErrorCode, FsSupport, PfsError, PfsResult,
};
use rusqlite::{params, OptionalExtension};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FileIdentity {
    pub volume_scope: String,
    pub file_id: String,
    pub incarnation: String,
    pub size_bytes: u64,
    pub mtime_ns: i64,
    pub nlink: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FsCapabilityProbe {
    pub root: String,
    pub hardlink: FsSupport,
    pub reverse_lookup: FsSupport,
    pub notes: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScanSummary {
    pub source_id: String,
    pub scan_rev: i64,
    pub files_seen: usize,
    pub unique_inodes: usize,
    pub skipped_symlinks: usize,
    pub skipped_errors: usize,
    pub missing_marked: usize,
    pub complete: bool,
}

#[cfg(unix)]
pub fn read_file_identity(path: &Path) -> PfsResult<FileIdentity> {
    use std::os::unix::fs::MetadataExt;
    let meta = fs::symlink_metadata(path).map_err(|e| {
        PfsError::new(
            ErrorCode::SourceOffline,
            format!("stat failed: {}", e),
            "Verify source volume is mounted and readable.",
        )
    })?;
    let dev = meta.dev();
    let ino = meta.ino();
    let mtime_ns = (meta.mtime() as i64)
        .saturating_mul(1_000_000_000)
        .saturating_add(meta.mtime_nsec() as i64);
    // Do NOT use ctime for incarnation: creating a hardlink or chmod updates ctime on POSIX!
    // Use birth time when available, otherwise a stable token per (volume_scope, file_id).
    let incarnation = meta
        .created()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| format!("bt:{}", d.as_nanos()))
        .unwrap_or_else(|| "stable".to_string());
    Ok(FileIdentity {
        volume_scope: format!("dev:{}", dev),
        file_id: format!("ino:{}", ino),
        incarnation,
        size_bytes: meta.len(),
        mtime_ns,
        nlink: meta.nlink(),
    })
}

#[cfg(not(unix))]
pub fn read_file_identity(path: &Path) -> PfsResult<FileIdentity> {
    let meta = fs::symlink_metadata(path).map_err(|e| {
        PfsError::new(ErrorCode::SourceOffline, e.to_string(), "Verify source availability.")
    })?;
    let mtime_ns = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_nanos() as i64)
        .unwrap_or(0);
    let path_hash = pfs_model::sha256_hex(path.to_string_lossy().as_bytes());
    let incarnation = meta
        .created()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| format!("bt:{}", d.as_nanos()))
        .unwrap_or_else(|| "stable".to_string());
    Ok(FileIdentity {
        volume_scope: "non-unix-default".into(),
        file_id: format!("path:{}", &path_hash[..32]),
        incarnation,
        size_bytes: meta.len(),
        mtime_ns,
        nlink: 1,
    })
}

/// Probe filesystem capabilities strictly inside an isolated test directory (never touches user files, §6.4).
pub fn probe_fs_capabilities(isolated_test_dir: &Path, allow_probe_write: bool) -> FsCapabilityProbe {
    if !isolated_test_dir.exists() {
        return FsCapabilityProbe {
            root: isolated_test_dir.to_string_lossy().into(),
            hardlink: FsSupport::Unavailable,
            reverse_lookup: FsSupport::Unavailable,
            notes: "directory absent".into(),
        };
    }
    if !allow_probe_write {
        return FsCapabilityProbe {
            root: isolated_test_dir.to_string_lossy().into(),
            hardlink: FsSupport::Untested,
            reverse_lookup: FsSupport::Unavailable,
            notes: "write probe not authorized; read-only scan only".into(),
        };
    }
    let a = isolated_test_dir.join(format!(".pfs-hl-a-{}", new_uuid()));
    let b = isolated_test_dir.join(format!(".pfs-hl-b-{}", new_uuid()));
    let hl_ok = fs::write(&a, b"probe").is_ok() && fs::hard_link(&a, &b).is_ok();
    let _ = fs::remove_file(&a);
    let _ = fs::remove_file(&b);
    FsCapabilityProbe {
        root: isolated_test_dir.to_string_lossy().into(),
        hardlink: if hl_ok { FsSupport::Supported } else { FsSupport::Unavailable },
        reverse_lookup: FsSupport::Unavailable,
        notes: "ext4/posix requires authorized-root traversal grouped by (volume_scope, file_id)".into(),
    }
}

/// Read-only in-place source scan (0 writes to source directory, §1.3, §4.3, P0).
/// Uses `origin_id` per directory entry (NOT inode!) so multiple hardlinks do not overwrite each other (§10).
/// Marks unseen items as `missing` ONLY if the entire scan completes with zero errors.
pub fn attach_and_scan_readonly(
    db: &mut CatalogDb,
    space_id: &str,
    source_id: &str,
    root: &Path,
) -> PfsResult<ScanSummary> {
    if fs::symlink_metadata(root).is_err() || !root.exists() {
        db.conn()
            .execute(
                "INSERT INTO sources (source_id, space_id, kind, display_name, grant_ref, status, scan_rev)
                 VALUES (?1, ?2, 'local_readonly', ?3, ?4, 'offline', 0)
                 ON CONFLICT(source_id) DO UPDATE SET status='offline'",
                params![source_id, space_id, root.file_name().unwrap_or_default().to_string_lossy(), root.to_string_lossy()],
            )
            .map_err(map_sql_err)?;
        return Err(PfsError::new(
            ErrorCode::SourceOffline,
            "source directory is offline",
            "Reconnect drive or re-authorize root.",
        ));
    }

    let scan_rev = db.next_counter("local_scan_rev")?;
    let root_entry_id = format!("root-{}", source_id);
    db.ensure_namespace_root(
        space_id,
        source_id,
        &root_entry_id,
        &root.file_name().unwrap_or_default().to_string_lossy(),
        "observed",
    )?;
    db.conn()
        .execute(
            "INSERT INTO sources (source_id, space_id, kind, display_name, grant_ref, status, scan_rev)
             VALUES (?1, ?2, 'local_readonly', ?3, ?4, 'scanning', ?5)
             ON CONFLICT(source_id) DO UPDATE SET status='scanning', scan_rev=?5",
            params![source_id, space_id, root.file_name().unwrap_or_default().to_string_lossy(), root.to_string_lossy(), scan_rev],
        )
        .map_err(map_sql_err)?;

    let mut stack: Vec<(PathBuf, String)> = vec![(root.to_path_buf(), root_entry_id.clone())];
    let mut files_seen = 0usize;
    let mut skipped_symlinks = 0usize;
    let mut skipped_errors = 0usize;
    let mut unique_inodes: BTreeSet<(String, String, String)> = BTreeSet::new();

    // Collect metadata first (zero DB locks held during filesystem traversal), then commit in ONE fast transaction!
    struct DiscoveredFile {
        rel_path: String,
        name: String,
        kind: String,
        parent_entry_id: String,
        ident: FileIdentity,
    }
    struct DiscoveredDir {
        entry_id: String,
        parent_entry_id: String,
        name: String,
    }
    let mut dirs = Vec::new();
    let mut files = Vec::new();

    while let Some((dir_path, parent_entry_id)) = stack.pop() {
        let rd = match fs::read_dir(&dir_path) {
            Ok(r) => r,
            Err(_) => {
                skipped_errors += 1;
                continue;
            }
        };
        for item in rd {
            let entry = match item {
                Ok(e) => e,
                Err(_) => {
                    skipped_errors += 1;
                    continue;
                }
            };
            let path = entry.path();
            let meta = match fs::symlink_metadata(&path) {
                Ok(m) => m,
                Err(_) => {
                    skipped_errors += 1;
                    continue;
                }
            };
            if meta.file_type().is_symlink() {
                skipped_symlinks += 1;
                continue;
            }
            let name = entry.file_name().to_string_lossy().to_string();
            let rel_path = path
                .strip_prefix(root)
                .unwrap_or(&path)
                .to_string_lossy()
                .replace('\\', "/");

            if meta.is_dir() {
                let dir_eid = format!(
                    "dir-{}-{}",
                    source_id,
                    &pfs_model::sha256_hex(rel_path.as_bytes())[..32]
                );
                dirs.push(DiscoveredDir {
                    entry_id: dir_eid.clone(),
                    parent_entry_id: parent_entry_id.clone(),
                    name,
                });
                stack.push((path, dir_eid));
            } else if meta.is_file() {
                match read_file_identity(&path) {
                    Ok(ident) => {
                        files_seen += 1;
                        unique_inodes.insert((ident.volume_scope.clone(), ident.file_id.clone(), ident.incarnation.clone()));
                        files.push(DiscoveredFile {
                            rel_path,
                            kind: classify_kind(&name).into(),
                            name,
                            parent_entry_id: parent_entry_id.clone(),
                            ident,
                        });
                    }
                    Err(_) => skipped_errors += 1,
                }
            } else {
                skipped_symlinks += 1;
            }
        }
    }

    let tx = db.conn_mut().transaction().map_err(map_sql_err)?;
    let mut missing_marked = 0usize;
    let mut skipped_dirs: BTreeSet<String> = BTreeSet::new();
    {
        let mut dir_stmt = tx
            .prepare_cached(
                "INSERT INTO entries (entry_id, space_id, parent_entry_id, asset_id, name, entry_kind, name_rev, parent_rev, lifecycle, namespace_id, name_key, origin)
                 VALUES (?1, ?2, ?3, NULL, ?4, 'dir', 0, 0, 'active', ?5, ?6, 'observed')
                 ON CONFLICT(entry_id) DO NOTHING",
            )
            .map_err(map_sql_err)?;
        for d in dirs {
            if skipped_dirs.contains(&d.parent_entry_id) {
                skipped_dirs.insert(d.entry_id);
                skipped_errors += 1;
                continue;
            }
            if let Err(rusqlite::Error::SqliteFailure(ffi, _)) = dir_stmt.execute(params![
                d.entry_id,
                space_id,
                d.parent_entry_id,
                d.name,
                source_id,
                normalize_name_key(&d.name)
            ]) {
                if ffi.code == rusqlite::ErrorCode::ConstraintViolation {
                    // Case/NFC collision on case-sensitive FS: skip instead of aborting whole scan.
                    skipped_dirs.insert(d.entry_id);
                    skipped_errors += 1;
                    continue;
                }
                return Err(map_sql_err(rusqlite::Error::SqliteFailure(ffi, None)));
            }
        }

        let mut find_asset_by_inode = tx
            .prepare_cached(
                "SELECT e.asset_id FROM local_bindings b JOIN entries e ON e.entry_id = b.entry_id
                 WHERE b.volume_scope=?1 AND b.file_id=?2 AND b.incarnation=?3 AND e.asset_id IS NOT NULL
                 LIMIT 1",
            )
            .map_err(map_sql_err)?;
        let mut find_prev_binding = tx
            .prepare_cached(
                "SELECT b.volume_scope, b.file_id, b.incarnation, e.asset_id
                 FROM local_bindings b JOIN entries e ON e.entry_id = b.entry_id
                 WHERE b.entry_id=?1",
            )
            .map_err(map_sql_err)?;
        let mut find_prev_obs_by_file = tx
            .prepare_cached(
                "SELECT size_bytes, mtime_ns FROM source_observations
                 WHERE source_id=?1 AND file_id=?2 AND incarnation=?3
                 ORDER BY observed_scan_rev DESC LIMIT 1",
            )
            .map_err(map_sql_err)?;
        let mut ins_asset = tx
            .prepare_cached(
                "INSERT INTO assets (asset_id, space_id, kind, lifecycle, display_name, current_rev_id, created_seq, changed_seq)
                 VALUES (?1, ?2, ?3, 'active', ?4, NULL, ?5, ?5)",
            )
            .map_err(map_sql_err)?;
        let mut ins_obs = tx
            .prepare_cached(
                "INSERT INTO source_observations
                 (source_id, origin_id, incarnation, asset_id, parent_origin_id, relative_path, name, kind, size_bytes, mtime_ns, file_id, content_state, observed_scan_rev)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, 'observed', ?12)
                 ON CONFLICT(source_id, origin_id, incarnation) DO UPDATE SET
                   asset_id=?4, relative_path=?6, name=?7, size_bytes=?9, mtime_ns=?10, file_id=?11, content_state='observed', observed_scan_rev=?12",
            )
            .map_err(map_sql_err)?;
        let mut ins_entry = tx
            .prepare_cached(
                "INSERT INTO entries (entry_id, space_id, parent_entry_id, asset_id, name, entry_kind, name_rev, parent_rev, lifecycle, namespace_id, name_key, origin)
                 VALUES (?1, ?2, ?3, ?4, ?5, 'file', 0, 0, 'active', ?6, ?7, 'observed')
                 ON CONFLICT(entry_id) DO UPDATE SET parent_entry_id=?3, asset_id=?4, name=?5, name_key=?7, lifecycle='active'",
            )
            .map_err(map_sql_err)?;
        let mut ins_binding = tx
            .prepare_cached(
                "INSERT INTO local_bindings (entry_id, volume_scope, file_id, incarnation, observed_seq, availability)
                 VALUES (?1, ?2, ?3, ?4, ?5, 'online')
                 ON CONFLICT(entry_id) DO UPDATE SET volume_scope=?2, file_id=?3, incarnation=?4, observed_seq=?5, availability='online'",
            )
            .map_err(map_sql_err)?;
        let mut ins_split = tx
            .prepare_cached(
                "INSERT INTO link_splits (split_id, asset_id, entry_id, before_ref, after_ref, evidence_json, decision, state, progress_json)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, NULL, 'pending_review', '{\"updated_entries\":[],\"disk_applied\":false}')",
            )
            .map_err(map_sql_err)?;
        let mut ins_digest = tx
            .prepare_cached(
                "INSERT INTO file_digests (volume_scope, file_id, incarnation, scan_gen, content_rev, size_bytes, plain_sha256, verified_at_ms, state)
                 VALUES (?1, ?2, ?3, ?4, 1, ?5, NULL, NULL, 'pending')
                 ON CONFLICT(volume_scope, file_id, incarnation) DO UPDATE SET
                   scan_gen=?4,
                   content_rev = CASE WHEN (size_bytes != ?5 OR ?6 != 0) THEN content_rev + 1 ELSE content_rev END,
                   plain_sha256 = CASE WHEN (size_bytes != ?5 OR ?6 != 0) THEN NULL ELSE plain_sha256 END,
                   verified_at_ms = CASE WHEN (size_bytes != ?5 OR ?6 != 0) THEN NULL ELSE verified_at_ms END,
                   state = CASE WHEN (size_bytes != ?5 OR ?6 != 0) THEN 'pending' ELSE state END,
                   size_bytes=?5",
            )
            .map_err(map_sql_err)?;
        let mut ins_search = tx
            .prepare_cached(
                "INSERT INTO search_docs (asset_id, space_id, title, body, bigrams)
                 VALUES (?1, ?2, ?3, ?4, ?5)
                 ON CONFLICT(asset_id) DO UPDATE SET space_id=?2, title=?3, body=?4, bigrams=?5",
            )
            .map_err(map_sql_err)?;
        let mut del_fts = tx
            .prepare_cached("DELETE FROM search_fts WHERE asset_id=?1")
            .map_err(map_sql_err)?;
        let mut ins_fts = tx
            .prepare_cached(
                "INSERT INTO search_fts (asset_id, title, body, bigrams) VALUES (?1, ?2, ?3, ?4)",
            )
            .map_err(map_sql_err)?;

        let mut upd_obs_rev = tx
            .prepare_cached(
                "UPDATE source_observations SET observed_scan_rev=?4, content_state='observed'
                 WHERE source_id=?1 AND origin_id=?2 AND incarnation=?3",
            )
            .map_err(map_sql_err)?;
        let mut upd_binding_seq = tx
            .prepare_cached(
                "UPDATE local_bindings SET observed_seq=?2, availability='online'
                 WHERE entry_id=?1",
            )
            .map_err(map_sql_err)?;
        let mut find_prev_entry = tx
            .prepare_cached(
                "SELECT e.parent_entry_id, e.name, e.lifecycle, b.volume_scope, b.file_id, b.incarnation, e.asset_id, o.size_bytes, o.mtime_ns, o.content_state
                 FROM entries e
                 JOIN local_bindings b ON b.entry_id = e.entry_id
                 LEFT JOIN source_observations o ON o.source_id=?2 AND o.origin_id=?3 AND o.incarnation=b.incarnation
                 WHERE e.entry_id=?1",
            )
            .map_err(map_sql_err)?;

        for f in files {
            if skipped_dirs.contains(&f.parent_entry_id) {
                skipped_errors += 1;
                continue;
            }
            let origin_id = format!(
                "orig-{}-{}",
                source_id,
                &pfs_model::sha256_hex(f.rel_path.as_bytes())[..32]
            );
            let entry_id = format!("ent-{}", origin_id);

            // Fast path for unchanged incremental rescan: skip SAVEPOINT & 5 write statements.
            // Never skip a previously 'missing' observation so reappearing identical files recover cleanly.
            let prev_entry: Option<(Option<String>, String, String, String, String, Option<String>, Option<String>, Option<i64>, Option<i64>, Option<String>)> =
                find_prev_entry
                    .query_row(params![entry_id, source_id, origin_id], |r| {
                        Ok((
                            r.get(0)?,
                            r.get(1)?,
                            r.get(2)?,
                            r.get(3)?,
                            r.get(4)?,
                            r.get(5)?,
                            r.get(6)?,
                            r.get(7)?,
                            r.get(8)?,
                            r.get(9)?,
                        ))
                    })
                    .optional()
                    .map_err(map_sql_err)?;

            if let Some((ref pe, ref pname, ref plife, ref pvol, ref pfid, ref pinc, ref paid, psz, pmt, ref pstate)) = prev_entry {
                if paid.is_some()
                    && plife == "active"
                    && pstate.as_deref() == Some("observed")
                    && pe.as_deref() == Some(f.parent_entry_id.as_str())
                    && pname == &f.name
                    && pvol == &f.ident.volume_scope
                    && pfid == &f.ident.file_id
                    && pinc.as_deref() == Some(f.ident.incarnation.as_str())
                    && psz == Some(f.ident.size_bytes as i64)
                    && pmt == Some(f.ident.mtime_ns)
                {
                    upd_obs_rev
                        .execute(params![source_id, origin_id, f.ident.incarnation, scan_rev])
                        .map_err(map_sql_err)?;
                    upd_binding_seq
                        .execute(params![entry_id, scan_rev])
                        .map_err(map_sql_err)?;
                    continue;
                }
            }

            // Detect replaced inode at the same entry path (§8.5) instead of silently overwriting binding!
            let prev_binding: Option<(String, String, Option<String>, Option<String>)> = find_prev_binding
                .query_row(params![entry_id], |r| {
                    Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
                })
                .optional()
                .map_err(map_sql_err)?;

            // Check previous observation for same-size content edit (mtime change)!
            let prev_obs: Option<(Option<i64>, Option<i64>)> = find_prev_obs_by_file
                .query_row(
                    params![source_id, f.ident.file_id, f.ident.incarnation],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()
                .map_err(map_sql_err)?;
            let content_changed = match prev_obs {
                Some((Some(psz), Some(pmt))) => {
                    psz != (f.ident.size_bytes as i64) || pmt != f.ident.mtime_ns
                }
                _ => false,
            };

            // Re-use asset_id if same (volume_scope, file_id, incarnation) was already observed (hardlinks share Asset!)
            let existing_asset: Option<String> = find_asset_by_inode
                .query_row(
                    params![f.ident.volume_scope, f.ident.file_id, f.ident.incarnation],
                    |r| r.get(0),
                )
                .optional()
                .map_err(map_sql_err)?;
            let is_new_asset = existing_asset.is_none();
            let asset_id = match existing_asset {
                Some(a) => a,
                None => new_uuid(),
            };

            // Probe entries insert with SAVEPOINT so a name_key collision rolls back only this file.
            tx.execute_batch("SAVEPOINT sp_scan_file").map_err(map_sql_err)?;
            if is_new_asset {
                if let Err(e) = ins_asset.execute(params![asset_id, space_id, f.kind, f.name, scan_rev]) {
                    tx.execute_batch("ROLLBACK TO sp_scan_file; RELEASE sp_scan_file;").map_err(map_sql_err)?;
                    return Err(map_sql_err(e));
                }
            }
            match ins_entry.execute(params![
                entry_id,
                space_id,
                f.parent_entry_id,
                asset_id,
                f.name,
                source_id,
                normalize_name_key(&f.name),
            ]) {
                Ok(_) => {
                    tx.execute_batch("RELEASE sp_scan_file").map_err(map_sql_err)?;
                }
                Err(rusqlite::Error::SqliteFailure(ffi, _))
                    if ffi.code == rusqlite::ErrorCode::ConstraintViolation =>
                {
                    tx.execute_batch("ROLLBACK TO sp_scan_file; RELEASE sp_scan_file;").map_err(map_sql_err)?;
                    skipped_errors += 1;
                    continue;
                }
                Err(e) => {
                    tx.execute_batch("ROLLBACK TO sp_scan_file; RELEASE sp_scan_file;").map_err(map_sql_err)?;
                    return Err(map_sql_err(e));
                }
            }

            if is_new_asset {
                let bg = pfs_model::chinese_bigrams(&format!("{} {}", f.name, f.rel_path));
                ins_search
                    .execute(params![asset_id, space_id, f.name, f.rel_path, bg])
                    .map_err(map_sql_err)?;
                del_fts.execute(params![asset_id]).map_err(map_sql_err)?;
                ins_fts
                    .execute(params![asset_id, f.name, f.rel_path, bg])
                    .map_err(map_sql_err)?;
            }

            if let Some((old_vol, old_fid, _old_inc, old_aid)) = prev_binding {
                if old_vol != f.ident.volume_scope || old_fid != f.ident.file_id {
                    let ev = serde_json::json!({
                        "kind": "temp_replace_split",
                        "before_volume_scope": old_vol,
                        "before_file_id": old_fid,
                        "after_volume_scope": f.ident.volume_scope,
                        "after_file_id": f.ident.file_id,
                        "rel_path": f.rel_path,
                    })
                    .to_string();
                    ins_split
                        .execute(params![
                            new_uuid(),
                            old_aid.unwrap_or_else(|| asset_id.clone()),
                            entry_id,
                            old_fid,
                            f.ident.file_id,
                            ev,
                        ])
                        .map_err(map_sql_err)?;
                }
            }

            ins_obs
                .execute(params![
                    source_id,
                    origin_id,
                    f.ident.incarnation,
                    asset_id,
                    f.parent_entry_id,
                    f.rel_path,
                    f.name,
                    f.kind,
                    f.ident.size_bytes as i64,
                    f.ident.mtime_ns,
                    f.ident.file_id,
                    scan_rev,
                ])
                .map_err(map_sql_err)?;
            ins_binding
                .execute(params![
                    entry_id,
                    f.ident.volume_scope,
                    f.ident.file_id,
                    f.ident.incarnation,
                    scan_rev,
                ])
                .map_err(map_sql_err)?;
            ins_digest
                .execute(params![
                    f.ident.volume_scope,
                    f.ident.file_id,
                    f.ident.incarnation,
                    scan_rev,
                    f.ident.size_bytes as i64,
                    if content_changed { 1i64 } else { 0i64 },
                ])
                .map_err(map_sql_err)?;
        }

        let complete = skipped_errors == 0;
        if complete {
            missing_marked = tx
                .execute(
                    "UPDATE source_observations SET content_state='missing'
                     WHERE source_id=?1 AND observed_scan_rev < ?2 AND content_state='observed'",
                    params![source_id, scan_rev],
                )
                .map_err(map_sql_err)?;
            tx.execute(
                "UPDATE local_bindings SET availability='missing'
                 WHERE observed_seq < ?2
                   AND availability='online'
                   AND entry_id IN (SELECT entry_id FROM entries WHERE namespace_id=?1 AND origin='observed')",
                params![source_id, scan_rev],
            )
            .map_err(map_sql_err)?;
            tx.execute(
                "UPDATE sources SET status='online', last_complete_scan_ms=?2 WHERE source_id=?1",
                params![source_id, now_ms()],
            )
            .map_err(map_sql_err)?;
        } else {
            tx.execute(
                "UPDATE sources SET status='incomplete' WHERE source_id=?1",
                params![source_id],
            )
            .map_err(map_sql_err)?;
        }
    }
    let complete = skipped_errors == 0;
    tx.commit().map_err(map_sql_err)?;

    Ok(ScanSummary {
        source_id: source_id.into(),
        scan_rev,
        files_seen,
        unique_inodes: unique_inodes.len(),
        skipped_symlinks,
        skipped_errors,
        missing_marked,
        complete,
    })
}

fn classify_kind(name: &str) -> &'static str {
    let ext = Path::new(name)
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    match ext.as_str() {
        "jpg" | "jpeg" | "png" | "heic" | "webp" | "gif" | "raw" | "dng" | "tif" | "tiff" | "avif" | "bmp" => "image",
        "mp4" | "mov" | "mkv" | "avi" | "webm" => "video",
        "mp3" | "flac" | "wav" | "m4a" | "ogg" => "audio",
        "pdf" | "doc" | "docx" | "txt" | "md" | "xlsx" | "csv" => "document",
        _ => "file",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn hardlink_keeps_asset_and_same_size_edit_resets_digest_and_fts_populated() {
        let tmp = tempdir().unwrap();
        let dir = tmp.path().join("src");
        fs::create_dir_all(&dir).unwrap();
        let f1 = dir.join("杭州发票.pdf");
        fs::write(&f1, b"AAAA").unwrap();

        let mut db = CatalogDb::open_in_memory().unwrap();
        db.ensure_space("sp1", None).unwrap();
        let s1 = attach_and_scan_readonly(&mut db, "sp1", "s1", &dir).unwrap();
        assert!(s1.complete);
        assert_eq!(s1.files_seen, 1);

        // Immediately searchable via FTS5!
        let fts_count: i64 = db
            .conn()
            .query_row("SELECT count(*) FROM search_fts WHERE search_fts MATCH '\"杭州\"'", [], |r| r.get(0))
            .unwrap();
        assert_eq!(fts_count, 1);

        // Mark digest verified
        let ident = read_file_identity(&f1).unwrap();
        db.conn()
            .execute(
                "UPDATE file_digests SET plain_sha256=?4, verified_at_ms=1, state='verified'
                 WHERE volume_scope=?1 AND file_id=?2 AND incarnation=?3",
                params![ident.volume_scope, ident.file_id, ident.incarnation, "a".repeat(64)],
            )
            .unwrap();

        // Add hardlink -> ctime changes, birth/mtime/size do not -> same asset_id, digest stays verified!
        fs::hard_link(&f1, dir.join("link2.pdf")).unwrap();
        let s2 = attach_and_scan_readonly(&mut db, "sp1", "s1", &dir).unwrap();
        assert_eq!(s2.files_seen, 2);
        assert_eq!(s2.unique_inodes, 1);
        let asset_count: i64 = db.conn().query_row("SELECT count(*) FROM assets", [], |r| r.get(0)).unwrap();
        assert_eq!(asset_count, 1);
        let dstate: String = db
            .conn()
            .query_row("SELECT state FROM file_digests LIMIT 1", [], |r| r.get(0))
            .unwrap();
        assert_eq!(dstate, "verified");

        // Same-size edit with distinct mtime resets digest to pending!
        std::thread::sleep(std::time::Duration::from_millis(20));
        fs::write(&f1, b"BBBB").unwrap();
        let _s3 = attach_and_scan_readonly(&mut db, "sp1", "s1", &dir).unwrap();
        let dstate_after: String = db
            .conn()
            .query_row("SELECT state FROM file_digests LIMIT 1", [], |r| r.get(0))
            .unwrap();
        assert_eq!(dstate_after, "pending");
    }

    #[test]
    fn reappearing_missing_file_resets_to_observed_and_online() {
        let tmp = tempdir().unwrap();
        let dir = tmp.path().join("src");
        let away = tmp.path().join("away.txt");
        fs::create_dir_all(&dir).unwrap();
        let f = dir.join("doc.txt");
        fs::write(&f, b"immutable-payload").unwrap();

        let mut db = CatalogDb::open_in_memory().unwrap();
        db.ensure_space("sp1", None).unwrap();
        attach_and_scan_readonly(&mut db, "sp1", "s1", &dir).unwrap();

        // Move file outside source root -> complete scan marks missing
        fs::rename(&f, &away).unwrap();
        let s_miss = attach_and_scan_readonly(&mut db, "sp1", "s1", &dir).unwrap();
        assert_eq!(s_miss.missing_marked, 1);
        let st_miss: String = db
            .conn()
            .query_row("SELECT content_state FROM source_observations LIMIT 1", [], |r| r.get(0))
            .unwrap();
        let av_miss: String = db
            .conn()
            .query_row("SELECT availability FROM local_bindings LIMIT 1", [], |r| r.get(0))
            .unwrap();
        assert_eq!(st_miss, "missing");
        assert_eq!(av_miss, "missing");

        // Move exact same inode/mtime/size back into source root -> must recover to observed/online!
        fs::rename(&away, &f).unwrap();
        let s_back = attach_and_scan_readonly(&mut db, "sp1", "s1", &dir).unwrap();
        assert_eq!(s_back.files_seen, 1);
        let st_back: String = db
            .conn()
            .query_row("SELECT content_state FROM source_observations LIMIT 1", [], |r| r.get(0))
            .unwrap();
        let av_back: String = db
            .conn()
            .query_row("SELECT availability FROM local_bindings LIMIT 1", [], |r| r.get(0))
            .unwrap();
        assert_eq!(st_back, "observed");
        assert_eq!(av_back, "online");
    }
}
