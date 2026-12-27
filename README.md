# PFS 个人数据空间

本地优先的 macOS 文件目录册。保留真实路径，按类型、日期、地点、文件名和集合交叉浏览。仅在明确预览并提交后，在单独的同卷目录中创建硬链接。

## 启动

安装 Rust stable 与 Apple Command Line Tools 后，在仓库根目录执行：

```sh
./scripts/build-mac.sh
open dist/PFS.app
```

通过左侧「来源」添加目录。点选文件查看已知路径、日期依据、保护状态与集合关系。右上角菜单可重新扫描、提取 EXIF 拍摄日期、查看精确重复报告和预览分类目录。对来源点右键可停止索引。目录册默认位于系统用户目录下的 `Library/Application Support/PFS`，不应放进被扫描目录。

- 来源默认只读。跳过隐藏项、符号链接、非普通文件和脱机占位。查重按设备号、文件标识、创建代次归并，按长度分桶后核对完整 SHA-256。报告不执行清理。
- 分类目录首次须为空，选择和来源独立的同卷目录。硬链接共享内容，直接写入会影响所有入口。移除已发布入口后重扫不会补回。被替换的分类入口只报告分裂。当前仅提供手动预览。
- 文件名、路径、标签和索引是本机私有数据，SQLite 未额外加密，请使用受保护账户和 FileVault。索引不含可恢复原件。
- 使用原生 SwiftUI 和 Rust 核心，本地运行无需服务。桌面应用采用本地临时签名，未公证。

## 命令行

```sh
cargo build --locked --release -p pfs -p pfs-worker
target/release/pfs --help
target/release/pfs add "/path/to/source"
target/release/pfs add --backup "/path/to/backup"
target/release/pfs query '{"kind":"图片","month":"05"}'
target/release/pfs facets '{"year":"2026"}'
target/release/pfs duplicates
target/release/pfs preview '{"op":"archive","target":"/path/to/new-directory","by":"kind","filter":{}}'
target/release/pfs commit PLAN_UUID
target/release/pfs reconcile
```

用 `--home DIR` 选用独立目录册。预览 10 分钟有效，目录册变化后需重新预览。重复提交返回原回执。Worker 执行单轮扫描，独占同一目录册的写锁。

## 验证

```sh
cargo test --locked --release -p pfs-core
cargo run --release -p pfs-core --example benchmark -- 10000
```

本仓库按 MIT 许可证发布。当前为早期实现，建议先用测试资料试用。
