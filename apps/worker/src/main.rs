mod publisher;

use anyhow::{Context, Result, ensure};
use clap::{Args as ClapArgs, Parser, Subcommand};
use pfs_core::{Catalog, protocol};
use pfs_storage::{Binding, ReplicaPlan, Session};
use serde_json::{Value, json};
use std::{
    io::Read,
    path::{Path, PathBuf},
};

#[derive(Parser)]
#[command(
    version,
    about = "PFS 单轮工作进程。运行本机任务，或复制与核验明确授权的加密副本。"
)]
struct Args {
    #[arg(long)]
    home: Option<PathBuf>,
    #[arg(long)]
    enrich: bool,
    #[command(subcommand)]
    command: Option<Command>,
}
#[derive(Subcommand)]
enum Command {
    /// Report compiled capabilities without opening a catalog.
    Describe,
    /// Run or inspect an explicitly bound manual publisher preview.
    PublishPreview(publisher::Args),
    /// Create or resume the exact authorized snapshot replica.
    ReplicaCopy {
        #[arg(long)]
        source: PathBuf,
        #[arg(long)]
        destination: PathBuf,
        #[arg(long)]
        state: PathBuf,
        #[arg(long)]
        allow_test_writes: bool,
        #[command(flatten)]
        input: ReplicaInput,
    },
    /// Verify an existing replica independently of its source.
    ReplicaVerify {
        #[arg(long)]
        destination: PathBuf,
        #[command(flatten)]
        input: ReplicaInput,
    },
}

#[derive(ClapArgs)]
struct ReplicaInput {
    /// The trusted, local plan created by pfs-storage.
    #[arg(long)]
    plan: PathBuf,
    /// SHA-256 from the trusted plan's creation report.
    #[arg(long)]
    plan_sha256: String,
    /// Path to the independently stored recovery key.
    #[arg(long)]
    key: PathBuf,
}

impl ReplicaInput {
    fn load_plan(&self) -> Result<ReplicaPlan> {
        ensure!(
            self.plan_sha256.len() == 64
                && self
                    .plan_sha256
                    .bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)),
            "INVALID_WORKER_PLAN_PIN"
        );
        let plan = ReplicaPlan::read(&self.plan)?;
        ensure!(
            pfs_core::digest(plan.bytes()?) == self.plan_sha256,
            "WORKER_PLAN_CHANGED"
        );
        Ok(plan)
    }
}

fn connect(path: &Path, variable: &str) -> Result<Session> {
    const BINDING_LIMIT: u64 = 8192;
    let stamp = pfs_core::Stamp::at(path)?;
    let path = path.canonicalize()?;
    ensure!(stamp.size <= BINDING_LIMIT, "INVALID_WORKER_BINDING");
    let mut file = stamp.open(&path)?;
    let mut bytes = Vec::with_capacity(stamp.size as usize);
    (&mut file)
        .take(BINDING_LIMIT + 1)
        .read_to_end(&mut bytes)?;
    stamp.check(&path, &file)?;
    ensure!(stamp.size == bytes.len() as u64, "INVALID_WORKER_BINDING");
    let binding: Binding = serde_json::from_slice(&bytes).context("INVALID_WORKER_BINDING")?;
    let credentials = match binding.plugin.as_str() {
        "local" => None,
        "s3" | "webdav" => Some(
            std::env::var(variable)
                .ok()
                .filter(|v| !v.is_empty())
                .context("WORKER_CREDENTIAL_REQUIRED")?,
        ),
        _ => None,
    };
    binding.session(credentials.as_deref())
}

fn run(args: Args) -> Result<Value> {
    match args.command {
        Some(Command::Describe) => {
            let mut report = protocol::describe(
                "pfs-worker",
                env!("CARGO_PKG_VERSION"),
                protocol::Formats::Catalog,
                &[
                    "scan",
                    "enrich",
                    "archive_queue",
                    "reconcile",
                    "snapshot_replica_copy",
                    "snapshot_replica_verify",
                    "manual_sync_publisher_preview",
                ],
            );
            report["replica"] = json!({
                "plugin_api": pfs_storage::API,
                "plugins": ["local", "s3", "webdav"],
                "plan_pin_required": true,
                "scheduled_by_host": true,
            });
            report["publisher_preview"] = json!({
                "supported": cfg!(unix) && pfs_core::platform::DURABLE_STORAGE_WRITES,
                "manual_handoff": true,
                "authoritative_publish": false,
                "automatic_takeover": false,
            });
            if !pfs_core::platform::DURABLE_STORAGE_WRITES {
                report["features"] = json!(["scan", "enrich", "snapshot_replica_verify"]);
            }
            Ok(report)
        }
        Some(Command::PublishPreview(input)) => {
            ensure!(args.home.is_none() && !args.enrich, "INVALID_WORKER_MODE");
            publisher::run(input)
        }
        Some(Command::ReplicaCopy {
            source,
            destination,
            state,
            allow_test_writes,
            input,
        }) => {
            ensure!(args.home.is_none() && !args.enrich, "INVALID_WORKER_MODE");
            ensure!(
                pfs_core::platform::DURABLE_STORAGE_WRITES,
                "UNSUPPORTED_STORAGE_WRITE"
            );
            ensure!(allow_test_writes, "ACTIVE_CONSENT_REQUIRED");
            let plan = input.load_plan()?;
            let from = connect(&source, "PFS_STORAGE_AUTH")?;
            let to = connect(&destination, "PFS_STORAGE_DEST_AUTH")?;
            from.copy_replica(&to, &input.key, &plan, &state)
        }
        Some(Command::ReplicaVerify { destination, input }) => {
            ensure!(args.home.is_none() && !args.enrich, "INVALID_WORKER_MODE");
            let plan = input.load_plan()?;
            let to = connect(&destination, "PFS_STORAGE_DEST_AUTH")?;
            to.verify_replica(&input.key, &plan)
        }
        None => {
            let home = args.home.context("HOME_REQUIRED")?;
            scan(&home, args.enrich)
        }
    }
}

fn scan(home: &Path, enrich: bool) -> Result<Value> {
    let c = Catalog::open(home)?;
    let scan = c.scan(|_| Ok(()))?;
    let enriched = if enrich { c.enrich()? } else { 0 };
    Ok(
        json!({"scan":scan,"enriched":enriched,"archive_queue":c.run_archive()?,"archive":c.reconcile()?}),
    )
}
fn main() {
    match run(Args::parse()) {
        Ok(result) => {
            println!("{result}");
            if result.get("verified") == Some(&Value::Bool(false)) {
                std::process::exit(2);
            }
        }
        Err(e) => {
            eprintln!("{}", protocol::error_report(&e));
            std::process::exit(1)
        }
    }
}
