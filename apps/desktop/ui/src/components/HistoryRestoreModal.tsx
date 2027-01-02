import React, { useMemo, useState } from 'react';
import {
  AlertTriangle,
  CheckCircle2,
  FolderOutput,
  History,
  Info,
  Pin,
  ShieldCheck,
  X,
} from 'lucide-react';
import { HistoryLayer, HistoryPointView } from '../ipc/types';
import { HistoryLayerBadge } from './StatusBadge';

interface Props {
  points: HistoryPointView[];
  subjectLabel?: string;
  onClose: () => void;
  onCommitRestore: (params: {
    pointId: string;
    pointLabel: string;
    layers: HistoryLayer[];
    mode: 'new_directory' | 'in_place_with_guard' | 'export_plain_dir';
  }) => void;
}

const LAYER_META: Record<
  HistoryLayer,
  { title: string; subtitle: string; warn: string }
> = {
  content: {
    title: '内容层 (content)',
    subtitle: '已保全不可变字节与父版本',
    warn: '不覆盖今天的目录整理；恢复内容会创建新版本 V3。',
  },
  placement: {
    title: '目录层 (placement)',
    subtitle: '入口 ID、路径与同文件链接组',
    warn: '不用昨日字节覆盖今日文件；若目标入口已被其他文件占用则先消歧。',
  },
  semantic: {
    title: '语义层 (semantic)',
    subtitle: '人物、标签、集合、人工纠正与规则',
    warn: '不修改磁盘文件；旧推断不覆盖人工结论，不触发自动归档。',
  },
};

