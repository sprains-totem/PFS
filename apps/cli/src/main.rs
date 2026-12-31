use anyhow::{Context, Result, bail, ensure};
use clap::{Parser, Subcommand};
use pfs_core::{Catalog, Filter, protocol};
use serde_json::{Value, json};
use std::{io::Read, path::PathBuf};
mod sync_preview;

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
    /// 在独立目录中运行跨端目录日志预览，不写入原位目录册
    SyncPreview(sync_preview::Args),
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
    /// 从标准输入读取导入请求。指定来源时复制文件，省略来源时只查询状态
    Import {
        vault: PathBuf,
        key: PathBuf,
        #[arg(long)]
        source: Option<PathBuf>,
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
    /// 查看自动归档规则，以及登记和完成的连续进度
    ArchiveStatus,
    /// 按顺序运行已启用的本地归档队列
    ArchiveRun,
    /// 暂停一条规则，保留其基线、队列及现有入口
    ArchivePause {
        rule: String,
    },
    /// 重新扫描并恢复规则，暂停期间观察到的分类不补建
    ArchiveResume {
        rule: String,
    },
    /// 保留基线并跳过已核对的首个未完成任务
    ArchiveSkip {
        rule: String,
        sequence: i64,
        task: i64,
    },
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
fn read_json_request<T: serde::de::DeserializeOwned>() -> Result<T> {
    const MAX_BYTES: usize = 1_048_576;
    let mut raw = Vec::new();
    std::io::stdin()
        .lock()
        .take((MAX_BYTES + 1) as u64)
        .read_to_end(&mut raw)?;
    ensure!(raw.len() <= MAX_BYTES, "REQUEST_TOO_LARGE");
    Ok(serde_json::from_slice(&raw)?)
}

fn request() -> Result<Value> {
    let r: Value = read_json_request()?;
    for (field, version) in [
        ("sdk_api", protocol::SDK_API),
        ("command_schema", protocol::COMMAND_SCHEMA),
    ] {
        // The initial desktop build omitted these fields and spoke v1.
        ensure!(
            r.get(field)
                .is_none_or(|v| v.as_u64() == Some(version.into())),
            if field == "sdk_api" {
                "UNSUPPORTED_SDK_API"
            } else {
                "UNSUPPORTED_COMMAND_SCHEMA"
            }
        );
    }
    ensure!(
        matches!(
            r["action"].as_str(),
            Some(
                "list"
                    | "details"
                    | "original"
                    | "preview"
                    | "commit"
                    | "archive-run"
                    | "archive-pause"
                    | "archive-resume"
                    | "archive-skip"
                    | "duplicates"
            )
        ),
        "INVALID_COMMAND"
    );
    Ok(r)
}

fn run() -> Result<Value> {
    let args = Args::parse();
    if matches!(args.command, Command::Describe) {
        let mut description = protocol::describe(
            "pfs",
            env!("CARGO_PKG_VERSION"),
            protocol::Formats::CatalogAndVault,
            &[
                "local",
                "facets",
                "sha256",
                "collections",
                "archive",
                "archive_queue",
                "vault",
                "vault_import",
                "request",
                "sync_preview",
            ],
        );
        if pfs_core::platform::SYNC_JOURNAL {
            description["sync_log_preview"] = json!(pfs_core::sync::LOG_FORMAT);
        } else {
            description["features"] = json!([
                "local",
                "facets",
                "sha256",
                "collections",
                "vault",
                "vault_import",
                "request"
            ]);
        }
        return Ok(description);
    }
    if let Command::SyncPreview(sync) = args.command {
        ensure!(pfs_core::platform::SYNC_JOURNAL, "UNSUPPORTED_SYNC_JOURNAL");
        return sync_preview::run(sync);
    }
    let request = if matches!(args.command, Command::Request) {
        let r = request()?;
        let filter: Filter = serde_json::from_value(r.get("filter").cloned().unwrap_or(json!({})))?;
        Some((r, filter))
    } else {
        None
    };
    let home = match args.home {
        Some(p) => p,
        None => pfs_core::platform::default_catalog_home()?,
    };
    let c = Catalog::open(&home)?;
    let scan = || -> Result<Value> {
        let scan = c.scan(|_| Ok(()))?;
        let archives = c.run_archive()?;
        let mut report = serde_json::to_value(scan)?;
        report["archive_queue"] = json!(archives);
        Ok(report)
    };
    Ok(match args.command {
        Command::VaultInit { vault, key } => {
            c.guard_output(&vault.canonicalize()?)?;
            c.guard_key(&key)?;
            pfs_core::vault::Vault::init(&vault, &key)?;
            json!({"ok":true,"format":protocol::VAULT_FORMAT})
        }
        Command::Capture { root, vault, key } => {
            c.guard_key(&key)?;
            c.capture(&root, &pfs_core::vault::Vault::open(&vault, &key)?)?
        }
        Command::Import { vault, key, source } => {
            let spec = read_json_request()?;
            c.guard_key(&key)?;
            c.guard_output(&pfs_core::platform::canonical(&vault)?)?;
            let vault = pfs_core::vault::Vault::open(&vault, &key)?;
            match source {
                Some(path) => json!(c.import_file(&vault, &spec, &path)?),
                None => json!(vault.import_status(&spec)?.context("UNKNOWN_IMPORT")?),
            }
        }
        Command::Add { path, backup } => {
            let root = c.attach(&path, backup)?;
            json!({"root":root,"scan":scan()?})
        }
        Command::Disable { root } => {
            c.disable(&root)?;
            json!({"ok":true})
        }
        Command::Scan => scan()?,
        Command::Enrich => json!({"processed":c.enrich()?,"archive_queue":c.run_archive()?}),
        Command::Sources => json!(c.sources()?),
        Command::Jobs => json!(c.jobs()?),
        Command::Collections => json!(c.collections()?),
        Command::Reconcile => json!(c.reconcile()?),
        Command::ArchiveStatus => c.archive_status()?,
        Command::ArchiveRun => json!(c.run_archive()?),
        Command::ArchivePause { rule } => c.pause_archive(&rule)?,
        Command::ArchiveResume { rule } => c.resume_archive(&rule)?,
        Command::ArchiveSkip {
            rule,
            sequence,
            task,
        } => c.skip_archive_task(&rule, sequence, task)?,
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
            let (r, filter) = request.context("INVALID_COMMAND")?;
            let asset = r["asset"].as_str().unwrap_or_default();
            match r["action"].as_str().unwrap_or_default() {
                "list" => {
                    json!({"page":c.query(&filter,r["cursor"].as_str(),100)?,"summary":c.facets(&filter)?,"roots":c.sources()?,"sets":c.collections()?,"archives":c.archive_status()?})
                }
                "details" => c.details(asset, filter.root.as_deref())?,
                "original" => json!({"path":c.original_in(asset,filter.root.as_deref())?}),
                "preview" => c.preview(&r["intent"])?,
                "commit" => c.commit(r["plan"].as_str().context("UNKNOWN_PLAN")?)?,
                "archive-run" => json!({"archive_queue":c.run_archive()?}),
                "archive-pause" => {
                    c.pause_archive(r["rule"].as_str().context("UNKNOWN_ARCHIVE_RULE")?)?
                }
                "archive-resume" => {
                    c.resume_archive(r["rule"].as_str().context("UNKNOWN_ARCHIVE_RULE")?)?
                }
                "archive-skip" => c.skip_archive_task(
                    r["rule"].as_str().context("UNKNOWN_ARCHIVE_RULE")?,
                    r["seq"].as_i64().context("ARCHIVE_TASK_CHANGED")?,
                    r["task"].as_i64().context("ARCHIVE_TASK_CHANGED")?,
                )?,
                "duplicates" => json!(c.duplicates(filter.root.as_deref())?),
                _ => bail!("INVALID_COMMAND"),
            }
        }
        Command::Describe | Command::SyncPreview(_) => unreachable!(),
    })
}
fn main() {
    match run() {
        Ok(v) => println!("{v}"),
        Err(e) => {
            eprintln!("{}", protocol::error_report(&e));
            std::process::exit(1)
        }
    }
}
