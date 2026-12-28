# 独立 Worker

`pfs-worker` 每次启动只跑一轮。可单独构建和部署，无需安装桌面应用。用 `describe` 检查当前构建的能力，用 `--help` 查看参数。

```sh
cargo build --locked --release -p pfs-worker
target/release/pfs-worker describe
target/release/pfs-worker --home "$CATALOG" --enrich
```

本机模式扫描既有来源，处理已授权的增量归档并对账。`--enrich` 可选，用于提取 EXIF 日期。与桌面共用目录册时，先退出桌面或等它释放目录册锁。遇到 `SPACE_BUSY` 可稍后再试。目录册应放在本机磁盘上。

## 复制固定恢复点集合

在可信主机上，按[存储配置](storage.md#独立加密副本)准备源库、独立目标和包含全部可信点 UUID 的 `points.json`。首次须选专用空目标。生成计划后，从命令报告单独记录 `plan` 字段中的 SHA-256。源库追加新点后，需要经人工核对并另行安排新的复制计划和目标。这条命令用于固定集合，已有完成标记的目标不会自动转为增量镜像。

```sh
pfs-storage --binding "$SOURCE" replica-plan --destination "$DEST" \
  --key "$KEY" --points-file "$POINTS" --plan "$PLAN"

pfs-worker replica-copy --source "$SOURCE" --destination "$DEST" \
  --state "$STATE" --plan "$PLAN" --plan-sha256 "$PLAN_SHA256" \
  --key "$KEY" --allow-test-writes
```

`SOURCE` 和 `DEST` 指向存储实例的 JSON 描述。`KEY` 指向独立保管的恢复密钥文件。`STATE` 是专用的本机状态目录，应置于两个存储根之外。用可信方式设置变量，勿从待核验计划现场计算校验码并直接采用。`--allow-test-writes` 明确允许本轮写入测试副本。任务开始时检查计划与两个实例的绑定范围，目标须通过能力探测。先用合成样本验收。

S3 与 WebDAV 每轮分别从 `PFS_STORAGE_AUTH` 和 `PFS_STORAGE_DEST_AUTH` 取得源、目标凭据。本地存储不需要连接凭据。为源授予读取和列举权限，目标才需要建立密文对象与验证探针的权限。凭据由调度主机的秘密管理机制提供，勿写进任务参数、计划、状态目录或日志。轮换连接凭据后可沿用同一计划和断点。实例范围变化会拒绝继续。

强制终止后用原计划、原目标和原状态目录重试。Worker 会核对目标已写入的对象，完成前保留复制意图标记。同一任务并发运行时返回 `REPLICA_BUSY`。任务成功会在标准输出报告 JSON。失败时保存断点，检查标准错误的结构化报告，凭据撤回时先恢复授权。目标的 `replica.complete.json` 由独立读回验证后的流程建立。

## 在源离线时独立核验

在另一台主机上只需要目标描述、可信计划、单独记录的计划摘要和恢复密钥。网络目标只需提供 `PFS_STORAGE_DEST_AUTH` 的只读凭据。

```sh
pfs-worker replica-verify --destination "$DEST" --plan "$PLAN" \
  --plan-sha256 "$PLAN_SHA256" --key "$KEY"
```

核验以完整清单和对象认证为准，失败时不产生发布回执。另用[存储恢复流程](storage.md)试取回至空目录，确认所需时间点和文件都可还原。

## 定时运行与验证记录

若需要定时唤醒，可让现有的 `launchd`、systemd timer 或 NAS 调度器运行上述单次命令。为任务使用独立的本机账户和状态目录，保留退出状态和经过筛查的日志。对暂时错误退避重试，对计划不符与权限错误提示人工检查。仓库不启用定时任务，也不授予 Worker 发布裁决、自动接管、清理或原件释放能力。

```sh
cargo build --locked --release --workspace
python3 scripts/worker-check.py --case local
python3 scripts/worker-check.py --case faults
python3 scripts/worker-check.py --case s3 --minio /path/to/minio
python3 scripts/worker-check.py --case webdav
```

全套使用合成资料，后两项另需可执行的 MinIO 与安装了 WsgiDAV、Cheroot 的 Python 环境。脚本把 Worker 二进制单独复制到隔离目录，再启动它。

- 本地目录、MinIO RELEASE.2025-04-22T22-12-26Z、WsgiDAV 4.3.3 均通过复制、重复运行零新增对象与源离线独立核验。实际服务运行在本机，未使用商业云。
- 可控 S3 端点另验证强制终止并续跑、任务互斥、撤回并轮换凭据、改绑在联网前拒绝、密文损坏检测，以及核验期间只读目标。凭据撤回和中断场景由测试端点注入。
- 尚未验证调度器长期运行、多机共享断点或 NAS 部署。目标每次复制后会完整核验，数据规模越大，读取成本越高。
