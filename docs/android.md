# Android 本机浏览、HTTPS 直读与离线恢复点

用 JDK 17、Gradle 8.12.1、Android SDK 35、NDK 27.2.12479018 和 Rust stable 构建。macOS 或 Linux 可以独立构建，无需 macOS 应用、SQLite、Worker 或云账号。

```sh
rustup target add aarch64-linux-android x86_64-linux-android
export ANDROID_HOME=/path/to/android-sdk
./scripts/build-android.sh debug
```

安装包放在 `dist/PFS-Android-debug.apk`，以调试证书签名，最低 Android 8.0。发布候选包使用下面的命令，生成未签名的 `dist/PFS-Android-unsigned.apk`，必须在发布流程中用受控密钥签名。

```sh
./scripts/build-android.sh release
scripts/verify-android-apk.sh release apps/mobile/android/app/build/outputs/apk/release/app-release-unsigned.apk
```

两种构建都会生成 arm64-v8a 和 x86_64 原生库，并自动检查 APK 的双 ABI、16 KiB ELF 加载段、清单属性和对应签名状态。第二条命令可单独复查未签名包。`release` 构建包含 Android Gradle Plugin 的 `lintVital` 检查。应用版本名为 `0.1.0-preview.1`，版本号为 3。签名、应用商店上传和实体设备兼容性仍需由发布方在自己的密钥环境完成。

点击「选择文件夹」可授予一个目录的持久只读访问。点击「照片与视频」使用 MediaStore。Android 14 及以上可只授权选中的照片或视频。应用仅查询系统允许的范围。列表每页 30 项，文件名与类型可筛选，普通文件由设备已有应用打开。断开文件夹释放本应用的持久授权，源文件保留。

本机浏览不联网。应用没有源写权限或后台采集任务。仅保存选择的文件夹授权标识和上次来源类型。文件名、媒体元数据和分页结果存在内存中。离开前台清空列表并取消查询，返回时重新检查权限。拒权和缩小权限不会生成删除记录。每次枚举最多 20,000 项，原生索引文本另设 16 MiB 预算。超出时提示选择更小范围。查询取消会通知系统提供方，过期结果不会回填。尚未用可控慢提供方验证取消延迟。

## 直接读取已发布的 HTTPS 恢复点

在可信电脑上，选择已有发布记录中的点 UUID，按[存储配置](storage.md)提供对应实例的读取权限并导出描述。

```sh
pfs-storage --binding target.json online-pin "$KEY" "$POINT" point-online.json
```

单机角色管理的库需附 `--recovery-pin "$PIN"`。读取独立副本可用 `--replica-plan "$PLAN"` 绑定可信副本计划。命令核验库头与加密清单，输出描述的 SHA-256 校验码。描述文件包含服务器地址、点 UUID 和摘要，仍应妥善保管。它没有存储凭据或恢复密钥。请从可信电脑单独取得校验码，分别传输描述和密钥。

1. 手机上点「云端直读」，输入校验码并选择描述。核对屏幕上的服务地址。
2. 选择独立保存的恢复密钥。填入仅有读取权限的 WebDAV 用户名和密码，或 S3 访问密钥 ID 和秘密访问密钥。公开可读的测试实例可留空。S3 临时会话令牌尚未支持。
3. 连接后可按路径、类型搜索并分页浏览。可预览文本、图片和系统解码器支持的音视频。桌面与 Worker 可关闭。当前按固定点读取，未提供远端时间线发现、自动切换版本或写回。

应用要求 Android 信任的 HTTPS 证书，拒绝明文连接和重定向。读取对象时要求强 ETag，并逐次校验 `If-Match`、响应 ETag、精确 `Content-Range`、长度和数据块认证。若服务忽略区间或缺少强 ETag，可在连接前明确允许整件回退。每次解锁累计最多 8 MiB 整件密文，失败尝试也占预算。请求的区间、库头、清单和网络开销另计。回退对象先核对完整密文摘要，再解密请求的内容。播放读流量受系统解码器预读影响。

