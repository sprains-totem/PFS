//! Minimal Standalone Recovery CLI (`pfs-recovery-cli`, TDD v2.5 §6.2.1, §9.2, §15, SDK01).
//!
//! Compiled strictly with `pfs-sdk` (`default-features = false, features = ["vault", "backup"]`) —
//! ZERO filing, publisher, or GUI dependencies.
//!
//! Full-accounting contract (§9.2):
//! - `inspect`, `verify`, and `export` print the complete human or `--json` `RecoveryReport`
//!   (counts of expected/found/recovered assets, revisions, blobs, collections, views, facts,
//!   events, plus every missing, duplicate, corrupted, conflict, disconnected source, unknown
//!   field, and permission issue with exact `asset_id`/`rev_id`/`blob_id`/`provider`/`locator`).
//! - NEVER silently skips missing/corrupted items: exits with non-zero status code (2) on ANY
//!   issue unless `--allow-partial` is explicitly supplied by the user.
//! - NEVER writes plaintext passphrases or storage secrets into reports, logs, or exported files.

use clap::{Parser, Subcommand};
use pfs_sdk::pfs_model::{redact_log_text, ErrorCode, PfsError, PfsResult};
use pfs_sdk::pfs_storage_contract::DeviceBinding;
use pfs_sdk::pfs_vault::VaultKeys;
use pfs_sdk::{IntegrityReport, PfsSdk, RestoreTarget, SdkConfig};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

const EXIT_FATAL: u8 = 1;
const EXIT_INCOMPLETE_BACKUP: u8 = 2;

#[derive(Debug, Parser)]
#[command(
    name = "pfs-recovery-cli",
    version,
    about = "Minimal standalone Personal Data Space recovery tool (TDD v2.5 §9.2)"
)]
struct Cli {
    /// Path to the recovered SQLite catalog database snapshot.
    #[arg(long, global = true)]
    db: Option<PathBuf>,

    /// Space identifier inside the catalog.
    #[arg(long, global = true, default_value = "default")]
    space: String,

    /// Vault identifier matching `vault.meta.json`.
    #[arg(long, global = true, default_value = "vault-1")]
    vault_id: String,

    /// Storage locator scope (defaults to `--space`).
    #[arg(long, global = true)]
    scope: Option<String>,

    /// Vault passphrase (or set via `--passphrase-env`; NEVER written to reports or exports).
    #[arg(long, global = true)]
    passphrase: Option<String>,

    /// Environment variable holding the vault passphrase if `--passphrase` is omitted.
    #[arg(long, global = true, default_value = "PFS_VAULT_PASSPHRASE")]
    passphrase_env: String,

    /// Optional rclone crypt salt2 (password2).
    #[arg(long, global = true)]
    salt2: Option<String>,

    /// Vault key epoch.
    #[arg(long, global = true, default_value = "ep-1")]
    key_epoch: String,

    /// Local storage instances mapped as `instance_id=/path/to/storage/root`.
    #[arg(long = "instance", global = true)]
    instances: Vec<String>,

    /// Optional JSON files containing `DeviceBinding` specs (for S3, WebDAV, or local).
    #[arg(long = "binding-json", global = true)]
    binding_jsons: Vec<PathBuf>,

    /// Emit full machine-readable JSON output (`RecoveryReport`).
    #[arg(long, global = true)]
    json: bool,

    #[command(subcommand)]
    command: Commands,
}

#[derive(Debug, Subcommand)]
enum Commands {
    /// Inspect catalog + all expected blobs/replicas and print the full accounting report.
    /// Exits non-zero on ANY missing/corrupted/unresolved item unless `--allow-partial` is set.
    Inspect {
        #[arg(long, default_value = "recovery-root")]
        root_id: String,
        #[arg(long)]
        allow_partial: bool,
    },

    /// Verify every expected asset, revision, blob, replica ciphertext digest, AEAD decryption,
    /// HMAC blob_id, collection, view AST, commit chain, source, and conflict.
    /// Exits non-zero on ANY issue unless `--allow-partial` is set.
    Verify {
        #[arg(long, default_value = "recovery-root")]
        root_id: String,
        #[arg(long)]
        allow_partial: bool,
    },

