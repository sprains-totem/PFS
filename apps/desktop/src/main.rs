//! Personal Data Space Desktop CLI / Backend Binary (`pfs-desktop`).
//!
//! Uses `pfs-sdk` (`default = ["full"]`) and enforces single-owner `fs2` queue
//! locking (`W01`) for all mutating operations while exposing P0–P3 workflows.

use clap::{Parser, Subcommand, ValueEnum};
use pfs_sdk::pfs_commands::{build_import_command, CommandMode, ImportSpec};
use pfs_sdk::pfs_model::{
    new_uuid, redact_log_text, ErrorCode, HistoryLayer, OperationCommand, PfsError, PfsResult,
    QueryAst, QueryNode, QueryPredicate, QueryPredicateOp, QueryScope,
};
use pfs_sdk::pfs_storage_contract::DeviceBinding;
use pfs_sdk::pfs_storage_registry::{register_instance_and_role, upsert_device_binding};
use pfs_sdk::pfs_transfer::DEFAULT_MULTIPART_SIZE;
use pfs_sdk::pfs_vault::VaultKeys;
use pfs_sdk::{PfsSdk, ProbeConsent, ScanOptions, SdkConfig, SourceGrant};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

#[derive(Debug, Parser)]
#[command(
    name = "pfs-desktop",
    version,
    about = "Personal Data Space Desktop CLI & Backend (TDD v2.5 P0-P3)"
)]
struct Cli {
    /// Path to local SQLite catalog database.
    #[arg(long, global = true, default_value = "./pfs-catalog.db")]
    db: PathBuf,

    /// Directory holding the single-owner `.pfs-writer.lock` (defaults to parent of `--db`).
    #[arg(long, global = true)]
    space_dir: Option<PathBuf>,

    /// Space identifier.
    #[arg(long, global = true, default_value = "default")]
    space: String,

    /// Vault identifier (for managed storage, migration, and backup).
    #[arg(long, global = true, default_value = "vault-1")]
    vault_id: String,

    /// Local device identifier.
    #[arg(long, global = true, default_value = "desktop-1")]
    device: String,

    /// Local host identifier (for designated publisher ownership checks).
    #[arg(long, global = true, default_value = "desktop-host-1")]
    host: String,

    /// Emit machine-readable JSON output.
    #[arg(long, global = true)]
    json: bool,

