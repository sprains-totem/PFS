import React from 'react';
import {
  ArrowLeft,
  ArrowRight,
  BookmarkPlus,
  ChevronRight,
  CornerUpLeft,
  HelpCircle,
  Layers,
  ListFilter,
  X,
} from 'lucide-react';
import {
  AssetRecord,
  CollectionItem,
  FacetBucket,
  FacetDimensionKey,
  FacetSelection,
  FactStatus,
} from '../ipc/types';

export const UNKNOWN_VALUE_KEY = '__UNKNOWN__';

export const FACET_DIMENSION_LABELS: Record<FacetDimensionKey, string> = {
  'person.id': '人物',
  'photo.place': '地点',
  'core.year': '年份',
  'core.month': '月份',
  'core.kind': '类型',
  'collection.id': '集合',
};

const KIND_LABELS: Record<string, string> = {
  image: '照片',
  video: '视频',
  document: '文档',
  audio: '音频',
  archive: '归档',
};

const UNKNOWN_STATUS_LABEL: Record<Exclude<FactStatus, 'processed'>, string> = {
  unprocessed: '未处理',
  not_applicable: '不适用',
  no_value: '无此值',
  failed: '处理失败',
};

export function filterAssetsByFacets(
  assets: AssetRecord[],
  selections: FacetSelection[]
): AssetRecord[] {
  return assets.filter((asset) => {
    for (const sel of selections) {
      if (sel.dimension === 'person.id') {
        if (sel.is_unknown) {
          if (asset.persons.length > 0 && asset.person_status === 'processed') return false;
        } else if (!asset.persons.includes(sel.value)) {
          return false;
        }
      } else if (sel.dimension === 'photo.place') {
        if (sel.is_unknown) {
          if (asset.place !== null && asset.place_status === 'processed') return false;
        } else if (asset.place !== sel.value) {
          return false;
        }
      } else if (sel.dimension === 'core.year') {
        if (sel.is_unknown) {
          if (asset.year) return false;
        } else if (asset.year !== sel.value) {
          return false;
        }
      } else if (sel.dimension === 'core.month') {
        if (sel.is_unknown) {
          if (asset.month_status === 'processed' && asset.month) return false;
        } else if (asset.month !== sel.value) {
          return false;
        }
      } else if (sel.dimension === 'core.kind') {
        if (sel.is_unknown) {
          if (asset.kind_status === 'processed') return false;
        } else if (asset.kind !== sel.value) {
          return false;
        }
      } else if (sel.dimension === 'collection.id') {
        if (sel.is_unknown) {
          if (asset.collection_ids.length > 0) return false;
        } else if (!asset.collection_ids.includes(sel.value)) {
          return false;
        }
      }
    }
    return true;
  });
}

function computeBuckets(
  assets: AssetRecord[],
  dimension: FacetDimensionKey,
  collections: CollectionItem[]
): { known: FacetBucket[]; unknown: FacetBucket | null } {
  const counts = new Map<string, { label: string; count: number }>();
  const unknownBreakdown: Partial<Record<Exclude<FactStatus, 'processed'>, number>> = {};
  let unknownTotal = 0;

  const incUnknown = (status: FactStatus) => {
    const key: Exclude<FactStatus, 'processed'> =
      status === 'processed' ? 'no_value' : status;
    unknownBreakdown[key] = (unknownBreakdown[key] ?? 0) + 1;
    unknownTotal += 1;
  };

  const incKnown = (id: string, label: string) => {
    const prev = counts.get(id);
    if (prev) prev.count += 1;
    else counts.set(id, { label, count: 1 });
  };

  for (const a of assets) {
    if (dimension === 'person.id') {
      if (a.persons.length === 0 || a.person_status !== 'processed') {
        incUnknown(a.person_status);
      } else {
        for (const p of a.persons) incKnown(p, p);
      }
    } else if (dimension === 'photo.place') {
      if (!a.place || a.place_status !== 'processed') {
        incUnknown(a.place_status);
      } else {
        incKnown(a.place, a.place);
      }
    } else if (dimension === 'core.year') {
      if (!a.year) incUnknown('no_value');
      else incKnown(a.year, `${a.year} 年`);
    } else if (dimension === 'core.month') {
      if (a.month_status !== 'processed' || !a.month) incUnknown(a.month_status);
      else incKnown(a.month, `${a.month} 月`);
    } else if (dimension === 'core.kind') {
      if (a.kind_status !== 'processed') incUnknown(a.kind_status);
      else incKnown(a.kind, KIND_LABELS[a.kind] ?? a.kind);
    } else if (dimension === 'collection.id') {
      if (a.collection_ids.length === 0) {
        incUnknown('no_value');
      } else {
        for (const cid of a.collection_ids) {
          const title = collections.find((c) => c.collection_id === cid)?.title ?? cid;
          incKnown(cid, title);
        }
      }
    }
  }

  const known: FacetBucket[] = Array.from(counts.entries())
    .sort((a, b) => b[1].count - a[1].count || a[0].localeCompare(b[0]))
    .map(([bucket_id, v]) => ({
      dimension,
      bucket_id,
      label: v.label,
      count: v.count,
      is_unknown: false,
    }));

  const unknown: FacetBucket | null =
    unknownTotal > 0
      ? {
          dimension,
          bucket_id: UNKNOWN_VALUE_KEY,
          label: '未知 / 无法判定',
          count: unknownTotal,
          is_unknown: true,
          unknown_breakdown: unknownBreakdown,
        }
      : null;

  return { known, unknown };
}

