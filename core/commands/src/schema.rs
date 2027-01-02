//! Command schema validation and v1 -> v2 normalization (TDD v2.5 §8.1, R02/R02a/R02b, D14).

use pfs_model::{
    canonical_json, compute_request_digest, normalize_name_key, validate_query_ast,
    OperationCommand, PfsError, PfsResult, QueryAst, COMMAND_SCHEMA_CURRENT,
    PAYLOAD_SCHEMA_CURRENT,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;

pub const COMMAND_SCHEMA_V1: u32 = 1;
pub const COMMAND_SCHEMA_V2: u32 = COMMAND_SCHEMA_CURRENT;
pub const PAYLOAD_SCHEMA_V2: u32 = PAYLOAD_SCHEMA_CURRENT;

/// Execution mode determining whether local commit produces a `committed_local`
/// terminal receipt or stays `pending_publish` awaiting the authoritative publisher.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CommandMode {
    LocalOnly,
    Synced,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ImportRelation {
    pub kind: String, // collection | label
    pub target_id: String,
}

/// Canonical import payload fields hashed into `request_digest` (D14).
/// Transient retry timestamps, temp paths, and upload session handles are excluded.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ImportSpec {
    pub import_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub asset_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rev_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blob_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub generation_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_entry_id: Option<String>,
    pub namespace_id: String,
    pub name: String,
    #[serde(default = "default_asset_kind")]
    pub kind: String,
    pub plain_sha256: String,
    pub size_bytes: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_ref: Option<String>,
    pub import_mode: String,
    #[serde(default)]
    pub relations: Vec<ImportRelation>,
}

fn default_asset_kind() -> String {
    "file".to_string()
}

/// Build a canonical v2 import command whose `op_id` equals `import_id` (D14).
pub fn build_import_command(
    space_id: impl Into<String>,
    actor_device: impl Into<String>,
    spec: &ImportSpec,
) -> PfsResult<OperationCommand> {
    if spec.import_id.trim().is_empty() {
        return Err(PfsError::invalid("import_id must not be empty"));
    }
    validate_sha256_hex(&spec.plain_sha256)?;
    validate_entry_name(&spec.name)?;
    let entity_id = spec
        .asset_id
        .clone()
        .unwrap_or_else(|| spec.import_id.clone());
    let payload = serde_json::to_value(spec).map_err(|e| PfsError::invalid(e.to_string()))?;
    Ok(OperationCommand {
        op_id: spec.import_id.clone(),
        space_id: space_id.into(),
        actor_device: actor_device.into(),
        command_schema: COMMAND_SCHEMA_V2,
        entity: "asset".to_string(),
        entity_id,
        kind: "asset.import".to_string(),
        base_rev: None,
        expected_name_rev: None,
        expected_parent_rev: None,
        payload_schema: PAYLOAD_SCHEMA_V2,
        payload,
    })
}

/// Validated, normalized command ready for preview, conflict checking, and atomic execution.
#[derive(Debug, Clone)]
pub struct ValidatedCommand {
    pub raw: OperationCommand,
    pub request_digest: String,
    pub request_json: String,
    pub payload_json: String,
    pub legacy_base_rev: Option<i64>,
    pub resolved_expected_name_rev: Option<i64>,
    pub resolved_expected_parent_rev: Option<i64>,
    pub normalized: NormalizedCommand,
}