    #[command(subcommand)]
    command: Commands,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum CommitModeArg {
    Local,
    Synced,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum ScopeArg {
    Local,
    Managed,
    All,
}

impl From<ScopeArg> for QueryScope {
    fn from(v: ScopeArg) -> Self {
        match v {
            ScopeArg::Local => QueryScope::Local,
            ScopeArg::Managed => QueryScope::Managed,
            ScopeArg::All => QueryScope::All,
        }
    }
}

#[derive(Debug, Subcommand)]
enum Commands {
    /// Print compiled SDK API versions, schema versions, and enabled features.
    Describe,

    /// Attach a local source directory and run a read-only in-place scan (0 source writes, P0).
    Scan {
        #[arg(long)]
        source_id: String,
        #[arg(long)]
        root: PathBuf,
        #[arg(long)]
        display_name: Option<String>,
    },

    /// Query assets using a typed QueryAst JSON or convenience filters (P0).
    Query {
        #[arg(long)]
        ast_json: Option<String>,
        #[arg(long)]
        ast_file: Option<PathBuf>,
        #[arg(long)]
        kind: Option<String>,
        #[arg(long)]
        text: Option<String>,
        #[arg(long, value_enum, default_value_t = ScopeArg::All)]
        scope: ScopeArg,
        #[arg(long)]
        cursor: Option<String>,
        #[arg(long, default_value_t = 50)]
        limit: usize,
    },

    /// Compute facet buckets for a dimension over matching assets (P0).
    Facets {
        #[arg(long)]
        dimension: String,
        #[arg(long)]
        ast_json: Option<String>,
        #[arg(long)]
        ast_file: Option<PathBuf>,
        #[arg(long)]
        kind: Option<String>,
        #[arg(long, value_enum, default_value_t = ScopeArg::All)]
        scope: ScopeArg,
        #[arg(long)]
        cursor: Option<String>,
        #[arg(long, default_value_t = 50)]
        limit: usize,
    },

    /// Explain why an asset matched or did not match a saved view or QueryAst (P0).
    Explain {
        #[arg(long)]
        asset_id: String,
        #[arg(long)]
        view_id: Option<String>,
        #[arg(long)]
        ast_json: Option<String>,
        #[arg(long)]
        ast_file: Option<PathBuf>,
    },

    /// Reverse-lookup all known entry locations and backup protection status for an asset (P0).
    Locations {
        #[arg(long)]
        asset_id: String,
    },

    /// Generate exact duplicate report and capacity accounting ledger (Appendix E, P0).
    Dedup {
        #[arg(long = "source-id", required = true)]
        source_ids: Vec<String>,
        #[arg(long = "backup-root")]
        backup_roots: Vec<String>,
    },

    /// Execute incremental local hardlink filing for an asset (P1, R03/R03b).
    FileArchive {
        #[arg(long)]
        root_id: String,
        #[arg(long)]
        rule_id: String,
        #[arg(long)]
        asset_id: String,
        #[arg(long)]
        fact_seq: i64,
        #[arg(long)]
        source_path: PathBuf,
        #[arg(long)]
        archive_root: PathBuf,
        #[arg(long)]
        filename: String,
        #[arg(long = "bucket", required = true)]
        buckets: Vec<String>,
        #[arg(long)]
        advance_cursor: bool,
    },

    /// Capture an immutable multi-layer personal file history point (P1, §9.4).
    HistoryCapture {
        #[arg(long)]
        store_dir: PathBuf,
        #[arg(long)]
        root_id: String,
        #[arg(long)]
        source_root: PathBuf,
        /// Optional explicit file list as `asset_id:entry_id:rel_path`; if omitted, reads from catalog observations for `root_id`.
        #[arg(long = "file")]
        files: Vec<String>,
        #[arg(long, default_value = "content,placement,semantic")]
        layers: String,
        #[arg(long)]
        parent_point_id: Option<String>,
        #[arg(long)]
        pinned: bool,
    },

    /// Restore selected layers from a captured history point into a new target directory (P1, N06).
    HistoryRestore {
        #[arg(long)]
        store_dir: PathBuf,
        #[arg(long)]
        point_id: String,
        #[arg(long)]
        root_id: String,
        #[arg(long, default_value = "content")]
        layers: String,
        #[arg(long)]
        dest_dir: PathBuf,
    },

    /// Export a standalone plain directory readable without PFS from a history point (P1, N08).
    HistoryExport {
        #[arg(long)]
        store_dir: PathBuf,
        #[arg(long)]
        point_id: String,
        #[arg(long)]
        root_id: String,
        #[arg(long)]
        export_dir: PathBuf,
        #[arg(long)]
        hardlinks: bool,
    },

    /// Preview a domain OperationCommand without committing (P1/P3, §6.3).
    Preview {
        #[arg(long)]
        command_json: Option<String>,
        #[arg(long)]
        command_file: Option<PathBuf>,
        #[arg(long)]
        ttl_ms: Option<i64>,
    },

    /// Commit a previously previewed command plan (P1/P3, §6.3, §8.1).
    Commit {
        #[arg(long)]
        plan_id: String,
        #[arg(long)]
        op_id: String,
        #[arg(long, value_enum, default_value_t = CommitModeArg::Local)]
        mode: CommitModeArg,
    },

    /// Connect and probe a storage plugin instance (`local`, `s3`, or `webdav`) (P2, §7.4).
    StorageProbe {
        #[arg(long)]
        instance_id: String,
        #[arg(long, default_value = "local")]
        plugin: String,
        #[arg(long)]
        root_path: Option<PathBuf>,
        #[arg(long)]
        binding_json: Option<PathBuf>,
        #[arg(long)]
        scope: Option<String>,
        #[arg(long)]
        allow_write_test: bool,
        #[arg(long)]
        register_role: Option<String>,
        #[arg(long)]
        failure_domain: Option<String>,
        #[arg(long)]
        display_name: Option<String>,
    },

    /// Encrypt, stage, upload, and verify a file into a managed vault storage instance (P2).
    VaultImport {
        #[arg(long)]
        file: PathBuf,
        #[arg(long)]
        instance_id: String,
        #[arg(long, default_value = "local")]
        plugin: String,
        #[arg(long)]
        root_path: Option<PathBuf>,
        #[arg(long)]
        binding_json: Option<PathBuf>,
        #[arg(long)]
        passphrase: Option<String>,
        #[arg(long, default_value = "PFS_VAULT_PASSPHRASE")]
        passphrase_env: String,
        #[arg(long)]
        salt2: Option<String>,
        #[arg(long, default_value = "ep-1")]
        key_epoch: String,
        #[arg(long)]
        generation_id: Option<String>,
        #[arg(long)]
        scope: Option<String>,
        #[arg(long)]
        staging_dir: Option<PathBuf>,
        #[arg(long, default_value_t = DEFAULT_MULTIPART_SIZE)]
        part_size: usize,
        #[arg(long)]
        multipart: bool,
        #[arg(long)]
        verify_decrypt: bool,
        #[arg(long)]
        create_asset: bool,
        #[arg(long)]
        parent_entry_id: Option<String>,
        #[arg(long)]
        import_id: Option<String>,
    },

    /// Initialize designated publisher or publish command(s) in authoritative `(epoch, seq)` order (P3).
    SyncPublish {
        #[arg(long)]
        init_epoch: Option<String>,
        #[arg(long, default_value_t = 0)]
        initial_seq: i64,
        #[arg(long, default_value = "")]
        genesis_hash: String,
        #[arg(long)]
        command_json: Option<String>,
        #[arg(long)]
        command_file: Option<PathBuf>,
        #[arg(long)]
        pending: bool,
    },

    /// Run two-phase idempotent GC: restart sweep or plan/fence/dispatch/purge (P3, R01/R01b/R01c).
    GcRun {
        #[arg(long)]
        sweep: bool,
        #[arg(long)]
        blob_id: Option<String>,
        #[arg(long)]
        generation_id: Option<String>,
        #[arg(long, default_value = "{\"reason\":\"cli_gc\"}")]
        policy_json: String,
        #[arg(long)]
        instance_id: Option<String>,
        #[arg(long)]
        root_path: Option<PathBuf>,
        #[arg(long)]
        binding_json: Option<PathBuf>,
        #[arg(long)]
        scope: Option<String>,
        #[arg(long)]
        dispatch: bool,
        #[arg(long)]
        purge: bool,
        /// Explicit attestation that catalog/tombstone/backup audit checks passed before purging (§9.3).
        #[arg(long)]
        audit_verified: bool,
    },

    /// Cross-instance primary storage migration with trial recovery verification (P3, §15.1, S05).
    MigratePrimary {
        #[arg(long)]
        source_instance_id: String,
        #[arg(long)]
        source_root: Option<PathBuf>,
        #[arg(long)]
        source_binding_json: Option<PathBuf>,
        #[arg(long)]
        target_instance_id: String,
        #[arg(long)]
        target_root: Option<PathBuf>,
        #[arg(long)]
        target_binding_json: Option<PathBuf>,
        #[arg(long)]
        passphrase: Option<String>,
        #[arg(long, default_value = "PFS_VAULT_PASSPHRASE")]
        passphrase_env: String,
        #[arg(long)]
        salt2: Option<String>,
        #[arg(long, default_value = "ep-1")]
        key_epoch: String,
        #[arg(long)]
        scope: Option<String>,
        #[arg(long)]
        abort_after: Option<usize>,
        #[arg(long)]
        fail_before_switch: bool,
    },

    /// Export managed catalog JSON (excluding device-private local paths and secrets, §15).
    ExportCatalog {
        #[arg(long)]
        out: Option<PathBuf>,
    },
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    let json_mode = cli.json;
    match run(cli) {
        Ok(val) => {
            if json_mode {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&val).unwrap_or_else(|_| "{}".into())
                );
            } else {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&val).unwrap_or_else(|_| "{}".into())
                );
            }
            ExitCode::SUCCESS
        }
        Err(err) => {
            let safe_msg = redact_log_text(&err.message);
            let safe_next = redact_log_text(&err.next_step);
            if json_mode {
                let obj = json!({
                    "error": {
                        "code": err.code,
                        "message": safe_msg,
                        "retryable": err.retryable,
                        "next_step": safe_next,
                        "op_id": err.op_id,
                    }
                });
                eprintln!("{}", serde_json::to_string_pretty(&obj).unwrap_or_default());
            } else {
                eprintln!("ERROR [{:?}]: {}\nNext step: {}", err.code, safe_msg, safe_next);
            }
            ExitCode::from(1)
        }
    }
}

