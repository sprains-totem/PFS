import React, { useEffect, useMemo, useState } from 'react';
import {
  ArrowLeft,
  ArrowUpRight,
  FolderOpen,
  History,
  Info,
  Link2,
  MapPin,
  ShieldAlert,
  Sparkles,
  Trash2,
  X,
} from 'lucide-react';
import {
  AssetRecord,
  CollectionItem,
  EntityEdgeView,
  NavSection,
  PredicateSpec,
  SavedViewItem,
} from '../ipc/types';
import {
  AVAILABILITY_META,
  FACT_SOURCE_LABEL,
  FACT_STATUS_META,
  formatBytes,
  shortId,
} from '../utils/format';
import { AssetThumbnail } from './AssetThumbnail';
import {
  BackupCoverageBadge,
  OperationStatusBadge,
  VerificationBadge,
} from './StatusBadge';

interface Props {
  asset: AssetRecord;
  allAssets: AssetRecord[];
  collections: CollectionItem[];
  savedViews: SavedViewItem[];
  edges: EntityEdgeView[];
  predicates: PredicateSpec[];
  section: NavSection;
  activeCollectionId?: string | null;
  activeViewId?: string | null;
  onClose: () => void;
  onSelectAsset: (assetId: string) => void;
  onOpenHistory: (assetId: string) => void;
  onRequestRemoveAction: (asset: AssetRecord) => void;
  onRequestConvertManaged: (asset: AssetRecord) => void;
  onRequestRenamePreview: (asset: AssetRecord) => void;
}

interface PivotEntity {
  type: 'person' | 'place' | 'event' | 'org';
  id: string;
  label: string;
}

function getRemovalConsequence(
  section: NavSection,
  asset: AssetRecord,
  collections: CollectionItem[],
  activeCollectionId?: string | null
): { title: string; body: string; actionLabel: string | null; tone: 'info' | 'warn' | 'danger' } {
  if (section === 'collections' && activeCollectionId) {
    const colTitle =
      collections.find((c) => c.collection_id === activeCollectionId)?.title ?? '当前集合';
    return {
      title: `从此集合移除 1 项，不删除文件`,
      body: `仅解除「${asset.display_name}」与集合「${colTitle}」的成员关系。物理入口、历史版本与云端备份完全保留。`,
      actionLabel: '从集合移除',
      tone: 'info',
    };
  }
  if (section === 'facets') {
    return {
      title: '这是动态分类，不能直接移动或删除',
      body: '属性视图由事实计算得出。要改变出现位置，请更正人物/地点/日期事实或添加标签；点击下方「显示原位置」可在真实目录中操作。',
      actionLabel: null,
      tone: 'info',
    };
  }
  if (section === 'views') {
    return {
      title: '这里是实时查询，不支持直接移动',
      body: '不匹配条件不会改写为删除文件。可显示实际位置后调整，或编辑该规则 AST。',
      actionLabel: null,
      tone: 'info',
    };
  }
  if (section === 'origin') {
    return {
      title: '停止索引此目录，不删除磁盘文件',
      body: asset.is_managed
        ? '该文件当前同时具有托管入口。原位移除仅停止追踪原位目录项，不会删除用户原盘文件。'
        : '原位只读模式绝不执行文件系统删除；离线/拒权仅保留索引并标状态。',
      actionLabel: '停止索引来源',
      tone: 'warn',
    };
  }
  if (section === 'trash') {
    return {
      title: '恢复文件到原 Entry / 新位置 / 仅恢复内容版本',
      body: '当前为逻辑回收状态；底层 Blob 仍受保留窗口与独立备份保护，普通 GC 不触碰独立备份。',
      actionLabel: '恢复此文件',
      tone: 'info',
    };
  }
  if (section === 'inbox') {
    return {
      title: '未提交可取消；提交后须查回执',
      body: '在收到发布者终态 committed_remote 且满足备份核验前，不可把「任务消失」视为撤销或释放手机原件。',
      actionLabel: '取消未提交暂存',
      tone: 'warn',
    };
  }
  if (asset.entries.length > 1) {
    return {
      title: `此资产共有 ${asset.entries.length} 个已知入口（含硬链接）`,
      body: '解除单个入口只影响该路径，其他入口仍可打开；若要让所有动态视图同时移除，必须显式执行「移到空间回收站（asset.trash）」。',
      actionLabel: asset.is_managed ? '移到空间回收站' : null,
      tone: 'warn',
    };
  }
  return {
    title: asset.is_managed ? '托管文件：仅显式移到回收站会影响整个资产' : '原位索引文件：不支持从此删除原件',
    body: asset.is_managed
      ? '移到回收站为逻辑生命周期变更（可恢复）；独立备份不受普通同步删除影响。'
      : '请先「转为托管」或到系统文件管理器操作原路径。',
    actionLabel: asset.is_managed ? '移到空间回收站' : null,
    tone: asset.is_managed ? 'danger' : 'info',
  };
}

