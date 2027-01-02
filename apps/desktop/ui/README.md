# Personal Data Space — Desktop UI (`apps/desktop/ui`)

基于 **React 18 + TypeScript + Vite + Tauri v2 IPC** 的桌面端界面（严格对齐 `docs/tdd/个人数据空间-TDD-v2.5.md` 与 ADR 0001）。

## 本地运行与构建

```bash
cd apps/desktop/ui
npm install
npm run typecheck   # tsc --noEmit
npm run build       # tsc --noEmit && vite build
npm run dev         # http://localhost:5173 (浏览器下自动回退内置模拟数据预览)
```

## 核心架构

- `src/ipc/types.ts`：与 `core/model`、`core/facets`、`storage/contract`、`contracts/command-schemas-v2.json` 对齐的强类型契约。
- `src/ipc/client.ts`：类型化 Tauri v2 `pfs-sdk` IPC 适配器；在非 Tauri 环境或壳层尚未链接 `pfs-sdk` 时透明回退至可交互的本地模拟状态（界面左下角明确标注运行模式）。
- `src/styles/tokens.css` & `global.css`：支持亮色/暗色主题切换与清晰中文排版的 Vanilla CSS 设计系统。
- 核心视图：空间浏览（原始位置 / 按属性浏览 / 我的集合 / 常用智能规则 / 相册 / 收件箱 / 回收站）、多维分面换序与独立未知值桶、详情检查器（回答「原件在哪里 / 为什么出现 / 从这里移除会发生什么」及双向链接面板）、去重与容量账（实时计算 `W` / `C` / `可替代数 = min(C, max(0, W-1))`，备份不抵扣）、硬链接编辑分裂处理面板、命令预览→提交→回执与状态徽章、多层历史时间线恢复预览弹窗、存储插件/实例能力矩阵与降级告警。
