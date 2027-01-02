import React, { useEffect, useMemo, useState } from 'react';
import {
  Clock,
  CopyCheck,
  Database,
  FileCode2,
  FolderClosed,
  GitFork,
  History,
  Image,
  Inbox,
  Layers,
  LayoutGrid,
  List,
  ListFilter,
  Moon,
  Search,
  Sparkles,
  Sun,
  Trash2,
} from 'lucide-react';
import {
  dispatchSplitResolution,
  loadWorkspaceSnapshot,
  probeRuntimeStatus,
  probeStorageInstance,
} from './ipc/client';
import {
  AssetRecord,
  CommandPreviewInput,
  CommandReceiptRecord,
  FacetDimensionKey,
  FacetSelection,
  HistoryLayer,
  NavSection,
  RuntimeStatus,
  SpaceSection,
  SplitResolutionDecision,
  ThemeMode,
  ViewLayout,
  WorkspaceSnapshot,
} from './ipc/types';
import { AssetInspector } from './components/AssetInspector';
import { CommandPreviewModal } from './components/CommandPreviewModal';
import { HistoryRestoreModal } from './components/HistoryRestoreModal';
import { SpaceBrowserView } from './views/SpaceBrowserView';
import { DedupView } from './views/DedupView';
import { SplitsView } from './views/SplitsView';
import { ReceiptsView } from './views/ReceiptsView';
import { StorageView } from './views/StorageView';

const SPACE_NAV: { id: SpaceSection; label: string; icon: React.ReactNode; subtitle: string }[] = [
  { id: 'origin', label: '原始位置', icon: <FolderClosed size={15} />, subtitle: '保留已有目录与导入来源，原位只读扫描' },
  { id: 'facets', label: '按属性浏览', icon: <ListFilter size={15} />, subtitle: '根据当前结果生成下一层，支持换序与独立未知分组' },
  { id: 'collections', label: '我的集合', icon: <Layers size={15} />, subtitle: '手动成员关系；移除只解除成员，不删文件' },
  { id: 'views', label: '常用智能规则', icon: <Sparkles size={15} />, subtitle: '保存的类型化 AST 动态查询，不存 SQL' },
  { id: 'albums', label: '相册', icon: <Image size={15} />, subtitle: '复用同一批文件，换成时间线与可选折叠视图' },
  { id: 'inbox', label: '收件箱', icon: <Inbox size={15} />, subtitle: '有意识地导入新内容，按 import_id 幂等回执' },
  { id: 'trash', label: '回收站', icon: <Trash2 size={15} />, subtitle: '仅托管文件的逻辑删除，独立备份不受普通 GC 影响' },
];

const GOV_NAV: { id: Exclude<NavSection, SpaceSection>; label: string; icon: React.ReactNode; subtitle: string }[] = [
  { id: 'dedup', label: '去重与容量账', icon: <CopyCheck size={15} />, subtitle: '硬链接先归并，备份排除于 W / C 之外' },
  { id: 'splits', label: '编辑分裂处理', icon: <GitFork size={15} />, subtitle: '硬链接替换保存分裂检测与显式决议 (§8.5)' },
  { id: 'receipts', label: '命令与回执', icon: <FileCode2 size={15} />, subtitle: '本地受理与发布者终态严格分离 (§8.1)' },
  { id: 'storage', label: '存储插件与能力', icon: <Database size={15} />, subtitle: 'local / s3 / webdav 实测能力矩阵与降级告警 (§7.4)' },
];

function isSpaceSection(s: NavSection): s is SpaceSection {
  return SPACE_NAV.some((n) => n.id === s);
}

function getInitialTheme(): ThemeMode {
  if (typeof window === 'undefined') return 'light';
  const saved = window.localStorage.getItem('pfs-desktop-theme');
  if (saved === 'light' || saved === 'dark') return saved;
  return window.matchMedia?.('(prefers-color-scheme: dark)').matches ? 'dark' : 'light';
}

