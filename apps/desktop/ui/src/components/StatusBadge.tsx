import React from 'react';
import {
  AlertCircle,
  AlertTriangle,
  CheckCircle2,
  Clock,
  HardDrive,
  ShieldCheck,
  XCircle,
} from 'lucide-react';
import {
  CapabilityStatus,
  HistoryLayerState,
  OperationState,
  VerificationLevel,
} from '../ipc/types';
import {
  CAPABILITY_META,
  HISTORY_LAYER_STATE_META,
  OPERATION_STATE_META,
  VERIFICATION_LEVEL_META,
} from '../utils/format';

export const OperationStatusBadge: React.FC<{
  state: OperationState;
  compact?: boolean;
}> = ({ state, compact }) => {
  const meta = OPERATION_STATE_META[state];
  const icon =
    state === 'committed_remote' ? (
      <CheckCircle2 size={11} />
    ) : state === 'committed_local' ? (
      <HardDrive size={11} />
    ) : state === 'accepted_local' || state === 'pending_publish' ? (
      <Clock size={11} />
    ) : state === 'needs_review' ? (
      <AlertTriangle size={11} />
    ) : state === 'conflict' ? (
      <AlertCircle size={11} />
    ) : (
      <XCircle size={11} />
    );

  return (
    <span className={`badge badge-${meta.tone}`} title={meta.desc}>
      {icon}
      <span>{compact ? meta.shortLabel : meta.label}</span>
    </span>
  );
};

export const BackupCoverageBadge: React.FC<{
  covered: boolean;
  label?: string;
}> = ({ covered, label }) => {
  if (!covered) return null;
  return (
    <span
      className="badge badge-backup"
      title={
        label
          ? `独立故障域备份已覆盖：${label}（普通同步 GC 不会清除）`
          : '独立备份已覆盖（与同步提交分开计量）'
      }
    >
      <ShieldCheck size={11} />
      <span>独立备份已覆盖</span>
    </span>
  );
};

export const VerificationBadge: React.FC<{ level: VerificationLevel }> = ({
  level,
}) => {
  const meta = VERIFICATION_LEVEL_META[level];
  return <span className={`badge badge-${meta.tone}`}>{meta.label}</span>;
};

export const CapabilityBadge: React.FC<{ status: CapabilityStatus }> = ({
  status,
}) => {
  const meta = CAPABILITY_META[status];
  return <span className={`badge badge-${meta.tone}`}>{meta.label}</span>;
};

export const HistoryLayerBadge: React.FC<{ state: HistoryLayerState }> = ({
  state,
}) => {
  const meta = HISTORY_LAYER_STATE_META[state];
  return <span className={`badge badge-${meta.tone}`}>{meta.label}</span>;
};