#[derive(Debug, Clone)]
pub enum NormalizedCommand {
    EntryCreate {
        entry_id: String,
        parent_entry_id: Option<String>,
        asset_id: Option<String>,
        name: String,
        name_key: String,
        entry_kind: String,
        namespace_id: String,
        origin: String,
    },
    EntryRename {
        entry_id: String,
        name: String,
        name_key: String,
        expected_name_rev: i64,
        from_v1: bool,
    },
    EntryReparent {
        entry_id: String,
        parent_entry_id: String,
        expected_parent_rev: i64,
    },
    EntryUpdate {
        entry_id: String,
        name: String,
        name_key: String,
        parent_entry_id: String,
        expected_name_rev: i64,
        expected_parent_rev: i64,
    },
    PlacementUnlink {
        entry_id: String,
        expected_parent_rev: Option<i64>,
    },
    AssetDisplayName {
        asset_id: String,
        display_name: String,
    },
    AssetTrash {
        asset_id: String,
    },
    AssetRestore {
        asset_id: String,
    },
    AssetImport {
        spec: ImportSpec,
        name_key: String,
        resolved_asset_id: String,
        resolved_rev_id: String,
        resolved_entry_id: Option<String>,
    },
    RevisionCreate {
        asset_id: String,
        rev_id: String,
        blob_id: Option<String>,
        generation_id: Option<String>,
        parent_rev_id: Option<String>,
        created_by: String,
    },
    CollectionCreate {
        collection_id: String,
        name: String,
        kind: String,
    },
    MembershipSet {
        collection_id: String,
        asset_id: String,
        present: bool,
        expected_changed_seq: Option<i64>,
    },
    AssetLabelSet {
        asset_id: String,
        label_id: String,
        present: bool,
        expected_changed_seq: Option<i64>,
    },
    FactSet {
        fact_id: String,
        asset_id: String,
        revision_id: Option<String>,
        field_key: String,
        value_type: String,
        value_json: String,
        source: String,
        confidence: Option<f64>,
        override_state: String,
    },
    EntityLink {
        edge_id: String,
        src_type: String,
        src_id: String,
        predicate: String,
        dst_type: String,
        dst_id: String,
        provenance: String,
        status: String,
        version_ref: Option<String>,
    },
    ViewUpdateRule {
        view_id: String,
        name: Option<String>,
        query_ast_json: String,
        rule_rev: String,
        scope: Option<String>,
        mode: Option<String>,
    },
}

/// Validate command schema (strictly enforcing v1/v2 rules per §8.1 & R02a/R02b)
/// and produce canonical JSON + immutable `request_digest`.
pub fn validate_and_normalize(cmd: &OperationCommand) -> PfsResult<ValidatedCommand> {
    if cmd.op_id.trim().is_empty() {
        return Err(PfsError::invalid("op_id must not be empty"));
    }
    if cmd.space_id.trim().is_empty() {
        return Err(PfsError::invalid("space_id must not be empty"));
    }
    if cmd.actor_device.trim().is_empty() {
        return Err(PfsError::invalid("actor_device must not be empty"));
    }
    if cmd.entity_id.trim().is_empty() {
        return Err(PfsError::invalid("entity_id must not be empty"));
    }

    let (normalized, resolved_name_rev, resolved_parent_rev) = match cmd.command_schema {
        COMMAND_SCHEMA_V1 => normalize_v1(cmd)?,
        COMMAND_SCHEMA_V2 => normalize_v2(cmd)?,
        other => {
            return Err(PfsError::unsupported_schema(format!(
                "command_schema={} is not supported (supported: 1 for legacy entry.rename, 2 for current commands)",
                other
            ))
            .with_op_id(cmd.op_id.clone()));
        }
    };

    let request_digest = compute_request_digest(cmd);
    let request_json = canonical_json(cmd);
    let payload_json = canonical_json(&cmd.payload);

    Ok(ValidatedCommand {
        raw: cmd.clone(),
        request_digest,
        request_json,
        payload_json,
        legacy_base_rev: cmd.base_rev,
        resolved_expected_name_rev: resolved_name_rev,
        resolved_expected_parent_rev: resolved_parent_rev,
        normalized,
    })
}

