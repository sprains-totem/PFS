//! SQL-native query, pagination, and facet pushdown preserving exact TDD v2.5 semantics:
//! - Kleene three-valued logic (`1` = True, `0` = False, `NULL` = Unknown; `NOT NULL` stays `NULL`).
//! - Outer `QueryScope` (`Managed` / `Local` / `All`) cannot be bypassed by `OR` inside `where`.
//! - Fact override precedence (`manual_clear` blocks all; `rejected` ignored;
//!   `manual`/`override`/`locked` > `confirmed` > `auto`/`suggested`/`none`).
//! - Revision scoping (`f.revision_id IS NULL OR f.revision_id = a.current_rev_id`).
//! - Exact deterministic `asset_id ASC` tie-break and `LIMIT + 1` cursor lookahead.

use chrono::FixedOffset;
use pfs_catalog::{map_sql_err, CatalogDb};
use pfs_model::{
    AssetSummary, Bucket, PfsResult, QueryAst, QueryNode, QueryPredicate, QueryPredicateOp,
    QueryScope, MAX_PAGE_SIZE,
};
use rusqlite::{params_from_iter, types::Value as SqlValue};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};

use crate::build_fts_match_expr;

fn push_text(params: &mut Vec<SqlValue>, s: impl Into<String>) {
    params.push(SqlValue::Text(s.into()));
}

fn push_int(params: &mut Vec<SqlValue>, i: i64) {
    params.push(SqlValue::Integer(i));
}

pub(crate) fn scope_sql(scope: QueryScope) -> &'static str {
    match scope {
        QueryScope::Managed => {
            "EXISTS (SELECT 1 FROM entries e WHERE e.asset_id = a.asset_id AND e.origin='managed' AND e.lifecycle='active')"
        }
        QueryScope::Local => {
            "(EXISTS (SELECT 1 FROM entries e WHERE e.asset_id = a.asset_id AND e.origin IN ('observed','manual','auto') AND e.lifecycle='active') \
              OR NOT EXISTS (SELECT 1 FROM entries e WHERE e.asset_id = a.asset_id AND e.origin='managed' AND e.lifecycle='active'))"
        }
        QueryScope::All => "1=1",
    }
}

fn load_field_cardinality(db: &CatalogDb) -> PfsResult<BTreeMap<String, bool>> {
    let mut map = BTreeMap::new();
    let mut stmt = db
        .conn()
        .prepare_cached("SELECT field_key, cardinality FROM field_registry")
        .map_err(map_sql_err)?;
    let rows = stmt
        .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
        .map_err(map_sql_err)?;
    for row in rows {
        let (fk, card) = row.map_err(map_sql_err)?;
        map.insert(fk, card == "single");
    }
    Ok(map)
}

fn canonical_primitive_json(v: &Value) -> Option<String> {
    match v {
        Value::String(_) | Value::Bool(_) => serde_json::to_string(v).ok(),
        Value::Number(n) if n.is_i64() || n.is_u64() => serde_json::to_string(v).ok(),
        _ => None,
    }
}

fn field_has_state(db: &CatalogDb, field_key: &str, states_sql: &str) -> PfsResult<bool> {
    let sql = format!(
        "SELECT EXISTS (SELECT 1 FROM facts WHERE field_key = ?1 AND override_state IN ({}) LIMIT 1)",
        states_sql
    );
    db.conn()
        .query_row(&sql, [field_key], |r| r.get::<_, bool>(0))
        .map_err(map_sql_err)
}

fn single_winner_value_sql(field_key: &str, has_clear: bool, params: &mut Vec<SqlValue>) -> String {
    if has_clear {
        push_text(params, field_key);
        push_text(params, field_key);
        "(CASE WHEN EXISTS (SELECT 1 FROM facts fc WHERE fc.asset_id = a.asset_id AND fc.field_key = ? \
            AND (fc.revision_id IS NULL OR fc.revision_id = a.current_rev_id) \
            AND fc.override_state = 'manual_clear') \
          THEN NULL \
          ELSE (SELECT fw.value_json FROM facts fw WHERE fw.asset_id = a.asset_id AND fw.field_key = ? \
            AND (fw.revision_id IS NULL OR fw.revision_id = a.current_rev_id) \
            AND fw.override_state != 'rejected' \
            ORDER BY CASE fw.override_state \
              WHEN 'manual' THEN 3 WHEN 'override' THEN 3 WHEN 'locked' THEN 3 \
              WHEN 'confirmed' THEN 2 ELSE 1 END DESC, \
              fw.changed_seq DESC, fw.fact_id DESC \
            LIMIT 1) END)"
            .to_string()
    } else {
        push_text(params, field_key);
        "(SELECT fw.value_json FROM facts fw WHERE fw.asset_id = a.asset_id AND fw.field_key = ? \
            AND (fw.revision_id IS NULL OR fw.revision_id = a.current_rev_id) \
            AND fw.override_state != 'rejected' \
            ORDER BY CASE fw.override_state \
              WHEN 'manual' THEN 3 WHEN 'override' THEN 3 WHEN 'locked' THEN 3 \
              WHEN 'confirmed' THEN 2 ELSE 1 END DESC, \
              fw.changed_seq DESC, fw.fact_id DESC \
            LIMIT 1)"
            .to_string()
    }
}

