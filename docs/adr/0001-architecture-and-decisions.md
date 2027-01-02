# ADR 0001: Architecture, Optimal Technology Selections, and Open Decisions (TDD v2.5)

- **Status**: Accepted (2026-12-27)
- **Branch**: `feat/tdd-v2.5-rewrite`
- **Reference**: `docs/tdd/个人数据空间-TDD-v2.5.md`

## Context

TDD v2.5 intentionally leaves several implementation choices open (desktop UI framework, exact Rust crate stack, HTTP/S3/WebDAV transport library, Android binding mechanism, mobile vault-creation scope, and database/serialization details). Per instruction to make optimal choices for undecided items, this ADR locks the baseline choices for the clean-slate rewrite.

## Decisions

| Topic | Optimal Choice | Rationale |
|---|---|---|
| Core SDK language | **Rust 2021 edition (stable 1.100+)** Cargo workspace | Top-priority candidate in TDD v2.5 §6.1; single shared source of truth for identity, query, crypto, sync, GC, and storage contracts across all hosts with no dual implementations. |
| Local database | **SQLite bundled via `rusqlite` with WAL + `PRAGMA foreign_keys = ON` + `synchronous = FULL` + FTS5** | Zero external DB service; deterministic constraint/trigger enforcement for §10 DDL (`operations`, `operation_receipts`, `gc_intents`, `gc_provider_targets`, `filing_events`, `entries`). |
| Crypto primitives | Pure-Rust RustCrypto (`crypto_secretbox` XSalsa20-Poly1305, `chacha20poly1305` XChaCha20-Poly1305, `scrypt` `N=16384,r=8,p=1,dkLen=80`, `hkdf`, `hmac`, `sha2`) | MIT/Apache-2.0 dual-licensed, no C OpenSSL dependency headaches across Android/Windows/macOS/Linux; exact `rclone crypt` chunked body interoperability (`32 + L + 16 * ceil(L / 65536)`). |
| HTTP client for S3 / WebDAV | **`ureq` (with `rustls` TLS) + pure-Rust AWS SigV4 + `quick-xml`** | Synchronous streaming matches the handle/buffer `read_at`/cancel contract without forcing an async runtime onto mobile FFI or Recovery CLI; clean permissive licenses; zero AWS SDK bloat; tiny binary size. |
| Desktop UI | **Tauri v2 (React + TypeScript + Vite)** wrapping `pfs-sdk` directly in Rust | Direct in-process Rust embedding (no extra FFI bridge), MIT-friendly vs Qt LGPL, lightweight binaries vs bundled Chromium. In headless CI/Linux, `apps/desktop` builds its CLI/backend API crate cleanly without requiring WebKitGTK, while `apps/desktop/ui` holds the decoupled UI scaffold. |
| Mobile client | **Android native Kotlin + Jetpack Compose + UniFFI / C ABI (`sdk/bindings`)** | Top-priority route in TDD v2.5 §11.2. **Scope decision**: Mobile v1 is a reader/collector/queue client; it does NOT create vaults or act as authoritative publisher/GC node. |
| Worker | Standalone headless Rust binary (`apps/worker`) | Zero GUI dependency; enforces single-owner local queue lock (`fs2`) and explicit manual `epoch` handoff (`PUB-SEQ`, `W01`). |
| Recovery CLI | Standalone zero-GUI Rust binary (`apps/recovery-cli`) | Compiles with minimal dependencies (`vault`, `catalog`, `storage`, `plugins`), outputs human + JSON integrity reports, exits non-zero on any missing/corrupted/unresolved item unless `--allow-partial` is passed. |
| Storage plugins (v1) | Built-in `local` reference adapter + official `s3` (S3-compatible) + `webdav` | Bundled statically at build time (no plugin marketplace / no dynamic remote code loading per §15.1). |
| Licensing | MIT (aligned with repository `LICENSE`) | All selected crates use permissive licenses (MIT / Apache-2.0 / BSD / ISC / Public Domain SQLite); zero GPL/AGPL code ported. |
| Error & Logging hygiene | Structured `ErrorCode` enum + redacted debug/log formatter | File paths, filenames, OCR, GPS, passphrases, tokens, signatures, and raw queries are excluded from default logs (§15). |
| Single-owner lock | Advisory file lock (`fs2`) on `<space-dir>/.pfs-writer.lock` | Prevents Desktop and local Worker from concurrently consuming the same local write queue (`W01`). Cross-device publishing remains strictly gated by `publisher_state` epoch handoff. |
| Local filename normalization | Unicode NFC + OS-reserved-name neutralization + case-insensitive ASCII/Unicode lowercase fold (`name_key`) + deterministic short-ID disambiguation (`name~<id>.ext`) | Prevents cross-platform collision ambiguities and ensures atomic `entry.update` checks normalized collisions in the destination directory (`R02b`). |
| Backup vs. GC domain check | Explicit `failure_domain` string + root overlap prefix check + alias check | Two instances sharing a root prefix or the same `failure_domain` are NOT counted as independent backups (§7.4.1, `S01`). |

## Deferred (Non-blocking per TDD v2.5)

- macOS `NSFileProviderReplicatedExtension`, Windows `CfAPI`, Linux FUSE/portal mounts (Phase P4/P5; capability matrix placeholders under `platforms/`).
- Optional OCR, face recognition, VLM, and vector search analyzers (Phase P4/P5; clean module boundaries under `analyzers/`).
- Mobile vault creation and long-lived publishing (explicitly deferred per TDD v2.5).
- iOS client and third-party dynamic plugin sandboxing.
