use anyhow::{Context, Result, ensure};
use clap::{Parser, Subcommand};
use pfs_core::protocol;
use pfs_storage::*;
use serde_json::{Value, json};
use std::{
    fs,
    io::Read,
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
}
fn session(binding: &Path, env: &str) -> Result<Session> {
    let binding: Binding = serde_json::from_slice(&fs::read(binding)?)?;
    binding.session(std::env::var(env).ok().as_deref())
}
fn run() -> Result<Value> {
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
            ],
        );
        report["plugin_api"] = json!(API);
        report["plugins"] = json!(["local", "s3", "webdav"]);
        report["multipart"] = json!({
            "plugins": ["s3"],
            "requires_instance_probe": true,
            "min_ciphertext_bytes": S3_MULTIPART_MIN_BYTES,
        });
        return Ok(report);
    }
    let store = session(
        &args.binding.context("BINDING_REQUIRED")?,
        "PFS_STORAGE_AUTH",
    )?;
    match args.action {
        Action::Describe => unreachable!(),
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
        } => {
            let plan = replica_plan.as_deref().map(ReplicaPlan::read).transpose()?;
            store.fetch_point(&vault, &key, &point, plan.as_ref())
        }
        Action::ReplicaPlan {
            destination,
            key,
            points_file,
            plan,
        } => {
            let to = session(&destination, "PFS_STORAGE_DEST_AUTH")?;
            let points_file = points_file.canonicalize()?;
            let stamp = pfs_core::Stamp::at(&points_file)?;
            ensure!(stamp.size <= 4 * 1024 * 1024, "INVALID_REPLICA_POINT_SET");
            let mut file = stamp.open(&points_file)?;
            let points: Vec<String> = serde_json::from_reader((&mut file).take(stamp.size + 1))?;
            stamp.check(&points_file, &file)?;
            store.plan_replica(&to, &key, &points, &plan)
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
    }
}
fn main() {
    match run() {
        Ok(v) => {
            println!("{v}");
            if v.get("verified") == Some(&Value::Bool(false))
                || v.get("can_publish") == Some(&Value::Bool(false))
                    && v.get("readback") == Some(&Value::Bool(false))
            {
                std::process::exit(2)
            }
        }
        Err(e) => {
            eprintln!("{}", protocol::error_report(&e));
            std::process::exit(1)
        }
    }
}
