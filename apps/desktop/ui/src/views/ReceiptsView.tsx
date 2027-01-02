import React, { useState } from 'react';
import { FlaskConical, Info } from 'lucide-react';
import { CommandPreviewInput, CommandReceiptRecord, OperationState } from '../ipc/types';
import { BackupCoverageBadge, OperationStatusBadge } from '../components/StatusBadge';

interface Props {
  receipts: CommandReceiptRecord[];
  onLaunchDemoCommand: (input: CommandPreviewInput) => void;
  onSelectAsset?: (assetId: string) => void;
}

const FILTER_OPTIONS: { id: 'all' | OperationState; label: string }[] = [
  { id: 'all', label: '全部回执' },
  { id: 'committed_remote', label: '已同步提交' },
  { id: 'pending_publish', label: '本地已受理·待发布' },
  { id: 'committed_local', label: '仅本机' },
  { id: 'conflict', label: '冲突' },
  { id: 'needs_review', label: '待核对' },
  { id: 'rejected', label: '已拒绝' },
];

export const ReceiptsView: React.FC<Props> = ({
  receipts,
  onLaunchDemoCommand,
  onSelectAsset,
}) => {
  const [filter, setFilter] = useState<'all' | OperationState>('all');

  const visible =
    filter === 'all'
      ? receipts
      : receipts.filter((r) =>
          filter === 'pending_publish'
            ? r.state === 'pending_publish' || r.state === 'accepted_local'
            : r.state === filter
        );

  return (
    <>
      <div className="callout info">
        <Info size={14} className="callout-icon" />
        <span>
          <strong>回执分阶段语义（§8.1 / RECEIPT）：</strong>
          <code>local_acceptance</code>（<code>accepted_local / pending_publish</code>）只代表本机已记录，绝不代表跨端同步成功；传输层的 <code>unknown</code> 映射为 <code>needs_review</code>；只有指定发布者带 <code>(epoch, seq)</code> 的 <code>committed_remote</code> 才关闭待发布操作。
        </span>
      </div>

      {/* Interactive Command Preview->Commit->Receipt Launcher */}
      <div className="surface-card surface-pad" style={{ display: 'flex', flexDirection: 'column', gap: 10 }}>
        <div style={{ display: 'flex', alignItems: 'center', gap: 7, fontSize: 13, fontWeight: 640 }}>
          <FlaskConical size={15} style={{ color: 'var(--accent)' }} />
          交互式命令演练器（验证 v1/v2 双版本规则）
        </div>
        <div style={{ display: 'flex', gap: 8, flexWrap: 'wrap' }}>
          <button
            type="button"
            className="btn btn-sm btn-primary"
            onClick={() =>
              onLaunchDemoCommand({
                title: 'v2 entry.update（原子改名+移动，双版本校验 R02b）',
                kind: 'entry.update',
                entity: 'entry',
                entity_id: 'ent-exp-1',
                asset_id: 'ast-expense-sheet',
                command_schema: 2,
                expected_name_rev: 5,
                expected_parent_rev: 2,
                payload: { name: '2026Q4报销汇总.xlsx', parent_entry_id: 'dir-reimburse-q4' },
                is_managed: true,
                scope_summary: '仅更新入口 ent-exp-1，目标目录内按规范化 name_key 检查重名。',
                affected_count: 1,
                consequence_text: '若任一版本过期或目标目录重名，整笔原子回滚且两个 rev 均不递增。',
              })
            }
          >
            演练 v2 原子联合更新
          </button>
          <button
            type="button"
            className="btn btn-sm"
            onClick={() =>
              onLaunchDemoCommand({
                title: 'v1 旧版 entry.reparent（应被 UNSUPPORTED_COMMAND_SCHEMA 拒绝）',
                kind: 'entry.reparent',
                entity: 'entry',
                entity_id: 'ent-inv-1',
                asset_id: 'ast-invoice-01',
                command_schema: 1,
                base_rev: 2,
                payload: { parent_entry_id: 'dir-reimburse-archive' },
                is_managed: true,
                scope_summary: '模拟旧版客户端仅携 base_rev 发起移动请求（R02a）。',
                affected_count: 1,
                consequence_text: '不得猜测 base_rev 对应哪条版本链，一律拒绝且父目录不变。',
              })
            }
          >
            演练 v1 旧移动（拒绝）
          </button>
          <button
            type="button"
            className="btn btn-sm"
            onClick={() =>
              onLaunchDemoCommand({
                title: '双端并发移动冲突（conflict 演练）',
                kind: 'entry.reparent',
                entity: 'entry',
                entity_id: 'ent-note-1',
                asset_id: 'ast-notes-conflict',
                command_schema: 2,
                expected_parent_rev: 9,
                payload: { parent_entry_id: 'dir-work-archive' },
                is_managed: true,
                scope_summary: '基于过期 parent_rev=9 提交移动（R02）。',
                affected_count: 1,
                consequence_text: '发布者将保留双方目标路径，不按设备时间覆盖。',
                simulate_outcome: 'conflict',
              })
            }
          >
            演练发布者冲突
          </button>
        </div>
      </div>

      <div className="pill-strip">
        {FILTER_OPTIONS.map((opt) => (
          <button
            key={opt.id}
            type="button"
            className={`pill-tab ${filter === opt.id ? 'active' : ''}`}
            onClick={() => setFilter(opt.id)}
          >
            {opt.label}
          </button>
        ))}
      </div>

      <div className="data-table-wrap">
        <table className="data-table">
          <thead>
            <tr>
              <th>操作 / op_id</th>
              <th>状态徽章与回执层级</th>
              <th>(epoch, seq) / 版本</th>
              <th>细节与冲突对比</th>
            </tr>
          </thead>
          <tbody>
            {visible.map((rec) => (
              <tr key={rec.op_id}>
                <td style={{ minWidth: 210 }}>
                  <div
                    style={{
                      fontWeight: 580,
                      cursor: rec.asset_id && onSelectAsset ? 'pointer' : 'default',
                      color: rec.asset_id ? 'var(--accent-text)' : 'var(--text-primary)',
                    }}
                    onClick={() => rec.asset_id && onSelectAsset?.(rec.asset_id)}
                  >
                    {rec.title}
                  </div>
                  <div className="mono" style={{ fontSize: 10, color: 'var(--text-tertiary)', marginTop: 2 }}>
                    {rec.op_id} · schema v{rec.command_schema} · {rec.created_at}
                  </div>
                  <div className="mono" style={{ fontSize: 10, color: 'var(--text-tertiary)' }}>
                    {rec.request_digest}
                  </div>
                </td>
                <td>
                  <div style={{ display: 'flex', flexDirection: 'column', gap: 4, alignItems: 'flex-start' }}>
                    <OperationStatusBadge state={rec.state} />
                    <BackupCoverageBadge covered={Boolean(rec.backup_covered)} />
                    <span className="badge badge-neutral" style={{ fontSize: 10 }}>
                      {rec.receipt_kind} · {rec.decision_source ?? 'none (awaiting publisher)'}
                    </span>
                  </div>
                </td>
                <td className="mono tabular" style={{ fontSize: 11 }}>
                  {rec.epoch && rec.seq !== null ? (
                    <div>({rec.epoch}, #{rec.seq})</div>
                  ) : (
                    <div style={{ color: 'var(--text-tertiary)' }}>无发布者序号</div>
                  )}
                  {rec.expected_name_rev !== undefined && <div>name_rev={rec.expected_name_rev}</div>}
                  {rec.expected_parent_rev !== undefined && <div>parent_rev={rec.expected_parent_rev}</div>}
                  {rec.base_rev !== undefined && <div>v1 base_rev={rec.base_rev}</div>}
                </td>
                <td style={{ maxWidth: 360 }}>
                  <div style={{ color: 'var(--text-secondary)', lineHeight: 1.5 }}>{rec.detail}</div>
                  {rec.error_code && (
                    <div style={{ marginTop: 4 }}>
                      <span className="badge badge-danger mono">{rec.error_code}</span>
                    </div>
                  )}
                  {rec.conflict_pair && (
                    <div
                      style={{
                        marginTop: 6,
                        padding: '6px 8px',
                        borderRadius: 6,
                        border: '1px solid var(--status-danger-border)',
                        background: 'var(--status-danger-bg)',
                        color: 'var(--status-danger-text)',
                        fontSize: 11,
                      }}
                    >
                      <div><strong>本机：</strong><code className="mono">{rec.conflict_pair.ours}</code></div>
                      <div><strong>对端 ({rec.conflict_pair.remote_device})：</strong><code className="mono">{rec.conflict_pair.theirs}</code></div>
                    </div>
                  )}
                </td>
              </tr>
            ))}
          </tbody>
        </table>
      </div>
    </>
  );
};
