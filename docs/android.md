# Android 本机只读预览

用 JDK 17、Gradle 8.12.1、Android SDK 35、NDK 27.2.12479018 和 Rust stable 构建。macOS 或 Linux 可以独立构建，无需 macOS 应用、SQLite、Worker 或云账号。

```sh
rustup target add aarch64-linux-android x86_64-linux-android
export ANDROID_HOME=/path/to/android-sdk
./scripts/build-android.sh
```

安装包放在 `dist/PFS-Android-debug.apk`，以调试证书签名，最低 Android 8.0。点击「选择文件夹」可授予一个目录的持久只读访问。点击「照片与视频」使用 MediaStore。Android 14 及以上可只授权选中的照片或视频。应用仅查询系统允许的范围。列表每页 30 项，文件名与类型可筛选，普通文件由设备已有应用打开。断开文件夹释放本应用的持久授权，源文件保留。

应用没有网络权限、源写权限或后台采集任务。仅保存选择的文件夹授权标识和上次来源类型。文件名、媒体元数据和分页结果存在内存中。离开前台清空列表并取消查询，返回时重新检查权限。拒权和缩小权限不会生成删除记录。每次枚举最多 20,000 项，原生索引文本另设 16 MiB 预算。超出时提示选择更小范围。查询取消会通知系统提供方，过期结果不会回填。尚未用可控慢提供方验证取消延迟。

## 已运行的验证

```sh
python3 scripts/check-android.py --serial emulator-5554 --media
```

脚本针对专用英文 Android 15 模拟器，写入合成样本到 Documents 和 Pictures 下的测试目录，并改变该安装的测试权限。须使用没有其他照片的模拟器。可加 `--keep-installed` 复用测试安装。

- Android 15 ARM64 Google APIs 镜像 AE3A.240806.043，4 KiB 页。真实 SAF 选择器、只读持久授权、中文子目录、三页与筛选、切到后台再返回、进程重启、撤回 SAF 授权均通过。63 个源文件前后摘要相同。
- 同一镜像中的系统照片选择器只授权两张合成照片中的一张。列表、进程重启和系统权限报告均符合预期。撤销部分权限后冷启动无旧记录。两张源图片摘要未变。
- 调试包 1,919,733 字节，SHA-256 为 `112932567a207361555139ee2d557ed99965dc1c00645009be7c3443badf27f5`。通过 APK v2 签名验证。ARM64 与 x86_64 的 APK 条目和 ELF 装载段均通过 16 KiB 对齐检查。
- Apple Silicon macOS 宿主，320×640 / 160 dpi 模拟器。撤权后空列表的五次冷启动 `am start -W` 首次显示用时为 302、237、233、245、263 毫秒，中位数 245 毫秒。显示后立即采样 PSS 为 39,435–39,773 KiB，未测峰值。

尚未验证实体设备、x86_64 模拟器运行和 16 KiB 页设备运行。此包尚无 M1 云端直读、M2 导入与后台续传、对外 DocumentsProvider 或 CloudMediaProvider。授权测试只覆盖 M01 中与本机只读相关的部分。
