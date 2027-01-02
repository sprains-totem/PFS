use crate::canonical::{canonical_json, sha256_hex};
use crate::error::{ErrorCode, PfsError, PfsResult};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeSet;

pub const MAX_AST_DEPTH: usize = 8;
pub const MAX_AST_LEAVES: usize = 64;
pub const MAX_SET_ITEMS: usize = 256;
pub const MAX_PAGE_SIZE: usize = 100;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QueryScope {
    Local,
    Managed,
    All,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CalendarMode {
    FixedZone,
    Utc,
    LocalWall,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CalendarSpec {
    pub mode: CalendarMode,
    pub zone: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QueryPredicateOp {
    Eq,
    In,
    Has,
    HasAll,
    Range,
    Exists,
    IsUnknown,
    Prefix,
    Text,
    CalendarYear,
    RelativePeriod,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QueryPredicate {
    pub field: String,
    pub op: QueryPredicateOp,
    #[serde(default)]
    pub value: Value,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QueryNode {
    All(Vec<QueryNode>),
    Any(Vec<QueryNode>),
    Not(Box<QueryNode>),
    #[serde(untagged)]
    Predicate(QueryPredicate),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QueryAst {
    pub schema: u32,
    pub scope: QueryScope,
    #[serde(rename = "where")]
    pub filter: QueryNode,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub calendar: Option<CalendarSpec>,
    #[serde(default)]
    pub group_by: Vec<String>,
    #[serde(default)]
    pub order: Vec<(String, String)>,
}

impl QueryAst {
    /// Deterministic cache key over normalized conjunctions (`filter_hash`, §5.1).
    pub fn filter_hash(&self) -> String {
        let normalized = normalize_node(&self.filter);
        sha256_hex(
            canonical_json(&serde_json::json!({
                "schema": self.schema,
                "scope": self.scope,
                "where": normalized,
                "calendar": self.calendar,
            }))
            .as_bytes(),
        )
    }
}

fn normalize_node(node: &QueryNode) -> Value {
    match node {
        QueryNode::All(children) => {
            let items: BTreeSet<String> = children
                .iter()
                .map(|c| canonical_json(&normalize_node(c)))
                .collect();
            serde_json::json!({"all": items.into_iter().map(|s| serde_json::from_str::<Value>(&s).unwrap()).collect::<Vec<_>>()})
        }
        QueryNode::Any(children) => {
            let items: BTreeSet<String> = children
                .iter()
                .map(|c| canonical_json(&normalize_node(c)))
                .collect();
            serde_json::json!({"any": items.into_iter().map(|s| serde_json::from_str::<Value>(&s).unwrap()).collect::<Vec<_>>()})
        }
        QueryNode::Not(inner) => serde_json::json!({"not": normalize_node(inner)}),
        QueryNode::Predicate(p) => {
            let norm_val = if matches!(p.op, QueryPredicateOp::In | QueryPredicateOp::HasAll) {
                if let Some(arr) = p.value.as_array() {
                    let dedup: BTreeSet<String> = arr.iter().map(canonical_json).collect();
                    Value::Array(
                        dedup
                            .into_iter()
                            .map(|s| serde_json::from_str::<Value>(&s).unwrap())
                            .collect(),
                    )
                } else {
                    p.value.clone()
                }
            } else {
                p.value.clone()
            };
            serde_json::json!({
                "field": p.field,
                "op": p.op,
                "value": norm_val,
            })
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FacetDimension {
    pub field: String,
    pub label: String,
}

fn is_allowed_synthetic_field(field: &str) -> bool {
    matches!(
        field,
        "asset_id" | "changed_seq" | "created_seq" | "display_name" | "core.year" | "local.path"
    )
}

/// Validate AST limits, schema version, and disallowed constructs (§5.1).
pub fn validate_query_ast(ast: &QueryAst, known_fields: Option<&BTreeSet<String>>) -> PfsResult<()> {
    if ast.schema != 1 {
        return Err(PfsError::new(
            ErrorCode::RuleUnavailable,
            format!("unsupported query schema version {}", ast.schema),
            "Keep rule unmodified until a compatible client version is available.",
        ));
    }
    let mut leaves = 0usize;
    validate_node(&ast.filter, ast.scope, 1, &mut leaves, known_fields)?;
    for (field, dir) in &ast.order {
        if dir != "asc" && dir != "desc" {
            return Err(PfsError::invalid(format!("invalid sort direction '{}'", dir)));
        }
        if field.starts_with("local.") && ast.scope == QueryScope::Managed {
            return Err(PfsError::new(
                ErrorCode::RuleUnavailable,
                "managed query cannot order by device-private path",
                "Use core.when, asset_id, or another synced field.",
            ));
        }
        if let Some(fields) = known_fields {
            if !field.starts_with("custom.")
                && !is_allowed_synthetic_field(field)
                && !fields.contains(field)
            {
                return Err(PfsError::new(
                    ErrorCode::RuleUnavailable,
                    format!("unknown sort field '{}'", field),
                    "Use a registered field or supported synthetic sort key.",
                ));
            }
        }
    }
    for dim in &ast.group_by {
        if dim.starts_with("local.") && ast.scope == QueryScope::Managed {
            return Err(PfsError::new(
                ErrorCode::RuleUnavailable,
                "managed query cannot group by device-private field",
                "Use synced fields only for managed queries.",
            ));
        }
        if let Some(fields) = known_fields {
            if !dim.starts_with("custom.")
                && !is_allowed_synthetic_field(dim)
                && !fields.contains(dim)
            {
                return Err(PfsError::new(
                    ErrorCode::RuleUnavailable,
                    format!("unknown group_by dimension '{}'", dim),
                    "Use a registered field or supported facet dimension.",
                ));
            }
        }
    }
    Ok(())
}

fn validate_node(
    node: &QueryNode,
    scope: QueryScope,
    depth: usize,
    leaves: &mut usize,
    known_fields: Option<&BTreeSet<String>>,
) -> PfsResult<()> {
    if depth > MAX_AST_DEPTH {
        return Err(PfsError::new(
            ErrorCode::RuleUnavailable,
            format!("query nesting exceeds max depth {}", MAX_AST_DEPTH),
            "Simplify the filter rule.",
        ));
    }
    match node {
        QueryNode::All(children) | QueryNode::Any(children) => {
            if children.is_empty() {
                return Err(PfsError::invalid("all/any node cannot be empty"));
            }
            for child in children {
                validate_node(child, scope, depth + 1, leaves, known_fields)?;
            }
            Ok(())
        }
        QueryNode::Not(inner) => validate_node(inner, scope, depth + 1, leaves, known_fields),
        QueryNode::Predicate(p) => {
            *leaves += 1;
            if *leaves > MAX_AST_LEAVES {
                return Err(PfsError::new(
                    ErrorCode::RuleUnavailable,
                    format!("query exceeds max leaf count {}", MAX_AST_LEAVES),
                    "Split the query or save a static collection.",
                ));
            }
            if p.field == "view.id" {
                return Err(PfsError::new(
                    ErrorCode::RuleUnavailable,
                    "recursive View references are disallowed in v1",
                    "Inline the target view rule instead.",
                ));
            }
            if scope == QueryScope::Managed && p.field.starts_with("local.") {
                return Err(PfsError::new(
                    ErrorCode::RuleUnavailable,
                    "managed query cannot filter on device-private local.* fields",
                    "Switch query scope to local or remove device-private predicates.",
                ));
            }
            if let Some(fields) = known_fields {
                if !p.field.starts_with("custom.")
                    && p.field != "asset_id"
                    && p.field != "local.path"
                    && !fields.contains(&p.field)
                {
                    return Err(PfsError::new(
                        ErrorCode::RuleUnavailable,
                        format!("unknown field '{}'", p.field),
                        "Do not widen rule automatically; preserve rule until field is registered.",
                    ));
                }
            }
            if let Some(arr) = p.value.as_array() {
                if arr.len() > MAX_SET_ITEMS {
                    return Err(PfsError::new(
                        ErrorCode::RuleUnavailable,
                        format!("predicate set size exceeds {}", MAX_SET_ITEMS),
                        "Reduce list size or use a collection.",
                    ));
                }
            }
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::naming::sanitize_filename;
    use crate::types::redact_log_text;

    #[test]
    fn tdd_query_ast_roundtrip_and_filter_hash_invariance() {
        let json = r#"{
          "schema": 1,
          "scope": "managed",
          "where": {"all": [
            {"field":"core.kind", "op":"in", "value":["video","image"]},
            {"field":"photo.place", "op":"has", "value":"place_hangzhou"}
          ]},
          "calendar": {"mode":"fixed_zone", "zone":"Asia/Shanghai"},
          "group_by":["core.month","core.kind"],
          "order":[["core.when","desc"],["asset_id","asc"]]
        }"#;
        let ast1: QueryAst = serde_json::from_str(json).unwrap();
        validate_query_ast(&ast1, None).unwrap();

        let json_perm = r#"{
          "schema": 1,
          "scope": "managed",
          "where": {"all": [
            {"field":"photo.place", "op":"has", "value":"place_hangzhou"},
            {"field":"core.kind", "op":"in", "value":["image","video","image"]}
          ]},
          "calendar": {"mode":"fixed_zone", "zone":"Asia/Shanghai"},
          "order":[["asset_id","asc"]]
        }"#;
        let ast2: QueryAst = serde_json::from_str(json_perm).unwrap();
        assert_eq!(ast1.filter_hash(), ast2.filter_hash());

        // Managed scope rejects local.* in filter, order, and group_by
        let bad_json = r#"{
          "schema": 1,
          "scope": "managed",
          "where": {"field":"local.path", "op":"prefix", "value":"/tmp"}
        }"#;
        let bad: QueryAst = serde_json::from_str(bad_json).unwrap();
        assert_eq!(validate_query_ast(&bad, None).unwrap_err().code, ErrorCode::RuleUnavailable);
    }

    #[test]
    fn naming_reserved_multidot_and_redact_utf8_safe() {
        assert_eq!(sanitize_filename("CON.tar.gz", 120), "_CON.tar.gz");
        assert!(sanitize_filename("abcdefg.verylongextensionname", 16).len() <= 16);

        let raw = "İİİ prefix Authorization: Bearer tok123, ok=1&X-Amz-Credential=akid%2F2026&X-Amz-Signature=sig999&safe=yes";
        let red = redact_log_text(raw);
        assert!(!red.contains("tok123"));
        assert!(!red.contains("akid"));
        assert!(!red.contains("sig999"));
        assert!(red.contains("safe=yes"));
        assert!(red.contains("İİİ prefix"));
    }
}
