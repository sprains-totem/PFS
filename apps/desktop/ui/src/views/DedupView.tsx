import React from 'react';
import { Calculator, HardDrive, Info, Lock, ShieldCheck } from 'lucide-react';
import { computeDedupMetrics, countRecordWorkingNote } from '../ipc/client';
import { DedupGroupView } from '../ipc/types';
import { formatBytes } from '../utils/format';

interface Props {
  groups: DedupGroupView[];
  stats: {
    total_full_reads: number;
    total_prefilter_reads: number;
    skipped_unique_size_files: number;
    hardlink_collapsed_entries: number;
  };
  onTogglePinnedKeep: (groupId: string, recordId: string) => void;
  onToggleRoleBackup: (groupId: string, recordId: string) => void;
}

export const DedupView: React.FC<Props> = ({
  groups,
  stats,
  onTogglePinnedKeep,
  onToggleRoleBackup,
}) => {
  const totals = groups.reduce(
    (acc, g) => {
      const m = computeDedupMetrics(g);
      return {
        entries: acc.entries + m.totalEntries,
        records: acc.records + m.uniqueRecords,
        redundantBytes: acc.redundantBytes + m.logicalRedundantBytes,
        backupBytes: acc.backupBytes + m.backupBytes,
        replaceable: acc.replaceable + m.replaceableCount,
      };
    },
    { entries: 0, records: 0, redundantBytes: 0, backupBytes: 0, replaceable: 0 }
  );

  return (
    <>
      <div className="callout info">
        <Info size={14} className="callout-icon" />
        <span>
          <strong>先说清有几份、各自在哪、为什么保留，再谈能省多少空间（附录 E）：</strong>
          同一文件记录的多个硬链接先归并（不计为重复）；独立备份严格排除在 <strong>W</strong> 和 <strong>C</strong> 之外；首版查重默认只读，不自动删改或强行硬链接。
        </span>
      </div>

      <div className="metrics-row">
        <div className="metric-box">
          <span className="metric-label">已知入口数 / 独立文件记录数</span>
          <span className="metric-value">
            {totals.entries} <span style={{ fontSize: 14, color: 'var(--text-tertiary)', fontWeight: 500 }}>/ {totals.records}</span>
          </span>
          <span className="metric-sub">已折叠 {stats.hardlink_collapsed_entries} 个同 inode 硬链接入口</span>
        </div>
        <div className="metric-box">
          <span className="metric-label">逻辑重复字节（非实际释放）</span>
          <span className="metric-value">{formatBytes(totals.redundantBytes)}</span>
          <span className="metric-sub">合计可替代数：{totals.replaceable} 份独立工作记录</span>
        </div>
        <div className="metric-box">
          <span className="metric-label">受保护独立备份（不参与抵扣）</span>
          <span className="metric-value">{formatBytes(totals.backupBytes)}</span>
          <span className="metric-sub">不计入 W、C，不产生清理建议</span>
        </div>
        <div className="metric-box">
          <span className="metric-label">实际可释放空间变化</span>
          <span className="metric-value" style={{ fontSize: 18 }}>未知</span>
          <span className="metric-sub">快照 / CoW / 回收站未核验前不冒充已释放</span>
        </div>
        <div className="metric-box">
          <span className="metric-label">本轮完整读取次数 (D01)</span>
          <span className="metric-value">{stats.total_full_reads}</span>
          <span className="metric-sub">跳过唯一长度文件 {stats.skipped_unique_size_files} 个（0 次全读）</span>
        </div>
      </div>

      <div className="formula-banner">
        <div style={{ display: 'flex', alignItems: 'center', gap: 8, fontSize: 13 }}>
          <Calculator size={15} style={{ color: 'var(--accent)' }} />
          <span>
            精确容量账公式（附录 E.7）：
            <code className="mono" style={{ fontWeight: 650, marginLeft: 4 }}>
              可替代数 = min(C, max(0, W − 1))
            </code>
          </span>
        </div>
        <span style={{ fontSize: 11, color: 'var(--text-tertiary)' }}>
          W = 已核验且在线的独立工作文件记录 · C = 其中可整份替代且未标记保留 · 可切换下方勾选实时验证公式
        </span>
      </div>

      {groups.map((group) => {
        const m = computeDedupMetrics(group);
        return (
          <div key={group.group_id} className="surface-card surface-pad" style={{ display: 'flex', flexDirection: 'column', gap: 12 }}>
            <div style={{ display: 'flex', alignItems: 'flex-start', justifyContent: 'space-between', gap: 12, flexWrap: 'wrap' }}>
              <div>
                <div style={{ fontSize: 14, fontWeight: 650 }}>{group.label}</div>
                <div style={{ fontSize: 11, color: 'var(--text-tertiary)', marginTop: 2 }} className="mono">
                  单份大小 {formatBytes(group.size_bytes)} · {group.plain_sha256}
                </div>
              </div>
              <div className="tag-row">
                <span className="badge badge-neutral tabular">W = {m.W}</span>
                <span className="badge badge-info tabular">C = {m.C}</span>
                <span className={`badge ${m.replaceableCount > 0 ? 'badge-warn' : 'badge-ok'} tabular`}>
                  可替代数 = min({m.C}, max(0, {m.W}−1)) = {m.replaceableCount}
                </span>
                <span className="badge badge-neutral tabular">
                  逻辑冗余 {formatBytes(m.logicalRedundantBytes)}
                </span>
                {m.backupCount > 0 && (
                  <span className="badge badge-backup tabular">
                    <ShieldCheck size={11} />
                    独立备份 {m.backupCount}（已排除）
                  </span>
                )}
              </div>
            </div>

            {group.similar_note && (
              <div className="callout">
                <Info size={13} className="callout-icon" />
                <span>{group.similar_note}</span>
              </div>
            )}

            <div className="data-table-wrap">
              <table className="data-table">
                <thead>
                  <tr>
                    <th>文件记录 / 卷范围</th>
                    <th>已知入口（硬链接先归并）</th>
                    <th>角色与计入规则</th>
                    <th>操作（仅预览标记，不删文件）</th>
                  </tr>
                </thead>
                <tbody>
                  {group.records.map((rec) => (
                    <tr key={rec.record_id}>
                      <td>
                        <div style={{ display: 'flex', alignItems: 'center', gap: 6, fontWeight: 560 }}>
                          {rec.role === 'independent_backup' ? (
                            <ShieldCheck size={13} style={{ color: 'var(--status-backup-text)' }} />
                          ) : (
                            <HardDrive size={13} style={{ color: 'var(--text-tertiary)' }} />
                          )}
                          <span className="mono">{rec.file_id}</span>
                        </div>
                        <div style={{ fontSize: 11, color: 'var(--text-tertiary)', marginTop: 2 }} className="mono">
                          {rec.volume_scope}
                        </div>
                      </td>
                      <td>
                        <div style={{ display: 'flex', flexDirection: 'column', gap: 2 }}>
                          {rec.entries.slice(0, 3).map((e) => (
                            <span key={e} className="mono" style={{ fontSize: 11 }}>{e}</span>
                          ))}
                          {rec.entries.length > 3 && (
                            <span style={{ fontSize: 11, color: 'var(--text-tertiary)' }}>
                              …共 {rec.entries.length} 个入口（同一文件记录，折叠不算多份重复）
                            </span>
                          )}
                        </div>
                      </td>
                      <td>
                        <div style={{ display: 'flex', flexDirection: 'column', gap: 4 }}>
                          <span
                            className={`badge ${
                              rec.role === 'independent_backup'
                                ? 'badge-backup'
                                : rec.is_pinned_keep
                                  ? 'badge-ok'
                                  : 'badge-warn'
                            }`}
                          >
                            {countRecordWorkingNote(rec)}
                          </span>
                          <span style={{ fontSize: 11, color: 'var(--text-tertiary)' }}>{rec.display_note}</span>
                        </div>
                      </td>
                      <td>
                        <div style={{ display: 'flex', flexDirection: 'column', gap: 5 }}>
                          <label className="checkbox-label">
                            <input
                              type="checkbox"
                              checked={rec.is_pinned_keep}
                              disabled={rec.role === 'independent_backup'}
                              onChange={() => onTogglePinnedKeep(group.group_id, rec.record_id)}
                            />
                            <span style={{ display: 'inline-flex', alignItems: 'center', gap: 3 }}>
                              <Lock size={11} />
                              标记「保留」
                            </span>
                          </label>
                          <label className="checkbox-label">
                            <input
                              type="checkbox"
                              checked={rec.role === 'independent_backup'}
                              onChange={() => onToggleRoleBackup(group.group_id, rec.record_id)}
                            />
                            <span>设为独立备份</span>
                          </label>
                        </div>
                      </td>
                    </tr>
                  ))}
                </tbody>
              </table>
            </div>

            <div style={{ fontSize: 11, color: 'var(--text-tertiary)' }}>
              预计可释放空间：<strong style={{ color: 'var(--text-secondary)' }}>未知</strong>（{group.reclaim_unknown_reason}）
            </div>
          </div>
        );
      })}
    </>
  );
};
