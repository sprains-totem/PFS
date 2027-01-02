//! Facet & Smart Folder Query Engine + Bidirectional Entity Graph (TDD v2.5 §4.5, §5, §12.2).
//!
//! - Parameterized evaluation of typed `QueryAst` (never raw SQL).
//! - Outer immutable authorization/scope/lifecycle filter cannot be bypassed by `OR`.
//! - Three-valued logic: `NOT unknown` remains unknown; only `true` matches ordinary results.
//! - Order-independent facet intersection with deterministic length-prefixed `node_id`s.
//! - Opaque cursors bound to `(epoch, seq, local_scan_rev, rule_rev, filter_hash, time_bucket)`.

use base64::Engine;
use chrono::{Datelike, FixedOffset, TimeZone, Utc};
use pfs_catalog::{map_sql_err, CatalogDb};
use pfs_model::canonical::{derive_projection_id, sha256_hex};
use pfs_model::{
    builtin_predicates, chinese_bigrams, validate_query_ast, AssetSummary, Bucket, CalendarMode,
    CalendarSpec, ErrorCode, ExplainResult, LocationEntry, NodeCapability, NodeItem,
    OriginsAndProtection, Page, PfsError, PfsResult, QueryAnchor, QueryAst, QueryNode,
    QueryPredicate, QueryPredicateOp, QueryScope, MAX_PAGE_SIZE,
};
use rusqlite::{params, params_from_iter, OptionalExtension};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet, VecDeque};

mod sql_pushdown;

#[derive(Debug, Clone, Serialize, Deserialize)]
struct CursorToken {
    epoch: Option<String>,
    seq: i64,
    local_scan_rev: i64,
    rule_rev: String,
    policy_rev: i64,
    filter_hash: String,
    order_hash: String,
    time_bucket: String,
    offset: usize,
    #[serde(default)]
    last_id: Option<String>,
}

#[derive(Debug, Clone)]
struct AssetRecord {
    asset_id: String,
    space_id: String,
    kind: String,
    lifecycle: String,
    display_name: String,
    current_rev_id: Option<String>,
    created_seq: i64,
    changed_seq: i64,
    facts: BTreeMap<String, Vec<Value>>,
    collections: BTreeSet<String>,
    labels: BTreeSet<String>,
    fts_hits_by_term: BTreeMap<String, bool>,
}

/// Three-valued logic outcome per TDD v2.5 §5.1 (`NOT unknown` stays `Unknown`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TriBool {
    True,
    False,
    Unknown,
}

impl TriBool {
    fn not(self) -> Self {
        match self {
            Self::True => Self::False,
            Self::False => Self::True,
            Self::Unknown => Self::Unknown,
        }
    }
    fn and(self, other: Self) -> Self {
        match (self, other) {
            (Self::False, _) | (_, Self::False) => Self::False,
            (Self::True, Self::True) => Self::True,
            _ => Self::Unknown,
        }
    }
    fn or(self, other: Self) -> Self {
        match (self, other) {
            (Self::True, _) | (_, Self::True) => Self::True,
            (Self::False, Self::False) => Self::False,
            _ => Self::Unknown,
        }
    }
}

fn resolve_fixed_offset(calendar: Option<&CalendarSpec>) -> PfsResult<FixedOffset> {
    let Some(cal) = calendar else {
        return Ok(FixedOffset::east_opt(0).unwrap());
    };
    match cal.mode {
        CalendarMode::Utc => Ok(FixedOffset::east_opt(0).unwrap()),
        CalendarMode::LocalWall => {
            let now_local = chrono::Local::now();
            Ok(*now_local.offset())
        }
        CalendarMode::FixedZone => parse_zone_offset(&cal.zone),
    }
}

fn parse_zone_offset(zone: &str) -> PfsResult<FixedOffset> {
    let z = zone.trim();
    if z.eq_ignore_ascii_case("utc") || z == "Z" || z == "Etc/UTC" {
        return Ok(FixedOffset::east_opt(0).unwrap());
    }
    if z == "Asia/Shanghai" || z == "Asia/Hong_Kong" || z == "Asia/Taipei" || z == "Asia/Singapore" {
        return Ok(FixedOffset::east_opt(8 * 3600).unwrap());
    }
    if z == "Asia/Tokyo" || z == "Asia/Seoul" {
        return Ok(FixedOffset::east_opt(9 * 3600).unwrap());
    }
    if (z.starts_with('+') || z.starts_with('-')) && z.len() == 6 && &z[3..4] == ":" {
        let sign = if z.starts_with('-') { -1 } else { 1 };
        let hh: i32 = z[1..3].parse().map_err(|_| rule_unavailable_zone(z))?;
        let mm: i32 = z[4..6].parse().map_err(|_| rule_unavailable_zone(z))?;
        if hh <= 23 && mm <= 59 {
            if let Some(off) = FixedOffset::east_opt(sign * (hh * 3600 + mm * 60)) {
                return Ok(off);
            }
        }
    }
    Err(rule_unavailable_zone(z))
}

fn rule_unavailable_zone(zone: &str) -> PfsError {
    PfsError::new(
        ErrorCode::RuleUnavailable,
        format!("unsupported calendar timezone '{}'", zone),
        "Use UTC, an explicit ±HH:MM offset, or a supported fixed zone.",
    )
}