export const AssetInspector: React.FC<Props> = ({
  asset,
  allAssets,
  collections,
  savedViews,
  edges,
  predicates,
  section,
  activeCollectionId,
  activeViewId,
  onClose,
  onSelectAsset,
  onOpenHistory,
  onRequestRemoveAction,
  onRequestConvertManaged,
  onRequestRenamePreview,
}) => {
  const [pivotStack, setPivotStack] = useState<PivotEntity[]>([]);
  const currentPivot = pivotStack[pivotStack.length - 1] ?? null;

  useEffect(() => {
    setPivotStack([]);
  }, [asset.asset_id]);

  const predMap = useMemo(
    () => new Map(predicates.map((p) => [p.key, p])),
    [predicates]
  );

  // Bidirectional edges for current Asset (one record, two lookup directions, §4.5)
  const assetEdges = useMemo(() => {
    const outgoing = edges.filter((e) => e.src_type === 'asset' && e.src_id === asset.asset_id);
    const incoming = edges.filter((e) => e.dst_type === 'asset' && e.dst_id === asset.asset_id);
    return { outgoing, incoming };
  }, [edges, asset.asset_id]);

  // Reverse lookup when user clicks an entity (e.g. 西湖云栖酒店 -> 开具的票据)
  const pivotEdges = useMemo(() => {
    if (!currentPivot) return [];
    return edges.filter(
      (e) =>
        (e.dst_type === currentPivot.type && e.dst_id === currentPivot.id) ||
        (e.src_type === currentPivot.type && e.src_id === currentPivot.id)
    );
  }, [edges, currentPivot]);

  const removalInfo = getRemovalConsequence(section, asset, collections, activeCollectionId);
  const memberCollections = collections.filter((c) => asset.collection_ids.includes(c.collection_id));
  const activeView = activeViewId ? savedViews.find((v) => v.view_id === activeViewId) : null;

  const pushPivot = (p: PivotEntity) => {
    setPivotStack((prev) => [...prev, p]);
  };

  return (
    <aside className="inspector-panel" aria-label="资产详情与双向关系检查器">
      <div className="inspector-header">
        <div style={{ minWidth: 0, display: 'flex', flexDirection: 'column', gap: 3 }}>
          <div style={{ fontSize: 15, fontWeight: 650, wordBreak: 'break-word' }}>
            {asset.display_name}
          </div>
          <div style={{ fontSize: 11, color: 'var(--text-tertiary)', display: 'flex', gap: 6, flexWrap: 'wrap' }}>
            <span className="mono">{shortId(asset.asset_id, 20)}</span>
            {asset.disambiguated_name && (
              <span title="同目录重名持久化短 ID 消歧（§3.2）">消歧：{asset.disambiguated_name}</span>
            )}
          </div>
        </div>
        <button
          type="button"
          className="btn btn-ghost btn-icon"
          onClick={onClose}
          title="关闭详情"
          aria-label="关闭详情"
        >
          <X size={15} />
        </button>
      </div>

      <div className="inspector-scroll">
        <div className="inspector-hero-thumb">
          <AssetThumbnail variant={asset.thumb_variant} size="lg" />
        </div>

        <div className="tag-row">
          <OperationStatusBadge state={asset.operation_state} />
          <BackupCoverageBadge covered={asset.backup_covered} label={asset.backup_instance_label} />
          <VerificationBadge level={asset.verification_level} />
          <span className="badge badge-neutral">
            {asset.is_managed ? '加密托管' : '原位索引（仅本机）'}
          </span>
        </div>

        {asset.summary_note && (
          <div className="callout">
            <Info size={13} className="callout-icon" />
            <span>{asset.summary_note}</span>
          </div>
        )}

        {/* Question 1: 原件在哪里 */}
        <section className="inspector-section">
          <div className="inspector-section-title">
            <span style={{ display: 'inline-flex', alignItems: 'center', gap: 5 }}>
              <MapPin size={13} style={{ color: 'var(--accent)' }} />
              1. 原件在哪里？
            </span>
            <span className="badge badge-neutral tabular">
              {asset.entries.length} 个已知入口
            </span>
          </div>

          <dl className="inspector-kv">
            <dt>当前版本</dt>
            <dd className="mono">{asset.current_rev_id ?? '无托管版本（仅观察记录）'}</dd>
            <dt>内容 Blob</dt>
            <dd className="mono">
              {asset.blob_id ?? '无摘要（原位文件不可冒充可恢复版本）'}
              {asset.shared_blob_with && asset.shared_blob_with.length > 0 && (
                <div style={{ fontSize: 10, color: 'var(--text-tertiary)', marginTop: 2 }}>
                  与其他 {asset.shared_blob_with.length} 个独立 Asset 共享密文字节
                </div>
              )}
            </dd>
            <dt>逻辑大小</dt>
            <dd className="tabular">
              {formatBytes(asset.size_bytes)} · {asset.mime_label}
            </dd>
          </dl>

          <div style={{ display: 'flex', flexDirection: 'column', gap: 6 }}>
            {asset.entries.map((entry) => {
              const av = AVAILABILITY_META[entry.availability];
              return (
                <div key={entry.entry_id} className="entry-item">
                  <div className="entry-item-path">{entry.display_path}</div>
                  <div className="entry-item-meta">
                    <span className={`badge badge-${av.tone}`}>{av.label}</span>
                    <span>来源：{entry.origin}</span>
                    <span className="mono tabular">
                      name_rev:{entry.name_rev} · parent_rev:{entry.parent_rev}
                    </span>
                    {entry.nlink_observed && entry.nlink_observed > 1 && (
                      <span>nlink={entry.nlink_observed}</span>
                    )}
                    {entry.is_primary_display && <span className="badge badge-info">默认打开</span>}
                  </div>
                </div>
              );
            })}
          </div>

          <div style={{ display: 'flex', gap: 6, flexWrap: 'wrap' }}>
            <button
              type="button"
              className="btn btn-sm"
              onClick={() => onRequestRenamePreview(asset)}
            >
              <FolderOpen size={12} />
              <span>重命名预览 (v2)</span>
            </button>
            {!asset.is_managed && asset.source_availability === 'online' && (
              <button
                type="button"
                className="btn btn-sm btn-primary"
                onClick={() => onRequestConvertManaged(asset)}
              >
                转为托管（显式复制）
              </button>
            )}
          </div>
        </section>

        {/* Question 2: 为什么出现在这里 */}
        <section className="inspector-section">
          <div className="inspector-section-title">
            <span style={{ display: 'inline-flex', alignItems: 'center', gap: 5 }}>
              <Sparkles size={13} style={{ color: 'var(--accent)' }} />
              2. 为什么出现在这里？
            </span>
          </div>

          <div style={{ fontSize: 12, color: 'var(--text-secondary)', lineHeight: 1.55 }}>
            {activeView ? (
              <>
                命中实时智能规则 <strong>「{activeView.title}」</strong>（<code className="mono">{activeView.rule_rev}</code>，作用域 <code className="mono">{activeView.scope}</code>）。
              </>
            ) : section === 'collections' && activeCollectionId ? (
              <>
                作为<strong>手动成员</strong>存在于集合「
                {collections.find((c) => c.collection_id === activeCollectionId)?.title ?? activeCollectionId}
                」；地点等属性绝不从集合名臆造。
              </>
            ) : section === 'facets' ? (
              <>由强类型事实与显式关系计算分组；未知属性独立归桶（未处理 / 不适用 / 无此值 / 处理失败）。</>
            ) : section === 'trash' ? (
              <>该托管资产处于逻辑回收状态：{asset.trash_reason ?? '保留恢复窗口。'}</>
            ) : (
              <>来自目录观察记录或受控托管入口，显示优先级：人工设置 &gt; 已确认提取 &gt; 文件元数据 &gt; 推理建议。</>
            )}
          </div>

          {asset.facts.length > 0 && (
            <div style={{ display: 'flex', flexDirection: 'column', gap: 5 }}>
              {asset.facts.map((fact) => {
                const st = FACT_STATUS_META[fact.status];
                return (
                  <div
                    key={fact.field_key}
                    style={{
                      display: 'flex',
                      flexDirection: 'column',
                      gap: 2,
                      padding: '6px 9px',
                      borderRadius: 6,
                      border: '1px solid var(--border-subtle)',
                      background: 'var(--bg-surface-subtle)',
                      fontSize: 11,
                    }}
                  >
                    <div style={{ display: 'flex', alignItems: 'center', justifyContent: 'space-between', gap: 6 }}>
                      <strong>
                        {fact.label} <span className="mono" style={{ color: 'var(--text-tertiary)', fontWeight: 400 }}>({fact.field_key})</span>
                      </strong>
                      <span className={`badge badge-${st.tone}`}>{st.label}</span>
                    </div>
                    <div style={{ color: 'var(--text-primary)' }}>
                      {fact.value === null
                        ? '—（无值）'
                        : Array.isArray(fact.value)
                          ? fact.value.join('、')
                          : typeof fact.value === 'boolean'
                            ? fact.value
                              ? '是'
                              : '否'
                            : String(fact.value)}
                    </div>
                    <div style={{ color: 'var(--text-tertiary)' }}>
                      来源：{FACT_SOURCE_LABEL[fact.source]}
                      {fact.confidence !== null ? ` · 置信度 ${Math.round(fact.confidence * 100)}%` : ''}
                    </div>
                    {fact.note && <div style={{ color: 'var(--status-warn-text)' }}>{fact.note}</div>}
                  </div>
                );
              })}
            </div>
          )}
        </section>

        {/* Question 3: 从这里移除会发生什么 */}
        <section className="inspector-section">
          <div className="inspector-section-title">
            <span style={{ display: 'inline-flex', alignItems: 'center', gap: 5 }}>
              <ShieldAlert size={13} style={{ color: 'var(--accent)' }} />
              3. 从这里移除会发生什么？
            </span>
          </div>
          <div className={`callout ${removalInfo.tone}`}>
            <div style={{ display: 'flex', flexDirection: 'column', gap: 6 }}>
              <strong>{removalInfo.title}</strong>
              <span>{removalInfo.body}</span>
              {removalInfo.actionLabel && (
                <div>
                  <button
                    type="button"
                    className={`btn btn-sm ${removalInfo.tone === 'danger' ? 'btn-danger' : ''}`}
                    onClick={() => onRequestRemoveAction(asset)}
                  >
                    <Trash2 size={12} />
                    <span>{removalInfo.actionLabel}</span>
                  </button>
                </div>
              )}
            </div>
          </div>
        </section>

        {/* Bidirectional Links Panel (§4.5) */}
        <section className="inspector-section">
          <div className="inspector-section-title">
            <span style={{ display: 'inline-flex', alignItems: 'center', gap: 5 }}>
              <Link2 size={13} style={{ color: 'var(--accent)' }} />
              {currentPivot ? `双向反查 · ${currentPivot.label}` : '双向关联与被引用 (§4.5)'}
            </span>
            {currentPivot && (
              <button
                type="button"
                className="btn btn-ghost btn-sm"
                onClick={() => setPivotStack((s) => s.slice(0, -1))}
              >
                <ArrowLeft size={11} />
                返回
              </button>
            )}
          </div>

          {currentPivot ? (
            <div style={{ display: 'flex', flexDirection: 'column', gap: 6 }}>
              <div style={{ fontSize: 11, color: 'var(--text-tertiary)' }}>
                同一条关系记录，从「{currentPivot.label}」方向反查；不维护第二套需要同步的反向事实。
              </div>
              {pivotEdges.map((edge) => {
                const spec = predMap.get(edge.predicate);
                const isReverse = edge.dst_id === currentPivot.id;
                const label = isReverse
                  ? spec?.reverse_label ?? edge.predicate
                  : spec?.forward_label ?? edge.predicate;
                const targetAssetId = isReverse ? edge.src_id : edge.dst_id;
                const targetLabel = isReverse ? edge.src_label : edge.dst_label;
                const targetExists = allAssets.some((a) => a.asset_id === targetAssetId);
                return (
                  <button
                    key={edge.edge_id}
                    type="button"
                    className="link-row"
                    onClick={() => {
                      if (targetExists) {
                        setPivotStack([]);
                        onSelectAsset(targetAssetId);
                      }
                    }}
                  >
                    <div style={{ display: 'flex', flexDirection: 'column', gap: 1 }}>
                      <span style={{ fontSize: 10, color: 'var(--text-tertiary)' }}>{label}</span>
                      <span style={{ fontWeight: 560 }}>{targetLabel}</span>
                    </div>
                    <ArrowUpRight size={13} style={{ color: 'var(--text-tertiary)' }} />
                  </button>
                );
              })}
            </div>
          ) : (
            <div style={{ display: 'flex', flexDirection: 'column', gap: 6 }}>
              <div className="link-group-label">逻辑归属 (Membership)</div>
              {memberCollections.length === 0 && asset.labels.length === 0 ? (
                <div style={{ fontSize: 11, color: 'var(--text-tertiary)' }}>暂无集合或标签</div>
              ) : (
                <div className="tag-row">
                  {memberCollections.map((c) => (
                    <span key={c.collection_id} className="badge badge-info">
                      集合：{c.title}
                    </span>
                  ))}
                  {asset.labels.map((l) => (
                    <span key={l} className="badge badge-neutral">
                      #{l}
                    </span>
                  ))}
                </div>
              )}

              <div className="link-group-label">语义关联 (Association · 正向)</div>
              {assetEdges.outgoing.filter((e) => e.category === 'association').length === 0 ? (
                <div style={{ fontSize: 11, color: 'var(--text-tertiary)' }}>无语义关联边</div>
              ) : (
                assetEdges.outgoing
                  .filter((e) => e.category === 'association')
                  .map((edge) => {
                    const spec = predMap.get(edge.predicate);
                    return (
                      <button
                        key={edge.edge_id}
                        type="button"
                        className="link-row"
                        onClick={() => {
                          if (edge.dst_type !== 'asset') {
                            pushPivot({
                              type: edge.dst_type,
                              id: edge.dst_id,
                              label: edge.dst_label,
                            });
                          } else {
                            onSelectAsset(edge.dst_id);
                          }
                        }}
                      >
                        <div style={{ display: 'flex', flexDirection: 'column', gap: 1 }}>
                          <span style={{ fontSize: 10, color: 'var(--text-tertiary)' }}>
                            {spec?.forward_label ?? edge.predicate} → 点击反查「{spec?.reverse_label ?? edge.predicate}」
                          </span>
                          <span style={{ fontWeight: 560 }}>{edge.dst_label}</span>
                          {edge.caveat && (
                            <span style={{ fontSize: 10, color: 'var(--status-warn-text)' }}>{edge.caveat}</span>
                          )}
                        </div>
                        <ArrowUpRight size={13} style={{ color: 'var(--text-tertiary)' }} />
                      </button>
                    );
                  })
              )}

              <div className="link-group-label">文件引用与被引用 (Reference)</div>
              {assetEdges.outgoing.filter((e) => e.category === 'reference').length === 0 &&
              assetEdges.incoming.length === 0 ? (
                <div style={{ fontSize: 11, color: 'var(--text-tertiary)' }}>暂无文件间引用</div>
              ) : (
                <>
                  {assetEdges.outgoing
                    .filter((e) => e.category === 'reference')
                    .map((edge) => (
                      <button
                        key={edge.edge_id}
                        type="button"
                        className="link-row"
                        onClick={() => onSelectAsset(edge.dst_id)}
                      >
                        <div>
                          <span style={{ fontSize: 10, color: 'var(--text-tertiary)', display: 'block' }}>
                            引用 {edge.rev_hint ? `(${edge.rev_hint})` : ''}
                          </span>
                          <span style={{ fontWeight: 560 }}>{edge.dst_label}</span>
                        </div>
                        <ArrowUpRight size={13} style={{ color: 'var(--text-tertiary)' }} />
                      </button>
                    ))}
                  {assetEdges.incoming.map((edge) => {
                    const spec = predMap.get(edge.predicate);
                    return (
                      <button
                        key={edge.edge_id}
                        type="button"
                        className="link-row"
                        onClick={() => onSelectAsset(edge.src_id)}
                      >
                        <div>
                          <span style={{ fontSize: 10, color: 'var(--text-tertiary)', display: 'block' }}>
                            {spec?.reverse_label ?? '被引用'} {edge.rev_hint ? `(${edge.rev_hint})` : ''}
                          </span>
                          <span style={{ fontWeight: 560 }}>{edge.src_label}</span>
                        </div>
                        <ArrowUpRight size={13} style={{ color: 'var(--text-tertiary)' }} />
                      </button>
                    );
                  })}
                </>
              )}
            </div>
          )}
        </section>
      </div>

      <div className="inspector-footer">
        <button
          type="button"
          className="btn"
          style={{ flex: 1 }}
          onClick={() => onOpenHistory(asset.asset_id)}
        >
          <History size={13} />
          <span>查看多层级历史</span>
        </button>
      </div>
    </aside>
  );
};
