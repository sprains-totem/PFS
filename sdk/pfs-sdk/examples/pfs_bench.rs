//! Reproducible TDD v2.5 §14.4 performance benchmark harness.
//!
//! Usage:
//!   cargo run --release -p pfs-sdk --example pfs_bench
//!   cargo run --release -p pfs-sdk --example pfs_bench -- --tier 200000 --json
//!
//! Follows `fixtures/vectors/synthetic-catalog-spec.json` (default seed 20261227).

use pfs_catalog::CatalogDb;
use pfs_facets::{attach_and_scan_readonly, compute_exact_duplicates};
use pfs_model::{
    CalendarMode, CalendarSpec, QueryAst, QueryNode, QueryPredicate, QueryPredicateOp, QueryScope,
};
use pfs_query::{
    asset_locations, compute_facets, query_assets, search_fts, traverse_graph,
};
use pfs_vault::VaultKeys;
use rusqlite::params;
use serde::Serialize;
use serde_json::Value;
use std::env;
use std::fs;
use std::io::Cursor;
use std::path::Path;
use std::process::Command;
use std::time::Instant;
use tempfile::tempdir;

const DEFAULT_SEED: u64 = 20_261_227;
const SPACE_ID: &str = "sp-bench";

/// Deterministic SplitMix64 PRNG matching `synthetic-catalog-spec.json`.
struct SplitMix64(u64);

impl SplitMix64 {
    fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }
    fn next_usize(&mut self, bound: usize) -> usize {
        (self.next_u64() as usize) % bound
    }
    fn next_ratio(&mut self) -> f64 {
        ((self.next_u64() >> 11) as f64) / ((1u64 << 53) as f64)
    }
}

#[derive(Debug, Serialize)]
struct LatencyStats {
    p50_ms: f64,
    p95_ms: f64,
    min_ms: f64,
    max_ms: f64,
    iters: usize,
    sample_count: usize,
}

#[derive(Debug, Serialize)]
struct TierReport {
    tier: usize,
    seed: u64,
    sqlite_version: String,
    ingest_ms: f64,
    ingest_assets_per_sec: f64,
    entries_count: i64,
    facts_count: i64,
    edges_count: i64,
    fts_docs_count: i64,
    db_size_mb: f64,
    peak_rss_mb: f64,
    q_list_page_initial: LatencyStats,
    q_list_page_cursor_p2: LatencyStats,
    q_list_page_asset_id_order: LatencyStats,
    q_filtered_managed: LatencyStats,
    q_or_with_outer_scope_local: LatencyStats,
    q_three_valued_not: LatencyStats,
    q_fts_mixed: LatencyStats,
    q_origin_lookup_6link: LatencyStats,
    q_facet_kind: LatencyStats,
    q_facet_year: LatencyStats,
    q_facet_place: LatencyStats,
    q_facet_reimbursed: LatencyStats,
    q_graph_2hop: LatencyStats,
    explain_plans: Vec<(String, String)>,
}

#[derive(Debug, Serialize)]
struct IoBenchReport {
    scan_files: usize,
    scan_unique_inodes: usize,
    scan_initial_ms: f64,
    scan_incremental_ms: f64,
    dedup_first_full_reads: usize,
    dedup_first_ms: f64,
    dedup_second_full_reads: usize,
    dedup_second_ms: f64,
    vault_payload_mb: f64,
    vault_encrypt_mb_per_sec: f64,
    vault_decrypt_mb_per_sec: f64,
    vault_range_p50_us: f64,
    vault_range_p95_us: f64,
}

#[derive(Debug, Serialize)]
struct FullBenchReport {
    commit_sha: String,
    build_profile: String,
    cache_state: String,
    tier_reports: Vec<TierReport>,
    io_bench: Option<IoBenchReport>,
}

fn read_vm_hwm_mb() -> f64 {
    if let Ok(status) = fs::read_to_string("/proc/self/status") {
        for line in status.lines() {
            if let Some(rest) = line.strip_prefix("VmHWM:") {
                if let Some(kb_str) = rest.split_whitespace().next() {
                    if let Ok(kb) = kb_str.parse::<f64>() {
                        return kb / 1024.0;
                    }
                }
            }
        }
    }
    0.0
}

fn db_total_size_mb(path: &Path) -> f64 {
    let mut bytes = 0u64;
    for suffix in ["", "-wal", "-shm"] {
        let p = format!("{}{}", path.display(), suffix);
        if let Ok(m) = fs::metadata(p) {
            bytes += m.len();
        }
    }
    (bytes as f64) / (1024.0 * 1024.0)
}

fn percentile(sorted: &[f64], p: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    let idx = ((sorted.len() as f64 - 1.0) * p).round() as usize;
    sorted[idx.min(sorted.len() - 1)]
}

