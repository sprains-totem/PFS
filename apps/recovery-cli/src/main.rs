use anyhow::Result;
use clap::{Parser, Subcommand};
use pfs_core::vault::Vault;
use serde_json::{Value, json};
use std::{io::Write, path::PathBuf};

#[derive(Parser)]
#[command(version, about = "PFS · 独立恢复工具。密钥文件应单独保存。")]
struct Args {
    #[arg(long)]
    vault: PathBuf,
    #[arg(long)]
    key: PathBuf,
    #[command(subcommand)]
    action: Action,
}
#[derive(Subcommand)]
enum Action {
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
}
fn run() -> Result<Option<Value>> {
    let args = Args::parse();
    let v = Vault::open(&args.vault, &args.key)?;
    Ok(Some(match args.action {
        Action::List => json!(v.list()?),
        Action::Inspect { point } => json!(v.inspect(&point)?),
        Action::Verify { point } => v.verify(&point)?,
        Action::Export {
            point,
            output,
            expand_links,
        } => v.restore(&point, &output, expand_links)?,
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
            eprintln!("{}", json!({"error":e.to_string()}));
            std::process::exit(1)
        }
    }
}
