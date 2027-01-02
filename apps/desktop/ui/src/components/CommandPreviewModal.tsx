import React, { useMemo, useState } from 'react';
import {
  AlertTriangle,
  CheckCircle2,
  Clock,
  FileCode2,
  Send,
  ShieldCheck,
  X,
} from 'lucide-react';
import {
  buildLocalAcceptanceReceipt,
  resolveTerminalReceipt,
  validateCommandSchema,
} from '../ipc/client';
import { CommandPreviewInput, CommandReceiptRecord } from '../ipc/types';
import { OperationStatusBadge } from './StatusBadge';

interface Props {
  input: CommandPreviewInput;
  spaceId: string;
  epoch: string | null;
  nextSeq: number;
  onClose: () => void;
  onCompleteReceipt: (receipt: CommandReceiptRecord, isFinal: boolean) => void;
}

export const CommandPreviewModal: React.FC<Props> = ({
  input,
  spaceId,
  epoch,
  nextSeq,
  onClose,
  onCompleteReceipt,
}) => {
  const [phase, setPhase] = useState<'preview' | 'accepted' | 'resolved'>('preview');
  const [acceptedReceipt, setAcceptedReceipt] = useState<CommandReceiptRecord | null>(null);
  const [terminalReceipt, setTerminalReceipt] = useState<CommandReceiptRecord | null>(null);
  const [simulateOutcome, setSimulateOutcome] = useState<'auto' | 'conflict' | 'needs_review'>(
    input.simulate_outcome ?? 'auto'
  );
  const [renameValue, setRenameValue] = useState(
    String(input.payload.name ?? '')
  );

  const effectiveInput: CommandPreviewInput = useMemo(() => {
    if (input.kind === 'entry.rename' || input.kind === 'entry.update') {
      return {
        ...input,
        payload: { ...input.payload, name: renameValue || input.payload.name },
      };
    }
    return input;
  }, [input, renameValue]);

  const draftOpId = useMemo(
    () => `op-ui-${Math.random().toString(16).slice(2, 8)}`,
    []
  );

  const previewAccepted = useMemo(
    () => buildLocalAcceptanceReceipt(effectiveInput, spaceId, draftOpId),
    [effectiveInput, spaceId, draftOpId]
  );

  const schemaCheck = useMemo(
    () => validateCommandSchema(previewAccepted.command_json),
    [previewAccepted]
  );

  const handleAcceptLocal = () => {
    setAcceptedReceipt(previewAccepted);
    setPhase('accepted');
    onCompleteReceipt(previewAccepted, false);
  };

  const handleAwaitPublisher = () => {
    const base = acceptedReceipt ?? previewAccepted;
    const term = resolveTerminalReceipt(
      base,
      effectiveInput.is_managed,
      epoch,
      nextSeq,
      simulateOutcome
    );
    setTerminalReceipt(term);
    setPhase('resolved');
    onCompleteReceipt(term, true);
  };

  return (
    <div className="modal-backdrop" role="dialog" aria-modal="true" aria-labelledby="cmd-modal-title">
      <div className="modal-dialog narrow">
        <div className="modal-header">
          <div>
            <h2 id="cmd-modal-title" style={{ display: 'flex', alignItems: 'center', gap: 8 }}>
              <FileCode2 size={16} style={{ color: 'var(--accent)' }} />
              命令预览 → 本地受理 → 权威回执（§8.1）
            </h2>
            <p>{effectiveInput.title}</p>
          </div>
          <button
            type="button"
            className="btn btn-ghost btn-icon"
            onClick={onClose}
            aria-label="关闭命令预览"
          >
            <X size={16} />
          </button>
        </div>

        <div className="modal-body">
          {/* 3-step lifecycle tracker */}
          <div className="step-track">
            <div className={`step-node ${phase === 'preview' ? 'active' : 'done'}`}>
              <div style={{ fontWeight: 650 }}>1. 预览与校验</div>
              <div style={{ fontSize: 10, opacity: 0.85 }}>schema v{effectiveInput.command_schema} · {effectiveInput.affected_count} 项</div>
            </div>
            <div
              className={`step-node ${
                phase === 'accepted' ? 'active' : phase === 'resolved' ? 'done' : ''
              }`}
            >
              <div style={{ fontWeight: 650 }}>2. 本地事务受理</div>
              <div style={{ fontSize: 10, opacity: 0.85 }}>
                {effectiveInput.is_managed ? 'pending_publish（非同步终态）' : 'accepted_local'}
              </div>
            </div>
            <div
              className={`step-node ${
                phase === 'resolved'
                  ? terminalReceipt?.state === 'committed_remote' ||
                    terminalReceipt?.state === 'committed_local'
                    ? 'done'
                    : terminalReceipt?.state === 'needs_review'
                      ? 'warn'
                      : 'danger'
                  : ''
              }`}
            >
              <div style={{ fontWeight: 650 }}>3. 回执决议</div>
              <div style={{ fontSize: 10, opacity: 0.85 }}>
                {terminalReceipt ? terminalReceipt.receipt_kind : '等待终态'}
              </div>
            </div>
          </div>

          <div className="callout">
            <ShieldCheck size={14} className="callout-icon" />
            <div>
              <div><strong>作用范围：</strong>{effectiveInput.scope_summary}</div>
              <div><strong>后果说明：</strong>{effectiveInput.consequence_text}</div>
            </div>
          </div>

          {!schemaCheck.ok && phase === 'preview' && (
            <div className="callout danger">
              <AlertTriangle size={14} className="callout-icon" />
              <div>
                <strong>预计将被拒绝（{schemaCheck.error_code}）：</strong>
                {schemaCheck.message}
              </div>
            </div>
          )}

          {phase === 'preview' && (effectiveInput.kind === 'entry.rename' || effectiveInput.kind === 'entry.update') && (
            <div style={{ display: 'flex', flexDirection: 'column', gap: 6 }}>
              <label style={{ fontSize: 12, fontWeight: 580 }} htmlFor="cmd-rename-input">
                目标入口名称（仅改此 Entry 的 name_rev，不改其他兄弟入口）
              </label>
              <input
                id="cmd-rename-input"
                className="inline-input"
                value={renameValue}
                onChange={(e) => setRenameValue(e.target.value)}
                style={{ width: '100%', padding: '7px 10px' }}
              />
            </div>
          )}

          {phase === 'preview' && effectiveInput.is_managed && (
            <div style={{ display: 'flex', alignItems: 'center', gap: 8, flexWrap: 'wrap', fontSize: 12 }}>
              <span style={{ color: 'var(--text-tertiary)' }}>演练发布者结果：</span>
              <select
                className="inline-select"
                value={simulateOutcome}
                onChange={(e) => setSimulateOutcome(e.target.value as 'auto' | 'conflict' | 'needs_review')}
                aria-label="演练发布者结果"
              >
                <option value="auto">正常提交（committed_remote / schema 校验）</option>
                <option value="conflict">模拟版本冲突（conflict · 保留双方值）</option>
                <option value="needs_review">模拟传输超时（unknown → needs_review）</option>
              </select>
            </div>
          )}

          <pre className="code-block">
{JSON.stringify(
  {
    ...(terminalReceipt ?? acceptedReceipt ?? previewAccepted).command_json,
    request_digest: (terminalReceipt ?? acceptedReceipt ?? previewAccepted).request_digest,
  },
  null,
  2
)}
          </pre>

          {phase === 'accepted' && acceptedReceipt && (
            <div className={`callout ${schemaCheck.ok ? 'info' : 'warn'}`}>
              <Clock size={14} className="callout-icon" />
              <div style={{ display: 'flex', flexDirection: 'column', gap: 4 }}>
                <div style={{ display: 'flex', alignItems: 'center', gap: 6 }}>
                  <OperationStatusBadge state={acceptedReceipt.state} />
                  <span className="mono" style={{ fontSize: 11 }}>{acceptedReceipt.op_id}</span>
                </div>
                <span>{acceptedReceipt.detail}</span>
                {!schemaCheck.ok && (
                  <span style={{ fontWeight: 560 }}>
                    提示：该命令为旧版不兼容 schema（{schemaCheck.error_code}），发布者裁决时将一律拒绝，不会生效。
                  </span>
                )}
              </div>
            </div>
          )}

          {phase === 'resolved' && terminalReceipt && (
            <div
              className={`callout ${
                terminalReceipt.state === 'committed_remote' || terminalReceipt.state === 'committed_local'
                  ? 'ok'
                  : terminalReceipt.state === 'needs_review'
                    ? 'warn'
                    : 'danger'
              }`}
            >
              <CheckCircle2 size={14} className="callout-icon" />
              <div style={{ display: 'flex', flexDirection: 'column', gap: 4 }}>
                <div style={{ display: 'flex', alignItems: 'center', gap: 6, flexWrap: 'wrap' }}>
                  <OperationStatusBadge state={terminalReceipt.state} />
                  <span className="badge badge-neutral">
                    source: {terminalReceipt.decision_source ?? 'none (awaiting publisher)'}
                  </span>
                  {terminalReceipt.epoch && terminalReceipt.seq !== null && (
                    <span className="badge badge-neutral mono tabular">
                      ({terminalReceipt.epoch}, seq={terminalReceipt.seq})
                    </span>
                  )}
                  {terminalReceipt.error_code && (
                    <span className="badge badge-danger mono">{terminalReceipt.error_code}</span>
                  )}
                </div>
                <span>{terminalReceipt.detail}</span>
                {terminalReceipt.conflict_pair && (
                  <div style={{ fontSize: 11, marginTop: 2 }}>
                    本机请求：<code>{terminalReceipt.conflict_pair.ours}</code> · 对端已提交：
                    <code>{terminalReceipt.conflict_pair.theirs}</code>（设备 {terminalReceipt.conflict_pair.remote_device}）
                  </div>
                )}
              </div>
            </div>
          )}
        </div>

        <div className="modal-footer">
          <span style={{ fontSize: 11, color: 'var(--text-tertiary)' }}>
            {effectiveInput.is_managed ? `当前发布纪元 ${epoch ?? '本地'}` : '纯本机模式 · 无跨端序号'}
          </span>
          <div style={{ display: 'flex', gap: 8 }}>
            {phase === 'preview' && (
              <>
                <button type="button" className="btn" onClick={onClose}>
                  取消
                </button>
                <button type="button" className="btn btn-primary" onClick={handleAcceptLocal}>
                  <Send size={12} />
                  <span>写入本地事务并受理</span>
                </button>
              </>
            )}
            {phase === 'accepted' && (
              <>
                <button type="button" className="btn" onClick={onClose}>
                  保持「待发布」关闭
                </button>
                <button type="button" className="btn btn-primary" onClick={handleAwaitPublisher}>
                  <CheckCircle2 size={12} />
                  <span>{effectiveInput.is_managed ? '获取发布者裁决回执' : '完成本机提交'}</span>
                </button>
              </>
            )}
            {phase === 'resolved' && (
              <button type="button" className="btn btn-primary" onClick={onClose}>
                完成
              </button>
            )}
          </div>
        </div>
      </div>
    </div>
  );
};