export const App: React.FC = () => {
  const [theme, setTheme] = useState<ThemeMode>(getInitialTheme);
  const [runtime, setRuntime] = useState<RuntimeStatus | null>(null);
  const [snapshot, setSnapshot] = useState<WorkspaceSnapshot | null>(null);

  const [section, setSection] = useState<NavSection>('facets');
  const [layout, setLayout] = useState<ViewLayout>('grid');
  const [searchQuery, setSearchQuery] = useState('');
  const [selectedAssetId, setSelectedAssetId] = useState<string | null>('ast-hangzhou-photo-01');

  const [activeOriginRootId, setActiveOriginRootId] = useState<string | null>(null);
  const [activeCollectionId, setActiveCollectionId] = useState<string>('col-hangzhou');
  const [activeViewId, setActiveViewId] = useState<string>('view-hangzhou-family');
  const [collapseDupesInAlbum, setCollapseDupesInAlbum] = useState<boolean>(false);

  // Start with a multi-dim path showcasing Hangzhou + order invariance (§3.2)
  const [facetSelections, setFacetSelections] = useState<FacetSelection[]>([
    { dimension: 'photo.place', value: '杭州', label: '杭州', is_unknown: false },
  ]);
  const [facetActiveDim, setFacetActiveDim] = useState<FacetDimensionKey>('person.id');

  const [historyModalAssetId, setHistoryModalAssetId] = useState<string | null>(null);
  const [commandPreview, setCommandPreview] = useState<CommandPreviewInput | null>(null);
  const [toast, setToast] = useState<string | null>(null);

  useEffect(() => {
    document.documentElement.setAttribute('data-theme', theme);
    window.localStorage.setItem('pfs-desktop-theme', theme);
  }, [theme]);

  useEffect(() => {
    let active = true;
    Promise.all([probeRuntimeStatus(), loadWorkspaceSnapshot()]).then(([rt, snap]) => {
      if (!active) return;
      setRuntime(rt);
      setSnapshot(snap);
    });
    return () => {
      active = false;
    };
  }, []);

  const showToast = (msg: string) => {
    setToast(msg);
    window.setTimeout(() => {
      setToast((prev) => (prev === msg ? null : prev));
    }, 3200);
  };

  const selectedAsset = useMemo(
    () => snapshot?.assets.find((a) => a.asset_id === selectedAssetId) ?? null,
    [snapshot, selectedAssetId]
  );

  const pendingReceiptsCount = useMemo(
    () =>
      snapshot?.receipts.filter(
        (r) =>
          r.state === 'pending_publish' ||
          r.state === 'accepted_local' ||
          r.state === 'needs_review' ||
          r.state === 'conflict'
      ).length ?? 0,
    [snapshot]
  );

  const unresolvedSplitsCount = useMemo(
    () => snapshot?.link_splits.filter((s) => s.state === 'pending_review').length ?? 0,
    [snapshot]
  );

  if (!snapshot) {
    return (
      <div
        style={{
          height: '100vh',
          display: 'flex',
          alignItems: 'center',
          justifyContent: 'center',
          color: 'var(--text-secondary)',
          fontSize: 13,
        }}
      >
        正在载入个人数据空间…
      </div>
    );
  }

  const activeNavMeta =
    SPACE_NAV.find((n) => n.id === section) ??
    GOV_NAV.find((n) => n.id === section) ??
    SPACE_NAV[0];

  const handleCompleteReceipt = (receipt: CommandReceiptRecord, isFinal: boolean) => {
    setSnapshot((prev) => {
      if (!prev) return prev;
      const existingIdx = prev.receipts.findIndex((r) => r.op_id === receipt.op_id);
      const receipts =
        existingIdx >= 0
          ? prev.receipts.map((r, i) => (i === existingIdx ? receipt : r))
          : [receipt, ...prev.receipts];

      let nextSeq = prev.anchor.seq;
      if (isFinal && receipt.seq !== null && receipt.seq > nextSeq) {
        nextSeq = receipt.seq;
      }

      // Apply lightweight stateful feedback for demo interactions
      let assets = prev.assets;
      if (isFinal && receipt.state === 'committed_remote' && receipt.asset_id) {
        if (receipt.kind === 'entry.rename' && typeof receipt.command_json.payload.name === 'string') {
          const newName = receipt.command_json.payload.name;
          assets = assets.map((a) =>
            a.asset_id === receipt.asset_id
              ? {
                  ...a,
                  display_name: newName,
                  operation_state: 'committed_remote',
                  entries: a.entries.map((e, i) =>
                    i === 0 ? { ...e, name: newName, name_rev: e.name_rev + 1 } : e
                  ),
                }
              : a
          );
        } else if (receipt.kind === 'asset.trash') {
          assets = assets.map((a) =>
            a.asset_id === receipt.asset_id
              ? { ...a, lifecycle: 'trashed', trashed_at: receipt.created_at }
              : a
          );
        } else if (receipt.kind === 'asset.restore') {
          assets = assets.map((a) =>
            a.asset_id === receipt.asset_id ? { ...a, lifecycle: 'active' } : a
          );
        } else if (receipt.kind === 'membership.remove' && typeof receipt.command_json.payload.collection_id === 'string') {
          const cid = receipt.command_json.payload.collection_id;
          assets = assets.map((a) =>
            a.asset_id === receipt.asset_id
              ? { ...a, collection_ids: a.collection_ids.filter((id) => id !== cid) }
              : a
          );
        }
      } else if (receipt.state === 'pending_publish' && receipt.asset_id) {
        assets = assets.map((a) =>
          a.asset_id === receipt.asset_id ? { ...a, operation_state: 'pending_publish' } : a
        );
      } else if (receipt.state === 'committed_local' && receipt.asset_id) {
        assets = assets.map((a) =>
          a.asset_id === receipt.asset_id ? { ...a, operation_state: 'committed_local' } : a
        );
      }

      return {
        ...prev,
        anchor: { ...prev.anchor, seq: nextSeq },
        receipts,
        assets,
      };
    });

    if (isFinal) {
      showToast(`已收到回执：${receipt.state} (${receipt.op_id})`);
    } else {
      showToast(`本地已受理：${receipt.state}（等待发布者终态）`);
    }
  };

  const handleRequestRemoveAction = (asset: AssetRecord) => {
    if (section === 'collections') {
      setCommandPreview({
        title: `从集合移除：${asset.display_name}`,
        kind: 'membership.remove',
        entity: 'collection_member',
        entity_id: `${activeCollectionId}:${asset.asset_id}`,
        asset_id: asset.asset_id,
        command_schema: 2,
        payload: { collection_id: activeCollectionId, asset_id: asset.asset_id },
        is_managed: asset.is_managed,
        scope_summary: `从此集合移除 1 项，不删除文件。`,
        affected_count: 1,
        consequence_text: '仅解除手动成员关系；原位/托管入口、历史版本与独立备份不受影响。',
      });
    } else if (section === 'trash') {
      setCommandPreview({
        title: `恢复托管资产：${asset.display_name}`,
        kind: 'asset.restore',
        entity: 'asset',
        entity_id: asset.asset_id,
        asset_id: asset.asset_id,
        command_schema: 2,
        payload: { asset_id: asset.asset_id },
        is_managed: true,
        scope_summary: '恢复文件到原 Entry（不覆盖冲突位置）。',
        affected_count: 1,
        consequence_text: '资产生命周期恢复为 active，重新出现在动态视图中。',
      });
    } else if (section === 'origin') {
      showToast('原位只读模式：停止索引不删除磁盘文件（预览演示）。');
    } else {
      setCommandPreview({
        title: `移到空间回收站：${asset.display_name}`,
        kind: 'asset.trash',
        entity: 'asset',
        entity_id: asset.asset_id,
        asset_id: asset.asset_id,
        command_schema: 2,
        payload: { asset_id: asset.asset_id },
        is_managed: true,
        scope_summary: `影响整个托管 Asset（共 ${asset.entries.length} 个已知入口）。`,
        affected_count: 1,
        consequence_text: '逻辑回收后所有结果视图隐藏该项；底层 Blob 保留恢复窗口，独立备份不受影响。',
      });
    }
  };

  const handleRequestRenamePreview = (asset: AssetRecord) => {
    const primary = asset.entries[0];
    setCommandPreview({
      title: `重命名托管入口 (v2)：${primary?.name ?? asset.display_name}`,
      kind: 'entry.rename',
      entity: 'entry',
      entity_id: primary?.entry_id ?? asset.asset_id,
      asset_id: asset.asset_id,
      command_schema: 2,
      expected_name_rev: primary?.name_rev ?? 0,
      payload: { name: primary?.name ?? asset.display_name },
      is_managed: asset.is_managed,
      scope_summary: '必须且仅携带 expected_name_rev（严禁携带 expected_parent_rev）。',
      affected_count: 1,
      consequence_text: '仅改变选中 Entry 的名称版本，不影响其他兄弟入口或资产身份。',
    });
  };

  const handleRequestConvertManaged = (asset: AssetRecord) => {
    setCommandPreview({
      title: `转为加密托管（显式复制）：${asset.display_name}`,
      kind: 'asset.import',
      entity: 'asset',
      entity_id: asset.asset_id,
      asset_id: asset.asset_id,
      command_schema: 2,
      payload: { import_id: `imp-conv-${asset.asset_id.slice(-4)}`, asset_id: asset.asset_id, mode: 'copy_keep_origin' },
      is_managed: true,
      scope_summary: '预览用量 → 固定源内容 → 远端回读 → 提交版本 → 确认成功。',
      affected_count: 1,
      consequence_text: '保留原 asset_id 与所有原位入口，不删除原件，不自动双向同步（§1.3）。',
    });
  };

  const handleTogglePinnedKeep = (groupId: string, recordId: string) => {
    setSnapshot((prev) => {
      if (!prev) return prev;
      return {
        ...prev,
        dedup_groups: prev.dedup_groups.map((g) =>
          g.group_id !== groupId
            ? g
            : {
                ...g,
                records: g.records.map((r) =>
                  r.record_id === recordId ? { ...r, is_pinned_keep: !r.is_pinned_keep } : r
                ),
              }
        ),
      };
    });
  };

  const handleToggleRoleBackup = (groupId: string, recordId: string) => {
    setSnapshot((prev) => {
      if (!prev) return prev;
      return {
        ...prev,
        dedup_groups: prev.dedup_groups.map((g) =>
          g.group_id !== groupId
            ? g
            : {
                ...g,
                records: g.records.map((r) =>
                  r.record_id === recordId
                    ? {
                        ...r,
                        role: r.role === 'independent_backup' ? 'working' : 'independent_backup',
                      }
                    : r
                ),
              }
        ),
      };
    });
  };

  const handleResolveSplit = async (
    splitId: string,
    decision: SplitResolutionDecision,
    selectedPaths: string[]
  ) => {
    await dispatchSplitResolution(splitId, decision, selectedPaths);
    setSnapshot((prev) => {
      if (!prev) return prev;
      return {
        ...prev,
        link_splits: prev.link_splits.map((s) =>
          s.split_id === splitId
            ? {
                ...s,
                decision,
                selected_paths: selectedPaths,
                state: decision === 'defer' ? 'pending_review' : 'resolved',
              }
            : s
        ),
      };
    });
    showToast(
      decision === 'defer'
        ? '已保持暂不决定状态，继续冻结自动改链与覆盖同步。'
        : `已记录分裂决议：${decision}（已写入操作审计）`
    );
  };

  const handleProbeStorage = async (instanceId: string) => {
    const target = snapshot.storage_instances.find((i) => i.instance_id === instanceId);
    if (!target) return;
    const patch = await probeStorageInstance(target);
    setSnapshot((prev) => {
      if (!prev) return prev;
      return {
        ...prev,
        storage_instances: prev.storage_instances.map((inst) =>
          inst.instance_id === instanceId ? { ...inst, ...patch } : inst
        ),
      };
    });
    showToast(`已完成实例 ${instanceId} 能力重新探测（有效能力取交集）。`);
  };

  const handleSaveAsRule = () => {
    showToast('已将当前分面条件生成动态 AST 规则草稿（示例预览）。');
  };

  const handleSaveAsCollection = () => {
    showToast('已将当前命中名单保存为手动集合草稿（固定入口不等于固定下载）。');
  };

  const handleCommitHistoryRestore = (params: {
    pointId: string;
    pointLabel: string;
    layers: HistoryLayer[];
    mode: 'new_directory' | 'in_place_with_guard' | 'export_plain_dir';
  }) => {
    setHistoryModalAssetId(null);
    setCommandPreview({
      title: `恢复历史层：${params.pointLabel}`,
      kind: 'history.restore',
      entity: 'history_point',
      entity_id: params.pointId,
      asset_id: historyModalAssetId ?? undefined,
      command_schema: 2,
      payload: {
        point_id: params.pointId,
        layers: params.layers,
        mode: params.mode,
      },
      is_managed: true,
      scope_summary: `恢复层：[${params.layers.join(', ')}] · 方式：${params.mode}`,
      affected_count: params.layers.length,
      consequence_text:
        params.mode === 'new_directory'
          ? '默认恢复到新位置，不触碰当前工作树；未还原项进入 §9.2 完整报告。'
          : params.mode === 'export_plain_dir'
            ? '按日期导出普通可读目录，绝不硬链接回历史库。'
            : '原位应用前将先创建当前保护点，再复核版本并写入新记录。',
    });
  };

  const showInspector = Boolean(selectedAsset && isSpaceSection(section));

  return (
    <div className={`app-shell ${showInspector ? 'has-inspector' : ''}`}>
      {/* Left Sidebar Navigation */}
      <aside className="sidebar" aria-label="主导航">
        <div className="sidebar-brand">
          <div className="brand-mark" aria-hidden="true">
            <Layers size={16} />
          </div>
          <div className="brand-text">
            <span className="brand-title">{snapshot.space_name}</span>
            <span className="brand-subtitle mono tabular">
              {snapshot.anchor.epoch} · #{snapshot.anchor.seq}
            </span>
          </div>
        </div>

        <nav className="sidebar-scroll">
          <div>
            <div className="nav-section-label">空间浏览</div>
            <div className="nav-list">
              {SPACE_NAV.map((item) => {
                const count =
                  item.id === 'inbox'
                    ? snapshot.assets.filter((a) => a.lifecycle === 'active' && a.inbox_import_id).length
                    : item.id === 'trash'
                      ? snapshot.assets.filter((a) => a.lifecycle === 'trashed').length
                      : item.id === 'collections'
                        ? snapshot.collections.length
                        : item.id === 'views'
                          ? snapshot.saved_views.length
                          : undefined;
                return (
                  <button
                    key={item.id}
                    type="button"
                    className={`nav-item ${section === item.id ? 'active' : ''}`}
                    onClick={() => {
                      setSection(item.id);
                      if (item.id === 'albums') setLayout('timeline');
                      else if (item.id === 'origin' || item.id === 'inbox' || item.id === 'trash') setLayout('list');
                    }}
                  >
                    <span className="nav-item-main">
                      {item.icon}
                      <span>{item.label}</span>
                    </span>
                    {count !== undefined && <span className="nav-badge">{count}</span>}
                  </button>
                );
              })}
            </div>
          </div>

          <div>
            <div className="nav-section-label">治理与保障</div>
            <div className="nav-list">
              {GOV_NAV.map((item) => {
                const badgeCount =
                  item.id === 'splits'
                    ? unresolvedSplitsCount
                    : item.id === 'receipts'
                      ? pendingReceiptsCount
                      : item.id === 'storage'
                        ? snapshot.storage_instances.length
                        : snapshot.dedup_groups.length;
                const badgeTone =
                  item.id === 'splits' && unresolvedSplitsCount > 0
                    ? 'warn'
                    : item.id === 'receipts' && pendingReceiptsCount > 0
                      ? 'danger'
                      : '';
                return (
                  <button
                    key={item.id}
                    type="button"
                    className={`nav-item ${section === item.id ? 'active' : ''}`}
                    onClick={() => setSection(item.id)}
                  >
                    <span className="nav-item-main">
                      {item.icon}
                      <span>{item.label}</span>
                    </span>
                    <span className={`nav-badge ${badgeTone}`}>{badgeCount}</span>
                  </button>
                );
              })}
            </div>
          </div>
        </nav>

        <div className="sidebar-footer">
          <div className="runtime-pill" title={runtime?.reason ?? ''}>
            <span style={{ display: 'inline-flex', alignItems: 'center', gap: 6, minWidth: 0 }}>
              <span className={`runtime-dot ${runtime?.mode === 'tauri-live' ? 'live' : ''}`} />
              <span style={{ overflow: 'hidden', textOverflow: 'ellipsis', whiteSpace: 'nowrap' }}>
                {runtime?.shellLabel ?? '正在检测运行时…'}
              </span>
            </span>
          </div>
          <div className="sidebar-footer-row">
            <button
              type="button"
              className="btn btn-sm"
              style={{ flex: 1 }}
              onClick={() => setTheme((t) => (t === 'light' ? 'dark' : 'light'))}
            >
              {theme === 'light' ? <Moon size={12} /> : <Sun size={12} />}
              <span>{theme === 'light' ? '切换暗色' : '切换亮色'}</span>
            </button>
            <button
              type="button"
              className="btn btn-sm"
              onClick={() => setHistoryModalAssetId(selectedAssetId ?? 'ast-contract-split-01')}
              title="打开多层历史时间线与恢复预览"
            >
              <History size={12} />
              <span>历史</span>
            </button>
          </div>
        </div>
      </aside>

      {/* Main Workspace Pane */}
      <main className="main-pane">
        <header className="topbar">
          <div className="topbar-title-group">
            <div className="topbar-title-row">
              <h1>{activeNavMeta.label}</h1>
              <span className="badge badge-neutral mono" style={{ fontSize: 10 }}>
                db v{runtime?.dbSchemaVersion ?? 25} · sdk v{runtime?.sdkApi ?? 1}
              </span>
            </div>
            <div className="topbar-subtitle">{activeNavMeta.subtitle}</div>
          </div>

          <div className="topbar-actions">
            {isSpaceSection(section) && (
              <>
                <div className="search-box">
                  <Search size={13} />
                  <input
                    type="search"
                    value={searchQuery}
                    onChange={(e) => setSearchQuery(e.target.value)}
                    placeholder="检索名称、地点、人物或标签…"
                    aria-label="检索资产"
                  />
                </div>
                <div className="segmented" role="group" aria-label="切换视图布局">
                  <button
                    type="button"
                    className={layout === 'list' ? 'active' : ''}
                    onClick={() => setLayout('list')}
                    title="列表视图"
                  >
                    <List size={13} />
                  </button>
                  <button
                    type="button"
                    className={layout === 'grid' ? 'active' : ''}
                    onClick={() => setLayout('grid')}
                    title="大图视图"
                  >
                    <LayoutGrid size={13} />
                  </button>
                  <button
                    type="button"
                    className={layout === 'timeline' ? 'active' : ''}
                    onClick={() => setLayout('timeline')}
                    title="时间线视图"
                  >
                    <Clock size={13} />
                  </button>
                </div>
              </>
            )}
          </div>
        </header>

        <div className="main-scroll">
          {isSpaceSection(section) ? (
            <SpaceBrowserView
              section={section}
              layout={layout}
              searchQuery={searchQuery}
              assets={snapshot.assets}
              originRoots={snapshot.origin_roots}
              collections={snapshot.collections}
              savedViews={snapshot.saved_views}
              selectedAssetId={selectedAssetId}
              activeOriginRootId={activeOriginRootId}
              activeCollectionId={activeCollectionId}
              activeViewId={activeViewId}
              facetSelections={facetSelections}
              facetActiveDim={facetActiveDim}
              collapseDupesInAlbum={collapseDupesInAlbum}
              onSelectOriginRoot={setActiveOriginRootId}
              onSelectCollection={setActiveCollectionId}
              onSelectView={setActiveViewId}
              onSelectAsset={setSelectedAssetId}
              onChangeFacetDim={setFacetActiveDim}
              onAddFacetSelection={(sel) =>
                setFacetSelections((prev) => [...prev, sel])
              }
              onRemoveFacetAt={(idx) =>
                setFacetSelections((prev) => prev.filter((_, i) => i !== idx))
              }
              onMoveFacetSelection={(from, to) =>
                setFacetSelections((prev) => {
                  const next = [...prev];
                  const [moved] = next.splice(from, 1);
                  next.splice(to, 0, moved);
                  return next;
                })
              }
              onPopFacet={() => setFacetSelections((prev) => prev.slice(0, -1))}
              onClearFacets={() => setFacetSelections([])}
              onSaveAsRule={handleSaveAsRule}
              onSaveAsCollection={handleSaveAsCollection}
              onToggleCollapseDupes={setCollapseDupesInAlbum}
            />
          ) : section === 'dedup' ? (
            <DedupView
              groups={snapshot.dedup_groups}
              stats={snapshot.dedup_stats}
              onTogglePinnedKeep={handleTogglePinnedKeep}
              onToggleRoleBackup={handleToggleRoleBackup}
            />
          ) : section === 'splits' ? (
            <SplitsView
              splits={snapshot.link_splits}
              onResolveSplit={handleResolveSplit}
            />
          ) : section === 'receipts' ? (
            <ReceiptsView
              receipts={snapshot.receipts}
              onLaunchDemoCommand={(input) => setCommandPreview(input)}
              onSelectAsset={(aid) => {
                setSelectedAssetId(aid);
                setSection('origin');
                setActiveOriginRootId(null);
                setLayout('list');
              }}
            />
          ) : (
            <StorageView
              instances={snapshot.storage_instances}
              onProbeInstance={handleProbeStorage}
            />
          )}
        </div>
      </main>

      {/* Right Asset Detail Inspector */}
      {showInspector && selectedAsset && (
        <AssetInspector
          asset={selectedAsset}
          allAssets={snapshot.assets}
          collections={snapshot.collections}
          savedViews={snapshot.saved_views}
          edges={snapshot.edges}
          predicates={snapshot.predicates}
          section={section}
          activeCollectionId={activeCollectionId}
          activeViewId={activeViewId}
          onClose={() => setSelectedAssetId(null)}
          onSelectAsset={(aid) => setSelectedAssetId(aid)}
          onOpenHistory={(aid) => setHistoryModalAssetId(aid)}
          onRequestRemoveAction={handleRequestRemoveAction}
          onRequestConvertManaged={handleRequestConvertManaged}
          onRequestRenamePreview={handleRequestRenamePreview}
        />
      )}

      {/* Multi-layer History Timeline Restore Preview Modal */}
      {historyModalAssetId !== null && (
        <HistoryRestoreModal
          points={snapshot.history_points}
          subjectLabel={
            snapshot.assets.find((a) => a.asset_id === historyModalAssetId)?.display_name
          }
          onClose={() => setHistoryModalAssetId(null)}
          onCommitRestore={handleCommitHistoryRestore}
        />
      )}

      {/* Command Preview -> Local Acceptance -> Terminal Receipt Modal */}
      {commandPreview && (
        <CommandPreviewModal
          input={commandPreview}
          spaceId={snapshot.space_id}
          epoch={snapshot.anchor.epoch}
          nextSeq={snapshot.anchor.seq + 1}
          onClose={() => setCommandPreview(null)}
          onCompleteReceipt={handleCompleteReceipt}
        />
      )}

      {toast && (
        <div className="toast" role="status" aria-live="polite">
          <span>{toast}</span>
        </div>
      )}
    </div>
  );
};

export default App;
