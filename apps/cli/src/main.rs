use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};
use pfs_core::{Catalog, Filter};
use serde_json::{Value, json};
use std::{io::Read, path::PathBuf};

#[derive(Parser)]
#[command(version, about = "PFS · 个人数据空间 | 输出 UTF-8 JSON")]
struct Args {
    /// 目录册位置，必须在源目录之外
    #[arg(long, global = true)]
    home: Option<PathBuf>,
    #[command(subcommand)]
    command: Command,
}
#[derive(Subcommand)]
enum Command {
    Describe,
    /// 在空目录初始化独立的加密恢复库。密钥文件必须在来源与恢复库之外
    VaultInit {
        vault: PathBuf,
        key: PathBuf,
    },
    /// 保存指定来源上一次扫描的文件并从目标完整回读校验
    Capture {
        root: String,
        vault: PathBuf,
        key: PathBuf,
    },
    /// 添加只读来源并扫描。备份位置永远优先保护
    Add {
        path: PathBuf,
        #[arg(long)]
        backup: bool,
    },
    /// 停止索引，不移动文件
    Disable {
        root: String,
    },
    Scan,
    Enrich,
    Sources,
    Jobs,
    Collections,
    Reconcile,
    Query {
        #[arg(default_value = "{}")]
        filter: String,
        #[arg(long)]
        cursor: Option<String>,
        #[arg(long, default_value_t = 100)]
        limit: usize,
    },
    Facets {
        #[arg(default_value = "{}")]
        filter: String,
    },
    Details {
        asset: String,
        #[arg(long)]
        root: Option<String>,
    },
    Original {
        asset: String,
    },
    Duplicates {
        #[arg(long)]
        root: Option<String>,
    },
    Preview {
        intent: String,
    },
    Commit {
        plan: String,
    },
    /// 桌面端以标准输入传入一条 JSON 请求，避免将搜索词放入进程参数
    Request,
}
fn run() -> Result<Value> {
    let args = Args::parse();
    let home = match args.home {
        Some(p) => p,
        None => PathBuf::from(std::env::var_os("HOME").context("HOME_REQUIRED")?)
            .join("Library/Application Support/PFS"),
    };
    if matches!(args.command, Command::Describe) {
        return Ok(
            json!({"sdk_api":1,"schema":1,"catalog":1,"features":["local","facets","sha256","collections","archive","vault"],"delete":false}),
        );
    }
    let c = Catalog::open(&home)?;
    let scan = || c.scan(|_| Ok(()));
    Ok(match args.command {
        Command::VaultInit { vault, key } => {
            c.guard_output(&vault.canonicalize()?)?;
            c.guard_key(&key)?;
            pfs_core::vault::Vault::init(&vault, &key)?;
            json!({"ok":true,"format":1})
        }
        Command::Capture { root, vault, key } => {
            c.guard_key(&key)?;
            c.capture(&root, &pfs_core::vault::Vault::open(&vault, &key)?)?
        }
        Command::Add { path, backup } => {
            let root = c.attach(&path, backup)?;
            json!({"root":root,"scan":scan()?})
        }
        Command::Disable { root } => {
            c.disable(&root)?;
            json!({"ok":true})
        }
        Command::Scan => json!(scan()?),
        Command::Enrich => json!({"processed":c.enrich()?}),
        Command::Sources => json!(c.sources()?),
        Command::Jobs => json!(c.jobs()?),
        Command::Collections => json!(c.collections()?),
        Command::Reconcile => json!(c.reconcile()?),
        Command::Query {
            filter,
            cursor,
            limit,
        } => json!(c.query(&serde_json::from_str(&filter)?, cursor.as_deref(), limit)?),
        Command::Facets { filter } => c.facets(&serde_json::from_str(&filter)?)?,
        Command::Details { asset, root } => c.details(&asset, root.as_deref())?,
        Command::Original { asset } => json!({"path":c.original(&asset)?}),
        Command::Duplicates { root } => json!(c.duplicates(root.as_deref())?),
        Command::Preview { intent } => c.preview(&serde_json::from_str(&intent)?)?,
        Command::Commit { plan } => c.commit(&plan)?,
        Command::Request => {
            let r: Value = serde_json::from_reader(std::io::stdin().lock().take(1_048_576))?;
            let filter: Filter =
                serde_json::from_value(r.get("filter").cloned().unwrap_or(json!({})))?;
            let asset = r["asset"].as_str().unwrap_or_default();
            match r["action"].as_str().unwrap_or_default() {
                "list" => {
                    json!({"page":c.query(&filter,r["cursor"].as_str(),100)?,"summary":c.facets(&filter)?,"roots":c.sources()?,"sets":c.collections()?})
                }
                "details" => c.details(asset, filter.root.as_deref())?,
                "original" => json!({"path":c.original_in(asset,filter.root.as_deref())?}),
                "preview" => c.preview(&r["intent"])?,
                "commit" => c.commit(r["plan"].as_str().context("UNKNOWN_PLAN")?)?,
                "duplicates" => json!(c.duplicates(filter.root.as_deref())?),
                _ => bail!("INVALID_COMMAND"),
            }
        }
        Command::Describe => unreachable!(),
    })
}
fn main() {
    match run() {
        Ok(v) => println!("{v}"),
        Err(e) => {
            eprintln!("{}", json!({"error":e.to_string()}));
            std::process::exit(1)
        }
    }
}