fn current_anchor_with_calendar(
    db: &CatalogDb,
    space_id: &str,
    rule_rev: &str,
    calendar: Option<&CalendarSpec>,
) -> PfsResult<QueryAnchor> {
    let pub_state: Option<(String, i64)> = db
        .conn()
        .query_row(
            "SELECT epoch, last_seq FROM publisher_state WHERE space_id=?1",
            params![space_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()
        .map_err(map_sql_err)?;
    let (epoch, seq) = match pub_state {
        Some((e, s)) => (Some(e), s),
        None => (None, db.current_counter("change_seq")?),
    };
    let local_scan_rev = db.current_counter("local_scan_rev")?;
    let policy_rev = db.current_counter("policy_rev")?;
    let offset = resolve_fixed_offset(calendar)?;
    let time_bucket = Utc::now().with_timezone(&offset).format("%Y-%m-%d").to_string();
    Ok(QueryAnchor {
        epoch,
        seq,
        local_scan_rev,
        rule_rev: rule_rev.to_string(),
        policy_rev,
        time_bucket,
    })
}

pub fn current_anchor(db: &CatalogDb, space_id: &str, rule_rev: &str) -> PfsResult<QueryAnchor> {
    current_anchor_with_calendar(db, space_id, rule_rev, None)
}

fn order_hash(order: &[(String, String)]) -> String {
    sha256_hex(serde_json::to_string(order).unwrap_or_default().as_bytes())
}

fn validate_ast_with_field_ops(db: &CatalogDb, ast: &QueryAst) -> PfsResult<()> {
    let mut known = BTreeSet::new();
    let mut allowed_ops: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    {
        let mut stmt = db
            .conn()
            .prepare_cached("SELECT field_key, allowed_ops_json FROM field_registry")
            .map_err(map_sql_err)?;
        let rows = stmt
            .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
            .map_err(map_sql_err)?;
        for row in rows {
            let (fk, ops_json) = row.map_err(map_sql_err)?;
            known.insert(fk.clone());
            if let Ok(ops) = serde_json::from_str::<Vec<String>>(&ops_json) {
                allowed_ops.insert(fk, ops.into_iter().collect());
            }
        }
    }
    validate_query_ast(ast, Some(&known))?;
    // Validate predicate ops against field_registry allowed_ops_json (skipping Text FTS search).
    validate_node_ops(&ast.filter, &allowed_ops)?;
    Ok(())
}

fn validate_node_ops(
    node: &QueryNode,
    allowed_ops: &BTreeMap<String, BTreeSet<String>>,
) -> PfsResult<()> {
    match node {
        QueryNode::All(cs) | QueryNode::Any(cs) => {
            for c in cs {
                validate_node_ops(c, allowed_ops)?;
            }
            Ok(())
        }
        QueryNode::Not(i) => validate_node_ops(i, allowed_ops),
        QueryNode::Predicate(p) => {
            if p.op == QueryPredicateOp::Text {
                return Ok(());
            }
            if let Some(ops) = allowed_ops.get(&p.field) {
                let op_name = serde_json::to_value(p.op)
                    .ok()
                    .and_then(|v| v.as_str().map(str::to_string))
                    .unwrap_or_default();
                if !ops.is_empty() && !ops.contains(&op_name) {
                    return Err(PfsError::new(
                        ErrorCode::RuleUnavailable,
                        format!("operator '{}' is not allowed for field '{}'", op_name, p.field),
                        "Update query predicate to use a supported operator from field_registry.",
                    ));
                }
            }
            Ok(())
        }
    }
}

/// Execute typed AST query with outer immutable scope, SQL candidate pushdown, pagination, and cursor invalidation.
pub fn query_assets(
    db: &CatalogDb,
    space_id: &str,
    ast: &QueryAst,
    rule_rev: &str,
    cursor: Option<&str>,
    page_size: usize,
) -> PfsResult<Page<AssetSummary>> {
    validate_ast_with_field_ops(db, ast)?;
    let tz = resolve_fixed_offset(ast.calendar.as_ref())?;
    let anchor = current_anchor_with_calendar(db, space_id, rule_rev, ast.calendar.as_ref())?;
    let fhash = ast.filter_hash();
    let ohash = order_hash(&ast.order);

    let offset = if let Some(tok) = cursor {
        let decoded = decode_cursor(tok)?;
        if decoded.epoch != anchor.epoch
            || decoded.seq != anchor.seq
            || decoded.local_scan_rev != anchor.local_scan_rev
            || decoded.rule_rev != anchor.rule_rev
            || decoded.policy_rev != anchor.policy_rev
            || decoded.filter_hash != fhash
            || decoded.order_hash != ohash
            || decoded.time_bucket != anchor.time_bucket
        {
            return Err(PfsError::new(
                ErrorCode::CursorExpired,
                "query cursor no longer matches current snapshot anchor",
                "Restart pagination from page 1.",
            ));
        }
        decoded.offset
    } else {
        0
    };

    let limit = page_size.clamp(1, MAX_PAGE_SIZE);
    if let Some((slice, has_more)) =
        sql_pushdown::try_query_assets_sql(db, space_id, ast, tz, offset, limit)?
    {
        let last_id = slice.last().map(|a| a.asset_id.clone());
        let next_cursor = if has_more {
            Some(encode_cursor(&CursorToken {
                epoch: anchor.epoch.clone(),
                seq: anchor.seq,
                local_scan_rev: anchor.local_scan_rev,
                rule_rev: anchor.rule_rev.clone(),
                policy_rev: anchor.policy_rev,
                filter_hash: fhash,
                order_hash: ohash,
                time_bucket: anchor.time_bucket.clone(),
                offset: offset + slice.len(),
                last_id,
            }))
        } else {
            None
        };
        return Ok(Page {
            items: slice,
            next_cursor,
            anchor: Some(anchor),
            partial: false,
            warnings: vec![],
        });
    }

    let fts_hits_by_term = collect_fts_hits_from_ast(db, space_id, &ast.filter)?;
    let mut needed_fields = BTreeSet::new();
    collect_needed_fields(&ast.filter, &mut needed_fields);
    for (f, _) in &ast.order {
        needed_fields.insert(f.clone());
    }
    let need_collections = needed_fields.contains("collection.id");
    let need_labels = needed_fields.contains("label.id");

    // Push selective top-level conjunction predicates (core.kind, collection.id, label.id, text) into SQL!
    let candidate_ids = pushdown_candidates(db, space_id, ast, &fts_hits_by_term)?;
    let mut records = load_assets_filtered(
        db,
        space_id,
        ast.scope,
        candidate_ids.as_ref(),
        &fts_hits_by_term,
        &needed_fields,
        need_collections,
        need_labels,
    )?;

    let now_utc = Utc::now();
    let mut matched = Vec::new();
    for rec in records.drain(..) {
        if eval_node(&ast.filter, &rec, tz, now_utc) == TriBool::True {
            matched.push(rec);
        }
    }

    sort_assets(&mut matched, &ast.order, tz);

    let end = (offset + limit).min(matched.len());
    let mut slice: Vec<AssetSummary> = if offset >= matched.len() {
        Vec::new()
    } else {
        matched[offset..end]
            .iter()
            .map(|r| AssetSummary {
                asset_id: r.asset_id.clone(),
                space_id: r.space_id.clone(),
                kind: r.kind.clone(),
                lifecycle: r.lifecycle.clone(),
                display_name: r.display_name.clone(),
                current_rev_id: r.current_rev_id.clone(),
                created_seq: r.created_seq,
                changed_seq: r.changed_seq,
                matched_fields: vec!["core.kind".into()],
            })
            .collect()
    };
    sql_pushdown::batch_populate_matched_fields(db, &mut slice)?;

    let last_id = slice.last().map(|a| a.asset_id.clone());
    let next_cursor = if end < matched.len() {
        Some(encode_cursor(&CursorToken {
            epoch: anchor.epoch.clone(),
            seq: anchor.seq,
            local_scan_rev: anchor.local_scan_rev,
            rule_rev: anchor.rule_rev.clone(),
            policy_rev: anchor.policy_rev,
            filter_hash: fhash,
            order_hash: ohash,
            time_bucket: anchor.time_bucket.clone(),
            offset: end,
            last_id,
        }))
    } else {
        None
    };

    Ok(Page {
        items: slice,
        next_cursor,
        anchor: Some(anchor),
        partial: false,
        warnings: vec![],
    })
}

/// Compute next-level facet buckets for a dimension over currently matching assets (§5.2).
/// Distinct assets counted per bucket; unknown values have their own explicit bucket (§3.2).
pub fn compute_facets(
    db: &CatalogDb,
    space_id: &str,
    ast: &QueryAst,
    dimension: &str,
    rule_rev: &str,
    page_size: usize,
) -> PfsResult<Page<Bucket>> {
    validate_ast_with_field_ops(db, ast)?;
    let tz = resolve_fixed_offset(ast.calendar.as_ref())?;
    let anchor = current_anchor_with_calendar(db, space_id, rule_rev, ast.calendar.as_ref())?;

    if let Some((buckets, truncated)) =
        sql_pushdown::try_compute_facets_sql(db, space_id, ast, dimension, tz, page_size)?
    {
        let limit = page_size.clamp(1, MAX_PAGE_SIZE);
        let next_cursor = if truncated {
            Some(encode_cursor(&CursorToken {
                epoch: anchor.epoch.clone(),
                seq: anchor.seq,
                local_scan_rev: anchor.local_scan_rev,
                rule_rev: anchor.rule_rev.clone(),
                policy_rev: anchor.policy_rev,
                filter_hash: ast.filter_hash(),
                order_hash: sha256_hex(dimension.as_bytes()),
                time_bucket: anchor.time_bucket.clone(),
                offset: limit,
                last_id: buckets.last().map(|b| b.bucket_id.clone()),
            }))
        } else {
            None
        };
        return Ok(Page {
            items: buckets,
            next_cursor,
            anchor: Some(anchor),
            partial: false,
            warnings: vec![],
        });
    }

    let fts_hits_by_term = collect_fts_hits_from_ast(db, space_id, &ast.filter)?;

    let mut needed_fields = BTreeSet::new();
    collect_needed_fields(&ast.filter, &mut needed_fields);
    needed_fields.insert(dimension.to_string());
    if dimension == "core.year" || dimension == "core.month" {
        needed_fields.insert("core.when".to_string());
    }
    let need_collections = needed_fields.contains("collection.id") || dimension == "collection.id";
    let need_labels = needed_fields.contains("label.id") || dimension == "label.id";

    let candidate_ids = pushdown_candidates(db, space_id, ast, &fts_hits_by_term)?;
    let records = load_assets_filtered(
        db,
        space_id,
        ast.scope,
        candidate_ids.as_ref(),
        &fts_hits_by_term,
        &needed_fields,
        need_collections,
        need_labels,
    )?;

    let now_utc = Utc::now();
    let mut counts: BTreeMap<(bool, String), usize> = BTreeMap::new();
    for rec in &records {
        if eval_node(&ast.filter, rec, tz, now_utc) != TriBool::True {
            continue;
        }
        let vals = facet_values(rec, dimension, tz);
        if vals.is_empty() {
            *counts.entry((true, "__unknown__".to_string())).or_insert(0) += 1;
        } else {
            let uniq: BTreeSet<String> = vals.into_iter().collect();
            for v in uniq {
                *counts.entry((false, v)).or_insert(0) += 1;
            }
        }
    }

    let mut buckets: Vec<Bucket> = counts
        .into_iter()
        .map(|((is_unk, val), count)| Bucket {
            dimension: dimension.to_string(),
            bucket_id: if is_unk { "__unknown__".into() } else { val.clone() },
            label: if is_unk { "未知".into() } else { val },
            count,
            is_unknown: is_unk,
        })
        .collect();
    buckets.sort_by(|a, b| {
        a.is_unknown
            .cmp(&b.is_unknown)
            .then_with(|| b.count.cmp(&a.count))
            .then_with(|| a.bucket_id.cmp(&b.bucket_id))
    });
    let limit = page_size.clamp(1, MAX_PAGE_SIZE);
    let truncated = buckets.len() > limit;
    buckets.truncate(limit);
    let next_cursor = if truncated {
        Some(encode_cursor(&CursorToken {
            epoch: anchor.epoch.clone(),
            seq: anchor.seq,
            local_scan_rev: anchor.local_scan_rev,
            rule_rev: anchor.rule_rev.clone(),
            policy_rev: anchor.policy_rev,
            filter_hash: ast.filter_hash(),
            order_hash: sha256_hex(dimension.as_bytes()),
            time_bucket: anchor.time_bucket.clone(),
            offset: limit,
            last_id: buckets.last().map(|b| b.bucket_id.clone()),
        }))
    } else {
        None
    };

    Ok(Page {
        items: buckets,
        next_cursor,
        anchor: Some(anchor),
        partial: false,
        warnings: vec![],
    })
}

/// Generate projection child nodes for a facet path while guaranteeing deterministic IDs (§5.3).
pub fn list_facet_children(
    db: &CatalogDb,
    space_id: &str,
    view_root_id: &str,
    parent_node_id: &str,
    ast: &QueryAst,
    next_dimension: Option<&str>,
    rule_rev: &str,
    page_size: usize,
) -> PfsResult<Page<NodeItem>> {
    if let Some(dim) = next_dimension {
        let facets = compute_facets(db, space_id, ast, dim, rule_rev, page_size)?;
        let items = facets
            .items
            .into_iter()
            .map(|b| {
                let nid = derive_projection_id(&[space_id, view_root_id, parent_node_id, dim, &b.bucket_id]);
                NodeItem {
                    node_id: nid,
                    projection_id: None,
                    asset_id: None,
                    label: b.label,
                    node_kind: "facet_bucket".into(),
                    count: Some(b.count),
                    capability: NodeCapability::read_only_view(),
                }
            })
            .collect();
        return Ok(Page {
            items,
            next_cursor: facets.next_cursor,
            anchor: facets.anchor,
            partial: facets.partial,
            warnings: facets.warnings,
        });
    }

    let res = query_assets(db, space_id, ast, rule_rev, None, page_size)?;
    let items = res
        .items
        .into_iter()
        .map(|a| {
            let pid = derive_projection_id(&[space_id, view_root_id, parent_node_id, "result", &a.asset_id]);
            NodeItem {
                node_id: pid.clone(),
                projection_id: Some(pid),
                asset_id: Some(a.asset_id),
                label: a.display_name,
                node_kind: "asset_result".into(),
                count: None,
                capability: NodeCapability::read_only_view(),
            }
        })
        .collect();
    Ok(Page {
        items,
        next_cursor: res.next_cursor,
        anchor: res.anchor,
        partial: res.partial,
        warnings: res.warnings,
    })
}

/// Explain why a single asset matched (or did not match) a rule (§1.2, §6.3).
pub fn explain_asset(
    db: &CatalogDb,
    space_id: &str,
    view_id: Option<&str>,
    ast: &QueryAst,
    asset_id: &str,
) -> PfsResult<ExplainResult> {
    validate_ast_with_field_ops(db, ast)?;
    let tz = resolve_fixed_offset(ast.calendar.as_ref())?;
    let fts_hits_by_term = collect_fts_hits_from_ast(db, space_id, &ast.filter)?;
    let mut needed_fields = BTreeSet::new();
    collect_needed_fields(&ast.filter, &mut needed_fields);
    let mut single = BTreeSet::new();
    single.insert(asset_id.to_string());

    let records = load_assets_filtered(
        db,
        space_id,
        ast.scope,
        Some(&single),
        &fts_hits_by_term,
        &needed_fields,
        needed_fields.contains("collection.id"),
        needed_fields.contains("label.id"),
    )?;
    let Some(rec) = records.into_iter().next() else {
        return Ok(ExplainResult {
            view_id: view_id.map(str::to_string),
            asset_id: asset_id.into(),
            matched: false,
            matched_facts: vec![],
            unknown_fields: vec![],
            evidence_chain: vec!["asset not visible in requested scope".into()],
        });
    };

    let tri = eval_node(&ast.filter, &rec, tz, Utc::now());
    let mut matched_facts = Vec::new();
    let mut unknown_fields = Vec::new();
    for k in &needed_fields {
        if let Some(vs) = rec.facts.get(k) {
            if !vs.is_empty() {
                matched_facts.push(serde_json::json!({"field": k, "values": vs}));
            }
        }
    }
    collect_unknown_fields(&ast.filter, &rec, &mut unknown_fields);
    Ok(ExplainResult {
        view_id: view_id.map(str::to_string),
        asset_id: asset_id.into(),
        matched: tri == TriBool::True,
        matched_facts,
        unknown_fields,
        evidence_chain: vec![format!("tri_bool={:?}", tri)],
    })
}

/// Reverse-lookup all known entry locations and protection/backup state for an asset (§4.5, §6.3).
pub fn asset_locations(db: &CatalogDb, asset_id: &str) -> PfsResult<OriginsAndProtection> {
    let lifecycle: String = db
        .conn()
        .query_row(
            "SELECT lifecycle FROM assets WHERE asset_id=?1",
            params![asset_id],
            |r| r.get(0),
        )
        .map_err(map_sql_err)?;

    let mut entries = Vec::new();
    let mut stmt = db
        .conn()
        .prepare_cached(
            "SELECT e.entry_id, e.parent_entry_id, e.name, e.origin, b.volume_scope, b.file_id, COALESCE(b.availability, 'managed')
             FROM entries e LEFT JOIN local_bindings b ON b.entry_id = e.entry_id
             WHERE e.asset_id=?1 AND e.lifecycle='active' ORDER BY e.entry_id",
        )
        .map_err(map_sql_err)?;
    let rows = stmt
        .query_map(params![asset_id], |r| {
            Ok(LocationEntry {
                entry_id: r.get(0)?,
                parent_entry_id: r.get(1)?,
                name: r.get(2)?,
                origin: r.get(3)?,
                volume_scope: r.get(4)?,
                file_id: r.get(5)?,
                availability: r.get(6)?,
            })
        })
        .map_err(map_sql_err)?;
    let mut is_managed = false;
    for r in rows {
        let e = r.map_err(map_sql_err)?;
        if e.origin == "managed" {
            is_managed = true;
        }
        entries.push(e);
    }

    // Check replica verification levels strictly on current revision & available healthy generations.
    let mut verified_levels = Vec::new();
    let mut stmt2 = db
        .conn()
        .prepare_cached(
            "SELECT DISTINCT o.verification_level
             FROM assets a
             JOIN asset_revisions r ON r.asset_id = a.asset_id
                                   AND (a.current_rev_id IS NULL OR r.rev_id = a.current_rev_id)
             JOIN blob_generations g ON g.blob_id = r.blob_id AND g.state = 'available'
             JOIN object_replicas o ON o.generation_id = g.generation_id AND o.status = 'healthy'
             WHERE a.asset_id=?1",
        )
        .map_err(map_sql_err)?;
    let rows2 = stmt2
        .query_map(params![asset_id], |r| r.get::<_, String>(0))
        .map_err(map_sql_err)?;
    for r in rows2 {
        verified_levels.push(r.map_err(map_sql_err)?);
    }

    // §7.3 safety: backup coverage requires current revision, available generation, healthy verified replica,
    // independent failure domain, verified backup timestamp, AND completed backup manifest covering exact (blob_id, generation_id).
    let mut backup_covered = false;
    {
        let mut bstmt = db
            .conn()
            .prepare_cached(
                "SELECT r.blob_id, g.generation_id, bm.manifest_json
                 FROM assets a
                 JOIN asset_revisions r ON r.asset_id = a.asset_id AND r.rev_id = a.current_rev_id
                 JOIN blob_generations g ON g.blob_id = r.blob_id AND g.state = 'available'
                 JOIN object_replicas o ON o.generation_id = g.generation_id AND o.status = 'healthy'
                 JOIN backups b ON b.instance_id = o.instance_id
                 JOIN backup_manifests bm ON bm.backup_id = b.backup_id
                                         AND bm.space_id = a.space_id
                                         AND bm.completed = 1
                 WHERE a.asset_id=?1
                   AND b.independent_failure_domain=1
                   AND b.verified_at_ms IS NOT NULL
                   AND o.verification_level IN ('destination_cipher_readback','decrypt_plaintext')",
            )
            .map_err(map_sql_err)?;
        let brows = bstmt
            .query_map(params![asset_id], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                ))
            })
            .map_err(map_sql_err)?;
        for br in brows {
            let (blob_id, gen_id, m_json) = br.map_err(map_sql_err)?;
            if let Ok(val) = serde_json::from_str::<Value>(&m_json) {
                let has_blob = val
                    .get("blobs")
                    .and_then(Value::as_array)
                    .is_some_and(|arr| arr.iter().any(|v| v.as_str() == Some(blob_id.as_str())));
                let has_gen = val
                    .get("generations")
                    .and_then(Value::as_array)
                    .is_some_and(|arr| arr.iter().any(|v| v.as_str() == Some(gen_id.as_str())));
                if has_blob && has_gen {
                    backup_covered = true;
                    break;
                }
            }
        }
    }

    let known_entry_count = entries.len();
    Ok(OriginsAndProtection {
        asset_id: asset_id.into(),
        lifecycle,
        is_managed,
        entries,
        known_entry_count,
        completeness: "authorized_scope_only".into(),
        backup_covered,
        verified_levels,
        protection_roles: if backup_covered {
            vec!["independent_backup".into()]
        } else {
            vec![]
        },
    })
}