/** Deterministic simulated node_id reflecting path ORDER (unlike asset_id set invariance, §3.2). */
function computeProjectionNodeId(selections: FacetSelection[]): string {
  if (selections.length === 0) return 'node:root';
  const encoded = selections
    .map((s) => `${s.dimension.length}:${s.dimension}=${s.value.length}:${s.value}`)
    .join('/');
  let h = 2166136261;
  for (let i = 0; i < encoded.length; i++) {
    h ^= encoded.charCodeAt(i);
    h = Math.imul(h, 16777619) >>> 0;
  }
  return `node_${h.toString(16).padStart(8, '0')}`;
}

interface Props {
  baseAssets: AssetRecord[];
  matchedAssets: AssetRecord[];
  collections: CollectionItem[];
  selections: FacetSelection[];
  activeDim: FacetDimensionKey;
  onChangeActiveDim: (dim: FacetDimensionKey) => void;
  onAddSelection: (sel: FacetSelection) => void;
  onRemoveAt: (idx: number) => void;
  onMoveSelection: (fromIdx: number, toIdx: number) => void;
  onPopSelection: () => void;
  onClearAll: () => void;
  onSaveAsRule: () => void;
  onSaveAsCollection: () => void;
  compact?: boolean;
}

export const FacetBreadcrumbBar: React.FC<Props> = ({
  matchedAssets,
  collections,
  selections,
  activeDim,
  onChangeActiveDim,
  onAddSelection,
  onRemoveAt,
  onMoveSelection,
  onPopSelection,
  onClearAll,
  onSaveAsRule,
  onSaveAsCollection,
  compact = false,
}) => {
  const allDims: FacetDimensionKey[] = [
    'person.id',
    'photo.place',
    'core.kind',
    'core.year',
    'core.month',
    'collection.id',
  ];

  const { known, unknown } = computeBuckets(matchedAssets, activeDim, collections);
  const nodeId = computeProjectionNodeId(selections);
  const hasSelectionForActiveDim = selections.some((s) => s.dimension === activeDim);

  return (
    <div className="facet-bar" role="region" aria-label="多维分面筛选条">
      <div className="facet-crumb-row">
        <div className="facet-crumbs">
          <button
            type="button"
            className="btn btn-sm"
            onClick={onClearAll}
            title="回到全部结果（清空当前分面条件）"
          >
            <Layers size={12} />
            <span>全部结果</span>
          </button>

          {selections.map((sel, idx) => (
            <React.Fragment key={`${sel.dimension}-${sel.value}-${idx}`}>
              <ChevronRight size={13} style={{ color: 'var(--text-tertiary)' }} />
              <span className={`facet-crumb ${sel.is_unknown ? 'unknown' : ''}`}>
                <span className="facet-crumb-dim">{FACET_DIMENSION_LABELS[sel.dimension]}</span>
                <span>{sel.label}</span>
                <button
                  type="button"
                  className="facet-crumb-btn"
                  disabled={idx === 0}
                  onClick={() => onMoveSelection(idx, idx - 1)}
                  title="左移维度（验证换序后命中相同 asset_id 集合）"
                  aria-label="左移维度"
                >
                  <ArrowLeft size={11} />
                </button>
                <button
                  type="button"
                  className="facet-crumb-btn"
                  disabled={idx === selections.length - 1}
                  onClick={() => onMoveSelection(idx, idx + 1)}
                  title="右移维度（验证换序后命中相同 asset_id 集合）"
                  aria-label="右移维度"
                >
                  <ArrowRight size={11} />
                </button>
                <button
                  type="button"
                  className="facet-crumb-btn"
                  onClick={() => onRemoveAt(idx)}
                  title="移除此中间层"
                  aria-label="移除条件"
                >
                  <X size={11} />
                </button>
              </span>
            </React.Fragment>
          ))}

          {selections.length > 0 && (
            <button
              type="button"
              className="btn btn-ghost btn-sm"
              onClick={onPopSelection}
              title="回上一级"
            >
              <CornerUpLeft size={12} />
              <span>回上一级</span>
            </button>
          )}
        </div>

        <div style={{ display: 'flex', alignItems: 'center', gap: 6, flexWrap: 'wrap' }}>
          <button type="button" className="btn btn-sm" onClick={onSaveAsCollection}>
            保存当前名单
          </button>
          <button type="button" className="btn btn-sm" onClick={onSaveAsRule}>
            <BookmarkPlus size={12} />
            <span>保存动态规则</span>
          </button>
        </div>
      </div>

      {!compact && selections.length >= 2 && (
        <div className="facet-invariance">
          <span className="badge badge-info">换序不变性</span>
          <span>
            当前路径节点 <code className="mono">{nodeId}</code>（随顺序变化），命中资产数{' '}
            <strong className="tabular">{matchedAssets.length}</strong>（相同权限与锚点下，调整任意顺序所得{' '}
            <code className="mono">asset_id</code> 集合完全一致）。
          </span>
        </div>
      )}

      <div className="facet-dim-tabs">
        <span
          style={{
            display: 'inline-flex',
            alignItems: 'center',
            gap: 4,
            fontSize: 11,
            color: 'var(--text-tertiary)',
            marginRight: 2,
          }}
        >
          <ListFilter size={12} />
          改按其他属性：
        </span>
        {allDims.map((dim) => (
          <button
            key={dim}
            type="button"
            className={`pill-tab ${activeDim === dim ? 'active' : ''}`}
            style={{ padding: '3px 9px', fontSize: 11 }}
            onClick={() => onChangeActiveDim(dim)}
          >
            {FACET_DIMENSION_LABELS[dim]}
          </button>
        ))}
      </div>

      <div className="facet-buckets-row">
        {known.map((bucket) => {
          const active = selections.some(
            (s) => s.dimension === bucket.dimension && s.value === bucket.bucket_id
          );
          return (
            <button
              key={bucket.bucket_id}
              type="button"
              className={`bucket-chip ${active ? 'active' : ''}`}
              disabled={hasSelectionForActiveDim && !active && activeDim !== 'person.id' && activeDim !== 'collection.id'}
              onClick={() => {
                if (active) {
                  const idx = selections.findIndex(
                    (s) => s.dimension === bucket.dimension && s.value === bucket.bucket_id
                  );
                  if (idx >= 0) onRemoveAt(idx);
                } else {
                  onAddSelection({
                    dimension: bucket.dimension,
                    value: bucket.bucket_id,
                    label: bucket.label,
                    is_unknown: false,
                  });
                }
              }}
            >
              <span>{bucket.label}</span>
              <span className="bucket-count">{bucket.count}</span>
            </button>
          );
        })}

        {known.length === 0 && !unknown && (
          <span style={{ fontSize: 11, color: 'var(--text-tertiary)' }}>
            当前结果在此维度无可细分值
          </span>
        )}

        {unknown && (
          <>
            {known.length > 0 && <span className="bucket-divider" aria-hidden="true" />}
            <button
              type="button"
              className={`bucket-chip unknown ${
                selections.some((s) => s.dimension === activeDim && s.is_unknown) ? 'active' : ''
              }`}
              title={`未知值独立分组，绝不混入"不在某地/不含某词"。明细：${Object.entries(
                unknown.unknown_breakdown ?? {}
              )
                .map(([k, v]) => `${UNKNOWN_STATUS_LABEL[k as Exclude<FactStatus, 'processed'>]} ${v}`)
                .join('、')}`}
              onClick={() => {
                const idx = selections.findIndex((s) => s.dimension === activeDim && s.is_unknown);
                if (idx >= 0) {
                  onRemoveAt(idx);
                } else {
                  onAddSelection({
                    dimension: activeDim,
                    value: UNKNOWN_VALUE_KEY,
                    label: '未知分组',
                    is_unknown: true,
                  });
                }
              }}
            >
              <HelpCircle size={12} />
              <span>{unknown.label}</span>
              <span className="bucket-count">{unknown.count}</span>
              {unknown.unknown_breakdown && (
                <span style={{ fontSize: 10, opacity: 0.85 }}>
                  (
                  {Object.entries(unknown.unknown_breakdown)
                    .map(([k, v]) => `${UNKNOWN_STATUS_LABEL[k as Exclude<FactStatus, 'processed'>]}:${v}`)
                    .join(' · ')}
                  )
                </span>
              )}
            </button>
          </>
        )}
      </div>
    </div>
  );
};