    /// Verify and export decrypted original files, managed catalog JSON, SHA-256 checksums,
    /// and the full `recovery_report.json` into `--out-dir` (zero passphrases/secrets exported).
    /// Exits non-zero without exporting on ANY issue unless `--allow-partial` is set.
    Export {
        #[arg(long, default_value = "recovery-root")]
        root_id: String,
        #[arg(long)]
        out_dir: PathBuf,
        #[arg(long)]
        allow_partial: bool,
    },
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    let json_mode = cli.json;
    match run(&cli) {
        Ok(Outcome::Report {
            report,
            allow_partial,
            extra,
        }) => {
            emit_report(&report, extra.as_ref(), json_mode);
            if !report.complete && !allow_partial {
                ExitCode::from(EXIT_INCOMPLETE_BACKUP)
            } else {
                ExitCode::SUCCESS
            }
        }
        Err(Failure::Incomplete { error, report }) => {
            emit_incomplete(&error, &report, json_mode);
            ExitCode::from(EXIT_INCOMPLETE_BACKUP)
        }
        Err(Failure::Fatal(err)) => {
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
            ExitCode::from(EXIT_FATAL)
        }
    }
}

enum Outcome {
    Report {
        report: IntegrityReport,
        allow_partial: bool,
        extra: Option<Value>,
    },
}

enum Failure {
    Incomplete {
        error: PfsError,
        report: IntegrityReport,
    },
    Fatal(PfsError),
}

impl From<PfsError> for Failure {
    fn from(err: PfsError) -> Self {
        Self::Fatal(err)
    }
}

fn emit_report(report: &IntegrityReport, extra: Option<&Value>, json_mode: bool) {
    if json_mode {
        if let Some(ex) = extra {
            println!(
                "{}",
                serde_json::to_string_pretty(ex).unwrap_or_else(|_| report.to_json())
            );
        } else {
            println!("{}", report.to_json());
        }
    } else {
        println!("{}", report.to_human_summary());
        if let Some(ex) = extra {
            if let Some(dir) = ex.get("export_dir").and_then(|v| v.as_str()) {
                let count = ex
                    .get("exported_files")
                    .and_then(|v| v.as_array())
                    .map(|a| a.len())
                    .unwrap_or(0);
                println!("Exported {} file(s) + catalog + report to {}", count, dir);
            }
        }
    }
}

fn emit_incomplete(error: &PfsError, report: &IntegrityReport, json_mode: bool) {
    if json_mode {
        // Print complete RecoveryReport JSON to stdout AND structured error detail to stderr
        // so both stdout-parsing scripts and exit-code checks get full accounting (§9.2).
        println!("{}", report.to_json());
        let err_obj = json!({
            "error": {
                "code": error.code,
                "message": redact_log_text(&error.message),
                "retryable": error.retryable,
                "next_step": redact_log_text(&error.next_step),
            }
        });
        eprintln!("{}", serde_json::to_string_pretty(&err_obj).unwrap_or_default());
    } else {
        println!("{}", report.to_human_summary());
        eprintln!(
            "RECOVERY INCOMPLETE [{:?}]: {}\nNext step: {}",
            error.code,
            redact_log_text(&error.message),
            redact_log_text(&error.next_step)
        );
    }
}

fn load_passphrase(cli: &Cli) -> PfsResult<String> {
    if let Some(ref p) = cli.passphrase {
        if !p.is_empty() {
            return Ok(p.clone());
        }
    }
    if let Ok(p) = std::env::var(&cli.passphrase_env) {
        if !p.is_empty() {
            return Ok(p);
        }
    }
    Err(PfsError::new(
        ErrorCode::PermissionRequired,
        format!(
            "vault passphrase not supplied (pass --passphrase or set {})",
            cli.passphrase_env
        ),
        "Provide the vault passphrase separated from recovery manifests (zero backdoors).",
    ))
}

