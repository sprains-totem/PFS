use anyhow::{Context, Result, ensure};
use clap::{Parser, Subcommand};
use pfs_core::protocol;
use pfs_storage::*;
use serde_json::{Value, json};
use std::{
    fs,
    io::{Read, Write},
    path::{Path, PathBuf},
};

#[derive(Parser)]
#[command(
    version,
    about = "PFS 存储能力与不透明对象测试。凭据只从本机环境变量 PFS_STORAGE_AUTH 读取。"
)]
struct Args {
    #[arg(long)]
    binding: Option<PathBuf>,
    #[command(subcommand)]
    action: Action,
}
#[derive(Subcommand)]
enum Action {
    /// List compiled plugins and limits without connecting to a target.
    Describe,
    Probe {
        #[arg(long)]
        allow_test_writes: bool,
    },
    List {
        prefix: String,
        #[arg(long, default_value_t = 100)]
        limit: usize,
    },
    Stat {
        key: String,
    },
    /// Transfer an existing encrypted preview bundle without interpreting it.
    SyncPackagePut {
        input: PathBuf,
        /// Directory for persistent, target-bound transfer state.
        #[arg(long)]
        state: PathBuf,
        #[arg(long)]
        allow_test_writes: bool,
    },
    /// Verify the exact ciphertext digest and install a new local package.
    SyncPackageGet {
        package: String,
        output: PathBuf,
    },
    /// Upload one immutable, already-captured point and authenticate the target readback.
    Publish {
        vault: PathBuf,
        key: PathBuf,
        point: String,
        #[arg(long)]
        allow_test_writes: bool,
        #[arg(long)]
        initialize: bool,
    },
    /// Download a known point into an empty or matching encrypted vault.
    Fetch {
        vault: PathBuf,
        key: PathBuf,
        point: String,
        /// Trusted offline plan. Required to detect both on-store markers being removed.
        #[arg(long)]
        replica_plan: Option<PathBuf>,
        /// Portable trusted pin exported from a managed vault role.
        #[arg(long, conflicts_with = "replica_plan")]
        recovery_pin: Option<PathBuf>,
    },
    /// Write an authenticated byte range of a known asset to standard output.
    Read {
        key: PathBuf,
        point: String,
        asset: String,
        offset: u64,
        length: usize,
        #[arg(long)]
        replica_plan: Option<PathBuf>,
        #[arg(long, conflicts_with = "replica_plan")]
        recovery_pin: Option<PathBuf>,
        /// Opt in to downloading one entire ciphertext object up to this many bytes.
        #[arg(long)]
        max_whole_bytes: Option<u64>,
    },
    /// Export a key-free HTTPS read pin for Android, with a separate trust code.
    OnlinePin {
        key: PathBuf,
        point: String,
        output: PathBuf,
        #[arg(long)]
        replica_plan: Option<PathBuf>,
        #[arg(long, conflicts_with = "replica_plan")]
        recovery_pin: Option<PathBuf>,
    },
    /// Pin the complete, explicitly trusted point set for an independent replica.
    ReplicaPlan {
        #[arg(long)]
        destination: PathBuf,
        #[arg(long)]
        key: PathBuf,
        #[arg(long)]
        points_file: PathBuf,
        #[arg(long)]
        plan: PathBuf,
    },
    /// Copy an immutable snapshot, retaining the source and all evidence.
    ReplicaCopy {
        #[arg(long)]
        destination: PathBuf,
        #[arg(long)]
        key: PathBuf,
        #[arg(long)]
        plan: PathBuf,
        #[arg(long)]
        state: PathBuf,
        #[arg(long)]
        allow_test_writes: bool,
    },
    /// Authenticate the completed replica without access to its source.
    ReplicaVerify {
        #[arg(long)]
        key: PathBuf,
        #[arg(long)]
        plan: PathBuf,
    },
    /// Assign a previously published vault to a single local installation.
    RoleAdopt {
        #[arg(long)]
        role_home: PathBuf,
        #[arg(long)]
        key: PathBuf,
        #[arg(long)]
        points_file: PathBuf,
        #[arg(long)]
        allow_test_writes: bool,
    },
    /// Show the local role, trusted history and pending phase. No network access.
    RoleStatus {
        #[arg(long)]
        role_home: PathBuf,
    },
    /// Export a portable trusted read pin. Does not grant publication.
    RolePin {
        #[arg(long)]
        role_home: PathBuf,
        point: String,
        output: PathBuf,
    },
    /// Publish or resume the exact pending point on the managed active instance.
    RolePublish {
        #[arg(long)]
        role_home: PathBuf,
        vault: PathBuf,
        key: PathBuf,
        point: String,
        #[arg(long)]
        allow_test_writes: bool,
    },
    /// Pause managed publication and copy the complete trusted point set.
    RoleCopy {
        #[arg(long)]
        role_home: PathBuf,
        #[arg(long)]
        destination: PathBuf,
        #[arg(long)]
        key: PathBuf,
        #[arg(long)]
        allow_test_writes: bool,
    },
    /// Abandon a copy before cutover. Retains all data and evidence.
    RoleCancel {
        #[arg(long)]
        role_home: PathBuf,
        #[arg(long)]
        key: PathBuf,
    },
    /// Verify the target, independently export a trial point, then switch roles.
    RoleCutover {
        #[arg(long)]
        role_home: PathBuf,
        #[arg(long)]
        destination: PathBuf,
        #[arg(long)]
        key: PathBuf,
        #[arg(long)]
        trial_point: String,
        #[arg(long)]
        trial_encrypted: PathBuf,
        #[arg(long)]
        trial_output: PathBuf,
        #[arg(long)]
        allow_test_writes: bool,
    },
}
fn session(binding: &Path, env: &str) -> Result<Session> {
    let binding: Binding = serde_json::from_slice(&fs::read(binding)?)?;
    binding.session(std::env::var(env).ok().as_deref())
}
fn trusted_points(path: &Path) -> Result<Vec<String>> {
    let path = path.canonicalize()?;
    let stamp = pfs_core::Stamp::at(&path)?;
    ensure!(stamp.size <= 4 * 1024 * 1024, "INVALID_REPLICA_POINT_SET");
    let mut file = stamp.open(&path)?;
    let points = serde_json::from_reader((&mut file).take(stamp.size + 1))?;
    stamp.check(&path, &file)?;
    Ok(points)
}