fn build_fts_match_expr(raw_query: &str) -> String {
    let trimmed = raw_query.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let mut parts = Vec::new();
    // Extract safe quoted CJK bigram tokens so multi-term CJK matches work across punctuation/boundaries.
    let q_bigrams = chinese_bigrams(trimmed);
    for bg in q_bigrams.split_whitespace() {
        if !bg.is_empty() {
            parts.push(quote_fts(bg));
        }
    }
    // Extract alphanumeric/ASCII tokens safely quoted (prevents FTS5 syntax injection).
    let mut ascii_buf = String::new();
    for ch in trimmed.chars() {
        if ch.is_ascii_alphanumeric() || ch == '_' || ch == '-' || ch == '.' {
            ascii_buf.push(ch);
        } else if !ascii_buf.is_empty() {
            parts.push(quote_fts(&ascii_buf));
            ascii_buf.clear();
        }
    }
    if !ascii_buf.is_empty() {
        parts.push(quote_fts(&ascii_buf));
    }
    parts.join(" AND ")
}

/// Full-text search using SQLite FTS5 with CJK bigram expansion (§12.2).
pub fn search_fts(db: &CatalogDb, space_id: &str, raw_query: &str, limit: usize) -> PfsResult<Vec<String>> {
    let expr = build_fts_match_expr(raw_query);
    if expr.is_empty() {
        return Ok(Vec::new());
    }
    let mut stmt = db
        .conn()
        .prepare_cached(
            "SELECT f.asset_id FROM search_fts f
             JOIN search_docs d ON d.asset_id = f.asset_id
             WHERE d.space_id=?1 AND search_fts MATCH ?2
             LIMIT ?3",
        )
        .map_err(map_sql_err)?;
    let rows = stmt
        .query_map(params![space_id, expr, limit.clamp(1, MAX_PAGE_SIZE) as i64], |r| r.get(0))
        .map_err(map_sql_err)?;
    let mut out = Vec::new();
    for r in rows {
        out.push(r.map_err(map_sql_err)?);
    }
    Ok(out)
}

fn search_fts_all(db: &CatalogDb, space_id: &str, raw_query: &str) -> PfsResult<BTreeSet<String>> {
    let expr = build_fts_match_expr(raw_query);
    if expr.is_empty() {
        return Ok(BTreeSet::new());
    }
    let mut stmt = db
        .conn()
        .prepare_cached(
            "SELECT f.asset_id FROM search_fts f
             JOIN search_docs d ON d.asset_id = f.asset_id
             WHERE d.space_id=?1 AND search_fts MATCH ?2",
        )
        .map_err(map_sql_err)?;
    let rows = stmt
        .query_map(params![space_id, expr], |r| r.get::<_, String>(0))
        .map_err(map_sql_err)?;
    let mut out = BTreeSet::new();
    for r in rows {
        out.insert(r.map_err(map_sql_err)?);
    }
    Ok(out)
}

fn quote_fts(s: &str) -> String {
    format!("\"{}\"", s.replace('"', "\"\""))
}

/// Bidirectional bounded graph lookup over `entity_edges` with cycle detection (§4.5).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GraphHop {
    pub node_type: String,
    pub node_id: String,
    pub via_predicate: String,
    pub direction: String, // "forward" | "reverse"
    pub label: String,
    pub hop: usize,
}

pub fn traverse_graph(
    db: &CatalogDb,
    start_type: &str,
    start_id: &str,
    max_hops: usize,
    max_candidates: usize,
) -> PfsResult<Vec<GraphHop>> {
    let max_hops = max_hops.min(6);
    let max_candidates = max_candidates.min(500);
    if max_hops == 0 || max_candidates == 0 {
        return Ok(Vec::new());
    }
    let preds: BTreeMap<String, _> = builtin_predicates()
        .into_iter()
        .map(|p| (p.key.clone(), p))
        .collect();
    let mut visited: BTreeSet<(String, String)> = BTreeSet::new();
    visited.insert((start_type.to_string(), start_id.to_string()));
    let mut queue = VecDeque::new();
    queue.push_back((start_type.to_string(), start_id.to_string(), 0usize));
    let mut out = Vec::new();

    let mut fwd = db
        .conn()
        .prepare_cached(
            "SELECT predicate, dst_type, dst_id FROM entity_edges
             WHERE src_type=?1 AND src_id=?2 AND status IN ('confirmed','manual')",
        )
        .map_err(map_sql_err)?;
    let mut rev = db
        .conn()
        .prepare_cached(
            "SELECT predicate, src_type, src_id FROM entity_edges
             WHERE dst_type=?1 AND dst_id=?2 AND status IN ('confirmed','manual')",
        )
        .map_err(map_sql_err)?;

    while let Some((nt, nid, depth)) = queue.pop_front() {
        if depth >= max_hops || out.len() >= max_candidates {
            continue;
        }
        let frows = fwd
            .query_map(params![nt, nid], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?))
            })
            .map_err(map_sql_err)?;
        for r in frows {
            let (pred, dt, di) = r.map_err(map_sql_err)?;
            if visited.insert((dt.clone(), di.clone())) {
                let label = preds.get(&pred).map(|p| p.forward_label.clone()).unwrap_or_else(|| pred.clone());
                out.push(GraphHop {
                    node_type: dt.clone(),
                    node_id: di.clone(),
                    via_predicate: pred,
                    direction: "forward".into(),
                    label,
                    hop: depth + 1,
                });
                queue.push_back((dt, di, depth + 1));
                if out.len() >= max_candidates {
                    return Ok(out);
                }
            }
        }
        let rrows = rev
            .query_map(params![nt, nid], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?))
            })
            .map_err(map_sql_err)?;
        for r in rrows {
            let (pred, st, si) = r.map_err(map_sql_err)?;
            if visited.insert((st.clone(), si.clone())) {
                let label = preds.get(&pred).map(|p| p.reverse_label.clone()).unwrap_or_else(|| pred.clone());
                out.push(GraphHop {
                    node_type: st.clone(),
                    node_id: si.clone(),
                    via_predicate: pred,
                    direction: "reverse".into(),
                    label,
                    hop: depth + 1,
                });
                queue.push_back((st, si, depth + 1));
                if out.len() >= max_candidates {
                    return Ok(out);
                }
            }
        }
    }
    Ok(out)
}

