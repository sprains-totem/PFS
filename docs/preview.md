# PFS 0.1.0 预览版

建议用已有独立备份的样本资料试用。解压完整桌面包后，macOS 打开 PFS.app，Windows 和 Linux 运行 PFS Desktop 目录内的 PFSDesktop。四个独立命令行工具在 cli 目录。

- macOS 支持本地分面、精确查重、增量硬链接归档和手动恢复点。应用使用本地临时签名，未经 Apple 公证。
- Linux 和 Windows 桌面提供目录浏览、已知入口、原件打开和精确查重。Windows 仅面向本地 NTFS，不开放归档、远端写入或同步日志。
- Android 8 及以上支持 ARM64 和 x86_64。debug APK 用于试装，调试证书可能随构建变化。unsigned APK 需自行签名，不能直接安装。HTTPS 恢复点可以选择一个文件加密保留，断网重启后仍需恢复密钥。
- Worker 支持固定计划的加密副本复制和独立核验。命令行可在隔离目录演练多段日志重放和人工交接，尚未接入生产目录册。
- 暂无自动清理、原件释放、自动接管或 Android 后台上传。请分开保管恢复密钥与密文，并验证另存恢复。

请核对 SHA256SUMS 和 release-manifest.json。桌面包内含各平台操作文档和验收范围。