云端会话不把描述、凭据、恢复密钥或预览写入磁盘。手动锁定、离开前台或进程退出后需要重新解锁。断网时可从主页面进入已独立导入的离线包，直读会话不会把文件自动固定到手机。

在云端目录中长按文件，或打开文本、图片、音视频预览后选择「离线保留」，可以明确下载一个文件的完整加密对象。应用同时保存恢复点的加密目录，校验整个对象后才提交到应用私有缓存。每台设备只保留一个缓存位置，已有缓存必须先确认「释放缓存」。下载过程支持取消、后台锁定和进程中断，临时文件不会被当作固定缓存。断网重启后仍需单独选择恢复密钥，目录中未保留的文件会显示为未缓存。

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
python3 scripts/check-android-https.py --serial emulator-5554 --minio /path/to/verified/minio
```

脚本针对专用英文 Android 15 模拟器，写入合成样本到 Documents 和 Pictures 下的测试目录，并改变该安装的测试权限。须使用没有其他照片的模拟器。可加 `--keep-installed` 复用测试安装。

- Android 15 ARM64 Google APIs 镜像 AE3A.240806.043，4 KiB 页。真实 SAF 选择器、只读持久授权、中文子目录、三页与筛选、切到后台再返回、进程重启、撤回 SAF 授权均通过。63 个源文件前后摘要相同。
- 同一镜像中的系统照片选择器只授权两张合成照片中的一张。列表、进程重启和系统权限报告均符合预期。撤销部分权限后冷启动无旧记录。两张源图片摘要未变。
- 同一 ARM64 模拟器通过残留半包清理、256 MiB 限额拒绝、错误校验码、篡改密文拒绝、仅目录包缺件提示、飞行模式导入、错密钥和分页搜索。PNG、文本、WAV 跳转和播放均通过。应用到后台、重启和手动锁定后需重新解锁。明确释放后只清掉应用缓存，桌面源文件与手机导入样本的 SHA-256 均不变。
- 同一镜像直读 MinIO RELEASE.2025-04-22T22-12-26Z 与 WsgiDAV 4.3.3。两者分别通过库头与清单校验、分页、文本、PNG、WAV 跳转和播放。每种后端的相同样本共 21 次已核验的对象 `206` GET，密文响应体合计 2,352,352 字节，含解码器预读。联调使用本机 HTTPS 桥和仅信任回环测试 CA 的独立安装包，常规包拒绝该证书。桥注入撤权、错误区间、重定向与忽略 Range。WebDAV 另测可选整件回退、篡改拒绝和超限拒绝。断开转发、切至后台与进程重启均实测。
- S3、WebDAV 均通过预览内「离线保留」测试。移除网络转发、冷启动并用独立密钥解锁后，35 个文件中只有选定文本可读，未缓存的图片有缺件提示。最后明确释放缓存。
- 预览版调试包通过 APK v2 签名检查，未签名包通过标准 Gradle `lintVitalRelease` 和未签名状态检查。两个包均通过清单属性、双 ABI、16 KiB ZIP 和 ELF 加载段对齐检查。下载时以对应 GitHub Release 中的 `SHA256SUMS` 为准，各构建环境生成的调试证书可能不同。
- M0 预览在 Apple Silicon macOS 宿主的 320×640 / 160 dpi 模拟器上，撤权后空列表的五次冷启动 `am start -W` 首次显示用时为 302、237、233、245、263 毫秒，中位数 245 毫秒。显示后立即采样 PSS 为 39,435–39,773 KiB，未测峰值。

尚未验证实体设备、x86_64 模拟器运行、16 KiB 页设备运行、商业云、蜂窝网络或峰值内存与电量。尚无 M2 导入与后台续传、对外 DocumentsProvider 或 CloudMediaProvider。授权测试只覆盖 M01 中与本机只读相关的部分。
