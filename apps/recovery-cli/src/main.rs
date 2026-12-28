use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use pfs_core::protocol;
use pfs_core::vault::{ReplicaPlan, Vault, offline};
use serde_json::{Value, json};
use std::{io::Write, path::PathBuf};

#[derive(Parser)]
#[command(version, about = "PFS · 独立恢复工具。密钥文件应单独保存。")]
struct Args {
    #[arg(long)]
    vault: Option<PathBuf>,
    #[arg(long)]
    key: Option<PathBuf>,
    /// 核对独立保存的可信副本计划，防止两个库内标志均被移除或替换
    #[arg(long)]
    replica_plan: Option<PathBuf>,
    #[command(subcommand)]
    action: Action,
}
#[derive(Subcommand)]
enum Action {
    /// Report compiled capabilities without opening a vault.
    Describe,
    List,
    Inspect {
        point: String,
    },
    Verify {
        point: String,
    },
    /// 导出到现有空目录。默认保留硬链接拓扑
    Export {
        point: String,
        output: PathBuf,
        #[arg(long)]
        expand_links: bool,
    },
    /// 输出范围内的已认证原始字节。每次最多 16 MiB
    Read {
        point: String,
        asset: String,
        offset: u64,
        length: usize,
    },
    /// 打包指定恢复点的密文，单独记录输出中的 trust_code
    OfflineBundle {
        point: String,
        output: PathBuf,
        #[arg(long = "asset")]
        assets: Vec<String>,
        #[arg(long, conflicts_with = "assets")]
        metadata_only: bool,
        #[arg(long, default_value_t = offline::MAX_BUNDLE_BYTES)]
        max_bytes: u64,
    },
    /// 按独立校验码核对所有包内密文，无需密钥
    CheckOfflineBundle {
        bundle: PathBuf,
        trust_code: String,
    },
}
fn run() -> Result<Option<Value>> {
    let args = Args::parse();
    if matches!(args.action, Action::Describe) {
        return Ok(Some(protocol::describe(
            "pfs-restore",
            env!("CARGO_PKG_VERSION"),
            protocol::Formats::Vault,
            &[
                "inspect",
                "verify",
                "export",
                "read_range",
                "replica_pin",
                "offline_bundle",
            ],
        )));
    }
    if let Action::CheckOfflineBundle { bundle, trust_code } = &args.action {
        offline::verify_bundle(bundle, trust_code, || Ok(()))?;
        return Ok(Some(
            json!({"verified": true, "offline_format": offline::OFFLINE_FORMAT}),
        ));
    }
    let vault = args.vault.context("VAULT_REQUIRED")?;
    let key = args.key.context("KEY_REQUIRED")?;
    let plan = args
        .replica_plan
        .as_deref()
        .map(ReplicaPlan::read)
        .transpose()?;
    let v = Vault::open_pinned(&vault, &key, plan.as_ref())?;
    Ok(Some(match args.action {
        Action::List => json!(v.list()?),
        Action::Describe | Action::CheckOfflineBundle { .. } => unreachable!(),
        Action::Inspect { point } => json!(v.inspect(&point)?),
        Action::Verify { point } => v.verify(&point)?,
        Action::Export {
            point,
            output,
            expand_links,
        } => v.restore(&point, &output, expand_links)?,
        Action::OfflineBundle {
            point,
            output,
            assets,
            metadata_only,
            max_bytes,
        } => v.export_offline(&point, &output, &assets, metadata_only, max_bytes)?,
        Action::Read {
            point,
            asset,
            offset,
            length,
        } => {
            let p = v.inspect(&point)?;
            let e = p
                .entries
                .iter()
                .find(|e| e.asset == asset)
                .ok_or_else(|| anyhow::anyhow!("UNKNOWN_ASSET"))?;
            let bytes = v.read_at(&p.objects[&e.blob_id], offset, length)?;
            std::io::stdout().lock().write_all(&bytes)?;
            return Ok(None);
        }
    }))
}
fn main() {
    match run() {
        Ok(Some(v)) => {
            println!("{v}");
            if v.get("verified").is_some_and(|ok| ok == false) {
                std::process::exit(2);
            }
        }
        Ok(None) => {}
        Err(e) => {
            eprintln!("{}", protocol::error_report(&e));
            std::process::exit(1)
        }
    }
}
