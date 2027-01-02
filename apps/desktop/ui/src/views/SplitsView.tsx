import React, { useState } from 'react';
import {
  AlertTriangle,
  CheckCircle2,
  GitFork,
  PauseCircle,
  RefreshCw,
} from 'lucide-react';
import { LinkSplitRecord, SplitResolutionDecision } from '../ipc/types';
import { formatBytes } from '../utils/format';

interface Props {
  splits: LinkSplitRecord[];
  onResolveSplit: (
    splitId: string,
    decision: SplitResolutionDecision,
    selectedPaths: string[]
  ) => void;
}

const DECISION_LABELS: Record<SplitResolutionDecision, string> = {
  adopt_b_as_new_version: '① 以 B 为新版本并更新选中入口',
  fork_b_independent_asset: '② 让 B 成为独立 Asset（A 保持原样）',
  restore_a_keep_b: '③ 保留 B 历史并恢复 A',
  defer: '④ 暂不决定（继续冻结自动改链）',
};

export const SplitsView: React.FC<Props> = ({ splits, onResolveSplit }) => {
  const [selectedPeers, setSelectedPeers] = useState<Record<string, Record<string, boolean>>>({
    'spl-contract-01': {
      '客户/合同.docx': true,
      '项目/合同.docx': false,
    },
  });

  const togglePeer = (splitId: string, path: string) => {
    setSelectedPeers((prev) => ({
      ...prev,
      [splitId]: {
        ...(prev[splitId] ?? {}),
        [path]: !prev[splitId]?.[path],
      },
    }));
  };

  return (
    <>
      <div className="callout warn">
        <AlertTriangle size={14} className="callout-icon" />
        <span>
          <strong>外部编辑与硬链接分裂处理（§8.5 / N05）：</strong>
          常见编辑器会以“写临时文件再替换路径”保存，导致该入口指向新文件记录 B 而其他硬链接仍是旧文件记录 A。发现分裂时已自动保全双方，并暂停该组自动改链、覆盖同步和清理。
        </span>
      </div>

      {splits.map((split) => {
        const peerMap = selectedPeers[split.split_id] ?? {};
        const checkedPaths = split.untouched_entries.filter((p) => peerMap[p]);
        return (
          <div key={split.split_id} className="surface-card surface-pad" style={{ display: 'flex', flexDirection: 'column', gap: 14 }}>
            <div style={{ display: 'flex', alignItems: 'flex-start', justifyContent: 'space-between', gap: 12, flexWrap: 'wrap' }}>
              <div>
                <div style={{ display: 'flex', alignItems: 'center', gap: 8 }}>
                  <GitFork size={16} style={{ color: split.state === 'resolved' ? 'var(--status-ok-text)' : 'var(--status-warn-text)' }} />
                  <h2 style={{ margin: 0, fontSize: 15, fontWeight: 650 }}>{split.title}</h2>
                </div>
                <div style={{ fontSize: 11, color: 'var(--text-tertiary)', marginTop: 4 }}>
                  检出时间 {split.detected_at} · <code className="mono">{split.split_id}</code> · {split.diff_summary}
                </div>
              </div>
              {split.state === 'resolved' ? (
                <span className="badge badge-ok">
                  <CheckCircle2 size={11} />
                  已记录决议：{split.decision ? DECISION_LABELS[split.decision] : ''}
                </span>
              ) : (
                <span className="badge badge-warn">
                  <PauseCircle size={11} />
                  待决定 · 已暂停自动改链与覆盖同步
                </span>
              )}
            </div>

            <div className="split-compare-grid">
              <div className="compare-box">
                <div style={{ display: 'flex', alignItems: 'center', justifyContent: 'space-between' }}>
                  <strong style={{ fontSize: 13 }}>保留侧 A（未变入口）</strong>
                  <span className="badge badge-neutral mono">{split.before.file_id}</span>
                </div>
                <div style={{ fontSize: 11, color: 'var(--text-secondary)' }}>{split.before.rev_label}</div>
                <div className="mono" style={{ fontSize: 11, color: 'var(--text-tertiary)' }}>
                  {split.before.sha256} · {formatBytes(split.before.size_bytes)}
                </div>
                <div style={{ fontSize: 11, color: 'var(--text-tertiary)' }}>修改时间：{split.before.modified_at}</div>
                <div style={{ display: 'flex', flexDirection: 'column', gap: 4, marginTop: 2 }}>
                  <span style={{ fontSize: 11, fontWeight: 600, color: 'var(--text-secondary)' }}>
                    勾选若选 ①/③ 时同步更新的入口（仅限空间内路径）：
                  </span>
                  {split.untouched_entries.map((p) => (
                    <label key={p} className="checkbox-label">
                      <input
                        type="checkbox"
                        checked={Boolean(peerMap[p])}
                        onChange={() => togglePeer(split.split_id, p)}
                      />
                      <span className="mono">{p}</span>
                    </label>
                  ))}
                </div>
              </div>

              <div className="compare-box" style={{ borderColor: 'var(--accent-border)', background: 'var(--accent-soft)' }}>
                <div style={{ display: 'flex', alignItems: 'center', justifyContent: 'space-between' }}>
                  <strong style={{ fontSize: 13, color: 'var(--accent-text)' }}>分裂侧 B（新替换路径）</strong>
                  <span className="badge badge-info mono">{split.after.file_id}</span>
                </div>
                <div style={{ fontSize: 11, color: 'var(--text-secondary)' }}>{split.after.rev_label}</div>
                <div className="mono" style={{ fontSize: 11, color: 'var(--text-tertiary)' }}>
                  {split.after.sha256} · {formatBytes(split.after.size_bytes)}
                </div>
                <div style={{ fontSize: 11, color: 'var(--text-tertiary)' }}>修改时间：{split.after.modified_at}</div>
                <div style={{ marginTop: 4 }}>
                  <span style={{ fontSize: 11, fontWeight: 600, color: 'var(--text-secondary)' }}>当前已分离入口：</span>
                  <div className="mono" style={{ fontSize: 12, fontWeight: 600, marginTop: 3 }}>
                    {split.edited_entry}
                  </div>
                </div>
                <div style={{ fontSize: 11, color: 'var(--text-tertiary)' }}>
                  不会提前认定 B 是 A 的子版本，也不因字节相同自动重新硬链接。
                </div>
              </div>
            </div>

            <div style={{ display: 'flex', alignItems: 'center', gap: 8, flexWrap: 'wrap' }}>
              <button
                type="button"
                className="btn btn-primary btn-sm"
                onClick={() => onResolveSplit(split.split_id, 'adopt_b_as_new_version', checkedPaths)}
              >
                <RefreshCw size={12} />
                <span>① 以 B 为新版本并更新所选入口（{checkedPaths.length}）</span>
              </button>
              <button
                type="button"
                className="btn btn-sm"
                onClick={() => onResolveSplit(split.split_id, 'fork_b_independent_asset', [split.edited_entry])}
              >
                <GitFork size={12} />
                <span>② 让 B 成为独立 Asset</span>
              </button>
              <button
                type="button"
                className="btn btn-sm"
                onClick={() => onResolveSplit(split.split_id, 'restore_a_keep_b', checkedPaths)}
              >
                ③ 保留 B 历史并恢复 A
              </button>
              <button
                type="button"
                className="btn btn-ghost btn-sm"
                onClick={() => onResolveSplit(split.split_id, 'defer', [])}
              >
                ④ 暂不决定
              </button>
            </div>
          </div>
        );
      })}
    </>
  );
};