fn year_from_winner_sql<F>(offset_secs: i32, params: &mut Vec<SqlValue>, emit_win: F) -> String
where
    F: FnOnce(&mut Vec<SqlValue>) -> String,
{
    let mod_str = format!("{:+} seconds", offset_secs);
    push_text(params, mod_str.clone());
    push_text(params, mod_str);
    let win_expr = emit_win(params);
    format!(
        "(SELECT CASE \
          WHEN v IS NULL THEN NULL \
          WHEN typeof(json_extract(v, '$')) = 'integer' \
            THEN CAST(strftime('%Y', json_extract(v, '$') / 1000.0, 'unixepoch', ?) AS INTEGER) \
          WHEN typeof(json_extract(v, '$')) = 'text' AND instr(json_extract(v, '$'), 'T') > 0 \
            THEN CAST(strftime('%Y', json_extract(v, '$'), ?) AS INTEGER) \
          WHEN typeof(json_extract(v, '$')) = 'text' AND length(json_extract(v, '$')) >= 4 \
            THEN CAST(substr(json_extract(v, '$'), 1, 4) AS INTEGER) \
          ELSE NULL END FROM (SELECT {w} AS v))",
        w = win_expr
    )
}

/// Compile AST node into a Kleene 3-valued SQL expression (`1` / `0` / `NULL`).
/// Returns `None` if any predicate uses an operator best evaluated in Rust.
fn compile_node(
    db: &CatalogDb,
    node: &QueryNode,
    space_id: &str,
    tz: FixedOffset,
    f_single: &BTreeMap<String, bool>,
    params: &mut Vec<SqlValue>,
) -> PfsResult<Option<String>> {
    match node {
        QueryNode::All(children) => {
            if children.is_empty() {
                return Ok(Some("1".into()));
            }
            let mut parts = Vec::with_capacity(children.len());
            for c in children {
                let Some(s) = compile_node(db, c, space_id, tz, f_single, params)? else {
                    return Ok(None);
                };
                parts.push(s);
            }
            Ok(Some(format!("({})", parts.join(" AND "))))
        }
        QueryNode::Any(children) => {
            if children.is_empty() {
                return Ok(Some("0".into()));
            }
            let mut parts = Vec::with_capacity(children.len());
            for c in children {
                let Some(s) = compile_node(db, c, space_id, tz, f_single, params)? else {
                    return Ok(None);
                };
                parts.push(s);
            }
            Ok(Some(format!("({})", parts.join(" OR "))))
        }
        QueryNode::Not(inner) => {
            let Some(expr) = compile_node(db, inner, space_id, tz, f_single, params)? else {
                return Ok(None);
            };
            Ok(Some(format!("(NOT ({}))", expr)))
        }
        QueryNode::Predicate(p) => compile_predicate(db, p, space_id, tz, f_single, params),
    }
}

