# PFS 个人数据空间

本地优先的个人文件目录册。保留真实路径，按类型、日期、地点、文件名和集合交叉浏览。预览并确认后，可以手动归档，也可以对指定来源启用增量归档。两者都在单独的同卷目录中创建硬链接。

## 选择平台

- macOS 使用原生 SwiftUI 应用。以下归档、增量规则和恢复菜单说明适用于 macOS。
- [Windows 与 Linux 桌面端](docs/portable-desktop.md)可浏览本地目录、筛选、查重、整理集合、标记保留和纠正资料。Linux 可使用同卷硬链接归档。Windows 以本地 NTFS 为目标，未开放硬链接归档、存储写入和同步日志。
- [Android](docs/android.md) 可独立浏览授权目录、直读 HTTPS 恢复点，选择一个文件加密保留到手机，或通过系统选择器把本机文件放入待交接队列。
- [命令行与 Worker](docs/hosts.md) 可独立构建。具体功能以各平台工具的 `describe` 输出为准。

请先阅读[验收记录](docs/acceptance.md)，试用时保留独立备份。[发布页](https://github.com/sprains-totem/PFS/releases)提供已发布的版本，下载后请对照同一版本的 `SHA256SUMS`。

## 启动 macOS 应用

安装 Rust stable 与 Apple Command Line Tools 后，在仓库根目录执行：

```sh
./scripts/build-mac.sh
open dist/PFS.app
```

通过左侧「来源」添加目录。点选文件查看已知路径、日期依据、保护状态与集合关系。右上角菜单可重新扫描、提取 EXIF 拍摄日期、查看精确重复报告和预览分类目录。对来源点右键可停止索引。目录册默认位于系统用户目录下的 `Library/Application Support/PFS`，不应放进被扫描目录。

- 来源默认只读。跳过隐藏项、符号链接、非普通文件和脱机占位。查重按设备号、文件标识、创建代次归并，按长度分桶后核对完整 SHA-256。报告不执行清理。
- 分类目录首次须为空，选择和来源独立的同卷目录。硬链接共享内容，直接写入会影响所有入口。移除已发布入口后重扫不会补回。被替换的分类入口只报告分裂。
- 在右上角菜单中启用或管理「增量归档」。每条规则绑定一个在线工作来源，按类型、年份或地点追加。启用前已收录的分类只记入基线。暂停保留待办，恢复前先扫描，暂停期间看到的分类不会补建。若标为「待核对」，先检查路径、权限和磁盘状态，再重试或明确略过当前任务。
- 文件名、路径、标签和索引是本机私有数据，SQLite 未额外加密，请使用受保护账户和 FileVault。索引不含可恢复原件。
- 使用原生 SwiftUI 和 Rust 核心，本地运行无需服务。桌面应用采用本地临时签名，未公证。

## 命令行

```sh
cargo build --locked --release --workspace
target/release/pfs --help
target/release/pfs add "/path/to/source"
target/release/pfs add --backup "/path/to/backup"
target/release/pfs query '{"kind":"图片","month":"05"}'
target/release/pfs facets '{"year":"2026"}'
target/release/pfs duplicates
target/release/pfs preview '{"op":"archive","target":"/path/to/new-directory","by":"kind","filter":{}}'
target/release/pfs commit PLAN_UUID
target/release/pfs reconcile
target/release/pfs preview '{"op":"archive-enable","target":"/path/to/empty-directory","source":"SOURCE_UUID","by":"kind"}'
target/release/pfs commit PLAN_UUID
target/release/pfs archive-status
target/release/pfs archive-pause RULE_UUID
target/release/pfs archive-resume RULE_UUID
target/release/pfs archive-run
```

用 `--home DIR` 选用独立目录册。预览 10 分钟有效，目录册变化后需重新预览。重复提交返回原回执。Worker 可执行单轮扫描及已启用的增量归档，独占同一目录册的锁。也可按固定计划[复制和独立核验加密副本](docs/worker.md)。各工具的能力、格式版本及错误约定见[独立宿主与兼容性](docs/hosts.md)。

## 单文件托管导入

`pfs import VAULT KEY --source FILE` 从标准输入接收固定的导入请求。每项请求含操作 UUID、来源项 UUID、名称、完整 SHA-256 和长度。同 ID 重试不会重复创建资产。成功的 `committed_local` 只证明加密恢复点已在本机完整回读验证，不表示远端同步。省略 `--source` 可查询已受理请求，适用于源文件下线后。示例、边界及回归见[托管导入预览](docs/import.md)。

## 验证

```sh
cargo test --locked --release -p pfs-core
cargo run --release -p pfs-core --example benchmark -- 10000
python3 scripts/import-check.py
```

本仓库按 MIT 许可证发布。当前为早期实现，建议先用测试资料试用。

## 加密恢复点

右键单个在线来源，选择「新建加密恢复库」，分别指定一个空目录和一个独立的恢复密钥文件。后续用「保存恢复点」追加。右上角菜单的「浏览恢复点与还原」可完整校验和另存。请事先重新扫描并检查跳过数与错误。每个恢复点只覆盖该来源最近一次完整扫描收录且捕获时仍可核实的普通文件，不含隐藏项、空目录、扩展属性、ACL、资源叉或其他来源。每份文件单独核实，不保证跨文件同一时刻的状态。备份密钥需单独保管，遗失不能找回。切勿将唯一副本交给此预览版管理。

```sh
cargo build --release --locked -p pfs-restore
target/release/pfs sources
target/release/pfs vault-init /path/to/empty-vault /separate/location/recovery.pfskey
target/release/pfs capture SOURCE_UUID /path/to/empty-vault /separate/location/recovery.pfskey
target/release/pfs-restore --vault /path/to/empty-vault --key /separate/location/recovery.pfskey list
target/release/pfs-restore --vault /path/to/empty-vault --key /separate/location/recovery.pfskey verify POINT_UUID
target/release/pfs-restore --vault /path/to/empty-vault --key /separate/location/recovery.pfskey export POINT_UUID /path/to/empty-output
```

恢复工具单独构建时无需 SQLite、桌面组件、Worker 或原目录册。指定 `--expand-links` 为每个路径创建独立副本，所需空间更多。导出成功产生明文 `files/` 和 `pfs-catalog.json`，请妥善保护。恢复时将逐一验证所有引用的对象，有损坏或缺件则非零退出。目录写入中断时请保留现场，另选空目录重试。

详见 [格式与运行边界](docs/format.md)、[性能原始数据](docs/performance.jsonl)。

可用 `pfs-storage` 将已捕获的加密恢复点发布到通过能力探测的本地目录、S3 兼容桶或 WebDAV，再凭可信恢复点 ID 取回。也可将完整的已发布点集合复制到独立加密副本，并在源离线时单独核验与恢复。见[存储配置、恢复演练与限制](docs/storage.md)。单机可将完整恢复点库[迁移至另一个实例](docs/recovery-migration.md)，独立试恢复后才开放新目标写入。

## Android

Android 调试包支持按系统授权只读浏览文件夹、照片与视频。通过「导入队列」可把所选文件复制到应用私有目录，在明确确认后导出明文交接包，并通过 CLI 导入本机加密恢复库。可通过 HTTPS 直读 S3 兼容或 WebDAV 上的固定恢复点，也可导入一个经过核验的加密包，在飞行模式下搜索和预览。Android 与恢复 CLI 均可独立构建。见 [Android 安装、直读与离线回归](docs/android.md)。

## 跨设备目录日志预览

通过命令行在独立样本目录中演练离线排队、版本冲突、加密传输和手动交接。macOS 与 Linux 可将测试日志的发布任务交给[显式授权的 Worker](docs/worker.md)。预览不改动本地原件或桌面目录册。见[同步预览操作与验证](docs/sync-preview.md)。

各里程碑的实现、实测和缺口见 [TDD v2.5 验收记录](docs/acceptance.md)。
