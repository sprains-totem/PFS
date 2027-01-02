# Linux Platform Strategy & Capability Status

- **TDD v2.5 Refs**: §11.4, §11.5–§11.6, §13.1, §14.3
- **Cross-Platform Matrix**: [../capability-matrix.json](../capability-matrix.json)
- **Overall Verification Status**: **Implemented (core/CLI/local adapter) / Unverified on real desktop GUI & OS-native FS adapters**

## Scope

- **P0/P1**: Primary development target for `pfs-sdk`, headless Desktop backend/CLI, Worker (`apps/worker`), and Recovery CLI (`apps/recovery-cli`).
- **P5 (experimental)**: FUSE / XDG portal mount adapter — must document permissions, desktop environment, and offline behavior differences.

## Planned vs. Verified Capabilities

| Capability / Adapter | Status | Verified? | Fallback / Constraint |
|---|---|---|---|
| Core Rust SDK, Worker, Recovery CLI, `local` plugin | `implemented_unverified` | No (see CI/test reports) | Headless Linux builds do not require WebKitGTK. Verify via `cargo test --workspace` and `SDK01`. |
| Desktop Tauri v2 GUI (`apps/desktop/ui`) | `planned` | No | Decoupled UI; CLI/backend remain usable standalone. |
| FUSE / XDG portal mount | `experimental` | No | App/CLI remains authoritative fallback; document privilege & offline limitations. |
| `ext4` reverse lookup & `inotify` | `planned` | No | Link count is **not** a parent directory list. Walk authorized root once grouped by `(volume_scope, inode)`. `inotify` is hint-only; gaps trigger scoped rescan. |
| `Btrfs` `INODE_REF` / `inode-resolve` & subvolume snapshots | `planned` | No | `inode-resolve` usually requires elevated privileges; never run a persistent root daemon solely for reverse lookup. Index key **must** include subvolume ID. |
| `ZFS` / NAS mounts (SMB/NFS/WebDAV) | `untested` | No | Probe dataset and mount protocol; never assume file IDs, reverse lookup, or snapshots pass through network shares. |

## Security & Operational Rules

- Single-owner local write queue lock via `fs2` advisory lock (`<space-dir>/.pfs-writer.lock`) prevents Desktop and local Worker from competing on the same local queue (`W01`).
- Same-disk copies, hardlink directories, Btrfs reflinks, and same-volume ZFS/Btrfs snapshots **never** count as independent failure domains.
- Fallback for unsupported trash/history specs: manual deletion guidance and app-level independent history files.

## Acceptance Gates

- `SDK01`: Independent feature-trimmed builds (`base`, `vault`, `full`).
- Real filesystem matrix runs on `ext4`, `Btrfs` (nested subvolumes + unprivileged fallback), and representative `ZFS`/NAS mount recording exact OS/kernel/filesystem versions.
- §14.3 native adapter conformance suite for any experimental FUSE/portal adapter.