fn compile_predicate(
    db: &CatalogDb,
    p: &QueryPredicate,
    space_id: &str,
    tz: FixedOffset,
    f_single: &BTreeMap<String, bool>,
    params: &mut Vec<SqlValue>,
) -> PfsResult<Option<String>> {
    if p.op == QueryPredicateOp::Text {
        let Some(term) = p.value.as_str() else {
            return Ok(None);
        };
        let expr = build_fts_match_expr(term);
        if expr.is_empty() {
            return Ok(Some("0".into()));
        }
        push_text(params, space_id);
        push_text(params, expr);
        return Ok(Some(
            "a.asset_id IN (SELECT sf.asset_id FROM search_fts sf \
             JOIN search_docs sd ON sd.asset_id = sf.asset_id \
             WHERE sd.space_id = ? AND search_fts MATCH ?)"
                .into(),
        ));
    }

    match p.field.as_str() {
        "asset_id" if p.op == QueryPredicateOp::Eq => {
            let Some(id) = p.value.as_str() else {
                return Ok(None);
            };
            push_text(params, id);
            return Ok(Some("(a.asset_id = ?)".into()));
        }
        "collection.id" => match p.op {
            QueryPredicateOp::Has => {
                let Some(cid) = p.value.as_str() else {
                    return Ok(None);
                };
                push_text(params, space_id);
                push_text(params, cid);
                return Ok(Some(
                    "EXISTS (SELECT 1 FROM collection_members cm \
                     JOIN collections c ON c.collection_id = cm.collection_id \
                     WHERE cm.asset_id = a.asset_id AND c.space_id = ? AND cm.collection_id = ? AND cm.present = 1)"
                        .into(),
                ));
            }
            QueryPredicateOp::HasAll => {
                let Some(arr) = p.value.as_array() else {
                    return Ok(None);
                };
                let mut clauses = Vec::with_capacity(arr.len());
                for v in arr {
                    let Some(cid) = v.as_str() else {
                        return Ok(None);
                    };
                    push_text(params, space_id);
                    push_text(params, cid);
                    clauses.push(
                        "EXISTS (SELECT 1 FROM collection_members cm \
                         JOIN collections c ON c.collection_id = cm.collection_id \
                         WHERE cm.asset_id = a.asset_id AND c.space_id = ? AND cm.collection_id = ? AND cm.present = 1)",
                    );
                }
                return Ok(Some(if clauses.is_empty() {
                    "1".into()
                } else {
                    format!("({})", clauses.join(" AND "))
                }));
            }
            _ => return Ok(Some("NULL".into())),
        },
        "label.id" => match p.op {
            QueryPredicateOp::Has => {
                let Some(lid) = p.value.as_str() else {
                    return Ok(None);
                };
                push_text(params, space_id);
                push_text(params, lid);
                return Ok(Some(
                    "EXISTS (SELECT 1 FROM asset_labels al \
                     JOIN labels l ON l.label_id = al.label_id \
                     WHERE al.asset_id = a.asset_id AND l.space_id = ? AND al.label_id = ? AND al.present = 1)"
                        .into(),
                ));
            }
            QueryPredicateOp::HasAll => {
                let Some(arr) = p.value.as_array() else {
                    return Ok(None);
                };
                let mut clauses = Vec::with_capacity(arr.len());
                for v in arr {
                    let Some(lid) = v.as_str() else {
                        return Ok(None);
                    };
                    push_text(params, space_id);
                    push_text(params, lid);
                    clauses.push(
                        "EXISTS (SELECT 1 FROM asset_labels al \
                         JOIN labels l ON l.label_id = al.label_id \
                         WHERE al.asset_id = a.asset_id AND l.space_id = ? AND al.label_id = ? AND al.present = 1)",
                    );
                }
                return Ok(Some(if clauses.is_empty() {
                    "1".into()
                } else {
                    format!("({})", clauses.join(" AND "))
                }));
            }
            _ => return Ok(Some("NULL".into())),
        },
        "core.kind" => match p.op {
            QueryPredicateOp::Eq | QueryPredicateOp::Has => {
                let Some(k) = p.value.as_str() else {
                    return Ok(None);
                };
                push_text(params, k);
                return Ok(Some("(a.kind = ?)".into()));
            }
            QueryPredicateOp::In => {
                let Some(arr) = p.value.as_array() else {
                    return Ok(None);
                };
                if arr.is_empty() {
                    return Ok(Some("0".into()));
                }
                let mut ph = Vec::with_capacity(arr.len());
                for v in arr {
                    let Some(s) = v.as_str() else {
                        return Ok(None);
                    };
                    push_text(params, s);
                    ph.push("?");
                }
                return Ok(Some(format!("(a.kind IN ({}))", ph.join(","))));
            }
            QueryPredicateOp::Exists => return Ok(Some("1".into())),
            QueryPredicateOp::IsUnknown => return Ok(Some("0".into())),
            _ => return Ok(None),
        },
        _ => {}
    }

    let is_single = f_single.get(&p.field).copied().unwrap_or(false);
    let fk = p.field.as_str();
    let has_clear = field_has_state(db, fk, "'manual_clear'")?;

    match p.op {
        QueryPredicateOp::Exists => {
            if has_clear {
                push_text(params, fk);
                push_text(params, fk);
                Ok(Some(
                    "(NOT EXISTS (SELECT 1 FROM facts fc WHERE fc.asset_id = a.asset_id AND fc.field_key = ? \
                        AND (fc.revision_id IS NULL OR fc.revision_id = a.current_rev_id) \
                        AND fc.override_state = 'manual_clear') \
                      AND EXISTS (SELECT 1 FROM facts f WHERE f.asset_id = a.asset_id AND f.field_key = ? \
                        AND (f.revision_id IS NULL OR f.revision_id = a.current_rev_id) \
                        AND f.override_state NOT IN ('rejected','manual_clear')))"
                        .into(),
                ))
            } else {
                push_text(params, fk);
                Ok(Some(
                    "EXISTS (SELECT 1 FROM facts f WHERE f.asset_id = a.asset_id AND f.field_key = ? \
                        AND (f.revision_id IS NULL OR f.revision_id = a.current_rev_id) \
                        AND f.override_state != 'rejected')"
                        .into(),
                ))
            }
        }
        QueryPredicateOp::IsUnknown => {
            if has_clear {
                push_text(params, fk);
                push_text(params, fk);
                Ok(Some(
                    "(EXISTS (SELECT 1 FROM facts fc WHERE fc.asset_id = a.asset_id AND fc.field_key = ? \
                        AND (fc.revision_id IS NULL OR fc.revision_id = a.current_rev_id) \
                        AND fc.override_state = 'manual_clear') \
                      OR NOT EXISTS (SELECT 1 FROM facts f WHERE f.asset_id = a.asset_id AND f.field_key = ? \
                        AND (f.revision_id IS NULL OR f.revision_id = a.current_rev_id) \
                        AND f.override_state NOT IN ('rejected','manual_clear')))"
                        .into(),
                ))
            } else {
                push_text(params, fk);
                Ok(Some(
                    "NOT EXISTS (SELECT 1 FROM facts f WHERE f.asset_id = a.asset_id AND f.field_key = ? \
                        AND (f.revision_id IS NULL OR f.revision_id = a.current_rev_id) \
                        AND f.override_state != 'rejected')"
                        .into(),
                ))
            }
        }
        QueryPredicateOp::Eq | QueryPredicateOp::Has => {
            let Some(needle) = canonical_primitive_json(&p.value) else {
                return Ok(None);
            };
            if is_single {
                push_text(params, needle);
                let win = single_winner_value_sql(fk, has_clear, params);
                Ok(Some(format!(
                    "(SELECT CASE WHEN v IS NULL THEN NULL ELSE (v = ?) END FROM (SELECT {w} AS v))",
                    w = win
                )))
            } else {
                if has_clear {
                    push_text(params, fk);
                }
                push_text(params, fk);
                push_text(params, fk);
                push_text(params, needle);
                let clear_cond = if has_clear {
                    "EXISTS (SELECT 1 FROM facts fc WHERE fc.asset_id = a.asset_id AND fc.field_key = ? \
                        AND (fc.revision_id IS NULL OR fc.revision_id = a.current_rev_id) \
                        AND fc.override_state = 'manual_clear') OR "
                } else {
                    ""
                };
                Ok(Some(format!(
                    "(CASE WHEN ({cc}NOT EXISTS (SELECT 1 FROM facts fe WHERE fe.asset_id = a.asset_id AND fe.field_key = ? \
                        AND (fe.revision_id IS NULL OR fe.revision_id = a.current_rev_id) \
                        AND fe.override_state NOT IN ('rejected','manual_clear'))) \
                      THEN NULL \
                      ELSE EXISTS (SELECT 1 FROM facts fm WHERE fm.asset_id = a.asset_id AND fm.field_key = ? \
                        AND (fm.revision_id IS NULL OR fm.revision_id = a.current_rev_id) \
                        AND fm.override_state NOT IN ('rejected','manual_clear') \
                        AND fm.value_json = ?) END)",
                    cc = clear_cond
                )))
            }
        }
        QueryPredicateOp::In => {
            let Some(arr) = p.value.as_array() else {
                return Ok(None);
            };
            if arr.is_empty() {
                return Ok(Some("0".into()));
            }
            let mut needles = Vec::with_capacity(arr.len());
            for v in arr {
                let Some(s) = canonical_primitive_json(v) else {
                    return Ok(None);
                };
                needles.push(s);
            }
            let ph = std::iter::repeat("?").take(needles.len()).collect::<Vec<_>>().join(",");
            if is_single {
                for n in needles {
                    push_text(params, n);
                }
                let win = single_winner_value_sql(fk, has_clear, params);
                Ok(Some(format!(
                    "(SELECT CASE WHEN v IS NULL THEN NULL ELSE (v IN ({ph})) END FROM (SELECT {w} AS v))",
                    w = win,
                    ph = ph
                )))
            } else {
                if has_clear {
                    push_text(params, fk);
                }
                push_text(params, fk);
                push_text(params, fk);
                for n in needles {
                    push_text(params, n);
                }
                let clear_cond = if has_clear {
                    "EXISTS (SELECT 1 FROM facts fc WHERE fc.asset_id = a.asset_id AND fc.field_key = ? \
                        AND (fc.revision_id IS NULL OR fc.revision_id = a.current_rev_id) \
                        AND fc.override_state = 'manual_clear') OR "
                } else {
                    ""
                };
                Ok(Some(format!(
                    "(CASE WHEN ({cc}NOT EXISTS (SELECT 1 FROM facts fe WHERE fe.asset_id = a.asset_id AND fe.field_key = ? \
                        AND (fe.revision_id IS NULL OR fe.revision_id = a.current_rev_id) \
                        AND fe.override_state NOT IN ('rejected','manual_clear'))) \
                      THEN NULL \
                      ELSE EXISTS (SELECT 1 FROM facts fm WHERE fm.asset_id = a.asset_id AND fm.field_key = ? \
                        AND (fm.revision_id IS NULL OR fm.revision_id = a.current_rev_id) \
                        AND fm.override_state NOT IN ('rejected','manual_clear') \
                        AND fm.value_json IN ({ph})) END)",
                    cc = clear_cond,
                    ph = ph
                )))
            }
        }
        QueryPredicateOp::CalendarYear => {
            let Some(year) = p.value.as_i64() else {
                return Ok(None);
            };
            let off = tz.local_minus_utc();
            if is_single {
                let mod_str = format!("{:+} seconds", off);
                push_text(params, mod_str.clone());
                push_int(params, year);
                push_text(params, mod_str);
                push_int(params, year);
                push_int(params, year);
                let win = single_winner_value_sql(fk, has_clear, params);
                Ok(Some(format!(
                    "(SELECT CASE \
                        WHEN v IS NULL THEN NULL \
                        WHEN typeof(json_extract(v, '$')) = 'integer' \
                          THEN COALESCE(CAST(strftime('%Y', json_extract(v, '$') / 1000.0, 'unixepoch', ?) AS INTEGER) = ?, 0) \
                        WHEN typeof(json_extract(v, '$')) = 'text' AND instr(json_extract(v, '$'), 'T') > 0 \
                          THEN COALESCE(CAST(strftime('%Y', json_extract(v, '$'), ?) AS INTEGER) = ?, 0) \
                        WHEN typeof(json_extract(v, '$')) = 'text' AND length(json_extract(v, '$')) >= 4 \
                          THEN COALESCE(CAST(substr(json_extract(v, '$'), 1, 4) AS INTEGER) = ?, 0) \
                        ELSE 0 END \
                      FROM (SELECT {w} AS v))",
                    w = win
                )))
            } else {
                if has_clear {
                    push_text(params, fk);
                }
                push_text(params, fk);
                push_text(params, fk);
                let ye = year_from_winner_sql(off, params, |_| "fm.value_json".to_string());
                push_int(params, year);
                let clear_cond = if has_clear {
                    "EXISTS (SELECT 1 FROM facts fc WHERE fc.asset_id = a.asset_id AND fc.field_key = ? \
                        AND (fc.revision_id IS NULL OR fc.revision_id = a.current_rev_id) \
                        AND fc.override_state = 'manual_clear') OR "
                } else {
                    ""
                };
                Ok(Some(format!(
                    "(CASE WHEN ({cc}NOT EXISTS (SELECT 1 FROM facts fe WHERE fe.asset_id = a.asset_id AND fe.field_key = ? \
                        AND (fe.revision_id IS NULL OR fe.revision_id = a.current_rev_id) \
                        AND fe.override_state NOT IN ('rejected','manual_clear'))) \
                      THEN NULL \
                      ELSE EXISTS (SELECT 1 FROM facts fm WHERE fm.asset_id = a.asset_id AND fm.field_key = ? \
                        AND (fm.revision_id IS NULL OR fm.revision_id = a.current_rev_id) \
                        AND fm.override_state NOT IN ('rejected','manual_clear') \
                        AND ({ye}) = ?) END)",
                    cc = clear_cond,
                    ye = ye
                )))
            }
        }
        _ => Ok(None),
    }
}