fn bench_ms<F>(iters: usize, mut f: F) -> LatencyStats
where
    F: FnMut() -> usize,
{
    // 1 warmup iteration (excluded) to measure warm OS/SQLite page cache per §14.4.
    let mut sample_count = f();
    let mut samples = Vec::with_capacity(iters);
    for _ in 0..iters {
        let t0 = Instant::now();
        sample_count = f();
        samples.push(t0.elapsed().as_secs_f64() * 1000.0);
    }
    samples.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    LatencyStats {
        p50_ms: percentile(&samples, 0.50),
        p95_ms: percentile(&samples, 0.95),
        min_ms: samples.first().copied().unwrap_or(0.0),
        max_ms: samples.last().copied().unwrap_or(0.0),
        iters,
        sample_count,
    }
}

fn populate_catalog(db: &mut CatalogDb, tier: usize, seed: u64) -> (String, String, f64) {
    let mut rng = SplitMix64(seed ^ (tier as u64));
    db.ensure_space(SPACE_ID, Some("vault-bench")).unwrap();
    db.ensure_namespace_root(SPACE_ID, "ns-managed", "root-m", "managed", "managed")
        .unwrap();
    db.ensure_namespace_root(SPACE_ID, "ns-local", "root-l", "local", "observed")
        .unwrap();

    let t0 = Instant::now();
    let tx = db.conn_mut().transaction().unwrap();
    {
        let mut ins_col = tx
            .prepare_cached("INSERT INTO collections VALUES (?1,?2,?3,'manual',1)")
            .unwrap();
        for c in 0..25usize {
            ins_col
                .execute(params![format!("col_{}", c), SPACE_ID, format!("Collection {}", c)])
                .unwrap();
        }
        let mut ins_lbl = tx
            .prepare_cached("INSERT INTO labels VALUES (?1,?2,'topic',?3,'manual',1)")
            .unwrap();
        for l in 0..80usize {
            ins_lbl
                .execute(params![format!("lbl_{}", l), SPACE_ID, format!("Label {}", l)])
                .unwrap();
        }
        let mut ins_ent = tx
            .prepare_cached("INSERT OR IGNORE INTO entities VALUES (?1,?2,?3,NULL,1)")
            .unwrap();
        for p in 0..20usize {
            ins_ent
                .execute(params![format!("place_{}", p), "place", format!("地点{}", p)])
                .unwrap();
        }
        for p in 0..10usize {
            ins_ent
                .execute(params![format!("person_{}", p), "person", format!("人物{}", p)])
                .unwrap();
        }
    }

    let mut ins_asset = tx
        .prepare_cached(
            "INSERT INTO assets (asset_id, space_id, kind, lifecycle, display_name, current_rev_id, created_seq, changed_seq)
             VALUES (?1,?2,?3,'active',?4,?5,?6,?6)",
        )
        .unwrap();
    let mut ins_blob = tx
        .prepare_cached(
            "INSERT OR IGNORE INTO blobs (blob_id, space_id, plain_size, cipher_profile, key_epoch, created_seq)
             VALUES (?1,?2,?3,'rclone-crypt-xsalsa20poly1305-v1','ep1',?4)",
        )
        .unwrap();
    let mut ins_rev = tx
        .prepare_cached(
            "INSERT INTO asset_revisions (rev_id, asset_id, blob_id, parent_rev_id, source_observation, created_by, created_at_ms, state)
             VALUES (?1,?2,?3,NULL,NULL,'bench',1767225600000,'available')",
        )
        .unwrap();
    let mut ins_entry = tx
        .prepare_cached(
            "INSERT INTO entries (entry_id, space_id, parent_entry_id, asset_id, name, entry_kind, name_rev, parent_rev, lifecycle, namespace_id, name_key, origin)
             VALUES (?1,?2,?3,?4,?5,'file',0,0,'active',?6,?7,?8)",
        )
        .unwrap();
    let mut ins_fact = tx
        .prepare_cached(
            "INSERT INTO facts (fact_id, asset_id, revision_id, field_key, value_type, value_json, source, confidence, override_state, analyzer_version, changed_seq)
             VALUES (?1,?2,?3,?4,?5,?6,?7,0.95,?8,'v1',?9)",
        )
        .unwrap();
    let mut ins_cm = tx
        .prepare_cached("INSERT OR IGNORE INTO collection_members VALUES (?1,?2,1,?3)")
        .unwrap();
    let mut ins_al = tx
        .prepare_cached("INSERT OR IGNORE INTO asset_labels VALUES (?1,?2,1,?3)")
        .unwrap();
    let mut ins_edge = tx
        .prepare_cached(
            "INSERT INTO entity_edges (edge_id, src_type, src_id, predicate, dst_type, dst_id, provenance, status, version_ref, changed_seq)
             VALUES (?1,?2,?3,?4,?5,?6,'bench','confirmed',NULL,?7)",
        )
        .unwrap();
    let mut ins_sdoc = tx
        .prepare_cached("INSERT INTO search_docs (asset_id, space_id, title, body, bigrams) VALUES (?1,?2,?3,?4,?5)")
        .unwrap();
    let mut ins_fts = tx
        .prepare_cached("INSERT INTO search_fts (asset_id, title, body, bigrams) VALUES (?1,?2,?3,?4)")
        .unwrap();

    let years = [2019, 2020, 2021, 2022, 2023, 2024, 2025, 2026];
    let mut hotspot_asset_id = String::new();
    let mut fact_seq = 0i64;
    let mut edge_seq = 0i64;
    let mut entry_seq = 0i64;

    // Index FTS for 20% of records in 200k tier (all records in 10k/50k) to keep DB gen realistic & fast.
    let fts_stride = if tier >= 200_000 { 5 } else { 1 };
    let words_zh = ["慢慢整理", "好好复盘", "杭州酒店", "星星点灯", "家庭相册", "报销凭证"];

    for i in 0..tier {
        let aid = format!("a{:06}", i);
        let rev_id = format!("r{:06}", i);
        let r_kind = rng.next_ratio();
        let (kind, ext) = if r_kind < 0.52 {
            ("image", "heic")
        } else if r_kind < 0.58 {
            ("video", "mp4")
        } else if r_kind < 0.80 {
            ("document", "pdf")
        } else if r_kind < 0.88 {
            ("invoice_receipt", "pdf")
        } else if r_kind < 0.92 {
            ("audio", "m4a")
        } else {
            ("file", "bin")
        };
        let is_managed = i % 5 != 0; // 80% managed, 20% local-only
        let blob_idx = if rng.next_ratio() < 0.12 && i > 100 {
            i - 100
        } else {
            i
        };
        let blob_id = format!("{:064x}", blob_idx);
        let seq = (i as i64) + 1;
        let name = format!("item_{:06}.{}", i, ext);

        ins_asset
            .execute(params![aid, SPACE_ID, kind, name, rev_id, seq])
            .unwrap();
        if blob_idx == i {
            let sz = (rng.next_usize(10_000_000) + 1024) as i64;
            ins_blob.execute(params![blob_id, SPACE_ID, sz, seq]).unwrap();
        }
        ins_rev.execute(params![rev_id, aid, blob_id]).unwrap();

        // Entries: first asset is always a 6-hardlink hotspot (D01 / q_origin_lookup).
        let num_links = if i == 0 {
            hotspot_asset_id = aid.clone();
            6
        } else {
            let rl = rng.next_ratio();
            if rl < 0.72 { 1 } else if rl < 0.88 { 2 } else { 3 }
        };
        for lk in 0..num_links {
            entry_seq += 1;
            let (parent, ns, origin) = if is_managed {
                ("root-m", "ns-managed", "managed")
            } else {
                ("root-l", "ns-local", "observed")
            };
            let ename = if lk == 0 {
                name.clone()
            } else {
                format!("hl{}_{}", lk, name)
            };
            ins_entry
                .execute(params![
                    format!("e{:07}", entry_seq),
                    SPACE_ID,
                    parent,
                    aid,
                    ename,
                    ns,
                    ename.to_ascii_lowercase(),
                    origin
                ])
                .unwrap();
        }

        // Facts: core.when (8% unknown, last 2 years ~45%)
        let r_when = rng.next_ratio();
        if r_when >= 0.08 {
            let y_idx = if rng.next_ratio() < 0.45 {
                6 + rng.next_usize(2)
            } else {
                rng.next_usize(6)
            };
            let month = 1 + rng.next_usize(12);
            let day = 1 + rng.next_usize(28);
            let date_str = format!("\"{}-{:02}-{:02}T10:00:00Z\"", years[y_idx], month, day);
            fact_seq += 1;
            ins_fact
                .execute(params![
                    format!("f{:08}", fact_seq),
                    aid,
                    rev_id,
                    "core.when",
                    "timestamp_tz",
                    date_str,
                    "exif",
                    "none",
                    seq
                ])
                .unwrap();
        }

        // photo.place (55% populated)
        if rng.next_ratio() < 0.55 {
            let place = format!("\"place_{}\"", rng.next_usize(20));
            let ov = if rng.next_ratio() < 0.05 { "locked" } else { "none" };
            fact_seq += 1;
            ins_fact
                .execute(params![
                    format!("f{:08}", fact_seq),
                    aid,
                    rev_id,
                    "photo.place",
                    "entity_id",
                    place,
                    if ov == "locked" { "manual" } else { "analyzer" },
                    ov,
                    seq
                ])
                .unwrap();
        }

        // person.id (25% populated)
        if rng.next_ratio() < 0.25 {
            let person = format!("\"person_{}\"", rng.next_usize(10));
            fact_seq += 1;
            ins_fact
                .execute(params![
                    format!("f{:08}", fact_seq),
                    aid,
                    rev_id,
                    "person.id",
                    "entity_id",
                    person,
                    "face",
                    "none",
                    seq
                ])
                .unwrap();
            edge_seq += 1;
            ins_edge
                .execute(params![
                    format!("ed{:07}", edge_seq),
                    "asset",
                    aid,
                    "depicts",
                    "person",
                    format!("person_{}", i % 10),
                    seq
                ])
                .unwrap();
        }

        // invoice workflow.reimbursed (45% true, 35% false, 20% unknown)
        if kind == "invoice_receipt" {
            let rr = rng.next_ratio();
            if rr < 0.80 {
                let b = if rr < 0.45 { "true" } else { "false" };
                fact_seq += 1;
                ins_fact
                    .execute(params![
                        format!("f{:08}", fact_seq),
                        aid,
                        rev_id,
                        "workflow.reimbursed",
                        "boolean",
                        b,
                        "manual",
                        "confirmed",
                        seq
                    ])
                    .unwrap();
            }
        }

        // Occasional stale revision fact (12%) to exercise revision_id scoping.
        if rng.next_ratio() < 0.12 {
            fact_seq += 1;
            ins_fact
                .execute(params![
                    format!("f{:08}", fact_seq),
                    aid,
                    format!("old-rev-{}", i),
                    "photo.place",
                    "entity_id",
                    "\"place_19\"",
                    "analyzer",
                    "none",
                    seq
                ])
                .unwrap();
        }

        // Collections & labels
        if i % 8 == 0 {
            ins_cm
                .execute(params![format!("col_{}", i % 25), aid, seq])
                .unwrap();
        }
        let n_lbl = rng.next_usize(4);
        for l in 0..n_lbl {
            ins_al
                .execute(params![format!("lbl_{}", (i + l * 7) % 80), aid, seq])
                .unwrap();
        }

        // Event edges linking ~30% assets into trip events (2-hop graph bench).
        if i % 3 == 0 {
            edge_seq += 1;
            ins_edge
                .execute(params![
                    format!("ed{:07}", edge_seq),
                    "asset",
                    aid,
                    "belongs_to",
                    "event",
                    format!("event_{}", i % 200),
                    seq
                ])
                .unwrap();
        }

        // FTS5 docs
        if i % fts_stride == 0 {
            let zh = words_zh[i % words_zh.len()];
            let title = if kind == "invoice_receipt" {
                format!("invoice_2025_Q4_{:06}.pdf {}", i, zh)
            } else {
                format!("IMG_20261001_{:06}.{} {}", i, ext, zh)
            };
            let body = format!("archive record {} {} {} note", i, kind, zh);
            let bg = pfs_model::chinese_bigrams(&format!("{} {}", title, body));
            ins_sdoc
                .execute(params![aid, SPACE_ID, title, body, bg])
                .unwrap();
            ins_fts.execute(params![aid, title, body, bg]).unwrap();
        }
    }

    drop(ins_asset);
    drop(ins_blob);
    drop(ins_rev);
    drop(ins_entry);
    drop(ins_fact);
    drop(ins_cm);
    drop(ins_al);
    drop(ins_edge);
    drop(ins_sdoc);
    drop(ins_fts);
    tx.commit().unwrap();
    let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
    (hotspot_asset_id, "event_0".to_string(), elapsed_ms)
}