fn run() -> Result<Option<Value>> {
    let args = Args::parse();
    if matches!(args.action, Action::Describe) {
        let mut report = protocol::describe(
            "pfs-storage",
            env!("CARGO_PKG_VERSION"),
            protocol::Formats::Vault,
            &[
                "probe",
                "publish_point",
                "fetch_point",
                "replica",
                "sync_package_preview",
                "s3_multipart",
                "local_recovery_role",
                "read_range",
                "online_pin",
            ],
        );
        report["plugin_api"] = json!(API);
        report["plugins"] = json!(["local", "s3", "webdav"]);
        report["multipart"] = json!({
            "plugins": ["s3"],
            "requires_instance_probe": true,
            "min_ciphertext_bytes": S3_MULTIPART_MIN_BYTES,
        });
        if !pfs_core::platform::DURABLE_STORAGE_WRITES {
            report["features"] = json!([
                "stat",
                "list",
                "fetch_point",
                "read_range",
                "online_pin",
                "replica_verify"
            ]);
            report["multipart"] = json!(null);
        }
        return Ok(Some(report));
    }
    if !pfs_core::platform::DURABLE_STORAGE_WRITES {
        ensure!(
            matches!(
                args.action,
                Action::List { .. }
                    | Action::Stat { .. }
                    | Action::Read { .. }
                    | Action::OnlinePin { .. }
                    | Action::Fetch { .. }
                    | Action::ReplicaVerify { .. }
            ),
            "UNSUPPORTED_STORAGE_WRITE"
        );
    }
    if let Action::RoleStatus { role_home } = &args.action {
        return role_status(role_home).map(Some);
    }
    let store = session(
        &args.binding.context("BINDING_REQUIRED")?,
        "PFS_STORAGE_AUTH",
    )?;
    let report = match args.action {
        Action::Describe | Action::RoleStatus { .. } => unreachable!(),
        Action::Probe { allow_test_writes } => {
            ensure!(allow_test_writes, "ACTIVE_CONSENT_REQUIRED");
            store.probe()
        }
        Action::List { prefix, limit } => Ok(json!(store.list(&prefix, limit)?)),
        Action::Stat { key } => Ok(json!(store.stat(&key)?)),
        Action::SyncPackagePut {
            input,
            state,
            allow_test_writes,
        } => {
            ensure!(allow_test_writes, "ACTIVE_CONSENT_REQUIRED");
            store.upload_sync_package(&input, &state)
        }
        Action::SyncPackageGet { package, output } => {
            store.download_sync_package(&package, &output)
        }
        Action::Publish {
            vault,
            key,
            point,
            allow_test_writes,
            initialize,
        } => {
            ensure!(allow_test_writes, "ACTIVE_CONSENT_REQUIRED");
            store.publish_point(&vault, &key, &point, initialize)
        }
        Action::Fetch {
            vault,
            key,
            point,
            replica_plan,
            recovery_pin,
        } => {
            let plan = replica_plan.as_deref().map(ReplicaPlan::read).transpose()?;
            let pin = recovery_pin.as_deref().map(RecoveryPin::read).transpose()?;
            if let Some(pin) = &pin {
                store.fetch_pinned(&vault, &key, &point, pin)
            } else {
                store.fetch_point(&vault, &key, &point, plan.as_ref())
            }
        }
        Action::Read {
            key,
            point,
            asset,
            offset,
            length,
            replica_plan,
            recovery_pin,
            max_whole_bytes,
        } => {
            ensure!(
                length <= pfs_core::vault::MAX_READ_BYTES,
                "REQUEST_TOO_LARGE"
            );
            let plan = replica_plan.as_deref().map(ReplicaPlan::read).transpose()?;
            let pin = recovery_pin.as_deref().map(RecoveryPin::read).transpose()?;
            let reader = store.open_reader(&key, &point, plan.as_ref(), pin.as_ref())?;
            let bytes = reader.read(&asset, offset, length, max_whole_bytes)?;
            std::io::stdout().lock().write_all(&bytes)?;
            return Ok(None);
        }
        Action::OnlinePin {
            key,
            point,
            output,
            replica_plan,
            recovery_pin,
        } => {
            let plan = replica_plan.as_deref().map(ReplicaPlan::read).transpose()?;
            let pin = recovery_pin.as_deref().map(RecoveryPin::read).transpose()?;
            store.export_online_pin(&key, &point, plan.as_ref(), pin.as_ref(), &output)
        }
        Action::ReplicaPlan {
            destination,
            key,
            points_file,
            plan,
        } => {
            let to = session(&destination, "PFS_STORAGE_DEST_AUTH")?;
            store.plan_replica(&to, &key, &trusted_points(&points_file)?, &plan)
        }
        Action::ReplicaCopy {
            destination,
            key,
            plan,
            state,
            allow_test_writes,
        } => {
            ensure!(allow_test_writes, "ACTIVE_CONSENT_REQUIRED");
            let to = session(&destination, "PFS_STORAGE_DEST_AUTH")?;
            store.copy_replica(&to, &key, &ReplicaPlan::read(&plan)?, &state)
        }
        Action::ReplicaVerify { key, plan } => {
            store.verify_replica(&key, &ReplicaPlan::read(&plan)?)
        }
        Action::RoleAdopt {
            role_home,
            key,
            points_file,
            allow_test_writes,
        } => {
            ensure!(allow_test_writes, "ACTIVE_CONSENT_REQUIRED");
            store.adopt_role(&role_home, &key, &trusted_points(&points_file)?)
        }
        Action::RolePin {
            role_home,
            point,
            output,
        } => store.role_pin(&role_home, &point, &output),
        Action::RolePublish {
            role_home,
            vault,
            key,
            point,
            allow_test_writes,
        } => {
            ensure!(allow_test_writes, "ACTIVE_CONSENT_REQUIRED");
            store.publish_role_point(&role_home, &vault, &key, &point)
        }
        Action::RoleCopy {
            role_home,
            destination,
            key,
            allow_test_writes,
        } => {
            ensure!(allow_test_writes, "ACTIVE_CONSENT_REQUIRED");
            let to = session(&destination, "PFS_STORAGE_DEST_AUTH")?;
            store.copy_role(&to, &role_home, &key)
        }
        Action::RoleCancel { role_home, key } => store.cancel_role_copy(&role_home, &key),
        Action::RoleCutover {
            role_home,
            destination,
            key,
            trial_point,
            trial_encrypted,
            trial_output,
            allow_test_writes,
        } => {
            ensure!(allow_test_writes, "ACTIVE_CONSENT_REQUIRED");
            let to = session(&destination, "PFS_STORAGE_DEST_AUTH")?;
            store.cutover_role(
                &to,
                &role_home,
                &key,
                &Trial {
                    point: trial_point,
                    encrypted: trial_encrypted,
                    output: trial_output,
                },
            )
        }
    }?;
    Ok(Some(report))
}
fn main() {
    match run() {
        Ok(Some(v)) => {
            println!("{v}");
            if v.get("verified") == Some(&Value::Bool(false))
                || v.get("can_publish") == Some(&Value::Bool(false))
                    && v.get("readback") == Some(&Value::Bool(false))
            {
                std::process::exit(2)
            }
        }
        Ok(None) => {}
        Err(e) => {
            eprintln!("{}", protocol::error_report(&e));
            std::process::exit(1)
        }
    }
}