fn open_sdk(cli: &Cli, acquire_lock: bool) -> PfsResult<PfsSdk> {
    let mut cfg = SdkConfig::persistent(cli.db.clone(), cli.space.clone(), cli.device.clone());
    cfg.host_id = cli.host.clone();
    cfg.vault_id = Some(cli.vault_id.clone());
    if let Some(ref sd) = cli.space_dir {
        cfg.space_dir = Some(sd.clone());
    }
    cfg.acquire_writer_lock = acquire_lock;
    PfsSdk::open_with_config(cfg)
}

fn load_passphrase(explicit: Option<String>, env_var: &str) -> PfsResult<String> {
    if let Some(p) = explicit {
        if !p.is_empty() {
            return Ok(p);
        }
    }
    if let Ok(p) = std::env::var(env_var) {
        if !p.is_empty() {
            return Ok(p);
        }
    }
    Err(PfsError::new(
        ErrorCode::PermissionRequired,
        format!("vault passphrase not provided (pass --passphrase or set {})", env_var),
        "Provide passphrase via environment variable or CLI argument.",
    ))
}

fn build_binding(
    device_id: &str,
    instance_id: &str,
    plugin: &str,
    root_path: Option<&Path>,
    binding_json: Option<&Path>,
    allow_delete: bool,
) -> PfsResult<DeviceBinding> {
    if let Some(path) = binding_json {
        let raw = std::fs::read_to_string(path)
            .map_err(|e| PfsError::invalid(format!("failed to read binding JSON: {}", e)))?;
        let mut binding: DeviceBinding = serde_json::from_str(&raw)
            .map_err(|e| PfsError::invalid(format!("invalid binding JSON: {}", e)))?;
        if binding.device_id.is_empty() {
            binding.device_id = device_id.to_string();
        }
        if binding.instance_id.is_empty() {
            binding.instance_id = instance_id.to_string();
        }
        return Ok(binding);
    }
    if plugin == "local" {
        let rp = root_path.ok_or_else(|| {
            PfsError::invalid("local plugin requires --root-path or --binding-json")
        })?;
        std::fs::create_dir_all(rp).map_err(|e| {
            PfsError::new(
                ErrorCode::StorageError,
                format!("failed to create local storage root: {}", e),
                "Check directory permissions.",
            )
        })?;
        let abs = rp.canonicalize().unwrap_or_else(|_| rp.to_path_buf());
        let root_str = abs.to_string_lossy().to_string();
        let mut params = BTreeMap::new();
        params.insert("root_path".into(), root_str.clone());
        return Ok(DeviceBinding {
            device_id: device_id.to_string(),
            instance_id: instance_id.to_string(),
            plugin_id: "local".into(),
            root_identity: format!("local://{}", root_str),
            config_rev: 0,
            read_only: false,
            allow_delete,
            params,
            credential_secret: None,
        });
    }
    Err(PfsError::invalid(format!(
        "plugin '{}' requires --binding-json containing endpoint/credentials",
        plugin
    )))
}

fn ensure_instance_registered(
    sdk: &PfsSdk,
    binding: &DeviceBinding,
    role: Option<&str>,
    failure_domain: Option<&str>,
    display_name: Option<&str>,
) -> PfsResult<Vec<String>> {
    let exists: bool = sdk
        .db()
        .conn()
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM storage_instances WHERE instance_id=?1)",
            rusqlite::params![binding.instance_id],
            |r| r.get(0),
        )
        .unwrap_or(false);
    let mut warnings = Vec::new();
    if !exists {
        let eff_role = role.unwrap_or("primary");
        let eff_name = display_name.unwrap_or(&binding.instance_id);
        warnings = register_instance_and_role(
            sdk.db(),
            sdk.space_id(),
            sdk.vault_id().unwrap_or("vault-1"),
            &binding.instance_id,
            &binding.plugin_id,
            &binding.root_identity,
            eff_name,
            failure_domain,
            eff_role,
        )?;
    }
    let _ = upsert_device_binding(
        sdk.db(),
        &binding.device_id,
        &binding.instance_id,
        "cli-binding",
        None,
        "ready",
    )?;
    Ok(warnings)
}

