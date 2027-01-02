# Android Platform Strategy & Capability Status

- **TDD v2.5 Refs**: §1.5, §11.2, §11.5–§11.6, §13.2, Appendix D.2.3 (`M01`–`M03`)
- **Cross-Platform Matrix**: [../capability-matrix.json](../capability-matrix.json)
- **Overall Verification Status**: **Planned / Unverified on real device** (no Android hardware tests executed yet)

## Scope (v1)

Android is an **independent native Kotlin + Jetpack Compose client** built on `pfs-sdk` (`base`, `vault` features only via UniFFI / C ABI in `sdk/bindings/`).

- **In scope (v1)**: App-first reader (direct cloud read & range streaming), gallery/file/facet browser, share/MediaStore/SAF read-only source collector, durable `jobs`-backed upload queue, receipt status display (`仅本机` / `待上传` / `本地已受理·待发布` / `已同步提交` / `冲突` / `备份已覆盖`), cache eviction, and save-as history restore.
- **Explicitly out of scope (v1)**: Creating new vaults, desktop hardlink enumeration/relinking, acting as authoritative publisher, or executing GC deletions.

## Planned vs. Verified Capabilities

| Capability / Adapter | Status | Verified? | Fallback / Constraint |
|---|---|---|---|
| `MediaStore` photo/video source adapter | `planned` | No | Tracks partial grants explicitly; ungranted/revoked items are hidden, **never** treated as deleted (`M01`). |
| `SAF` / `DocumentsProvider` | `planned` | No | Pauses jobs and prompts re-authorization when URI grants are revoked. Document IDs are **not** volume inodes. |
| `CloudMediaProvider` | `experimental` | No | Photo/video picker only; never claimed as a general file-manager mount. |
| `WorkManager` / user-initiated transfer | `planned` | No | **Wake-only scheduler** — zero second business queue; Core exclusively claims tasks from SQLite `jobs`. |
| Direct cloud read (S3 / WebDAV) | `planned` | No | Verifies Range (HTTP 206 + `Content-Range`); full-object fallback requires explicit network/storage consent (`M02`). |
| Offline queue & staged receipts | `planned` | No | Upload != commit; commit != safe to release original. Retries reconcile by original `op_id` (`M03`). |
| Desktop hardlink enum / relink | `unsupported` | N/A | Disabled/hidden on Android. |
| Release managed phone originals | `planned` | No | Allowed only after remote `decrypt_plaintext` verify + independent backup coverage + restore drill + user confirmation; uses system trash where supported, otherwise manual guidance. |

## Security, Permissions & Failure Behavior

- Keys/credentials live in Android Keystore-backed storage; never stored in logs or exported metadata.
- Background restrictions or process kills display queue pause/throttle status; restart resumes from `jobs` checkpoints without duplicating assets.
- Changing source content invalidates prior upload session and forces a new preview/generation/nonce.
- Removable media (exFAT) and network shares expose **index-only** semantics with no hardlink assumptions.

## Acceptance Gates

- `M01`: Partial media grant, SAF grant revocation, process restart, duplicate wakeups.
- `M02`: Direct read against S3 & WebDAV with desktop/Worker offline; cache hit, cold miss, Range degradation, offline mode.
- `M03`: Upload while publisher offline, OS kill, recovery to `committed_remote` or `conflict` without duplicate ingestion.
- `SDK01`: Independent build against `pfs-sdk` (`base`, `vault`).
- Metrics tracked separately: cold start, APK size, peak RSS, first frame, Range traffic bytes, background recovery, battery across Wi-Fi / cellular / battery saver.
