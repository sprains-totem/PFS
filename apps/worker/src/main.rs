//! Headless Personal Data Space Worker (`pfs-worker`, TDD v2.5 W0/W1, W01, §8.3, §9.3).
//!
//! Safety invariants enforced unconditionally:
//! 1. Single-owner `fs2` queue lock (`WriterLock`) on `<space_dir>/.pfs-writer.lock` (W01):
//!    Desktop and local Worker can NEVER concurrently consume the same local write queue.
//! 2. No auto-leader-election: `publish` and `gc-sweep` STRICTLY refuse execution unless
//!    `(device, host)` matches the active designated publisher in `publisher_state`.
//! 3. Explicit manual `epoch` handoff: never resets `seq`; forces `read_only` if the old
//!    publisher is not explicitly confirmed stopped.
//! 4. Non-publisher workers may run read-only verification (`verify-backup`, `describe`)
//!    and non-arbitrating `run-once` checks without ever writing publisher decisions or GC.

use clap::{Parser, Subcommand};
use pfs_sdk::pfs_commands::is_writer_lock_held;
use pfs_sdk::pfs_model::{redact_log_text, ErrorCode, OperationCommand, PfsError, PfsResult};
use pfs_sdk::pfs_storage_contract::DeviceBinding;
use pfs_sdk::pfs_sync::PublisherMode;
use pfs_sdk::pfs_vault::VaultKeys;
use pfs_sdk::{PfsSdk, RestoreTarget, SdkConfig};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

#[derive(Debug, Parser)]
#[command(
    name = "pfs-worker",
    version,
    about = "Headless Personal Data Space Worker (TDD v2.5 W0/W1, W01)"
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

    /// Vault identifier.
    #[arg(long, global = true, default_value = "vault-1")]
    vault_id: String,

    /// Worker device identifier (checked against `publisher_state.publisher_device_id`).
    #[arg(long, global = true, default_value = "worker-device-1")]
    device: String,

    /// Worker host identifier (checked against `publisher_state.publisher_host_id`).
    #[arg(long, global = true, default_value = "worker-host-1")]
    host: String,

    /// Emit machine-readable JSON output.
    #[arg(long, global = true)]
    json: bool,

    #[command(subcommand)]
    command: Commands,
}

#[derive(Debug, Subcommand)]
enum Commands {
    /// Print compiled SDK versions, enabled features, current publisher state, and queue lock status.
    Describe,

    /// Run a single headless pass under the W01 single-owner `fs2` queue lock.
    /// Active designated publishers sweep interrupted GC intents and publish pending commands.
    /// Non-publisher workers NEVER arbitrate or execute GC.
    RunOnce {
        /// Fail with non-zero exit if this worker is not the active designated publisher.
        #[arg(long)]
        require_publisher: bool,
    },

    /// Publish pending queued operations or a specific command JSON.
    /// Enforces W01 lock and strictly refuses execution if this host/device is not the active publisher.
    Publish {
        #[arg(long)]
        command_json: Option<String>,
        #[arg(long)]
        command_file: Option<PathBuf>,
        /// Publish all pending operations in queue order.
        #[arg(long)]
        pending: bool,
    },

    /// Explicit manual publisher epoch handoff (§8.3, PUB-SEQ, W01).
    /// Continues `seq` monotonically (never resets); sets space to `read_only` if `--old-writer-stopped` is false.
    Handoff {
        #[arg(long)]
        old_epoch: String,
        #[arg(long)]
        verified_last_seq: i64,
        #[arg(long)]
        verified_commit_hash: String,
        /// Target new publisher device ID (defaults to `--device`).
        #[arg(long)]
        new_device: Option<String>,
        /// Target new publisher host ID (defaults to `--host`).
        #[arg(long)]
        new_host: Option<String>,
        /// Explicit operator attestation that the old publisher process is confirmed stopped.
        #[arg(long)]
        old_writer_stopped: bool,
    },

