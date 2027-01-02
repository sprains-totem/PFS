//! External sidecar analyzer protocol (`contracts/analyzer-protocol-v1.json`).
//!
//! Strictly refuses to overwrite human-protected facts (`manual`, `manual_clear`, `confirmed`,
//! `override`, `locked`, `rejected`).

use pfs_catalog::{map_sql_err, CatalogDb};
use pfs_model::{redact_log_text, ErrorCode, PfsError, PfsResult};
use rusqlite::{params, OptionalExtension};
use serde::{Deserialize, Serialize};
use std::io::Write;
use std::process::{Command, Stdio};
use uuid::Uuid;

pub const ANALYZER_PROTOCOL_VERSION: u32 = 1;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AnalyzerRequest {
    pub protocol_version: u32,
    pub asset_id: String,
    pub revision_id: Option<String>,
    pub file_path: String,
    pub mime_hint: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AnalyzerFactProposal {
    pub field_key: String,
    pub value_json: String,
    pub confidence: f64,
    pub model_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AnalyzerOutput {
    pub protocol_version: u32,
    pub analyzer_id: String,
    pub asset_id: String,
    pub revision_id: Option<String>,
    pub produced_at_ms: i64,
    pub facts: Vec<AnalyzerFactProposal>,
    #[serde(default)]
    pub warnings: Vec<String>,
}

pub fn is_human_protected_fact(source: &str, override_state: &str) -> bool {
    matches!(source, "manual" | "manual_clear")
        || matches!(
            override_state,
            "confirmed" | "override" | "locked" | "rejected" | "manual_clear" | "manual"
        )
}

/// Apply validated analyzer output into `facts`, preserving all human-protected overrides.
pub fn apply_analyzer_output(
    db: &mut CatalogDb,
    space_id: &str,
    output: &AnalyzerOutput,
) -> PfsResult<(usize, usize)> {
    if output.protocol_version != ANALYZER_PROTOCOL_VERSION {
        return Err(PfsError::invalid(format!(
            "unsupported analyzer protocol_version {} (expected {})",
            output.protocol_version, ANALYZER_PROTOCOL_VERSION
        )));
    }
    let owner_ok: Option<String> = db
        .conn()
        .query_row(
            "SELECT asset_id FROM assets WHERE asset_id = ?1 AND space_id = ?2",
            params![output.asset_id, space_id],
            |r| r.get(0),
        )
        .optional()
        .map_err(map_sql_err)?;
    if owner_ok.is_none() {
        return Err(PfsError::not_found(format!(
            "asset '{}' not found in space '{}'",
            output.asset_id, space_id
        )));
    }

    let mut written = 0usize;
    let mut skipped = 0usize;
    let tx = db.conn_mut().transaction().map_err(map_sql_err)?;
    for prop in &output.facts {
        let existing: Option<(String, String, String)> = tx
            .query_row(
                "SELECT fact_id, source, override_state FROM facts
                 WHERE asset_id = ?1 AND field_key = ?2
                   AND (revision_id IS ?3 OR revision_id IS NULL)
                 ORDER BY changed_seq DESC LIMIT 1",
                params![output.asset_id, prop.field_key, output.revision_id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()
            .map_err(map_sql_err)?;

        if let Some((_, ex_src, ex_ovr)) = &existing {
            if is_human_protected_fact(ex_src, ex_ovr) {
                skipped += 1;
                continue;
            }
        }
        let fact_id = existing
            .map(|(fid, _, _)| fid)
            .unwrap_or_else(|| Uuid::new_v4().to_string());
        let src = format!("analyzer:{}", output.analyzer_id);
        let value_type = match serde_json::from_str::<serde_json::Value>(&prop.value_json) {
            Ok(serde_json::Value::String(_)) => "string",
            Ok(serde_json::Value::Number(_)) => "number",
            Ok(serde_json::Value::Bool(_)) => "bool",
            _ => "json",
        };
        tx.execute(
            "INSERT INTO facts(
                fact_id, asset_id, revision_id, field_key, value_type, value_json, source,
                confidence, override_state, analyzer_version, changed_seq
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, 'none', ?9, ?10)
             ON CONFLICT(fact_id) DO UPDATE SET
                value_type = excluded.value_type,
                value_json = excluded.value_json,
                source = excluded.source,
                confidence = excluded.confidence,
                analyzer_version = excluded.analyzer_version,
                changed_seq = excluded.changed_seq",
            params![
                fact_id,
                output.asset_id,
                output.revision_id,
                prop.field_key,
                value_type,
                prop.value_json,
                src,
                prop.confidence,
                prop.model_id,
                output.produced_at_ms
            ],
        )
        .map_err(map_sql_err)?;
        written += 1;
    }
    tx.commit().map_err(map_sql_err)?;
    Ok((written, skipped))
}

/// Invoke an external sidecar analyzer binary via JSON stdin/stdout (`analyzer-protocol-v1`).
pub fn run_sidecar_analyzer(binary: &str, req: &AnalyzerRequest) -> PfsResult<AnalyzerOutput> {
    let mut child = Command::new(binary)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| {
            PfsError::new(
                ErrorCode::StorageError,
                redact_log_text(&format!("failed to spawn analyzer '{}': {}", binary, e)),
                "Verify sidecar analyzer binary is installed and executable.",
            )
        })?;
    if let Some(mut stdin) = child.stdin.take() {
        let payload = serde_json::to_vec(req).map_err(|e| PfsError::internal(e.to_string()))?;
        stdin
            .write_all(&payload)
            .map_err(|e| PfsError::internal(redact_log_text(&e.to_string())))?;
    }
    let out = child
        .wait_with_output()
        .map_err(|e| PfsError::internal(redact_log_text(&e.to_string())))?;
    if !out.status.success() {
        let stderr = redact_log_text(&String::from_utf8_lossy(&out.stderr));
        return Err(PfsError::new(
            ErrorCode::StorageError,
            format!("analyzer '{}' exited with {}: {}", binary, out.status, stderr),
            "Inspect sidecar analyzer logs.",
        ));
    }
    let parsed: AnalyzerOutput = serde_json::from_slice(&out.stdout).map_err(|e| {
        PfsError::integrity(format!("malformed analyzer JSON output: {}", e))
    })?;
    if parsed.protocol_version != ANALYZER_PROTOCOL_VERSION || parsed.asset_id != req.asset_id {
        return Err(PfsError::integrity(
            "analyzer output protocol_version or asset_id mismatch",
        ));
    }
    Ok(parsed)
}