/// Optimize top-level positive `photo.place`/`person.id`/`doc.*` `Eq`/`Has` AND clauses
/// by adding an indexed `a.asset_id IN (SELECT asset_id FROM facts WHERE field_key=? AND value_json=?)`
/// prefilter so SQLite enters `idx_facts_field_val_cov` directly instead of scanning all 200k assets.
/// Note: assumes canonical Core-written `value_json` formatting without extra whitespace.
fn collect_positive_index_hints(
    node: &QueryNode,
    params: &mut Vec<SqlValue>,
    out_clauses: &mut Vec<String>,
) {
    let preds: Vec<&QueryPredicate> = match node {
        QueryNode::Predicate(p) => vec![p],
        QueryNode::All(cs) => cs
            .iter()
            .filter_map(|c| match c {
                QueryNode::Predicate(p) => Some(p),
                _ => None,
            })
            .collect(),
        _ => return,
    };
    for p in preds {
        if matches!(p.field.as_str(), "core.kind" | "collection.id" | "label.id" | "asset_id")
            || p.op == QueryPredicateOp::Text
        {
            continue;
        }
        match p.op {
            QueryPredicateOp::Eq | QueryPredicateOp::Has => {
                if let Some(needle) = canonical_primitive_json(&p.value) {
                    push_text(params, p.field.as_str());
                    push_text(params, needle);
                    out_clauses.push(
                        "a.asset_id IN (SELECT fh.asset_id FROM facts fh \
                         WHERE fh.field_key = ? AND fh.override_state != 'rejected' \
                         AND fh.override_state != 'manual_clear' AND fh.value_json = ?)"
                            .into(),
                    );
                }
            }
            _ => {}
        }
    }
}

