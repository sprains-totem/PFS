/**
 * Typed IPC adapter for `pfs-sdk` exposed via Tauri v2 (`apps/desktop/src-tauri`).
 * Falls back transparently to in-memory mock fixtures when running in a standard browser
 * or while the desktop shell scaffold is not yet linked to live `pfs-sdk`.
 */

import { INITIAL_SNAPSHOT } from './mockFixtures';
import {
  CommandPreviewInput,
  CommandReceiptRecord,
  DedupFileRecord,
  DedupGroupView,
  OperationCommand,
  RuntimeStatus,
  SplitResolutionDecision,
  StorageInstanceView,
  WorkspaceSnapshot,
} from './types';

declare global {
  interface Window {
    __TAURI_INTERNALS__?: unknown;
  }
}

export function isTauriEnvironment(): boolean {
  return typeof window !== 'undefined' && '__TAURI_INTERNALS__' in window;
}

interface ShellRuntimeInfo {
  shell: string;
  sdk_api: number;
  plugin_api: number;
  db_schema_version: number;
  live_sdk_connected: boolean;
  message: string;
}

async function tryTauriInvoke<T>(cmd: string, args?: Record<string, unknown>): Promise<T | null> {
  if (!isTauriEnvironment()) return null;
  try {
    const core = await import('@tauri-apps/api/core');
    return await core.invoke<T>(cmd, args);
  } catch {
    return null;
  }
}

export async function probeRuntimeStatus(): Promise<RuntimeStatus> {
  if (isTauriEnvironment()) {
    const info = await tryTauriInvoke<ShellRuntimeInfo>('pfs_runtime_info');
    if (info && info.live_sdk_connected) {
      return {
        mode: 'tauri-live',
        shellLabel: 'Tauri v2 · 已连接 pfs-sdk',
        sdkApi: info.sdk_api,
        pluginApi: info.plugin_api,
        dbSchemaVersion: info.db_schema_version,
        reason: info.message,
      };
    }
    return {
      mode: 'mock',
      shellLabel: 'Tauri 壳层 · 预览数据',
      sdkApi: info?.sdk_api ?? 1,
      pluginApi: info?.plugin_api ?? 1,
      dbSchemaVersion: info?.db_schema_version ?? 25,
      reason: info?.message ?? '壳层尚未链接 pfs-sdk，回退为本地演示数据。',
    };
  }
  return {
    mode: 'mock',
    shellLabel: '浏览器预览 · 模拟数据',
    sdkApi: 1,
    pluginApi: 1,
    dbSchemaVersion: 25,
    reason: '未检测到 Tauri 运行时，使用 TDD v2.5 完整模拟数据提供交互预览。',
  };
}

export async function loadWorkspaceSnapshot(): Promise<WorkspaceSnapshot> {
  const remote = await tryTauriInvoke<WorkspaceSnapshot>('pfs_invoke_contract', {
    method: 'workspace.snapshot',
    params: {},
  });
  if (remote) return remote;
  return structuredClone(INITIAL_SNAPSHOT);
}

/**
 * Validate v1/v2 command schema per `contracts/command-schemas-v2.json` and TDD v2.5 §8.1.
 */
export function validateCommandSchema(cmd: OperationCommand): { ok: true } | { ok: false; error_code: string; message: string } {
  if (cmd.command_schema === 1) {
    if (cmd.kind === 'entry.reparent' || cmd.kind === 'entry.update') {
      return {
        ok: false,
        error_code: 'UNSUPPORTED_COMMAND_SCHEMA',
        message: 'v1/旧版移动或联合更新仅携带 base_rev，无法确定对应版本链，按 R02a 规则一律拒绝。',
      };
    }
    if (cmd.kind === 'entry.rename' && typeof cmd.base_rev !== 'number') {
      return {
        ok: false,
        error_code: 'INVALID_COMMAND_SCHEMA',
        message: 'v1 entry.rename 必须携带整数 base_rev。',
      };
    }
    return { ok: true };
  }

  if (cmd.kind === 'entry.rename') {
    if (typeof cmd.expected_name_rev !== 'number' || typeof cmd.expected_parent_rev === 'number') {
      return {
        ok: false,
        error_code: 'INVALID_COMMAND_SCHEMA',
        message: 'v2 entry.rename 必须且只能携带 expected_name_rev，不得携带 expected_parent_rev。',
      };
    }
  } else if (cmd.kind === 'entry.reparent') {
    if (typeof cmd.expected_parent_rev !== 'number' || typeof cmd.expected_name_rev === 'number') {
      return {
        ok: false,
        error_code: 'INVALID_COMMAND_SCHEMA',
        message: 'v2 entry.reparent 必须且只能携带 expected_parent_rev，不得携带 expected_name_rev。',
      };
    }
  } else if (cmd.kind === 'entry.update') {
    if (typeof cmd.expected_name_rev !== 'number' || typeof cmd.expected_parent_rev !== 'number') {
      return {
        ok: false,
        error_code: 'INVALID_COMMAND_SCHEMA',
        message: 'v2 entry.update 必须同时携带 expected_name_rev 与 expected_parent_rev（原子校验，R02b）。',
      };
    }
  }
  return { ok: true };
}