fn collect_explain_plans(db: &CatalogDb) -> Vec<(String, String)> {
    let queries = [
        (
            "assets_space_lifecycle_kind",
            "SELECT asset_id FROM assets WHERE space_id='sp-bench' AND lifecycle='active' AND kind IN ('image','video') ORDER BY asset_id LIMIT 100",
        ),
        (
            "facts_lookup_by_field_asset",
            "SELECT asset_id, value_json FROM facts WHERE field_key='photo.place' AND asset_id='a000001'",
        ),
        (
            "facts_by_asset_field",
            "SELECT field_key, value_json FROM facts WHERE asset_id='a000001' AND field_key='core.when'",
        ),
        (
            "entries_managed_exists",
            "SELECT 1 FROM entries e WHERE e.asset_id='a000001' AND e.origin='managed' AND e.lifecycle='active'",
        ),
        (
            "edges_out_lookup",
            "SELECT predicate, dst_type, dst_id FROM entity_edges WHERE src_type='event' AND src_id='event_0'",
        ),
        (
            "edges_in_lookup",
            "SELECT predicate, src_type, src_id FROM entity_edges WHERE dst_type='event' AND dst_id='event_0'",
        ),
        (
            "fts_match_join",
            "SELECT f.asset_id FROM search_fts f JOIN search_docs d ON d.asset_id=f.asset_id WHERE d.space_id='sp-bench' AND search_fts MATCH '\"杭州\"' LIMIT 100",
        ),
    ];
    let mut out = Vec::new();
    for (name, sql) in queries {
        let mut details = Vec::new();
        if let Ok(mut stmt) = db.conn().prepare(&format!("EXPLAIN QUERY PLAN {}", sql)) {
            if let Ok(rows) = stmt.query_map([], |r| r.get::<_, String>(3)) {
                for r in rows.flatten() {
                    details.push(r);
                }
            }
        }
        out.push((name.to_string(), details.join(" | ")));
    }
    out
}