fn timestamp_ms_from_winner_sql(win_expr: &str) -> String {
    // Matches `extract_timestamp_ms` in lib.rs so integer epoch ms (including differing digit lengths),
    // {"utc_ms": i64}, RFC3339 strings, and YYYY-MM-DD dates all sort chronologically as INTEGER ms.
    // Note: use `json_type()` (not `typeof(json_extract())`) because SQLite returns JSON objects as TEXT.
    format!(
        "(SELECT CASE \
          WHEN v IS NULL THEN NULL \
          WHEN json_type(v, '$') = 'integer' \
            THEN CAST(json_extract(v, '$') AS INTEGER) \
          WHEN json_type(v, '$') = 'object' \
            AND json_type(v, '$.utc_ms') = 'integer' \
            THEN CAST(json_extract(v, '$.utc_ms') AS INTEGER) \
          WHEN json_type(v, '$') = 'text' \
            AND (instr(json_extract(v, '$'), 'T') > 0 OR length(json_extract(v, '$')) = 10) \
            THEN CAST(round((julianday(json_extract(v, '$')) - 2440587.5) * 86400000.0) AS INTEGER) \
          ELSE NULL END FROM (SELECT {w} AS v))",
        w = win_expr
    )
}

fn compile_order_sql(
    order: &[(String, String)],
    params: &mut Vec<SqlValue>,
    join_when_out: &mut bool,
) -> Option<String> {
    let mut parts = Vec::with_capacity(order.len() + 1);
    for (field, dir) in order {
        let dir_sql = if dir == "desc" { "DESC" } else { "ASC" };
        match field.as_str() {
            "asset_id" => parts.push(format!("a.asset_id {}", dir_sql)),
            "changed_seq" => parts.push(format!("a.changed_seq {}", dir_sql)),
            "created_seq" => parts.push(format!("a.created_seq {}", dir_sql)),
            "display_name" => parts.push(format!("a.display_name {}", dir_sql)),
            "core.when" => {
                // Rust's Option<i64>::cmp sorts None < Some(_), so ASC puts NULL first, DESC puts NULL last.
                *join_when_out = true;
                let expr = if dir == "desc" {
                    "CASE WHEN when_sort IS NULL THEN 1 ELSE 0 END ASC, when_sort DESC"
                } else {
                    "CASE WHEN when_sort IS NULL THEN 0 ELSE 1 END ASC, when_sort ASC"
                };
                parts.push(expr.to_string());
                let _ = params;
            }
            _ => return None,
        }
    }
    parts.push("a.asset_id ASC".into());
    Some(parts.join(", "))
}

