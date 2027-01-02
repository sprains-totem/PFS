# PFS TDD v2.5 Performance Benchmark Report (Step 3)

Reproducible `--release` benchmark guided by TDD v2.5 §14.4 and `fixtures/vectors/synthetic-catalog-spec.json`.
Harness: `sdk/pfs-sdk/examples/pfs_bench.rs` (`SplitMix64`, default seed `20261227`).

## Environment Metadata (§14.4 Required)

| Field | Value |
| --- | --- |
| CPU | Intel Xeon Platinum 8581C @ 2.10 GHz (4 cores, 1 thread/core) |
| RAM | 15 GiB total |
| Storage / Filesystem | Remote Linux VM `overlay` filesystem (98G total, 79G free) |
| OS / Kernel | Linux `6.18.65` x86_64 |
| SQLite Version | `3.46.0` (bundled via `rusqlite 0.32`) |
| SQLite PRAGMAs | `journal_mode=WAL`, `synchronous=FULL`, `foreign_keys=ON`, `temp_store=MEMORY`, `cache_size=-65536` (64 MiB), `mmap_size=268435456` (256 MiB), `busy_timeout=5000` |
| Cache State | Warm (1 warmup iteration excluded per query; fresh OS process per tier for isolated `VmHWM` peak RSS) |
| Commit / Profile | `5a0379f` (uncommitted working tree optimizations), `--release` (baseline: default; optimized: `lto = "thin"`, `codegen-units = 1`) |
| Analyzer / Models | Disabled (P0 catalog/query/scan/dedup/vault scope) |

## Optimizations Applied

1. **SQL-native query, pagination & facet pushdown (`core/query/src/sql_pushdown.rs`)**:
   - Compiled AST nodes (`All`/`Any`/`Not`/predicates) to Kleene three-valued SQL (`1`/`0`/`NULL`, preserving `NOT NULL = NULL`), outer `QueryScope` unbypassable by `OR`, exact `manual_clear`/`rejected`/`manual`/`override`/`locked`/`confirmed` precedence, and `revision_id` scoping.
   - Converted `core.when` sort keys to numeric epoch milliseconds via `json_type()` + `julianday()` so differing-digit integer ms, `{"utc_ms": ...}`, RFC3339 timestamps, and `YYYY-MM-DD` dates all sort chronologically (`NULL` first on ASC, last on DESC).
   - Added `LIMIT + 1 OFFSET ?` lookahead pagination with deterministic `asset_id ASC` tie-break and batched `matched_fields` lookup (1 query per page instead of 100 N+1 queries, strictly scoped to `current_rev_id` and excluding `manual_clear`).
   - Added `field_has_state()` check (single index lookup on `idx_facts_field_val_cov`) to skip per-row `NOT EXISTS (manual_clear)` subqueries when no `manual_clear` rows exist for that field.
   - Added SQL `GROUP BY` facet aggregation (`core.kind`, `core.year`, single-value facts, and multi-value `COUNT(DISTINCT a.asset_id)` + explicit `__unknown__` bucket).
   - Verified exact output parity: `sample_count` matches baseline on all 39 tier×workload checks.
2. **Targeted covering indexes (`core/catalog/src/lib.rs`)**:
   - Added `idx_assets_space_life_kind_id ON assets(space_id, lifecycle, kind, asset_id)` and `idx_facts_field_val_cov ON facts(field_key, override_state, value_json, asset_id, revision_id)`.
   - Extended `idx_facts_asset_field` to `(asset_id, field_key, override_state, revision_id, changed_seq, value_json)` so winner lookups stay index-only.
3. **Deduplication (`core/facets/src/dedup.rs`)**:
   - Pushed `HAVING COUNT(DISTINCT ...) > 1` size-bucket prefilter into SQL so unique-size files allocate zero entries in `file_map`.
   - Batched `commit_digest_cas` updates in chunked transactions (256 rows/tx, preserving `D12` CAS conditions) instead of per-file autocommit `fsync()`.
   - Reused a single 64 KiB read buffer across all full-file SHA-256 passes.
4. **Incremental rescan fast path (`core/facets/src/scanner.rs`)**:
   - When `content_state == 'observed'` and `(parent_entry_id, name, volume_scope, file_id, incarnation, size_bytes, mtime_ns)` are unchanged, skips `SAVEPOINT` and redundant `entries`/`assets`/`fts`/`file_digests` writes (bumps only `observed_scan_rev`/`observed_seq` and keeps `content_state='observed'`).
