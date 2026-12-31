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

## 手动指定发布者预览

`publish-preview` 仅在 macOS 和 Linux 的独立测试日志中使用。它支持[同步预览](sync-preview.md)的改名、移动、冲突和拒绝回执。普通扫描、复制、核验或安装 Worker 都不会获得发布权。此预览不支持自动选主、生产发布、GC 或原件释放。`describe` 的 `authoritative_publish` 仍为 `false`。没有真实 GC 作业可交接，发现分叉或回退时会冻结发布并保留原始日志证据。

在专用测试空间中准备初始日志 `OLD`、已加入该空间的跟随者日志 `NEW`、同步密钥 `SYNC_KEY` 和存储配置 `DEST`。两端都须能读写同一专用测试目标。网络凭据从 `PFS_STORAGE_DEST_AUTH` 读取。日志应在目标之外的本地私有磁盘上。核对并独立保管最新可信位置 `TIP`，文件内容是包含 `epoch`、`seq`、`hash` 的 JSON 对象。存储列举结果不能证明位置新鲜或发布者身份。

### 绑定现有测试日志

先退出持有该日志的其他程序，核对本机已排队的请求，完成并独立确认所有已裁决的提交。仅在原宿主上为现有活动身份执行一次 `adopt`。跨宿主转移必须使用后面的停旧和启新流程。

```sh
pfs-worker publish-preview --journal "$OLD" status
pfs-worker publish-preview --journal "$OLD" adopt \
  --destination "$DEST" --key "$SYNC_KEY" --pin "$TIP"
```

绑定将现有待投递请求纳入处理队列，并把本地日志升级到 SQLite 用户版本 2。单日志最多 256 条待裁决任务，达到上限后先处理积压。绑定会校验空间、设备、宿主、代次、密钥及存储范围。本机目标还核对根目录身份。密钥标识仅用于本机校验。旧版程序会拒绝已绑定的日志。当前 `pfs sync-preview` 可检查状态、回执和证据，不能绕过绑定执行裁决、确认、停写或激活。两个程序竞争同一日志时返回 `SYNC_JOURNAL_BUSY`。

### 逐条发布与恢复

客户端以 `pfs sync-preview ... export-request` 生成请求。通过可信渠道取得该发送方提供的密文摘要 `REQUEST_SHA256`。先核对请求来源，再执行下列命令。回执可能包含私有名称，应限制输出的访问权限。

```sh
pfs-worker publish-preview --journal "$OLD" enqueue \
  --destination "$DEST" --key "$SYNC_KEY" --request "$REQUEST_BOX" --package "$REQUEST_SHA256"
pfs-worker publish-preview --journal "$OLD" run \
  --destination "$DEST" --key "$SYNC_KEY" --allow-test-writes
```

每次 `run` 只处理一项。裁决、序号、加密包和待上传状态一起持久化。网络中断、写入响应丢失或临时撤权后，恢复授权并重跑同一条 `run`。目标核验成功前回执维持 `pending_publish`。同一请求 ID 和指纹重交会返回已有回执，指纹变化返回 `OP_ID_DIGEST_CONFLICT`。队列为空时报告 `idle`。队列和发件箱各自保留，跟随者未投递的私有操作不会在交接时自动裁决。

用 `run` 报告的 `tip` 更新独立核对的可信位置记录。需要把已核验的原始密文带给另一台主机时，按每个已确认的位置执行以下命令，并在跟随端按序应用。也可用 `pfs-storage sync-package-get` 取回已固定摘要的包。

```sh
pfs-worker publish-preview --journal "$OLD" export \
  --destination "$DEST" --key "$SYNC_KEY" --pin "$TIP" --output "$COMMIT_BOX"
pfs sync-preview --journal "$NEW" apply "$SYNC_KEY" "$COMMIT_BOX" "$TIP"
```

### 停止旧宿主并启动新宿主

1. 将 `NEW` 追平到旧宿主当前可信位置。确认它是目标跟随者，生成新的宿主身份文件并独立核对。不要用迁移或复制 SQLite 文件的方式交接。
2. 停止旧宿主接收新请求并执行 `stop`。有已裁决但未确认的提交时返回 `UNEXPORTED_COMMITS`，须先重跑 `run` 完成原提交并重新核对 `TIP`。成功后旧端立即停止裁决，把剩余任务和目标身份一起冻结进加密交接包。相同参数重试只返回原交接记录。
3. 在旧宿主执行一次 `run`，保存完整的标准输出。只有已读回核验的 `handoff_confirmed` 报告才可移交。若输出遗失，确认过的旧端可再次执行 `run`，只读回原交接包，不重建对象或写入探针。