fn collect_fts_hits_from_ast(
    db: &CatalogDb,
    space_id: &str,
    node: &QueryNode,
) -> PfsResult<BTreeMap<String, BTreeSet<String>>> {
    let mut text_terms = BTreeSet::new();
    gather_text_terms(node, &mut text_terms);
    let mut map = BTreeMap::new();
    for term in text_terms {
        let hits = search_fts_all(db, space_id, &term)?;
        map.insert(term, hits);
    }
    Ok(map)
}

fn gather_text_terms(node: &QueryNode, out: &mut BTreeSet<String>) {
    match node {
        QueryNode::All(cs) | QueryNode::Any(cs) => cs.iter().for_each(|c| gather_text_terms(c, out)),
        QueryNode::Not(i) => gather_text_terms(i, out),
        QueryNode::Predicate(p) if p.op == QueryPredicateOp::Text => {
            if let Some(s) = p.value.as_str() {
                out.insert(s.to_string());
            }
        }
        _ => {}
    }
}

fn collect_needed_fields(node: &QueryNode, out: &mut BTreeSet<String>) {
    match node {
        QueryNode::All(cs) | QueryNode::Any(cs) => cs.iter().for_each(|c| collect_needed_fields(c, out)),
        QueryNode::Not(i) => collect_needed_fields(i, out),
        QueryNode::Predicate(p) => {
            if p.op != QueryPredicateOp::Text {
                out.insert(p.field.clone());
            }
        }
    }
}

/// Push top-level conjunctive predicates into SQL to minimize RAM usage on large catalogs (§14.4).
fn pushdown_candidates(
    db: &CatalogDb,
    space_id: &str,
    ast: &QueryAst,
    fts_hits: &BTreeMap<String, BTreeSet<String>>,
) -> PfsResult<Option<BTreeSet<String>>> {
    let mut top_terms: Vec<&QueryPredicate> = Vec::new();
    match &ast.filter {
        QueryNode::Predicate(p) => top_terms.push(p),
        QueryNode::All(children) => {
            for c in children {
                if let QueryNode::Predicate(p) = c {
                    top_terms.push(p);
                }
            }
        }
        _ => {}
    }

    let mut set: Option<BTreeSet<String>> = None;
    let intersect = |cur: &mut Option<BTreeSet<String>>, next: BTreeSet<String>| match cur {
        Some(existing) => existing.retain(|id| next.contains(id)),
        None => *cur = Some(next),
    };

    for p in top_terms {
        match (p.field.as_str(), p.op) {
            (_, QueryPredicateOp::Text) => {
                if let Some(term) = p.value.as_str() {
                    if let Some(hits) = fts_hits.get(term) {
                        intersect(&mut set, hits.clone());
                    }
                }
            }
            ("collection.id", QueryPredicateOp::Has) => {
                if let Some(cid) = p.value.as_str() {
                    let mut stmt = db
                        .conn()
                        .prepare_cached(
                            "SELECT m.asset_id FROM collection_members m
                             JOIN collections c ON c.collection_id = m.collection_id
                             WHERE c.space_id=?1 AND m.collection_id=?2 AND m.present=1",
                        )
                        .map_err(map_sql_err)?;
                    let ids: BTreeSet<String> = stmt
                        .query_map(params![space_id, cid], |r| r.get::<_, String>(0))
                        .map_err(map_sql_err)?
                        .collect::<Result<_, _>>()
                        .map_err(map_sql_err)?;
                    intersect(&mut set, ids);
                }
            }
            ("label.id", QueryPredicateOp::Has) => {
                if let Some(lid) = p.value.as_str() {
                    let mut stmt = db
                        .conn()
                        .prepare_cached(
                            "SELECT al.asset_id FROM asset_labels al
                             JOIN labels l ON l.label_id = al.label_id
                             WHERE l.space_id=?1 AND al.label_id=?2 AND al.present=1",
                        )
                        .map_err(map_sql_err)?;
                    let ids: BTreeSet<String> = stmt
                        .query_map(params![space_id, lid], |r| r.get::<_, String>(0))
                        .map_err(map_sql_err)?
                        .collect::<Result<_, _>>()
                        .map_err(map_sql_err)?;
                    intersect(&mut set, ids);
                }
            }
            ("core.kind", QueryPredicateOp::Eq) => {
                if let Some(k) = p.value.as_str() {
                    let mut stmt = db
                        .conn()
                        .prepare_cached(
                            "SELECT asset_id FROM assets WHERE space_id=?1 AND lifecycle='active' AND kind=?2",
                        )
                        .map_err(map_sql_err)?;
                    let ids: BTreeSet<String> = stmt
                        .query_map(params![space_id, k], |r| r.get::<_, String>(0))
                        .map_err(map_sql_err)?
                        .collect::<Result<_, _>>()
                        .map_err(map_sql_err)?;
                    intersect(&mut set, ids);
                }
            }
            ("core.kind", QueryPredicateOp::In) => {
                if let Some(arr) = p.value.as_array() {
                    let kinds: Vec<String> = arr.iter().filter_map(|v| v.as_str().map(str::to_string)).collect();
                    if !kinds.is_empty() {
                        let ph = std::iter::repeat("?").take(kinds.len()).collect::<Vec<_>>().join(",");
                        let sql = format!(
                            "SELECT asset_id FROM assets WHERE space_id=? AND lifecycle='active' AND kind IN ({})",
                            ph
                        );
                        let mut pvec: Vec<String> = Vec::with_capacity(kinds.len() + 1);
                        pvec.push(space_id.to_string());
                        pvec.extend(kinds);
                        let mut stmt = db.conn().prepare(&sql).map_err(map_sql_err)?;
                        let ids: BTreeSet<String> = stmt
                            .query_map(params_from_iter(pvec.iter()), |r| r.get::<_, String>(0))
                            .map_err(map_sql_err)?
                            .collect::<Result<_, _>>()
                            .map_err(map_sql_err)?;
                        intersect(&mut set, ids);
                    }
                }
            }
            ("asset_id", QueryPredicateOp::Eq) => {
                if let Some(id) = p.value.as_str() {
                    let mut s = BTreeSet::new();
                    s.insert(id.to_string());
                    intersect(&mut set, s);
                }
            }
            _ => {}
        }
        if let Some(s) = &set {
            if s.is_empty() {
                break;
            }
        }
    }
    Ok(set)
}

