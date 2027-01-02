import React from 'react';
import {
  AlertTriangle,
  Database,
  RefreshCw,
  ShieldAlert,
  ShieldCheck,
} from 'lucide-react';
import { StorageInstanceView } from '../ipc/types';
import { STORAGE_ROLE_LABEL } from '../utils/format';
import { CapabilityBadge } from '../components/StatusBadge';

interface Props {
  instances: StorageInstanceView[];
  onProbeInstance: (instanceId: string) => void;
}

const CAP_COLUMNS: {
  key: keyof StorageInstanceView['capabilities'];
  label: string;
}[] = [
  { key: 'range_read', label: 'Range 切片' },
  { key: 'conditional_create', label: '条件新建' },
  { key: 'multipart_upload', label: '分段上传' },
  { key: 'list_parts', label: '列出已确认片' },
  { key: 'readback_verify', label: '回读校验' },
  { key: 'exact_version_delete', label: '精确版删除' },
  { key: 'delete_termination_proof', label: '终止证明' },
  { key: 'quota', label: '配额' },
];

export const StorageView: React.FC<Props> = ({ instances, onProbeInstance }) => {
  return (
    <>
      <div className="callout">
        <Database size={14} className="callout-icon" />
        <span>
          <strong>插件、实例、角色与故障域分离（§7.4.1）：</strong>
          有效能力取「插件声明 ∩ 当前实例实测 ∩ 本机授权 ∩ 仓库策略」交集。不同 ID、前缀或协议不代表故障域独立；S3 与 WebDAV 必须分别验收；无精确删除或终止证明时自动禁用自动 GC。
        </span>
      </div>

      {/* Capability Matrix Overview */}
      <div className="data-table-wrap">
        <table className="data-table">
          <thead>
            <tr>
              <th>实例 / 插件</th>
              <th>角色与故障域</th>
              {CAP_COLUMNS.map((c) => (
                <th key={c.key}>{c.label}</th>
              ))}
              <th>发布 / GC</th>
              <th>探测</th>
            </tr>
          </thead>
          <tbody>
            {instances.map((inst) => (
              <tr key={inst.instance_id}>
                <td style={{ minWidth: 185 }}>
                  <div style={{ fontWeight: 600 }}>{inst.display_name}</div>
                  <div className="mono" style={{ fontSize: 10, color: 'var(--text-tertiary)', marginTop: 2 }}>
                    {inst.plugin_id}@{inst.plugin_version} · {inst.instance_id}
                  </div>
                  <div style={{ fontSize: 10, color: 'var(--text-tertiary)', marginTop: 2 }}>
                    配额：{inst.quota_label}
                  </div>
                </td>
                <td style={{ minWidth: 165 }}>
                  <div style={{ display: 'flex', gap: 4, flexWrap: 'wrap', marginBottom: 4 }}>
                    <span className={`badge ${inst.role === 'backup' && inst.counts_as_independent_backup ? 'badge-backup' : 'badge-neutral'}`}>
                      {STORAGE_ROLE_LABEL[inst.role]}
                    </span>
                    {inst.read_only && <span className="badge badge-warn">只读</span>}
                    {inst.counts_as_independent_backup && (
                      <span className="badge badge-ok">
                        <ShieldCheck size={10} />
                        独立故障域
                      </span>
                    )}
                    {inst.role === 'backup' && !inst.counts_as_independent_backup && (
                      <span className="badge badge-danger">不计作独立备份</span>
                    )}
                  </div>
                  <div className="mono" style={{ fontSize: 10, color: 'var(--text-tertiary)' }}>
                    {inst.failure_domain}
                  </div>
                </td>
                {CAP_COLUMNS.map((c) => (
                  <td key={c.key}>
                    <CapabilityBadge status={inst.capabilities[c.key]} />
                  </td>
                ))}
                <td>
                  <div style={{ display: 'flex', flexDirection: 'column', gap: 4, alignItems: 'flex-start' }}>
                    <span className={`badge ${inst.safe_for_publish ? 'badge-ok' : 'badge-danger'}`}>
                      发布：{inst.safe_for_publish ? '允许' : '禁用'}
                    </span>
                    <span className={`badge ${inst.safe_for_gc ? 'badge-ok' : 'badge-warn'}`}>
                      GC：{inst.safe_for_gc ? '允许' : '禁用'}
                    </span>
                  </div>
                </td>
                <td>
                  <button
                    type="button"
                    className="btn btn-sm"
                    onClick={() => onProbeInstance(inst.instance_id)}
                    title="重新探测该实例的有效能力"
                  >
                    <RefreshCw size={11} />
                    <span>重探</span>
                  </button>
                  <div style={{ fontSize: 10, color: 'var(--text-tertiary)', marginTop: 4 }} className="tabular">
                    {inst.observed_at}
                  </div>
                </td>
              </tr>
            ))}
          </tbody>
        </table>
      </div>

      {/* Per-instance degradation warnings & overlap alerts */}
      <div style={{ display: 'flex', flexDirection: 'column', gap: 10 }}>
        {instances.map((inst) => (
          <div key={`${inst.instance_id}-notes`} className="surface-card surface-pad" style={{ display: 'flex', flexDirection: 'column', gap: 8 }}>
            <div style={{ display: 'flex', alignItems: 'center', justifyContent: 'space-between', gap: 8, flexWrap: 'wrap' }}>
              <div style={{ display: 'flex', alignItems: 'center', gap: 8 }}>
                <span className="badge badge-info mono">{inst.plugin_id}</span>
                <strong>{inst.display_name}</strong>
                <span className="mono" style={{ fontSize: 11, color: 'var(--text-tertiary)' }}>
                  config_rev={inst.config_rev} · {inst.root_identity}
                </span>
              </div>
              <span style={{ fontSize: 11, color: 'var(--text-tertiary)' }} className="tabular">
                能力过期：{inst.expires_at}
              </span>
            </div>

            {inst.overlap_warning && (
              <div className="callout danger">
                <ShieldAlert size={14} className="callout-icon" />
                <span>{inst.overlap_warning}</span>
              </div>
            )}

            {inst.warnings.length > 0 && (
              <div style={{ display: 'flex', flexDirection: 'column', gap: 5 }}>
                {inst.warnings.map((w, i) => (
                  <div key={i} className="callout warn" style={{ padding: '7px 11px' }}>
                    <AlertTriangle size={12} className="callout-icon" />
                    <span>{w}</span>
                  </div>
                ))}
              </div>
            )}

            {inst.test_artifacts.length > 0 && (
              <div style={{ fontSize: 11, color: 'var(--text-tertiary)' }}>
                探测残留清单：<code className="mono">{inst.test_artifacts.join('、')}</code>
              </div>
            )}
          </div>
        ))}
      </div>
    </>
  );
};
