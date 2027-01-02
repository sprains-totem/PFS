//! Multi-layer personal file history capture, layer-selective restore, and standalone
//! plain-directory export (TDD v2.5 §9.4, N06, N08).
//! NEVER hardlinks a mutable live working file as a historical backup!

use pfs_catalog::{map_sql_err, CatalogDb};
use pfs_model::{
    new_uuid, now_ms, sha256_hex, ErrorCode, HistoryLayer, PfsError, PfsResult,
};
use rusqlite::{params, OptionalExtension};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::Read;
use std::path::{Component, Path, PathBuf};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ContentManifestItem {
    pub asset_id: String,
    pub rel_path: String,
    pub sha256: String,
    pub size_bytes: u64,
    pub store_rel_path: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PlacementManifestItem {
    pub entry_id: String,
    pub asset_id: String,
    pub rel_path: String,
    pub file_group_key: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HistoryPointReport {
    pub point_id: String,
    pub layers_captured: Vec<String>,
    pub content_count: usize,
    pub placement_count: usize,
    pub semantic_count: usize,
}

fn safe_rel_join(base: &Path, rel: &str) -> PfsResult<PathBuf> {
    if rel.is_empty() || rel.starts_with('/') || rel.starts_with('\\') || rel.contains('\0') {
        return Err(PfsError::invalid(format!("unsafe relative path '{}'", rel)));
    }
    let p = Path::new(rel);
    for c in p.components() {
        if !matches!(c, Component::Normal(_)) {
            return Err(PfsError::invalid(format!("path traversal rejected: '{}'", rel)));
        }
    }
    Ok(base.join(p))
}

fn stream_copy_and_hash(src: &Path, tmp_dst: &Path) -> PfsResult<(String, u64)> {
    use std::io::Write;
    let mut reader = File::open(src).map_err(io_err)?;
    let mut writer = File::create(tmp_dst).map_err(io_err)?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 65_536];
    let mut total = 0u64;
    loop {
        let n = reader.read(&mut buf).map_err(io_err)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        writer.write_all(&buf[..n]).map_err(io_err)?;
        total += n as u64;
    }
    writer.sync_all().map_err(io_err)?;
    Ok((hex::encode(hasher.finalize()), total))
}

fn read_verified_manifest(db: &CatalogDb, point_id: &str, root_id: &str, layer: &str) -> PfsResult<Vec<u8>> {
    let (mref, expected_digest): (String, Option<String>) = db
        .conn()
        .query_row(
            "SELECT manifest_ref, manifest_digest FROM history_layers
             WHERE point_id=?1 AND root_id=?2 AND layer=?3",
            params![point_id, root_id, layer],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .map_err(map_sql_err)?;
    let raw = fs::read(&mref).map_err(io_err)?;
    let Some(exp) = expected_digest else {
        return Err(PfsError::integrity(format!("missing manifest_digest for layer '{}'", layer)));
    };
    if sha256_hex(&raw) != exp {
        return Err(PfsError::integrity(format!("manifest digest mismatch for layer '{}'", layer)));
    }
    Ok(raw)
}

/// Capture an independent immutable copy (never hardlinked to the mutable source!) for selected layers.
pub fn capture_history_point(
    db: &CatalogDb,
    history_store_dir: &Path,
    root_id: &str,
    source_root: &Path,
    rel_files: &[(String, String, String)], // (asset_id, entry_id, rel_path)
    layers: &[HistoryLayer],
    parent_point_id: Option<&str>,
    pinned: bool,
) -> PfsResult<HistoryPointReport> {
    let point_id = new_uuid();
    let started = now_ms();
    let objects_dir = history_store_dir.join("objects");
    let manifests_dir = history_store_dir.join("manifests").join(&point_id);
    fs::create_dir_all(&objects_dir).map_err(io_err)?;
    fs::create_dir_all(&manifests_dir).map_err(io_err)?;

    let scope_json = serde_json::json!({ "root_id": root_id }).to_string();
    db.conn()
        .execute(
            "INSERT INTO history_points (point_id, parent_point_id, started_at_ms, finished_at_ms, scope_json, consistency, state, pinned)
             VALUES (?1, ?2, ?3, NULL, ?4, 'single_root_best_effort', 'running', ?5)",
            params![point_id, parent_point_id, started, scope_json, pinned as i64],
        )
        .map_err(map_sql_err)?;

    let res = capture_history_point_inner(
        db,
        history_store_dir,
        &objects_dir,
        &manifests_dir,
        &point_id,
        root_id,
        source_root,
        rel_files,
        layers,
    );
    match res {
        Ok(report) => {
            db.conn()
                .execute(
                    "UPDATE history_points SET finished_at_ms=?2, state='verified' WHERE point_id=?1",
                    params![point_id, now_ms()],
                )
                .map_err(map_sql_err)?;
            Ok(report)
        }
        Err(e) => {
            let _ = db.conn().execute(
                "UPDATE history_points SET finished_at_ms=?2, state='failed' WHERE point_id=?1",
                params![point_id, now_ms()],
            );
            Err(e)
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn capture_history_point_inner(
    db: &CatalogDb,
    _history_store_dir: &Path,
    objects_dir: &Path,
    manifests_dir: &Path,
    point_id: &str,
    root_id: &str,
    source_root: &Path,
    rel_files: &[(String, String, String)],
    layers: &[HistoryLayer],
) -> PfsResult<HistoryPointReport> {
    let mut content_count = 0usize;
    let mut placement_count = 0usize;
    let mut semantic_count = 0usize;
    let mut captured_layers = Vec::new();
    let cutoff_seq = db.current_counter("change_seq")?;

    if layers.contains(&HistoryLayer::Content) {
        let mut items = Vec::new();
        for (aid, _eid, rel) in rel_files {
            let src = safe_rel_join(source_root, rel)?;
            let tmp_stage = objects_dir.join(format!("stage-{}.tmp", new_uuid()));
            let (digest, size_bytes) = match stream_copy_and_hash(&src, &tmp_stage) {
                Ok(v) => v,
                Err(e) => {
                    let _ = fs::remove_file(&tmp_stage);
                    return Err(e);
                }
            };
            let obj_rel = format!("{}/{}.obj", &digest[..2], digest);
            let obj_path = objects_dir.join(&obj_rel);
            if obj_path.exists() {
                let _ = fs::remove_file(&tmp_stage);
            } else {
                if let Some(p) = obj_path.parent() {
                    fs::create_dir_all(p).map_err(io_err)?;
                }
                if let Ok(mut perms) = fs::metadata(&tmp_stage).map(|m| m.permissions()) {
                    perms.set_readonly(true);
                    let _ = fs::set_permissions(&tmp_stage, perms);
                }
                fs::rename(&tmp_stage, &obj_path).map_err(io_err)?;
            }
            items.push(ContentManifestItem {
                asset_id: aid.clone(),
                rel_path: rel.clone(),
                sha256: digest,
                size_bytes,
                store_rel_path: format!("objects/{}", obj_rel),
            });
        }
        content_count = items.len();
        let json = serde_json::to_vec_pretty(&items)
            .map_err(|e| PfsError::new(ErrorCode::InternalError, e.to_string(), "Serialize content manifest."))?;
        let mpath = manifests_dir.join("content.json");
        fs::write(&mpath, &json).map_err(io_err)?;
        db.conn()
            .execute(
                "INSERT INTO history_layers (point_id, root_id, layer, state, backend, manifest_ref, manifest_digest, cutoff_seq, captured_at_ms)
                 VALUES (?1, ?2, 'content', 'verified', 'independent_copy', ?3, ?4, ?5, ?6)",
                params![point_id, root_id, mpath.to_string_lossy(), sha256_hex(&json), cutoff_seq, now_ms()],
            )
            .map_err(map_sql_err)?;
        captured_layers.push("content".into());
    }

    if layers.contains(&HistoryLayer::Placement) {
        let mut items = Vec::with_capacity(rel_files.len());
        let mut bstmt = db
            .conn()
            .prepare_cached(
                "SELECT volume_scope, file_id, incarnation FROM local_bindings WHERE entry_id=?1",
            )
            .map_err(map_sql_err)?;
        for (aid, eid, rel) in rel_files {
            let _ = safe_rel_join(source_root, rel)?;
            let fg: Option<(String, String, Option<String>)> = bstmt
                .query_row(params![eid], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
                .optional()
                .map_err(map_sql_err)?;
            let file_group_key = match fg {
                Some((vs, fid, inc)) => format!("{}|{}|{}", vs, fid, inc.unwrap_or_default()),
                None => aid.clone(),
            };
            items.push(PlacementManifestItem {
                entry_id: eid.clone(),
                asset_id: aid.clone(),
                rel_path: rel.clone(),
                file_group_key,
            });
        }
        placement_count = items.len();
        let json = serde_json::to_vec_pretty(&items)
            .map_err(|e| PfsError::new(ErrorCode::InternalError, e.to_string(), "Serialize placement manifest."))?;
        let mpath = manifests_dir.join("placement.json");
        fs::write(&mpath, &json).map_err(io_err)?;
        db.conn()
            .execute(
                "INSERT INTO history_layers (point_id, root_id, layer, state, backend, manifest_ref, manifest_digest, cutoff_seq, captured_at_ms)
                 VALUES (?1, ?2, 'placement', 'verified', 'sqlite_manifest', ?3, ?4, ?5, ?6)",
                params![point_id, root_id, mpath.to_string_lossy(), sha256_hex(&json), cutoff_seq, now_ms()],
            )
            .map_err(map_sql_err)?;
        captured_layers.push("placement".into());
    }

    if layers.contains(&HistoryLayer::Semantic) {
        let asset_ids: Vec<String> = rel_files.iter().map(|(aid, _, _)| aid.clone()).collect();
        let space_id: Option<String> = db
            .conn()
            .query_row(
                "SELECT space_id FROM sources WHERE source_id=?1",
                params![root_id],
                |r| r.get(0),
            )
            .optional()
            .map_err(map_sql_err)?;

        let mut facts = Vec::new();
        {
            let mut stmt = db
                .conn()
                .prepare_cached(
                    "SELECT fact_id, asset_id, revision_id, field_key, value_type, value_json, source, override_state
                     FROM facts WHERE asset_id=?1 ORDER BY fact_id",
                )
                .map_err(map_sql_err)?;
            for aid in &asset_ids {
                let rows = stmt
                    .query_map(params![aid], |r| {
                        Ok(serde_json::json!({
                            "fact_id": r.get::<_, String>(0)?,
                            "asset_id": r.get::<_, String>(1)?,
                            "revision_id": r.get::<_, Option<String>>(2)?,
                            "field_key": r.get::<_, String>(3)?,
                            "value_type": r.get::<_, String>(4)?,
                            "value_json": r.get::<_, String>(5)?,
                            "source": r.get::<_, String>(6)?,
                            "override_state": r.get::<_, String>(7)?,
                        }))
                    })
                    .map_err(map_sql_err)?;
                for r in rows {
                    facts.push(r.map_err(map_sql_err)?);
                }
            }
        }

        let mut asset_revisions = Vec::new();
        let mut collection_members = Vec::new();
        let mut asset_labels = Vec::new();
        let mut entity_edges = Vec::new();
        {
            let mut rstmt = db
                .conn()
                .prepare_cached("SELECT rev_id, asset_id, blob_id, parent_rev_id, created_by, created_at_ms, state FROM asset_revisions WHERE asset_id=?1 ORDER BY rev_id")
                .map_err(map_sql_err)?;
            let mut mstmt = db
                .conn()
                .prepare_cached("SELECT collection_id, asset_id, present, changed_seq FROM collection_members WHERE asset_id=?1 ORDER BY collection_id")
                .map_err(map_sql_err)?;
            let mut lstmt = db
                .conn()
                .prepare_cached("SELECT asset_id, label_id, present, changed_seq FROM asset_labels WHERE asset_id=?1 ORDER BY label_id")
                .map_err(map_sql_err)?;
            let mut estmt = db
                .conn()
                .prepare_cached("SELECT edge_id, src_type, src_id, predicate, dst_type, dst_id, provenance, status, changed_seq FROM entity_edges WHERE (src_type='asset' AND src_id=?1) OR (dst_type='asset' AND dst_id=?1) ORDER BY edge_id")
                .map_err(map_sql_err)?;
            for aid in &asset_ids {
                for r in rstmt.query_map(params![aid], |r| Ok(serde_json::json!({"rev_id": r.get::<_, String>(0)?, "asset_id": r.get::<_, String>(1)?, "blob_id": r.get::<_, Option<String>>(2)?, "parent_rev_id": r.get::<_, Option<String>>(3)?, "created_by": r.get::<_, String>(4)?, "created_at_ms": r.get::<_, i64>(5)?, "state": r.get::<_, String>(6)?}))).map_err(map_sql_err)? {
                    asset_revisions.push(r.map_err(map_sql_err)?);
                }
                for r in mstmt.query_map(params![aid], |r| Ok(serde_json::json!({"collection_id": r.get::<_, String>(0)?, "asset_id": r.get::<_, String>(1)?, "present": r.get::<_, i64>(2)?, "changed_seq": r.get::<_, i64>(3)?}))).map_err(map_sql_err)? {
                    collection_members.push(r.map_err(map_sql_err)?);
                }
                for r in lstmt.query_map(params![aid], |r| Ok(serde_json::json!({"asset_id": r.get::<_, String>(0)?, "label_id": r.get::<_, String>(1)?, "present": r.get::<_, i64>(2)?, "changed_seq": r.get::<_, i64>(3)?}))).map_err(map_sql_err)? {
                    asset_labels.push(r.map_err(map_sql_err)?);
                }
                for r in estmt.query_map(params![aid], |r| Ok(serde_json::json!({"edge_id": r.get::<_, String>(0)?, "src_type": r.get::<_, String>(1)?, "src_id": r.get::<_, String>(2)?, "predicate": r.get::<_, String>(3)?, "dst_type": r.get::<_, String>(4)?, "dst_id": r.get::<_, String>(5)?, "provenance": r.get::<_, String>(6)?, "status": r.get::<_, String>(7)?, "changed_seq": r.get::<_, i64>(8)?}))).map_err(map_sql_err)? {
                    entity_edges.push(r.map_err(map_sql_err)?);
                }
            }
        }

        let mut collections = Vec::new();
        let mut labels = Vec::new();
        let mut views = Vec::new();
        let mut entities = Vec::new();
        if let Some(sp) = space_id.as_deref() {
            let mut cstmt = db.conn().prepare_cached("SELECT collection_id, name, kind, changed_seq FROM collections WHERE space_id=?1 ORDER BY collection_id").map_err(map_sql_err)?;
            for r in cstmt.query_map(params![sp], |r| Ok(serde_json::json!({"collection_id": r.get::<_, String>(0)?, "name": r.get::<_, String>(1)?, "kind": r.get::<_, String>(2)?, "changed_seq": r.get::<_, i64>(3)?}))).map_err(map_sql_err)? {
                collections.push(r.map_err(map_sql_err)?);
            }
            let mut lstmt = db.conn().prepare_cached("SELECT label_id, namespace, name, provenance, changed_seq FROM labels WHERE space_id=?1 ORDER BY label_id").map_err(map_sql_err)?;
            for r in lstmt.query_map(params![sp], |r| Ok(serde_json::json!({"label_id": r.get::<_, String>(0)?, "namespace": r.get::<_, String>(1)?, "name": r.get::<_, String>(2)?, "provenance": r.get::<_, String>(3)?, "changed_seq": r.get::<_, i64>(4)?}))).map_err(map_sql_err)? {
                labels.push(r.map_err(map_sql_err)?);
            }
            let mut vstmt = db.conn().prepare_cached("SELECT view_id, name, query_ast_json, rule_rev, scope, mode, changed_seq FROM views WHERE space_id=?1 ORDER BY view_id").map_err(map_sql_err)?;
            for r in vstmt.query_map(params![sp], |r| Ok(serde_json::json!({"view_id": r.get::<_, String>(0)?, "name": r.get::<_, String>(1)?, "query_ast_json": r.get::<_, String>(2)?, "rule_rev": r.get::<_, String>(3)?, "scope": r.get::<_, String>(4)?, "mode": r.get::<_, String>(5)?, "changed_seq": r.get::<_, i64>(6)?}))).map_err(map_sql_err)? {
                views.push(r.map_err(map_sql_err)?);
            }
        }
        {
            let mut estmt = db.conn().prepare_cached("SELECT entity_id, kind, display_name, redirect_id, changed_seq FROM entities ORDER BY entity_id").map_err(map_sql_err)?;
            for r in estmt.query_map([], |r| Ok(serde_json::json!({"entity_id": r.get::<_, String>(0)?, "kind": r.get::<_, String>(1)?, "display_name": r.get::<_, String>(2)?, "redirect_id": r.get::<_, Option<String>>(3)?, "changed_seq": r.get::<_, i64>(4)?}))).map_err(map_sql_err)? {
                entities.push(r.map_err(map_sql_err)?);
            }
        }

        semantic_count = facts.len() + collection_members.len() + asset_labels.len() + entity_edges.len();
        let bundle = serde_json::json!({
            "facts": facts,
            "asset_revisions": asset_revisions,
            "collections": collections,
            "collection_members": collection_members,
            "labels": labels,
            "asset_labels": asset_labels,
            "entities": entities,
            "entity_edges": entity_edges,
            "views": views,
        });
        let json = serde_json::to_vec_pretty(&bundle)
            .map_err(|e| PfsError::new(ErrorCode::InternalError, e.to_string(), "Serialize semantic manifest."))?;
        let mpath = manifests_dir.join("semantic.json");
        fs::write(&mpath, &json).map_err(io_err)?;
        db.conn()
            .execute(
                "INSERT INTO history_layers (point_id, root_id, layer, state, backend, manifest_ref, manifest_digest, cutoff_seq, captured_at_ms)
                 VALUES (?1, ?2, 'semantic', 'verified', 'sqlite_manifest', ?3, ?4, ?5, ?6)",
                params![point_id, root_id, mpath.to_string_lossy(), sha256_hex(&json), cutoff_seq, now_ms()],
            )
            .map_err(map_sql_err)?;
        captured_layers.push("semantic".into());
    }

    Ok(HistoryPointReport {
        point_id: point_id.to_string(),
        layers_captured: captured_layers,
        content_count,
        placement_count,
        semantic_count,
    })
}

/// Restore ONLY the selected layers to a new target directory (never mutates history store, N06).
pub fn restore_history_layers(
    db: &CatalogDb,
    history_store_dir: &Path,
    point_id: &str,
    root_id: &str,
    layers: &[HistoryLayer],
    dest_dir: &Path,
) -> PfsResult<serde_json::Value> {
    fs::create_dir_all(dest_dir).map_err(io_err)?;
    let mut restored_content = 0usize;
    let mut restored_placement = 0usize;
    let mut restored_semantic = 0usize;

    if layers.contains(&HistoryLayer::Content) {
        let raw = read_verified_manifest(db, point_id, root_id, "content")?;
        let items: Vec<ContentManifestItem> = serde_json::from_slice(&raw)
            .map_err(|e| PfsError::integrity(format!("corrupt content manifest: {}", e)))?;
        for item in items {
            let src = safe_rel_join(history_store_dir, &item.store_rel_path)?;
            let bytes = fs::read(&src).map_err(io_err)?;
            if sha256_hex(&bytes) != item.sha256 {
                return Err(PfsError::integrity("history object digest mismatch"));
            }
            let out = safe_rel_join(dest_dir, &item.rel_path)?;
            if let Some(p) = out.parent() {
                fs::create_dir_all(p).map_err(io_err)?;
            }
            // Write independent file (NEVER hardlink back into history store!)
            fs::write(&out, &bytes).map_err(io_err)?;
            restored_content += 1;
        }
    }

    if layers.contains(&HistoryLayer::Placement) {
        let raw = read_verified_manifest(db, point_id, root_id, "placement")?;
        let items: Vec<PlacementManifestItem> = serde_json::from_slice(&raw)
            .map_err(|e| PfsError::integrity(format!("corrupt placement manifest: {}", e)))?;
        let out = dest_dir.join("placement_manifest.json");
        fs::write(&out, &raw).map_err(io_err)?;
        restored_placement = items.len();
    }

    if layers.contains(&HistoryLayer::Semantic) {
        let raw = read_verified_manifest(db, point_id, root_id, "semantic")?;
        let val: serde_json::Value = serde_json::from_slice(&raw)
            .map_err(|e| PfsError::integrity(format!("corrupt semantic manifest: {}", e)))?;
        let out = dest_dir.join("semantic_facts.json");
        fs::write(&out, &raw).map_err(io_err)?;
        restored_semantic = val
            .get("facts")
            .and_then(|v| v.as_array())
            .map(|a| a.len())
            .or_else(|| val.as_array().map(|a| a.len()))
            .unwrap_or(0);
    }

    Ok(serde_json::json!({
        "point_id": point_id,
        "restored_content": restored_content,
        "restored_placement": restored_placement,
        "restored_semantic": restored_semantic,
    }))
}

/// Export a standalone plain directory readable without PFS, reconstructing hardlink groups
/// inside the export directory when supported or copying with a warning (N08, §9.4.1).
pub fn export_point_directory(
    db: &CatalogDb,
    history_store_dir: &Path,
    point_id: &str,
    root_id: &str,
    export_dir: &Path,
    use_hardlinks: bool,
) -> PfsResult<serde_json::Value> {
    fs::create_dir_all(export_dir).map_err(io_err)?;
    let raw = read_verified_manifest(db, point_id, root_id, "content")?;
    let items: Vec<ContentManifestItem> = serde_json::from_slice(&raw)
        .map_err(|e| PfsError::integrity(e.to_string()))?;

    let mut first_by_asset_digest: BTreeMap<(String, String), PathBuf> = BTreeMap::new();
    let mut hardlinked = 0usize;
    let mut copied = 0usize;
    let mut degraded_warnings = Vec::new();

    for item in items {
        let out = safe_rel_join(export_dir, &item.rel_path)?;
        if fs::symlink_metadata(&out).is_ok() {
            return Err(PfsError::rev_conflict(format!(
                "export destination already contains '{}'",
                item.rel_path
            )));
        }
        if let Some(p) = out.parent() {
            fs::create_dir_all(p).map_err(io_err)?;
        }
        let key = (item.asset_id, item.sha256.clone());
        if use_hardlinks {
            if let Some(existing) = first_by_asset_digest.get(&key) {
                if fs::hard_link(existing, &out).is_ok() {
                    hardlinked += 1;
                    continue;
                }
                degraded_warnings.push(format!("hardlink unavailable for {}, copied instead", item.rel_path));
            }
        }
        let src = safe_rel_join(history_store_dir, &item.store_rel_path)?;
        let bytes = fs::read(&src).map_err(io_err)?;
        if sha256_hex(&bytes) != item.sha256 {
            return Err(PfsError::integrity("history object digest mismatch during export"));
        }
        fs::write(&out, &bytes).map_err(io_err)?;
        first_by_asset_digest.entry(key).or_insert(out);
        copied += 1;
    }

    Ok(serde_json::json!({
        "export_dir": export_dir.to_string_lossy(),
        "copied": copied,
        "hardlinked_within_export": hardlinked,
        "warnings": degraded_warnings,
    }))
}

fn io_err(err: std::io::Error) -> PfsError {
    PfsError::new(ErrorCode::StorageError, err.to_string(), "Verify disk space and permissions.")
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn n06_n08_independent_history_and_tamper_detection() {
        let tmp = tempdir().unwrap();
        let src_dir = tmp.path().join("src");
        let hist_dir = tmp.path().join("hist");
        let restore_dir = tmp.path().join("restore");
        let export_dir = tmp.path().join("export");
        fs::create_dir_all(&src_dir).unwrap();
        fs::write(src_dir.join("doc.txt"), b"v1-bytes").unwrap();

        let db = CatalogDb::open_in_memory().unwrap();
        db.ensure_space("sp1", None).unwrap();
        db.conn()
            .execute("INSERT INTO sources VALUES ('r1','sp1','local_readonly','src',NULL,'online',1,1)", [])
            .unwrap();
        db.conn()
            .execute("INSERT INTO assets VALUES ('a1','sp1','document','active','doc.txt',NULL,1,1)", [])
            .unwrap();
        db.conn()
            .execute("INSERT INTO facts VALUES ('f1','a1',NULL,'core.kind','enum','\"document\"','manual',1.0,'manual',NULL,1)", [])
            .unwrap();

        let rep = capture_history_point(
            &db,
            &hist_dir,
            "r1",
            &src_dir,
            &[("a1".into(), "e1".into(), "doc.txt".into())],
            &[HistoryLayer::Content, HistoryLayer::Placement, HistoryLayer::Semantic],
            None,
            true,
        )
        .unwrap();

        // Mutate live file — history must remain immutable!
        fs::write(src_dir.join("doc.txt"), b"v2-mutated").unwrap();
        restore_history_layers(&db, &hist_dir, &rep.point_id, "r1", &[HistoryLayer::Content], &restore_dir).unwrap();
        assert_eq!(fs::read(restore_dir.join("doc.txt")).unwrap(), b"v1-bytes");

        // Export standalone directory
        export_point_directory(&db, &hist_dir, &rep.point_id, "r1", &export_dir, true).unwrap();
        assert_eq!(fs::read(export_dir.join("doc.txt")).unwrap(), b"v1-bytes");

        // Tamper manifest must fail restore!
        let mpath: String = db
            .conn()
            .query_row(
                "SELECT manifest_ref FROM history_layers WHERE point_id=?1 AND layer='semantic'",
                params![rep.point_id],
                |r| r.get(0),
            )
            .unwrap();
        fs::write(&mpath, b"{}").unwrap();
        assert!(restore_history_layers(&db, &hist_dir, &rep.point_id, "r1", &[HistoryLayer::Semantic], &restore_dir).is_err());
    }
}