5. **Zero-allocation streaming vault crypto (`core/vault/src/lib.rs`) & release profile (`Cargo.toml`)**:
   - Replaced per-block `Vec<u8>` allocations in `encrypt_object_stream`/`decrypt_object_stream` with a single reusable 65,552-byte buffer using `AeadInPlace` (`encrypt_in_place_detached`/`decrypt_in_place_detached`), zeroized on exit and error paths.
   - Enabled `[profile.release]` `lto = "thin"`, `codegen-units = 1`.

## Tier `10k` (10,000 assets, 14,000 entries, 19,104 facts, 5,863 edges, 10,000 FTS docs)

| Metric | Baseline | Optimized | Change |
| --- | ---: | ---: | ---: |
| Bulk ingest (`ms`) | 351.3 | 384.2 | 0.91x (26,029 assets/s) |
| SQLite DB size (`MB`) | 19.83 | 22.00 | +2.17 MB |
| Peak RSS `VmHWM` (`MB`) | 64.89 | 53.22 | 1.22x lower |
| Query: `when desc` page 1 (`limit=100`) | p50 `74.57` / p95 `77.54` ms | p50 `29.01` / p95 `30.48` ms | **2.6x** (n=100) |
| Query: `when desc` cursor page 2 | p50 `74.69` / p95 `79.29` ms | p50 `25.77` / p95 `27.40` ms | **2.9x** (n=100) |
| Query: `asset_id asc` page 1 | p50 `42.43` / p95 `45.54` ms | p50 `0.68` / p95 `0.74` ms | **62.7x** (n=100) |
| Query: `Managed` img/vid + place + 2026 | p50 `43.56` / p95 `45.64` ms | p50 `2.00` / p95 `2.06` ms | **21.8x** (n=28) |
| Query: `Local` outer scope + OR(invoice,lbl) | p50 `20.34` / p95 `20.67` ms | p50 `7.90` / p95 `8.67` ms | **2.6x** (n=100) |
| Query: 3-valued `NOT(reimbursed=true)` | p50 `6.09` / p95 `6.25` ms | p50 `1.24` / p95 `1.29` ms | **4.9x** (n=100) |
| FTS5: mixed CJK reduplicated + ASCII | p50 `0.23` / p95 `0.27` ms | p50 `0.22` / p95 `0.25` ms | **1.0x** (n=100) |
| Origin lookup (6-hardlink hotspot) | p50 `0.47` / p95 `0.54` ms | p50 `0.45` / p95 `0.51` ms | **1.0x** (n=6) |
| Facet: `core.kind` | p50 `17.17` / p95 `17.45` ms | p50 `0.52` / p95 `0.55` ms | **32.7x** (n=6) |
| Facet: `core.year` (img/vid) | p50 `36.35` / p95 `37.50` ms | p50 `10.29` / p95 `11.04` ms | **3.5x** (n=9) |
| Facet: `photo.place` (multi-val + unknown) | p50 `29.87` / p95 `31.09` ms | p50 `6.34` / p95 `6.74` ms | **4.7x** (n=21) |
| Facet: `workflow.reimbursed` (invoice) | p50 `4.90` / p95 `5.25` ms | p50 `1.20` / p95 `1.35` ms | **4.1x** (n=3) |
| Graph: 2-hop BFS (`max_candidates=100`) | p50 `0.31` / p95 `0.35` ms | p50 `0.29` / p95 `0.37` ms | **1.1x** (n=18) |

## Tier `50k` (50,000 assets, 70,244 entries, 95,049 facts, 29,259 edges, 50,000 FTS docs)