/** Deterministic lightweight preview digest (real SHA-256 computed in Rust Core). */
export function computePreviewDigest(cmd: OperationCommand): string {
  const input = JSON.stringify({
    op_id: cmd.op_id,
    space_id: cmd.space_id,
    actor_device: cmd.actor_device,
    command_schema: cmd.command_schema,
    payload_schema: cmd.payload_schema,
    entity: cmd.entity,
    entity_id: cmd.entity_id,
    kind: cmd.kind,
    base_rev: cmd.base_rev ?? null,
    expected_name_rev: cmd.expected_name_rev ?? null,
    expected_parent_rev: cmd.expected_parent_rev ?? null,
    payload: cmd.payload,
  });
  let h1 = 0x811c9dc5;
  let h2 = 0x9e3779b1;
  for (let i = 0; i < input.length; i++) {
    const ch = input.charCodeAt(i);
    h1 = Math.imul(h1 ^ ch, 0x01000193) >>> 0;
    h2 = Math.imul(h2 ^ ch, 0x85ebca6b) >>> 0;
  }
  return `sha256:${h1.toString(16).padStart(8, '0')}${h2.toString(16).padStart(8, '0')}...demo`;
}

export function buildLocalAcceptanceReceipt(
  input: CommandPreviewInput,
  spaceId: string,
  opId: string
): CommandReceiptRecord {
  const command: OperationCommand = {
    op_id: opId,
    space_id: spaceId,
    actor_device: 'laptop-mac',
    command_schema: input.command_schema,
    payload_schema: input.command_schema,
    entity: input.entity,
    entity_id: input.entity_id,
    kind: input.kind,
    ...(input.base_rev !== undefined ? { base_rev: input.base_rev } : {}),
    ...(input.expected_name_rev !== undefined ? { expected_name_rev: input.expected_name_rev } : {}),
    ...(input.expected_parent_rev !== undefined ? { expected_parent_rev: input.expected_parent_rev } : {}),
    payload: input.payload,
  };

  const nowStr = formatNowClock();
  return {
    op_id: opId,
    title: input.title,
    kind: input.kind,
    command_schema: input.command_schema,
    entity_id: input.entity_id,
    asset_id: input.asset_id,
    actor_device: 'laptop-mac',
    request_digest: computePreviewDigest(command),
    receipt_kind: 'local_acceptance',
    decision_source: null,
    state: input.is_managed ? 'pending_publish' : 'accepted_local',
    epoch: null,
    seq: null,
    expected_name_rev: input.expected_name_rev,
    expected_parent_rev: input.expected_parent_rev,
    base_rev: input.base_rev,
    created_at: nowStr,
    detail: input.is_managed
      ? '本机事务已受理并落入待发布队列；尚未获得发布者终态回执前，不可显示为已同步成功。'
      : '本地已受理，即将完成本机提交。',
    command_json: command,
  };
}