#[allow(clippy::too_many_arguments)]
fn load_assets_filtered(
    db: &CatalogDb,
    space_id: &str,
    scope: QueryScope,
    candidate_ids: Option<&BTreeSet<String>>,
    fts_hits_by_term: &BTreeMap<String, BTreeSet<String>>,
    needed_fields: &BTreeSet<String>,
    need_collections: bool,
    need_labels: bool,
) -> PfsResult<Vec<AssetRecord>> {
    if let Some(cids) = candidate_ids {
        if cids.is_empty() {
            return Ok(Vec::new());
        }
    }

    let scope_clause = match scope {
        QueryScope::Managed => {
            "AND EXISTS (SELECT 1 FROM entries e WHERE e.asset_id = a.asset_id AND e.origin='managed' AND e.lifecycle='active')"
        }
        QueryScope::Local => {
            "AND (EXISTS (SELECT 1 FROM entries e WHERE e.asset_id = a.asset_id AND e.origin IN ('observed','manual','auto') AND e.lifecycle='active')
                  OR NOT EXISTS (SELECT 1 FROM entries e WHERE e.asset_id = a.asset_id AND e.origin='managed' AND e.lifecycle='active'))"
        }
        QueryScope::All => "",
    };

    let mut by_id: BTreeMap<String, AssetRecord> = BTreeMap::new();
    let insert_row = |by_id: &mut BTreeMap<String, AssetRecord>, r: &rusqlite::Row<'_>| -> rusqlite::Result<()> {
        let asset_id: String = r.get(0)?;
        let kind: String = r.get(2)?;
        let mut facts = BTreeMap::new();
        facts.insert("core.kind".into(), vec![Value::String(kind.clone())]);
        let mut hits = BTreeMap::new();
        for (term, set) in fts_hits_by_term {
            hits.insert(term.clone(), set.contains(&asset_id));
        }
        by_id.insert(
            asset_id.clone(),
            AssetRecord {
                asset_id,
                space_id: r.get(1)?,
                kind,
                lifecycle: r.get(3)?,
                display_name: r.get(4)?,
                current_rev_id: r.get(5)?,
                created_seq: r.get(6)?,
                changed_seq: r.get(7)?,
                facts,
                collections: BTreeSet::new(),
                labels: BTreeSet::new(),
                fts_hits_by_term: hits,
            },
        );
        Ok(())
    };

    if let Some(cids) = candidate_ids {
        let cvec: Vec<&String> = cids.iter().collect();
        for chunk in cvec.chunks(400) {
            let ph = std::iter::repeat("?").take(chunk.len()).collect::<Vec<_>>().join(",");
            let sql = format!(
                "SELECT a.asset_id, a.space_id, a.kind, a.lifecycle, a.display_name, a.current_rev_id, a.created_seq, a.changed_seq
                 FROM assets a WHERE a.space_id=? AND a.lifecycle='active' {} AND a.asset_id IN ({})",
                scope_clause, ph
            );
            let mut params_vec: Vec<&str> = Vec::with_capacity(chunk.len() + 1);
            params_vec.push(space_id);
            for id in chunk {
                params_vec.push(id.as_str());
            }
            let mut stmt = db.conn().prepare(&sql).map_err(map_sql_err)?;
            let mut rows = stmt.query(params_from_iter(params_vec.iter())).map_err(map_sql_err)?;
            while let Some(r) = rows.next().map_err(map_sql_err)? {
                insert_row(&mut by_id, r).map_err(map_sql_err)?;
            }
        }
    } else {
        let sql = format!(
            "SELECT a.asset_id, a.space_id, a.kind, a.lifecycle, a.display_name, a.current_rev_id, a.created_seq, a.changed_seq
             FROM assets a WHERE a.space_id=?1 AND a.lifecycle='active' {}",
            scope_clause
        );
        let mut stmt = db.conn().prepare_cached(&sql).map_err(map_sql_err)?;
        let mut rows = stmt.query(params![space_id]).map_err(map_sql_err)?;
        while let Some(r) = rows.next().map_err(map_sql_err)? {
            insert_row(&mut by_id, r).map_err(map_sql_err)?;
        }
    }

    if by_id.is_empty() {
        return Ok(Vec::new());
    }

    // Only load referenced fact fields (excluding synthetic keys) respecting revision_id & override precedence (§4.4, §12.1).
    let fact_fields: Vec<String> = needed_fields
        .iter()
        .filter(|f| !matches!(f.as_str(), "collection.id" | "label.id" | "asset_id" | "changed_seq" | "created_seq" | "display_name"))
        .cloned()
        .collect();

    if !fact_fields.is_empty() {
        let mut override_rank: BTreeMap<(String, String), u8> = BTreeMap::new();
        let mut cleared: BTreeSet<(String, String)> = BTreeSet::new();
        let mut f_single: BTreeMap<String, bool> = BTreeMap::new();
        {
            let mut cstmt = db
                .conn()
                .prepare_cached("SELECT field_key, cardinality FROM field_registry")
                .map_err(map_sql_err)?;
            let crows = cstmt
                .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
                .map_err(map_sql_err)?;
            for cr in crows {
                let (fk, card) = cr.map_err(map_sql_err)?;
                f_single.insert(fk, card == "single");
            }
        }

        let state_rank = |ov: &str| -> u8 {
            match ov {
                "manual" | "override" | "locked" => 3,
                "confirmed" => 2,
                _ => 1,
            }
        };

        let apply_fact = |by_id: &mut BTreeMap<String, AssetRecord>,
                          override_rank: &mut BTreeMap<(String, String), u8>,
                          cleared: &mut BTreeSet<(String, String)>,
                          r: &rusqlite::Row<'_>|
         -> rusqlite::Result<()> {
            let aid: String = r.get(0)?;
            let fk: String = r.get(1)?;
            let vj: String = r.get(2)?;
            let ov: String = r.get(3)?;
            if !by_id.contains_key(&aid) {
                return Ok(());
            }
            if ov == "rejected" {
                return Ok(());
            }
            if ov == "manual_clear" {
                cleared.insert((aid.clone(), fk.clone()));
                if let Some(rec) = by_id.get_mut(&aid) {
                    rec.facts.remove(&fk);
                }
                return Ok(());
            }
            let key = (aid.clone(), fk.clone());
            if cleared.contains(&key) {
                return Ok(());
            }
            let is_single = f_single.get(&fk).copied().unwrap_or(false);
            let rank = state_rank(&ov);
            if is_single {
                if let Some(&prev) = override_rank.get(&key) {
                    if rank < prev {
                        return Ok(());
                    }
                }
                override_rank.insert(key, rank);
            }
            if let Some(rec) = by_id.get_mut(&aid) {
                if let Ok(v) = serde_json::from_str::<Value>(&vj) {
                    if is_single {
                        rec.facts.insert(fk, vec![v]);
                    } else {
                        rec.facts.entry(fk).or_default().push(v);
                    }
                }
            }
            Ok(())
        };

        let order_sql = "ORDER BY CASE f.override_state \
            WHEN 'manual_clear' THEN 0 \
            WHEN 'confirmed' THEN 2 \
            WHEN 'manual' THEN 3 \
            WHEN 'override' THEN 3 \
            WHEN 'locked' THEN 3 \
            ELSE 1 END, f.changed_seq ASC, f.fact_id ASC";

        let fph = std::iter::repeat("?").take(fact_fields.len()).collect::<Vec<_>>().join(",");
        if by_id.len() <= 400 {
            let ids: Vec<String> = by_id.keys().cloned().collect();
            let iph = std::iter::repeat("?").take(ids.len()).collect::<Vec<_>>().join(",");
            let sql = format!(
                "SELECT f.asset_id, f.field_key, f.value_json, f.override_state
                 FROM facts f JOIN assets a ON a.asset_id = f.asset_id
                 WHERE a.space_id=? AND a.lifecycle='active'
                   AND (f.revision_id IS NULL OR f.revision_id = a.current_rev_id)
                   AND f.field_key IN ({}) AND f.asset_id IN ({})
                 {}",
                fph, iph, order_sql
            );
            let mut pvec: Vec<&str> = Vec::with_capacity(1 + fact_fields.len() + ids.len());
            pvec.push(space_id);
            for f in &fact_fields {
                pvec.push(f.as_str());
            }
            for id in &ids {
                pvec.push(id.as_str());
            }
            let mut stmt = db.conn().prepare(&sql).map_err(map_sql_err)?;
            let mut rows = stmt.query(params_from_iter(pvec.iter())).map_err(map_sql_err)?;
            while let Some(r) = rows.next().map_err(map_sql_err)? {
                apply_fact(&mut by_id, &mut override_rank, &mut cleared, r).map_err(map_sql_err)?;
            }
        } else {
            let sql = format!(
                "SELECT f.asset_id, f.field_key, f.value_json, f.override_state
                 FROM facts f JOIN assets a ON a.asset_id = f.asset_id
                 WHERE a.space_id=? AND a.lifecycle='active'
                   AND (f.revision_id IS NULL OR f.revision_id = a.current_rev_id)
                   AND f.field_key IN ({})
                 {}",
                fph, order_sql
            );
            let mut pvec: Vec<&str> = Vec::with_capacity(1 + fact_fields.len());
            pvec.push(space_id);
            for f in &fact_fields {
                pvec.push(f.as_str());
            }
            let mut stmt = db.conn().prepare(&sql).map_err(map_sql_err)?;
            let mut rows = stmt.query(params_from_iter(pvec.iter())).map_err(map_sql_err)?;
            while let Some(r) = rows.next().map_err(map_sql_err)? {
                apply_fact(&mut by_id, &mut override_rank, &mut cleared, r).map_err(map_sql_err)?;
            }
        }
    }

    if need_collections {
        let mut stmt = db
            .conn()
            .prepare_cached(
                "SELECT m.asset_id, m.collection_id FROM collection_members m
                 JOIN collections c ON c.collection_id = m.collection_id
                 WHERE c.space_id=?1 AND m.present=1",
            )
            .map_err(map_sql_err)?;
        let rows = stmt
            .query_map(params![space_id], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
            .map_err(map_sql_err)?;
        for row in rows {
            let (aid, cid) = row.map_err(map_sql_err)?;
            if let Some(rec) = by_id.get_mut(&aid) {
                rec.collections.insert(cid);
            }
        }
    }

    if need_labels {
        let mut stmt = db
            .conn()
            .prepare_cached(
                "SELECT al.asset_id, al.label_id FROM asset_labels al
                 JOIN labels l ON l.label_id = al.label_id
                 WHERE l.space_id=?1 AND al.present=1",
            )
            .map_err(map_sql_err)?;
        let rows = stmt
            .query_map(params![space_id], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
            .map_err(map_sql_err)?;
        for row in rows {
            let (aid, lid) = row.map_err(map_sql_err)?;
            if let Some(rec) = by_id.get_mut(&aid) {
                rec.labels.insert(lid);
            }
        }
    }

    Ok(by_id.into_values().collect())
}

fn eval_node(
    node: &QueryNode,
    rec: &AssetRecord,
    tz: FixedOffset,
    now_utc: chrono::DateTime<Utc>,
) -> TriBool {
    match node {
        QueryNode::All(children) => children
            .iter()
            .fold(TriBool::True, |acc, c| acc.and(eval_node(c, rec, tz, now_utc))),
        QueryNode::Any(children) => children
            .iter()
            .fold(TriBool::False, |acc, c| acc.or(eval_node(c, rec, tz, now_utc))),
        QueryNode::Not(inner) => eval_node(inner, rec, tz, now_utc).not(),
        QueryNode::Predicate(p) => eval_predicate(p, rec, tz, now_utc),
    }
}

fn eval_predicate(
    p: &QueryPredicate,
    rec: &AssetRecord,
    tz: FixedOffset,
    now_utc: chrono::DateTime<Utc>,
) -> TriBool {
    if p.field == "asset_id" && p.op == QueryPredicateOp::Eq {
        return to_tri(p.value.as_str() == Some(rec.asset_id.as_str()));
    }
    if p.field == "collection.id" {
        return match p.op {
            QueryPredicateOp::Has => to_tri(p.value.as_str().map(|s| rec.collections.contains(s)).unwrap_or(false)),
            QueryPredicateOp::HasAll => {
                let all_hit = p
                    .value
                    .as_array()
                    .map(|arr| {
                        arr.iter()
                            .all(|v| v.as_str().map(|s| rec.collections.contains(s)).unwrap_or(false))
                    })
                    .unwrap_or(false);
                to_tri(all_hit)
            }
            _ => TriBool::Unknown,
        };
    }
    if p.field == "label.id" {
        return match p.op {
            QueryPredicateOp::Has => to_tri(p.value.as_str().map(|s| rec.labels.contains(s)).unwrap_or(false)),
            QueryPredicateOp::HasAll => {
                let all_hit = p
                    .value
                    .as_array()
                    .map(|arr| {
                        arr.iter()
                            .all(|v| v.as_str().map(|s| rec.labels.contains(s)).unwrap_or(false))
                    })
                    .unwrap_or(false);
                to_tri(all_hit)
            }
            _ => TriBool::Unknown,
        };
    }
    if p.op == QueryPredicateOp::Text {
        return match p.value.as_str() {
            Some(term) => to_tri(rec.fts_hits_by_term.get(term).copied().unwrap_or(false)),
            None => TriBool::False,
        };
    }

    let vals = rec.facts.get(&p.field);
    match p.op {
        QueryPredicateOp::IsUnknown => to_tri(vals.map(|v| v.is_empty()).unwrap_or(true)),
        QueryPredicateOp::Exists => to_tri(vals.map(|v| !v.is_empty()).unwrap_or(false)),
        _ => {
            let Some(vs) = vals else {
                return TriBool::Unknown;
            };
            if vs.is_empty() {
                return TriBool::Unknown;
            }
            match p.op {
                QueryPredicateOp::Eq => to_tri(vs.iter().any(|v| v == &p.value)),
                QueryPredicateOp::In => {
                    let Some(arr) = p.value.as_array() else {
                        return TriBool::False;
                    };
                    to_tri(vs.iter().any(|v| arr.contains(v)))
                }
                QueryPredicateOp::Has => to_tri(vs.iter().any(|v| v == &p.value)),
                QueryPredicateOp::HasAll => {
                    let Some(arr) = p.value.as_array() else {
                        return TriBool::False;
                    };
                    to_tri(arr.iter().all(|need| vs.contains(need)))
                }
                QueryPredicateOp::Prefix => {
                    let Some(pref) = p.value.as_str() else {
                        return TriBool::False;
                    };
                    to_tri(vs.iter().any(|v| v.as_str().map(|s| s.starts_with(pref)).unwrap_or(false)))
                }
                QueryPredicateOp::CalendarYear => {
                    let Some(year) = p.value.as_i64() else {
                        return TriBool::False;
                    };
                    let hit = vs.iter().any(|v| extract_year(v, tz) == Some(year as i32));
                    to_tri(hit)
                }
                QueryPredicateOp::Range => eval_range(&p.value, vs),
                QueryPredicateOp::RelativePeriod => eval_relative_period(&p.value, vs, tz, now_utc),
                QueryPredicateOp::IsUnknown | QueryPredicateOp::Exists | QueryPredicateOp::Text => unreachable!(),
            }
        }
    }
}

fn eval_range(spec: &Value, vs: &[Value]) -> TriBool {
    let start = spec.get("start");
    let end = spec.get("end");
    let currency = spec.get("currency").and_then(|c| c.as_str());
    let hit = vs.iter().any(|v| {
        if let Some(req_cur) = currency {
            if v.get("currency").and_then(|c| c.as_str()) != Some(req_cur) {
                return false;
            }
        }
        // Numeric / timestamp_ms comparison
        if let Some(n) = extract_numeric(v) {
            let s_ok = start.and_then(extract_numeric).map(|s| n >= s).unwrap_or(true);
            let e_ok = end.and_then(extract_numeric).map(|e| n < e).unwrap_or(true);
            return s_ok && e_ok;
        }
        // ISO calendar_date string comparison (left-closed, right-open [start, end))
        if let Some(s) = v.as_str() {
            let s_ok = start.and_then(|x| x.as_str()).map(|st| s >= st).unwrap_or(true);
            let e_ok = end.and_then(|x| x.as_str()).map(|en| s < en).unwrap_or(true);
            return s_ok && e_ok;
        }
        false
    });
    to_tri(hit)
}

fn extract_numeric(v: &Value) -> Option<f64> {
    v.as_f64()
        .or_else(|| v.as_i64().map(|n| n as f64))
        .or_else(|| v.get("utc_ms").and_then(|x| x.as_i64()).map(|n| n as f64))
        .or_else(|| v.get("amount_minor").and_then(|x| x.as_i64()).map(|n| n as f64))
}

fn eval_relative_period(
    spec: &Value,
    vs: &[Value],
    tz: FixedOffset,
    now_utc: chrono::DateTime<Utc>,
) -> TriBool {
    if let Some(kind) = spec.get("period").and_then(|x| x.as_str()) {
        let local_now = now_utc.with_timezone(&tz);
        let (start_ms, end_ms) = match kind {
            "previous_calendar_quarter" => {
                let cur_q = (local_now.month0()) / 3; // 0..3
                let (py, pq) = if cur_q == 0 {
                    (local_now.year() - 1, 3)
                } else {
                    (local_now.year(), cur_q - 1)
                };
                let start_month = pq * 3 + 1;
                let (ny, nm) = if pq == 3 { (py + 1, 1) } else { (py, start_month + 3) };
                let s = tz
                    .with_ymd_and_hms(py, start_month, 1, 0, 0, 0)
                    .single()
                    .unwrap()
                    .timestamp_millis();
                let e = tz
                    .with_ymd_and_hms(ny, nm, 1, 0, 0, 0)
                    .single()
                    .unwrap()
                    .timestamp_millis();
                (s, e)
            }
            "previous_calendar_month" => {
                let (py, pm) = if local_now.month() == 1 {
                    (local_now.year() - 1, 12)
                } else {
                    (local_now.year(), local_now.month() - 1)
                };
                let s = tz.with_ymd_and_hms(py, pm, 1, 0, 0, 0).single().unwrap().timestamp_millis();
                let e = tz
                    .with_ymd_and_hms(local_now.year(), local_now.month(), 1, 0, 0, 0)
                    .single()
                    .unwrap()
                    .timestamp_millis();
                (s, e)
            }
            _ => return TriBool::False,
        };
        return to_tri(vs.iter().any(|v| {
            extract_timestamp_ms(v)
                .map(|ms| ms >= start_ms && ms < end_ms)
                .unwrap_or(false)
        }));
    }

    let days = spec.get("rolling_days").and_then(|x| x.as_i64()).unwrap_or(90);
    let cutoff = now_utc.timestamp_millis() - days * 86_400_000;
    to_tri(vs.iter().any(|v| {
        extract_timestamp_ms(v).map(|n| n >= cutoff).unwrap_or(false)
    }))
}

fn extract_timestamp_ms(v: &Value) -> Option<i64> {
    if let Some(ms) = v.as_i64().or_else(|| v.get("utc_ms").and_then(|x| x.as_i64())) {
        return Some(ms);
    }
    if let Some(s) = v.as_str() {
        if let Ok(dt) = chrono::DateTime::parse_from_rfc3339(s) {
            return Some(dt.timestamp_millis());
        }
        if let Ok(d) = chrono::NaiveDate::parse_from_str(s, "%Y-%m-%d") {
            return d.and_hms_opt(0, 0, 0).map(|ndt| ndt.and_utc().timestamp_millis());
        }
    }
    None
}

fn to_tri(b: bool) -> TriBool {
    if b { TriBool::True } else { TriBool::False }
}

fn extract_year(v: &Value, tz: FixedOffset) -> Option<i32> {
    if let Some(s) = v.as_str() {
        if let Ok(dt) = chrono::DateTime::parse_from_rfc3339(s) {
            return Some(dt.with_timezone(&tz).year());
        }
        if s.len() >= 4 {
            return s[..4].parse().ok();
        }
    }
    if let Some(ms) = v.as_i64().or_else(|| v.get("utc_ms").and_then(|x| x.as_i64())) {
        return chrono::DateTime::from_timestamp_millis(ms).map(|dt| dt.with_timezone(&tz).year());
    }
    None
}

fn extract_month(v: &Value, tz: FixedOffset) -> Option<String> {
    if let Some(s) = v.as_str() {
        if let Ok(dt) = chrono::DateTime::parse_from_rfc3339(s) {
            return Some(dt.with_timezone(&tz).format("%Y-%m").to_string());
        }
        if s.len() >= 7 && &s[4..5] == "-" {
            return Some(s[..7].to_string());
        }
    }
    if let Some(ms) = v.as_i64().or_else(|| v.get("utc_ms").and_then(|x| x.as_i64())) {
        return chrono::DateTime::from_timestamp_millis(ms)
            .map(|dt| dt.with_timezone(&tz).format("%Y-%m").to_string());
    }
    None
}

fn facet_values(rec: &AssetRecord, dimension: &str, tz: FixedOffset) -> Vec<String> {
    match dimension {
        "collection.id" => rec.collections.iter().cloned().collect(),
        "label.id" => rec.labels.iter().cloned().collect(),
        "core.kind" => vec![rec.kind.clone()],
        "core.year" => rec
            .facts
            .get("core.when")
            .map(|vs| vs.iter().filter_map(|v| extract_year(v, tz).map(|y| y.to_string())).collect())
            .unwrap_or_default(),
        "core.month" => rec
            .facts
            .get("core.month")
            .map(|vs| {
                vs.iter()
                    .map(|v| v.as_str().map(str::to_string).unwrap_or_else(|| v.to_string()))
                    .collect()
            })
            .filter(|v: &Vec<String>| !v.is_empty())
            .or_else(|| {
                rec.facts
                    .get("core.when")
                    .map(|vs| vs.iter().filter_map(|v| extract_month(v, tz)).collect())
            })
            .unwrap_or_default(),
        _ => rec
            .facts
            .get(dimension)
            .map(|vs| {
                vs.iter()
                    .map(|v| v.as_str().map(str::to_string).unwrap_or_else(|| v.to_string()))
                    .collect()
            })
            .unwrap_or_default(),
    }
}

fn collect_unknown_fields(node: &QueryNode, rec: &AssetRecord, out: &mut Vec<String>) {
    match node {
        QueryNode::All(cs) | QueryNode::Any(cs) => cs.iter().for_each(|c| collect_unknown_fields(c, rec, out)),
        QueryNode::Not(i) => collect_unknown_fields(i, rec, out),
        QueryNode::Predicate(p) => {
            if p.op != QueryPredicateOp::Text
                && !matches!(p.field.as_str(), "collection.id" | "label.id" | "asset_id")
                && rec.facts.get(&p.field).map(|v| v.is_empty()).unwrap_or(true)
                && !out.contains(&p.field)
            {
                out.push(p.field.clone());
            }
        }
    }
}

fn sort_assets(records: &mut [AssetRecord], order: &[(String, String)], tz: FixedOffset) {
    let sort_when = |r: &AssetRecord| -> Option<i64> {
        let v = r.facts.get("core.when")?.first()?;
        if let Some(ms) = extract_timestamp_ms(v) {
            return Some(ms);
        }
        if let Some(s) = v.as_str() {
            if let Ok(dt) = chrono::DateTime::parse_from_rfc3339(s) {
                return Some(dt.with_timezone(&tz).timestamp_millis());
            }
        }
        None
    };

    records.sort_by(|a, b| {
        for (field, dir) in order {
            let desc = dir == "desc";
            let ord = match field.as_str() {
                "asset_id" => a.asset_id.cmp(&b.asset_id),
                "core.when" => sort_when(a).cmp(&sort_when(b)),
                "changed_seq" => a.changed_seq.cmp(&b.changed_seq),
                "created_seq" => a.created_seq.cmp(&b.created_seq),
                _ => a.display_name.cmp(&b.display_name),
            };
            let directed = if desc { ord.reverse() } else { ord };
            if directed != std::cmp::Ordering::Equal {
                return directed;
            }
        }
        // Always tie-break by asset_id for deterministic paging (§5.2)
        a.asset_id.cmp(&b.asset_id)
    });
}

fn encode_cursor(tok: &CursorToken) -> String {
    let json = serde_json::to_vec(tok).unwrap_or_default();
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(json)
}

fn decode_cursor(raw: &str) -> PfsResult<CursorToken> {
    let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(raw)
        .map_err(|_| PfsError::new(ErrorCode::CursorExpired, "invalid cursor encoding", "Restart from page 1."))?;
    serde_json::from_slice(&bytes)
        .map_err(|_| PfsError::new(ErrorCode::CursorExpired, "invalid cursor payload", "Restart from page 1."))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn permutation_order_yields_identical_asset_sets_and_not_unknown_stays_unknown() {
        let db = CatalogDb::open_in_memory().unwrap();
        db.ensure_space("sp1", None).unwrap();
        // Asset 1: Hangzhou + Mom + 2026
        db.conn().execute("INSERT INTO assets VALUES ('a1','sp1','image','active','h1.heic',NULL,1,1)", []).unwrap();
        db.conn().execute("INSERT INTO facts VALUES ('f1','a1',NULL,'photo.place','entity_id','\"hangzhou\"','manual',1.0,'manual',NULL,1)", []).unwrap();
        db.conn().execute("INSERT INTO facts VALUES ('f2','a1',NULL,'person.id','entity_id','\"mom\"','manual',1.0,'manual',NULL,1)", []).unwrap();
        db.conn().execute("INSERT INTO facts VALUES ('f3','a1',NULL,'core.when','timestamp_tz','\"2026-05-01\"','exif',1.0,'auto',NULL,1)", []).unwrap();
        // Asset 2: unknown place!
        db.conn().execute("INSERT INTO assets VALUES ('a2','sp1','image','active','u2.heic',NULL,2,2)", []).unwrap();
        db.conn().execute("INSERT INTO facts VALUES ('f4','a2',NULL,'core.when','timestamp_tz','\"2026-05-02\"','exif',1.0,'auto',NULL,2)", []).unwrap();

        let ast1 = QueryAst {
            schema: 1,
            scope: QueryScope::Local,
            filter: QueryNode::All(vec![
                QueryNode::Predicate(QueryPredicate { field: "person.id".into(), op: QueryPredicateOp::Has, value: Value::String("mom".into()) }),
                QueryNode::Predicate(QueryPredicate { field: "photo.place".into(), op: QueryPredicateOp::Has, value: Value::String("hangzhou".into()) }),
                QueryNode::Predicate(QueryPredicate { field: "core.when".into(), op: QueryPredicateOp::CalendarYear, value: serde_json::json!(2026) }),
            ]),
            calendar: Some(CalendarSpec { mode: CalendarMode::FixedZone, zone: "Asia/Shanghai".into() }),
            group_by: vec![],
            order: vec![("asset_id".into(), "asc".into())],
        };
        let ast2 = QueryAst {
            filter: QueryNode::All(vec![
                QueryNode::Predicate(QueryPredicate { field: "core.when".into(), op: QueryPredicateOp::CalendarYear, value: serde_json::json!(2026) }),
                QueryNode::Predicate(QueryPredicate { field: "photo.place".into(), op: QueryPredicateOp::Has, value: Value::String("hangzhou".into()) }),
                QueryNode::Predicate(QueryPredicate { field: "person.id".into(), op: QueryPredicateOp::Has, value: Value::String("mom".into()) }),
            ]),
            ..ast1.clone()
        };
        let r1 = query_assets(&db, "sp1", &ast1, "r1", None, 50).unwrap();
        let r2 = query_assets(&db, "sp1", &ast2, "r1", None, 50).unwrap();
        assert_eq!(r1.items.len(), 1);
        assert_eq!(r1.items[0].asset_id, r2.items[0].asset_id);

        // NOT(place == hangzhou) must NOT include a2 whose place is UNKNOWN!
        let not_ast = QueryAst {
            filter: QueryNode::Not(Box::new(QueryNode::Predicate(QueryPredicate {
                field: "photo.place".into(),
                op: QueryPredicateOp::Has,
                value: Value::String("hangzhou".into()),
            }))),
            ..ast1
        };
        let rn = query_assets(&db, "sp1", &not_ast, "r1", None, 50).unwrap();
        assert!(rn.items.is_empty());
    }

    #[test]
    fn fts_space_scoping_boolean_terms_and_cursor_policy_invalidation() {
        let db = CatalogDb::open_in_memory().unwrap();
        db.ensure_space("sp1", None).unwrap();
        db.ensure_space("sp2", None).unwrap();
        db.conn().execute("INSERT INTO assets VALUES ('a1','sp1','document','active','inv1.pdf',NULL,1,1)", []).unwrap();
        db.conn().execute("INSERT INTO assets VALUES ('a2','sp1','document','active','inv2.pdf',NULL,2,2)", []).unwrap();
        db.conn().execute("INSERT INTO assets VALUES ('b1','sp2','document','active','other.pdf',NULL,3,3)", []).unwrap();
        db.index_search_doc("sp1", "a1", "杭州酒店发票", "hotel invoice 2026").unwrap();
        db.index_search_doc("sp1", "a2", "北京机票", "flight ticket 2026").unwrap();
        db.index_search_doc("sp2", "b1", "杭州酒店发票", "hotel invoice 2026").unwrap();

        // Must match only a1 in sp1 (NOT b1 in sp2, NOT a2 via merged hit bug!)
        let ast = QueryAst {
            schema: 1,
            scope: QueryScope::All,
            filter: QueryNode::All(vec![
                QueryNode::Predicate(QueryPredicate { field: "core.kind".into(), op: QueryPredicateOp::Text, value: Value::String("杭州酒店".into()) }),
                QueryNode::Predicate(QueryPredicate { field: "core.kind".into(), op: QueryPredicateOp::Text, value: Value::String("invoice".into()) }),
                QueryNode::Not(Box::new(QueryNode::Predicate(QueryPredicate { field: "core.kind".into(), op: QueryPredicateOp::Text, value: Value::String("机票".into()) }))),
            ]),
            calendar: None,
            group_by: vec![],
            order: vec![("asset_id".into(), "asc".into())],
        };
        let r = query_assets(&db, "sp1", &ast, "r1", None, 10).unwrap();
        assert_eq!(r.items.len(), 1);
        assert_eq!(r.items[0].asset_id, "a1");

        // Pagination cursor invalidates on policy_rev change!
        let all_ast = QueryAst {
            filter: QueryNode::Predicate(QueryPredicate { field: "core.kind".into(), op: QueryPredicateOp::Eq, value: Value::String("document".into()) }),
            ..ast
        };
        let p1 = query_assets(&db, "sp1", &all_ast, "r1", None, 1).unwrap();
        assert_eq!(p1.items.len(), 1);
        let cur = p1.next_cursor.unwrap();
        db.next_counter("policy_rev").unwrap();
        let expired = query_assets(&db, "sp1", &all_ast, "r1", Some(&cur), 1).unwrap_err();
        assert_eq!(expired.code, ErrorCode::CursorExpired);
    }

    #[test]
    fn calendar_zone_boundary_and_managed_scope_sql_and_manual_clear() {
        let db = CatalogDb::open_in_memory().unwrap();
        db.ensure_space("sp1", None).unwrap();
        db.conn().execute("INSERT INTO assets VALUES ('a1','sp1','image','active','nye.jpg',NULL,1,1)", []).unwrap();
        db.conn().execute("INSERT INTO entries VALUES ('e1','sp1',NULL,'a1','nye.jpg','file',0,0,'active','ns-m','nye.jpg','managed')", []).unwrap();
        // 2026-12-31T18:00:00Z is 2027-01-01 in Asia/Shanghai (+08:00)!
        db.conn().execute("INSERT INTO facts VALUES ('f1','a1',NULL,'core.when','timestamp_tz','\"2026-12-31T18:00:00Z\"','exif',1.0,'auto',NULL,1)", []).unwrap();
        db.conn().execute("INSERT INTO facts VALUES ('f2','a1',NULL,'photo.place','entity_id','\"shanghai\"','analyzer',0.9,'auto',NULL,1)", []).unwrap();
        db.conn().execute("INSERT INTO facts VALUES ('f3','a1',NULL,'photo.place','entity_id','\"\"','manual',1.0,'manual_clear',NULL,2)", []).unwrap();

        let ast_sh = QueryAst {
            schema: 1,
            scope: QueryScope::Managed,
            filter: QueryNode::All(vec![
                QueryNode::Predicate(QueryPredicate { field: "core.when".into(), op: QueryPredicateOp::CalendarYear, value: serde_json::json!(2027) }),
                QueryNode::Predicate(QueryPredicate { field: "photo.place".into(), op: QueryPredicateOp::IsUnknown, value: Value::Null }),
            ]),
            calendar: Some(CalendarSpec { mode: CalendarMode::FixedZone, zone: "Asia/Shanghai".into() }),
            group_by: vec![],
            order: vec![("core.when".into(), "desc".into())],
        };
        let r_sh = query_assets(&db, "sp1", &ast_sh, "r1", None, 10).unwrap();
        assert_eq!(r_sh.items.len(), 1);
        assert_eq!(r_sh.items[0].asset_id, "a1");

        // Local scope must exclude managed-only asset!
        let ast_loc = QueryAst { scope: QueryScope::Local, ..ast_sh.clone() };
        assert!(query_assets(&db, "sp1", &ast_loc, "r1", None, 10).unwrap().items.is_empty());
    }

    #[test]
    fn asset_locations_healthy_manifest_and_override_precedence() {
        let db = CatalogDb::open_in_memory().unwrap();
        db.ensure_space("sp1", None).unwrap();
        db.conn().execute("INSERT INTO assets VALUES ('a1','sp1','document','active','inv.pdf','rev1',1,1)", []).unwrap();
        db.conn().execute("INSERT INTO blobs VALUES ('b1','sp1',100,'rclone-crypt-v1','ep1',1)", []).unwrap();
        db.conn().execute("INSERT INTO asset_revisions VALUES ('rev1','a1','b1',NULL,NULL,'u',1,'available')", []).unwrap();
        db.conn().execute("INSERT INTO blob_generations VALUES ('g1','b1',X'00',148,'d1','available',1)", []).unwrap();
        db.conn().execute("INSERT INTO storage_instances VALUES ('i1','sp1','local','/bak','bak','fd-bak','active')", []).unwrap();
        db.conn().execute("INSERT INTO object_replicas VALUES ('b1','g1','i1','obj/g1',NULL,'decrypt_plaintext','healthy','d1',1,'fd-bak')", []).unwrap();
        db.conn().execute("INSERT INTO backups VALUES ('bk1','full','i1','snap1','{}',1,100)", []).unwrap();
        // Completed manifest covering OTHER blob -> must NOT mark backup_covered = true!
        db.conn().execute("INSERT INTO backup_manifests VALUES ('bk1','sp1','ep1',1,'h1','{\"blobs\":[\"other\"],\"generations\":[\"g1\"]}',1,100)", []).unwrap();

        let loc_miss = asset_locations(&db, "a1").unwrap();
        assert_eq!(loc_miss.verified_levels, vec!["decrypt_plaintext".to_string()]);
        assert!(!loc_miss.backup_covered);

        // Now manifest covers exact (b1, g1) in sp1 -> backup_covered = true!
        db.conn().execute("UPDATE backup_manifests SET manifest_json='{\"blobs\":[\"b1\"],\"generations\":[\"g1\"]}' WHERE backup_id='bk1'", []).unwrap();
        let loc_ok = asset_locations(&db, "a1").unwrap();
        assert!(loc_ok.backup_covered);

        // Fact precedence: older 'locked' beats newer 'suggested', and 'confirmed' beats newer 'none' on single-value fields
        db.conn().execute("INSERT INTO facts VALUES ('f1','a1','rev1','doc.issued_on','calendar_date','\"2025-01-01\"','manual',1.0,'locked',NULL,1)", []).unwrap();
        db.conn().execute("INSERT INTO facts VALUES ('f2','a1','rev1','doc.issued_on','calendar_date','\"2026-09-09\"','ocr',0.5,'suggested',NULL,2)", []).unwrap();
        db.conn().execute("INSERT INTO facts VALUES ('f3','a1','rev1','workflow.reimbursed','boolean','true','user',1.0,'confirmed',NULL,1)", []).unwrap();
        db.conn().execute("INSERT INTO facts VALUES ('f4','a1','rev1','workflow.reimbursed','boolean','false','auto',0.5,'none',NULL,2)", []).unwrap();

        let ast = QueryAst {
            schema: 1,
            scope: QueryScope::All,
            filter: QueryNode::All(vec![
                QueryNode::Predicate(QueryPredicate { field: "doc.issued_on".into(), op: QueryPredicateOp::Eq, value: Value::String("2025-01-01".into()) }),
                QueryNode::Predicate(QueryPredicate { field: "workflow.reimbursed".into(), op: QueryPredicateOp::Eq, value: Value::Bool(true) }),
            ]),
            calendar: None,
            group_by: vec![],
            order: vec![("asset_id".into(), "asc".into())],
        };
        assert_eq!(query_assets(&db, "sp1", &ast, "r1", None, 10).unwrap().items.len(), 1);
    }

    #[test]
    fn sql_facets_multi_valued_distinct_and_manual_clear_and_unknown() {
        let db = CatalogDb::open_in_memory().unwrap();
        db.ensure_space("sp1", None).unwrap();
        db.conn().execute("INSERT INTO assets VALUES ('a1','sp1','image','active','p1.jpg','r1',1,1)", []).unwrap();
        db.conn().execute("INSERT INTO assets VALUES ('a2','sp1','image','active','p2.jpg','r2',2,2)", []).unwrap();
        db.conn().execute("INSERT INTO assets VALUES ('a3','sp1','image','active','p3.jpg','r3',3,3)", []).unwrap();
        // a1 has two places (including duplicate row for same place -> distinct count = 1)
        db.conn().execute("INSERT INTO facts VALUES ('f1','a1','r1','photo.place','entity_id','\"hangzhou\"','manual',1.0,'manual',NULL,1)", []).unwrap();
        db.conn().execute("INSERT INTO facts VALUES ('f2','a1','r1','photo.place','entity_id','\"hangzhou\"','ocr',0.8,'none',NULL,2)", []).unwrap();
        db.conn().execute("INSERT INTO facts VALUES ('f3','a1','r1','photo.place','entity_id','\"shanghai\"','manual',1.0,'manual',NULL,2)", []).unwrap();
        // a2 has manual_clear -> MUST count in __unknown__, never hangzhou!
        db.conn().execute("INSERT INTO facts VALUES ('f4','a2','r2','photo.place','entity_id','\"hangzhou\"','ocr',0.8,'none',NULL,1)", []).unwrap();
        db.conn().execute("INSERT INTO facts VALUES ('f5','a2','r2','photo.place','entity_id','\"\"','manual',1.0,'manual_clear',NULL,2)", []).unwrap();
        // a3 has rejected only -> MUST count in __unknown__!
        db.conn().execute("INSERT INTO facts VALUES ('f6','a3','r3','photo.place','entity_id','\"beijing\"','ocr',0.5,'rejected',NULL,1)", []).unwrap();

        let ast = QueryAst {
            schema: 1,
            scope: QueryScope::All,
            filter: QueryNode::Predicate(QueryPredicate {
                field: "core.kind".into(),
                op: QueryPredicateOp::Eq,
                value: Value::String("image".into()),
            }),
            calendar: None,
            group_by: vec![],
            order: vec![],
        };
        let page = compute_facets(&db, "sp1", &ast, "photo.place", "r1", 50).unwrap();
        assert_eq!(page.items.len(), 3);
        let map: BTreeMap<String, usize> = page.items.into_iter().map(|b| (b.bucket_id, b.count)).collect();
        assert_eq!(map.get("hangzhou"), Some(&1));
        assert_eq!(map.get("shanghai"), Some(&1));
        assert_eq!(map.get("__unknown__"), Some(&2));
        assert_eq!(map.get("beijing"), None);
    }

    #[test]
    fn sql_when_sort_numeric_and_matched_fields_excludes_stale_and_cleared() {
        let db = CatalogDb::open_in_memory().unwrap();
        db.ensure_space("sp1", None).unwrap();
        db.conn().execute("INSERT INTO assets VALUES ('a_2000','sp1','document','active','y2000.pdf','r1',1,1)", []).unwrap();
        db.conn().execute("INSERT INTO assets VALUES ('a_2023','sp1','document','active','y2023.pdf','r2',2,2)", []).unwrap();
        db.conn().execute("INSERT INTO assets VALUES ('a_2025','sp1','document','active','y2025.pdf','r3',3,3)", []).unwrap();
        db.conn().execute("INSERT INTO assets VALUES ('a_2026','sp1','document','active','y2026.pdf','r4',4,4)", []).unwrap();
        db.conn().execute("INSERT INTO assets VALUES ('a_2026_tz','sp1','document','active','y2026tz.pdf','r5',5,5)", []).unwrap();
        db.conn().execute("INSERT INTO assets VALUES ('a_null','sp1','document','active','ynull.pdf','r6',6,6)", []).unwrap();

        // 12-digit epoch ms (2000-01-01T00:00:00Z = 946684800000) vs 13-digit (2023-11-14T22:13:20Z = 1700000000000)
        db.conn().execute("INSERT INTO facts VALUES ('f1','a_2000','r1','core.when','timestamp_tz','946684800000','exif',1.0,'none',NULL,1)", []).unwrap();
        db.conn().execute("INSERT INTO facts VALUES ('f2','a_2023','r2','core.when','timestamp_tz','1700000000000','exif',1.0,'none',NULL,1)", []).unwrap();
        db.conn().execute("INSERT INTO facts VALUES ('f3','a_2025','r3','core.when','timestamp_tz','{\"utc_ms\":1735689600000}','exif',1.0,'none',NULL,1)", []).unwrap();
        db.conn().execute("INSERT INTO facts VALUES ('f4','a_2026','r4','core.when','timestamp_tz','\"2026-05-01\"','exif',1.0,'none',NULL,1)", []).unwrap();
        // 2027-01-01T00:00:00+08:00 == 2026-12-31T16:00:00Z (after 2026-05-01)
        db.conn().execute("INSERT INTO facts VALUES ('f5','a_2026_tz','r5','core.when','timestamp_tz','\"2027-01-01T00:00:00+08:00\"','exif',1.0,'none',NULL,1)", []).unwrap();

        // Stale revision fact and manual_clear fact on a_2000 must NOT appear in matched_fields!
        db.conn().execute("INSERT INTO facts VALUES ('fs','a_2000','old_rev','photo.place','entity_id','\"stale\"','ocr',0.8,'none',NULL,1)", []).unwrap();
        db.conn().execute("INSERT INTO facts VALUES ('fc1','a_2000','r1','person.id','entity_id','\"mom\"','ocr',0.8,'none',NULL,1)", []).unwrap();
        db.conn().execute("INSERT INTO facts VALUES ('fc2','a_2000','r1','person.id','entity_id','\"\"','manual',1.0,'manual_clear',NULL,2)", []).unwrap();
        db.conn().execute("INSERT INTO facts VALUES ('fg','a_2000','r1','doc.issued_on','calendar_date','\"2000-01-01\"','manual',1.0,'confirmed',NULL,1)", []).unwrap();

        let ast_asc = QueryAst {
            schema: 1,
            scope: QueryScope::All,
            filter: QueryNode::Predicate(QueryPredicate {
                field: "core.kind".into(),
                op: QueryPredicateOp::Eq,
                value: Value::String("document".into()),
            }),
            calendar: None,
            group_by: vec![],
            order: vec![("core.when".into(), "asc".into())],
        };
        let r_asc = query_assets(&db, "sp1", &ast_asc, "r1", None, 20).unwrap();
        let ids_asc: Vec<&str> = r_asc.items.iter().map(|a| a.asset_id.as_str()).collect();
        assert_eq!(ids_asc, vec!["a_null", "a_2000", "a_2023", "a_2025", "a_2026", "a_2026_tz"]);

        let a2000 = r_asc.items.iter().find(|a| a.asset_id == "a_2000").unwrap();
        assert!(a2000.matched_fields.contains(&"core.kind".to_string()));
        assert!(a2000.matched_fields.contains(&"core.when".to_string()));
        assert!(a2000.matched_fields.contains(&"doc.issued_on".to_string()));
        assert!(!a2000.matched_fields.contains(&"photo.place".to_string()));
        assert!(!a2000.matched_fields.contains(&"person.id".to_string()));

        let ast_desc = QueryAst {
            order: vec![("core.when".into(), "desc".into())],
            ..ast_asc
        };
        let r_desc = query_assets(&db, "sp1", &ast_desc, "r1", None, 20).unwrap();
        let ids_desc: Vec<&str> = r_desc.items.iter().map(|a| a.asset_id.as_str()).collect();
        assert_eq!(ids_desc, vec!["a_2026_tz", "a_2026", "a_2025", "a_2023", "a_2000", "a_null"]);
    }
}
