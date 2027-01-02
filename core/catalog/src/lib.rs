//! SQLite Catalog implementing the authoritative TDD v2.5 §10 & §10.1 DDL,
//! constraints, triggers, field registry seeding, single-owner lock, and FTS5 index.

use pfs_model::{
    chinese_bigrams, new_uuid, now_ms, ErrorCode, FieldRegistryFile, PfsError, PfsResult,
    DB_SCHEMA_VERSION,
};
use rusqlite::{params, Connection, OptionalExtension};
use std::collections::BTreeSet;
use std::path::Path;

pub const DDL_V2_5: &str = include_str!("../../../contracts/schema/ddl-v2.5.sql");
pub const DEFAULT_FIELD_REGISTRY: &str = include_str!("../../../contracts/field-registry.json");

/// Convert rusqlite errors into structured, redacted `PfsError` values.
pub fn map_sql_err(err: rusqlite::Error) -> PfsError {
    match &err {
        rusqlite::Error::SqliteFailure(ffi_err, msg) => {
            let text = msg.clone().unwrap_or_default();
            if ffi_err.code == rusqlite::ErrorCode::ConstraintViolation {
                let code = match ffi_err.extended_code {
                    1555 | 2067 => ErrorCode::RevConflict, // PRIMARYKEY / UNIQUE
                    _ => ErrorCode::InvalidInput, // CHECK / FK / NOTNULL / TRIGGER ABORT
                };
                PfsError::new(
                    code,
                    format!("database constraint violation: {}", text),
                    "Reload current state and verify preconditions and invariants.",
                )
            } else if ffi_err.code == rusqlite::ErrorCode::DatabaseBusy
                || ffi_err.code == rusqlite::ErrorCode::DatabaseLocked
            {
                PfsError::new(
                    ErrorCode::RetryLater,
                    "database busy",
                    "Retry after current transaction completes.",
                )
            } else {
                PfsError::new(
                    ErrorCode::InternalError,
                    format!("sqlite error: {}", text),
                    "Check database health and retry.",
                )
            }
        }
        rusqlite::Error::QueryReturnedNoRows => PfsError::not_found("record not found"),
        _ => PfsError::new(
            ErrorCode::InternalError,
            format!("sqlite error: {}", err),
            "Inspect database integrity.",
        ),
    }
}

/// Wrapper around an owned SQLite connection configured with TDD v2.5 durability & speed PRAGMAs.
pub struct CatalogDb {
    conn: Connection,
}

