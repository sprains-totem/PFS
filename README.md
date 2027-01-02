# PFS — 个人数据空间 (Personal Data Space)

基于 [TDD v2.5](docs/tdd/个人数据空间-TDD-v2.5.md) 的全新重写实现。

> 关掉软件以后，已经归档到本地的明文文件和真实目录仍能用系统文件管理器打开。软件负责查找、增量整理和保留恢复路径。

## 设计选型与决策

参见 [ADR 0001](docs/adr/0001-architecture-and-decisions.md) 与 [ADR 0002](docs/adr/0002-archive-status.md)：
- **Core SDK**：Rust 2021 + SQLite/FTS5（`rusqlite` bundled）+ 纯 Rust 加密库（兼容 `rclone crypt` 文件体分块格式 + XChaCha20-Poly1305 清单/事件 + HMAC-SHA256 仓库私有 `blob_id`）。
- **Desktop**：Tauri v2 + React 18 / TypeScript / Vite UI（`apps/desktop/src-tauri/` + `apps/desktop/ui/`）+ `apps/desktop` CLI/Backend（`pfs-desktop`，19 个子命令）。
- **Mobile**：Android 原生 Kotlin + Jetpack Compose + UniFFI/C ABI 绑定（`apps/mobile/android/`，首期定位：直读 + 只读授权采集 + 待发布排队客户端，不承担独立建仓/硬链整理/发布者/远程 GC 职责）。
- **Worker**：独立无界面 Rust 二进制 `apps/worker`（单机写队列锁 `W01` + 非发布者拒绝 + 显式手动 `epoch` 交接）。
- **Recovery CLI**：独立最小依赖 Rust 二进制 `apps/recovery-cli`（仅启用 `pfs-sdk` 的 `vault` + `backup` 特性，无 filing/publisher/GUI；缺件或损坏默认非零退出码 `2`，除非显式 `--allow-partial`）。
- **首期官方存储插件**：内置 `local` 参考实现、`s3` 兼容对象存储、`webdav`（均随宿主静态构建，无动态插件市场）。

## 仓库结构（对齐 TDD v2.5 §6.2）

- `core/` — `model`, `platform`（Linux/macOS/Windows/Android 文件身份、ACL/xattr/SDDL D15 检查、系统回收站、密钥存储、动态 12 项能力、`inotify` 溢流感知监听）, `catalog`（含流式导出 `export_managed_catalog_writer`）, `facets`, `analyzers`（JPEG/EXIF/PNG/GIF/WebP/MP4/WAV/PDF 头部解析、文档全文提取与 sidecar 协议）, `query`（含 `sql_pushdown.rs`）, `vault`, `commands`, `sync`（含 HMAC 签名 GC 证明）, `transfer`（含 `execute_source_release`）
- `storage/` — `contract`, `registry`, `conformance`（含故障注入模拟适配器）
- `plugins/` — `local`, `s3`, `webdav`
- `sdk/`
  - `pfs-sdk`（支持 `base` / `vault` / `filing` / `publisher` / `backup` / `full` 特性裁剪，及 `examples/pfs_bench.rs` 基准）
  - `pfs-sdk-jni`（Android JNI 桥接 `libpfs_sdk_ffi.so`，严格仅启用 `vault` 特性，符合 `SDK01`）
  - `bindings`（`pfs.udl`, `pfs_sdk.h`, JSON envelope FFI 边界，匹配 Android `UniFFiPfsCoreBridge.kt`）
- `apps/`
  - `desktop/`（`pfs-desktop` CLI/Backend + `src-tauri/` Tauri v2 壳 + `ui/` React 前端）
  - `worker/`（`pfs-worker` 无界面守护/发布/校验/GC 工具）
  - `recovery-cli/`（`pfs-recovery-cli` 最小恢复与清点工具）
  - `mobile/android/`（Gradle Kotlin DSL + Compose + M01–M03 JUnit 测试）
- `contracts/` — DDL v2.5（`schema/ddl-v2.5.sql`）、字段注册表、命令 schema、兼容矩阵、仓库格式规范
- `fixtures/` — 黄金加密向量（`vectors/crypto-vectors-v1.json`）、合成规模基准规范（`vectors/synthetic-catalog-spec.json`）与回归样本
- `docs/` — TDD v2.5、ADR 记录与性能基准报告（[`docs/perf/benchmark-v2.5.md`](docs/perf/benchmark-v2.5.md)）
- `platforms/` — 平台能力矩阵及原生适配（`macos/fileprovider/` Swift `NSFileProviderReplicatedExtension`、`windows/cfapi/` 实验性 CfAPI 独立 crate）
- `analyzers/` — 外部分析器协议文档
- `.github/workflows/tdd25-release.yml` — 隔离的多平台 CI/Release 工作流（仅触发于 `feat/tdd-v2.5-rewrite` 和 `v2.5.*` 标签，不干扰其他分支/发布）

## 构建与测试命令

```bash
# 1. Rust 全工作区测试（18 个 crate）
cargo test --workspace
cargo check --workspace --all-targets
cargo build --package pfs-desktop --package pfs-worker --package pfs-recovery-cli

# 2. SDK 特性裁剪校验（SDK01）
cargo check -p pfs-sdk --no-default-features --features base
cargo check -p pfs-sdk --no-default-features --features vault
cargo check -p pfs-sdk --no-default-features --features vault,backup
cargo check -p pfs-sdk --no-default-features --features filing
cargo check -p pfs-sdk --no-default-features --features publisher
cargo check -p pfs-sdk --no-default-features --features full

# 3. C ABI 头文件语法校验
gcc -std=c99 -Wall -Wextra -Werror -fsyntax-only sdk/bindings/pfs_sdk.h

# 4. Desktop UI 构建与类型检查
npm --prefix apps/desktop/ui install
npm --prefix apps/desktop/ui run build

# 5. Android 单元测试（需 JDK/Android SDK 环境）
cd apps/mobile/android && gradle testDebugUnitTest --no-daemon

# 6. 可复现性能基准（--release，seed=20261227）
cargo run --release -p pfs-sdk --example pfs_bench -- --tier 10000
cargo run --release -p pfs-sdk --example pfs_bench -- --tier 50000 --skip-io
cargo run --release -p pfs-sdk --example pfs_bench -- --tier 200000 --skip-io
```