fn open_recovery_sdk(cli: &Cli) -> PfsResult<PfsSdk> {
    let db_path = cli
        .db
        .as_ref()
        .ok_or_else(|| PfsError::invalid("--db <PATH> is required"))?;
    if !db_path.exists() {
        return Err(PfsError::not_found(format!(
            "catalog database not found at '{}'",
            db_path.display()
        )));
    }
    let mut cfg = SdkConfig::persistent(db_path.clone(), cli.space.clone(), "recovery-cli");
    cfg.vault_id = Some(cli.vault_id.clone());
    cfg.acquire_writer_lock = false;
    let mut sdk = PfsSdk::open_with_config(cfg)?;

    let pw = load_passphrase(cli)?;
    let keys = VaultKeys::derive(&cli.vault_id, &cli.key_epoch, &pw, cli.salt2.as_deref())?;
    sdk.set_vault_keys(keys);

    for spec in &cli.instances {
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
            device_id: "recovery-cli".into(),
            instance_id: inst_id.to_string(),
            plugin_id: "local".into(),
            root_identity: format!("local://{}", root_str),
            config_rev: 0,
            read_only: true,
            allow_delete: false,
            params,
            credential_secret: None,
        };
        sdk.connect_binding(&binding)?;
    }

    for path in &cli.binding_jsons {
        let raw = std::fs::read_to_string(path)
            .map_err(|e| PfsError::invalid(format!("failed to read binding JSON: {}", e)))?;
        let mut binding: DeviceBinding = serde_json::from_str(&raw)
            .map_err(|e| PfsError::invalid(format!("invalid binding JSON: {}", e)))?;
        binding.read_only = true;
        binding.allow_delete = false;
        if binding.device_id.is_empty() {
            binding.device_id = "recovery-cli".into();
        }
        sdk.connect_binding(&binding)?;
    }

    Ok(sdk)
}

fn run(cli: &Cli) -> Result<Outcome, Failure> {
    let mut sdk = open_recovery_sdk(cli)?;
    let scope = cli.scope.clone().unwrap_or_else(|| cli.space.clone());

    match cli.command {
        Commands::Inspect {
            ref root_id,
            allow_partial,
        } => {
            let target = RestoreTarget {
                vault_id: cli.vault_id.clone(),
                scope,
                allow_partial,
                export_dir: None,
                expected_plain_digests: None,
            };
            let plan = sdk.restore_inspect(root_id, &target)?;
            if !plan.report.complete && !allow_partial {
                return Err(Failure::Incomplete {
                    error: PfsError::new(
                        ErrorCode::IncompleteBackup,
                        format!(
                            "recovery inspection found {} issue(s)",
                            plan.report.total_issues()
                        ),
                        "Review RecoveryReport issues or pass --allow-partial to accept partial recovery.",
                    ),
                    report: plan.report,
                });
            }
            Ok(Outcome::Report {
                report: plan.report,
                allow_partial,
                extra: None,
            })
        }

        Commands::Verify {
            ref root_id,
            allow_partial,
        } => {
            let target = RestoreTarget {
                vault_id: cli.vault_id.clone(),
                scope,
                allow_partial,
                export_dir: None,
                expected_plain_digests: None,
            };
            let plan = sdk.restore_inspect(root_id, &target)?;
            match sdk.restore_verify(&plan.plan_id) {
                Ok(report) => Ok(Outcome::Report {
                    report,
                    allow_partial,
                    extra: None,
                }),
                Err(verr) => match verr.report {
                    Some(report) => Err(Failure::Incomplete {
                        error: verr.error,
                        report,
                    }),
                    None => Err(Failure::Fatal(verr.error)),
                },
            }
        }

        Commands::Export {
            ref root_id,
            ref out_dir,
            allow_partial,
        } => {
            let target = RestoreTarget {
                vault_id: cli.vault_id.clone(),
                scope,
                allow_partial,
                export_dir: Some(out_dir.clone()),
                expected_plain_digests: None,
            };
            let plan = sdk.restore_inspect(root_id, &target)?;
            match sdk.restore_export(&plan.plan_id, out_dir, allow_partial) {
                Ok(exported) => {
                    let extra = serde_json::to_value(&exported).ok();
                    Ok(Outcome::Report {
                        report: exported.report,
                        allow_partial,
                        extra,
                    })
                }
                Err(verr) => match verr.report {
                    Some(report) => Err(Failure::Incomplete {
                        error: verr.error,
                        report,
                    }),
                    None => Err(Failure::Fatal(verr.error)),
                },
            }
        }
    }
}