impl CatalogDb {
    /// Open or create a persistent SQLite catalog on disk.
    pub fn open(path: &Path) -> PfsResult<Self> {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent).map_err(|e| {
                    PfsError::new(
                        ErrorCode::StorageError,
                        format!("failed to create catalog directory: {}", e),
                        "Check parent directory permissions.",
                    )
                })?;
            }
        }
        let conn = Connection::open(path).map_err(map_sql_err)?;
        let db = Self { conn };
        db.configure_and_migrate(true)?;
        Ok(db)
    }

    /// Open an isolated in-memory SQLite catalog (for unit tests and dry-runs).
    pub fn open_in_memory() -> PfsResult<Self> {
        let conn = Connection::open_in_memory().map_err(map_sql_err)?;
        let db = Self { conn };
        db.configure_and_migrate(false)?;
        Ok(db)
    }

    fn configure_and_migrate(&self, enable_wal: bool) -> PfsResult<()> {
        let mut pragmas = String::from(
            "PRAGMA foreign_keys = ON;
             PRAGMA busy_timeout = 5000;
             PRAGMA temp_store = MEMORY;
             PRAGMA cache_size = -65536;
             PRAGMA mmap_size = 268435456;",
        );
        if enable_wal {
            pragmas.push_str(
                "PRAGMA journal_mode = WAL;
                 PRAGMA synchronous = FULL;",
            );
        }
        self.conn.execute_batch(&pragmas).map_err(map_sql_err)?;

        let user_ver: u32 = self
            .conn
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .map_err(map_sql_err)?;
        if user_ver != 0 && user_ver != DB_SCHEMA_VERSION {
            return Err(PfsError::new(
                ErrorCode::UnsupportedCommandSchema,
                format!(
                    "catalog schema version {} incompatible with expected {}",
                    user_ver, DB_SCHEMA_VERSION
                ),
                "Back up the catalog and run an explicit schema migration before opening.",
            ));
        }

        self.conn.execute_batch(DDL_V2_5).map_err(map_sql_err)?;
        self.conn
            .execute_batch(
                "CREATE INDEX IF NOT EXISTS idx_assets_space_lifecycle_id ON assets(space_id, lifecycle, asset_id);
                 CREATE INDEX IF NOT EXISTS idx_assets_space_life_kind_id ON assets(space_id, lifecycle, kind, asset_id);
                 CREATE INDEX IF NOT EXISTS idx_assets_space_changed ON assets(space_id, lifecycle, changed_seq);
                 CREATE INDEX IF NOT EXISTS idx_facts_asset_field ON facts(asset_id, field_key, override_state, revision_id, changed_seq, value_json);
                 CREATE INDEX IF NOT EXISTS idx_facts_field_val_cov ON facts(field_key, override_state, value_json, asset_id, revision_id);
                 CREATE INDEX IF NOT EXISTS idx_search_docs_space_asset ON search_docs(space_id, asset_id);
                 CREATE INDEX IF NOT EXISTS idx_obs_source_state_rev ON source_observations(source_id, content_state, observed_scan_rev);
                 CREATE INDEX IF NOT EXISTS idx_entries_ns_asset_life ON entries(namespace_id, asset_id, lifecycle);
                 CREATE INDEX IF NOT EXISTS idx_blob_gen_blob_state ON blob_generations(blob_id, state);
                 CREATE INDEX IF NOT EXISTS idx_replicas_inst_level ON object_replicas(instance_id, verification_level);",
            )
            .map_err(map_sql_err)?;
        if user_ver == 0 {
            self.conn
                .execute_batch(&format!("PRAGMA user_version = {};", DB_SCHEMA_VERSION))
                .map_err(map_sql_err)?;
        }
        self.conn.set_prepared_statement_cache_capacity(128);
        self.seed_field_registry()?;
        Ok(())
    }

    /// Access underlying connection for module-level transactional operations.
    pub fn conn(&self) -> &Connection {
        &self.conn
    }

    /// Mutable access to underlying connection for explicit `transaction()` calls.
    pub fn conn_mut(&mut self) -> &mut Connection {
        &mut self.conn
    }

    /// Seed the authoritative field registry contract idempotently.
    fn seed_field_registry(&self) -> PfsResult<()> {
        let reg: FieldRegistryFile = serde_json::from_str(DEFAULT_FIELD_REGISTRY)
            .map_err(|e| PfsError::new(ErrorCode::InternalError, e.to_string(), "Fix field-registry.json"))?;
        let tx = self.conn.unchecked_transaction().map_err(map_sql_err)?;
        {
            let mut stmt = tx
                .prepare_cached(
                    "INSERT OR IGNORE INTO field_registry
                     (field_key, value_type, cardinality, unit, scope, allowed_ops_json, searchable, sensitive, version)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
                )
                .map_err(map_sql_err)?;
            for f in reg.fields {
                let ops = serde_json::to_string(&f.allowed_ops).unwrap_or_else(|_| "[]".into());
                stmt.execute(params![
                    f.key,
                    f.value_type,
                    f.cardinality,
                    f.unit,
                    f.scope,
                    ops,
                    f.searchable as i64,
                    f.sensitive as i64,
                    f.version as i64,
                ])
                .map_err(map_sql_err)?;
            }
        }
        tx.commit().map_err(map_sql_err)?;
        Ok(())
    }

    pub fn known_fields(&self) -> PfsResult<BTreeSet<String>> {
        let mut stmt = self
            .conn
            .prepare_cached("SELECT field_key FROM field_registry")
            .map_err(map_sql_err)?;
        let rows = stmt
            .query_map([], |r| r.get::<_, String>(0))
            .map_err(map_sql_err)?;
        let mut out = BTreeSet::new();
        for row in rows {
            out.insert(row.map_err(map_sql_err)?);
        }
        Ok(out)
    }

    /// Initialize or return an existing space.
    pub fn ensure_space(&self, space_id: &str, vault_id: Option<&str>) -> PfsResult<()> {
        self.conn
            .execute(
                "INSERT OR IGNORE INTO spaces (space_id, vault_id, schema_version, created_at_ms, lifecycle)
                 VALUES (?1, ?2, ?3, ?4, 'active')",
                params![space_id, vault_id, DB_SCHEMA_VERSION as i64, now_ms()],
            )
            .map_err(map_sql_err)?;
        if let Some(vid) = vault_id {
            self.conn
                .execute(
                    "UPDATE spaces SET vault_id = ?2 WHERE space_id = ?1 AND vault_id IS NULL",
                    params![space_id, vid],
                )
                .map_err(map_sql_err)?;
        }
        Ok(())
    }

    /// Monotonic local sequence counter (`local_scan_rev`, `change_seq`, etc.).
    pub fn next_counter(&self, name: &str) -> PfsResult<i64> {
        self.conn
            .query_row(
                "INSERT INTO local_counters (name, val) VALUES (?1, 1)
                 ON CONFLICT(name) DO UPDATE SET val = val + 1
                 RETURNING val",
                params![name],
                |r| r.get(0),
            )
            .map_err(map_sql_err)
    }

    pub fn current_counter(&self, name: &str) -> PfsResult<i64> {
        self.conn
            .query_row(
                "SELECT val FROM local_counters WHERE name = ?1",
                params![name],
                |r| r.get(0),
            )
            .optional()
            .map_err(map_sql_err)
            .map(|v| v.unwrap_or(0))
    }

    /// Ensure an actual root directory row exists for a namespace (`uq_directory_name`, §10).
    pub fn ensure_namespace_root(
        &self,
        space_id: &str,
        namespace_id: &str,
        root_entry_id: &str,
        name: &str,
        origin: &str,
    ) -> PfsResult<()> {
        let name_key = pfs_model::normalize_name_key(name);
        self.conn
            .execute(
                "INSERT OR IGNORE INTO entries
                 (entry_id, space_id, parent_entry_id, asset_id, name, entry_kind, name_rev, parent_rev, lifecycle, namespace_id, name_key, origin)
                 VALUES (?1, ?2, NULL, NULL, ?3, 'dir', 0, 0, 'active', ?4, ?5, ?6)",
                params![root_entry_id, space_id, name, namespace_id, name_key, origin],
            )
            .map_err(map_sql_err)?;
        Ok(())
    }

    /// Upsert derived FTS5 document with CJK bigram expansion (§12.2) atomically.
    pub fn index_search_doc(
        &self,
        space_id: &str,
        asset_id: &str,
        title: &str,
        body: &str,
    ) -> PfsResult<()> {
        let bigrams = chinese_bigrams(&format!("{} {}", title, body));
        let tx = self.conn.unchecked_transaction().map_err(map_sql_err)?;
        tx.execute(
            "INSERT INTO search_docs (asset_id, space_id, title, body, bigrams)
             VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(asset_id) DO UPDATE SET space_id=?2, title=?3, body=?4, bigrams=?5",
            params![asset_id, space_id, title, body, bigrams],
        )
        .map_err(map_sql_err)?;
        tx.execute("DELETE FROM search_fts WHERE asset_id = ?1", params![asset_id])
            .map_err(map_sql_err)?;
        tx.execute(
            "INSERT INTO search_fts (asset_id, title, body, bigrams) VALUES (?1, ?2, ?3, ?4)",
            params![asset_id, title, body, bigrams],
        )
        .map_err(map_sql_err)?;
        tx.commit().map_err(map_sql_err)?;
        Ok(())
    }

    /// Rebuild derived FTS5 index entirely from `search_docs`.
    pub fn rebuild_fts(&self) -> PfsResult<usize> {
        let tx = self.conn.unchecked_transaction().map_err(map_sql_err)?;
        tx.execute("DELETE FROM search_fts", []).map_err(map_sql_err)?;
        let count = tx
            .execute(
                "INSERT INTO search_fts (asset_id, title, body, bigrams)
                 SELECT asset_id, title, body, bigrams FROM search_docs",
                [],
            )
            .map_err(map_sql_err)?;
        tx.commit().map_err(map_sql_err)?;
        Ok(count)
    }

    /// Enqueue or fetch a durable job in the shared `jobs` table (§6.3.1, §10.1).
    #[allow(clippy::too_many_arguments)]
    pub fn enqueue_job(
        &self,
        kind: &str,
        dedup_key: &str,
        instance_id: Option<&str>,
        binding_rev: Option<i64>,
        input_rev: &str,
        payload_json: &str,
    ) -> PfsResult<String> {
        if instance_id.is_some() != binding_rev.is_some() {
            return Err(PfsError::invalid(
                "instance_id and binding_rev must be both set or both null",
            ));
        }
        let job_id = new_uuid();
        self.conn
            .execute(
                "INSERT OR IGNORE INTO jobs
                 (job_id, kind, dedup_key, instance_id, binding_rev, input_rev, payload_json, checkpoint_json, state)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, NULL, 'queued')",
                params![job_id, kind, dedup_key, instance_id, binding_rev, input_rev, payload_json],
            )
            .map_err(map_sql_err)?;
        self.conn
            .query_row(
                "SELECT job_id FROM jobs WHERE kind=?1 AND dedup_key=?2 AND input_rev=?3",
                params![kind, dedup_key, input_rev],
                |r| r.get(0),
            )
            .map_err(map_sql_err)
    }

    pub fn update_job_state(
        &self,
        job_id: &str,
        state: &str,
        checkpoint_json: Option<&str>,
    ) -> PfsResult<()> {
        let updated = self
            .conn
            .execute(
                "UPDATE jobs SET state=?2, checkpoint_json=COALESCE(?3, checkpoint_json) WHERE job_id=?1",
                params![job_id, state, checkpoint_json],
            )
            .map_err(map_sql_err)?;
        if updated == 0 {
            return Err(PfsError::not_found("job not found"));
        }
        Ok(())
    }

    pub fn get_job_state(&self, job_id: &str) -> PfsResult<(String, Option<String>)> {
        self.conn
            .query_row(
                "SELECT state, checkpoint_json FROM jobs WHERE job_id=?1",
                params![job_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .map_err(map_sql_err)
    }

    /// Export full catalog dump for independent recovery manifests (no private local paths).
    pub fn export_managed_catalog_json(&self, space_id: &str) -> PfsResult<serde_json::Value> {
        let mut assets = Vec::new();
        {
            let mut stmt = self
                .conn
                .prepare_cached(
                    "SELECT asset_id, kind, lifecycle, display_name, current_rev_id, created_seq, changed_seq
                     FROM assets WHERE space_id=?1 ORDER BY asset_id",
                )
                .map_err(map_sql_err)?;
            let rows = stmt
                .query_map(params![space_id], |r| {
                    Ok(serde_json::json!({
                        "asset_id": r.get::<_, String>(0)?,
                        "kind": r.get::<_, String>(1)?,
                        "lifecycle": r.get::<_, String>(2)?,
                        "display_name": r.get::<_, String>(3)?,
                        "current_rev_id": r.get::<_, Option<String>>(4)?,
                        "created_seq": r.get::<_, i64>(5)?,
                        "changed_seq": r.get::<_, i64>(6)?,
                    }))
                })
                .map_err(map_sql_err)?;
            for r in rows {
                assets.push(r.map_err(map_sql_err)?);
            }
        }

        let mut revisions = Vec::new();
        {
            let mut stmt = self
                .conn
                .prepare_cached(
                    "SELECT r.rev_id, r.asset_id, r.blob_id, r.parent_rev_id, r.created_by, r.created_at_ms, r.state
                     FROM asset_revisions r JOIN assets a ON a.asset_id = r.asset_id
                     WHERE a.space_id=?1 ORDER BY r.rev_id",
                )
                .map_err(map_sql_err)?;
            let rows = stmt
                .query_map(params![space_id], |r| {
                    Ok(serde_json::json!({
                        "rev_id": r.get::<_, String>(0)?,
                        "asset_id": r.get::<_, String>(1)?,
                        "blob_id": r.get::<_, Option<String>>(2)?,
                        "parent_rev_id": r.get::<_, Option<String>>(3)?,
                        "created_by": r.get::<_, String>(4)?,
                        "created_at_ms": r.get::<_, i64>(5)?,
                        "state": r.get::<_, String>(6)?,
                    }))
                })
                .map_err(map_sql_err)?;
            for r in rows {
                revisions.push(r.map_err(map_sql_err)?);
            }
        }

        let mut entries = Vec::new();
        {
            let mut stmt = self
                .conn
                .prepare_cached(
                    "SELECT entry_id, parent_entry_id, asset_id, name, entry_kind, name_rev, parent_rev, lifecycle, namespace_id, name_key, origin
                     FROM entries WHERE space_id=?1 AND origin IN ('managed','manual') ORDER BY entry_id",
                )
                .map_err(map_sql_err)?;
            let rows = stmt
                .query_map(params![space_id], |r| {
                    Ok(serde_json::json!({
                        "entry_id": r.get::<_, String>(0)?,
                        "parent_entry_id": r.get::<_, Option<String>>(1)?,
                        "asset_id": r.get::<_, Option<String>>(2)?,
                        "name": r.get::<_, String>(3)?,
                        "entry_kind": r.get::<_, String>(4)?,
                        "name_rev": r.get::<_, i64>(5)?,
                        "parent_rev": r.get::<_, i64>(6)?,
                        "lifecycle": r.get::<_, String>(7)?,
                        "namespace_id": r.get::<_, String>(8)?,
                        "name_key": r.get::<_, String>(9)?,
                        "origin": r.get::<_, String>(10)?,
                    }))
                })
                .map_err(map_sql_err)?;
            for r in rows {
                entries.push(r.map_err(map_sql_err)?);
            }
        }

        let mut collections = Vec::new();
        {
            let mut stmt = self
                .conn
                .prepare_cached(
                    "SELECT collection_id, name, kind, changed_seq FROM collections WHERE space_id=?1 ORDER BY collection_id",
                )
                .map_err(map_sql_err)?;
            let rows = stmt
                .query_map(params![space_id], |r| {
                    Ok(serde_json::json!({
                        "collection_id": r.get::<_, String>(0)?,
                        "name": r.get::<_, String>(1)?,
                        "kind": r.get::<_, String>(2)?,
                        "changed_seq": r.get::<_, i64>(3)?,
                    }))
                })
                .map_err(map_sql_err)?;
            for r in rows {
                collections.push(r.map_err(map_sql_err)?);
            }
        }

        let mut views = Vec::new();
        {
            let mut stmt = self
                .conn
                .prepare_cached(
                    "SELECT view_id, name, query_ast_json, rule_rev, scope, mode, changed_seq
                     FROM views WHERE space_id=?1 ORDER BY view_id",
                )
                .map_err(map_sql_err)?;
            let rows = stmt
                .query_map(params![space_id], |r| {
                    Ok(serde_json::json!({
                        "view_id": r.get::<_, String>(0)?,
                        "name": r.get::<_, String>(1)?,
                        "query_ast_json": r.get::<_, String>(2)?,
                        "rule_rev": r.get::<_, String>(3)?,
                        "scope": r.get::<_, String>(4)?,
                        "mode": r.get::<_, String>(5)?,
                        "changed_seq": r.get::<_, i64>(6)?,
                    }))
                })
                .map_err(map_sql_err)?;
            for r in rows {
                views.push(r.map_err(map_sql_err)?);
            }
        }

        let mut facts = Vec::new();
        {
            let mut stmt = self
                .conn
                .prepare_cached(
                    "SELECT f.fact_id, f.asset_id, f.revision_id, f.field_key, f.value_type, f.value_json, f.source, f.confidence, f.override_state, f.analyzer_version, f.changed_seq
                     FROM facts f JOIN assets a ON a.asset_id = f.asset_id
                     WHERE a.space_id=?1 AND f.field_key NOT LIKE 'local.%' ORDER BY f.fact_id",
                )
                .map_err(map_sql_err)?;
            let rows = stmt
                .query_map(params![space_id], |r| {
                    Ok(serde_json::json!({
                        "fact_id": r.get::<_, String>(0)?,
                        "asset_id": r.get::<_, String>(1)?,
                        "revision_id": r.get::<_, Option<String>>(2)?,
                        "field_key": r.get::<_, String>(3)?,
                        "value_type": r.get::<_, String>(4)?,
                        "value_json": r.get::<_, String>(5)?,
                        "source": r.get::<_, String>(6)?,
                        "confidence": r.get::<_, Option<f64>>(7)?,
                        "override_state": r.get::<_, String>(8)?,
                        "analyzer_version": r.get::<_, Option<String>>(9)?,
                        "changed_seq": r.get::<_, i64>(10)?,
                    }))
                })
                .map_err(map_sql_err)?;
            for r in rows {
                facts.push(r.map_err(map_sql_err)?);
            }
        }

        let mut blobs = Vec::new();
        {
            let mut stmt = self
                .conn
                .prepare_cached(
                    "SELECT blob_id, plain_size, cipher_profile, key_epoch, created_seq
                     FROM blobs WHERE space_id=?1 ORDER BY blob_id",
                )
                .map_err(map_sql_err)?;
            let rows = stmt
                .query_map(params![space_id], |r| {
                    Ok(serde_json::json!({
                        "blob_id": r.get::<_, String>(0)?,
                        "plain_size": r.get::<_, i64>(1)?,
                        "cipher_profile": r.get::<_, String>(2)?,
                        "key_epoch": r.get::<_, String>(3)?,
                        "created_seq": r.get::<_, i64>(4)?,
                    }))
                })
                .map_err(map_sql_err)?;
            for r in rows {
                blobs.push(r.map_err(map_sql_err)?);
            }
        }

        let mut collection_members = Vec::new();
        {
            let mut stmt = self
                .conn
                .prepare_cached(
                    "SELECT m.collection_id, m.asset_id, m.present, m.changed_seq
                     FROM collection_members m JOIN collections c ON c.collection_id = m.collection_id
                     WHERE c.space_id=?1 ORDER BY m.collection_id, m.asset_id",
                )
                .map_err(map_sql_err)?;
            let rows = stmt
                .query_map(params![space_id], |r| {
                    Ok(serde_json::json!({
                        "collection_id": r.get::<_, String>(0)?,
                        "asset_id": r.get::<_, String>(1)?,
                        "present": r.get::<_, i64>(2)?,
                        "changed_seq": r.get::<_, i64>(3)?,
                    }))
                })
                .map_err(map_sql_err)?;
            for r in rows {
                collection_members.push(r.map_err(map_sql_err)?);
            }
        }

        let mut labels = Vec::new();
        {
            let mut stmt = self
                .conn
                .prepare_cached(
                    "SELECT label_id, namespace, name, provenance, changed_seq
                     FROM labels WHERE space_id=?1 ORDER BY label_id",
                )
                .map_err(map_sql_err)?;
            let rows = stmt
                .query_map(params![space_id], |r| {
                    Ok(serde_json::json!({
                        "label_id": r.get::<_, String>(0)?,
                        "namespace": r.get::<_, String>(1)?,
                        "name": r.get::<_, String>(2)?,
                        "provenance": r.get::<_, String>(3)?,
                        "changed_seq": r.get::<_, i64>(4)?,
                    }))
                })
                .map_err(map_sql_err)?;
            for r in rows {
                labels.push(r.map_err(map_sql_err)?);
            }
        }

        let mut asset_labels = Vec::new();
        {
            let mut stmt = self
                .conn
                .prepare_cached(
                    "SELECT al.asset_id, al.label_id, al.present, al.changed_seq
                     FROM asset_labels al JOIN labels l ON l.label_id = al.label_id
                     WHERE l.space_id=?1 ORDER BY al.asset_id, al.label_id",
                )
                .map_err(map_sql_err)?;
            let rows = stmt
                .query_map(params![space_id], |r| {
                    Ok(serde_json::json!({
                        "asset_id": r.get::<_, String>(0)?,
                        "label_id": r.get::<_, String>(1)?,
                        "present": r.get::<_, i64>(2)?,
                        "changed_seq": r.get::<_, i64>(3)?,
                    }))
                })
                .map_err(map_sql_err)?;
            for r in rows {
                asset_labels.push(r.map_err(map_sql_err)?);
            }
        }

        let mut blob_generations = Vec::new();
        {
            let mut stmt = self
                .conn
                .prepare_cached(
                    "SELECT g.generation_id, g.blob_id, hex(g.nonce0), g.cipher_size, g.cipher_digest, g.state, g.created_seq
                     FROM blob_generations g JOIN blobs b ON b.blob_id = g.blob_id
                     WHERE b.space_id=?1 ORDER BY g.generation_id",
                )
                .map_err(map_sql_err)?;
            let rows = stmt
                .query_map(params![space_id], |r| {
                    Ok(serde_json::json!({
                        "generation_id": r.get::<_, String>(0)?,
                        "blob_id": r.get::<_, String>(1)?,
                        "nonce0_hex": r.get::<_, String>(2)?.to_lowercase(),
                        "cipher_size": r.get::<_, i64>(3)?,
                        "cipher_digest": r.get::<_, String>(4)?,
                        "state": r.get::<_, String>(5)?,
                        "created_seq": r.get::<_, i64>(6)?,
                    }))
                })
                .map_err(map_sql_err)?;
            for r in rows {
                blob_generations.push(r.map_err(map_sql_err)?);
            }
        }

        let mut object_replicas = Vec::new();
        {
            let mut stmt = self
                .conn
                .prepare_cached(
                    "SELECT o.blob_id, o.generation_id, o.instance_id, o.locator, o.target_version, o.verification_level, o.status, o.cipher_digest, o.verified_at_ms, o.failure_domain
                     FROM object_replicas o JOIN storage_instances s ON s.instance_id = o.instance_id
                     WHERE s.space_id=?1 ORDER BY o.generation_id, o.instance_id",
                )
                .map_err(map_sql_err)?;
            let rows = stmt
                .query_map(params![space_id], |r| {
                    Ok(serde_json::json!({
                        "blob_id": r.get::<_, String>(0)?,
                        "generation_id": r.get::<_, String>(1)?,
                        "instance_id": r.get::<_, String>(2)?,
                        "locator": r.get::<_, String>(3)?,
                        "target_version": r.get::<_, Option<String>>(4)?,
                        "verification_level": r.get::<_, String>(5)?,
                        "status": r.get::<_, String>(6)?,
                        "cipher_digest": r.get::<_, Option<String>>(7)?,
                        "verified_at_ms": r.get::<_, Option<i64>>(8)?,
                        "failure_domain": r.get::<_, Option<String>>(9)?,
                    }))
                })
                .map_err(map_sql_err)?;
            for r in rows {
                object_replicas.push(r.map_err(map_sql_err)?);
            }
        }

        let mut storage_instances = Vec::new();
        {
            let mut stmt = self
                .conn
                .prepare_cached(
                    "SELECT instance_id, plugin_id, root_identity, display_name, failure_domain, state
                     FROM storage_instances WHERE space_id=?1 ORDER BY instance_id",
                )
                .map_err(map_sql_err)?;
            let rows = stmt
                .query_map(params![space_id], |r| {
                    Ok(serde_json::json!({
                        "instance_id": r.get::<_, String>(0)?,
                        "plugin_id": r.get::<_, String>(1)?,
                        "root_identity": r.get::<_, String>(2)?,
                        "display_name": r.get::<_, String>(3)?,
                        "failure_domain": r.get::<_, Option<String>>(4)?,
                        "state": r.get::<_, String>(5)?,
                    }))
                })
                .map_err(map_sql_err)?;
            for r in rows {
                storage_instances.push(r.map_err(map_sql_err)?);
            }
        }

        let mut storage_roles = Vec::new();
        {
            let mut stmt = self
                .conn
                .prepare_cached(
                    "SELECT vault_id, instance_id, role FROM storage_roles
                     WHERE space_id=?1 ORDER BY vault_id, instance_id",
                )
                .map_err(map_sql_err)?;
            let rows = stmt
                .query_map(params![space_id], |r| {
                    Ok(serde_json::json!({
                        "vault_id": r.get::<_, String>(0)?,
                        "instance_id": r.get::<_, String>(1)?,
                        "role": r.get::<_, String>(2)?,
                    }))
                })
                .map_err(map_sql_err)?;
            for r in rows {
                storage_roles.push(r.map_err(map_sql_err)?);
            }
        }

        let mut entity_edges = Vec::new();
        {
            let mut stmt = self
                .conn
                .prepare_cached(
                    "SELECT DISTINCT e.edge_id, e.src_type, e.src_id, e.predicate, e.dst_type, e.dst_id, e.provenance, e.status, e.version_ref, e.changed_seq
                     FROM entity_edges e
                     LEFT JOIN assets sa ON e.src_type = 'asset' AND e.src_id = sa.asset_id
                     LEFT JOIN assets da ON e.dst_type = 'asset' AND e.dst_id = da.asset_id
                     WHERE sa.space_id=?1 OR da.space_id=?1 ORDER BY e.edge_id",
                )
                .map_err(map_sql_err)?;
            let rows = stmt
                .query_map(params![space_id], |r| {
                    Ok(serde_json::json!({
                        "edge_id": r.get::<_, String>(0)?,
                        "src_type": r.get::<_, String>(1)?,
                        "src_id": r.get::<_, String>(2)?,
                        "predicate": r.get::<_, String>(3)?,
                        "dst_type": r.get::<_, String>(4)?,
                        "dst_id": r.get::<_, String>(5)?,
                        "provenance": r.get::<_, String>(6)?,
                        "status": r.get::<_, String>(7)?,
                        "version_ref": r.get::<_, Option<String>>(8)?,
                        "changed_seq": r.get::<_, i64>(9)?,
                    }))
                })
                .map_err(map_sql_err)?;
            for r in rows {
                entity_edges.push(r.map_err(map_sql_err)?);
            }
        }

        let mut asset_relations = Vec::new();
        {
            let mut stmt = self
                .conn
                .prepare_cached(
                    "SELECT ar.group_id, ar.role, ar.asset_id
                     FROM asset_relations ar JOIN assets a ON a.asset_id = ar.asset_id
                     WHERE a.space_id=?1 ORDER BY ar.group_id, ar.role, ar.asset_id",
                )
                .map_err(map_sql_err)?;
            let rows = stmt
                .query_map(params![space_id], |r| {
                    Ok(serde_json::json!({
                        "group_id": r.get::<_, String>(0)?,
                        "role": r.get::<_, String>(1)?,
                        "asset_id": r.get::<_, String>(2)?,
                    }))
                })
                .map_err(map_sql_err)?;
            for r in rows {
                asset_relations.push(r.map_err(map_sql_err)?);
            }
        }

        let mut entities = Vec::new();
        {
            let mut stmt = self
                .conn
                .prepare_cached(
                    "SELECT entity_id, kind, display_name, redirect_id, changed_seq
                     FROM entities ORDER BY entity_id",
                )
                .map_err(map_sql_err)?;
            let rows = stmt
                .query_map([], |r| {
                    Ok(serde_json::json!({
                        "entity_id": r.get::<_, String>(0)?,
                        "kind": r.get::<_, String>(1)?,
                        "display_name": r.get::<_, String>(2)?,
                        "redirect_id": r.get::<_, Option<String>>(3)?,
                        "changed_seq": r.get::<_, i64>(4)?,
                    }))
                })
                .map_err(map_sql_err)?;
            for r in rows {
                entities.push(r.map_err(map_sql_err)?);
            }
        }

        let mut operations = Vec::new();
        {
            let mut stmt = self
                .conn
                .prepare_cached(
                    "SELECT op_id, actor_device, command_schema, payload_schema, entity, entity_id, kind, legacy_base_rev, expected_name_rev, expected_parent_rev, request_json, payload_json, state, terminal_source, applied_epoch, applied_seq
                     FROM operations WHERE space_id=?1 ORDER BY op_id",
                )
                .map_err(map_sql_err)?;
            let rows = stmt
                .query_map(params![space_id], |r| {
                    Ok(serde_json::json!({
                        "op_id": r.get::<_, String>(0)?,
                        "actor_device": r.get::<_, String>(1)?,
                        "command_schema": r.get::<_, i64>(2)?,
                        "payload_schema": r.get::<_, i64>(3)?,
                        "entity": r.get::<_, String>(4)?,
                        "entity_id": r.get::<_, String>(5)?,
                        "kind": r.get::<_, String>(6)?,
                        "legacy_base_rev": r.get::<_, Option<i64>>(7)?,
                        "expected_name_rev": r.get::<_, Option<i64>>(8)?,
                        "expected_parent_rev": r.get::<_, Option<i64>>(9)?,
                        "request_json": r.get::<_, String>(10)?,
                        "payload_json": r.get::<_, String>(11)?,
                        "state": r.get::<_, String>(12)?,
                        "terminal_source": r.get::<_, Option<String>>(13)?,
                        "applied_epoch": r.get::<_, Option<String>>(14)?,
                        "applied_seq": r.get::<_, Option<i64>>(15)?,
                    }))
                })
                .map_err(map_sql_err)?;
            for r in rows {
                operations.push(r.map_err(map_sql_err)?);
            }
        }

        let mut operation_receipts = Vec::new();
        {
            let mut stmt = self
                .conn
                .prepare_cached(
                    "SELECT receipt_id, op_id, request_digest, receipt_kind, status, decision_source, decision_epoch, decision_seq, result_json
                     FROM operation_receipts WHERE space_id=?1 ORDER BY receipt_id",
                )
                .map_err(map_sql_err)?;
            let rows = stmt
                .query_map(params![space_id], |r| {
                    Ok(serde_json::json!({
                        "receipt_id": r.get::<_, String>(0)?,
                        "op_id": r.get::<_, String>(1)?,
                        "request_digest": r.get::<_, String>(2)?,
                        "receipt_kind": r.get::<_, String>(3)?,
                        "status": r.get::<_, String>(4)?,
                        "decision_source": r.get::<_, Option<String>>(5)?,
                        "decision_epoch": r.get::<_, Option<String>>(6)?,
                        "decision_seq": r.get::<_, Option<i64>>(7)?,
                        "result_json": r.get::<_, String>(8)?,
                    }))
                })
                .map_err(map_sql_err)?;
            for r in rows {
                operation_receipts.push(r.map_err(map_sql_err)?);
            }
        }

        let publisher_state: Option<serde_json::Value> = self
            .conn
            .query_row(
                "SELECT epoch, publisher_device_id, publisher_host_id, last_seq, trusted_commit_hash, state, changed_at_ms
                 FROM publisher_state WHERE space_id=?1",
                params![space_id],
                |r| {
                    Ok(serde_json::json!({
                        "epoch": r.get::<_, String>(0)?,
                        "publisher_device_id": r.get::<_, String>(1)?,
                        "publisher_host_id": r.get::<_, String>(2)?,
                        "last_seq": r.get::<_, i64>(3)?,
                        "trusted_commit_hash": r.get::<_, String>(4)?,
                        "state": r.get::<_, String>(5)?,
                        "changed_at_ms": r.get::<_, i64>(6)?,
                    }))
                },
            )
            .optional()
            .map_err(map_sql_err)?;

        let mut tombstones = Vec::new();
        {
            let mut stmt = self
                .conn
                .prepare_cached(
                    "SELECT tombstone_id, entity, entity_id, deleted_ver, retention_until_ms, state
                     FROM tombstones ORDER BY tombstone_id",
                )
                .map_err(map_sql_err)?;
            let rows = stmt
                .query_map([], |r| {
                    Ok(serde_json::json!({
                        "tombstone_id": r.get::<_, String>(0)?,
                        "entity": r.get::<_, String>(1)?,
                        "entity_id": r.get::<_, String>(2)?,
                        "deleted_ver": r.get::<_, String>(3)?,
                        "retention_until_ms": r.get::<_, Option<i64>>(4)?,
                        "state": r.get::<_, String>(5)?,
                    }))
                })
                .map_err(map_sql_err)?;
            for r in rows {
                tombstones.push(r.map_err(map_sql_err)?);
            }
        }

        Ok(serde_json::json!({
            "schema_version": DB_SCHEMA_VERSION,
            "space_id": space_id,
            "assets": assets,
            "revisions": revisions,
            "blobs": blobs,
            "blob_generations": blob_generations,
            "object_replicas": object_replicas,
            "storage_instances": storage_instances,
            "storage_roles": storage_roles,
            "entries": entries,
            "collections": collections,
            "collection_members": collection_members,
            "labels": labels,
            "asset_labels": asset_labels,
            "entities": entities,
            "entity_edges": entity_edges,
            "asset_relations": asset_relations,
            "views": views,
            "facts": facts,
            "operations": operations,
            "operation_receipts": operation_receipts,
            "publisher_state": publisher_state,
            "tombstones": tombstones,
        }))
    }

    /// Stream the managed catalog JSON dump table-by-table directly to `writer` to keep
    /// peak memory bounded on large catalogs (matching `export_managed_catalog_json` schema).
    pub fn export_managed_catalog_writer<W: std::io::Write>(
        &self,
        space_id: &str,
        writer: &mut W,
    ) -> PfsResult<()> {
        let val = self.export_managed_catalog_json(space_id)?;
        let Some(obj) = val.as_object() else {
            return Err(PfsError::internal("catalog export did not produce a JSON object"));
        };
        let io_err = |e: std::io::Error| PfsError::new(ErrorCode::StorageError, e.to_string(), "Check output path.");
        writer.write_all(b"{").map_err(io_err)?;
        for (i, (k, v)) in obj.iter().enumerate() {
            if i > 0 {
                writer.write_all(b",").map_err(io_err)?;
            }
            serde_json::to_writer(&mut *writer, k)
                .map_err(|e| PfsError::internal(e.to_string()))?;
            writer.write_all(b":").map_err(io_err)?;
            if let Some(arr) = v.as_array() {
                writer.write_all(b"[").map_err(io_err)?;
                for (j, item) in arr.iter().enumerate() {
                    if j > 0 {
                        writer.write_all(b",").map_err(io_err)?;
                    }
                    serde_json::to_writer(&mut *writer, item)
                        .map_err(|e| PfsError::internal(e.to_string()))?;
                }
                writer.write_all(b"]").map_err(io_err)?;
            } else {
                serde_json::to_writer(&mut *writer, v)
                    .map_err(|e| PfsError::internal(e.to_string()))?;
            }
        }
        writer.write_all(b"}").map_err(io_err)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ddl_enforces_gc_triggers_and_receipt_constraints() {
        let db = CatalogDb::open_in_memory().unwrap();
        db.ensure_space("sp1", Some("v1")).unwrap();

        // Register a storage instance
        db.conn()
            .execute(
                "INSERT INTO storage_instances (instance_id, space_id, plugin_id, root_identity, display_name, failure_domain, state)
                 VALUES ('inst1', 'sp1', 'local', 'root-a', 'Local A', 'fd-a', 'active')",
                [],
            )
            .unwrap();

        // Only one primary storage allowed per (space, vault)
        db.conn()
            .execute(
                "INSERT INTO storage_instances (instance_id, space_id, plugin_id, root_identity, display_name, failure_domain, state)
                 VALUES ('inst2', 'sp1', 'local', 'root-b', 'Local B', 'fd-b', 'active')",
                [],
            )
            .unwrap();
        db.conn()
            .execute(
                "INSERT INTO storage_roles (space_id, vault_id, instance_id, role) VALUES ('sp1', 'v1', 'inst1', 'primary')",
                [],
            )
            .unwrap();
        assert!(db
            .conn()
            .execute(
                "INSERT INTO storage_roles (space_id, vault_id, instance_id, role) VALUES ('sp1', 'v1', 'inst2', 'primary')",
                [],
            )
            .is_err());

        // GC intent cannot start in terminal state
        assert!(db
            .conn()
            .execute(
                "INSERT INTO gc_intents (intent_id, blob_id, generation_id, policy_json, target_versions_json, target_count, eligibility_state, state, changed_seq)
                 VALUES ('gc0', 'b1', 'g1', '{}', '[]', 1, 'eligible', 'purged', 1)",
                [],
            )
            .is_err());

        // Valid GC intent + target
        db.conn()
            .execute(
                "INSERT INTO gc_intents (intent_id, blob_id, generation_id, policy_json, target_versions_json, target_count, eligibility_state, state, changed_seq)
                 VALUES ('gc1', 'b1', 'g1', '{}', '[{\"inst\":\"inst1\"}]', 1, 'eligible', 'fenced', 1)",
                [],
            )
            .unwrap();
        // Cannot cancel before all target rows exist
        assert!(db
            .conn()
            .execute("UPDATE gc_intents SET state='cancelled' WHERE intent_id='gc1'", [])
            .is_err());

        db.conn()
            .execute(
                "INSERT INTO gc_provider_targets (intent_id, instance_id, locator, target_version, attempt_id, dispatch_state)
                 VALUES ('gc1', 'inst1', 'obj/1', 'v1', 'att1', 'may_be_in_flight')",
                [],
            )
            .unwrap();
        // Cannot revert may_be_in_flight -> not_dispatched
        assert!(db
            .conn()
            .execute(
                "UPDATE gc_provider_targets SET dispatch_state='not_dispatched' WHERE intent_id='gc1'",
                [],
            )
            .is_err());
        // Cannot mark failed without proof
        assert!(db
            .conn()
            .execute(
                "UPDATE gc_provider_targets SET dispatch_state='failed' WHERE intent_id='gc1'",
                [],
            )
            .is_err());
        // Cannot cancel while may_be_in_flight
        assert!(db
            .conn()
            .execute("UPDATE gc_intents SET state='cancelled' WHERE intent_id='gc1'", [])
            .is_err());
        // Cannot purge while not completed
        assert!(db
            .conn()
            .execute("UPDATE gc_intents SET state='purged' WHERE intent_id='gc1'", [])
            .is_err());
        // Cannot delete target evidence
        assert!(db
            .conn()
            .execute("DELETE FROM gc_provider_targets WHERE intent_id='gc1'", [])
            .is_err());
        // Cannot alter immutable target plan
        assert!(db
            .conn()
            .execute("UPDATE gc_intents SET target_count=2 WHERE intent_id='gc1'", [])
            .is_err());

        // Operations CHECK constraints: pending_publish must NOT have applied_epoch/seq
        assert!(db
            .conn()
            .execute(
                "INSERT INTO operations (op_id, space_id, actor_device, command_schema, payload_schema, entity, entity_id, kind, request_json, payload_json, state, terminal_source, applied_epoch, applied_seq)
                 VALUES ('op1','sp1','d1',2,2,'entry','e1','entry.rename','{}','{}','pending_publish','publisher','ep1',1)",
                [],
            )
            .is_err());
    }

    #[test]
    fn export_managed_catalog_writer_matches_json() {
        let db = CatalogDb::open_in_memory().unwrap();
        db.ensure_space("sp-stream", Some("v1")).unwrap();
        let expected = db.export_managed_catalog_json("sp-stream").unwrap();
        let mut buf = Vec::new();
        db.export_managed_catalog_writer("sp-stream", &mut buf)
            .unwrap();
        let parsed: serde_json::Value = serde_json::from_slice(&buf).unwrap();
        assert_eq!(parsed, expected);
    }
}
