# Windows 与 Linux 桌面端

解压完整发行包。Windows 运行 `PFS Desktop/PFSDesktop.exe`，Linux 运行 `PFS Desktop/PFSDesktop`。保留可执行文件旁的核心和运行时文件。命令行工具在 `cli/` 目录，可独立运行 `pfs describe`、`pfs-restore describe` 等命令查看能力。

桌面端从所选目录建立本机目录册。支持按文件名、类型、年份、月份和地点筛选。可以查看已知入口、通过系统打开原件、生成精确重复报告及停用索引。备份来源会单独标出。查重报告不会移动或删除文件。系统关联应用可写入已打开的原件，请按用途选用查看器。目录册默认放在 Windows 的 `%LOCALAPPDATA%\PFS` 或 Linux 的 `$XDG_DATA_HOME/PFS`，XDG 未配置时用 `~/.local/share/PFS`。目录册内有本机文件名和路径，请勿放在共享目录。

Windows 与 Linux 界面尚未开放归档或恢复操作。对应 CLI 的能力以其 `describe` 和 [验收矩阵](acceptance.md) 为准。Windows 优先验证本地 NTFS，网络分享、重解析点和占位文件受限。Linux 需要桌面图形会话，打开原件还需要 `xdg-open` 和适当的文件关联。资源管理器占位、Finder 扩展、FUSE 文件系统和 iOS 不随此桌面包交付。

## 查重与浏览

先从“来源”选择目录，或保留“全部”。搜索框匹配文件名、备注和地点，按回车后生效。更改筛选条件会回到第一页。双击文件或选择“打开原件”时，核心会先核对原件状态。核对期间切换到其他文件会取消这次打开。离线项目仍可查看上次索引，重新连接后请点“重新扫描”。

“按来源查重”只取所选来源中的在线入口，会忽略搜索词和属性筛选。报告把硬链接归在同一条文件记录下，分列入口、文件记录、备份保护、逻辑重复、预计可释放量和实际可用空间变化。空间数值缺少测量依据时显示“未知”。如果有待核验、已变化或不可读的项目，请重新扫描后再核对。切换来源和重新扫描会关闭旧报告。选中单个来源后可点“停止索引”，文件仍留在原位置。

## 从源码启动

安装 Rust stable 和包含 Tk 的 Python 3.10 或更新版本。在 Linux 上，Tk 可能由 `python3-tk` 另行提供。

```sh
cargo build --locked --release --workspace
python3 apps/portable-desktop/main.py --engine target/release/pfs
```

Windows 将核心路径改为 `target/release/pfs.exe`。可选参数 `--home` 用于隔离目录册。不要在打开桌面端时让 Worker 对同一目录册运行写入操作。

```sh
python3 scripts/check-portable-desktop.py --engine target/release/pfs --gui
```

回归用合成目录覆盖 Unicode 文件名、硬链接身份、往返翻页、分面、选择切换、精确查重、限定来源、停止索引和源不变。Linux 无显示器时可在 `xvfb-run -a` 中执行。Windows 需要允许交互式 Tk 窗口。

打包后可运行 `PFSDesktop --self-test`（Windows 使用 `PFSDesktop.exe`）验证随包核心和通信接口。自检使用临时空目录册，结束后自动清理。退出码为 0 表示通过。Windows 图形程序可能没有控制台输出。自检不检查窗口显示或操作系统文件关联。