## 已验证结果摘要

- **Rust workspace (`cargo test --workspace`)**：**57/57 通过，0 失败**（37 个测试/文档测试套，覆盖 18 个 crate；黄金向量 `golden_crypto_vectors_v1_match_libsodium` 与独立 OpenSSL/libsodium 字节级一致）。
- **SDK 特性隔离 (`SDK01`)**：`base` / `vault` / `vault,backup` / `filing` / `publisher` / `full` 全部通过编译；`pfs-recovery-cli` 仅依赖 `vault` + `backup`。
- **C ABI (`sdk/bindings/pfs_sdk.h`)**：`gcc -std=c99 -Wall -Wextra -Werror -fsyntax-only` 通过。
- **Desktop UI (`apps/desktop/ui`)**：`npm ci && npm run build`（`tsc --noEmit && vite build`）通过。
- **Tauri v2 原生桌面壳 (`apps/desktop/src-tauri`)**：已实连 `pfs-sdk`（`SdkState` + `workspace.open` + `dispatch_json`），在 Ubuntu 24.04 + WebKitGTK 4.1 / GTK 3 环境下 `cargo check && cargo build` 通过（产物 `target/debug/pfs-desktop-tauri`，254 MB，0 错误）。
- **真实 S3 服务端联调（`ghcr.io/versity/versitygw:latest`）**：`cargo test -p pfs-sdk --test live_backends live_s3_end_to_end -- --ignored` 通过（2.23s），覆盖 `probe`、`CreateNewOnly` 冲突拒绝、200 KiB 加密上传/完整解密/跨块 HTTP 206 Range 解密、`ListObjectsV2` 分页、5 MiB+ 多段上传，以及未开启版本控制时 `safe_for_gc: false`。
- **真实 WebDAV 服务端联调（`bytemark/webdav` Apache `mod_dav`）**：`cargo test -p pfs-sdk --test live_backends live_webdav_end_to_end -- --ignored` 通过（1.88s）。联调发现并修复了 4 个真实互操作问题：嵌套 `PUT` 前自动 `MKCOL`、`PUT 201` 缺 `ETag` 时回退 `HEAD` 并准确识别弱 ETag、`MKCOL` 与 `PROPFIND` 统一补尾斜杠 `/` 防止 Apache 301 重定向导致 `ureq` 掉鉴权。
- **Android (`apps/mobile/android`)**：`gradle testDebugUnitTest --no-daemon` **11/11 通过**（`M01` 5/5、`M02` 3/3、`M03` 3/3）。
- **性能基准（[`docs/perf/benchmark-v2.5.md`](docs/perf/benchmark-v2.5.md)，`--release`，4 核 Xeon 8581C / Linux 6.18 / SQLite 3.46.0）**：
  - 200k 资产分页 `asset_id asc`：`963.02 → 0.75 ms`（**1,280.9x**）
  - 200k 三值逻辑 `NOT(reimbursed=true)`：`97.29 → 1.26 ms`（**77.4x**）
  - 200k 分面 `core.kind`：`483.00 → 10.38 ms`（**46.5x**）
  - 200k 外层 `Local` scope + `OR`：`331.99 → 8.29 ms`（**40.0x**）
  - 200k 过滤分页（`Managed` img/vid + place + 2026）：`853.85 → 28.89 ms`（**29.6x**）
  - 200k `when desc` 首页：`1,799.97 → 749.75 ms`（**2.4x**；页 2 `1,871.90 → 693.98 ms`，**2.7x**）
  - 200k `core.year` / `photo.place`（21 桶精确计数）：`695.89 → 248.65 ms`（**2.8x**）、`600.31 → 154.07 ms`（**3.9x**）
  - 200k 峰值 RSS (`VmHWM`)：`707.90 → 337.61 MB`（**2.10x 降低**）；权衡：DB 体积 `324.93 → 368.48 MB`（`+13.4%`），批量入库 `19,453 assets/s`
  - Dedup 首轮（1,100 次全量哈希）：`5,357.14 → 58.59 ms`（**91.4x**）；增量重扫：`225.05 → 45.35 ms`（**4.96x**）
  - Vault 16 MiB 流式加解密：`300.2/354.6 → 316.8/411.9 MB/s`（**+6% / +16%**）

## 尚未在真实环境验证的边界

- **Tauri 原生窗口 GUI 交互**（已完成 Ubuntu 24.04 WebKitGTK 4.1 / GTK 3 完整编译与链接；无桌面显示器环境未做人工点击验证）。
- **Android 真机运行时**（MediaStore/SAF 系统权限弹窗、WorkManager 后台调度与真实 `libpfs_sdk_ffi.so` 加载；当前通过 JUnit 单元测试验证逻辑边界）。
- **macOS FileProvider / Keychain** 与 **Windows CfAPI / ACL** 平台原生集成。

## 当前分支状态

- `main` 保持在初始提交 `5a0379f`（仅包含 `LICENSE`）。
- 所有 TDD v2.5 重写代码均在独立分支 `feat/tdd-v2.5-rewrite` 上开发与提交。
