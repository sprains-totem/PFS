# Desktop Tauri v2 Shell (`apps/desktop/src-tauri`)

本目录是 **个人数据空间 (TDD v2.5)** 的 Tauri v2 桌面壳骨架（ADR 0001）。

- **刻意未加入根 `Cargo.toml`**：确保无图形环境的 Linux CI、`core/*`、`apps/worker` 和 `apps/recovery-cli` 构建不依赖 GTK / WebKitGTK。
- **最小权限能力清单**：见 [capabilities/default.json](capabilities/default.json)，仅开放主窗口核心控制权限，不开放任意 shell 或无限制文件系统写入。
- **前端构建入口**：[tauri.conf.json](tauri.conf.json) 指向 `../ui`（Vite + React 18 + TypeScript）。
- **独立预览前端**：

```bash
cd apps/desktop/ui
npm install
npm run dev
```

当需要接入真实 `pfs-sdk` 时：
1. 在 `Cargo.toml` 取消 `pfs-sdk` 依赖注释。
2. 将 `src/lib.rs` 中 `pfs_invoke_contract`（或细化后的 `#[tauri::command]` 函数）连接到 `pfs-sdk` 公开接口（所有写操作严格保留 `preview -> local_acceptance -> terminal receipt` 语义）。
3. 在具备 WebView 系统库的桌面平台执行 `cargo tauri dev` 或 `cargo tauri build`。
