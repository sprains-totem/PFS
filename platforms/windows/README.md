# Windows Platform Strategy & Capability Status

- **TDD v2.5 Refs**: §11.3, §11.5–§11.6, §13.1, §14.3
- **Cross-Platform Matrix**: [../capability-matrix.json](../capability-matrix.json)
- **Overall Verification Status**: **Planned / Unverified on real Windows host** (no NTFS/CfAPI runtime tests executed yet)

## Scope

- **P1**: Desktop App (Tauri v2) + CLI embedding `pfs-sdk` (`base`, `vault`, `filing`, `publisher`, `backup`).
- **P5 (experimental spike)**: `Cloud Files API (CfAPI)` with a single explicit sync root and read-only View.
- **Explicit boundary**: Windows Libraries, Shell extensions, and shortcuts are **optional aggregation shortcuts only** — never presented as a virtual cloud filesystem or multi-member virtual tree.

## Planned vs. Verified Capabilities

| Capability / Adapter | Status | Verified? | Fallback / Constraint |
|---|---|---|---|
| Desktop App & CLI | `planned` | No | Primary supported surface. |
| `Cloud Files API (CfAPI)` sync root | `experimental` | No | Must verify placeholder hydration, writeback, offline, rename, external move, conflict, and uninstall cleanup before promotion. |
| Windows Libraries as virtual FS | `unsupported` | N/A | Excluded as a virtual tree mechanism. |
| NTFS reverse lookup (`FindFirstFileNameW` / `FindNextFileNameW`) | `planned` | No | Cross-checked optionally with `fsutil hardlink list`; falls back to scoped root walk if restricted. |
| USN Journal incremental discovery | `planned` | No | Must validate volume ID, journal ID, and starting cursor; rollover or denied permission triggers full scoped rescan. |
| VSS / Windows File History | `untested` | No | File History covers only actually included paths. Falls back to app-level independent history files. **Never** counts as independent failure domain. |

## Security & Operational Rules

- Secrets and credentials stored via Windows DPAPI / Credential Manager; excluded from logs and vault metadata.
- Filenames normalized with OS-reserved-name neutralization (`CON`, `PRN`, `AUX`, `NUL`, `COM*`, `LPT*`) and deterministic disambiguation (`name~<id>.ext`).
- Link-count equality never authorizes destructive deletion.

## Acceptance Gates

- Real-Windows NTFS hardlink, USN Journal rollover/permission-denial, and reserved-filename collision tests.
- §14.3 native adapter conformance suite for CfAPI sync root prior to enabling writeback.
