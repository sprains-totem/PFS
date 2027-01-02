# macOS Platform Strategy & Capability Status

- **TDD v2.5 Refs**: §11.1, §11.5–§11.6, §13.1, §14.3
- **Cross-Platform Matrix**: [../capability-matrix.json](../capability-matrix.json)
- **Overall Verification Status**: **Planned / Unverified on real macOS host** (all native extensions and APFS behaviors require Phase 0 / P4 real-Mac gates)

## Scope

- **P1**: Desktop App (Tauri v2) + CLI embedding `pfs-sdk` (`base`, `vault`, `filing`, `publisher`, `backup`).
- **P4 (experimental spike)**: `NSFileProviderReplicatedExtension` exposing root container, managed Files tree, one read-only pinned View, one safe add-to-collection action, thumbnails, and on-demand hydration/eviction.

## Planned vs. Verified Capabilities

| Capability / Adapter | Status | Verified? | Fallback / Constraint |
|---|---|---|---|
| Desktop App & CLI | `planned` | No | Primary supported surface; usable without Finder extension. |
| `NSFileProviderReplicatedExtension` | `experimental` | No | Projection leaves use stable `itemID`, never display path. Ambiguous Finder callbacks (Entry vs. Asset) are rejected and redirected to App. |
| `SMAppService` / signing / App Group | `planned` | No | Phase 0 real-Mac gate; not promised from documentation alone. |
| Keychain / App Group / XPC key sharing | `planned` | No | Keep `rootContainer` metadata path keyless; recover cleanly after extension process recycle. |
| APFS reverse lookup (hardlinks) | `untested` | No | APFS on-disk sibling link/map is **not** assumed to be a public unprivileged API. Fallback: scoped root walk grouped by `(volume, file_id)`. |
| `FSEvents` incremental watcher | `planned` | No | Hints only; dropped/wrapped events trigger scoped rescan. |
| `clonefile` / APFS snapshots / Time Machine | `untested` | No | Measure real `st_blocks`, eviction, and CoW before reporting space savings. Verify grant, coverage, and retention. **Never** counts as independent failure domain. |

## Security & Operational Rules

- Secrets and session keys use macOS Keychain / approved App Group XPC; never logged or written into `vault.meta.json`.
- Read-only Views return `delete_to_trash = false`, `rename = false`, `move_entry = false` in `NodeCapability`.
- Same-disk clones and local APFS snapshots are **not** independent backups.

## Acceptance Gates

- Phase 0 real-Mac verification: `SMAppService`, personal signing, App Group, Keychain XPC, extension recycle recovery, real `st_blocks` CoW report.
- §14.3 native adapter conformance suite against shared fixtures (list root, dimension/facet traversal, pagination, rename refuse/exec, collection add/remove, read-only View delete deny, hydrate/evict, external change reconnect, cursor expiry relist, tamper error propagation).