    /// Read-only independent backup / vault recovery verification (allowed on non-publisher W0 workers).
    VerifyBackup {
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
        /// Local storage instance mappings formatted as `instance_id=/abs/or/rel/path`.
        #[arg(long = "instance")]
        instances: Vec<String>,
        /// Optional JSON files containing `DeviceBinding` specs (for S3/WebDAV/local).
        #[arg(long = "binding-json")]
        binding_jsons: Vec<PathBuf>,
        #[arg(long)]
        allow_partial: bool,
    },

    /// Sweep pending GC intents after restart and optionally plan/fence/dispatch/purge a target generation.
    /// Enforces W01 lock and strictly refuses execution if this host/device is not the active publisher.
    GcSweep {
        #[arg(long)]
        blob_id: Option<String>,
        #[arg(long)]
        generation_id: Option<String>,
        #[arg(long, default_value = "{\"reason\":\"worker_gc_sweep\"}")]
        policy_json: String,
        #[arg(long = "instance")]
        instances: Vec<String>,
        #[arg(long = "binding-json")]
        binding_jsons: Vec<PathBuf>,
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
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    let json_mode = cli.json;
    match run(cli) {
        Ok(val) => {
            println!(
                "{}",
                serde_json::to_string_pretty(&val).unwrap_or_else(|_| "{}".into())
            );
            ExitCode::SUCCESS
        }
        Err((exit_code, err, report_opt)) => {
            let safe_msg = redact_log_text(&err.message);
            let safe_next = redact_log_text(&err.next_step);
            if json_mode {
                let mut obj = json!({
                    "error": {
                        "code": err.code,
                        "message": safe_msg,
                        "retryable": err.retryable,
                        "next_step": safe_next,
                        "op_id": err.op_id,
                    }
                });
                if let Some(rep) = report_opt {
                    obj["report"] = rep;
                }
                eprintln!("{}", serde_json::to_string_pretty(&obj).unwrap_or_default());
            } else {
                if let Some(rep) = report_opt {
                    if let Some(summary) = rep.get("human_summary").and_then(|v| v.as_str()) {
                        eprintln!("{}", summary);
                    }
                }
                eprintln!("ERROR [{:?}]: {}\nNext step: {}", err.code, safe_msg, safe_next);
            }
            ExitCode::from(exit_code)
        }
    }
}

fn effective_space_dir(cli: &Cli) -> PathBuf {
    cli.space_dir.clone().unwrap_or_else(|| {
        cli.db
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("."))
    })
}