fn parse_ast_args(
    ast_json: Option<String>,
    ast_file: Option<PathBuf>,
    kind: Option<String>,
    text: Option<String>,
    scope: ScopeArg,
) -> PfsResult<QueryAst> {
    if let Some(raw) = ast_json {
        return serde_json::from_str(&raw)
            .map_err(|e| PfsError::invalid(format!("invalid --ast-json: {}", e)));
    }
    if let Some(path) = ast_file {
        let raw = std::fs::read_to_string(&path)
            .map_err(|e| PfsError::invalid(format!("failed to read --ast-file: {}", e)))?;
        return serde_json::from_str(&raw)
            .map_err(|e| PfsError::invalid(format!("invalid AST file JSON: {}", e)));
    }
    let mut clauses = Vec::new();
    if let Some(k) = kind {
        clauses.push(QueryNode::Predicate(QueryPredicate {
            field: "core.kind".into(),
            op: QueryPredicateOp::Eq,
            value: Value::String(k),
        }));
    }
    if let Some(t) = text {
        clauses.push(QueryNode::Predicate(QueryPredicate {
            field: "core.title".into(),
            op: QueryPredicateOp::Text,
            value: Value::String(t),
        }));
    }
    let filter = match clauses.len() {
        0 => QueryNode::Predicate(QueryPredicate {
            field: "core.kind".into(),
            op: QueryPredicateOp::Exists,
            value: Value::Bool(true),
        }),
        1 => clauses.pop().unwrap(),
        _ => QueryNode::All(clauses),
    };
    Ok(QueryAst {
        schema: 1,
        scope: scope.into(),
        filter,
        calendar: None,
        group_by: vec![],
        order: vec![("changed_seq".into(), "desc".into())],
    })
}

fn parse_command_args(
    command_json: Option<String>,
    command_file: Option<PathBuf>,
) -> PfsResult<OperationCommand> {
    let raw = if let Some(s) = command_json {
        s
    } else if let Some(path) = command_file {
        std::fs::read_to_string(&path)
            .map_err(|e| PfsError::invalid(format!("failed to read command file: {}", e)))?
    } else {
        return Err(PfsError::invalid(
            "provide either --command-json or --command-file",
        ));
    };
    serde_json::from_str(&raw)
        .map_err(|e| PfsError::invalid(format!("invalid OperationCommand JSON: {}", e)))
}

fn parse_history_layers(spec: &str) -> PfsResult<Vec<HistoryLayer>> {
    let mut out = Vec::new();
    for part in spec.split(',') {
        match part.trim().to_ascii_lowercase().as_str() {
            "" => {}
            "content" => out.push(HistoryLayer::Content),
            "placement" => out.push(HistoryLayer::Placement),
            "semantic" => out.push(HistoryLayer::Semantic),
            other => {
                return Err(PfsError::invalid(format!(
                    "unknown history layer '{}' (expected content, placement, semantic)",
                    other
                )));
            }
        }
    }
    if out.is_empty() {
        return Err(PfsError::invalid("at least one history layer is required"));
    }
    Ok(out)
}

