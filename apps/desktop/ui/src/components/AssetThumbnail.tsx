import React from 'react';
import { Film, Lock } from 'lucide-react';
import { AssetRecord } from '../ipc/types';

interface Props {
  variant: AssetRecord['thumb_variant'];
  size?: 'sm' | 'md' | 'lg';
}

/**
 * Lightweight, theme-aware bespoke miniature previews for assets.
 * Avoids external image dependencies or broken placeholder links.
 */
export const AssetThumbnail: React.FC<Props> = ({ variant, size = 'md' }) => {
  const style: React.CSSProperties =
    size === 'sm'
      ? { width: 34, height: 34, borderRadius: 6, flexShrink: 0, overflow: 'hidden', position: 'relative' }
      : { width: '100%', height: '100%', position: 'relative', overflow: 'hidden' };

  if (variant === 'westlake') {
    return (
      <div style={style} aria-hidden="true">
        <svg viewBox="0 0 240 140" preserveAspectRatio="xMidYMid slice" width="100%" height="100%">
          <defs>
            <linearGradient id="wl-sky" x1="0" y1="0" x2="0" y2="1">
              <stop offset="0%" stopColor="#6c8fae" />
              <stop offset="55%" stopColor="#c9b19c" />
              <stop offset="100%" stopColor="#e6c8a8" />
            </linearGradient>
            <linearGradient id="wl-water" x1="0" y1="0" x2="0" y2="1">
              <stop offset="0%" stopColor="#b9b0a6" />
              <stop offset="100%" stopColor="#466076" />
            </linearGradient>
          </defs>
          <rect width="240" height="140" fill="url(#wl-sky)" />
          <circle cx="172" cy="46" r="14" fill="#fff3db" opacity="0.88" />
          <path d="M0 78 Q42 54 90 70 T180 62 T240 72 L240 90 L0 90 Z" fill="#5e7180" opacity="0.55" />
          <path d="M0 84 Q55 68 112 80 T240 76 L240 94 L0 94 Z" fill="#3f5160" opacity="0.72" />
          <rect y="92" width="240" height="48" fill="url(#wl-water)" />
          <path d="M18 93 Q80 91 120 93 T220 93" stroke="#f5dfbf" strokeWidth="1.5" fill="none" opacity="0.55" />
          {/* Broken bridge silhouette */}
          <path d="M40 92 Q78 81 116 92" stroke="#2c3a47" strokeWidth="3" fill="none" />
          <line x1="0" y1="92" x2="240" y2="92" stroke="#2c3a47" strokeWidth="2" />
          <rect x="64" y="102" width="112" height="2" rx="1" fill="#f7e3c6" opacity="0.35" />
          <rect x="92" y="110" width="68" height="1.5" rx="1" fill="#f7e3c6" opacity="0.25" />
        </svg>
      </div>
    );
  }

  if (variant === 'video-lake') {
    return (
      <div style={style} aria-hidden="true">
        <svg viewBox="0 0 240 140" preserveAspectRatio="xMidYMid slice" width="100%" height="100%">
          <defs>
            <linearGradient id="vl-bg" x1="0" y1="0" x2="1" y2="1">
              <stop offset="0%" stopColor="#355269" />
              <stop offset="100%" stopColor="#6a8d9b" />
            </linearGradient>
          </defs>
          <rect width="240" height="140" fill="url(#vl-bg)" />
          <path d="M0 90 Q60 62 125 84 T240 72 L240 140 L0 140 Z" fill="#233747" opacity="0.72" />
          <path d="M0 106 Q72 98 156 108 T240 100 L240 140 L0 140 Z" fill="#182733" opacity="0.65" />
        </svg>
        {size !== 'sm' && (
          <span
            style={{
              position: 'absolute',
              right: 10,
              bottom: 10,
              display: 'inline-flex',
              alignItems: 'center',
              gap: 4,
              padding: '3px 7px',
              borderRadius: 999,
              background: 'rgba(15, 23, 32, 0.72)',
              color: '#f2f5f8',
              fontSize: 11,
              fontVariantNumeric: 'tabular-nums',
            }}
          >
            <Film size={11} />
            01:48
          </span>
        )}
      </div>
    );
  }

  if (variant === 'inbox-photo') {
    return (
      <div style={style} aria-hidden="true">
        <svg viewBox="0 0 240 140" preserveAspectRatio="xMidYMid slice" width="100%" height="100%">
          <defs>
            <linearGradient id="inb-g" x1="0" y1="0" x2="0" y2="1">
              <stop offset="0%" stopColor="#8ba7b8" />
              <stop offset="100%" stopColor="#d7c9b6" />
            </linearGradient>
          </defs>
          <rect width="240" height="140" fill="url(#inb-g)" />
          <path d="M0 104 L68 58 L128 96 L184 62 L240 108 L240 140 L0 140 Z" fill="#4f6473" opacity="0.65" />
          <circle cx="52" cy="40" r="10" fill="#fff8ec" opacity="0.82" />
        </svg>
      </div>
    );
  }

  if (variant === 'raw') {
    return (
      <div style={style} aria-hidden="true">
        <svg viewBox="0 0 240 140" preserveAspectRatio="xMidYMid slice" width="100%" height="100%">
          <rect width="240" height="140" fill="#3a434c" />
          <path d="M0 108 L80 68 L152 100 L240 58 L240 140 L0 140 Z" fill="#272e35" />
        </svg>
        {size !== 'sm' && (
          <span
            style={{
              position: 'absolute',
              inset: 0,
              display: 'flex',
              alignItems: 'center',
              justifyContent: 'center',
              color: 'rgba(235, 240, 245, 0.85)',
              background: 'rgba(20, 25, 30, 0.35)',
              gap: 5,
              fontSize: 11,
            }}
          >
            <Lock size={13} />
            离线 / 拒权
          </span>
        )}
      </div>
    );
  }

  // Document miniature sheets
  const accentBar =
    variant === 'invoice'
      ? '#2f6f9f'
      : variant === 'contract'
        ? '#3f5a75'
        : variant === 'sheet'
          ? '#2e7d5b'
          : variant === 'scan'
            ? '#9a6b2f'
            : '#6c7682';

  const docTag =
    variant === 'invoice'
      ? 'INVOICE'
      : variant === 'contract'
        ? 'DOCX'
        : variant === 'sheet'
          ? 'XLSX'
          : variant === 'notes'
            ? 'MD'
            : variant === 'scan'
              ? 'SCAN'
              : 'TXT';

  if (size === 'sm') {
    return (
      <div
        style={{
          ...style,
          background: 'var(--bg-surface-subtle)',
          border: '1px solid var(--border-default)',
          display: 'flex',
          alignItems: 'center',
          justifyContent: 'center',
          flexDirection: 'column',
          gap: 2,
        }}
        aria-hidden="true"
      >
        <div style={{ width: 16, height: 3, borderRadius: 1, background: accentBar }} />
        <div style={{ width: 16, height: 2, borderRadius: 1, background: 'var(--border-strong)', opacity: 0.6 }} />
        <div style={{ width: 12, height: 2, borderRadius: 1, background: 'var(--border-strong)', opacity: 0.45 }} />
      </div>
    );
  }

  return (
    <div
      style={{
        ...style,
        background: 'var(--bg-inset)',
        display: 'flex',
        alignItems: 'center',
        justifyContent: 'center',
        padding: 12,
      }}
      aria-hidden="true"
    >
      <div
        style={{
          width: '66%',
          maxWidth: 150,
          height: '100%',
          background: 'var(--bg-surface)',
          border: '1px solid var(--border-default)',
          borderRadius: 5,
          padding: '10px 12px',
          display: 'flex',
          flexDirection: 'column',
          gap: 6,
          boxShadow: 'var(--shadow-xs)',
        }}
      >
        <div style={{ display: 'flex', alignItems: 'center', justifyContent: 'space-between' }}>
          <div style={{ width: 32, height: 4, borderRadius: 2, background: accentBar }} />
          <span style={{ fontSize: 9, fontWeight: 700, letterSpacing: '0.06em', color: accentBar }}>{docTag}</span>
        </div>
        {variant === 'sheet' ? (
          <div style={{ display: 'grid', gridTemplateColumns: 'repeat(3, 1fr)', gap: 3, marginTop: 4 }}>
            {Array.from({ length: 12 }).map((_, i) => (
              <div
                key={i}
                style={{
                  height: 7,
                  borderRadius: 1.5,
                  background: i < 3 ? accentBar : 'var(--border-subtle)',
                  opacity: i < 3 ? 0.35 : 1,
                }}
              />
            ))}
          </div>
        ) : (
          <div style={{ display: 'flex', flexDirection: 'column', gap: 5, marginTop: 4 }}>
            <div style={{ width: '92%', height: 3, borderRadius: 1, background: 'var(--border-strong)', opacity: 0.55 }} />
            <div style={{ width: '78%', height: 3, borderRadius: 1, background: 'var(--border-default)' }} />
            <div style={{ width: '85%', height: 3, borderRadius: 1, background: 'var(--border-default)' }} />
            <div style={{ width: '60%', height: 3, borderRadius: 1, background: 'var(--border-subtle)' }} />
            {variant === 'invoice' && (
              <div
                style={{
                  marginTop: 'auto',
                  paddingTop: 4,
                  borderTop: '1px dashed var(--border-default)',
                  display: 'flex',
                  justifyContent: 'space-between',
                  alignItems: 'center',
                }}
              >
                <span style={{ fontSize: 9, color: 'var(--text-tertiary)' }}>¥</span>
                <span style={{ fontSize: 10, fontWeight: 700, color: accentBar, fontVariantNumeric: 'tabular-nums' }}>
                  1,280.00
                </span>
              </div>
            )}
          </div>
        )}
      </div>
    </div>
  );
};