fn run_tier(tier: usize, seed: u64) -> TierReport {
    let tmp = tempdir().unwrap();
    let db_path = tmp.path().join(format!("bench_{}.db", tier));
    let mut db = CatalogDb::open(&db_path).unwrap();

    let sqlite_version: String = db
        .conn()
        .query_row("SELECT sqlite_version()", [], |r| r.get(0))
        .unwrap();

    let (hotspot_aid, event_id, ingest_ms) = populate_catalog(&mut db, tier, seed);
    let _ = db.conn().execute_batch("PRAGMA wal_checkpoint(TRUNCATE); ANALYZE;");
    let db_size_mb = db_total_size_mb(&db_path);

    let entries_count: i64 = db.conn().query_row("SELECT count(*) FROM entries", [], |r| r.get(0)).unwrap();
    let facts_count: i64 = db.conn().query_row("SELECT count(*) FROM facts", [], |r| r.get(0)).unwrap();
    let edges_count: i64 = db.conn().query_row("SELECT count(*) FROM entity_edges", [], |r| r.get(0)).unwrap();
    let fts_docs_count: i64 = db.conn().query_row("SELECT count(*) FROM search_docs", [], |r| r.get(0)).unwrap();

    let iters = if tier >= 200_000 { 5 } else { 15 };

    let ast_initial = QueryAst {
        schema: 1,
        scope: QueryScope::Managed,
        filter: QueryNode::Predicate(QueryPredicate {
            field: "core.kind".into(),
            op: QueryPredicateOp::In,
            value: serde_json::json!(["image", "video", "document", "invoice_receipt", "audio", "file"]),
        }),
        calendar: Some(CalendarSpec {
            mode: CalendarMode::FixedZone,
            zone: "Asia/Shanghai".into(),
        }),
        group_by: vec![],
        order: vec![("core.when".into(), "desc".into()), ("asset_id".into(), "asc".into())],
    };
    let q_list_page_initial = bench_ms(iters, || {
        query_assets(&db, SPACE_ID, &ast_initial, "r1", None, 100)
            .unwrap()
            .items
            .len()
    });
    let first_cursor = query_assets(&db, SPACE_ID, &ast_initial, "r1", None, 100)
        .unwrap()
        .next_cursor;
    let q_list_page_cursor_p2 = bench_ms(iters, || {
        query_assets(&db, SPACE_ID, &ast_initial, "r1", first_cursor.as_deref(), 100)
            .unwrap()
            .items
            .len()
    });

    let ast_aid_order = QueryAst {
        order: vec![("asset_id".into(), "asc".into())],
        ..ast_initial.clone()
    };
    let q_list_page_asset_id_order = bench_ms(iters, || {
        query_assets(&db, SPACE_ID, &ast_aid_order, "r1", None, 100)
            .unwrap()
            .items
            .len()
    });

    let ast_filtered = QueryAst {
        schema: 1,
        scope: QueryScope::Managed,
        filter: QueryNode::All(vec![
            QueryNode::Predicate(QueryPredicate {
                field: "core.kind".into(),
                op: QueryPredicateOp::In,
                value: serde_json::json!(["image", "video"]),
            }),
            QueryNode::Predicate(QueryPredicate {
                field: "photo.place".into(),
                op: QueryPredicateOp::Has,
                value: Value::String("place_0".into()),
            }),
            QueryNode::Predicate(QueryPredicate {
                field: "core.when".into(),
                op: QueryPredicateOp::CalendarYear,
                value: serde_json::json!(2026),
            }),
        ]),
        calendar: Some(CalendarSpec {
            mode: CalendarMode::FixedZone,
            zone: "Asia/Shanghai".into(),
        }),
        group_by: vec![],
        order: vec![("core.when".into(), "desc".into()), ("asset_id".into(), "asc".into())],
    };
    let q_filtered_managed = bench_ms(iters, || {
        query_assets(&db, SPACE_ID, &ast_filtered, "r1", None, 100)
            .unwrap()
            .items
            .len()
    });

    let ast_or_local = QueryAst {
        schema: 1,
        scope: QueryScope::Local,
        filter: QueryNode::Any(vec![
            QueryNode::Predicate(QueryPredicate {
                field: "core.kind".into(),
                op: QueryPredicateOp::Eq,
                value: Value::String("invoice_receipt".into()),
            }),
            QueryNode::Predicate(QueryPredicate {
                field: "label.id".into(),
                op: QueryPredicateOp::Has,
                value: Value::String("lbl_0".into()),
            }),
        ]),
        calendar: None,
        group_by: vec![],
        order: vec![("asset_id".into(), "asc".into())],
    };
    let q_or_with_outer_scope_local = bench_ms(iters, || {
        query_assets(&db, SPACE_ID, &ast_or_local, "r1", None, 100)
            .unwrap()
            .items
            .len()
    });

    let ast_not = QueryAst {
        schema: 1,
        scope: QueryScope::All,
        filter: QueryNode::All(vec![
            QueryNode::Predicate(QueryPredicate {
                field: "core.kind".into(),
                op: QueryPredicateOp::Eq,
                value: Value::String("invoice_receipt".into()),
            }),
            QueryNode::Not(Box::new(QueryNode::Predicate(QueryPredicate {
                field: "workflow.reimbursed".into(),
                op: QueryPredicateOp::Eq,
                value: Value::Bool(true),
            }))),
        ]),
        calendar: None,
        group_by: vec![],
        order: vec![("asset_id".into(), "asc".into())],
    };
    let q_three_valued_not = bench_ms(iters, || {
        query_assets(&db, SPACE_ID, &ast_not, "r1", None, 100)
            .unwrap()
            .items
            .len()
    });

    let q_fts_mixed = bench_ms(iters, || {
        search_fts(&db, SPACE_ID, "慢慢整理 invoice", 100)
            .unwrap()
            .len()
    });

    let q_origin_lookup_6link = bench_ms(iters.max(20), || {
        asset_locations(&db, &hotspot_aid)
            .unwrap()
            .known_entry_count
    });

    let ast_all_kind = QueryAst {
        schema: 1,
        scope: QueryScope::All,
        filter: QueryNode::Predicate(QueryPredicate {
            field: "core.kind".into(),
            op: QueryPredicateOp::Exists,
            value: Value::Null,
        }),
        calendar: None,
        group_by: vec![],
        order: vec![],
    };
    let q_facet_kind = bench_ms(iters, || {
        compute_facets(&db, SPACE_ID, &ast_all_kind, "core.kind", "r1", 50)
            .unwrap()
            .items
            .len()
    });

    let ast_img = QueryAst {
        schema: 1,
        scope: QueryScope::All,
        filter: QueryNode::Predicate(QueryPredicate {
            field: "core.kind".into(),
            op: QueryPredicateOp::In,
            value: serde_json::json!(["image", "video"]),
        }),
        calendar: Some(CalendarSpec {
            mode: CalendarMode::FixedZone,
            zone: "Asia/Shanghai".into(),
        }),
        group_by: vec![],
        order: vec![],
    };
    let q_facet_year = bench_ms(iters, || {
        compute_facets(&db, SPACE_ID, &ast_img, "core.year", "r1", 50)
            .unwrap()
            .items
            .len()
    });
    let q_facet_place = bench_ms(iters, || {
        compute_facets(&db, SPACE_ID, &ast_img, "photo.place", "r1", 50)
            .unwrap()
            .items
            .len()
    });

    let ast_inv = QueryAst {
        schema: 1,
        scope: QueryScope::All,
        filter: QueryNode::Predicate(QueryPredicate {
            field: "core.kind".into(),
            op: QueryPredicateOp::Eq,
            value: Value::String("invoice_receipt".into()),
        }),
        calendar: None,
        group_by: vec![],
        order: vec![],
    };
    let q_facet_reimbursed = bench_ms(iters, || {
        compute_facets(&db, SPACE_ID, &ast_inv, "workflow.reimbursed", "r1", 50)
            .unwrap()
            .items
            .len()
    });

    let q_graph_2hop = bench_ms(iters.max(20), || {
        traverse_graph(&db, "event", &event_id, 2, 100).unwrap().len()
    });

    let explain_plans = collect_explain_plans(&db);
    let peak_rss_mb = read_vm_hwm_mb();

    TierReport {
        tier,
        seed,
        sqlite_version,
        ingest_ms,
        ingest_assets_per_sec: (tier as f64) / (ingest_ms / 1000.0),
        entries_count,
        facts_count,
        edges_count,
        fts_docs_count,
        db_size_mb,
        peak_rss_mb,
        q_list_page_initial,
        q_list_page_cursor_p2,
        q_list_page_asset_id_order,
        q_filtered_managed,
        q_or_with_outer_scope_local,
        q_three_valued_not,
        q_fts_mixed,
        q_origin_lookup_6link,
        q_facet_kind,
        q_facet_year,
        q_facet_place,
        q_facet_reimbursed,
        q_graph_2hop,
        explain_plans,
    }
}