/// Execute `query_assets` fully inside SQLite when AST & sort order are SQL-compilable.
/// Returns `Ok(None)` to fall back cleanly to Rust `eval_node`.
pub(crate) fn try_query_assets_sql(
    db: &CatalogDb,
    space_id: &str,
    ast: &QueryAst,
    tz: FixedOffset,
    offset: usize,
    limit: usize,
) -> PfsResult<Option<(Vec<AssetSummary>, bool)>> {
    let f_single = load_field_cardinality(db)?;
    let mut params: Vec<SqlValue> = Vec::new();
    let mut join_when = false;

    // Pre-validate order compiles before building full SQL.
    let mut order_params = Vec::new();
    let Some(order_expr) = compile_order_sql(&ast.order, &mut order_params, &mut join_when) else {
        return Ok(None);
    };

    // Place `core.when` join subquery params first if needed (only when ordering by `core.when`).
    let select_when_col = if join_when {
        let has_when_clear = field_has_state(db, "core.when", "'manual_clear'")?;
        let win = single_winner_value_sql("core.when", has_when_clear, &mut params);
        let ts_ms = timestamp_ms_from_winner_sql(&win);
        format!(", {} AS when_sort", ts_ms)
    } else {
        String::new()
    };

    push_text(&mut params, space_id);
    let mut where_parts = vec![
        "a.space_id = ?".to_string(),
        "a.lifecycle = 'active'".to_string(),
        scope_sql(ast.scope).to_string(),
    ];

    // Add positive index hints (covering index on `facts`) BEFORE general 3-valued expression
    // so SQLite selects the narrowest B-tree driving table immediately.
    collect_positive_index_hints(&ast.filter, &mut params, &mut where_parts);

    let Some(filter_sql) = compile_node(db, &ast.filter, space_id, tz, &f_single, &mut params)? else {
        return Ok(None);
    };
    where_parts.push(filter_sql);
    params.extend(order_params);
    push_int(&mut params, (limit + 1) as i64);
    push_int(&mut params, offset as i64);

    let sql = format!(
        "SELECT a.asset_id, a.space_id, a.kind, a.lifecycle, a.display_name, a.current_rev_id, a.created_seq, a.changed_seq{sw} \
         FROM assets a \
         WHERE {w} \
         ORDER BY {ord} \
         LIMIT ? OFFSET ?",
        sw = select_when_col,
        w = where_parts.join(" AND "),
        ord = order_expr,
    );

    let mut stmt = db.conn().prepare(&sql).map_err(map_sql_err)?;
    let mut rows_out = Vec::with_capacity(limit + 1);
    let mut rows = stmt.query(params_from_iter(params.iter())).map_err(map_sql_err)?;
    while let Some(r) = rows.next().map_err(map_sql_err)? {
        rows_out.push(AssetSummary {
            asset_id: r.get(0).map_err(map_sql_err)?,
            space_id: r.get(1).map_err(map_sql_err)?,
            kind: r.get(2).map_err(map_sql_err)?,
            lifecycle: r.get(3).map_err(map_sql_err)?,
            display_name: r.get(4).map_err(map_sql_err)?,
            current_rev_id: r.get(5).map_err(map_sql_err)?,
            created_seq: r.get(6).map_err(map_sql_err)?,
            changed_seq: r.get(7).map_err(map_sql_err)?,
            matched_fields: vec!["core.kind".into()],
        });
    }

    let has_more = rows_out.len() > limit;
    if has_more {
        rows_out.truncate(limit);
    }
    batch_populate_matched_fields(db, &mut rows_out)?;
    Ok(Some((rows_out, has_more)))
}

