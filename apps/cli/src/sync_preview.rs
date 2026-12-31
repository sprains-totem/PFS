use anyhow::{Context, Result, bail, ensure};
use clap::{Parser, Subcommand};
use pfs_core::{
    Stamp,
    sync::{
        Entry, Journal, Position, Publisher, Request,
        package::{Bundle, Key},
    },
};
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use std::{
    io::Read,
    path::{Path, PathBuf},
};
use uuid::Uuid;

#[derive(Parser)]
pub struct Args {
    /// 专用日志目录。首次使用将创建，已有目录须仅当前用户可访问
    #[arg(long)]
    journal: PathBuf,
    #[command(subcommand)]
    action: Action,
}

#[derive(Subcommand)]
enum Action {
    Keygen {
        output: PathBuf,
    },
    /// 根据入口清单创建全新空间和唯一初始发布者
    Bootstrap {
        entries: PathBuf,
    },
    ExportGenesis {
        key: PathBuf,
        output: PathBuf,
    },
    /// 读取经独立渠道核对的初始位置，只以跟随者身份加入
    Join {
        key: PathBuf,
        bundle: PathBuf,
        pin: PathBuf,
    },
    Status,
    /// 查看已保留的分叉或高水位异常证据，其中可能包含文件名
    Evidence {
        #[arg(long, default_value_t = 32)]
        limit: usize,
    },
    Entry {
        id: Uuid,
    },
    Receipt {
        op: Uuid,
    },
    Pending {
        #[arg(long, default_value_t = 0)]
        after: i64,
        #[arg(long, default_value_t = 64)]
        limit: usize,
    },
    Enqueue {
        request: PathBuf,
    },
    ExportRequest {
        key: PathBuf,
        op: Uuid,
        output: PathBuf,
    },
    /// 裁决来自已受信任设备的加密操作包。返回本地回执
    Adjudicate {
        key: PathBuf,
        bundle: PathBuf,
        /// 发件方经独立可信渠道提供的加密包摘要
        #[arg(long)]
        package: String,
    },
    /// 导出一段连续提交。包内决议仍需核验发布
    ExportCommits {
        key: PathBuf,
        after: PathBuf,
        output: PathBuf,
        #[arg(long, default_value_t = 64)]
        limit: usize,
    },
    /// 只应用与独立信任锚匹配的完整提交段
    Apply {
        key: PathBuf,
        bundle: PathBuf,
        pin: PathBuf,
    },
    /// 为已核验的连续提交生成恢复清单，并输出带外校验码
    BuildReplay {
        key: PathBuf,
        tip: PathBuf,
        output: PathBuf,
        /// 冻结的加密提交包，按位置从旧到新排列
        #[arg(required = true, num_args = 1..=64)]
        packages: Vec<PathBuf>,
    },
    /// 先核验全部提交包，再用单一事务重建目录和回执
    ApplyReplay {
        key: PathBuf,
        manifest: PathBuf,
        /// 可信渠道给出的原始清单 SHA-256
        #[arg(long)]
        manifest_sha256: String,
        /// 可信渠道明确声明此清单是当前高水位时使用
        #[arg(long)]
        current: bool,
        /// 清单中列出的原始加密包，顺序必须一致
        #[arg(required = true, num_args = 1..=64)]
        packages: Vec<PathBuf>,
    },
    /// 在独立核验当前目标端提交后，确认发布端回执
    Confirm {
        pin: PathBuf,
    },
    /// 核对独立渠道给出的当前高水位。分叉或倒退会暂停发布
    CheckTip {
        pin: PathBuf,
    },
    /// 生成此跟随端自己的下一代发布身份
    HandoffIdentity,
    /// 停止本地发布者并留下不可变交接记录
    Stop {
        pin: PathBuf,
        next: PathBuf,
    },
    /// 对已核验的交接记录执行显式启动
    Activate {
        pin: PathBuf,
    },
}

fn read_json<T: DeserializeOwned>(path: &Path, max: u64) -> Result<T> {
    let dir = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let path = dir
        .canonicalize()?
        .join(path.file_name().context("INVALID_SYNC_FILE")?);
    let stamp = Stamp::at(&path)?;
    ensure!(stamp.size <= max, "SYNC_INPUT_TOO_LARGE");
    let mut file = stamp.open(&path)?;
    let mut bytes = Vec::with_capacity(stamp.size as usize);
    (&mut file).take(max + 1).read_to_end(&mut bytes)?;
    stamp.check(&path, &file)?;
    ensure!(bytes.len() as u64 == stamp.size, "SYNC_INPUT_CHANGED");
    Ok(serde_json::from_slice(&bytes)?)
}
fn read_pin(path: &Path) -> Result<Position> {
    read_json(path, 4096)
}