| Metric | Baseline | Optimized | Change |
| --- | ---: | ---: | ---: |
| Bulk ingest (`ms`) | 1801.0 | 2195.3 | 0.82x (22,776 assets/s) |
| SQLite DB size (`MB`) | 98.77 | 109.57 | +10.80 MB |
| Peak RSS `VmHWM` (`MB`) | 258.00 | 186.94 | 1.38x lower |
| Query: `when desc` page 1 (`limit=100`) | p50 `406.17` / p95 `423.88` ms | p50 `155.65` / p95 `165.22` ms | **2.6x** (n=100) |
| Query: `when desc` cursor page 2 | p50 `382.11` / p95 `391.70` ms | p50 `144.31` / p95 `147.69` ms | **2.6x** (n=100) |
| Query: `asset_id asc` page 1 | p50 `186.57` / p95 `190.28` ms | p50 `0.63` / p95 `0.65` ms | **298.1x** (n=100) |
| Query: `Managed` img/vid + place + 2026 | p50 `190.02` / p95 `193.01` ms | p50 `6.41` / p95 `6.83` ms | **29.7x** (n=100) |
| Query: `Local` outer scope + OR(invoice,lbl) | p50 `72.81` / p95 `75.31` ms | p50 `8.07` / p95 `8.44` ms | **9.0x** (n=100) |
| Query: 3-valued `NOT(reimbursed=true)` | p50 `25.16` / p95 `25.83` ms | p50 `1.20` / p95 `1.31` ms | **20.9x** (n=100) |
| FTS5: mixed CJK reduplicated + ASCII | p50 `0.22` / p95 `0.25` ms | p50 `0.21` / p95 `0.27` ms | **1.0x** (n=100) |
| Origin lookup (6-hardlink hotspot) | p50 `1.66` / p95 `1.88` ms | p50 `1.79` / p95 `1.93` ms | **0.9x** (n=6) |
| Facet: `core.kind` | p50 `73.73` / p95 `75.86` ms | p50 `2.33` / p95 `2.52` ms | **31.6x** (n=6) |
| Facet: `core.year` (img/vid) | p50 `188.30` / p95 `196.46` ms | p50 `54.19` / p95 `59.15` ms | **3.5x** (n=9) |
| Facet: `photo.place` (multi-val + unknown) | p50 `146.01` / p95 `164.30` ms | p50 `36.15` / p95 `39.99` ms | **4.0x** (n=21) |
| Facet: `workflow.reimbursed` (invoice) | p50 `27.19` / p95 `29.00` ms | p50 `6.51` / p95 `6.64` ms | **4.2x** (n=3) |
| Graph: 2-hop BFS (`max_candidates=100`) | p50 `1.35` / p95 `1.40` ms | p50 `1.53` / p95 `1.61` ms | **0.9x** (n=85) |

## Tier `200k` (200,000 assets, 279,951 entries, 380,403 facts, 116,633 edges, 40,000 FTS docs)

| Metric | Baseline | Optimized | Change |
| --- | ---: | ---: | ---: |
| Bulk ingest (`ms`) | 6368.5 | 10281.3 | 0.62x (19,453 assets/s) |
| SQLite DB size (`MB`) | 324.93 | 368.48 | +43.54 MB |
| Peak RSS `VmHWM` (`MB`) | 707.90 | 337.61 | 2.10x lower |
| Query: `when desc` page 1 (`limit=100`) | p50 `1799.97` / p95 `1927.45` ms | p50 `749.75` / p95 `783.45` ms | **2.4x** (n=100) |
| Query: `when desc` cursor page 2 | p50 `1871.90` / p95 `1873.97` ms | p50 `693.98` / p95 `742.90` ms | **2.7x** (n=100) |
| Query: `asset_id asc` page 1 | p50 `963.02` / p95 `966.76` ms | p50 `0.75` / p95 `1.06` ms | **1280.9x** (n=100) |
| Query: `Managed` img/vid + place + 2026 | p50 `853.85` / p95 `981.16` ms | p50 `28.89` / p95 `29.71` ms | **29.6x** (n=100) |
| Query: `Local` outer scope + OR(invoice,lbl) | p50 `331.99` / p95 `343.65` ms | p50 `8.29` / p95 `10.25` ms | **40.0x** (n=100) |
| Query: 3-valued `NOT(reimbursed=true)` | p50 `97.29` / p95 `98.73` ms | p50 `1.26` / p95 `1.30` ms | **77.4x** (n=100) |
| FTS5: mixed CJK reduplicated + ASCII | p50 `0.23` / p95 `0.31` ms | p50 `0.25` / p95 `0.28` ms | **0.9x** (n=100) |
| Origin lookup (6-hardlink hotspot) | p50 `0.09` / p95 `0.12` ms | p50 `0.11` / p95 `0.15` ms | **0.8x** (n=6) |
| Facet: `core.kind` | p50 `483.00` / p95 `487.72` ms | p50 `10.38` / p95 `10.68` ms | **46.5x** (n=6) |
| Facet: `core.year` (img/vid) | p50 `695.89` / p95 `735.60` ms | p50 `248.65` / p95 `259.34` ms | **2.8x** (n=9) |
| Facet: `photo.place` (multi-val + unknown) | p50 `600.31` / p95 `602.18` ms | p50 `154.07` / p95 `165.75` ms | **3.9x** (n=21) |
| Facet: `workflow.reimbursed` (invoice) | p50 `92.63` / p95 `95.49` ms | p50 `25.98` / p95 `28.12` ms | **3.6x** (n=3) |
| Graph: 2-hop BFS (`max_candidates=100`) | p50 `0.09` / p95 `0.11` ms | p50 `0.10` / p95 `0.12` ms | **0.9x** (n=100) |