fn run(cli: Cli) -> PfsResult<Value> {
    match cli.command {
        Commands::Describe => {
            let v = PfsSdk::describe_static();
            serde_json::to_value(v)
                .map_err(|e| PfsError::new(ErrorCode::InternalError, e.to_string(), "Retry."))
        }

        Commands::Scan {
            ref source_id,
            ref root,
            ref display_name,
        } => {
            let mut sdk = open_sdk(&cli, true)?;
            let grant = SourceGrant {
                source_id: source_id.clone(),
                source_kind: "local_readonly".into(),
                display_name: display_name
                    .clone()
                    .unwrap_or_else(|| root.file_name().unwrap_or_default().to_string_lossy().into()),
                grant_ref: root.to_string_lossy().to_string(),
                root_path: Some(root.clone()),
                read_only: true,
            };
            let opts = ScanOptions {
                follow_symlinks: false,
                recursive: true,
                read_only: true,
                execute_local_scan: true,
            };
            let res = sdk.catalog_attach_source(grant, opts)?;
            serde_json::to_value(res)
                .map_err(|e| PfsError::new(ErrorCode::InternalError, e.to_string(), "Retry."))
        }

        Commands::Query {
            ref ast_json,
            ref ast_file,
            ref kind,
            ref text,
            scope,
            ref cursor,
            limit,
        } => {
            let sdk = open_sdk(&cli, false)?;
            let ast = parse_ast_args(
                ast_json.clone(),
                ast_file.clone(),
                kind.clone(),
                text.clone(),
                scope,
            )?;
            let page = sdk.catalog_query(&ast, None, cursor.as_deref(), limit)?;
            serde_json::to_value(page)
                .map_err(|e| PfsError::new(ErrorCode::InternalError, e.to_string(), "Retry."))
        }

        Commands::Facets {
            ref dimension,
            ref ast_json,
            ref ast_file,
            ref kind,
            scope,
            ref cursor,
            limit,
        } => {
            let sdk = open_sdk(&cli, false)?;
            let ast = parse_ast_args(
                ast_json.clone(),
                ast_file.clone(),
                kind.clone(),
                None,
                scope,
            )?;
            let page = sdk.catalog_facets(&ast, dimension, cursor.as_deref(), limit)?;
            serde_json::to_value(page)
                .map_err(|e| PfsError::new(ErrorCode::InternalError, e.to_string(), "Retry."))
        }

        Commands::Explain {
            ref asset_id,
            ref view_id,
            ref ast_json,
            ref ast_file,
        } => {
            let sdk = open_sdk(&cli, false)?;
            let ast = if ast_json.is_some() || ast_file.is_some() {
                Some(parse_ast_args(
                    ast_json.clone(),
                    ast_file.clone(),
                    None,
                    None,
                    ScopeArg::All,
                )?)
            } else {
                None
            };
            let res = sdk.catalog_explain(view_id.as_deref(), asset_id, None, ast.as_ref())?;
            serde_json::to_value(res)
                .map_err(|e| PfsError::new(ErrorCode::InternalError, e.to_string(), "Retry."))
        }

        Commands::Locations { ref asset_id } => {
            let sdk = open_sdk(&cli, false)?;
            let res = sdk.catalog_locations(asset_id)?;
            serde_json::to_value(res)
                .map_err(|e| PfsError::new(ErrorCode::InternalError, e.to_string(), "Retry."))
        }

        Commands::Dedup {
            ref source_ids,
            ref backup_roots,
        } => {
            let sdk = open_sdk(&cli, false)?;
            sdk.filing_dedup_report(source_ids, backup_roots)
        }

        Commands::FileArchive {
            ref root_id,
            ref rule_id,
            ref asset_id,
            fact_seq,
            ref source_path,
            ref archive_root,
            ref filename,
            ref buckets,
            advance_cursor,
        } => {
            let mut sdk = open_sdk(&cli, true)?;
            sdk.filing_execute(
                root_id,
                rule_id,
                asset_id,
                fact_seq,
                source_path,
                archive_root,
                filename,
                buckets,
                advance_cursor,
            )
        }

        Commands::HistoryCapture {
            ref store_dir,
            ref root_id,
            ref source_root,
            ref files,
            ref layers,
            ref parent_point_id,
            pinned,
        } => {
            let sdk = open_sdk(&cli, true)?;
            let parsed_layers = parse_history_layers(layers)?;
            let mut rel_files: Vec<(String, String, String)> = Vec::new();
            if files.is_empty() {
                let mut stmt = sdk
                    .db()
                    .conn()
                    .prepare_cached(
                        "SELECT o.asset_id, 'ent-' || o.origin_id, o.relative_path
                         FROM source_observations o
                         WHERE o.source_id = ?1 AND o.content_state = 'observed'
                           AND o.asset_id IS NOT NULL AND o.relative_path IS NOT NULL
                         ORDER BY o.relative_path",
                    )
                    .map_err(pfs_sdk::pfs_catalog::map_sql_err)?;
                let rows = stmt
                    .query_map(rusqlite::params![root_id], |r| {
                        Ok((
                            r.get::<_, String>(0)?,
                            r.get::<_, String>(1)?,
                            r.get::<_, String>(2)?,
                        ))
                    })
                    .map_err(pfs_sdk::pfs_catalog::map_sql_err)?;
                for row in rows {
                    rel_files.push(row.map_err(pfs_sdk::pfs_catalog::map_sql_err)?);
                }
            } else {
                for spec in files {
                    let parts: Vec<&str> = spec.splitn(3, ':').collect();
                    if parts.len() != 3 {
                        return Err(PfsError::invalid(format!(
                            "invalid --file '{}' (expected asset_id:entry_id:rel_path)",
                            spec
                        )));
                    }
                    rel_files.push((
                        parts[0].to_string(),
                        parts[1].to_string(),
                        parts[2].to_string(),
                    ));
                }
            }
            sdk.history_capture(
                store_dir,
                root_id,
                source_root,
                &rel_files,
                &parsed_layers,
                parent_point_id.as_deref(),
                pinned,
            )
        }

        Commands::HistoryRestore {
            ref store_dir,
            ref point_id,
            ref root_id,
            ref layers,
            ref dest_dir,
        } => {
            let sdk = open_sdk(&cli, false)?;
            let parsed_layers = parse_history_layers(layers)?;
            sdk.history_restore(store_dir, point_id, root_id, &parsed_layers, dest_dir)
        }

        Commands::HistoryExport {
            ref store_dir,
            ref point_id,
            ref root_id,
            ref export_dir,
            hardlinks,
        } => {
            let sdk = open_sdk(&cli, false)?;
            sdk.history_export(store_dir, point_id, root_id, export_dir, hardlinks)
        }

        Commands::Preview {
            ref command_json,
            ref command_file,
            ttl_ms,
        } => {
            let sdk = open_sdk(&cli, false)?;
            let cmd = parse_command_args(command_json.clone(), command_file.clone())?;
            let plan = sdk.commands_preview(&cmd, None, ttl_ms)?;
            serde_json::to_value(plan)
                .map_err(|e| PfsError::new(ErrorCode::InternalError, e.to_string(), "Retry."))
        }

        Commands::Commit {
            ref plan_id,
            ref op_id,
            mode,
        } => {
            let mut sdk = open_sdk(&cli, true)?;
            let cm = match mode {
                CommitModeArg::Local => CommandMode::LocalOnly,
                CommitModeArg::Synced => CommandMode::Synced,
            };
            let receipt = sdk.commands_commit(plan_id, op_id, cm)?;
            serde_json::to_value(receipt)
                .map_err(|e| PfsError::new(ErrorCode::InternalError, e.to_string(), "Retry."))
        }

        Commands::StorageProbe {
            ref instance_id,
            ref plugin,
            ref root_path,
            ref binding_json,
            ref scope,
            allow_write_test,
            ref register_role,
            ref failure_domain,
            ref display_name,
        } => {
            let mut sdk = open_sdk(&cli, false)?;
            let binding = build_binding(
                &cli.device,
                instance_id,
                plugin,
                root_path.as_deref(),
                binding_json.as_deref(),
                false,
            )?;
            let reg_warnings = ensure_instance_registered(
                &sdk,
                &binding,
                register_role.as_deref(),
                failure_domain.as_deref(),
                display_name.as_deref(),
            )?;
            sdk.connect_binding(&binding)?;
            let eff_scope = scope.as_deref().unwrap_or(&cli.space);
            let report = sdk.storage_probe(
                instance_id,
                ProbeConsent {
                    scope: eff_scope.to_string(),
                    allow_write_test,
                },
            )?;
            Ok(json!({
                "report": report,
                "registration_warnings": reg_warnings,
            }))
        }

        Commands::VaultImport {
            ref file,
            ref instance_id,
            ref plugin,
            ref root_path,
            ref binding_json,
            ref passphrase,
            ref passphrase_env,
            ref salt2,
            ref key_epoch,
            ref generation_id,
            ref scope,
            ref staging_dir,
            part_size,
            multipart,
            verify_decrypt,
            create_asset,
            ref parent_entry_id,
            ref import_id,
        } => {
            let mut sdk = open_sdk(&cli, true)?;
            if let Some(sd) = staging_dir {
                sdk.set_staging_dir(sd.clone());
            }
            let pw = load_passphrase(passphrase.clone(), passphrase_env)?;
            let keys = VaultKeys::derive(&cli.vault_id, key_epoch, &pw, salt2.as_deref())?;
            sdk.set_vault_keys(keys);

            let binding = build_binding(
                &cli.device,
                instance_id,
                plugin,
                root_path.as_deref(),
                binding_json.as_deref(),
                false,
            )?;
            ensure_instance_registered(&sdk, &binding, Some("primary"), None, None)?;
            sdk.connect_binding(&binding)?;

            let plaintext = std::fs::read(file).map_err(|e| {
                PfsError::new(
                    ErrorCode::SourceOffline,
                    format!("failed to read input file: {}", e),
                    "Check source file path and permissions.",
                )
            })?;
            let gen_id = generation_id
                .clone()
                .unwrap_or_else(|| format!("gen-{}", new_uuid()));
            let eff_scope = scope.as_deref().unwrap_or(&cli.space);
            let transfer = sdk.vault_import_bytes_typed(
                instance_id,
                eff_scope,
                &gen_id,
                &plaintext,
                None,
                part_size,
                multipart,
                verify_decrypt,
            )?;

            let mut receipt_val = Value::Null;
            if create_asset {
                let imp_id = import_id
                    .clone()
                    .unwrap_or_else(|| format!("imp-{}", new_uuid()));
                let fname = file
                    .file_name()
                    .map(|n| n.to_string_lossy().to_string())
                    .unwrap_or_else(|| "imported.bin".into());
                let spec = ImportSpec {
                    import_id: imp_id,
                    asset_id: None,
                    rev_id: None,
                    blob_id: Some(transfer.blob_id.clone()),
                    generation_id: Some(transfer.generation_id.clone()),
                    parent_entry_id: parent_entry_id.clone(),
                    namespace_id: "managed".into(),
                    name: fname,
                    kind: "file".into(),
                    plain_sha256: transfer.plain_sha256.clone(),
                    size_bytes: plaintext.len() as u64,
                    source_ref: Some(format!("cli-import:{}", transfer.generation_id)),
                    import_mode: "managed_copy".into(),
                    relations: vec![],
                };
                let cmd = build_import_command(&cli.space, &cli.device, &spec)?;
                let bundle = sdk.commands_submit(&cmd, CommandMode::LocalOnly)?;
                receipt_val = serde_json::to_value(bundle).unwrap_or(Value::Null);
            }

            Ok(json!({
                "transfer": transfer,
                "import_receipt": receipt_val,
            }))
        }

        Commands::SyncPublish {
            ref init_epoch,
            initial_seq,
            ref genesis_hash,
            ref command_json,
            ref command_file,
            pending,
        } => {
            let mut sdk = open_sdk(&cli, true)?;
            if let Some(ep) = init_epoch {
                let st = sdk.publisher_init(ep, initial_seq, genesis_hash)?;
                if !pending && command_json.is_none() && command_file.is_none() {
                    return serde_json::to_value(st).map_err(|e| {
                        PfsError::new(ErrorCode::InternalError, e.to_string(), "Retry.")
                    });
                }
            }
            if command_json.is_some() || command_file.is_some() {
                let cmd = parse_command_args(command_json.clone(), command_file.clone())?;
                let res = sdk.publisher_publish_command_typed(&cmd, None)?;
                return serde_json::to_value(res)
                    .map_err(|e| PfsError::new(ErrorCode::InternalError, e.to_string(), "Retry."));
            }
            if pending {
                let results = sdk.publisher_publish_pending()?;
                return Ok(json!({
                    "published_count": results.len(),
                    "results": results,
                }));
            }
            let st = sdk.publisher_state()?;
            serde_json::to_value(st)
                .map_err(|e| PfsError::new(ErrorCode::InternalError, e.to_string(), "Retry."))
        }

        Commands::GcRun {
            sweep,
            ref blob_id,
            ref generation_id,
            ref policy_json,
            ref instance_id,
            ref root_path,
            ref binding_json,
            ref scope,
            dispatch,
            purge,
            audit_verified,
        } => {
            let mut sdk = open_sdk(&cli, true)?;
            let mut swept = Vec::new();
            if sweep {
                swept = sdk.gc_sweep_after_restart()?;
            }
            if let (Some(bid), Some(gid)) = (blob_id.as_deref(), generation_id.as_deref()) {
                let plan = sdk.gc_plan_and_fence(bid, gid, policy_json)?;
                let mut dispatched = Vec::new();
                if dispatch {
                    let inst_id = instance_id.as_deref().ok_or_else(|| {
                        PfsError::invalid("--dispatch requires --instance-id")
                    })?;
                    let binding = build_binding(
                        &cli.device,
                        inst_id,
                        "local",
                        root_path.as_deref(),
                        binding_json.as_deref(),
                        true,
                    )?;
                    sdk.connect_binding(&binding)?;
                    let eff_scope = scope.as_deref().unwrap_or(&cli.space);
                    for t in &plan.targets {
                        if t.instance_id == inst_id {
                            let st = sdk.gc_dispatch_target(
                                &plan.intent_id,
                                &t.instance_id,
                                &t.locator,
                                &t.target_version,
                                eff_scope,
                                None,
                            )?;
                            dispatched.push(st);
                        }
                    }
                }
                if purge {
                    sdk.gc_purge_intent(&plan.intent_id, audit_verified)?;
                }
                return Ok(json!({
                    "swept_intents": swept,
                    "plan": plan,
                    "dispatched": dispatched,
                    "purged": purge,
                }));
            }
            Ok(json!({ "swept_intents": swept }))
        }

        Commands::MigratePrimary {
            ref source_instance_id,
            ref source_root,
            ref source_binding_json,
            ref target_instance_id,
            ref target_root,
            ref target_binding_json,
            ref passphrase,
            ref passphrase_env,
            ref salt2,
            ref key_epoch,
            ref scope,
            abort_after,
            fail_before_switch,
        } => {
            let mut sdk = open_sdk(&cli, true)?;
            let pw = load_passphrase(passphrase.clone(), passphrase_env)?;
            let keys = VaultKeys::derive(&cli.vault_id, key_epoch, &pw, salt2.as_deref())?;
            sdk.set_vault_keys(keys);

            let src_binding = build_binding(
                &cli.device,
                source_instance_id,
                "local",
                source_root.as_deref(),
                source_binding_json.as_deref(),
                false,
            )?;
            let dst_binding = build_binding(
                &cli.device,
                target_instance_id,
                "local",
                target_root.as_deref(),
                target_binding_json.as_deref(),
                false,
            )?;
            ensure_instance_registered(&sdk, &src_binding, Some("primary"), Some("fd-src"), None)?;
            ensure_instance_registered(&sdk, &dst_binding, Some("replica"), Some("fd-dst"), None)?;
            sdk.connect_binding(&src_binding)?;
            sdk.connect_binding(&dst_binding)?;

            let eff_scope = scope.as_deref().unwrap_or(&cli.space);
            let report = sdk.storage_migrate_primary(
                source_instance_id,
                target_instance_id,
                &cli.vault_id,
                eff_scope,
                abort_after,
                fail_before_switch,
            )?;
            serde_json::to_value(report)
                .map_err(|e| PfsError::new(ErrorCode::InternalError, e.to_string(), "Retry."))
        }

        Commands::ExportCatalog { ref out } => {
            let sdk = open_sdk(&cli, false)?;
            let dump = sdk.export_managed_catalog_json()?;
            if let Some(path) = out {
                let text = serde_json::to_string_pretty(&dump).unwrap_or_else(|_| "{}".into());
                std::fs::write(path, text).map_err(|e| {
                    PfsError::new(
                        ErrorCode::StorageError,
                        format!("failed to write catalog export: {}", e),
                        "Check destination path permissions.",
                    )
                })?;
                return Ok(json!({
                    "exported_to": path.to_string_lossy(),
                    "space_id": cli.space,
                }));
            }
            Ok(dump)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pfs_sdk::pfs_model::OperationCommand;

    fn exec(args: &[&str]) -> PfsResult<Value> {
        let mut full = vec!["pfs-desktop"];
        full.extend_from_slice(args);
        let cli = Cli::try_parse_from(full).expect("valid CLI args");
        run(cli)
    }

    #[test]
    fn desktop_cli_covers_all_p0_to_p3_subcommands() {
        let tmp = tempfile::tempdir().unwrap();
        let db = tmp.path().join("desktop.db");
        let db_s = db.to_str().unwrap();
        let src_dir = tmp.path().join("src-dir");
        let arch_dir = tmp.path().join("archive");
        let hist_dir = tmp.path().join("history");
        let hist_restore = tmp.path().join("history-restored");
        let hist_export = tmp.path().join("history-exported");
        let store_a = tmp.path().join("store-a");
        let store_b = tmp.path().join("store-b");
        let staging_dir = tmp.path().join("staging");
        let catalog_out = tmp.path().join("exported-catalog.json");
        std::fs::create_dir_all(&src_dir).unwrap();
        let sample = src_dir.join("invoice.txt");
        std::fs::write(&sample, b"desktop-cli-invoice-payload").unwrap();

        // 1. describe
        let d = exec(&["--db", db_s, "describe"]).unwrap();
        assert_eq!(d["sdk_api"], 1);

        // 2. scan (P0)
        let sc = exec(&[
            "--db", db_s, "--space", "sp1", "scan",
            "--source-id", "src-1", "--root", src_dir.to_str().unwrap(),
        ])
        .unwrap();
        assert_eq!(sc["summary"]["files_seen"], 1);

        // 3. query (P0)
        let q = exec(&["--db", db_s, "--space", "sp1", "query"]).unwrap();
        assert_eq!(q["items"].as_array().unwrap().len(), 1);
        let asset_id = q["items"][0]["asset_id"].as_str().unwrap().to_string();

        // 4. facets (P0)
        let f = exec(&[
            "--db", db_s, "--space", "sp1", "facets", "--dimension", "core.kind",
        ])
        .unwrap();
        assert!(!f["items"].as_array().unwrap().is_empty());

        // 5. explain (P0)
        let ast_json = r#"{"schema":1,"scope":"all","where":{"field":"core.kind","op":"exists","value":true}}"#;
        let ex = exec(&[
            "--db", db_s, "--space", "sp1", "explain",
            "--asset-id", &asset_id, "--ast-json", ast_json,
        ])
        .unwrap();
        assert_eq!(ex["matched"], true);

        // 6. locations (P0)
        let loc = exec(&[
            "--db", db_s, "--space", "sp1", "locations", "--asset-id", &asset_id,
        ])
        .unwrap();
        assert_eq!(loc["known_entry_count"], 1);

        // 7. dedup (P0)
        let dd = exec(&[
            "--db", db_s, "--space", "sp1", "dedup", "--source-id", "src-1",
        ])
        .unwrap();
        assert_eq!(dd["total_unique_files"], 1);

        // 8. file-archive (P1)
        let fa = exec(&[
            "--db", db_s, "--space", "sp1", "file-archive",
            "--root-id", "src-1", "--rule-id", "r1", "--asset-id", &asset_id,
            "--fact-seq", "1", "--source-path", sample.to_str().unwrap(),
            "--archive-root", arch_dir.to_str().unwrap(), "--filename", "invoice.txt",
            "--bucket", "Tax", "--advance-cursor",
        ])
        .unwrap();
        assert_eq!(fa["outcome"]["state"], "done");

        // 9-11. history-capture / history-restore / history-export (P1)
        let hc = exec(&[
            "--db", db_s, "--space", "sp1", "history-capture",
            "--store-dir", hist_dir.to_str().unwrap(),
            "--root-id", "src-1", "--source-root", src_dir.to_str().unwrap(),
            "--layers", "content,placement,semantic", "--pinned",
        ])
        .unwrap();
        let point_id = hc["point_id"].as_str().unwrap().to_string();

        exec(&[
            "--db", db_s, "--space", "sp1", "history-restore",
            "--store-dir", hist_dir.to_str().unwrap(),
            "--point-id", &point_id, "--root-id", "src-1",
            "--layers", "content", "--dest-dir", hist_restore.to_str().unwrap(),
        ])
        .unwrap();
        assert!(hist_restore.join("invoice.txt").exists());

        exec(&[
            "--db", db_s, "--space", "sp1", "history-export",
            "--store-dir", hist_dir.to_str().unwrap(),
            "--point-id", &point_id, "--root-id", "src-1",
            "--export-dir", hist_export.to_str().unwrap(),
        ])
        .unwrap();
        assert!(hist_export.join("invoice.txt").exists());

        // 12-13. preview & commit (P1/P3)
        {
            let sdk = PfsSdk::open(&db, "sp1", "desktop-1").unwrap();
            sdk.db()
                .ensure_namespace_root("sp1", "managed", "dir-m", "Managed", "managed")
                .unwrap();
        }
        let create_cmd = OperationCommand {
            op_id: "op-cli-1".into(),
            space_id: "sp1".into(),
            actor_device: "desktop-1".into(),
            command_schema: 2,
            entity: "entry".into(),
            entity_id: "ent-cli-1".into(),
            kind: "entry.create".into(),
            base_rev: None,
            expected_name_rev: None,
            expected_parent_rev: None,
            payload_schema: 2,
            payload: json!({"name": "managed-note.txt", "parent_entry_id": "dir-m"}),
        };
        let cmd_str = serde_json::to_string(&create_cmd).unwrap();
        let prev = exec(&[
            "--db", db_s, "--space", "sp1", "preview", "--command-json", &cmd_str,
        ])
        .unwrap();
        let plan_id = prev["plan_id"].as_str().unwrap().to_string();
        let com = exec(&[
            "--db", db_s, "--space", "sp1", "commit",
            "--plan-id", &plan_id, "--op-id", "op-cli-1", "--mode", "local",
        ])
        .unwrap();
        assert_eq!(com["terminal"]["status"], "committed_local");

        // 14. storage-probe (P2)
        let pr = exec(&[
            "--db", db_s, "--space", "sp1", "--vault-id", "v1", "storage-probe",
            "--instance-id", "inst-a", "--plugin", "local",
            "--root-path", store_a.to_str().unwrap(),
            "--allow-write-test", "--register-role", "primary", "--failure-domain", "fd-a",
        ])
        .unwrap();
        assert_eq!(pr["report"]["safe_for_publish"], true);

        // 15. vault-import (P2)
        let imp = exec(&[
            "--db", db_s, "--space", "sp1", "--vault-id", "v1", "vault-import",
            "--file", sample.to_str().unwrap(),
            "--instance-id", "inst-a", "--plugin", "local",
            "--root-path", store_a.to_str().unwrap(),
            "--passphrase", "cli-test-pw",
            "--staging-dir", staging_dir.to_str().unwrap(),
            "--verify-decrypt", "--create-asset", "--parent-entry-id", "dir-m",
        ])
        .unwrap();
        assert_eq!(imp["transfer"]["verification_level"], "decrypt_plaintext");

        // 16. sync-publish (P3)
        let pub_init = exec(&[
            "--db", db_s, "--space", "sp1", "sync-publish", "--init-epoch", "ep-cli-1",
        ])
        .unwrap();
        assert_eq!(pub_init["epoch"], "ep-cli-1");

        // 17. gc-run --sweep (P3)
        let gc = exec(&["--db", db_s, "--space", "sp1", "gc-run", "--sweep"]).unwrap();
        assert!(gc["swept_intents"].is_array());

        // 18. migrate-primary (P3 / S05)
        let mig = exec(&[
            "--db", db_s, "--space", "sp1", "--vault-id", "v1", "migrate-primary",
            "--source-instance-id", "inst-a", "--source-root", store_a.to_str().unwrap(),
            "--target-instance-id", "inst-b", "--target-root", store_b.to_str().unwrap(),
            "--passphrase", "cli-test-pw",
        ])
        .unwrap();
        assert_eq!(mig["phase"], "switched");

        // 19. export-catalog (P3)
        exec(&[
            "--db", db_s, "--space", "sp1", "export-catalog",
            "--out", catalog_out.to_str().unwrap(),
        ])
        .unwrap();
        assert!(catalog_out.exists());
    }
}