/// Populate `matched_fields` for a page slice in ONE batched SQL query (eliminating N+1),
/// strictly scoped to `current_rev_id` and excluding fields cleared by `'manual_clear'`.
pub(crate) fn batch_populate_matched_fields(
    db: &CatalogDb,
    items: &mut [AssetSummary],
) -> PfsResult<()> {
    if items.is_empty() {
        return Ok(());
    }
    let mut sets: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for it in items.iter() {
        let mut s = BTreeSet::new();
        s.insert("core.kind".into());
        sets.insert(it.asset_id.clone(), s);
    }
    for chunk in items.chunks(400) {
        let ph = std::iter::repeat("?").take(chunk.len()).collect::<Vec<_>>().join(",");
        let sql = format!(
            "SELECT DISTINCT f.asset_id, f.field_key \
             FROM facts f \
             JOIN assets a ON a.asset_id = f.asset_id \
             WHERE f.asset_id IN ({}) \
               AND (f.revision_id IS NULL OR f.revision_id = a.current_rev_id) \
               AND f.override_state NOT IN ('manual_clear','rejected') \
               AND NOT EXISTS ( \
                 SELECT 1 FROM facts fc \
                 WHERE fc.asset_id = f.asset_id \
                   AND fc.field_key = f.field_key \
                   AND (fc.revision_id IS NULL OR fc.revision_id = a.current_rev_id) \
                   AND fc.override_state = 'manual_clear' \
               )",
            ph
        );
        let mut stmt = db.conn().prepare(&sql).map_err(map_sql_err)?;
        let rows = stmt
            .query_map(params_from_iter(chunk.iter().map(|i| i.asset_id.as_str())), |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
            })
            .map_err(map_sql_err)?;
        for row in rows {
            let (aid, fk) = row.map_err(map_sql_err)?;
            if let Some(s) = sets.get_mut(&aid) {
                s.insert(fk);
            }
        }
    }
    for it in items.iter_mut() {
        if let Some(s) = sets.remove(&it.asset_id) {
            it.matched_fields = s.into_iter().collect();
        }
    }
    Ok(())
}