fn run_io_bench() -> IoBenchReport {
    let tmp = tempdir().unwrap();
    let src_dir = tmp.path().join("scan_src");
    fs::create_dir_all(&src_dir).unwrap();

    // 1,000 unique files + 200 hardlinks + 100 exact duplicate copies (colliding sizes).
    let mut created_entries = 0usize;
    for i in 0..900usize {
        let content = format!("unique-file-{:06}-{}", i, "x".repeat(i % 256));
        fs::write(src_dir.join(format!("u_{:04}.txt", i)), content.as_bytes()).unwrap();
        created_entries += 1;
    }
    for i in 0..100usize {
        let payload = format!("dup-cluster-{:04}-{}", i, "d".repeat(1024));
        let orig = src_dir.join(format!("d_orig_{:03}.bin", i));
        fs::write(&orig, payload.as_bytes()).unwrap();
        fs::write(src_dir.join(format!("d_copy_{:03}.bin", i)), payload.as_bytes()).unwrap();
        created_entries += 2;
    }
    // 200 hardlinks pointing to the first 100 unique files (2 extra each, preserving 6-link hotspot on u_0000).
    for i in 0..98usize {
        let orig = src_dir.join(format!("u_{:04}.txt", i));
        fs::hard_link(&orig, src_dir.join(format!("hl1_{:04}.txt", i))).unwrap();
        fs::hard_link(&orig, src_dir.join(format!("hl2_{:04}.txt", i))).unwrap();
        created_entries += 2;
    }
    let hot = src_dir.join("u_0000.txt");
    for k in 3..7usize {
        fs::hard_link(&hot, src_dir.join(format!("hl_hot_{}.txt", k))).unwrap();
        created_entries += 1;
    }

    let mut db = CatalogDb::open(&tmp.path().join("scan.db")).unwrap();
    db.ensure_space(SPACE_ID, None).unwrap();

    let t_s1 = Instant::now();
    let s1 = attach_and_scan_readonly(&mut db, SPACE_ID, "s-bench", &src_dir).unwrap();
    let scan_initial_ms = t_s1.elapsed().as_secs_f64() * 1000.0;
    assert_eq!(s1.files_seen, created_entries);

    let t_s2 = Instant::now();
    let _s2 = attach_and_scan_readonly(&mut db, SPACE_ID, "s-bench", &src_dir).unwrap();
    let scan_incremental_ms = t_s2.elapsed().as_secs_f64() * 1000.0;

    let t_d1 = Instant::now();
    let d1 = compute_exact_duplicates(&db, &["s-bench".into()], &[]).unwrap();
    let dedup_first_ms = t_d1.elapsed().as_secs_f64() * 1000.0;

    let t_d2 = Instant::now();
    let d2 = compute_exact_duplicates(&db, &["s-bench".into()], &[]).unwrap();
    let dedup_second_ms = t_d2.elapsed().as_secs_f64() * 1000.0;

    // Vault 16 MiB streaming encrypt/decrypt (median of 3 runs) + cross-block Range decrypt.
    let payload_len = 16 * 1024 * 1024usize;
    let payload: Vec<u8> = (0..payload_len).map(|i| (i.wrapping_mul(31) % 251) as u8).collect();
    let keys = VaultKeys::derive("vault-bench", "ep1", "bench-passphrase-v1", None).unwrap();
    let nonce0 = [0x42u8; 24];

    let mut ct = Vec::with_capacity(payload_len + 8192);
    let mut enc_rates = Vec::with_capacity(3);
    let mut psha = String::new();
    let mut clen = 0u64;
    let mb = (payload_len as f64) / (1024.0 * 1024.0);
    for _ in 0..3 {
        ct.clear();
        let t_enc = Instant::now();
        let (c, p, _csha) = keys
            .encrypt_object_stream(&mut Cursor::new(&payload), &mut ct, nonce0)
            .unwrap();
        enc_rates.push(mb / t_enc.elapsed().as_secs_f64());
        clen = c;
        psha = p;
    }
    enc_rates.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));

    let mut dec = Vec::with_capacity(payload_len);
    let mut dec_rates = Vec::with_capacity(3);
    for _ in 0..3 {
        dec.clear();
        let t_dec = Instant::now();
        let (dlen, dsha) = keys
            .decrypt_object_stream(&mut Cursor::new(&ct), &mut dec, Some(&nonce0))
            .unwrap();
        dec_rates.push(mb / t_dec.elapsed().as_secs_f64());
        assert_eq!(dlen as usize, payload_len);
        assert_eq!(dsha, psha);
    }
    dec_rates.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));

    let mut r_samples = Vec::with_capacity(50);
    let mut cur = Cursor::new(&ct);
    for k in 0..50usize {
        let off = ((k * 131_071) % (payload_len - 1024)) as u64;
        let t_r = Instant::now();
        let slice = keys.decrypt_range(&mut cur, clen, Some(&nonce0), off, 512).unwrap();
        assert_eq!(slice.len(), 512);
        r_samples.push(t_r.elapsed().as_secs_f64() * 1_000_000.0);
    }
    r_samples.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));

    IoBenchReport {
        scan_files: s1.files_seen,
        scan_unique_inodes: s1.unique_inodes,
        scan_initial_ms,
        scan_incremental_ms,
        dedup_first_full_reads: d1.total_full_reads,
        dedup_first_ms,
        dedup_second_full_reads: d2.total_full_reads,
        dedup_second_ms,
        vault_payload_mb: mb,
        vault_encrypt_mb_per_sec: percentile(&enc_rates, 0.50),
        vault_decrypt_mb_per_sec: percentile(&dec_rates, 0.50),
        vault_range_p50_us: percentile(&r_samples, 0.50),
        vault_range_p95_us: percentile(&r_samples, 0.95),
    }
}