```sh
pfs sync-preview --journal "$NEW" handoff-identity > "$NEXT"
pfs-worker publish-preview --journal "$OLD" stop \
  --destination "$DEST" --key "$SYNC_KEY" --pin "$TIP" --next "$NEXT"
pfs-worker publish-preview --journal "$OLD" run \
  --destination "$DEST" --key "$SYNC_KEY" --allow-test-writes > "$OLD_REPORT"
```

4. 从旧端独立取得交接位置 `HANDOFF_TIP` 和完整报告的 SHA-256 `REPORT_SHA256`，包括末尾换行。可在可信旧端用 `shasum -a 256 "$OLD_REPORT"` 计算。报告本身没有签名，不要从同一不可信存储下载报告后现场计算摘要来授权。人工确认旧实例已停写、最后位置可信后，才可加 `--confirm-old-stopped`。旧端状态未知时保持只读。
5. 在新宿主执行以下命令。新端还会从指定目标重新读取交接包，核对旧身份、空间、目标范围、摘要、位置和下一代身份。上传成功状态、密钥、租约超时或仅导入交接包都不足以激活。激活后新序号从交接位置继续递增。

```sh
pfs-worker publish-preview --journal "$NEW" activate \
  --destination "$DEST" --key "$SYNC_KEY" --pin "$HANDOFF_TIP" \
  --old-confirmation "$OLD_REPORT" --confirmation-sha256 "$REPORT_SHA256" \
  --confirm-old-stopped
pfs-worker publish-preview --journal "$NEW" run \
  --destination "$DEST" --key "$SYNC_KEY" --allow-test-writes
```

退役日志保留当时的待办、回执和交接证据，不再跟随新提交，也不能原地恢复发布。要切回原机器，在原机另建私有目录，以可信创世包执行 `join`，按顺序重放所有已核验的提交及交接包，核对最后可信位置。再生成该目录的新宿主身份，按同一流程停止当前发布者并显式交接。旧日志继续保存。自动接管、正式 GC 和多机共用 SQLite 状态均不在预览范围内。

## 定时运行与验证记录

若需要定时唤醒，可让现有的 `launchd`、systemd timer 或 NAS 调度器运行上述单次命令。为任务使用独立的本机账户和状态目录，保留退出状态和经过筛查的日志。对暂时错误退避重试，对计划不符与权限错误提示人工检查。仓库不启用定时任务。普通调度不授权发布者，预览交接必须由操作员显式执行。

```sh
cargo build --locked --release --workspace
python3 scripts/worker-check.py --case local
python3 scripts/worker-check.py --case faults
python3 scripts/worker-publisher-check.py local
python3 scripts/worker-publisher-check.py faults
python3 scripts/worker-check.py --case s3 --minio /path/to/minio
python3 scripts/worker-check.py --case webdav
```

全套使用合成资料，后两项另需可执行的 MinIO 与安装了 WsgiDAV、Cheroot 的 Python 环境。复制验收会把 Worker 二进制单独复制到隔离目录。发布验收用 `pfs` 模拟发送端与跟随者。

- 本地目录、MinIO RELEASE.2025-04-22T22-12-26Z、WsgiDAV 4.3.3 均通过复制、重复运行零新增对象与源离线独立核验。实际服务运行在本机，未使用商业云。
- 可控 S3 端点另验证强制终止并续跑、任务互斥、撤回并轮换凭据、改绑在联网前拒绝、密文损坏检测，以及核验期间只读目标。凭据撤回和中断场景由测试端点注入。
- 尚未验证调度器长期运行、多机共享断点或 NAS 部署。目标每次复制后会完整核验，数据规模越大，读取成本越高。

- 发布预览另用本地目录和可控 S3 端点验证进程互斥、未授权拒绝、固定密文重试、旧端停写与授权撤回、交接待办、原回执幂等、可信回退停写及原机新日志手动切回。测试主机是 macOS，未在生产集群部署。
