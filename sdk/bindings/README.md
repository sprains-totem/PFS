# PFS Core SDK Language Bindings (`sdk/bindings/`)

Language-neutral binding definitions for `sdk/pfs-sdk` (`libpfs_sdk`), aligned with TDD v2.5 §6.2.1, §6.3, §11.2, and `contracts/compatibility-matrix.json`.

## Artifacts
- [`pfs.udl`](pfs.udl): UniFFI UDL interface definition matching `apps/mobile/android/.../UniFFiPfsCoreBridge.kt`.
- [`pfs_sdk.h`](pfs_sdk.h): Stable C99 ABI header exporting `pfs_sdk_open`, `pfs_sdk_close`, `pfs_ffi_invoke`, `pfs_ffi_describe_static`, and `pfs_ffi_free_string`.

## Wire Envelope Contract
Every `pfs_ffi_invoke(handle, method, request_json)` call returns a UTF-8 JSON object:
- **Success**: `{"ok": <payload>}`
- **Failure**: `{"error": {"code": "<SCREAMING_SNAKE_CASE>", "message": "...", "retryable": bool, "next_step": "...", "nextStep": "...", "op_id": null|string, "opId": null|string}}`

## Host Feature Profiles (`SDK01`)
| Host | Cargo Features | Excluded Capabilities (`FEATURE_DISABLED`) |
|---|---|---|
| Minimal / Base | `--no-default-features --features base` | `vault`, `filing`, `publisher`, `backup` |
| Mobile Android | `--no-default-features --features vault` | `filing`, `publisher`, `backup` (no hardlink ops, no publisher, no GC) |
| Recovery CLI | `--no-default-features --features vault,backup` | `filing`, `publisher`, GUI |
| Desktop / Worker | `--features full` (default) | None |
