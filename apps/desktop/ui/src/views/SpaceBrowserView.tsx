import React, { useMemo } from 'react';
import {
  AlertTriangle,
  Code2,
  FolderClosed,
  Inbox,
  Info,
  Layers,
  Trash2,
} from 'lucide-react';
import {
  AssetRecord,
  CollectionItem,
  FacetDimensionKey,
  FacetSelection,
  OriginRoot,
  SavedViewItem,
  SpaceSection,
  ViewLayout,
} from '../ipc/types';
import { AVAILABILITY_META, formatBytes } from '../utils/format';
import {
  FacetBreadcrumbBar,
  filterAssetsByFacets,
} from '../components/FacetBreadcrumbBar';
import { AssetThumbnail } from '../components/AssetThumbnail';
import { BackupCoverageBadge, OperationStatusBadge } from '../components/StatusBadge';

interface Props {
  section: SpaceSection;
  layout: ViewLayout;
  searchQuery: string;
  assets: AssetRecord[];
  originRoots: OriginRoot[];
  collections: CollectionItem[];
  savedViews: SavedViewItem[];
  selectedAssetId: string | null;
  activeOriginRootId: string | null;
  activeCollectionId: string | null;
  activeViewId: string | null;
  facetSelections: FacetSelection[];
  facetActiveDim: FacetDimensionKey;
  collapseDupesInAlbum: boolean;
  onSelectOriginRoot: (id: string | null) => void;
  onSelectCollection: (id: string) => void;
  onSelectView: (id: string) => void;
  onSelectAsset: (id: string) => void;
  onChangeFacetDim: (dim: FacetDimensionKey) => void;
  onAddFacetSelection: (sel: FacetSelection) => void;
  onRemoveFacetAt: (idx: number) => void;
  onMoveFacetSelection: (from: number, to: number) => void;
  onPopFacet: () => void;
  onClearFacets: () => void;
  onSaveAsRule: () => void;
  onSaveAsCollection: () => void;
  onToggleCollapseDupes: (val: boolean) => void;
}