/// Execute `compute_facets` directly in SQL (`GROUP BY`) when AST is SQL-compilable.
/// Returns `Ok(None)` to fall back cleanly to Rust `eval_node`.
pub(crate) fn try_compute_facets_sql(
    db: &CatalogDb,
    space_id: &str,
    ast: &QueryAst,
    dimension: &str,
    tz: FixedOffset,
    page_size: usize,
) -> PfsResult<Option<(Vec<Bucket>, bool)>> {
    if matches!(dimension, "collection.id" | "label.id" | "core.month") {
        return Ok(None);
    }
    let f_single = load_field_cardinality(db)?;
    let mut params: Vec<SqlValue> = Vec::new();
    push_text(&mut params, space_id);
    let mut where_parts = vec![
        "a.space_id = ?".to_string(),
        "a.lifecycle = 'active'".to_string(),
        scope_sql(ast.scope).to_string(),
    ];
    collect_positive_index_hints(&ast.filter, &mut params, &mut where_parts);
    let Some(filter_sql) = compile_node(db, &ast.filter, space_id, tz, &f_single, &mut params)? else {
        return Ok(None);
    };
    where_parts.push(filter_sql);
    let where_sql = where_parts.join(" AND ");

    let mut buckets: Vec<Bucket> = Vec::new();
    if dimension == "core.kind" {
        let sql = format!(
            "SELECT a.kind, COUNT(*) FROM assets a WHERE {} GROUP BY a.kind",
            where_sql
        );
        let mut stmt = db.conn().prepare(&sql).map_err(map_sql_err)?;
        let rows = stmt
            .query_map(params_from_iter(params.iter()), |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)? as usize))
            })
            .map_err(map_sql_err)?;
        for row in rows {
            let (val, count) = row.map_err(map_sql_err)?;
            buckets.push(Bucket {
                dimension: dimension.to_string(),
                bucket_id: val.clone(),
                label: val,
                count,
                is_unknown: false,
            });
        }
    } else if dimension == "core.year" {
        let is_single = f_single.get("core.when").copied().unwrap_or(true);
        if !is_single {
            return Ok(None);
        }
        let has_clear = field_has_state(db, "core.when", "'manual_clear'")?;
        let mut qparams = Vec::new();
        let yexpr = year_from_winner_sql(tz.local_minus_utc(), &mut qparams, |p| {
            single_winner_value_sql("core.when", has_clear, p)
        });
        qparams.extend(params);
        let sql = format!(
            "SELECT {ye} AS bval, COUNT(*) FROM assets a WHERE {w} GROUP BY bval",
            ye = yexpr,
            w = where_sql
        );
        let mut stmt = db.conn().prepare(&sql).map_err(map_sql_err)?;
        let rows = stmt
            .query_map(params_from_iter(qparams.iter()), |r| {
                Ok((r.get::<_, Option<i64>>(0)?, r.get::<_, i64>(1)? as usize))
            })
            .map_err(map_sql_err)?;
        for row in rows {
            let (val, count) = row.map_err(map_sql_err)?;
            match val {
                Some(y) => {
                    let s = y.to_string();
                    buckets.push(Bucket {
                        dimension: dimension.to_string(),
                        bucket_id: s.clone(),
                        label: s,
                        count,
                        is_unknown: false,
                    });
                }
                None => buckets.push(Bucket {
                    dimension: dimension.to_string(),
                    bucket_id: "__unknown__".into(),
                    label: "未知".into(),
                    count,
                    is_unknown: true,
                }),
            }
        }
    } else {
        let is_single = f_single.get(dimension).copied().unwrap_or(false);
        let has_clear = field_has_state(db, dimension, "'manual_clear'")?;
        if is_single {
            let mut qparams = Vec::new();
            let win = single_winner_value_sql(dimension, has_clear, &mut qparams);
            qparams.extend(params);
            let sql = format!(
                "SELECT {win} AS bval, COUNT(*) FROM assets a WHERE {w} GROUP BY bval",
                win = win,
                w = where_sql
            );
            let mut stmt = db.conn().prepare(&sql).map_err(map_sql_err)?;
            let rows = stmt
                .query_map(params_from_iter(qparams.iter()), |r| {
                    Ok((r.get::<_, Option<String>>(0)?, r.get::<_, i64>(1)? as usize))
                })
                .map_err(map_sql_err)?;
            for row in rows {
                let (raw_opt, count) = row.map_err(map_sql_err)?;
                match raw_opt {
                    Some(raw_json) => {
                        let label = json_display_label(&raw_json);
                        buckets.push(Bucket {
                            dimension: dimension.to_string(),
                            bucket_id: label.clone(),
                            label,
                            count,
                            is_unknown: false,
                        });
                    }
                    None => buckets.push(Bucket {
                        dimension: dimension.to_string(),
                        bucket_id: "__unknown__".into(),
                        label: "未知".into(),
                        count,
                        is_unknown: true,
                    }),
                }
            }
        } else {
            // Multi-valued fact dimension: exact distinct asset count per value + unknown bucket.
            let mut cparams = params.clone();
            let total_matched: usize = db
                .conn()
                .query_row(
                    &format!("SELECT COUNT(*) FROM assets a WHERE {}", where_sql),
                    params_from_iter(cparams.iter()),
                    |r| r.get::<_, i64>(0),
                )
                .map_err(map_sql_err)? as usize;

            // Count distinct matched assets with >= 1 effective value for this dimension.
            let clear_cond = if has_clear {
                push_text(&mut cparams, dimension);
                "AND NOT EXISTS (SELECT 1 FROM facts fc WHERE fc.asset_id = a.asset_id AND fc.field_key = ? \
                   AND (fc.revision_id IS NULL OR fc.revision_id = a.current_rev_id) \
                   AND fc.override_state = 'manual_clear') "
            } else {
                ""
            };
            push_text(&mut cparams, dimension);
            let known_assets: usize = db
                .conn()
                .query_row(
                    &format!(
                        "SELECT COUNT(*) FROM assets a WHERE {} {} \
                         AND EXISTS (SELECT 1 FROM facts fe WHERE fe.asset_id = a.asset_id AND fe.field_key = ? \
                           AND (fe.revision_id IS NULL OR fe.revision_id = a.current_rev_id) \
                           AND fe.override_state NOT IN ('rejected','manual_clear'))",
                        where_sql, clear_cond
                    ),
                    params_from_iter(cparams.iter()),
                    |r| r.get::<_, i64>(0),
                )
                .map_err(map_sql_err)? as usize;

            // NOTE: left-to-right SQL order: JOIN `fm.field_key = ?` BEFORE `WHERE {w}`, then optional `fc.field_key = ?`.
            let mut gparams = Vec::with_capacity(params.len() + 2);
            push_text(&mut gparams, dimension);
            gparams.extend(params);
            let clear_where = if has_clear {
                push_text(&mut gparams, dimension);
                " AND NOT EXISTS (SELECT 1 FROM facts fc WHERE fc.asset_id = a.asset_id AND fc.field_key = ? \
                   AND (fc.revision_id IS NULL OR fc.revision_id = a.current_rev_id) \
                   AND fc.override_state = 'manual_clear')"
            } else {
                ""
            };
            let sql = format!(
                "SELECT fm.value_json, COUNT(DISTINCT a.asset_id) \
                 FROM assets a \
                 JOIN facts fm ON fm.asset_id = a.asset_id \
                              AND fm.field_key = ? \
                              AND (fm.revision_id IS NULL OR fm.revision_id = a.current_rev_id) \
                              AND fm.override_state NOT IN ('rejected','manual_clear') \
                 WHERE {w}{cw} \
                 GROUP BY fm.value_json",
                w = where_sql,
                cw = clear_where,
            );
            let mut stmt = db.conn().prepare(&sql).map_err(map_sql_err)?;
            let rows = stmt
                .query_map(params_from_iter(gparams.iter()), |r| {
                    Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)? as usize))
                })
                .map_err(map_sql_err)?;
            for row in rows {
                let (raw_json, count) = row.map_err(map_sql_err)?;
                let label = json_display_label(&raw_json);
                buckets.push(Bucket {
                    dimension: dimension.to_string(),
                    bucket_id: label.clone(),
                    label,
                    count,
                    is_unknown: false,
                });
            }
            if total_matched > known_assets {
                buckets.push(Bucket {
                    dimension: dimension.to_string(),
                    bucket_id: "__unknown__".into(),
                    label: "未知".into(),
                    count: total_matched - known_assets,
                    is_unknown: true,
                });
            }
        }
    }

    buckets.sort_by(|a, b| {
        a.is_unknown
            .cmp(&b.is_unknown)
            .then_with(|| b.count.cmp(&a.count))
            .then_with(|| a.bucket_id.cmp(&b.bucket_id))
    });
    let limit = page_size.clamp(1, MAX_PAGE_SIZE);
    let truncated = buckets.len() > limit;
    buckets.truncate(limit);
    Ok(Some((buckets, truncated)))
}

fn json_display_label(raw_json: &str) -> String {
    match serde_json::from_str::<Value>(raw_json) {
        Ok(Value::String(s)) => s,
        Ok(other) => other.to_string(),
        Err(_) => raw_json.to_string(),
    }
}
