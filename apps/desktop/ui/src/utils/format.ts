import {
  CapabilityStatus,
  FactSource,
  FactStatus,
  HistoryLayerState,
  OperationState,
  SourceAvailability,
  StorageRole,
  VerificationLevel,
} from '../ipc/types';

export function formatBytes(bytes: number): string {
  if (!Number.isFinite(bytes) || bytes < 0) return '未知';
  if (bytes === 0) return '0 B';
  if (bytes < 1024) return `${bytes} B`;
  const kib = bytes / 1024;
  if (kib < 1024) return `${kib < 10 ? kib.toFixed(1) : Math.round(kib)} KiB`;
  const mib = kib / 1024;
  if (mib < 1024) return `${mib < 10 ? mib.toFixed(1) : mib.toFixed(1)} MiB`;
  const gib = mib / 1024;
  return `${gib.toFixed(2)} GiB`;
}

export function shortId(id: string, maxLen = 16): string {
  if (id.length <= maxLen) return id;
  return `${id.slice(0, maxLen - 5)}…${id.slice(-4)}`;
}

export const OPERATION_STATE_META: Record<
  OperationState,
  { label: string; shortLabel: string; tone: 'ok' | 'info' | 'warn' | 'danger' | 'neutral'; desc: string }
> = {
  committed_local: {
    label: '仅本机',
    shortLabel: '仅本机',
    tone: 'neutral',
    desc: '纯本机模式提交（来源：local），无跨端同步或远端恢复承诺。',
  },
  accepted_local: {
    label: '本地已受理·待发布',
    shortLabel: '本地已受理·待发布',
    tone: 'info',
    desc: '本机事务已持久受理；尚未收到指定发布者终态前，不可称为已同步成功。',
  },
  pending_publish: {
    label: '本地已受理·待发布',
    shortLabel: '本地已受理·待发布',
    tone: 'info',
    desc: '托管请求已落入待发布队列，等待指定发布者校验并发号。',
  },
  committed_remote: {
    label: '已同步提交',
    shortLabel: '已同步提交',
    tone: 'ok',
    desc: '已取得指定发布者带 (epoch, seq) 的权威终态提交回执。',
  },
  conflict: {
    label: '冲突',
    shortLabel: '冲突',
    tone: 'danger',
    desc: '精确版本校验失败，已保留双方值，未按设备时间自动覆盖。',
  },
  rejected: {
    label: '已拒绝',
    shortLabel: '已拒绝',
    tone: 'danger',
    desc: '命令未满足 schema 或约束条件，整笔未执行。',
  },
  needs_review: {
    label: '待核对',
    shortLabel: '待核对',
    tone: 'warn',
    desc: '存在未知传输结果或硬链接编辑分裂，必须核对后再推进。',
  },
};

export const VERIFICATION_LEVEL_META: Record<VerificationLevel, { label: string; tone: 'ok' | 'info' | 'warn' | 'neutral' }> = {
  unverified: { label: '未核验', tone: 'neutral' },
  stat: { label: '仅 stat 长度', tone: 'warn' },
  source_transfer_digest: { label: '发送流摘要', tone: 'info' },
  destination_cipher_readback: { label: '目标密文回读', tone: 'ok' },
  decrypt_plaintext: { label: '解密明文核验', tone: 'ok' },
};

export const FACT_STATUS_META: Record<FactStatus, { label: string; tone: 'ok' | 'warn' | 'danger' | 'neutral' }> = {
  processed: { label: '已处理', tone: 'ok' },
  unprocessed: { label: '未处理', tone: 'warn' },
  not_applicable: { label: '不适用', tone: 'neutral' },
  no_value: { label: '无此值', tone: 'neutral' },
  failed: { label: '处理失败', tone: 'danger' },
};

export const FACT_SOURCE_LABEL: Record<FactSource, string> = {
  manual: '人工设置（最高优先）',
  confirmed_extract: '已确认提取值',
  file_metadata: '文件内元数据',
  ai_suggestion: '推理建议',
  fallback: '回退/缺失',
};

export const AVAILABILITY_META: Record<SourceAvailability, { label: string; tone: 'ok' | 'warn' | 'danger' | 'neutral' }> = {
  online: { label: '在线', tone: 'ok' },
  offline: { label: '离线（保留索引）', tone: 'warn' },
  denied: { label: '拒权（保留索引）', tone: 'danger' },
  incomplete: { label: '扫描未完成', tone: 'warn' },
};

export const CAPABILITY_META: Record<CapabilityStatus, { label: string; tone: 'ok' | 'warn' | 'danger' | 'neutral' }> = {
  available: { label: '可用', tone: 'ok' },
  unsupported: { label: '不支持', tone: 'neutral' },
  unauthorized: { label: '未授权', tone: 'danger' },
  unverified: { label: '未验证', tone: 'warn' },
  expired: { label: '过期', tone: 'warn' },
};

export const STORAGE_ROLE_LABEL: Record<StorageRole, string> = {
  primary: '主存储',
  replica: '工作副本',
  backup: '独立备份',
};

export const HISTORY_LAYER_STATE_META: Record<HistoryLayerState, { label: string; tone: 'ok' | 'warn' | 'danger' | 'neutral' }> = {
  verified: { label: 'verified · 已校验', tone: 'ok' },
  partial: { label: 'partial · 部分可用', tone: 'warn' },
  unavailable: { label: 'unavailable · 缺失', tone: 'danger' },
  expired: { label: 'expired · 已过期', tone: 'neutral' },
};