fn git_short_sha() -> String {
    Command::new("git")
        .args(["rev-parse", "--short", "HEAD"])
        .output()
        .ok()
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .map(|s| s.trim().to_string())
        .unwrap_or_else(|| "unknown".into())
}

fn print_human(rep: &FullBenchReport) {
    println!(
        "PFS Benchmark | commit={} | profile={} | cache={}",
        rep.commit_sha, rep.build_profile, rep.cache_state
    );
    for t in &rep.tier_reports {
        println!(
            "\n=== Tier {} (seed={}, sqlite={}, entries={}, facts={}, edges={}, fts={}) ===",
            t.tier, t.seed, t.sqlite_version, t.entries_count, t.facts_count, t.edges_count, t.fts_docs_count
        );
        println!(
            "  ingest: {:.1} ms ({:.0} assets/s) | db_size: {:.2} MB | peak_rss: {:.2} MB",
            t.ingest_ms, t.ingest_assets_per_sec, t.db_size_mb, t.peak_rss_mb
        );
        for (label, s) in [
            ("q_list_page_initial (when desc)", &t.q_list_page_initial),
            ("q_list_page_cursor_p2", &t.q_list_page_cursor_p2),
            ("q_list_page_asset_id_order", &t.q_list_page_asset_id_order),
            ("q_filtered_managed (img/vid+place+2026)", &t.q_filtered_managed),
            ("q_or_with_outer_scope_local", &t.q_or_with_outer_scope_local),
            ("q_three_valued_not (invoice)", &t.q_three_valued_not),
            ("q_fts_mixed (CJK+ASCII)", &t.q_fts_mixed),
            ("q_origin_lookup_6link", &t.q_origin_lookup_6link),
            ("q_facet_kind", &t.q_facet_kind),
            ("q_facet_year (img/vid)", &t.q_facet_year),
            ("q_facet_place (img/vid)", &t.q_facet_place),
            ("q_facet_reimbursed (invoice)", &t.q_facet_reimbursed),
            ("q_graph_2hop", &t.q_graph_2hop),
        ] {
            println!(
                "  {:<40} p50={:7.2} ms  p95={:7.2} ms  (n={})",
                label, s.p50_ms, s.p95_ms, s.sample_count
            );
        }
        println!("  EXPLAIN QUERY PLAN:");
        for (name, plan) in &t.explain_plans {
            println!("    {:<30} {}", name, plan);
        }
    }
    if let Some(io) = &rep.io_bench {
        println!("\n=== Scan / Dedup / Vault Crypto ===");
        println!(
            "  scan ({} entries, {} inodes): initial={:.2} ms  incremental={:.2} ms",
            io.scan_files, io.scan_unique_inodes, io.scan_initial_ms, io.scan_incremental_ms
        );
        println!(
            "  dedup: first={:.2} ms ({} full reads)  second={:.2} ms ({} full reads)",
            io.dedup_first_ms, io.dedup_first_full_reads, io.dedup_second_ms, io.dedup_second_full_reads
        );
        println!(
            "  vault ({:.0} MiB): enc={:.1} MB/s  dec={:.1} MB/s  range_512B p50={:.1} us p95={:.1} us",
            io.vault_payload_mb, io.vault_encrypt_mb_per_sec, io.vault_decrypt_mb_per_sec,
            io.vault_range_p50_us, io.vault_range_p95_us
        );
    }
}

fn main() {
    let args: Vec<String> = env::args().collect();
    let mut tiers: Vec<usize> = vec![10_000, 50_000, 200_000];
    let mut as_json = false;
    let mut skip_io = false;
    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--tier" => {
                if let Some(v) = args.get(i + 1) {
                    tiers = v
                        .split(',')
                        .filter_map(|s| s.trim().parse::<usize>().ok())
                        .collect();
                    i += 1;
                }
            }
            "--json" => as_json = true,
            "--skip-io" => skip_io = true,
            _ => {}
        }
        i += 1;
    }

    let tier_reports: Vec<TierReport> = tiers.into_iter().map(|t| run_tier(t, DEFAULT_SEED)).collect();
    let io_bench = if skip_io { None } else { Some(run_io_bench()) };
    let rep = FullBenchReport {
        commit_sha: git_short_sha(),
        build_profile: if cfg!(debug_assertions) { "debug" } else { "release" }.into(),
        cache_state: "warm (1 warmup iter excluded)".into(),
        tier_reports,
        io_bench,
    };

    if as_json {
        println!("{}", serde_json::to_string_pretty(&rep).unwrap());
    } else {
        print_human(&rep);
    }
}
