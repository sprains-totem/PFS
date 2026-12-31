# PFS 0.1.0 预览版 2

本版增加手机到电脑的文件交接、可恢复的单文件加密导入、桌面整理操作和 Worker 手动发布交接。建议先用有独立备份的文件试用。

## 从手机交接到电脑

在 Android 中主动选择文件，检查操作 ID 和摘要，确认后导出交接包。**交接 ZIP 包含明文原件**，请保存在可信位置。解压到独立目录后，使用电脑端已初始化的恢复库执行下面的命令。

    pfs import VAULT KEY --source payload.bin < request.json
    pfs import VAULT KEY < request.json

首次导入创建独立资产和版本。第二条命令可以在源文件离线时查回执。手机仅显示本地受理，电脑完整回读后才报告本地提交。要复制到本地独立目标、S3 兼容桶或 WebDAV，可用 pfs-storage 发布并验证恢复点。以上步骤不代表跨设备同步成功。

## 桌面与 Worker

- macOS、Windows、Linux 可整理静态和动态集合、标记保留、纠正日期和地点并编辑备注。macOS 和 Linux 支持同卷硬链接归档，确认前可看目标样例和跳过数。硬链接共享原件内容。
- macOS 与 Linux 的 Worker 可在隔离日志里演练人工换代、未完成请求交接、断网重试和回执恢复。未启用生产发布、自动接管、原件释放、GC 或手机后台上传。

## 安装与验证

完整解压对应平台的压缩包。macOS 打开 PFS.app，Windows 和 Linux 运行 PFS Desktop 目录下的 PFSDesktop。四个独立命令行工具在 cli 目录。Windows 以本地 NTFS 为目标，关闭硬链接归档、远端写入和同步日志。macOS 应用临时签名，未经 Apple 公证。

Android 8 及以上支持 ARM64 和 x86_64。debug APK 用于试装，构建间调试证书可能不同。unsigned APK 须另行签名。升级前请先保存未交接文件，卸载会清除应用私有数据。

下载后对照 SHA256SUMS 和 release-manifest.json。包内 docs/acceptance.md 记录了测试环境与待验收范围。