fn normalize_v1(
    cmd: &OperationCommand,
) -> PfsResult<(NormalizedCommand, Option<i64>, Option<i64>)> {
    // R02a: v1 move / reparent / update MUST ALWAYS be rejected with UNSUPPORTED_COMMAND_SCHEMA.
    if cmd.entity == "entry"
        && matches!(
            cmd.kind.as_str(),
            "entry.move" | "entry.reparent" | "entry.update"
        )
    {
        return Err(PfsError::unsupported_schema(format!(
            "v1 '{}' is rejected because a single base_rev cannot disambiguate name_rev vs parent_rev",
            cmd.kind
        ))
        .with_op_id(cmd.op_id.clone()));
    }

    if cmd.entity == "entry" && cmd.kind == "entry.rename" {
        if cmd.expected_name_rev.is_some() || cmd.expected_parent_rev.is_some() {
            return Err(PfsError::invalid(
                "v1 entry.rename must supply only base_rev, not v2 expected_*_rev fields",
            )
            .with_op_id(cmd.op_id.clone()));
        }
        let base_rev = cmd.base_rev.ok_or_else(|| {
            PfsError::invalid("v1 entry.rename requires base_rev")
                .with_op_id(cmd.op_id.clone())
        })?;
        if base_rev < 0 {
            return Err(PfsError::invalid("base_rev must be a non-negative integer")
                .with_op_id(cmd.op_id.clone()));
        }
        if cmd.payload.get("parent_entry_id").is_some_and(|v| !v.is_null()) {
            return Err(PfsError::unsupported_schema(
                "v1 entry.rename cannot change parent_entry_id",
            )
            .with_op_id(cmd.op_id.clone()));
        }
        let name = required_str(&cmd.payload, "name", &cmd.op_id)?;
        validate_entry_name(&name)?;
        let name_key = normalize_name_key(&name);
        return Ok((
            NormalizedCommand::EntryRename {
                entry_id: cmd.entity_id.clone(),
                name,
                name_key,
                expected_name_rev: base_rev,
                from_v1: true,
            },
            Some(base_rev),
            None,
        ));
    }

    Err(PfsError::unsupported_schema(format!(
        "v1 command ({}, {}) is not supported; resubmit with command_schema=2",
        cmd.entity, cmd.kind
    ))
    .with_op_id(cmd.op_id.clone()))
}