export const SpaceBrowserView: React.FC<Props> = ({
  section,
  layout,
  searchQuery,
  assets,
  originRoots,
  collections,
  savedViews,
  selectedAssetId,
  activeOriginRootId,
  activeCollectionId,
  activeViewId,
  facetSelections,
  facetActiveDim,
  collapseDupesInAlbum,
  onSelectOriginRoot,
  onSelectCollection,
  onSelectView,
  onSelectAsset,
  onChangeFacetDim,
  onAddFacetSelection,
  onRemoveFacetAt,
  onMoveFacetSelection,
  onPopFacet,
  onClearFacets,
  onSaveAsRule,
  onSaveAsCollection,
  onToggleCollapseDupes,
}) => {
  const activeCollection = collections.find((c) => c.collection_id === activeCollectionId) ?? collections[0];
  const activeView = savedViews.find((v) => v.view_id === activeViewId) ?? savedViews[0];

  const baseAssets = useMemo(() => {
    if (section === 'trash') {
      return assets.filter((a) => a.lifecycle === 'trashed');
    }
    const activeOnly = assets.filter((a) => a.lifecycle === 'active');
    if (section === 'inbox') {
      return activeOnly.filter((a) => Boolean(a.inbox_import_id));
    }
    if (section === 'origin') {
      if (!activeOriginRootId) return activeOnly.filter((a) => !a.inbox_import_id);
      return activeOnly.filter((a) => a.source_root_id === activeOriginRootId);
    }
    if (section === 'collections' && activeCollection) {
      return activeOnly.filter((a) => a.collection_ids.includes(activeCollection.collection_id));
    }
    if (section === 'views' && activeView) {
      const idSet = new Set(activeView.asset_ids);
      return activeOnly.filter((a) => idSet.has(a.asset_id));
    }
    if (section === 'albums') {
      return activeOnly.filter((a) => a.kind === 'image' || a.kind === 'video');
    }
    return activeOnly.filter((a) => !a.inbox_import_id);
  }, [section, assets, activeOriginRootId, activeCollection, activeView]);

  const facetFiltered = useMemo(() => {
    if (section === 'facets' || section === 'collections') {
      return filterAssetsByFacets(baseAssets, facetSelections);
    }
    return baseAssets;
  }, [section, baseAssets, facetSelections]);

  const searchedAssets = useMemo(() => {
    const q = searchQuery.trim().toLowerCase();
    if (!q) return facetFiltered;
    return facetFiltered.filter((a) => {
      const hay = [
        a.display_name,
        a.disambiguated_name ?? '',
        a.place ?? '',
        a.persons.join(' '),
        a.labels.join(' '),
        a.entries.map((e) => e.display_path).join(' '),
      ]
        .join(' ')
        .toLowerCase();
      return hay.includes(q);
    });
  }, [facetFiltered, searchQuery]);

  // Optional read-only group collapsing in Album view (Appendix E.2: zero disk changes!)
  const displayedAssets = useMemo(() => {
    if (section === 'albums' && collapseDupesInAlbum) {
      const seen = new Set<string>();
      return searchedAssets.filter((a) => {
        if (!a.duplicate_group_id) return true;
        if (seen.has(a.duplicate_group_id)) return false;
        seen.add(a.duplicate_group_id);
        return true;
      });
    }
    return searchedAssets;
  }, [section, collapseDupesInAlbum, searchedAssets]);

  // Timeline grouping
  const timelineGroups = useMemo(() => {
    const map = new Map<string, AssetRecord[]>();
    const sorted = [...displayedAssets].sort((a, b) => b.when_iso.localeCompare(a.when_iso));
    for (const a of sorted) {
      const key = `${a.year} 年 ${a.month} 月`;
      const list = map.get(key) ?? [];
      list.push(a);
      map.set(key, list);
    }
    return Array.from(map.entries());
  }, [displayedAssets]);

  const renderAssetCard = (asset: AssetRecord) => {
    const isSelected = asset.asset_id === selectedAssetId;
    return (
      <div
        key={asset.asset_id}
        className={`asset-card ${isSelected ? 'selected' : ''}`}
        onClick={() => onSelectAsset(asset.asset_id)}
        role="button"
        tabIndex={0}
        onKeyDown={(e) => {
          if (e.key === 'Enter' || e.key === ' ') {
            e.preventDefault();
            onSelectAsset(asset.asset_id);
          }
        }}
      >
        <div className="asset-card-thumb">
          <AssetThumbnail variant={asset.thumb_variant} size="md" />
        </div>
        <div className="asset-card-body">
          <div className="asset-card-title" title={asset.display_name}>
            {asset.display_name}
          </div>
          <div className="asset-card-meta">
            <span className="tabular">{formatBytes(asset.size_bytes)}</span>
            <span>
              {asset.entries.length > 1
                ? `${asset.entries.length} 个入口`
                : asset.is_managed
                  ? '已托管'
                  : '原位只读'}
            </span>
          </div>
          <div className="asset-card-badges">
            <OperationStatusBadge state={asset.operation_state} compact />
            <BackupCoverageBadge covered={asset.backup_covered} />
          </div>
          {asset.disambiguated_name && (
            <div style={{ fontSize: 10, color: 'var(--text-tertiary)' }} className="mono">
              消歧：{asset.disambiguated_name}
            </div>
          )}
          {asset.similar_count ? (
            <div style={{ fontSize: 10, color: 'var(--text-tertiary)' }}>
              另有 {asset.similar_count} 份相似版本（不混入精确重复）
            </div>
          ) : null}
        </div>
      </div>
    );
  };

  const renderListTable = (items: AssetRecord[]) => (
    <div className="asset-table-wrap">
      <table className="asset-table">
        <thead>
          <tr>
            <th>名称与入口</th>
            <th>时间</th>
            <th>地点 / 人物</th>
            <th>大小</th>
            <th>状态与备份</th>
          </tr>
        </thead>
        <tbody>
          {items.map((asset) => {
            const isSelected = asset.asset_id === selectedAssetId;
            return (
              <tr
                key={asset.asset_id}
                className={isSelected ? 'selected' : ''}
                onClick={() => onSelectAsset(asset.asset_id)}
              >
                <td>
                  <div className="asset-name-cell">
                    <AssetThumbnail variant={asset.thumb_variant} size="sm" />
                    <div style={{ minWidth: 0 }}>
                      <div className="asset-name-primary">
                        {asset.display_name}
                        {asset.disambiguated_name && (
                          <span
                            className="mono"
                            style={{ fontSize: 11, color: 'var(--text-tertiary)', marginLeft: 6, fontWeight: 400 }}
                          >
                            ({asset.disambiguated_name})
                          </span>
                        )}
                      </div>
                      <div className="asset-name-secondary">
                        <span className="mono">{asset.entries[0]?.display_path}</span>
                        {asset.entries.length > 1 && (
                          <span className="badge badge-neutral" style={{ fontSize: 10 }}>
                            共 {asset.entries.length} 个入口
                          </span>
                        )}
                        {asset.shared_blob_with && asset.shared_blob_with.length > 0 && (
                          <span className="badge badge-info" style={{ fontSize: 10 }}>
                            共享 Blob
                          </span>
                        )}
                        {asset.inbox_import_id && (
                          <span className="badge badge-info mono" style={{ fontSize: 10 }}>
                            import_id={asset.inbox_import_id}
                          </span>
                        )}
                      </div>
                    </div>
                  </div>
                </td>
                <td className="tabular" style={{ whiteSpace: 'nowrap', color: 'var(--text-secondary)' }}>
                  {asset.when_iso}
                </td>
                <td style={{ fontSize: 11 }}>
                  <div style={{ color: asset.place ? 'var(--text-primary)' : 'var(--text-tertiary)' }}>
                    {asset.place ?? (
                      asset.place_status === 'failed'
                        ? '处理失败'
                        : asset.place_status === 'unprocessed'
                          ? '未处理'
                          : asset.place_status === 'not_applicable'
                            ? '不适用'
                            : '无此值'
                    )}
                  </div>
                  <div style={{ color: 'var(--text-tertiary)' }}>
                    {asset.persons.length > 0
                      ? asset.persons.join('、')
                      : asset.person_status === 'unprocessed'
                        ? '人物：未处理'
                        : ''}
                  </div>
                </td>
                <td className="tabular" style={{ whiteSpace: 'nowrap' }}>
                  {formatBytes(asset.size_bytes)}
                </td>
                <td>
                  <div style={{ display: 'flex', gap: 4, flexWrap: 'wrap' }}>
                    <OperationStatusBadge state={asset.operation_state} compact />
                    <BackupCoverageBadge covered={asset.backup_covered} />
                  </div>
                </td>
              </tr>
            );
          })}
        </tbody>
      </table>
    </div>
  );

  return (
    <>
      {/* Namespace context banners & pickers */}
      {section === 'origin' && (
        <div style={{ display: 'flex', flexDirection: 'column', gap: 10 }}>
          <div className="callout">
            <Info size={14} className="callout-icon" />
            <span>
              <strong>原位索引（默认）与托管树（主动选择）：</strong>
              原位目录默认只读扫描，来源离线或拒权时仅保留索引并标状态，绝不将未见项标为已删除；「停止索引」不删原件。
            </span>
          </div>
          <div className="pill-strip">
            <button
              type="button"
              className={`pill-tab ${activeOriginRootId === null ? 'active' : ''}`}
              onClick={() => onSelectOriginRoot(null)}
            >
              全部来源 ({assets.filter((a) => a.lifecycle === 'active' && !a.inbox_import_id).length})
            </button>
            {originRoots.map((root) => {
              const av = AVAILABILITY_META[root.availability];
              return (
                <button
                  key={root.root_id}
                  type="button"
                  className={`pill-tab ${activeOriginRootId === root.root_id ? 'active' : ''}`}
                  onClick={() => onSelectOriginRoot(root.root_id)}
                >
                  <FolderClosed size={13} />
                  <span>{root.label}</span>
                  <span className={`badge badge-${av.tone}`} style={{ fontSize: 10 }}>
                    {av.label}
                  </span>
                </button>
              );
            })}
          </div>
          {activeOriginRootId && (
            (() => {
              const r = originRoots.find((x) => x.root_id === activeOriginRootId);
              if (!r) return null;
              return (
                <div className={`callout ${r.availability === 'denied' || r.availability === 'offline' ? 'warn' : ''}`}>
                  {r.availability === 'denied' || r.availability === 'offline' ? (
                    <AlertTriangle size={14} className="callout-icon" />
                  ) : (
                    <Info size={14} className="callout-icon" />
                  )}
                  <div>
                    <strong className="mono">{r.path}</strong> · {r.mode === 'managed_tree' ? '受控托管树' : '原位只读来源'} · 最近扫描 {r.last_scan_at} · 卷 <code className="mono">{r.volume_scope}</code>
                    <div style={{ marginTop: 2 }}>{r.note}</div>
                  </div>
                </div>
              );
            })()
          )}
        </div>
      )}

      {section === 'collections' && (
        <div style={{ display: 'flex', flexDirection: 'column', gap: 10 }}>
          <div className="pill-strip">
            {collections.map((c) => (
              <button
                key={c.collection_id}
                type="button"
                className={`pill-tab ${activeCollection?.collection_id === c.collection_id ? 'active' : ''}`}
                onClick={() => onSelectCollection(c.collection_id)}
              >
                <Layers size={13} />
                <span>{c.title}</span>
                {c.synced ? (
                  <span className="badge badge-info" style={{ fontSize: 10 }}>可同步</span>
                ) : (
                  <span className="badge badge-neutral" style={{ fontSize: 10 }}>仅本机</span>
                )}
              </button>
            ))}
          </div>
          {activeCollection && (
            <div className="callout">
              <Info size={14} className="callout-icon" />
              <span>
                <strong>{activeCollection.title}：</strong>
                {activeCollection.description}
                {activeCollection.local_only_count > 0 && (
                  <>（含 {activeCollection.local_only_count} 项未托管原位文件：转为跨端集合时将明确列出，绝不静默遗漏。）</>
                )}
              </span>
            </div>
          )}
        </div>
      )}

      {section === 'views' && (
        <div style={{ display: 'flex', flexDirection: 'column', gap: 10 }}>
          <div className="pill-strip">
            {savedViews.map((v) => (
              <button
                key={v.view_id}
                type="button"
                className={`pill-tab ${activeView?.view_id === v.view_id ? 'active' : ''}`}
                onClick={() => onSelectView(v.view_id)}
              >
                <Code2 size={13} />
                <span>{v.title}</span>
                <span className="badge badge-neutral mono" style={{ fontSize: 10 }}>{v.rule_rev}</span>
              </button>
            ))}
          </div>
          {activeView && (
            <div className="surface-card surface-pad" style={{ display: 'flex', flexDirection: 'column', gap: 8 }}>
              <div style={{ display: 'flex', alignItems: 'center', justifyContent: 'space-between', flexWrap: 'wrap', gap: 8 }}>
                <div>
                  <strong>{activeView.title}</strong>
                  <span className="badge badge-info mono" style={{ marginLeft: 8 }}>
                    scope: {activeView.scope}
                  </span>
                  <div style={{ fontSize: 12, color: 'var(--text-secondary)', marginTop: 2 }}>
                    {activeView.description}
                  </div>
                </div>
                <div style={{ fontSize: 11, color: 'var(--text-tertiary)' }}>
                  所需分析器：{activeView.analyzers_needed.join('、')}
                </div>
              </div>
              <pre className="code-block">{JSON.stringify(activeView.ast, null, 2)}</pre>
              <div style={{ fontSize: 11, color: 'var(--status-warn-text)' }}>
                未知与范围说明：{activeView.unknown_note}
              </div>
            </div>
          )}
        </div>
      )}

      {section === 'albums' && (
        <div className="formula-banner" style={{ padding: '9px 14px' }}>
          <span style={{ fontSize: 12, color: 'var(--text-secondary)' }}>
            相册复用同一批影像文件并按时间线呈现，不是第二套存储目录。
          </span>
          <label className="checkbox-label">
            <input
              type="checkbox"
              checked={collapseDupesInAlbum}
              onChange={(e) => onToggleCollapseDupes(e.target.checked)}
            />
            <span>每组显示一张（只读折叠视图，不改磁盘，不代表指定保留项）</span>
          </label>
        </div>
      )}

      {section === 'inbox' && (
        <div className="callout info">
          <Inbox size={14} className="callout-icon" />
          <span>
            <strong>收件箱（受保护暂存）：</strong>
            以 <code className="mono">import_id</code> 作为 <code className="mono">op_id</code> 实现幂等导入；未取得发布者终态且满足备份核验前，禁止将消失视为撤销或释放手机原件（§7.3 / D14）。
          </span>
        </div>
      )}

      {section === 'trash' && (
        <div className="callout warn">
          <Trash2 size={14} className="callout-icon" />
          <span>
            <strong>回收站（仅托管文件逻辑删除）：</strong>
            仅影响托管资产的可见生命周期，底层 Blob 仍按两阶段 GC 状态机保留；普通同步删除绝不传播至独立版本备份（§9.1 / §9.3）。
          </span>
        </div>
      )}

      {/* Multi-dimensional facet breadcrumb switcher */}
      {(section === 'facets' || section === 'collections') && (
        <FacetBreadcrumbBar
          baseAssets={baseAssets}
          matchedAssets={facetFiltered}
          collections={collections}
          selections={facetSelections}
          activeDim={facetActiveDim}
          onChangeActiveDim={onChangeFacetDim}
          onAddSelection={onAddFacetSelection}
          onRemoveAt={onRemoveFacetAt}
          onMoveSelection={onMoveFacetSelection}
          onPopSelection={onPopFacet}
          onClearAll={onClearFacets}
          onSaveAsRule={onSaveAsRule}
          onSaveAsCollection={onSaveAsCollection}
          compact={section === 'collections'}
        />
      )}

      {/* Result Content */}
      {displayedAssets.length === 0 ? (
        <div className="empty-state">
          <div style={{ fontSize: 14, fontWeight: 600, color: 'var(--text-secondary)' }}>当前条件下无匹配项</div>
          <div style={{ fontSize: 12 }}>
            这可能是由于筛选条件、搜索词或权限范围所致；不会把未匹配项视为删除。
          </div>
          {facetSelections.length > 0 && (
            <button type="button" className="btn btn-sm" onClick={onClearFacets}>
              清空分面条件
            </button>
          )}
        </div>
      ) : layout === 'timeline' || (section === 'albums' && layout !== 'list') ? (
        <div style={{ display: 'flex', flexDirection: 'column', gap: 18 }}>
          {timelineGroups.map(([monthLabel, items]) => (
            <section key={monthLabel} className="timeline-group">
              <div className="timeline-heading">
                <h2>{monthLabel}</h2>
                <span className="tabular">{items.length} 项</span>
              </div>
              <div className="asset-grid">{items.map(renderAssetCard)}</div>
            </section>
          ))}
        </div>
      ) : layout === 'grid' ? (
        <div className="asset-grid">{displayedAssets.map(renderAssetCard)}</div>
      ) : (
        renderListTable(displayedAssets)
      )}
    </>
  );
};
