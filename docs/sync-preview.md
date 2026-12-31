# 跨设备目录日志预览

预览支持改名、移动和联合改名移动。两个修订号分别比较和推进。最终父目录有大小写或 Unicode 规范化重名时整笔冲突。支持旧版改名请求，按当前名称修订号核对。旧版移动明确拒绝。

本功能操作一份独立的目录树样本，不会改动原位文件、硬链接、桌面目录册或恢复库。设备间手动交换加密包。它还不包含文件内容、标签、集合、规则、设备签名、快照压缩、自动传输、托管导入、自动接管或删除功能。普通桌面与 Worker 无权启用它。CLI 的 `describe` 保持 `authoritative_publish: false`，并单列日志预览版本。

## 运行与验证

```sh
cargo build --locked --release -p pfs -p pfs-storage
target/release/pfs sync-preview --help
python3 scripts/sync-check.py local
python3 scripts/sync-check.py faults
python3 scripts/sync-check.py s3 --minio /path/to/verified/minio
python3 scripts/sync-check.py webdav
```

S3 和 WebDAV 使用[存储演练](storage.md#验证)中的测试依赖。所有脚本使用合成目录和隔离目标。开发机已通过本地目录、MinIO RELEASE.2025-04-22T22-12-26Z、WsgiDAV 4.3.3 与 Cheroot 11.0.0，以及模拟故障端点。测试覆盖双端版本冲突、原请求保留、错误密钥、错误可信点、发送者摘要不符、传输目标改绑、旧发布者停写、手动换代和历史重放。模拟端补测数据库写事务中的 `SIGKILL`、服务已存储但上传回复丢失、密文损坏。这里的重建只核验预览目录和回执。未做物理断电及生产云测试。

## 操作顺序

1. 每台设备准备单独的日志目录。用 `pfs sync-preview --journal DIR keygen KEY` 生成专用随机密钥。密钥文件仅当前用户可读写。使用安全的带外渠道将密钥分发给受信任设备。请勿把密钥、原始请求 JSON、本机 SQLite 或可信点文件放进用于传输的存储。
2. 初始设备执行 `bootstrap ENTRIES.json`，条目包含 `id`、`parent`、`name`、`directory`、`name_rev` 和 `parent_rev`。入口 ID 用 UUID，唯一根目录的父项为 `null`，初始修订号均为 0。命令产生新空间和初始发布身份。执行 `export-genesis KEY genesis.box`。把返回的 `pin` 对象经可信渠道交给跟随端，跟随端执行 `join KEY genesis.box trusted-genesis.json`。
3. 每个客户端用 `status` 获取本机 `local.device` 和 `space_id`，用 `entry ID` 查当前已核验条目。按 v2 格式创建请求，设置唯一 `op_id` 后运行 `enqueue REQUEST.json`。用 `export-request KEY OP_ID request.box` 导出。同一文件重传时请保留原冻结密文。由发送设备通过可信渠道核对返回的加密包摘要。
4. 指定发布者收到请求包后，执行 `adjudicate KEY request.box --package TRUSTED_DIGEST`。相同操作及摘要返回已有回执。裁决与待上传的日志一起持久化，发布前回执保持 `pending_publish`。只持有共享加密密钥无法取得发布资格。请求摘要需要经发送设备的可信渠道获得，不能从云端列表单独获得。密钥持有人之间仍须彼此信任。
5. 发布者使用 `export-commits KEY VERIFIED.json commits.box` 导出从已核验位置开始的连续日志，每包最多 256 条。经过指定目标的完整密文回读，确认已读取的是自己导出的包后，再使用 `confirm TIP.json` 推进本机核验位置。跟随端使用 `apply KEY commits.box TIP.json`，其中 `TIP.json` 来自已核对的发布者，由独立渠道交付。核验前不会关闭待发布项。冲突回执保留原请求、冲突原因及当前条目。
6. 换代时，由跟随端执行 `handoff-identity` 并保存。旧发布者确认无未导出提交后执行 `stop VERIFIED.json NEXT.json`。此命令当场停止旧发布者，并生成它唯一的交接提交。按第 5 步发布并核验交接。指定跟随端取得该提交和信任锚后显式执行 `activate HANDOFF.json`。新一代从交接序号加一继续。未裁决的请求保留在原客户端，需按原操作 ID 重新核对和发送。若旧发布者状态不明，保持只读。普通 Worker 不会接管。

每组分批导出的可信点都应独立保存。新机可凭创世包和顺序完整的提交包重建这份目录树。只拿到最终高水位不能跳过中间日志。旧发布日志也不应通过文件复制或替换来启动。日志目录需仅当前用户可访问，绑定原目录及数据库、锁文件。正常运行依赖受保护的本机文件系统。此预览无法防护同一系统账号主动修改 SQLite、回滚完整卷快照或绕开本机程序。手动交接需要操作者确认旧实例确实停写。

`check-tip` 检查可信渠道声称的当前高水位。回退、可核验的分叉或活动发布者发现未知的新高水位时，保存证据并转入 `needs_review`。可用 `evidence` 查看，输出可能包含文件名。精确重放历史包不会回退。没有自动解除待核对或强行接管的入口。切勿拿过时的本地记录充当“当前”高水位。

## 整组恢复与核验

已有发布者或跟随者可以为已核验的连续提交生成清单。先按上述流程核验终点，把终点保存为 `TIP.json`。将加密包按提交顺序传给 `build-replay`。同一组可跨越已核验的发布者换代。

```sh
pfs sync-preview --journal "$PUBLISHER" build-replay "$KEY" TIP.json replay.json \
  first.box handoff.box last.box
```

从可信渠道将命令输出的 `manifest_sha256` 单独交给恢复端。清单列出空间 ID、起点、终点、加密包摘要及长度，没有目录名、用户操作正文或密钥。请把它当作私有元数据。原始清单的每个字节都参与校验，传输时不要重新格式化 JSON。恢复端先用创世包和单独核对的创世锚点加入，或打开已涵盖清单起点的现有日志。用清单里的各包摘要从保险副本取得原始密文，或通过下节命令下载。两台发布设备均可离线。

```sh
pfs sync-preview --journal "$FOLLOWER" apply-replay "$KEY" replay.json \
  --manifest-sha256 "$TRUSTED_MANIFEST_SHA256" first.box handoff.box last.box
```

命令按指定顺序校验所有包的摘要、长度、空间 ID、认证和连续位置，应用目录变更与回执时使用同一数据库事务。缺包、坏包、断段或末段事务错误均不能留下半套重建结果。最多 64 个包、4,096 条提交，整组加密包大小不超过 64 MiB。更长的历史应按连续边界分组，由受信任渠道分别核对；事务原子性按组计算。初次加入后的创世状态和整组提交是两个操作。

可以重复应用一个已核验的历史清单，位置不会回退。如果可信渠道明确声明该清单代表最新状态，才附 `--current`。已核验位置之后发现有效分叉，或当前位置的声明低于已核验高水位时，会保留证据并锁定后续变更。对某一段的解密成功、存储传输成功或清单本身都无法证明最新状态。恢复命令不会将发布端暂存的提交转成已发布。当前仍只重建预览树和回执，未纳入托管文件、普通桌面目录册、快照压缩或生产发布。

## 存储传输

```sh
target/release/pfs-storage --binding target.json sync-package-put commits.box \
  --state /path/to/new-private-transfer-state --allow-test-writes
target/release/pfs-storage --binding target.json sync-package-get PACKAGE_DIGEST downloaded.box
```

WebDAV 的目标需建好 `probe/` 和 `sync-v1/` 集合。只上传带版本标记的密文包，键为密文 SHA-256。每个冻结包及目标使用独立传输状态目录。在同一目标重试时使用原包和状态目录。已有对象必须完全匹配，不能覆写。同一绑定的能力每次重探，探测会留下测试对象。存储回读成功只说明密文精确匹配，终态要由发布与应用流程分别核验。服务仍可观察大小、时间和重复传输。
