/*
 * Personal Data Space Core SDK — Stable C99 ABI Header (TDD v2.5 §6.2.1, §6.3)
 *
 * Envelope contract (UTF-8 JSON):
 *   Success: {"ok": <payload>}
 *   Failure: {"error": {"code": "<ERROR_CODE>", "message": "...", "retryable": bool,
 *                       "next_step": "...", "nextStep": "...", "op_id": null|string, "opId": null|string}}
 *
 * Memory ownership:
 *   - Every `char*` returned by `pfs_ffi_invoke` or `pfs_ffi_describe_static` is heap-allocated
 *     by Rust (`libpfs_sdk`) and MUST be freed exactly once using `pfs_ffi_free_string`.
 *   - Every `PfsSdkHandle*` returned by `pfs_sdk_open` MUST be released using `pfs_sdk_close`.
 *   - Passing NULL to `pfs_ffi_free_string` or `pfs_sdk_close` is a safe no-op.
 *   - Repeated `content.close` calls for the same `handle_id` are strictly idempotent.
 */

#ifndef PFS_SDK_H
#define PFS_SDK_H

#include <stdint.h>
#include <stdbool.h>

#ifdef __cplusplus
extern "C" {
#endif

#define PFS_SDK_API_VERSION 1u
#define PFS_PLUGIN_API_VERSION 1u
#define PFS_DB_SCHEMA_VERSION 25u
#define PFS_VAULT_FORMAT_VERSION 1u

/** Opaque Core SDK instance handle. Not thread-safe without external synchronization. */
typedef struct PfsSdkHandle PfsSdkHandle;

/**
 * Open a Core SDK instance configured by a JSON `SdkConfig` string.
 * Pass NULL for a default in-memory catalog (`space_id="default"`, `device_id="ffi-device"`).
 *
 * Returns NULL if configuration is invalid or opening the SQLite catalog / writer lock fails.
 */
PfsSdkHandle* pfs_sdk_open(const char* config_json);

/**
 * Close and release a `PfsSdkHandle` previously created by `pfs_sdk_open`.
 * Safe to call with NULL.
 */
void pfs_sdk_close(PfsSdkHandle* handle);

/**
 * Dispatch a Core SDK method using the structured JSON envelope contract expected by
 * Android `UniFFiPfsCoreBridge.kt` and desktop/native FFI hosts.
 *
 * Supported methods:
 *   - "sdk.describe"
 *   - "storage.list_plugins", "storage.list_instances", "storage.probe"
 *   - "catalog.attach_source", "catalog.sync_source_observation", "catalog.list_tracked_observations",
 *     "catalog.list_children", "catalog.query", "catalog.facets", "catalog.explain", "catalog.locations"
 *   - "commands.preview", "commands.commit", "commands.get_receipt", "commands.list_receipts",
 *     "commands.apply_terminal_receipt", "commands.reconcile_after_restart"
 *   - "content.open", "content.read_at", "content.close", "cache.evict"
 *   - "jobs.observe", "jobs.enqueue_collect", "jobs.claim_next", "jobs.advance_checkpoint",
 *     "jobs.pause", "jobs.needs_review", "jobs.complete", "jobs.resume",
 *     "jobs.resume_for_source", "jobs.cancel", "jobs.list"
 *   - "restore.inspect", "restore.verify"
 *   - Feature-gated routes: "vault.create", "filing.dedup", "filing.execute",
 *     "publisher.status", "publisher.publish", "gc.sweep"
 *
 * Uncompiled Cargo features return `{"error": {"code": "FEATURE_DISABLED", ...}}`.
 * Caller MUST free the returned NUL-terminated UTF-8 JSON string via `pfs_ffi_free_string`.
 */
char* pfs_ffi_invoke(
    PfsSdkHandle* handle,
    const char* method,
    const char* request_json
);

/**
 * Query static compiled SDK versions and enabled feature flags before opening a catalog.
 * Returns `{"ok": VersionsAndFeatures}`.
 * Caller MUST free the returned string via `pfs_ffi_free_string`.
 */
char* pfs_ffi_describe_static(void);

/**
 * Release a UTF-8 string previously returned by `pfs_ffi_invoke` or `pfs_ffi_describe_static`.
 * Safe to call with NULL.
 */
void pfs_ffi_free_string(char* ptr);

#ifdef __cplusplus
}
#endif

#endif /* PFS_SDK_H */
