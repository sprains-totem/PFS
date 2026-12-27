use anyhow::{Result, ensure};
use clap::{Parser, Subcommand};
use pfs_storage::*;
use serde_json::{Value, json};
use std::{fs, path::PathBuf};

#[derive(Parser)]
#[command(
    version,
    about = "PFS 存储能力与不透明对象测试。凭据只从本机环境变量 PFS_STORAGE_AUTH 读取。"
)]
struct Args {
    #[arg(long)]
    binding: PathBuf,
    #[command(subcommand)]
    action: Action,
}
#[derive(Subcommand)]
enum Action {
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
    },
}
fn run() -> Result<Value> {
    let args = Args::parse();
    let binding: Binding = serde_json::from_slice(&fs::read(args.binding)?)?;
    let credentials = std::env::var("PFS_STORAGE_AUTH").ok();
    let store = binding.session(credentials.as_deref())?;
    match args.action {
        Action::Probe { allow_test_writes } => {
            ensure!(allow_test_writes, "ACTIVE_CONSENT_REQUIRED");
            store.probe()
        }
        Action::List { prefix, limit } => Ok(json!(store.list(&prefix, limit)?)),
        Action::Stat { key } => Ok(json!(store.stat(&key)?)),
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
        Action::Fetch { vault, key, point } => store.fetch_point(&vault, &key, &point),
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
            eprintln!("{}", json!({"error":e.to_string()}));
            std::process::exit(1)
        }
    }
}