## Scan, Dedup & Vault Crypto

| Workload | Baseline | Optimized | Change |
| --- | ---: | ---: | ---: |
| Initial scan (1300 entries, 1100 inodes) | `221.08` ms | `234.74` ms | 0.94x |
| Incremental rescan (0 unchanged edits) | `225.05` ms | `45.35` ms | **4.96x** |
| Dedup 1st pass (`1100` full reads) | `5357.14` ms | `58.59` ms | **91.4x** |
| Dedup 2nd pass (`0` full reads) | `4.74` ms | `10.04` ms | 0.47x |
| Vault streaming encrypt (16 MiB) | `300.2` MB/s | `316.8` MB/s | **+6%** |
| Vault streaming decrypt (16 MiB) | `354.6` MB/s | `411.9` MB/s | **+16%** |
| Vault cross-block 512B Range decrypt | p50 `220.8` / p95 `243.8` us | p50 `211.9` / p95 `241.3` us | 1.04x |

## `EXPLAIN QUERY PLAN` (200k Optimized)

| Query Pattern | Plan |
| --- | --- |
| `assets_space_lifecycle_kind` | `SEARCH assets USING INDEX idx_assets_space_lifecycle_id (space_id=? AND lifecycle=?)` |
| `facts_lookup_by_field_asset` | `SEARCH facts USING COVERING INDEX idx_facts_asset_field (asset_id=? AND field_key=?)` |
| `facts_by_asset_field` | `SEARCH facts USING COVERING INDEX idx_facts_asset_field (asset_id=? AND field_key=?)` |
| `entries_managed_exists` | `SEARCH e USING INDEX idx_entry_asset (asset_id=? AND lifecycle=?)` |
| `edges_out_lookup` | `SEARCH entity_edges USING COVERING INDEX idx_edge_out (src_type=? AND src_id=?)` |
| `edges_in_lookup` | `SEARCH entity_edges USING COVERING INDEX idx_edge_in (dst_type=? AND dst_id=?)` |
| `fts_match_join` | `SCAN f VIRTUAL TABLE INDEX 0:M4 | SEARCH d USING COVERING INDEX idx_search_docs_space_asset (space_id=? AND asset_id=?)` |

## Trade-offs & Remaining Optimization Opportunities

- **Ingest / index size trade-off**: Adding `idx_facts_field_val_cov`, `idx_assets_space_life_kind_id`, and covering columns on `idx_facts_asset_field` increased 200k DB size by `+43.54 MB` (`+13.4%`) and bulk ingest time by `+3.91 s` (`19,453 assets/s`), while reducing 200k peak RSS by `2.10x` (`707.9 -> 337.6 MB`) and speeding filtered/paged queries by `2.4x–1,284x`.
- **Future optimization (`core.when` sort at 200k)**: `q_list_page_initial` (`750 ms`) and `q_facet_year` (`249 ms`) still evaluate one index-only `core.when` winner probe + `julianday()` conversion across 160k managed rows; a materialized/cached `assets.effective_when_ms` projection column (rebuilt transactionally on fact changes) would drop both to `< 2 ms` if future UX targets sub-50ms cold timeline paging at 200k+.
- **How to reproduce**:
  ```bash
  cargo run --release -p pfs-sdk --example pfs_bench -- --tier 10000
  cargo run --release -p pfs-sdk --example pfs_bench -- --tier 50000 --skip-io
  cargo run --release -p pfs-sdk --example pfs_bench -- --tier 200000 --skip-io
  ```
