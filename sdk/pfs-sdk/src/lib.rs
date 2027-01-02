//! Unified Personal Data Space Core SDK (TDD v2.5 §6.2.1, §6.3, §9.2, SDK01).
//!
//! Compile-time feature tiers:
//! - `base`: identity, SQLite catalog, query/facets/explain/locations, command preview/commit/receipt,
//!   durable jobs, single-owner `fs2` writer lock, local content handles, and FFI JSON dispatcher.
//! - `vault`: encrypted `rclone crypt` / `XChaCha20-Poly1305` vault format, storage plugin contract
//!   & registry, official `local`/`s3`/`webdav` plugins, resumable transfer & managed range reads.
//! - `filing`: read-only local directory scanner, exact dedup & capacity ledger, incremental
//!   hardlink filing, link-split resolution, and multi-layer personal file history.
//! - `publisher`: single-publisher `(epoch, seq)` sequencer, commit chain & replay, two-phase GC.
//! - `backup`: full-accounting recovery inspection, verification, and standalone export (§9.2).
//! - `full` (default): enables all features.
//!
//! Disabling a feature NEVER changes the semantics of any shared method; uncompiled capabilities
//! consistently return `Err(PfsError { code: ErrorCode::FeatureDisabled, .. })`.

pub mod ffi;
pub mod types;

pub use pfs_catalog;
pub use pfs_commands;
pub use pfs_model;
pub use pfs_query;

#[cfg(feature = "filing")]
pub use pfs_facets;
#[cfg(feature = "vault")]
pub use pfs_plugin_local;
#[cfg(feature = "vault")]
pub use pfs_plugin_s3;
#[cfg(feature = "vault")]
pub use pfs_plugin_webdav;
#[cfg(feature = "vault")]
pub use pfs_storage_contract;
#[cfg(feature = "vault")]
pub use pfs_storage_registry;
#[cfg(feature = "publisher")]
pub use pfs_sync;
#[cfg(feature = "vault")]
pub use pfs_transfer;
#[cfg(feature = "vault")]
pub use pfs_vault;

pub use types::*;

use base64::Engine;
use pfs_catalog::{map_sql_err, CatalogDb};
use pfs_commands::{
    commit_plan, get_receipt_bundle, list_pending_operations, mark_operation_needs_review,
    preview_command, submit_command, CommandMode, CommandPlan, ReceiptBundle, WriterLock,
};
use pfs_model::{
    new_uuid, now_ms, AssetSummary, Bucket, ErrorCode, ExplainResult, JobState, NodeCapability,
    NodeItem, OperationCommand, OriginsAndProtection, Page, PfsError, PfsResult, QueryAnchor,
    QueryAst, VersionsAndFeatures, COMMAND_SCHEMA_CURRENT, DB_SCHEMA_VERSION, MAX_PAGE_SIZE,
    PLUGIN_API_VERSION, SDK_API_VERSION, VAULT_FORMAT_VERSION,
};
use pfs_query::{
    asset_locations, compute_facets, current_anchor, explain_asset, list_facet_children,
    query_assets,
};
use rusqlite::{params, OptionalExtension};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Component, Path, PathBuf};

#[cfg(feature = "vault")]
use pfs_storage_contract::{DeviceBinding, StorageProvider, StorageTarget};
#[cfg(feature = "vault")]
use pfs_storage_registry::{persist_plugin, save_capability_report, PluginRegistry};
#[cfg(feature = "vault")]
use pfs_transfer::{
    download_blob_range_or_full, evaluate_source_release, migrate_primary_storage,
    parse_nonce0_hex, upload_blob_resumable, MigrationReport, SourceReleaseDecision,
    SourceReleaseRequest, StagingArea, TransferContext, TransferResult,
};
#[cfg(feature = "vault")]
use pfs_vault::VaultKeys;
#[cfg(feature = "vault")]
use std::sync::Arc;

#[cfg(feature = "backup")]
use pfs_model::{sanitize_filename, sha256_hex};
#[cfg(feature = "backup")]
use pfs_transfer::{inspect_recovery, verify_recovery};

#[cfg(feature = "filing")]
use pfs_facets::{
    advance_filing_cursor, attach_and_scan_readonly, capture_history_point,
    compute_exact_duplicates, detect_link_split, execute_filing_asset, export_point_directory,
    register_filing_event, resolve_link_split, restore_history_layers, DedupReport,
    FilingExecutionOutcome, SplitEvidence,
};

#[cfg(feature = "publisher")]
use pfs_sync::{
    dispatch_gc_target, get_publisher_state, handoff_epoch, init_publisher, plan_and_fence_gc,
    publish_next_command, purge_gc_intent, record_independent_backup,
    sweep_pending_gc_intents_after_restart, CommitArtifacts, GcPlanResult, GcTargetState,
    PublishResult, PublisherMode, PublisherState,
};