export function resolveTerminalReceipt(
  accepted: CommandReceiptRecord,
  isManaged: boolean,
  epoch: string | null,
  nextSeq: number,
  simulateOutcome: 'auto' | 'conflict' | 'needs_review' = 'auto'
): CommandReceiptRecord {
  const schemaCheck = validateCommandSchema(accepted.command_json);
  if (!schemaCheck.ok) {
    return {
      ...accepted,
      receipt_kind: 'terminal',
      decision_source: isManaged ? 'publisher' : 'local',
      state: 'rejected',
      error_code: schemaCheck.error_code,
      epoch: isManaged ? epoch : null,
      seq: isManaged ? nextSeq : null,
      detail: schemaCheck.message,
    };
  }
  if (simulateOutcome === 'needs_review') {
    return {
      ...accepted,
      receipt_kind: 'local_acceptance',
      decision_source: null,
      state: 'needs_review',
      detail: '传输层返回 unknown（超时或连接中断），已映射为 needs_review，保留待发布操作等待核对，不产生终态回执。',
    };
  }
  if (simulateOutcome === 'conflict') {
    return {
      ...accepted,
      receipt_kind: 'terminal',
      decision_source: 'publisher',
      state: 'conflict',
      epoch: isManaged ? epoch : null,
      seq: isManaged ? nextSeq : null,
      detail: '指定发布者检测到版本过期（精确相等校验失败），已保留双方目标值且未覆盖已有状态。',
      conflict_pair: {
        field: accepted.kind === 'entry.rename' ? 'name_rev' : 'parent_rev',
        ours: String(accepted.command_json.payload.name ?? accepted.command_json.payload.parent_entry_id ?? '本机请求值'),
        theirs: '其他设备已提交值（seq #' + Math.max(1, nextSeq - 1) + '）',
        remote_device: 'phone-android',
        remote_seq: Math.max(1, nextSeq - 1),
      },
    };
  }
  if (!isManaged) {
    return {
      ...accepted,
      receipt_kind: 'terminal',
      decision_source: 'local',
      state: 'committed_local',
      epoch: null,
      seq: null,
      detail: '纯本机模式提交完成（来源：local），不要求发布者序号，不承诺跨端同步。',
    };
  }
  return {
    ...accepted,
    receipt_kind: 'terminal',
    decision_source: 'publisher',
    state: 'committed_remote',
    epoch,
    seq: nextSeq,
    detail: `主发布者已分配 (${epoch}, ${nextSeq}) 并确认提交终态；待独立备份轮次覆盖后另行标注备份状态。`,
  };
}

/**
 * Exact capacity ledger formula from TDD v2.5 Appendix E.7:
 * - Independent backups NEVER count in W or C.
 * - Partial entry selections cannot count in C.
 * - replaceable = min(C, max(0, W - 1)).
 */
export interface DedupMetrics {
  W: number;
  C: number;
  backupCount: number;
  totalEntries: number;
  uniqueRecords: number;
  replaceableCount: number;
  logicalRedundantBytes: number;
  backupBytes: number;
}

export function computeDedupMetrics(group: DedupGroupView): DedupMetrics {
  let W = 0;
  let C = 0;
  let backupCount = 0;
  let totalEntries = 0;
  let backupBytes = 0;

  for (const rec of group.records) {
    totalEntries += rec.entries.length;
    if (rec.role === 'independent_backup') {
      backupCount += 1;
      backupBytes += rec.size_bytes;
      continue;
    }
    if (rec.role === 'working' && rec.verified && rec.online) {
      W += 1;
      if (!rec.is_pinned_keep && !rec.partial_selection) {
        C += 1;
      }
    }
  }

  const replaceableCount = Math.min(C, Math.max(0, W - 1));
  return {
    W,
    C,
    backupCount,
    totalEntries,
    uniqueRecords: group.records.length,
    replaceableCount,
    logicalRedundantBytes: replaceableCount * group.size_bytes,
    backupBytes,
  };
}

export function countRecordWorkingNote(rec: DedupFileRecord): string {
  if (rec.role === 'independent_backup') return '独立备份 · 不计入 W / C';
  if (rec.role === 'history') return '历史版本 · 不计入 W / C';
  if (!rec.verified || !rec.online) return '未核验/离线 · 不计入 W / C';
  if (rec.partial_selection) return '计入 W · 仅部分入口入选不计入 C';
  if (rec.is_pinned_keep) return '计入 W · 已标记保留不计入 C';
  return '计入 W 与 C';
}

export async function dispatchSplitResolution(
  splitId: string,
  decision: SplitResolutionDecision,
  selectedPaths: string[]
): Promise<boolean> {
  const remote = await tryTauriInvoke<boolean>('pfs_invoke_contract', {
    method: 'splits.resolve',
    params: { split_id: splitId, decision, selected_paths: selectedPaths },
  });
  return remote ?? true;
}

export async function probeStorageInstance(inst: StorageInstanceView): Promise<Partial<StorageInstanceView>> {
  const remote = await tryTauriInvoke<Partial<StorageInstanceView>>('pfs_invoke_contract', {
    method: 'storage.probe',
    params: { instance_id: inst.instance_id },
  });
  if (remote) return remote;
  return {
    observed_at: formatNowClock(),
    expires_at: '2027-01-03 15:30',
  };
}

function formatNowClock(): string {
  const d = new Date();
  const pad = (n: number) => String(n).padStart(2, '0');
  return `${d.getFullYear()}-${pad(d.getMonth() + 1)}-${pad(d.getDate())} ${pad(d.getHours())}:${pad(d.getMinutes())}`;
}
