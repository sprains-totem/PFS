# 独立宿主与兼容性

`pfs`、`pfs-worker`、`pfs-storage` 和 `pfs-restore` 均支持 `describe`。描述无需打开目录册、连接存储或读取密钥。以当前二进制报告的 `features` 为准。程序编入存储适配器只表示可以尝试连接，实际操作仍取决于授权和针对该实例的能力探测。

| 宿主 | 此版本的边界 |
| --- | --- |
| `pfs` 与 macOS 内置核心 | 目录册 v1 可升级至 v2。查询、计划与本地回执采用同一份 Rust 实现。可捕获本地恢复点并以 CLI 导入一个独立文件到加密 vault。 |
| `pfs-worker` | 目录册 v1 可升级至 v2。单次扫描、可选 EXIF、已授权的增量归档和对账。另有按固定计划复制及独立核验加密副本的[单次命令](worker.md)。隔离日志还可手动运行指定发布者预览，具有本机固定授权、序号延续、出站回执与人工换代演练。此预览没有生产业务授权、自动接管或 GC 权限。 |
| `pfs-storage` | 存储接口 1，加密恢复式仓库格式 1。发布、取回、区间读取、复制和单机迁移已捕获的恢复点。可传输同步预览包并导出 Android 直读描述 |
| `pfs-restore` | 加密恢复式仓库格式 1。独立构建不编入 SQLite。可在原目录册和来源都离线时恢复，并可导出及核验单恢复点加密离线包 |
| Android | 系统授权的本机只读浏览。也可通过 HTTPS 直读固定恢复点，或导入、解锁和释放一个加密离线包，无需桌面或 Worker 在线。可手动冻结所选文件并导出供 CLI 核验的明文 ZIP |

在 Windows 上，CLI 不开放硬链接归档和同步日志，Worker 仅支持本地扫描，存储工具关闭依赖持久目录同步的写入操作。Linux 的默认目录册位置为 `$XDG_DATA_HOME/PFS` 或 `~/.local/share/PFS`，Windows 为 `%LOCALAPPDATA%\PFS`。此前在 Linux 上用旧默认路径的用户可以传 `--home "$HOME/Library/Application Support/PFS"` 继续使用原目录册。

桌面通过子进程标准输入发送 UTF-8 JSON。新的客户端传 `sdk_api: 1` 和 `command_schema: 1`。初版省略这两个字段，仍按版本 1 解析。未知版本、未知动作和超过 1 MiB 的请求在打开目录册之前拒绝。高于当前版本的目录册和仓库格式均被拒绝。退出状态 1 的领域错误在标准错误输出 JSON，`error` 保留诊断信息，`code` 提供机器可读分类，`retryable` 表示可尝试再次调用。各程序的 `--help` 和其他参数解析提示由命令行解析器提供。

本机以目录册的 `owner.lock` 独占访问。即使请求只查询，也由同一核心打开目录册。另一进程持锁时返回 `SPACE_BUSY`，等待它退出后可再次调用。请把目录册放在本机磁盘，勿通过云同步和网络文件系统共享打开中的 SQLite。这项机制通过了桌面与独立 Worker 的双向争用测试。隔离日志的人工发布权交接另见 [Worker 预览](worker.md)。

托管 vault 以 vault 私有写锁序列化 capture 与 import。导入意图保存在加密 staging 目录。只有同操作、同指纹请求且恢复点内所有对象完整核验后，状态才是 `committed_local`。它和发布者产生的同步终态是两件事。

```sh
mkdir -p target/host-test
for tool in pfs pfs-worker pfs-restore pfs-storage; do
  cargo build --locked --release -p "$tool"
  cp "target/release/$tool" "target/host-test/$tool"
done
python3 scripts/host-check.py --bins target/host-test
```