fn normalize_v2(
    cmd: &OperationCommand,
) -> PfsResult<(NormalizedCommand, Option<i64>, Option<i64>)> {
    if cmd.payload_schema != PAYLOAD_SCHEMA_V2 {
        return Err(PfsError::unsupported_schema(format!(
            "payload_schema={} is not supported for command_schema=2 (expected 2)",
            cmd.payload_schema
        ))
        .with_op_id(cmd.op_id.clone()));
    }
    if cmd.base_rev.is_some() {
        return Err(PfsError::invalid(
            "command_schema=2 must not carry legacy base_rev",
        )
        .with_op_id(cmd.op_id.clone()));
    }

    match (cmd.entity.as_str(), cmd.kind.as_str()) {
        ("entry", "entry.rename") => {
            let expected_name_rev = cmd.expected_name_rev.ok_or_else(|| {
                PfsError::invalid("entry.rename requires expected_name_rev")
                    .with_op_id(cmd.op_id.clone())
            })?;
            if expected_name_rev < 0 {
                return Err(PfsError::invalid("expected_name_rev must be >= 0"));
            }
            if cmd.expected_parent_rev.is_some() {
                return Err(PfsError::invalid(
                    "entry.rename must not carry expected_parent_rev",
                )
                .with_op_id(cmd.op_id.clone()));
            }
            if cmd.payload.get("parent_entry_id").is_some_and(|v| !v.is_null()) {
                return Err(PfsError::invalid(
                    "entry.rename must not carry parent_entry_id in payload; use entry.update",
                )
                .with_op_id(cmd.op_id.clone()));
            }
            let name = required_str(&cmd.payload, "name", &cmd.op_id)?;
            validate_entry_name(&name)?;
            let name_key = normalize_name_key(&name);
            Ok((
                NormalizedCommand::EntryRename {
                    entry_id: cmd.entity_id.clone(),
                    name,
                    name_key,
                    expected_name_rev,
                    from_v1: false,
                },
                Some(expected_name_rev),
                None,
            ))
        }
        ("entry", "entry.reparent") => {
            let expected_parent_rev = cmd.expected_parent_rev.ok_or_else(|| {
                PfsError::invalid("entry.reparent requires expected_parent_rev")
                    .with_op_id(cmd.op_id.clone())
            })?;
            if expected_parent_rev < 0 {
                return Err(PfsError::invalid("expected_parent_rev must be >= 0"));
            }
            if cmd.expected_name_rev.is_some() {
                return Err(PfsError::invalid(
                    "entry.reparent must not carry expected_name_rev",
                )
                .with_op_id(cmd.op_id.clone()));
            }
            if cmd.payload.get("name").is_some_and(|v| !v.is_null()) {
                return Err(PfsError::invalid(
                    "entry.reparent must not carry name in payload; use entry.update",
                )
                .with_op_id(cmd.op_id.clone()));
            }
            let parent_entry_id = required_str(&cmd.payload, "parent_entry_id", &cmd.op_id)?;
            Ok((
                NormalizedCommand::EntryReparent {
                    entry_id: cmd.entity_id.clone(),
                    parent_entry_id,
                    expected_parent_rev,
                },
                None,
                Some(expected_parent_rev),
            ))
        }
        ("entry", "entry.update") => {
            let expected_name_rev = cmd.expected_name_rev.ok_or_else(|| {
                PfsError::invalid("entry.update requires both expected_name_rev and expected_parent_rev")
                    .with_op_id(cmd.op_id.clone())
            })?;
            let expected_parent_rev = cmd.expected_parent_rev.ok_or_else(|| {
                PfsError::invalid("entry.update requires both expected_name_rev and expected_parent_rev")
                    .with_op_id(cmd.op_id.clone())
            })?;
            if expected_name_rev < 0 || expected_parent_rev < 0 {
                return Err(PfsError::invalid(
                    "expected_name_rev and expected_parent_rev must be >= 0",
                ));
            }
            let name = required_str(&cmd.payload, "name", &cmd.op_id)?;
            validate_entry_name(&name)?;
            let parent_entry_id = required_str(&cmd.payload, "parent_entry_id", &cmd.op_id)?;
            let name_key = normalize_name_key(&name);
            Ok((
                NormalizedCommand::EntryUpdate {
                    entry_id: cmd.entity_id.clone(),
                    name,
                    name_key,
                    parent_entry_id,
                    expected_name_rev,
                    expected_parent_rev,
                },
                Some(expected_name_rev),
                Some(expected_parent_rev),
            ))
        }
        ("entry", "entry.move") => Err(PfsError::unsupported_schema(
            "entry.move is deprecated; use entry.reparent with expected_parent_rev",
        )
        .with_op_id(cmd.op_id.clone())),
        ("entry", "entry.create") => {
            let name = required_str(&cmd.payload, "name", &cmd.op_id)?;
            validate_entry_name(&name)?;
            let name_key = normalize_name_key(&name);
            let parent_entry_id = optional_str(&cmd.payload, "parent_entry_id");
            let asset_id = optional_str(&cmd.payload, "asset_id");
            let entry_kind = optional_str(&cmd.payload, "entry_kind")
                .unwrap_or_else(|| "file".to_string());
            let namespace_id = optional_str(&cmd.payload, "namespace_id")
                .unwrap_or_else(|| "managed".to_string());
            let origin = optional_str(&cmd.payload, "origin")
                .unwrap_or_else(|| "managed".to_string());
            if !matches!(origin.as_str(), "manual" | "observed" | "auto" | "managed") {
                return Err(PfsError::invalid(format!("invalid entry origin '{}'", origin)));
            }
            Ok((
                NormalizedCommand::EntryCreate {
                    entry_id: cmd.entity_id.clone(),
                    parent_entry_id,
                    asset_id,
                    name,
                    name_key,
                    entry_kind,
                    namespace_id,
                    origin,
                },
                None,
                None,
            ))
        }
        ("placement", "placement.unlink") => {
            if let Some(pr) = cmd.expected_parent_rev {
                if pr < 0 {
                    return Err(PfsError::invalid("expected_parent_rev must be >= 0"));
                }
            }
            Ok((
                NormalizedCommand::PlacementUnlink {
                    entry_id: cmd.entity_id.clone(),
                    expected_parent_rev: cmd.expected_parent_rev,
                },
                None,
                cmd.expected_parent_rev,
            ))
        }
        ("asset", "asset.display_name") => {
            let display_name = required_str(&cmd.payload, "display_name", &cmd.op_id)?;
            if display_name.trim().is_empty() {
                return Err(PfsError::invalid("display_name must not be empty"));
            }
            Ok((
                NormalizedCommand::AssetDisplayName {
                    asset_id: cmd.entity_id.clone(),
                    display_name,
                },
                None,
                None,
            ))
        }
        ("asset", "asset.trash") => Ok((
            NormalizedCommand::AssetTrash {
                asset_id: cmd.entity_id.clone(),
            },
            None,
            None,
        )),
        ("asset", "asset.restore") => Ok((
            NormalizedCommand::AssetRestore {
                asset_id: cmd.entity_id.clone(),
            },
            None,
            None,
        )),
        ("asset", "asset.import") => {
            let spec: ImportSpec = serde_json::from_value(cmd.payload.clone()).map_err(|e| {
                PfsError::invalid(format!("invalid asset.import payload: {}", e))
                    .with_op_id(cmd.op_id.clone())
            })?;
            if spec.import_id != cmd.op_id {
                return Err(PfsError::invalid(
                    "asset.import requires op_id == payload.import_id (D14)",
                )
                .with_op_id(cmd.op_id.clone()));
            }
            validate_sha256_hex(&spec.plain_sha256)?;
            validate_entry_name(&spec.name)?;
            let name_key = normalize_name_key(&spec.name);
            let resolved_asset_id = spec
                .asset_id
                .clone()
                .unwrap_or_else(|| format!("asset-{}", spec.import_id));
            let resolved_rev_id = spec
                .rev_id
                .clone()
                .unwrap_or_else(|| format!("rev-{}", spec.import_id));
            let resolved_entry_id = spec
                .parent_entry_id
                .as_ref()
                .map(|_| format!("entry-{}", spec.import_id));
            Ok((
                NormalizedCommand::AssetImport {
                    spec,
                    name_key,
                    resolved_asset_id,
                    resolved_rev_id,
                    resolved_entry_id,
                },
                None,
                None,
            ))
        }
        ("revision", "revision.create") => {
            let rev_id = required_str(&cmd.payload, "rev_id", &cmd.op_id)?;
            let blob_id = optional_str(&cmd.payload, "blob_id");
            let generation_id = optional_str(&cmd.payload, "generation_id");
            let parent_rev_id = optional_str(&cmd.payload, "parent_rev_id");
            let created_by = optional_str(&cmd.payload, "created_by")
                .unwrap_or_else(|| cmd.actor_device.clone());
            Ok((
                NormalizedCommand::RevisionCreate {
                    asset_id: cmd.entity_id.clone(),
                    rev_id,
                    blob_id,
                    generation_id,
                    parent_rev_id,
                    created_by,
                },
                None,
                None,
            ))
        }
        ("collection", "collection.create") => {
            let name = required_str(&cmd.payload, "name", &cmd.op_id)?;
            let kind = optional_str(&cmd.payload, "kind").unwrap_or_else(|| "manual".to_string());
            Ok((
                NormalizedCommand::CollectionCreate {
                    collection_id: cmd.entity_id.clone(),
                    name,
                    kind,
                },
                None,
                None,
            ))
        }
        ("membership", "membership.add") | ("membership", "membership.remove") => {
            let collection_id = required_str(&cmd.payload, "collection_id", &cmd.op_id)?;
            let asset_id = optional_str(&cmd.payload, "asset_id")
                .unwrap_or_else(|| cmd.entity_id.clone());
            let expected_changed_seq = cmd
                .payload
                .get("expected_changed_seq")
                .and_then(Value::as_i64);
            Ok((
                NormalizedCommand::MembershipSet {
                    collection_id,
                    asset_id,
                    present: cmd.kind == "membership.add",
                    expected_changed_seq,
                },
                None,
                None,
            ))
        }
        ("label", "label.add") | ("label", "label.remove") => {
            let label_id = required_str(&cmd.payload, "label_id", &cmd.op_id)?;
            let asset_id = optional_str(&cmd.payload, "asset_id")
                .unwrap_or_else(|| cmd.entity_id.clone());
            let expected_changed_seq = cmd
                .payload
                .get("expected_changed_seq")
                .and_then(Value::as_i64);
            Ok((
                NormalizedCommand::AssetLabelSet {
                    asset_id,
                    label_id,
                    present: cmd.kind == "label.add",
                    expected_changed_seq,
                },
                None,
                None,
            ))
        }
        ("fact", "fact.set") => {
            let asset_id = required_str(&cmd.payload, "asset_id", &cmd.op_id)?;
            let field_key = required_str(&cmd.payload, "field_key", &cmd.op_id)?;
            let value_type = required_str(&cmd.payload, "value_type", &cmd.op_id)?;
            let value = cmd
                .payload
                .get("value")
                .cloned()
                .ok_or_else(|| PfsError::invalid("fact.set requires payload.value"))?;
            let value_json = canonical_json(&value);
            let source = optional_str(&cmd.payload, "source").unwrap_or_else(|| "manual".into());
            let confidence = cmd.payload.get("confidence").and_then(Value::as_f64);
            let override_state =
                optional_str(&cmd.payload, "override_state").unwrap_or_else(|| "confirmed".into());
            let revision_id = optional_str(&cmd.payload, "revision_id");
            Ok((
                NormalizedCommand::FactSet {
                    fact_id: cmd.entity_id.clone(),
                    asset_id,
                    revision_id,
                    field_key,
                    value_type,
                    value_json,
                    source,
                    confidence,
                    override_state,
                },
                None,
                None,
            ))
        }
        ("edge", "entity.link") => {
            let src_type = required_str(&cmd.payload, "src_type", &cmd.op_id)?;
            let src_id = required_str(&cmd.payload, "src_id", &cmd.op_id)?;
            let predicate = required_str(&cmd.payload, "predicate", &cmd.op_id)?;
            let dst_type = required_str(&cmd.payload, "dst_type", &cmd.op_id)?;
            let dst_id = required_str(&cmd.payload, "dst_id", &cmd.op_id)?;
            let provenance =
                optional_str(&cmd.payload, "provenance").unwrap_or_else(|| "manual".into());
            let status = optional_str(&cmd.payload, "status").unwrap_or_else(|| "active".into());
            let version_ref = optional_str(&cmd.payload, "version_ref");
            Ok((
                NormalizedCommand::EntityLink {
                    edge_id: cmd.entity_id.clone(),
                    src_type,
                    src_id,
                    predicate,
                    dst_type,
                    dst_id,
                    provenance,
                    status,
                    version_ref,
                },
                None,
                None,
            ))
        }
        ("view", "view.update_rule") => {
            let query_ast_val = cmd
                .payload
                .get("query_ast")
                .ok_or_else(|| PfsError::invalid("view.update_rule requires payload.query_ast"))?;
            let ast: QueryAst = serde_json::from_value(query_ast_val.clone()).map_err(|e| {
                PfsError::invalid(format!("invalid query_ast in view.update_rule: {}", e))
            })?;
            validate_query_ast(&ast, None)?;
            let req_scope = optional_str(&cmd.payload, "scope");
            if let Some(ref s) = req_scope {
                let ast_scope = serde_json::to_value(ast.scope)
                    .ok()
                    .and_then(|v| v.as_str().map(str::to_string));
                if ast_scope.as_deref() != Some(s.as_str()) {
                    return Err(PfsError::invalid(format!(
                        "view.update_rule scope '{}' does not match query_ast.scope '{:?}'",
                        s, ast.scope
                    ))
                    .with_op_id(cmd.op_id.clone()));
                }
            }
            let query_ast_json = canonical_json(&ast);
            let rule_rev = optional_str(&cmd.payload, "rule_rev")
                .unwrap_or_else(|| format!("r-{}", &compute_request_digest(cmd)[..12]));
            Ok((
                NormalizedCommand::ViewUpdateRule {
                    view_id: cmd.entity_id.clone(),
                    name: optional_str(&cmd.payload, "name"),
                    query_ast_json,
                    rule_rev,
                    scope: req_scope,
                    mode: optional_str(&cmd.payload, "mode"),
                },
                None,
                None,
            ))
        }
        _ => Err(PfsError::unsupported_schema(format!(
            "unsupported command ({}, {})",
            cmd.entity, cmd.kind
        ))
        .with_op_id(cmd.op_id.clone())),
    }
}

fn required_str(payload: &Value, key: &str, op_id: &str) -> PfsResult<String> {
    payload
        .get(key)
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string())
        .ok_or_else(|| {
            PfsError::invalid(format!("missing or empty string field '{}'", key))
                .with_op_id(op_id.to_string())
        })
}

fn optional_str(payload: &Value, key: &str) -> Option<String> {
    payload
        .get(key)
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string())
}

pub fn validate_entry_name(name: &str) -> PfsResult<()> {
    if name.trim().is_empty() {
        return Err(PfsError::invalid("entry name must not be empty"));
    }
    if name == "." || name == ".." {
        return Err(PfsError::invalid("entry name cannot be '.' or '..'"));
    }
    if name.contains('/') || name.contains('\\') || name.contains('\0') {
        return Err(PfsError::invalid(
            "entry name must not contain path separators or NUL bytes",
        ));
    }
    Ok(())
}

pub fn validate_sha256_hex(hex_str: &str) -> PfsResult<()> {
    if hex_str.len() != 64 || !hex_str.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(PfsError::invalid(
            "plain_sha256 must be a 64-character hexadecimal string",
        ));
    }
    Ok(())
}