export const HistoryRestoreModal: React.FC<Props> = ({
  points,
  subjectLabel,
  onClose,
  onCommitRestore,
}) => {
  const [selectedPointId, setSelectedPointId] = useState<string>(
    points[2]?.point_id ?? points[0]?.point_id ?? ''
  );
  const [selectedLayers, setSelectedLayers] = useState<Record<HistoryLayer, boolean>>({
    content: false,
    placement: true,
    semantic: false,
  });
  const [restoreMode, setRestoreMode] = useState<
    'new_directory' | 'in_place_with_guard' | 'export_plain_dir'
  >('new_directory');

  const point = useMemo(
    () => points.find((p) => p.point_id === selectedPointId) ?? points[0],
    [points, selectedPointId]
  );

  const activeLayers = (['content', 'placement', 'semantic'] as HistoryLayer[]).filter(
    (l) => selectedLayers[l] && point && point.layers[l].state !== 'unavailable' && point.layers[l].state !== 'expired'
  );

  const toggleLayer = (layer: HistoryLayer) => {
    if (!point) return;
    const st = point.layers[layer].state;
    if (st === 'unavailable' || st === 'expired') return;
    setSelectedLayers((prev) => ({ ...prev, [layer]: !prev[layer] }));
  };

  if (!point) return null;

  return (
    <div className="modal-backdrop" role="dialog" aria-modal="true" aria-labelledby="history-modal-title">
      <div className="modal-dialog">
        <div className="modal-header">
          <div>
            <h2 id="history-modal-title" style={{ display: 'flex', alignItems: 'center', gap: 8 }}>
              <History size={17} style={{ color: 'var(--accent)' }} />
              多层历史时间线与恢复预览（§9.4）
            </h2>
            <p>
              {subjectLabel ? `对象：${subjectLabel} · ` : ''}
              先选择时间点，再独立选择要恢复的层（禁止用当前可写硬链接冒充历史副本）。
            </p>
          </div>
          <button
            type="button"
            className="btn btn-ghost btn-icon"
            onClick={onClose}
            aria-label="关闭历史弹窗"
          >
            <X size={16} />
          </button>
        </div>

        <div className="modal-body">
          <div className="callout info">
            <Info size={14} className="callout-icon" />
            <span>
              <strong>监控不能倒流时间：</strong>程序关闭或短时间多次覆盖前的字节可能未被捕获，首次保护基线前不承诺回退；<strong>历史与独立备份分开计量</strong>，同盘快照无法抵御同盘故障。
            </span>
          </div>

          <div className="history-grid">
            <div>
              <div style={{ fontSize: 11, fontWeight: 600, color: 'var(--text-tertiary)', marginBottom: 6 }}>
                恢复点时间线（按捕获截止点）
              </div>
              <div className="timeline-list">
                {points.map((pt) => {
                  const hasMissing = Object.values(pt.layers).some(
                    (l) => l.state === 'unavailable' || l.state === 'expired'
                  );
                  return (
                    <button
                      key={pt.point_id}
                      type="button"
                      className={`timeline-point-btn ${pt.point_id === point.point_id ? 'active' : ''}`}
                      onClick={() => setSelectedPointId(pt.point_id)}
                    >
                      <div style={{ display: 'flex', alignItems: 'center', justifyContent: 'space-between', gap: 6 }}>
                        <span style={{ fontSize: 12, fontWeight: 600 }}>{pt.label}</span>
                        {pt.pinned && <Pin size={11} style={{ color: 'var(--accent)', flexShrink: 0 }} />}
                      </div>
                      <div style={{ fontSize: 11, color: 'var(--text-tertiary)' }} className="tabular">
                        {pt.captured_at} · <code className="mono">{pt.point_id}</code>
                      </div>
                      <div className="tag-row" style={{ marginTop: 2 }}>
                        <span className="badge badge-neutral" style={{ fontSize: 10 }}>
                          {pt.consistency === 'single_root_best_effort'
                            ? '单根一致'
                            : pt.consistency === 'atomic_verified'
                              ? '原子校验'
                              : '多卷部分对齐'}
                        </span>
                        {hasMissing && (
                          <span className="badge badge-danger" style={{ fontSize: 10 }}>
                            含缺失层
                          </span>
                        )}
                      </div>
                    </button>
                  );
                })}
              </div>
            </div>

            <div style={{ display: 'flex', flexDirection: 'column', gap: 12 }}>
              <div>
                <div style={{ fontSize: 11, fontWeight: 600, color: 'var(--text-tertiary)', marginBottom: 6 }}>
                  选择要恢复的历史层（每层独立标注状态，不以单一绿灯遮盖缺失）
                </div>
                <div className="layer-toggle-grid">
                  {(['content', 'placement', 'semantic'] as HistoryLayer[]).map((layerKey) => {
                    const ls = point.layers[layerKey];
                    const disabled = ls.state === 'unavailable' || ls.state === 'expired';
                    const checked = !disabled && selectedLayers[layerKey];
                    return (
                      <div
                        key={layerKey}
                        className={`layer-card ${checked ? 'checked' : ''} ${disabled ? 'disabled' : ''}`}
                        onClick={() => toggleLayer(layerKey)}
                        role="checkbox"
                        aria-checked={checked}
                        aria-disabled={disabled}
                        tabIndex={disabled ? -1 : 0}
                        onKeyDown={(e) => {
                          if ((e.key === 'Enter' || e.key === ' ') && !disabled) {
                            e.preventDefault();
                            toggleLayer(layerKey);
                          }
                        }}
                      >
                        <div style={{ display: 'flex', alignItems: 'center', justifyContent: 'space-between', gap: 4 }}>
                          <span style={{ fontSize: 12, fontWeight: 600 }}>
                            {LAYER_META[layerKey].title.split(' ')[0]}
                          </span>
                          <input
                            type="checkbox"
                            checked={checked}
                            disabled={disabled}
                            onChange={() => {}}
                            aria-label={LAYER_META[layerKey].title}
                          />
                        </div>
                        <HistoryLayerBadge state={ls.state} />
                        <div style={{ fontSize: 10, color: 'var(--text-tertiary)' }}>
                          {ls.backend} · seq≤{ls.cutoff_seq}
                        </div>
                      </div>
                    );
                  })}
                </div>
              </div>

              {point.caveat && (
                <div className="callout warn">
                  <AlertTriangle size={13} className="callout-icon" />
                  <span>{point.caveat}</span>
                </div>
              )}

              <div>
                <div style={{ fontSize: 11, fontWeight: 600, color: 'var(--text-tertiary)', marginBottom: 6 }}>
                  差异预览（所选层 vs 当前状态）
                </div>
                <div className="diff-list">
                  {(['content', 'placement', 'semantic'] as HistoryLayer[]).map((layerKey) => {
                    const ls = point.layers[layerKey];
                    const isSelected = activeLayers.includes(layerKey);
                    if (!isSelected && ls.state === 'verified') return null;
                    return (
                      <div key={layerKey} style={{ display: 'flex', flexDirection: 'column', gap: 4 }}>
                        <div style={{ fontSize: 11, fontWeight: 600, color: 'var(--text-secondary)' }}>
                          {LAYER_META[layerKey].title}{' '}
                          {!isSelected && <span style={{ color: 'var(--status-danger-text)' }}>（未选 / 不可恢复）</span>}
                        </div>
                        {ls.diff_items.map((d, idx) => (
                          <div key={idx} className="diff-item">
                            <div style={{ display: 'flex', flexDirection: 'column', gap: 1 }}>
                              <span className="mono" style={{ fontWeight: 560 }}>{d.path_or_label}</span>
                              <span style={{ color: 'var(--text-tertiary)', fontSize: 11 }}>{d.detail}</span>
                            </div>
                            <span
                              className={`badge badge-${
                                d.change === 'add'
                                  ? 'ok'
                                  : d.change === 'remove' || d.change === 'missing'
                                    ? 'danger'
                                    : d.change === 'overwrite'
                                      ? 'warn'
                                      : 'info'
                              }`}
                            >
                              {d.change === 'add'
                                ? '新增'
                                : d.change === 'remove'
                                  ? '移除'
                                  : d.change === 'overwrite'
                                    ? '新版本'
                                    : d.change === 'hardlink'
                                      ? '硬链接组'
                                      : '缺失'}
                            </span>
                          </div>
                        ))}
                      </div>
                    );
                  })}
                  {activeLayers.length === 0 && (
                    <div className="callout warn">
                      <AlertTriangle size={13} className="callout-icon" />
                      <span>请至少选择一个状态为 verified 或 partial 的历史层。</span>
                    </div>
                  )}
                </div>
              </div>

              <div>
                <div style={{ fontSize: 11, fontWeight: 600, color: 'var(--text-tertiary)', marginBottom: 6 }}>
                  恢复目标方式
                </div>
                <div style={{ display: 'flex', flexDirection: 'column', gap: 6 }}>
                  <label className="checkbox-label">
                    <input
                      type="radio"
                      name="restoreMode"
                      checked={restoreMode === 'new_directory'}
                      onChange={() => setRestoreMode('new_directory')}
                    />
                    <span>
                      <strong>恢复到新位置（安全默认）</strong> — 不触碰当前工作树
                    </span>
                  </label>
                  <label className="checkbox-label">
                    <input
                      type="radio"
                      name="restoreMode"
                      checked={restoreMode === 'in_place_with_guard'}
                      onChange={() => setRestoreMode('in_place_with_guard')}
                    />
                    <span>
                      <strong>原位应用</strong> — 自动先建立当前保护点，再复核版本并写入新记录
                    </span>
                  </label>
                  <label className="checkbox-label">
                    <input
                      type="radio"
                      name="restoreMode"
                      checked={restoreMode === 'export_plain_dir'}
                      onChange={() => setRestoreMode('export_plain_dir')}
                    />
                    <span>
                      <strong>按日期导出普通目录（N08）</strong> — 脱离本软件可读；不硬链接回历史库，不支持硬链接时报告展开大小
                    </span>
                  </label>
                </div>
              </div>
            </div>
          </div>
        </div>

        <div className="modal-footer">
          <div style={{ fontSize: 11, color: 'var(--text-tertiary)', display: 'flex', alignItems: 'center', gap: 6 }}>
            <ShieldCheck size={13} />
            <span>未还原项将完整进入 §9.2 JSON/人类报告，绝不静默跳过。</span>
          </div>
          <div style={{ display: 'flex', gap: 8 }}>
            <button type="button" className="btn" onClick={onClose}>
              取消
            </button>
            <button
              type="button"
              className="btn btn-primary"
              disabled={activeLayers.length === 0}
              onClick={() =>
                onCommitRestore({
                  pointId: point.point_id,
                  pointLabel: point.label,
                  layers: activeLayers,
                  mode: restoreMode,
                })
              }
            >
              {restoreMode === 'export_plain_dir' ? <FolderOutput size={13} /> : <CheckCircle2 size={13} />}
              <span>生成恢复命令预览</span>
            </button>
          </div>
        </div>
      </div>
    </div>
  );
};