/// Build a canonical `ErrorCode::FeatureDisabled` error for uncompiled SDK capabilities.
pub fn feature_disabled(feature: &str, action: &str) -> PfsError {
    PfsError::new(
        ErrorCode::FeatureDisabled,
        format!(
            "action '{}' requires SDK feature '{}' which is not compiled into this host build",
            action, feature
        ),
        format!(
            "Rebuild host with `--features {}` or run this action on a host that enables it.",
            feature
        ),
    )
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct ListChildrenCursor {
    node_id: String,
    offset: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct FacetCursorCheck {
    epoch: Option<String>,
    seq: i64,
    local_scan_rev: i64,
    rule_rev: String,
    policy_rev: i64,
    filter_hash: String,
    order_hash: String,
    time_bucket: String,
    offset: usize,
}

enum HandleSource {
    LocalFile {
        path: PathBuf,
        size: u64,
    },
    #[cfg(feature = "vault")]
    ManagedBlob {
        instance_id: String,
        scope: String,
        locator: String,
        target_version: Option<String>,
        nonce0: [u8; 24],
        cipher_size: u64,
        plain_size: u64,
    },
}

struct OpenHandleState {
    handle: ReadHandle,
    source: HandleSource,
}

#[cfg(feature = "backup")]
#[derive(Debug, Clone)]
struct StoredRestorePlan {
    root_id: String,
    target: RestoreTarget,
}

/// Primary entry point shared by Desktop, Mobile (FFI/UniFFI), Worker, and Recovery CLI.
pub struct PfsSdk {
    db: CatalogDb,
    space_id: String,
    device_id: String,
    host_id: String,
    space_dir: Option<PathBuf>,
    vault_id: Option<String>,
    staging_dir: Option<PathBuf>,
    writer_lock: Option<WriterLock>,
    open_handles: BTreeMap<String, OpenHandleState>,
    closed_handles: BTreeSet<String>,
    #[cfg(feature = "vault")]
    registry: PluginRegistry,
    #[cfg(feature = "vault")]
    providers: BTreeMap<String, Arc<dyn StorageProvider>>,
    #[cfg(feature = "vault")]
    vault_keys: Option<VaultKeys>,
    #[cfg(feature = "backup")]
    restore_plans: BTreeMap<String, StoredRestorePlan>,
}

impl PfsSdk {
    /// Static version/feature manifest usable before opening a catalog database.
    pub fn describe_static() -> VersionsAndFeatures {
        let mut enabled_features = Vec::new();
        if cfg!(feature = "base") {
            enabled_features.push("base".to_string());
        }
        if cfg!(feature = "vault") {
            enabled_features.push("vault".to_string());
        }
        if cfg!(feature = "filing") {
            enabled_features.push("filing".to_string());
        }
        if cfg!(feature = "publisher") {
            enabled_features.push("publisher".to_string());
        }
        if cfg!(feature = "backup") {
            enabled_features.push("backup".to_string());
        }
        if enabled_features.is_empty() {
            enabled_features.push("base".to_string());
        }
        VersionsAndFeatures {
            sdk_api: SDK_API_VERSION,
            plugin_api: PLUGIN_API_VERSION,
            db_schema_version: DB_SCHEMA_VERSION,
            vault_format_version: VAULT_FORMAT_VERSION,
            command_schema_min_read: 1,
            command_schema_max_write: COMMAND_SCHEMA_CURRENT,
            enabled_features,
        }
    }

    /// Open a persistent SQLite-backed SDK session.
    pub fn open(db_path: &Path, space_id: &str, device_id: &str) -> PfsResult<Self> {
        Self::open_with_config(SdkConfig::persistent(
            db_path.to_path_buf(),
            space_id,
            device_id,
        ))
    }

    /// Open an isolated in-memory SDK session (for tests and dry-runs).
    pub fn open_in_memory(space_id: &str, device_id: &str) -> PfsResult<Self> {
        Self::open_with_config(SdkConfig::in_memory(space_id, device_id))
    }

    /// Open an SDK session with explicit configuration (optional writer lock, host ID, staging dir).
    pub fn open_with_config(cfg: SdkConfig) -> PfsResult<Self> {
        let writer_lock = if cfg.acquire_writer_lock {
            let lock_dir = cfg.space_dir.as_deref().ok_or_else(|| {
                PfsError::invalid("acquire_writer_lock requires space_dir or persistent db_path")
            })?;
            Some(WriterLock::acquire(
                lock_dir,
                format!("{}:{}", cfg.device_id, cfg.host_id),
            )?)
        } else {
            None
        };

        let db = match &cfg.db_path {
            Some(path) => CatalogDb::open(path)?,
            None => CatalogDb::open_in_memory()?,
        };
        db.ensure_space(&cfg.space_id, cfg.vault_id.as_deref())?;

        #[cfg(feature = "vault")]
        let registry = build_builtin_plugin_registry(&db, &cfg.device_id)?;

        Ok(Self {
            db,
            space_id: cfg.space_id,
            device_id: cfg.device_id,
            host_id: cfg.host_id,
            space_dir: cfg.space_dir,
            vault_id: cfg.vault_id,
            staging_dir: cfg.staging_dir,
            writer_lock,
            open_handles: BTreeMap::new(),
            closed_handles: BTreeSet::new(),
            #[cfg(feature = "vault")]
            registry,
            #[cfg(feature = "vault")]
            providers: BTreeMap::new(),
            #[cfg(feature = "vault")]
            vault_keys: None,
            #[cfg(feature = "backup")]
            restore_plans: BTreeMap::new(),
        })
    }

    pub fn db(&self) -> &CatalogDb {
        &self.db
    }

    pub fn db_mut(&mut self) -> &mut CatalogDb {
        &mut self.db
    }

    pub fn space_id(&self) -> &str {
        &self.space_id
    }

    pub fn device_id(&self) -> &str {
        &self.device_id
    }

    pub fn host_id(&self) -> &str {
        &self.host_id
    }

    pub fn vault_id(&self) -> Option<&str> {
        self.vault_id.as_deref()
    }

    pub fn space_dir(&self) -> Option<&Path> {
        self.space_dir.as_deref()
    }

    pub fn set_host_id(&mut self, host_id: impl Into<String>) {
        self.host_id = host_id.into();
    }

    pub fn set_vault_id(&mut self, vault_id: impl Into<String>) -> PfsResult<()> {
        let vid = vault_id.into();
        self.db.ensure_space(&self.space_id, Some(&vid))?;
        self.vault_id = Some(vid);
        Ok(())
    }

    pub fn set_staging_dir(&mut self, dir: PathBuf) {
        self.staging_dir = Some(dir);
    }

    // -------------------------------------------------------------------------
    // Single-owner local queue writer lock (W01, §6.2.1)
    // -------------------------------------------------------------------------

    pub fn acquire_writer_lock(&mut self, space_dir: &Path, owner_id: &str) -> PfsResult<()> {
        if self.writer_lock.is_some() {
            return Ok(());
        }
        let lock = WriterLock::acquire(space_dir, owner_id)?;
        self.space_dir = Some(space_dir.to_path_buf());
        self.writer_lock = Some(lock);
        Ok(())
    }

    pub fn release_writer_lock(&mut self) -> PfsResult<()> {
        if let Some(lock) = self.writer_lock.take() {
            lock.release()?;
        }
        Ok(())
    }

    pub fn has_writer_lock(&self) -> bool {
        self.writer_lock.is_some()
    }

    // -------------------------------------------------------------------------
    // §6.3 SDK.describe()
    // -------------------------------------------------------------------------

    pub fn describe(&self) -> VersionsAndFeatures {
        Self::describe_static()
    }

    // -------------------------------------------------------------------------
    // §6.3 Storage.list_plugins() / Storage.probe() + provider management
    // -------------------------------------------------------------------------

    pub fn storage_list_plugins(&self) -> PfsResult<Vec<SdkPluginDescriptor>> {
        #[cfg(feature = "vault")]
        {
            Ok(self
                .registry
                .list_plugins()
                .into_iter()
                .map(Into::into)
                .collect())
        }
        #[cfg(not(feature = "vault"))]
        {
            Err(feature_disabled("vault", "storage.list_plugins"))
        }
    }

    pub fn storage_list_instances(&self) -> PfsResult<Vec<SdkStorageInstanceState>> {
        #[cfg(feature = "vault")]
        {
            let mut stmt = self
                .db
                .conn()
                .prepare_cached(
                    "SELECT i.instance_id, i.space_id, i.plugin_id, i.display_name, r.role,
                            i.failure_domain, i.root_identity, i.state, b.state
                     FROM storage_instances i
                     LEFT JOIN storage_roles r
                       ON r.space_id = i.space_id AND r.instance_id = i.instance_id
                     LEFT JOIN storage_bindings b
                       ON b.device_id = ?2 AND b.instance_id = i.instance_id
                     WHERE i.space_id = ?1
                     ORDER BY i.instance_id",
                )
                .map_err(map_sql_err)?;
            let rows = stmt
                .query_map(params![self.space_id, self.device_id], |r| {
                    Ok(SdkStorageInstanceState {
                        instance_id: r.get(0)?,
                        space_id: r.get(1)?,
                        plugin_id: r.get(2)?,
                        display_name: r.get(3)?,
                        role: r.get(4)?,
                        failure_domain: r.get(5)?,
                        root_identity: r.get(6)?,
                        state: r.get(7)?,
                        binding_state: r.get(8)?,
                    })
                })
                .map_err(map_sql_err)?;
            let mut out = Vec::new();
            for row in rows {
                out.push(row.map_err(map_sql_err)?);
            }
            Ok(out)
        }
        #[cfg(not(feature = "vault"))]
        {
            Err(feature_disabled("vault", "storage.list_instances"))
        }
    }

    pub fn storage_probe(
        &self,
        instance_id: &str,
        consent: ProbeConsent,
    ) -> PfsResult<SdkCapabilityReport> {
        #[cfg(feature = "vault")]
        {
            let provider = self.providers.get(instance_id).ok_or_else(|| {
                PfsError::new(
                    ErrorCode::SourceOffline,
                    format!("storage instance '{}' is not connected in this host", instance_id),
                    "Connect a device binding for this instance before probing.",
                )
            })?;
            let report = provider.probe(&consent.scope, consent.allow_write_test)?;
            // Persist capability report if a matching device binding exists in catalog.
            let has_binding: bool = self
                .db
                .conn()
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM storage_bindings WHERE device_id=?1 AND instance_id=?2)",
                    params![report.device_id, report.instance_id],
                    |r| r.get(0),
                )
                .unwrap_or(false);
            if has_binding {
                save_capability_report(&self.db, &report)?;
            }
            Ok(report.into())
        }
        #[cfg(not(feature = "vault"))]
        {
            let _ = (instance_id, consent);
            Err(feature_disabled("vault", "storage.probe"))
        }
    }

    #[cfg(feature = "vault")]
    pub fn register_provider(&mut self, provider: Arc<dyn StorageProvider>) {
        self.providers
            .insert(provider.instance_id().to_string(), provider);
    }

    #[cfg(feature = "vault")]
    pub fn get_provider(&self, instance_id: &str) -> Option<Arc<dyn StorageProvider>> {
        self.providers.get(instance_id).cloned()
    }

    #[cfg(feature = "vault")]
    pub fn providers_map(&self) -> &BTreeMap<String, Arc<dyn StorageProvider>> {
        &self.providers
    }

    #[cfg(feature = "vault")]
    pub fn connect_binding(
        &mut self,
        binding: &DeviceBinding,
    ) -> PfsResult<Arc<dyn StorageProvider>> {
        let provider = self.registry.connect(binding)?;
        self.providers
            .insert(binding.instance_id.clone(), provider.clone());
        Ok(provider)
    }

    #[cfg(feature = "vault")]
    pub fn set_vault_keys(&mut self, keys: VaultKeys) {
        self.vault_id = Some(keys.vault_id.clone());
        let _ = self.db.ensure_space(&self.space_id, Some(&keys.vault_id));
        self.vault_keys = Some(keys);
    }

    #[cfg(feature = "vault")]
    pub fn vault_keys(&self) -> Option<&VaultKeys> {
        self.vault_keys.as_ref()
    }

    // -------------------------------------------------------------------------
    // §6.3 Catalog.attach_source / list_children / query / facets / explain / locations
    // -------------------------------------------------------------------------

    pub fn catalog_attach_source(
        &mut self,
        grant: SourceGrant,
        options: ScanOptions,
    ) -> PfsResult<ScanJobResult> {
        if grant.source_id.trim().is_empty() {
            return Err(PfsError::invalid("source_id must not be empty"));
        }
        let source_kind = if grant.source_kind.trim().is_empty() {
            "local_readonly".to_string()
        } else {
            grant.source_kind.clone()
        };
        let grant_ref = if !grant.grant_ref.trim().is_empty() {
            grant.grant_ref.clone()
        } else if let Some(ref p) = grant.root_path {
            p.to_string_lossy().to_string()
        } else {
            String::new()
        };

        let payload_json = serde_json::json!({
            "source_id": grant.source_id,
            "space_id": self.space_id,
            "kind": source_kind,
            "read_only": options.read_only && grant.read_only,
            "recursive": options.recursive,
            "follow_symlinks": options.follow_symlinks,
        })
        .to_string();
        let input_rev = format!("grant:{}", now_ms());
        let job_id = self.db.enqueue_job(
            "source_scan",
            &format!("{}:{}", self.space_id, grant.source_id),
            None,
            None,
            &input_rev,
            &payload_json,
        )?;

        if options.execute_local_scan {
            #[cfg(feature = "filing")]
            {
                let root = grant
                    .root_path
                    .clone()
                    .or_else(|| {
                        if grant_ref.is_empty() {
                            None
                        } else {
                            Some(PathBuf::from(&grant_ref))
                        }
                    })
                    .ok_or_else(|| {
                        PfsError::invalid("execute_local_scan requires grant.root_path or grant_ref")
                    })?;
                self.db.update_job_state(&job_id, "running", None)?;
                match attach_and_scan_readonly(&mut self.db, &self.space_id, &grant.source_id, &root)
                {
                    Ok(summary) => {
                        let sdk_sum: SdkScanSummary = summary.into();
                        let cp = serde_json::to_string(&sdk_sum).unwrap_or_else(|_| "{}".into());
                        self.db.update_job_state(&job_id, "done", Some(&cp))?;
                        return Ok(ScanJobResult {
                            job_id,
                            source_id: grant.source_id,
                            state: JobState::Done,
                            summary: Some(sdk_sum),
                        });
                    }
                    Err(err) => {
                        let st = if err.code == ErrorCode::SourceOffline
                            || err.code == ErrorCode::PermissionRequired
                        {
                            "paused"
                        } else {
                            "failed"
                        };
                        let cp = serde_json::json!({"error_code": err.code, "message": err.message})
                            .to_string();
                        let _ = self.db.update_job_state(&job_id, st, Some(&cp));
                        return Err(err);
                    }
                }
            }
            #[cfg(not(feature = "filing"))]
            {
                let _ = self.db.update_job_state(&job_id, "cancelled", None);
                return Err(feature_disabled("filing", "catalog.attach_source(local_scan)"));
            }
        }

        // Register read-only source grant without performing a POSIX scan (used by base / mobile SAF/MediaStore).
        self.db
            .conn()
            .execute(
                "INSERT INTO sources (source_id, space_id, kind, display_name, grant_ref, status, scan_rev)
                 VALUES (?1, ?2, ?3, ?4, ?5, 'active', 0)
                 ON CONFLICT(source_id) DO UPDATE SET
                   display_name = excluded.display_name,
                   grant_ref = excluded.grant_ref,
                   status = 'active'",
                params![
                    grant.source_id,
                    self.space_id,
                    source_kind,
                    grant.display_name,
                    grant_ref
                ],
            )
            .map_err(map_sql_err)?;

        Ok(ScanJobResult {
            job_id,
            source_id: grant.source_id,
            state: JobState::Queued,
            summary: None,
        })
    }

    pub fn catalog_list_children(
        &self,
        node_id: &str,
        cursor: Option<&str>,
        page_size: usize,
    ) -> PfsResult<Page<NodeItem>> {
        let limit = page_size.clamp(1, MAX_PAGE_SIZE);
        let offset = if let Some(tok) = cursor {
            let decoded = decode_list_cursor(tok)?;
            if decoded.node_id != node_id {
                return Err(PfsError::new(
                    ErrorCode::CursorExpired,
                    "list_children cursor does not match requested node_id",
                    "Restart listing from the first page.",
                ));
            }
            decoded.offset
        } else {
            0
        };
        let anchor = current_anchor(&self.db, &self.space_id, "r0")?;

        if let Some(view_id) = node_id.strip_prefix("view:") {
            let row: Option<(String, String)> = self
                .db
                .conn()
                .query_row(
                    "SELECT query_ast_json, rule_rev FROM views WHERE space_id=?1 AND view_id=?2",
                    params![self.space_id, view_id],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()
                .map_err(map_sql_err)?;
            let Some((ast_json, rule_rev)) = row else {
                return Err(PfsError::not_found(format!("view '{}' not found", view_id)));
            };
            let ast: QueryAst = serde_json::from_str(&ast_json)
                .map_err(|e| PfsError::invalid(format!("invalid view query AST: {}", e)))?;
            return list_facet_children(
                &self.db,
                &self.space_id,
                view_id,
                node_id,
                &ast,
                None,
                &rule_rev,
                limit,
            );
        }

        let all_items: Vec<NodeItem> = match node_id {
            "root" | "" => vec![
                NodeItem {
                    node_id: "managed".into(),
                    projection_id: None,
                    asset_id: None,
                    label: "Managed Space".into(),
                    node_kind: "canonical_root".into(),
                    count: None,
                    capability: managed_dir_capability(),
                },
                NodeItem {
                    node_id: "collections".into(),
                    projection_id: None,
                    asset_id: None,
                    label: "Collections".into(),
                    node_kind: "collection_root".into(),
                    count: None,
                    capability: collection_root_capability(),
                },
                NodeItem {
                    node_id: "facets".into(),
                    projection_id: None,
                    asset_id: None,
                    label: "Facets".into(),
                    node_kind: "facet_root".into(),
                    count: None,
                    capability: NodeCapability::read_only_view(),
                },
                NodeItem {
                    node_id: "views".into(),
                    projection_id: None,
                    asset_id: None,
                    label: "Smart Views".into(),
                    node_kind: "view_root".into(),
                    count: None,
                    capability: NodeCapability::read_only_view(),
                },
                NodeItem {
                    node_id: "trash".into(),
                    projection_id: None,
                    asset_id: None,
                    label: "Trash".into(),
                    node_kind: "trash".into(),
                    count: None,
                    capability: trash_capability(),
                },
            ],
            "facets" => ["core.kind", "core.year", "core.month", "core.place", "core.person", "collection.id", "label.id"]
                .iter()
                .map(|dim| NodeItem {
                    node_id: format!("facet:{}", dim),
                    projection_id: None,
                    asset_id: None,
                    label: (*dim).to_string(),
                    node_kind: "facet_dimension".into(),
                    count: None,
                    capability: NodeCapability::read_only_view(),
                })
                .collect(),
            "collections" => {
                let mut stmt = self
                    .db
                    .conn()
                    .prepare_cached(
                        "SELECT c.collection_id, c.name,
                                (SELECT count(*) FROM collection_members m
                                 WHERE m.collection_id = c.collection_id AND m.present = 1)
                         FROM collections c WHERE c.space_id = ?1 ORDER BY c.name, c.collection_id",
                    )
                    .map_err(map_sql_err)?;
                let rows = stmt
                    .query_map(params![self.space_id], |r| {
                        let cid: String = r.get(0)?;
                        let name: String = r.get(1)?;
                        let cnt: i64 = r.get(2)?;
                        Ok(NodeItem {
                            node_id: format!("collection:{}", cid),
                            projection_id: None,
                            asset_id: None,
                            label: name,
                            node_kind: "collection".into(),
                            count: Some(cnt.max(0) as usize),
                            capability: collection_root_capability(),
                        })
                    })
                    .map_err(map_sql_err)?;
                rows.collect::<Result<Vec<_>, _>>().map_err(map_sql_err)?
            }
            "views" => {
                let mut stmt = self
                    .db
                    .conn()
                    .prepare_cached(
                        "SELECT view_id, name FROM views WHERE space_id = ?1 ORDER BY name, view_id",
                    )
                    .map_err(map_sql_err)?;
                let rows = stmt
                    .query_map(params![self.space_id], |r| {
                        let vid: String = r.get(0)?;
                        let name: String = r.get(1)?;
                        Ok(NodeItem {
                            node_id: format!("view:{}", vid),
                            projection_id: None,
                            asset_id: None,
                            label: name,
                            node_kind: "view".into(),
                            count: None,
                            capability: NodeCapability::read_only_view(),
                        })
                    })
                    .map_err(map_sql_err)?;
                rows.collect::<Result<Vec<_>, _>>().map_err(map_sql_err)?
            }
            "trash" => {
                let mut stmt = self
                    .db
                    .conn()
                    .prepare_cached(
                        "SELECT asset_id, display_name FROM assets
                         WHERE space_id = ?1 AND lifecycle = 'trashed'
                         ORDER BY changed_seq DESC, asset_id",
                    )
                    .map_err(map_sql_err)?;
                let rows = stmt
                    .query_map(params![self.space_id], |r| {
                        let aid: String = r.get(0)?;
                        let name: String = r.get(1)?;
                        Ok(NodeItem {
                            node_id: format!("trash:{}", aid),
                            projection_id: None,
                            asset_id: Some(aid),
                            label: name,
                            node_kind: "trashed_asset".into(),
                            count: None,
                            capability: trash_capability(),
                        })
                    })
                    .map_err(map_sql_err)?;
                rows.collect::<Result<Vec<_>, _>>().map_err(map_sql_err)?
            }
            "managed" => {
                let mut stmt = self
                    .db
                    .conn()
                    .prepare_cached(
                        "SELECT entry_id, asset_id, name, entry_kind, origin
                         FROM entries
                         WHERE space_id = ?1 AND parent_entry_id IS NULL AND lifecycle = 'active'
                         ORDER BY name, entry_id",
                    )
                    .map_err(map_sql_err)?;
                let rows = stmt
                    .query_map(params![self.space_id], |r| {
                        let eid: String = r.get(0)?;
                        let aid: Option<String> = r.get(1)?;
                        let name: String = r.get(2)?;
                        let ekind: String = r.get(3)?;
                        let origin: String = r.get(4)?;
                        Ok(NodeItem {
                            node_id: eid,
                            projection_id: None,
                            asset_id: aid,
                            label: name,
                            node_kind: ekind,
                            count: None,
                            capability: entry_capability(&origin),
                        })
                    })
                    .map_err(map_sql_err)?;
                rows.collect::<Result<Vec<_>, _>>().map_err(map_sql_err)?
            }
            _ if node_id.starts_with("collection:") => {
                let cid = &node_id["collection:".len()..];
                let mut stmt = self
                    .db
                    .conn()
                    .prepare_cached(
                        "SELECT a.asset_id, a.display_name
                         FROM collection_members m
                         JOIN assets a ON a.asset_id = m.asset_id
                         WHERE m.collection_id = ?1 AND m.present = 1
                           AND a.space_id = ?2 AND a.lifecycle = 'active'
                         ORDER BY a.display_name, a.asset_id",
                    )
                    .map_err(map_sql_err)?;
                let rows = stmt
                    .query_map(params![cid, self.space_id], |r| {
                        let aid: String = r.get(0)?;
                        let name: String = r.get(1)?;
                        let mut cap = NodeCapability::read_only_view();
                        cap.remove_from_collection = true;
                        Ok(NodeItem {
                            node_id: format!("collection:{}:{}", cid, aid),
                            projection_id: None,
                            asset_id: Some(aid),
                            label: name,
                            node_kind: "collection_item".into(),
                            count: None,
                            capability: cap,
                        })
                    })
                    .map_err(map_sql_err)?;
                rows.collect::<Result<Vec<_>, _>>().map_err(map_sql_err)?
            }
            _ => {
                // Treat node_id as an `entries.entry_id` directory node.
                let mut stmt = self
                    .db
                    .conn()
                    .prepare_cached(
                        "SELECT entry_id, asset_id, name, entry_kind, origin
                         FROM entries
                         WHERE space_id = ?1 AND parent_entry_id = ?2 AND lifecycle = 'active'
                         ORDER BY entry_kind DESC, name, entry_id",
                    )
                    .map_err(map_sql_err)?;
                let rows = stmt
                    .query_map(params![self.space_id, node_id], |r| {
                        let eid: String = r.get(0)?;
                        let aid: Option<String> = r.get(1)?;
                        let name: String = r.get(2)?;
                        let ekind: String = r.get(3)?;
                        let origin: String = r.get(4)?;
                        Ok(NodeItem {
                            node_id: eid,
                            projection_id: None,
                            asset_id: aid,
                            label: name,
                            node_kind: ekind,
                            count: None,
                            capability: entry_capability(&origin),
                        })
                    })
                    .map_err(map_sql_err)?;
                rows.collect::<Result<Vec<_>, _>>().map_err(map_sql_err)?
            }
        };

        let end = (offset + limit).min(all_items.len());
        let slice = if offset >= all_items.len() {
            Vec::new()
        } else {
            all_items[offset..end].to_vec()
        };
        let next_cursor = if end < all_items.len() {
            Some(encode_list_cursor(&ListChildrenCursor {
                node_id: node_id.to_string(),
                offset: end,
            }))
        } else {
            None
        };
        Ok(Page {
            items: slice,
            next_cursor,
            anchor: Some(anchor),
            partial: false,
            warnings: vec![],
        })
    }

    pub fn catalog_query(
        &self,
        rule: &QueryAst,
        anchor: Option<&QueryAnchor>,
        cursor: Option<&str>,
        page_size: usize,
    ) -> PfsResult<Page<AssetSummary>> {
        let rule_rev = anchor.map(|a| a.rule_rev.as_str()).unwrap_or("r0");
        if let Some(expected_anchor) = anchor {
            let live = current_anchor(&self.db, &self.space_id, rule_rev)?;
            if expected_anchor.epoch != live.epoch
                || expected_anchor.seq != live.seq
                || expected_anchor.local_scan_rev != live.local_scan_rev
                || expected_anchor.policy_rev != live.policy_rev
            {
                return Err(PfsError::new(
                    ErrorCode::CursorExpired,
                    "provided query anchor no longer matches current catalog snapshot",
                    "Refresh anchor and restart pagination from page 1.",
                ));
            }
        }
        query_assets(&self.db, &self.space_id, rule, rule_rev, cursor, page_size)
    }

    pub fn catalog_facets(
        &self,
        rule: &QueryAst,
        dimension: &str,
        cursor: Option<&str>,
        page_size: usize,
    ) -> PfsResult<Page<Bucket>> {
        let limit = page_size.clamp(1, MAX_PAGE_SIZE);
        let Some(tok) = cursor else {
            return compute_facets(&self.db, &self.space_id, rule, dimension, "r0", limit);
        };

        let raw = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .decode(tok)
            .map_err(|_| {
                PfsError::new(
                    ErrorCode::CursorExpired,
                    "malformed facet cursor",
                    "Restart facet pagination from page 1.",
                )
            })?;
        let decoded: FacetCursorCheck = serde_json::from_slice(&raw).map_err(|_| {
            PfsError::new(
                ErrorCode::CursorExpired,
                "unparseable facet cursor",
                "Restart facet pagination from page 1.",
            )
        })?;
        let live = current_anchor(&self.db, &self.space_id, &decoded.rule_rev)?;
        let expected_ohash = pfs_model::sha256_hex(dimension.as_bytes());
        if decoded.epoch != live.epoch
            || decoded.seq != live.seq
            || decoded.local_scan_rev != live.local_scan_rev
            || decoded.policy_rev != live.policy_rev
            || decoded.filter_hash != rule.filter_hash()
            || decoded.order_hash != expected_ohash
        {
            return Err(PfsError::new(
                ErrorCode::CursorExpired,
                "facet cursor no longer matches current snapshot anchor",
                "Restart facet pagination from page 1.",
            ));
        }

        let full = compute_facets(
            &self.db,
            &self.space_id,
            rule,
            dimension,
            &decoded.rule_rev,
            MAX_PAGE_SIZE,
        )?;
        let offset = decoded.offset;
        let end = (offset + limit).min(full.items.len());
        let items = if offset >= full.items.len() {
            Vec::new()
        } else {
            full.items[offset..end].to_vec()
        };
        let next_cursor = if end < full.items.len() {
            let next_tok = FacetCursorCheck {
                offset: end,
                ..decoded
            };
            Some(
                base64::engine::general_purpose::URL_SAFE_NO_PAD
                    .encode(serde_json::to_vec(&next_tok).unwrap_or_default()),
            )
        } else {
            None
        };
        Ok(Page {
            items,
            next_cursor,
            anchor: full.anchor,
            partial: full.partial,
            warnings: full.warnings,
        })
    }

    pub fn catalog_explain(
        &self,
        view_id: Option<&str>,
        asset_id: &str,
        anchor: Option<&QueryAnchor>,
        rule: Option<&QueryAst>,
    ) -> PfsResult<ExplainResult> {
        let ast: QueryAst = if let Some(r) = rule {
            r.clone()
        } else if let Some(vid) = view_id {
            let ast_json: String = self
                .db
                .conn()
                .query_row(
                    "SELECT query_ast_json FROM views WHERE space_id = ?1 AND view_id = ?2",
                    params![self.space_id, vid],
                    |r| r.get(0),
                )
                .optional()
                .map_err(map_sql_err)?
                .ok_or_else(|| PfsError::not_found(format!("view '{}' not found", vid)))?;
            serde_json::from_str(&ast_json)
                .map_err(|e| PfsError::invalid(format!("invalid saved view AST: {}", e)))?
        } else {
            return Err(PfsError::invalid(
                "catalog_explain requires either view_id or an explicit QueryAst rule",
            ));
        };

        let mut res = explain_asset(&self.db, &self.space_id, view_id, &ast, asset_id)?;
        if let Some(a) = anchor {
            res.evidence_chain.push(format!(
                "anchor(seq={},local_scan_rev={},rule_rev={})",
                a.seq, a.local_scan_rev, a.rule_rev
            ));
        }
        Ok(res)
    }

    pub fn catalog_locations(&self, asset_id: &str) -> PfsResult<OriginsAndProtection> {
        asset_locations(&self.db, asset_id)
    }

    pub fn export_managed_catalog_json(&self) -> PfsResult<serde_json::Value> {
        self.db.export_managed_catalog_json(&self.space_id)
    }

    // -------------------------------------------------------------------------
    // §6.3 Commands.preview() / Commands.commit() + receipt queries
    // -------------------------------------------------------------------------

    pub fn commands_preview(
        &self,
        intent: &OperationCommand,
        expected_revs: Option<ExpectedRevs>,
        ttl_ms: Option<i64>,
    ) -> PfsResult<CommandPlan> {
        let mut cmd = intent.clone();
        if let Some(revs) = expected_revs {
            if revs.base_rev.is_some() {
                cmd.base_rev = revs.base_rev;
            }
            if revs.expected_name_rev.is_some() {
                cmd.expected_name_rev = revs.expected_name_rev;
            }
            if revs.expected_parent_rev.is_some() {
                cmd.expected_parent_rev = revs.expected_parent_rev;
            }
        }
        preview_command(&self.db, &cmd, ttl_ms)
    }

    pub fn commands_commit(
        &mut self,
        plan_id: &str,
        op_id: &str,
        mode: CommandMode,
    ) -> PfsResult<ReceiptBundle> {
        if !op_id.trim().is_empty() {
            let intent_json: Option<String> = self
                .db
                .conn()
                .query_row(
                    "SELECT intent_json FROM command_plans WHERE plan_id = ?1",
                    params![plan_id],
                    |r| r.get(0),
                )
                .optional()
                .map_err(map_sql_err)?;
            if let Some(json) = intent_json {
                let stored: OperationCommand = serde_json::from_str(&json)
                    .map_err(|e| PfsError::integrity(format!("corrupt command_plan: {}", e)))?;
                if stored.op_id != op_id {
                    return Err(PfsError::invalid(format!(
                        "op_id '{}' does not match plan '{}' op_id '{}'",
                        op_id, plan_id, stored.op_id
                    )));
                }
            }
        }
        commit_plan(&mut self.db, plan_id, mode)
    }

    pub fn commands_submit(
        &mut self,
        intent: &OperationCommand,
        mode: CommandMode,
    ) -> PfsResult<ReceiptBundle> {
        submit_command(&mut self.db, intent, mode)
    }

    pub fn commands_get_receipt(&self, op_id: &str) -> PfsResult<Option<ReceiptBundle>> {
        get_receipt_bundle(&self.db, op_id)
    }

    pub fn commands_list_receipts(&self, space_id: Option<&str>) -> PfsResult<Vec<ReceiptBundle>> {
        let sid = space_id.unwrap_or(&self.space_id);
        let mut stmt = self
            .db
            .conn()
            .prepare_cached(
                "SELECT op_id FROM operations WHERE space_id = ?1 ORDER BY rowid ASC",
            )
            .map_err(map_sql_err)?;
        let op_ids: Vec<String> = stmt
            .query_map(params![sid], |r| r.get(0))
            .map_err(map_sql_err)?
            .collect::<Result<Vec<_>, _>>()
            .map_err(map_sql_err)?;
        let mut out = Vec::with_capacity(op_ids.len());
        for op_id in op_ids {
            if let Some(bundle) = get_receipt_bundle(&self.db, &op_id)? {
                out.push(bundle);
            }
        }
        Ok(out)
    }

    pub fn commands_mark_needs_review(&mut self, op_id: &str, reason: &str) -> PfsResult<()> {
        mark_operation_needs_review(&mut self.db, op_id, reason)
    }

    pub fn commands_list_pending(&self) -> PfsResult<Vec<OperationCommand>> {
        list_pending_operations(&self.db, &self.space_id)
    }

    // -------------------------------------------------------------------------
    // §6.3 Content.open() / Content.read_at() / Content.close()
    // -------------------------------------------------------------------------

    pub fn content_open(
        &mut self,
        asset_id: &str,
        rev_id: Option<&str>,
        purpose: ReadPurpose,
    ) -> PfsResult<ReadHandle> {
        let asset_row: Option<(Option<String>, String)> = self
            .db
            .conn()
            .query_row(
                "SELECT current_rev_id, lifecycle FROM assets WHERE space_id = ?1 AND asset_id = ?2",
                params![self.space_id, asset_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()
            .map_err(map_sql_err)?;
        let Some((current_rev_id, _lifecycle)) = asset_row else {
            return Err(PfsError::not_found(format!(
                "asset '{}' not found in space '{}'",
                asset_id, self.space_id
            )));
        };

        // 1. Prefer readable local observed file when no specific managed revision overrides it.
        if rev_id.is_none() {
            if let Some((local_path, size)) = self.find_local_asset_file(asset_id)? {
                let handle_id = format!("hdl-{}", new_uuid());
                let handle = ReadHandle {
                    handle_id: handle_id.clone(),
                    asset_id: asset_id.to_string(),
                    rev_id: current_rev_id,
                    blob_id: None,
                    generation_id: None,
                    instance_id: None,
                    total_plain_bytes: size,
                    served_from_cache: true,
                    purpose,
                    closed: false,
                };
                self.open_handles.insert(
                    handle_id,
                    OpenHandleState {
                        handle: handle.clone(),
                        source: HandleSource::LocalFile {
                            path: local_path,
                            size,
                        },
                    },
                );
                return Ok(handle);
            }
        }

        // 2. Otherwise open a managed encrypted blob revision (requires `vault` feature).
        let target_rev_id = rev_id
            .map(str::to_string)
            .or(current_rev_id)
            .ok_or_else(|| {
                PfsError::new(
                    ErrorCode::SourceOffline,
                    format!("asset '{}' has neither an online local file nor a managed revision", asset_id),
                    "Reconnect local source or wait for managed upload.",
                )
            })?;

        let blob_id: Option<String> = self
            .db
            .conn()
            .query_row(
                "SELECT blob_id FROM asset_revisions WHERE rev_id = ?1 AND asset_id = ?2",
                params![target_rev_id, asset_id],
                |r| r.get(0),
            )
            .optional()
            .map_err(map_sql_err)?
            .flatten();
        let Some(blob_id) = blob_id else {
            return Err(PfsError::new(
                ErrorCode::SourceOffline,
                format!("revision '{}' has no managed blob_id", target_rev_id),
                "Verify local source availability.",
            ));
        };

        #[cfg(not(feature = "vault"))]
        {
            let _ = blob_id;
            Err(feature_disabled("vault", "content.open(managed_blob)"))
        }

        #[cfg(feature = "vault")]
        {
            if self.vault_keys.is_none() {
                return Err(PfsError::new(
                    ErrorCode::PermissionRequired,
                    "vault keys are not unlocked in this SDK session",
                    "Unlock vault keys before opening encrypted managed content.",
                ));
            }
            let plain_size: i64 = self
                .db
                .conn()
                .query_row(
                    "SELECT plain_size FROM blobs WHERE blob_id = ?1 AND space_id = ?2",
                    params![blob_id, self.space_id],
                    |r| r.get(0),
                )
                .map_err(map_sql_err)?;

            let mut stmt = self
                .db
                .conn()
                .prepare_cached(
                    "SELECT g.generation_id, hex(g.nonce0), g.cipher_size,
                            o.instance_id, o.locator, o.target_version
                     FROM blob_generations g
                     JOIN object_replicas o ON o.generation_id = g.generation_id
                     LEFT JOIN storage_roles sr
                       ON sr.space_id = ?2 AND sr.instance_id = o.instance_id
                     WHERE g.blob_id = ?1 AND g.state = 'available'
                       AND o.status IN ('healthy', 'verified')
                     ORDER BY CASE sr.role WHEN 'primary' THEN 0 WHEN 'replica' THEN 1 ELSE 2 END,
                              g.created_seq DESC",
                )
                .map_err(map_sql_err)?;
            let rows = stmt
                .query_map(params![blob_id, self.space_id], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, i64>(2)?,
                        r.get::<_, String>(3)?,
                        r.get::<_, String>(4)?,
                        r.get::<_, Option<String>>(5)?,
                    ))
                })
                .map_err(map_sql_err)?;

            let mut selected = None;
            for row in rows {
                let cand = row.map_err(map_sql_err)?;
                if self.providers.contains_key(&cand.3) {
                    selected = Some(cand);
                    break;
                }
            }
            let Some((generation_id, nonce0_hex, cipher_size, instance_id, locator, target_version)) =
                selected
            else {
                return Err(PfsError::new(
                    ErrorCode::SourceOffline,
                    format!(
                        "no connected storage instance holds a healthy replica for blob '{}'",
                        blob_id
                    ),
                    "Connect a storage instance hosting this blob or read from offline cache.",
                ));
            };

            let nonce0 = parse_nonce0_hex(&nonce0_hex.to_lowercase())?;
            let handle_id = format!("hdl-{}", new_uuid());
            let handle = ReadHandle {
                handle_id: handle_id.clone(),
                asset_id: asset_id.to_string(),
                rev_id: Some(target_rev_id),
                blob_id: Some(blob_id),
                generation_id: Some(generation_id),
                instance_id: Some(instance_id.clone()),
                total_plain_bytes: plain_size.max(0) as u64,
                served_from_cache: false,
                purpose,
                closed: false,
            };
            self.open_handles.insert(
                handle_id,
                OpenHandleState {
                    handle: handle.clone(),
                    source: HandleSource::ManagedBlob {
                        instance_id,
                        scope: self.space_id.clone(),
                        locator,
                        target_version,
                        nonce0,
                        cipher_size: cipher_size.max(0) as u64,
                        plain_size: plain_size.max(0) as u64,
                    },
                },
            );
            Ok(handle)
        }
    }

    pub fn content_read_at(
        &self,
        handle_id: &str,
        offset: u64,
        length: u64,
        allow_full_download: bool,
        cancel: &CancelToken,
    ) -> PfsResult<ContentReadResult> {
        #[cfg(not(feature = "vault"))]
        let _ = allow_full_download;
        if cancel.is_cancelled() {
            return Err(PfsError::new(
                ErrorCode::RetryLater,
                "content read cancelled by caller",
                "Retry read when ready.",
            ));
        }
        if self.closed_handles.contains(handle_id) {
            return Err(PfsError::invalid(format!(
                "read handle '{}' has already been closed",
                handle_id
            )));
        }
        let state = self.open_handles.get(handle_id).ok_or_else(|| {
            PfsError::not_found(format!("read handle '{}' not found", handle_id))
        })?;
        if state.handle.closed {
            return Err(PfsError::invalid(format!(
                "read handle '{}' has already been closed",
                handle_id
            )));
        }

        match &state.source {
            HandleSource::LocalFile { path, size } => {
                if offset >= *size || length == 0 {
                    return Ok(ContentReadResult {
                        bytes: Vec::new(),
                        eof: offset >= *size,
                        is_partial_slice: true,
                        degraded_full_download: false,
                        from_cache: true,
                        total_plain_bytes: *size,
                        warnings: vec![],
                    });
                }
                let mut file = File::open(path).map_err(|e| {
                    PfsError::new(
                        ErrorCode::SourceOffline,
                        format!("failed to open local content file: {}", e),
                        "Verify source mount and read permissions.",
                    )
                })?;
                file.seek(SeekFrom::Start(offset)).map_err(|e| {
                    PfsError::new(
                        ErrorCode::StorageError,
                        format!("seek failed: {}", e),
                        "Verify local file integrity.",
                    )
                })?;
                let to_read = length.min(size.saturating_sub(offset)) as usize;
                let mut out = Vec::with_capacity(to_read);
                let mut buf = [0u8; 65_536];
                while out.len() < to_read {
                    if cancel.is_cancelled() {
                        return Err(PfsError::new(
                            ErrorCode::RetryLater,
                            "content read cancelled mid-stream",
                            "Retry read when ready.",
                        ));
                    }
                    let want = (to_read - out.len()).min(buf.len());
                    let n = file.read(&mut buf[..want]).map_err(|e| {
                        PfsError::new(
                            ErrorCode::StorageError,
                            format!("read failed: {}", e),
                            "Retry or inspect disk health.",
                        )
                    })?;
                    if n == 0 {
                        break;
                    }
                    out.extend_from_slice(&buf[..n]);
                }
                let eof = offset.saturating_add(out.len() as u64) >= *size;
                Ok(ContentReadResult {
                    bytes: out,
                    eof,
                    is_partial_slice: true,
                    degraded_full_download: false,
                    from_cache: true,
                    total_plain_bytes: *size,
                    warnings: vec![],
                })
            }
            #[cfg(feature = "vault")]
            HandleSource::ManagedBlob {
                instance_id,
                scope,
                locator,
                target_version,
                nonce0,
                cipher_size,
                plain_size,
            } => {
                if offset >= *plain_size || length == 0 {
                    return Ok(ContentReadResult {
                        bytes: Vec::new(),
                        eof: offset >= *plain_size,
                        is_partial_slice: true,
                        degraded_full_download: false,
                        from_cache: false,
                        total_plain_bytes: *plain_size,
                        warnings: vec![],
                    });
                }
                let keys = self.vault_keys.as_ref().ok_or_else(|| {
                    PfsError::new(
                        ErrorCode::PermissionRequired,
                        "vault keys are not unlocked",
                        "Unlock vault keys and retry.",
                    )
                })?;
                let provider = self.providers.get(instance_id).ok_or_else(|| {
                    PfsError::new(
                        ErrorCode::SourceOffline,
                        format!("storage provider '{}' disconnected", instance_id),
                        "Reconnect storage instance and retry.",
                    )
                })?;
                if cancel.is_cancelled() {
                    return Err(PfsError::new(
                        ErrorCode::RetryLater,
                        "content read cancelled before storage fetch",
                        "Retry read when ready.",
                    ));
                }
                let target = StorageTarget {
                    instance_id: instance_id.clone(),
                    scope: scope.clone(),
                    locator: locator.clone(),
                    expected_version: target_version.clone(),
                };
                let dl = download_blob_range_or_full(
                    provider.as_ref(),
                    keys,
                    &target,
                    nonce0,
                    *cipher_size,
                    offset,
                    length,
                    allow_full_download,
                )?;
                if cancel.is_cancelled() {
                    return Err(PfsError::new(
                        ErrorCode::RetryLater,
                        "content read cancelled during storage fetch",
                        "Retry read when ready.",
                    ));
                }
                let eof = offset.saturating_add(dl.bytes.len() as u64) >= *plain_size;
                Ok(ContentReadResult {
                    bytes: dl.bytes,
                    eof,
                    is_partial_slice: !dl.degraded_full_download,
                    degraded_full_download: dl.degraded_full_download,
                    from_cache: false,
                    total_plain_bytes: *plain_size,
                    warnings: dl.warnings,
                })
            }
        }
    }

    /// Idempotent handle close (§6.3: repeated close is always safe and succeeds).
    pub fn content_close(&mut self, handle_id: &str) -> PfsResult<()> {
        if self.open_handles.remove(handle_id).is_some() {
            self.closed_handles.insert(handle_id.to_string());
        } else {
            self.closed_handles.insert(handle_id.to_string());
        }
        Ok(())
    }

    fn find_local_asset_file(&self, asset_id: &str) -> PfsResult<Option<(PathBuf, u64)>> {
        let mut stmt = self
            .db
            .conn()
            .prepare_cached(
                "SELECT s.grant_ref, o.relative_path
                 FROM source_observations o
                 JOIN sources s ON s.source_id = o.source_id
                 WHERE o.asset_id = ?1 AND s.space_id = ?2
                   AND o.content_state = 'observed'
                   AND s.status IN ('online', 'active', 'ready', 'connected')
                   AND s.grant_ref IS NOT NULL AND o.relative_path IS NOT NULL
                 ORDER BY o.observed_scan_rev DESC",
            )
            .map_err(map_sql_err)?;
        let rows = stmt
            .query_map(params![asset_id, self.space_id], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
            })
            .map_err(map_sql_err)?;
        for row in rows {
            let (root_str, rel) = row.map_err(map_sql_err)?;
            if let Ok(full) = safe_join_rel(Path::new(&root_str), &rel) {
                if let Ok(meta) = std::fs::metadata(&full) {
                    if meta.is_file() {
                        return Ok(Some((full, meta.len())));
                    }
                }
            }
        }
        Ok(None)
    }

    // -------------------------------------------------------------------------
    // §6.3 Jobs.observe / pause / resume / cancel / list
    // -------------------------------------------------------------------------

    pub fn jobs_observe(&self, job_id: &str) -> PfsResult<JobInfo> {
        self.db
            .conn()
            .query_row(
                "SELECT job_id, kind, dedup_key, instance_id, binding_rev, input_rev,
                        payload_json, checkpoint_json, state
                 FROM jobs WHERE job_id = ?1",
                params![job_id],
                row_to_job_info,
            )
            .optional()
            .map_err(map_sql_err)?
            .ok_or_else(|| PfsError::not_found(format!("job '{}' not found", job_id)))
    }

    pub fn jobs_pause(&self, job_id: &str, reason: Option<&str>) -> PfsResult<JobInfo> {
        let cur = self.jobs_observe(job_id)?;
        match cur.state {
            JobState::Paused => return Ok(cur),
            JobState::Done | JobState::Cancelled => {
                return Err(PfsError::rev_conflict(format!(
                    "cannot pause terminal job '{}' in state '{}'",
                    job_id,
                    cur.state.as_str()
                )));
            }
            _ => {}
        }
        let next_cp = merge_checkpoint_note(cur.checkpoint_json.as_deref(), "pause_reason", reason);
        self.db
            .update_job_state(job_id, "paused", next_cp.as_deref())?;
        self.jobs_observe(job_id)
    }

    pub fn jobs_resume(&self, job_id: &str) -> PfsResult<JobInfo> {
        let cur = self.jobs_observe(job_id)?;
        match cur.state {
            JobState::Queued | JobState::Running => return Ok(cur),
            JobState::Done | JobState::Cancelled => {
                return Err(PfsError::rev_conflict(format!(
                    "cannot resume terminal job '{}' in state '{}'",
                    job_id,
                    cur.state.as_str()
                )));
            }
            JobState::Paused | JobState::Failed | JobState::NeedsReview => {}
        }
        self.db.update_job_state(job_id, "queued", None)?;
        self.jobs_observe(job_id)
    }

    pub fn jobs_cancel(&self, job_id: &str) -> PfsResult<JobInfo> {
        let cur = self.jobs_observe(job_id)?;
        match cur.state {
            JobState::Cancelled => return Ok(cur),
            JobState::Done => {
                return Err(PfsError::rev_conflict(format!(
                    "cannot cancel already completed job '{}'",
                    job_id
                )));
            }
            _ => {}
        }
        self.db.update_job_state(job_id, "cancelled", None)?;
        self.jobs_observe(job_id)
    }

    pub fn jobs_list(&self, states: Option<&[JobState]>) -> PfsResult<Vec<JobInfo>> {
        let mut stmt = self
            .db
            .conn()
            .prepare_cached(
                "SELECT job_id, kind, dedup_key, instance_id, binding_rev, input_rev,
                        payload_json, checkpoint_json, state
                 FROM jobs ORDER BY rowid ASC",
            )
            .map_err(map_sql_err)?;
        let rows = stmt
            .query_map([], row_to_job_info)
            .map_err(map_sql_err)?;
        let mut out = Vec::new();
        for row in rows {
            let job = row.map_err(map_sql_err)?;
            if let Some(filter) = states {
                if !filter.contains(&job.state) {
                    continue;
                }
            }
            out.push(job);
        }
        Ok(out)
    }

    // -------------------------------------------------------------------------
    // §6.3 / §9.2 Restore.inspect() / Restore.verify() / Restore.export()
    // -------------------------------------------------------------------------

    pub fn restore_inspect(
        &mut self,
        root_id: &str,
        target: &RestoreTarget,
    ) -> PfsResult<RestorePlan> {
        #[cfg(feature = "backup")]
        {
            let keys = self.vault_keys.as_ref().ok_or_else(|| {
                PfsError::new(
                    ErrorCode::PermissionRequired,
                    "vault keys must be unlocked before inspecting recovery target",
                    "Derive and load VaultKeys from user passphrase first.",
                )
            })?;
            let raw_report = inspect_recovery(
                &self.db,
                keys,
                &self.providers,
                &self.space_id,
                &target.vault_id,
                &target.scope,
                target.allow_partial,
                target.expected_plain_digests.as_ref(),
            )?;
            let plan_id = format!("rplan-{}", new_uuid());
            self.restore_plans.insert(
                plan_id.clone(),
                StoredRestorePlan {
                    root_id: root_id.to_string(),
                    target: target.clone(),
                },
            );
            Ok(RestorePlan {
                plan_id,
                root_id: root_id.to_string(),
                space_id: self.space_id.clone(),
                vault_id: target.vault_id.clone(),
                scope: target.scope.clone(),
                allow_partial: target.allow_partial,
                report: raw_report.into(),
            })
        }
        #[cfg(not(feature = "backup"))]
        {
            let _ = (root_id, target);
            Err(feature_disabled("backup", "restore.inspect"))
        }
    }

    /// Execute full verification for a previously inspected restore plan (§6.3, §9.2).
    /// Returns `Err(RestoreVerificationError)` containing the FULL `IntegrityReport`
    /// on ANY missing/corrupted/unresolved item unless `allow_partial == true`.
    pub fn restore_verify(
        &self,
        plan_id: &str,
    ) -> Result<IntegrityReport, RestoreVerificationError> {
        #[cfg(feature = "backup")]
        {
            let stored = self.restore_plans.get(plan_id).ok_or_else(|| {
                PfsError::not_found(format!("restore plan '{}' not found", plan_id))
            })?;
            let keys = self.vault_keys.as_ref().ok_or_else(|| {
                PfsError::new(
                    ErrorCode::PermissionRequired,
                    "vault keys must be unlocked before verifying recovery plan",
                    "Derive and load VaultKeys from user passphrase first.",
                )
            })?;
            match verify_recovery(
                &self.db,
                keys,
                &self.providers,
                &self.space_id,
                &stored.target.vault_id,
                &stored.target.scope,
                stored.target.allow_partial,
                stored.target.expected_plain_digests.as_ref(),
            ) {
                Ok(rep) => Ok(rep.into()),
                Err(inc) => Err(RestoreVerificationError {
                    error: inc.error,
                    report: Some(inc.report.into()),
                }),
            }
        }
        #[cfg(not(feature = "backup"))]
        {
            let _ = plan_id;
            Err(feature_disabled("backup", "restore.verify").into())
        }
    }

    /// Verify and export decrypted files + managed catalog JSON + full §9.2 report + SHA-256 manifest.
    /// Strictly refuses incomplete backups unless `allow_partial == true` (§9.2, §15).
    pub fn restore_export(
        &self,
        plan_id: &str,
        export_dir: &Path,
        allow_partial: bool,
    ) -> Result<ExportRecoveryResult, RestoreVerificationError> {
        #[cfg(feature = "backup")]
        {
            let stored = self.restore_plans.get(plan_id).ok_or_else(|| {
                PfsError::not_found(format!("restore plan '{}' not found", plan_id))
            })?;
            let keys = self.vault_keys.as_ref().ok_or_else(|| {
                PfsError::new(
                    ErrorCode::PermissionRequired,
                    "vault keys must be unlocked before exporting recovery data",
                    "Derive and load VaultKeys from user passphrase first.",
                )
            })?;

            // Step 1: full verification BEFORE export.
            let verified: IntegrityReport = match verify_recovery(
                &self.db,
                keys,
                &self.providers,
                &self.space_id,
                &stored.target.vault_id,
                &stored.target.scope,
                allow_partial,
                stored.target.expected_plain_digests.as_ref(),
            ) {
                Ok(rep) => rep.into(),
                Err(inc) => {
                    return Err(RestoreVerificationError {
                        error: inc.error,
                        report: Some(inc.report.into()),
                    });
                }
            };

            let files_dir = export_dir.join("files");
            std::fs::create_dir_all(&files_dir).map_err(|e| {
                PfsError::new(
                    ErrorCode::StorageError,
                    format!("failed to create export directory: {}", e),
                    "Check destination directory permissions.",
                )
            })?;

            // Step 2: decrypt and export every recoverable active asset revision.
            let mut stmt = self
                .db
                .conn()
                .prepare_cached(
                    "SELECT a.asset_id, a.display_name, r.rev_id, r.blob_id
                     FROM assets a
                     JOIN asset_revisions r ON r.rev_id = a.current_rev_id
                     WHERE a.space_id = ?1 AND r.blob_id IS NOT NULL
                     ORDER BY a.asset_id",
                )
                .map_err(map_sql_err)?;
            let assets: Vec<(String, String, String, String)> = stmt
                .query_map(params![self.space_id], |r| {
                    Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
                })
                .map_err(map_sql_err)?
                .collect::<Result<Vec<_>, _>>()
                .map_err(map_sql_err)?;

            let mut exported_files = Vec::new();
            let mut used_rel_paths = BTreeSet::new();
            let mut checksum_lines = Vec::new();

            for (asset_id, display_name, rev_id, blob_id) in assets {
                let mut rep_stmt = self
                    .db
                    .conn()
                    .prepare_cached(
                        "SELECT g.generation_id, hex(g.nonce0), g.cipher_digest,
                                o.instance_id, o.locator, o.target_version
                         FROM blob_generations g
                         JOIN object_replicas o ON o.generation_id = g.generation_id
                         WHERE g.blob_id = ?1 AND g.state = 'available'
                           AND o.status NOT IN ('deleted', 'quarantined')
                         ORDER BY g.created_seq DESC, o.instance_id ASC",
                    )
                    .map_err(map_sql_err)?;
                let candidates: Vec<(String, String, String, String, String, Option<String>)> =
                    rep_stmt
                        .query_map(params![blob_id], |r| {
                            Ok((
                                r.get(0)?,
                                r.get(1)?,
                                r.get(2)?,
                                r.get(3)?,
                                r.get(4)?,
                                r.get(5)?,
                            ))
                        })
                        .map_err(map_sql_err)?
                        .collect::<Result<Vec<_>, _>>()
                        .map_err(map_sql_err)?;

                let mut decrypted_opt: Option<Vec<u8>> = None;
                for (_gid, nonce0_hex, expected_cipher_digest, inst_id, locator, target_ver) in
                    candidates
                {
                    let Some(provider) = self.providers.get(&inst_id) else {
                        continue;
                    };
                    let target = StorageTarget {
                        instance_id: inst_id.clone(),
                        scope: stored.target.scope.clone(),
                        locator: locator.clone(),
                        expected_version: target_ver.clone(),
                    };
                    let Ok(cipher_bytes) = provider.read(&target) else {
                        continue;
                    };
                    if sha256_hex(&cipher_bytes) != expected_cipher_digest {
                        continue;
                    }
                    let Ok(nonce0) = parse_nonce0_hex(&nonce0_hex.to_lowercase()) else {
                        continue;
                    };
                    let Ok(plain) = keys.decrypt_object(&cipher_bytes, Some(&nonce0)) else {
                        continue;
                    };
                    if keys.compute_blob_id(&plain) != blob_id {
                        continue;
                    }
                    decrypted_opt = Some(plain);
                    break;
                }

                let Some(plain) = decrypted_opt else {
                    if !allow_partial {
                        return Err(RestoreVerificationError {
                            error: PfsError::new(
                                ErrorCode::IncompleteBackup,
                                format!(
                                    "failed to decrypt blob '{}' for asset '{}' during export",
                                    blob_id, asset_id
                                ),
                                "Inspect RecoveryReport and provide a healthy replica or pass allow_partial=true.",
                            ),
                            report: Some(verified),
                        });
                    }
                    continue;
                };

                let safe_name = sanitize_filename(&display_name, 200);
                let mut rel_path = safe_name.clone();
                if used_rel_paths.contains(&rel_path) {
                    rel_path = format!("{}_{}", asset_id, safe_name);
                }
                used_rel_paths.insert(rel_path.clone());

                let dest = safe_join_rel(&files_dir, &rel_path)?;
                if let Some(parent) = dest.parent() {
                    std::fs::create_dir_all(parent).map_err(|e| {
                        PfsError::new(ErrorCode::StorageError, e.to_string(), "Check permissions.")
                    })?;
                }
                std::fs::write(&dest, &plain).map_err(|e| {
                    PfsError::new(ErrorCode::StorageError, e.to_string(), "Check disk space.")
                })?;

                let plain_sha256 = sha256_hex(&plain);
                checksum_lines.push(format!("{}  files/{}", plain_sha256, rel_path));
                exported_files.push(ExportedFileRecord {
                    asset_id,
                    rev_id,
                    blob_id,
                    exported_rel_path: format!("files/{}", rel_path),
                    plain_size: plain.len() as u64,
                    plain_sha256,
                });
            }

            // Step 3: export managed catalog JSON (zero local private paths / zero passphrases).
            let catalog_json = self.db.export_managed_catalog_json(&self.space_id)?;
            let catalog_export_path = export_dir.join("catalog_export.json");
            std::fs::write(
                &catalog_export_path,
                serde_json::to_string_pretty(&catalog_json).unwrap_or_else(|_| "{}".into()),
            )
            .map_err(|e| {
                PfsError::new(ErrorCode::StorageError, e.to_string(), "Check permissions.")
            })?;

            let report_path = export_dir.join("recovery_report.json");
            std::fs::write(&report_path, verified.to_json()).map_err(|e| {
                PfsError::new(ErrorCode::StorageError, e.to_string(), "Check permissions.")
            })?;

            let checksums_path = export_dir.join("checksums.sha256");
            std::fs::write(&checksums_path, checksum_lines.join("\n")).map_err(|e| {
                PfsError::new(ErrorCode::StorageError, e.to_string(), "Check permissions.")
            })?;

            let _ = &stored.root_id;
            Ok(ExportRecoveryResult {
                export_dir: export_dir.to_string_lossy().to_string(),
                catalog_export_path: catalog_export_path.to_string_lossy().to_string(),
                report_path: report_path.to_string_lossy().to_string(),
                checksums_path: checksums_path.to_string_lossy().to_string(),
                exported_files,
                report: verified,
            })
        }
        #[cfg(not(feature = "backup"))]
        {
            let _ = (plan_id, export_dir, allow_partial);
            Err(feature_disabled("backup", "restore.export").into())
        }
    }

    // -------------------------------------------------------------------------
    // Vault / Transfer workflows (`feature = "vault"`, FeatureDisabled otherwise)
    // -------------------------------------------------------------------------

    #[allow(clippy::too_many_arguments)]
    pub fn vault_import_bytes(
        &self,
        instance_id: &str,
        scope: &str,
        generation_id: &str,
        plaintext: &[u8],
        nonce0: Option<[u8; 24]>,
        part_size: usize,
        allow_multipart: bool,
        verify_decrypt_after: bool,
    ) -> PfsResult<serde_json::Value> {
        #[cfg(feature = "vault")]
        {
            let res = self.vault_import_bytes_typed(
                instance_id,
                scope,
                generation_id,
                plaintext,
                nonce0,
                part_size,
                allow_multipart,
                verify_decrypt_after,
            )?;
            serde_json::to_value(res).map_err(|e| {
                PfsError::new(ErrorCode::InternalError, e.to_string(), "Check serialization.")
            })
        }
        #[cfg(not(feature = "vault"))]
        {
            let _ = (
                instance_id,
                scope,
                generation_id,
                plaintext,
                nonce0,
                part_size,
                allow_multipart,
                verify_decrypt_after,
            );
            Err(feature_disabled("vault", "vault.import"))
        }
    }

    #[cfg(feature = "vault")]
    #[allow(clippy::too_many_arguments)]
    pub fn vault_import_bytes_typed(
        &self,
        instance_id: &str,
        scope: &str,
        generation_id: &str,
        plaintext: &[u8],
        nonce0: Option<[u8; 24]>,
        part_size: usize,
        allow_multipart: bool,
        verify_decrypt_after: bool,
    ) -> PfsResult<TransferResult> {
        let keys = self.vault_keys.as_ref().ok_or_else(|| {
            PfsError::new(
                ErrorCode::PermissionRequired,
                "vault keys are not unlocked",
                "Provide vault passphrase/keys first.",
            )
        })?;
        let provider = self.providers.get(instance_id).ok_or_else(|| {
            PfsError::new(
                ErrorCode::SourceOffline,
                format!("storage instance '{}' is not connected", instance_id),
                "Connect storage instance before importing.",
            )
        })?;
        let staging_dir = self
            .staging_dir
            .clone()
            .or_else(|| self.space_dir.as_ref().map(|d| d.join(".pfs-staging")))
            .unwrap_or_else(|| std::env::temp_dir().join("pfs-sdk-staging"));
        let staging = StagingArea::new(staging_dir)?;

        let (binding_rev, failure_domain): (i64, Option<String>) = self
            .db
            .conn()
            .query_row(
                "SELECT COALESCE(b.config_rev, 0), i.failure_domain
                 FROM storage_instances i
                 LEFT JOIN storage_bindings b
                   ON b.device_id = ?2 AND b.instance_id = i.instance_id
                 WHERE i.instance_id = ?1",
                params![instance_id, self.device_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()
            .map_err(map_sql_err)?
            .unwrap_or((0, None));

        let ctx = TransferContext {
            space_id: self.space_id.clone(),
            scope: scope.to_string(),
            device_id: self.device_id.clone(),
            binding_rev,
            failure_domain,
        };
        upload_blob_resumable(
            &self.db,
            &ctx,
            provider.as_ref(),
            keys,
            &staging,
            generation_id,
            plaintext,
            nonce0,
            part_size,
            allow_multipart,
            verify_decrypt_after,
        )
    }

    #[cfg(feature = "vault")]
    #[allow(clippy::too_many_arguments)]
    pub fn storage_migrate_primary(
        &mut self,
        source_instance_id: &str,
        target_instance_id: &str,
        vault_id: &str,
        scope: &str,
        abort_after_n_objects: Option<usize>,
        fail_before_switch: bool,
    ) -> PfsResult<MigrationReport> {
        let keys = self
            .vault_keys
            .clone()
            .ok_or_else(|| {
                PfsError::new(
                    ErrorCode::PermissionRequired,
                    "vault keys must be unlocked before migrating primary storage",
                    "Provide vault passphrase/keys first.",
                )
            })?;
        let src = self.providers.get(source_instance_id).cloned().ok_or_else(|| {
            PfsError::new(
                ErrorCode::SourceOffline,
                format!("source instance '{}' not connected", source_instance_id),
                "Connect source storage instance first.",
            )
        })?;
        let dst = self.providers.get(target_instance_id).cloned().ok_or_else(|| {
            PfsError::new(
                ErrorCode::SourceOffline,
                format!("target instance '{}' not connected", target_instance_id),
                "Connect target storage instance first.",
            )
        })?;
        migrate_primary_storage(
            &mut self.db,
            &keys,
            src,
            dst,
            &self.space_id,
            vault_id,
            scope,
            abort_after_n_objects,
            fail_before_switch,
        )
    }

    #[cfg(feature = "vault")]
    pub fn source_release_evaluate(
        &self,
        req: &SourceReleaseRequest,
    ) -> PfsResult<SourceReleaseDecision> {
        evaluate_source_release(&self.db, req)
    }

    // -------------------------------------------------------------------------
    // Filing / Dedup / History / Splits workflows (`feature = "filing"`)
    // -------------------------------------------------------------------------

    pub fn filing_dedup_report(
        &self,
        authorized_source_ids: &[String],
        backup_roots: &[String],
    ) -> PfsResult<serde_json::Value> {
        #[cfg(feature = "filing")]
        {
            let rep: DedupReport =
                compute_exact_duplicates(&self.db, authorized_source_ids, backup_roots)?;
            serde_json::to_value(rep).map_err(|e| {
                PfsError::new(ErrorCode::InternalError, e.to_string(), "Check serialization.")
            })
        }
        #[cfg(not(feature = "filing"))]
        {
            let _ = (authorized_source_ids, backup_roots);
            Err(feature_disabled("filing", "filing.dedup"))
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn filing_execute(
        &mut self,
        root_id: &str,
        rule_id: &str,
        asset_id: &str,
        fact_seq: i64,
        source_path: &Path,
        archive_root: &Path,
        target_filename: &str,
        new_buckets: &[String],
        advance_cursor_after: bool,
    ) -> PfsResult<serde_json::Value> {
        #[cfg(feature = "filing")]
        {
            let job_id = self.db.enqueue_job(
                "filing_asset",
                &format!("{}:{}:{}:{}", self.device_id, root_id, rule_id, asset_id),
                None,
                None,
                &format!("fact_seq:{}", fact_seq),
                &serde_json::json!({
                    "root_id": root_id,
                    "rule_id": rule_id,
                    "asset_id": asset_id,
                    "buckets": new_buckets,
                })
                .to_string(),
            )?;
            register_filing_event(
                &mut self.db,
                &self.device_id,
                root_id,
                rule_id,
                fact_seq,
                std::slice::from_ref(&job_id),
            )?;
            let outcome: FilingExecutionOutcome = execute_filing_asset(
                &mut self.db,
                &self.device_id,
                root_id,
                rule_id,
                asset_id,
                fact_seq,
                &job_id,
                source_path,
                archive_root,
                target_filename,
                new_buckets,
                false,
            )?;
            let cursor_advanced = if advance_cursor_after {
                Some(advance_filing_cursor(
                    &mut self.db,
                    &self.device_id,
                    root_id,
                    rule_id,
                )?)
            } else {
                None
            };
            Ok(serde_json::json!({
                "outcome": outcome,
                "cursor_seq": cursor_advanced,
            }))
        }
        #[cfg(not(feature = "filing"))]
        {
            let _ = (
                root_id,
                rule_id,
                asset_id,
                fact_seq,
                source_path,
                archive_root,
                target_filename,
                new_buckets,
                advance_cursor_after,
            );
            Err(feature_disabled("filing", "filing.execute"))
        }
    }

    pub fn history_capture(
        &self,
        history_store_dir: &Path,
        root_id: &str,
        source_root: &Path,
        rel_files: &[(String, String, String)],
        layers: &[pfs_model::HistoryLayer],
        parent_point_id: Option<&str>,
        pinned: bool,
    ) -> PfsResult<serde_json::Value> {
        #[cfg(feature = "filing")]
        {
            let rep = capture_history_point(
                &self.db,
                history_store_dir,
                root_id,
                source_root,
                rel_files,
                layers,
                parent_point_id,
                pinned,
            )?;
            serde_json::to_value(rep).map_err(|e| {
                PfsError::new(ErrorCode::InternalError, e.to_string(), "Check serialization.")
            })
        }
        #[cfg(not(feature = "filing"))]
        {
            let _ = (
                history_store_dir,
                root_id,
                source_root,
                rel_files,
                layers,
                parent_point_id,
                pinned,
            );
            Err(feature_disabled("filing", "history.capture"))
        }
    }

    pub fn history_restore(
        &self,
        history_store_dir: &Path,
        point_id: &str,
        root_id: &str,
        layers: &[pfs_model::HistoryLayer],
        dest_dir: &Path,
    ) -> PfsResult<serde_json::Value> {
        #[cfg(feature = "filing")]
        {
            restore_history_layers(&self.db, history_store_dir, point_id, root_id, layers, dest_dir)
        }
        #[cfg(not(feature = "filing"))]
        {
            let _ = (history_store_dir, point_id, root_id, layers, dest_dir);
            Err(feature_disabled("filing", "history.restore"))
        }
    }

    pub fn history_export(
        &self,
        history_store_dir: &Path,
        point_id: &str,
        root_id: &str,
        export_dir: &Path,
        use_hardlinks: bool,
    ) -> PfsResult<serde_json::Value> {
        #[cfg(feature = "filing")]
        {
            export_point_directory(
                &self.db,
                history_store_dir,
                point_id,
                root_id,
                export_dir,
                use_hardlinks,
            )
        }
        #[cfg(not(feature = "filing"))]
        {
            let _ = (history_store_dir, point_id, root_id, export_dir, use_hardlinks);
            Err(feature_disabled("filing", "history.export"))
        }
    }

    #[cfg(feature = "filing")]
    pub fn splits_detect(
        &self,
        asset_id: &str,
        entry_id: &str,
        expected_file_id: &str,
        expected_sha256: Option<&str>,
        path: &Path,
    ) -> PfsResult<SplitEvidence> {
        detect_link_split(
            &self.db,
            asset_id,
            entry_id,
            expected_file_id,
            expected_sha256,
            path,
        )
    }

    #[cfg(feature = "filing")]
    pub fn splits_resolve(
        &self,
        split_id: &str,
        decision: &str,
        selected_paths: &[String],
    ) -> PfsResult<()> {
        resolve_link_split(&self.db, split_id, decision, selected_paths)
    }

    // -------------------------------------------------------------------------
    // Publisher / Sync / GC workflows (`feature = "publisher"`, FeatureDisabled otherwise)
    // -------------------------------------------------------------------------

    pub fn publisher_status_json(&self) -> PfsResult<serde_json::Value> {
        #[cfg(feature = "publisher")]
        {
            let st = get_publisher_state(&self.db, &self.space_id)?;
            serde_json::to_value(st).map_err(|e| {
                PfsError::new(ErrorCode::InternalError, e.to_string(), "Check serialization.")
            })
        }
        #[cfg(not(feature = "publisher"))]
        {
            Err(feature_disabled("publisher", "publisher.status"))
        }
    }

    /// Strict W01 active-publisher gate: refuses publish or GC if this `(device_id, host_id)`
    /// is NOT the active designated publisher in `publisher_state`.
    #[cfg(feature = "publisher")]
    pub fn publisher_assert_active_owner(&self) -> PfsResult<PublisherState> {
        let Some(state) = get_publisher_state(&self.db, &self.space_id)? else {
            return Err(PfsError::new(
                ErrorCode::ReadOnlyView,
                format!(
                    "publisher_state is not initialized for space '{}'; refusing write/GC",
                    self.space_id
                ),
                "Initialize or explicitly hand off publisher role to this host before publishing or running GC.",
            ));
        };
        match state.state {
            PublisherMode::NeedsReview => {
                return Err(PfsError::fork_detected(format!(
                    "publisher for space '{}' is frozen in needs_review; refusing write/GC",
                    self.space_id
                )));
            }
            PublisherMode::ReadOnly => {
                return Err(PfsError::new(
                    ErrorCode::ReadOnlyView,
                    format!(
                        "publisher for space '{}' is in read_only mode; refusing write/GC",
                        self.space_id
                    ),
                    "Complete manual epoch handoff after confirming the previous publisher is stopped.",
                ));
            }
            PublisherMode::Active => {}
        }
        if state.publisher_device_id != self.device_id || state.publisher_host_id != self.host_id {
            return Err(PfsError::new(
                ErrorCode::PermissionRequired,
                format!(
                    "host '{}/{}' is NOT the active designated publisher ('{}/{}') for space '{}' (W01)",
                    self.device_id,
                    self.host_id,
                    state.publisher_device_id,
                    state.publisher_host_id,
                    self.space_id
                ),
                "Stop the active publisher and execute an explicit manual epoch handoff before publishing or running GC.",
            ));
        }
        Ok(state)
    }

    #[cfg(feature = "publisher")]
    pub fn publisher_state(&self) -> PfsResult<Option<PublisherState>> {
        get_publisher_state(&self.db, &self.space_id)
    }

    #[cfg(feature = "publisher")]
    pub fn publisher_init(
        &self,
        epoch: impl Into<String>,
        initial_seq: i64,
        genesis_commit_hash: impl Into<String>,
    ) -> PfsResult<PublisherState> {
        init_publisher(
            &self.db,
            &self.space_id,
            &self.device_id,
            &self.host_id,
            epoch,
            initial_seq,
            genesis_commit_hash,
        )
    }

    pub fn publisher_publish_command(
        &mut self,
        cmd: &OperationCommand,
    ) -> PfsResult<serde_json::Value> {
        #[cfg(feature = "publisher")]
        {
            let res = self.publisher_publish_command_typed(cmd, None)?;
            serde_json::to_value(res).map_err(|e| {
                PfsError::new(ErrorCode::InternalError, e.to_string(), "Check serialization.")
            })
        }
        #[cfg(not(feature = "publisher"))]
        {
            let _ = cmd;
            Err(feature_disabled("publisher", "publisher.publish"))
        }
    }

    #[cfg(feature = "publisher")]
    pub fn publisher_publish_command_typed(
        &mut self,
        cmd: &OperationCommand,
        artifacts: Option<&CommitArtifacts>,
    ) -> PfsResult<PublishResult> {
        self.publisher_assert_active_owner()?;
        publish_next_command(&mut self.db, cmd, artifacts)
    }

    #[cfg(feature = "publisher")]
    pub fn publisher_publish_pending(&mut self) -> PfsResult<Vec<PublishResult>> {
        self.publisher_assert_active_owner()?;
        let pending = list_pending_operations(&self.db, &self.space_id)?;
        let mut results = Vec::with_capacity(pending.len());
        for cmd in pending {
            let res = publish_next_command(&mut self.db, &cmd, None)?;
            results.push(res);
        }
        Ok(results)
    }

    #[cfg(feature = "publisher")]
    #[allow(clippy::too_many_arguments)]
    pub fn publisher_handoff_epoch(
        &mut self,
        old_epoch: &str,
        verified_last_seq: i64,
        verified_commit_hash: &str,
        new_device_id: &str,
        new_host_id: &str,
        old_writer_stopped: bool,
    ) -> PfsResult<PublisherState> {
        handoff_epoch(
            &mut self.db,
            &self.space_id,
            old_epoch,
            verified_last_seq,
            verified_commit_hash,
            new_device_id,
            new_host_id,
            old_writer_stopped,
        )
    }

    pub fn gc_sweep_after_restart(&mut self) -> PfsResult<Vec<String>> {
        #[cfg(feature = "publisher")]
        {
            self.publisher_assert_active_owner()?;
            sweep_pending_gc_intents_after_restart(&mut self.db)
        }
        #[cfg(not(feature = "publisher"))]
        {
            Err(feature_disabled("publisher", "gc.sweep"))
        }
    }

    #[cfg(feature = "publisher")]
    pub fn gc_plan_and_fence(
        &mut self,
        blob_id: &str,
        generation_id: &str,
        policy_json: &str,
    ) -> PfsResult<GcPlanResult> {
        self.publisher_assert_active_owner()?;
        plan_and_fence_gc(&mut self.db, &self.space_id, blob_id, generation_id, policy_json)
    }

    #[cfg(feature = "publisher")]
    #[allow(clippy::too_many_arguments)]
    pub fn gc_dispatch_target(
        &mut self,
        intent_id: &str,
        instance_id: &str,
        locator: &str,
        target_version: &str,
        scope: &str,
        expected_etag: Option<&str>,
    ) -> PfsResult<GcTargetState> {
        self.publisher_assert_active_owner()?;
        let provider = self.providers.get(instance_id).cloned().ok_or_else(|| {
            PfsError::new(
                ErrorCode::SourceOffline,
                format!("storage instance '{}' not connected for GC dispatch", instance_id),
                "Connect storage instance before dispatching GC delete.",
            )
        })?;
        dispatch_gc_target(
            &mut self.db,
            intent_id,
            instance_id,
            locator,
            target_version,
            scope,
            expected_etag.map(str::to_string),
            provider.as_ref(),
            None,
        )
    }

    #[cfg(feature = "publisher")]
    pub fn gc_purge_intent(&mut self, intent_id: &str, audit_verified: bool) -> PfsResult<()> {
        self.publisher_assert_active_owner()?;
        purge_gc_intent(&mut self.db, intent_id, audit_verified)
    }

    #[cfg(feature = "publisher")]
    #[allow(clippy::too_many_arguments)]
    pub fn backup_record_independent(
        &self,
        backup_id: &str,
        kind: &str,
        instance_id: &str,
        snapshot_ref: &str,
        commit_epoch: &str,
        commit_seq: i64,
        commit_hash: &str,
        manifest_json: &str,
        completed: bool,
    ) -> PfsResult<()> {
        record_independent_backup(
            &self.db,
            backup_id,
            &self.space_id,
            kind,
            instance_id,
            snapshot_ref,
            commit_epoch,
            commit_seq,
            commit_hash,
            manifest_json,
            completed,
        )
    }
}

#[cfg(feature = "vault")]
fn build_builtin_plugin_registry(db: &CatalogDb, device_id: &str) -> PfsResult<PluginRegistry> {
    let mut reg = PluginRegistry::new();

    let local_desc = pfs_plugin_local::descriptor();
    persist_plugin(db, device_id, &local_desc, true)?;
    reg.register(
        local_desc,
        Arc::new(|binding: &DeviceBinding| {
            let p = pfs_plugin_local::LocalStorageProvider::from_binding(binding)?;
            Ok(Arc::new(p))
        }),
    )?;

    let s3_desc = pfs_plugin_s3::descriptor();
    persist_plugin(db, device_id, &s3_desc, true)?;
    reg.register(
        s3_desc,
        Arc::new(|binding: &DeviceBinding| {
            let p = pfs_plugin_s3::S3StorageProvider::from_binding(binding)?;
            Ok(Arc::new(p))
        }),
    )?;

    let webdav_desc = pfs_plugin_webdav::descriptor();
    persist_plugin(db, device_id, &webdav_desc, true)?;
    reg.register(
        webdav_desc,
        Arc::new(|binding: &DeviceBinding| {
            let p = pfs_plugin_webdav::WebDavStorageProvider::from_binding(binding)?;
            Ok(Arc::new(p))
        }),
    )?;

    Ok(reg)
}

fn row_to_job_info(r: &rusqlite::Row<'_>) -> rusqlite::Result<JobInfo> {
    let state_s: String = r.get(8)?;
    let state = JobState::parse(&state_s).unwrap_or(JobState::NeedsReview);
    Ok(JobInfo {
        job_id: r.get(0)?,
        kind: r.get(1)?,
        dedup_key: r.get(2)?,
        instance_id: r.get(3)?,
        binding_rev: r.get(4)?,
        input_rev: r.get(5)?,
        payload_json: r.get(6)?,
        checkpoint_json: r.get(7)?,
        state,
    })
}

fn merge_checkpoint_note(
    existing_json: Option<&str>,
    key: &str,
    val: Option<&str>,
) -> Option<String> {
    let val = val?;
    let mut obj = existing_json
        .and_then(|s| serde_json::from_str::<serde_json::Value>(s).ok())
        .and_then(|v| v.as_object().cloned())
        .unwrap_or_default();
    obj.insert(key.to_string(), serde_json::Value::String(val.to_string()));
    Some(serde_json::Value::Object(obj).to_string())
}

fn safe_join_rel(base: &Path, rel: &str) -> PfsResult<PathBuf> {
    if rel.is_empty() || rel.starts_with('/') || rel.starts_with('\\') || rel.contains('\0') {
        return Err(PfsError::invalid(format!("unsafe relative path '{}'", rel)));
    }
    let p = Path::new(rel);
    for comp in p.components() {
        if !matches!(comp, Component::Normal(_)) {
            return Err(PfsError::invalid(format!(
                "path traversal rejected: '{}'",
                rel
            )));
        }
    }
    Ok(base.join(p))
}

fn encode_list_cursor(tok: &ListChildrenCursor) -> String {
    let bytes = serde_json::to_vec(tok).unwrap_or_default();
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
}

fn decode_list_cursor(raw: &str) -> PfsResult<ListChildrenCursor> {
    let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(raw)
        .map_err(|_| {
            PfsError::new(
                ErrorCode::CursorExpired,
                "malformed list cursor",
                "Restart listing from page 1.",
            )
        })?;
    serde_json::from_slice(&bytes).map_err(|_| {
        PfsError::new(
            ErrorCode::CursorExpired,
            "invalid list cursor payload",
            "Restart listing from page 1.",
        )
    })
}

fn managed_dir_capability() -> NodeCapability {
    NodeCapability {
        browse: true,
        hydrate: true,
        stream: true,
        create: true,
        rename: true,
        move_entry: true,
        add_to_collection: true,
        remove_from_collection: false,
        edit_metadata: true,
        delete_to_trash: true,
        restore: false,
        evict: true,
        requires_app_confirmation: false,
        offline_behavior: "cache_on_demand".into(),
    }
}

fn entry_capability(origin: &str) -> NodeCapability {
    if origin == "managed" || origin == "manual" {
        managed_dir_capability()
    } else {
        NodeCapability {
            browse: true,
            hydrate: false,
            stream: true,
            create: false,
            rename: false,
            move_entry: false,
            add_to_collection: true,
            remove_from_collection: false,
            edit_metadata: true,
            delete_to_trash: false,
            restore: false,
            evict: false,
            requires_app_confirmation: true,
            offline_behavior: "local_readonly".into(),
        }
    }
}

fn collection_root_capability() -> NodeCapability {
    NodeCapability {
        browse: true,
        hydrate: false,
        stream: true,
        create: false,
        rename: true,
        move_entry: false,
        add_to_collection: true,
        remove_from_collection: true,
        edit_metadata: true,
        delete_to_trash: false,
        restore: false,
        evict: false,
        requires_app_confirmation: false,
        offline_behavior: "index_only".into(),
    }
}

fn trash_capability() -> NodeCapability {
    NodeCapability {
        browse: true,
        hydrate: false,
        stream: false,
        create: false,
        rename: false,
        move_entry: false,
        add_to_collection: false,
        remove_from_collection: false,
        edit_metadata: false,
        delete_to_trash: false,
        restore: true,
        evict: false,
        requires_app_confirmation: true,
        offline_behavior: "index_only".into(),
    }
}