fn open_worker_sdk(cli: &Cli, acquire_lock: bool) -> PfsResult<PfsSdk> {
    let mut cfg = SdkConfig::persistent(cli.db.clone(), cli.space.clone(), cli.device.clone());
    cfg.host_id = cli.host.clone();
    cfg.vault_id = Some(cli.vault_id.clone());
    cfg.space_dir = Some(effective_space_dir(cli));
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

fn connect_instances(
    sdk: &mut PfsSdk,
    device_id: &str,
    instances: &[String],
    binding_jsons: &[PathBuf],
    read_only: bool,
    allow_delete: bool,
) -> PfsResult<()> {
    for spec in instances {
        let Some((inst_id, raw_path)) = spec.split_once('=') else {
            return Err(PfsError::invalid(format!(
                "invalid --instance '{}' (expected instance_id=/path/to/root)",
                spec
            )));
        };
        let p = Path::new(raw_path);
        let abs = p.canonicalize().unwrap_or_else(|_| p.to_path_buf());
        let root_str = abs.to_string_lossy().to_string();
        let mut params = BTreeMap::new();
        params.insert("root_path".into(), root_str.clone());
        let binding = DeviceBinding {
            device_id: device_id.to_string(),
            instance_id: inst_id.to_string(),
            plugin_id: "local".into(),
            root_identity: format!("local://{}", root_str),
            config_rev: 0,
            read_only,
            allow_delete,
            params,
            credential_secret: None,
        };
        sdk.connect_binding(&binding)?;
    }
    for path in binding_jsons {
        let raw = std::fs::read_to_string(path)
            .map_err(|e| PfsError::invalid(format!("failed to read binding JSON: {}", e)))?;
        let mut binding: DeviceBinding = serde_json::from_str(&raw)
            .map_err(|e| PfsError::invalid(format!("invalid binding JSON: {}", e)))?;
        if binding.device_id.is_empty() {
            binding.device_id = device_id.to_string();
        }
        binding.read_only = read_only || binding.read_only;
        binding.allow_delete = allow_delete && binding.allow_delete;
        sdk.connect_binding(&binding)?;
    }
    Ok(())
}

type WorkerErr = (u8, PfsError, Option<Value>);

fn map_err(err: PfsError) -> WorkerErr {
    (1, err, None)
}

fn run(cli: Cli) -> Result<Value, WorkerErr> {
    match cli.command {
        Commands::Describe => {
            let lock_held = is_writer_lock_held(&effective_space_dir(&cli));
            let versions = PfsSdk::describe_static();
            let pub_state = if cli.db.exists() {
                open_worker_sdk(&cli, false)
                    .ok()
                    .and_then(|sdk| sdk.publisher_state().ok().flatten())
            } else {
                None
            };
            let is_active_owner = pub_state.as_ref().map(|st| {
                st.state == PublisherMode::Active
                    && st.publisher_device_id == cli.device
                    && st.publisher_host_id == cli.host
            });
            Ok(json!({
                "versions": versions,
                "space_id": cli.space,
                "device_id": cli.device,
                "host_id": cli.host,
                "writer_lock_held": lock_held,
                "publisher_state": pub_state,
                "is_active_publisher": is_active_owner.unwrap_or(false),
            }))
        }

        Commands::RunOnce { require_publisher } => {
            // Strictly enforce single-owner `fs2` queue lock (W01).
            let mut sdk = open_worker_sdk(&cli, true).map_err(map_err)?;
            match sdk.publisher_assert_active_owner() {
                Ok(state) => {
                    let swept = sdk.gc_sweep_after_restart().map_err(map_err)?;
                    let published = sdk.publisher_publish_pending().map_err(map_err)?;
                    Ok(json!({
                        "role": "active_publisher",
                        "epoch": state.epoch,
                        "swept_gc_intents": swept,
                        "published_count": published.len(),
                        "results": published,
                    }))
                }
                Err(err) => {
                    if require_publisher {
                        return Err(map_err(err));
                    }
                    // Non-publisher worker: NEVER arbitrate and NEVER run GC (W01)!
                    let pending_count = sdk
                        .commands_list_pending()
                        .map(|v| v.len())
                        .unwrap_or(0);
                    Ok(json!({
                        "role": "non_publisher_observer",
                        "arbitration_skipped": true,
                        "gc_skipped": true,
                        "reason": err.message,
                        "observed_pending_operations": pending_count,
                        "published_count": 0,
                        "swept_gc_intents": [],
                    }))
                }
            }
        }

        Commands::Publish {
            ref command_json,
            ref command_file,
            pending,
        } => {
            // Strictly enforce W01 single-owner lock AND active publisher ownership!
            let mut sdk = open_worker_sdk(&cli, true).map_err(map_err)?;
            sdk.publisher_assert_active_owner().map_err(map_err)?;

            if command_json.is_some() || command_file.is_some() {
                let raw = if let Some(s) = command_json {
                    s.clone()
                } else {
                    let p = command_file.as_ref().unwrap();
                    std::fs::read_to_string(p).map_err(|e| {
                        map_err(PfsError::invalid(format!(
                            "failed to read command file: {}",
                            e
                        )))
                    })?
                };
                let cmd: OperationCommand = serde_json::from_str(&raw).map_err(|e| {
                    map_err(PfsError::invalid(format!(
                        "invalid OperationCommand JSON: {}",
                        e
                    )))
                })?;
                let res = sdk
                    .publisher_publish_command_typed(&cmd, None)
                    .map_err(map_err)?;
                return serde_json::to_value(res)
                    .map_err(|e| map_err(PfsError::new(ErrorCode::InternalError, e.to_string(), "Retry.")));
            }

            if pending || (command_json.is_none() && command_file.is_none()) {
                let results = sdk.publisher_publish_pending().map_err(map_err)?;
                return Ok(json!({
                    "published_count": results.len(),
                    "results": results,
                }));
            }
            unreachable!()
        }

        Commands::Handoff {
            ref old_epoch,
            verified_last_seq,
            ref verified_commit_hash,
            ref new_device,
            ref new_host,
            old_writer_stopped,
        } => {
            // Single-owner W01 lock prevents racing handoff with local desktop/worker.
            let mut sdk = open_worker_sdk(&cli, true).map_err(map_err)?;
            let target_dev = new_device.as_deref().unwrap_or(&cli.device);
            let target_host = new_host.as_deref().unwrap_or(&cli.host);
            let next_state = sdk
                .publisher_handoff_epoch(
                    old_epoch,
                    verified_last_seq,
                    verified_commit_hash,
                    target_dev,
                    target_host,
                    old_writer_stopped,
                )
                .map_err(map_err)?;
            serde_json::to_value(next_state)
                .map_err(|e| map_err(PfsError::new(ErrorCode::InternalError, e.to_string(), "Retry.")))
        }

        Commands::VerifyBackup {
            ref passphrase,
            ref passphrase_env,
            ref salt2,
            ref key_epoch,
            ref scope,
            ref instances,
            ref binding_jsons,
            allow_partial,
        } => {
            let mut sdk = open_worker_sdk(&cli, false).map_err(map_err)?;
            let pw = load_passphrase(passphrase.clone(), passphrase_env).map_err(map_err)?;
            let keys =
                VaultKeys::derive(&cli.vault_id, key_epoch, &pw, salt2.as_deref()).map_err(map_err)?;
            sdk.set_vault_keys(keys);
            connect_instances(&mut sdk, &cli.device, instances, binding_jsons, true, false)
                .map_err(map_err)?;

            let eff_scope = scope.as_deref().unwrap_or(&cli.space).to_string();
            let target = RestoreTarget {
                vault_id: cli.vault_id.clone(),
                scope: eff_scope,
                allow_partial,
                export_dir: None,
                expected_plain_digests: None,
            };
            let plan = sdk.restore_inspect("worker-verify", &target).map_err(map_err)?;
            match sdk.restore_verify(&plan.plan_id) {
                Ok(report) => serde_json::to_value(report).map_err(|e| {
                    map_err(PfsError::new(ErrorCode::InternalError, e.to_string(), "Retry."))
                }),
                Err(verr) => {
                    let rep_val = verr.report.map(|r| {
                        let mut v = serde_json::to_value(&r).unwrap_or(Value::Null);
                        if let Some(obj) = v.as_object_mut() {
                            obj.insert(
                                "human_summary".into(),
                                Value::String(r.to_human_summary()),
                            );
                        }
                        v
                    });
                    Err((2, verr.error, rep_val))
                }
            }
        }

        Commands::GcSweep {
            ref blob_id,
            ref generation_id,
            ref policy_json,
            ref instances,
            ref binding_jsons,
            ref scope,
            dispatch,
            purge,
            audit_verified,
        } => {
            // Strictly enforce W01 single-owner lock AND active publisher ownership!
            let mut sdk = open_worker_sdk(&cli, true).map_err(map_err)?;
            sdk.publisher_assert_active_owner().map_err(map_err)?;

            let swept = sdk.gc_sweep_after_restart().map_err(map_err)?;
            if let (Some(bid), Some(gid)) = (blob_id.as_deref(), generation_id.as_deref()) {
                let plan = sdk
                    .gc_plan_and_fence(bid, gid, policy_json)
                    .map_err(map_err)?;
                let mut dispatched = Vec::new();
                if dispatch {
                    connect_instances(&mut sdk, &cli.device, instances, binding_jsons, false, true)
                        .map_err(map_err)?;
                    let eff_scope = scope.as_deref().unwrap_or(&cli.space);
                    for t in &plan.targets {
                        if sdk.get_provider(&t.instance_id).is_some() {
                            let st = sdk
                                .gc_dispatch_target(
                                    &plan.intent_id,
                                    &t.instance_id,
                                    &t.locator,
                                    &t.target_version,
                                    eff_scope,
                                    None,
                                )
                                .map_err(map_err)?;
                            dispatched.push(st);
                        }
                    }
                }
                if purge {
                    sdk.gc_purge_intent(&plan.intent_id, audit_verified)
                        .map_err(map_err)?;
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
    }
}
