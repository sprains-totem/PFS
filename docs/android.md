# Android 本机浏览与离线恢复点

用 JDK 17、Gradle 8.12.1、Android SDK 35、NDK 27.2.12479018 和 Rust stable 构建。macOS 或 Linux 可以独立构建，无需 macOS 应用、SQLite、Worker 或云账号。

```sh
rustup target add aarch64-linux-android x86_64-linux-android
export ANDROID_HOME=/path/to/android-sdk
./scripts/build-android.sh
```

安装包放在 `dist/PFS-Android-debug.apk`，以调试证书签名，最低 Android 8.0。点击「选择文件夹」可授予一个目录的持久只读访问。点击「照片与视频」使用 MediaStore。Android 14 及以上可只授权选中的照片或视频。应用仅查询系统允许的范围。列表每页 30 项，文件名与类型可筛选，普通文件由设备已有应用打开。断开文件夹释放本应用的持久授权，源文件保留。

应用没有网络权限、源写权限或后台采集任务。本机浏览仅保存选择的文件夹授权标识和上次来源类型。文件名、媒体元数据和分页结果存在内存中。离开前台清空列表并取消查询，返回时重新检查权限。拒权和缩小权限不会生成删除记录。每次枚举最多 20,000 项，原生索引文本另设 16 MiB 预算。超出时提示选择更小范围。查询取消会通知系统提供方，过期结果不会回填。尚未用可控慢提供方验证取消延迟。

## 在飞行模式下查看恢复点

在可信设备上用独立的 `pfs-restore` 导出一个已捕获的恢复点。

```sh
pfs-restore --vault /path/to/vault --key /separate/recovery.pfskey \
  offline-bundle POINT_UUID /path/to/point.pfsbundle
```

输出的 `trust_code` 是包描述区的 SHA-256。请从可信桌面单独取得校验码，再把包传到手机。恢复密钥另行保管和传输，避免与包一起分发。手机点「离线恢复点」，输入校验码，用系统选择器导入包。校验通过后，从独立保存的位置选择恢复密钥。可以搜索路径、按类型筛选，以及预览短文本、图片和系统解码器支持的音视频。媒体以认证区间读取，可拖动播放进度。

包内始终携带这个点的完整加密清单。可以重复传 `--asset ASSET_UUID` 仅保留所选文件的密文，或传 `--metadata-only` 只带目录。解锁后仍显示完整目录，缺件会标为未缓存。可用 `pfs-restore check-offline-bundle /path/to/point.pfsbundle TRUST_CODE` 在另一台设备上独立验包。

手机只固定一个加密包，单包最多 256 MiB，清单最多 8 MiB，索引最多 20,000 条路径。导入后预留至少 32 MiB 应用可用磁盘空间。新包不会替换旧包，需明确「释放缓存」后再导入。后台、手动锁定和进程重启后都要重新选择恢复密钥。应用不会把解密内容或恢复密钥另存到磁盘，也不会更改选择器中的源文件。

## 已运行的验证

```sh
python3 scripts/check-android.py --serial emulator-5554 --media
python3 scripts/check-android.py --serial emulator-5554 --offline-only --keep-installed
```

脚本针对专用英文 Android 15 模拟器，写入合成样本到 Documents 和 Pictures 下的测试目录，并改变该安装的测试权限。须使用没有其他照片的模拟器。可加 `--keep-installed` 复用测试安装。

- Android 15 ARM64 Google APIs 镜像 AE3A.240806.043，4 KiB 页。真实 SAF 选择器、只读持久授权、中文子目录、三页与筛选、切到后台再返回、进程重启、撤回 SAF 授权均通过。63 个源文件前后摘要相同。
- 同一镜像中的系统照片选择器只授权两张合成照片中的一张。列表、进程重启和系统权限报告均符合预期。撤销部分权限后冷启动无旧记录。两张源图片摘要未变。
- 同一 ARM64 模拟器通过残留半包清理、256 MiB 限额拒绝、错误校验码、篡改密文拒绝、仅目录包缺件提示、飞行模式导入、错密钥和分页搜索。PNG、文本、WAV 跳转和播放均通过。应用到后台、重启和手动锁定后需重新解锁。明确释放后只清掉应用缓存，桌面源文件与手机导入样本的 SHA-256 均不变。
- 此次离线预览调试包 3,628,701 字节，SHA-256 为 `4689ed51fc4e55d70a4e9eb1117c999f6297adf7703a7f6eafbb4f19a8aab869`。通过 APK v2 签名验证。ARM64 与 x86_64 的 APK 条目和 ELF 装载段均通过 16 KiB 对齐检查。
- M0 预览在 Apple Silicon macOS 宿主的 320×640 / 160 dpi 模拟器上，撤权后空列表的五次冷启动 `am start -W` 首次显示用时为 302、237、233、245、263 毫秒，中位数 245 毫秒。显示后立即采样 PSS 为 39,435–39,773 KiB，未测峰值。

尚未验证实体设备、x86_64 模拟器运行和 16 KiB 页设备运行。此包尚无 M1 云端直读、M2 导入与后台续传、对外 DocumentsProvider 或 CloudMediaProvider。授权测试只覆盖 M01 中与本机只读相关的部分。