pub fn run(args: Args) -> Result<Value> {
    let home = args.journal;
    let mut journal = match args.action {
        Action::Keygen { output } => {
            Key::generate(&output)?;
            return Ok(json!({"created":true}));
        }
        Action::Bootstrap { entries } => {
            let entries: Vec<Entry> = read_json(&entries, 64 * 1024 * 1024)?;
            let (journal, _) = Journal::bootstrap(&home, entries)?;
            return Ok(json!(journal.status()?));
        }
        Action::Join { key, bundle, pin } => {
            let Bundle::Genesis { genesis } = Bundle::open(&Key::load(&key)?, &bundle)? else {
                bail!("WRONG_SYNC_BUNDLE_KIND");
            };
            let journal = Journal::join(&home, &genesis, &read_pin(&pin)?)?;
            return Ok(json!(journal.status()?));
        }
        _ => Journal::open(&home)?,
    };
    Ok(match args.action {
        Action::Keygen { .. } | Action::Bootstrap { .. } | Action::Join { .. } => unreachable!(),
        Action::ExportGenesis { key, output } => {
            let genesis = journal.genesis()?;
            let pin = genesis.position()?;
            let bundle = Bundle::Genesis { genesis }.seal(&Key::load(&key)?, &output)?;
            json!({"package":bundle,"pin":pin})
        }
        Action::Status => json!(journal.status()?),
        Action::Evidence { limit } => json!(journal.evidence(limit)?),
        Action::Entry { id } => json!(journal.entry(id)?.context("UNKNOWN_ENTRY")?),
        Action::Receipt { op } => json!(journal.receipt(op)?.context("MISSING_RECEIPT")?),
        Action::Pending { after, limit } => {
            let items = journal.pending(after, limit)?;
            let cursor = items.last().map(|(cursor, _)| *cursor);
            json!({"items":items,"cursor":cursor})
        }
        Action::Enqueue { request } => {
            let request: Request = read_json(&request, 16_384)?;
            json!(journal.enqueue(&request)?)
        }
        Action::ExportRequest { key, op, output } => {
            let request = journal.pending_request(op)?;
            let bundle = Bundle::Request { request }.seal(&Key::load(&key)?, &output)?;
            json!({"package":bundle,"op_id":op,"disposition":"pending_publish"})
        }
        Action::Adjudicate {
            key,
            bundle,
            package,
        } => {
            let Bundle::Request { request } =
                Bundle::open_pinned(&Key::load(&key)?, &bundle, &package)?
            else {
                bail!("WRONG_SYNC_BUNDLE_KIND");
            };
            json!(journal.adjudicate(request)?)
        }
        Action::ExportCommits {
            key,
            after,
            output,
            limit,
        } => {
            let after = read_pin(&after)?;
            let commits = journal.export_batch(&after, limit)?;
            let tip = commits.last().context("NO_SYNC_COMMITS")?.position()?;
            let state = journal.status()?;
            let count = commits.len();
            let bundle = Bundle::Commits { after, commits }.seal(&Key::load(&key)?, &output)?;
            json!({"package":bundle,"tip":tip,"count":count,"verified_locally":tip.seq<=state.verified.seq})
        }
        Action::Apply { key, bundle, pin } => {
            let Bundle::Commits { commits, .. } = Bundle::open(&Key::load(&key)?, &bundle)? else {
                bail!("WRONG_SYNC_BUNDLE_KIND");
            };
            journal.apply_pinned(&commits, &read_pin(&pin)?)?;
            json!(journal.status()?)
        }
        Action::BuildReplay {
            key,
            tip,
            output,
            packages,
        } => {
            let tip = read_pin(&tip)?;
            let manifest = journal.build_replay(&Key::load(&key)?, &packages, &tip)?;
            json!({"manifest_sha256":manifest.write(&output)?,"tip":tip,"segments":packages.len()})
        }
        Action::ApplyReplay {
            key,
            manifest,
            manifest_sha256,
            current,
            packages,
        } => {
            journal.apply_replay(
                &Key::load(&key)?,
                &manifest,
                &manifest_sha256,
                &packages,
                current,
            )?;
            json!(journal.status()?)
        }
        Action::Confirm { pin } => {
            journal.confirm_export(&read_pin(&pin)?)?;
            json!(journal.status()?)
        }
        Action::CheckTip { pin } => {
            journal.check_remote_tip(&read_pin(&pin)?)?;
            json!(journal.status()?)
        }
        Action::HandoffIdentity => {
            let status = journal.status()?;
            ensure!(status.state == "follower", "SYNC_HANDOFF_BLOCKED");
            json!(status.local.next_publisher())
        }
        Action::Stop { pin, next } => {
            let next: Publisher = read_json(&next, 4096)?;
            let commit = journal.stop_for_handoff(&read_pin(&pin)?, next)?;
            json!({"disposition":"handoff_pending_publish","tip":commit.position()?})
        }
        Action::Activate { pin } => {
            journal.activate_handoff(&read_pin(&pin)?)?;
            json!(journal.status()?)
        }
    })
}
