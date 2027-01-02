# PFS Mobile Android (`apps/mobile/android`)

Android native Kotlin + Jetpack Compose client scaffold for **Personal File Space (TDD v2.5)**.

## Explicit v1 Scope (ADR 0001, TDD v2.5 §1.5 / §6.2.1 / §11.2)

- **Included**:
  - Read-only `MediaStore` (API 34+ `READ_MEDIA_VISUAL_USER_SELECTED` aware) and `SAF` source adapters with partial-grant / revocation tracking (**M01**).
  - Direct cloud storage read controller (`local` / `s3` / `webdav`) with Range-degradation consent prompt (**M02**).
  - Wake-only `WorkManager` scheduler (`PfsSyncWorker`) invoking Core's sole durable `jobs` queue — zero second business queue (**M01 / M03**).
  - Receipt & offline status UI (`仅本机`, `待上传`, `本地已受理·待发布`, `已同步提交`, `冲突`, `备份已覆盖`) and §7.3 release-source safety gate (**M03**).
  - UniFFI / C ABI bridge contract (`PfsCoreBridge.kt`, `UniFFiPfsCoreBridge.kt`) ready to link `sdk/bindings/` (`libpfs_sdk_ffi.so`), plus `InMemoryPfsCoreBridge` for M0 preview and unit tests.
  - Five Compose screens: Gallery (`图库`), Files (`文件`), Facets (`分面`), Queue & Receipts (`队列`), Settings & Storage (`设置`).
- **Explicitly excluded in v1**:
  - NO vault creation.
  - NO desktop hardlink enumeration or rewrite operations.
  - NO authoritative publisher sequencer / epoch handoff.
  - NO remote GC dispatch.
  - NO `MANAGE_EXTERNAL_STORAGE` permission; local DB/staging/cache are excluded from Android Auto Backup (`allowBackup="false"`).
  - `DocumentsProvider` / `CloudMediaProvider` extensions are not yet claimed as implemented/verified (planned per `platforms/android`).

## Running Unit Tests (M01–M03)

```bash
gradle testDebugUnitTest
```
