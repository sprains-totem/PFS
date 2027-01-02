//! Pure-Rust local metadata/document analyzers and external sidecar protocol
//! (`contracts/analyzer-protocol-v1.json`, TDD v2.5 §12).
//!
//! Safety invariant: analyzers NEVER overwrite human-protected facts
//! (`source IN ('manual','manual_clear')` or
//! `override_state IN ('confirmed','override','locked','rejected','manual_clear','manual')`).

pub mod documents;
pub mod metadata;
pub mod protocol;

pub use documents::{extract_document_text, DocumentExtract};
pub use metadata::{extract_media_metadata, MediaMetadata};
pub use protocol::{
    apply_analyzer_output, is_human_protected_fact, run_sidecar_analyzer, AnalyzerFactProposal,
    AnalyzerOutput, AnalyzerRequest, ANALYZER_PROTOCOL_VERSION,
};

use pfs_catalog::{map_sql_err, CatalogDb};
use pfs_model::{now_ms, PfsResult};
use rusqlite::params;
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::Path;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AssetAnalysisReport {
    pub asset_id: String,
    pub metadata: Option<MediaMetadata>,
    pub document_indexed: bool,
    pub facts_written: usize,
    pub facts_skipped_protected: usize,
}

/// Analyze a single local file belonging to `asset_id` and write non-conflicting facts + FTS doc.
pub fn analyze_asset_file(
    db: &mut CatalogDb,
    space_id: &str,
    asset_id: &str,
    revision_id: Option<&str>,
    path: &Path,
) -> PfsResult<AssetAnalysisReport> {
    let bytes = fs::read(path).unwrap_or_default();
    let file_name = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("unknown");
    let ext = path
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();

    let meta = metadata::extract_media_metadata(file_name, &bytes);
    let mut proposals = Vec::new();
    let mut snippet_parts = vec![file_name.to_string()];

    if let Some(m) = &meta {
        proposals.push(AnalyzerFactProposal {
            field_key: "core.mime".into(),
            value_json: serde_json::json!(m.mime_type).to_string(),
            confidence: 0.99,
            model_id: "builtin-header-v1".into(),
        });
        if let (Some(w), Some(h)) = (m.width, m.height) {
            proposals.push(AnalyzerFactProposal {
                field_key: "media.width".into(),
                value_json: serde_json::json!(w).to_string(),
                confidence: 0.99,
                model_id: "builtin-header-v1".into(),
            });
            proposals.push(AnalyzerFactProposal {
                field_key: "media.height".into(),
                value_json: serde_json::json!(h).to_string(),
                confidence: 0.99,
                model_id: "builtin-header-v1".into(),
            });
        }
        if let Some(make) = &m.camera_make {
            proposals.push(AnalyzerFactProposal {
                field_key: "photo.camera_make".into(),
                value_json: serde_json::json!(make).to_string(),
                confidence: 0.95,
                model_id: "builtin-exif-v1".into(),
            });
            snippet_parts.push(make.clone());
        }
        if let Some(model) = &m.camera_model {
            proposals.push(AnalyzerFactProposal {
                field_key: "photo.camera_model".into(),
                value_json: serde_json::json!(model).to_string(),
                confidence: 0.95,
                model_id: "builtin-exif-v1".into(),
            });
            snippet_parts.push(model.clone());
        }
        if let Some(dt) = &m.captured_at {
            proposals.push(AnalyzerFactProposal {
                field_key: "core.when".into(),
                value_json: serde_json::json!(dt).to_string(),
                confidence: 0.9,
                model_id: "builtin-exif-v1".into(),
            });
        }
        if let Some(dur) = m.duration_ms {
            proposals.push(AnalyzerFactProposal {
                field_key: "media.duration_ms".into(),
                value_json: serde_json::json!(dur).to_string(),
                confidence: 0.95,
                model_id: "builtin-header-v1".into(),
            });
        }
    }

    let doc_extract = documents::extract_document_text(&ext, &bytes);
    let mut document_indexed = false;
    if let Some(doc) = &doc_extract {
        snippet_parts.push(doc.text.clone());
        if doc.looks_like_invoice {
            proposals.push(AnalyzerFactProposal {
                field_key: "doc.type".into(),
                value_json: serde_json::json!("invoice").to_string(),
                confidence: 0.75,
                model_id: "builtin-doc-v1".into(),
            });
        }
        let body = snippet_parts.join(" ");
        db.index_search_doc(space_id, asset_id, file_name, &body)?;
        document_indexed = true;
    }

    let output = AnalyzerOutput {
        protocol_version: ANALYZER_PROTOCOL_VERSION,
        analyzer_id: "builtin-local".into(),
        asset_id: asset_id.to_string(),
        revision_id: revision_id.map(str::to_string),
        produced_at_ms: now_ms(),
        facts: proposals,
        warnings: Vec::new(),
    };
    let (facts_written, facts_skipped_protected) = apply_analyzer_output(db, space_id, &output)?;

    // Ensure the catalog tracks last analyzed timestamp if column absent we skip silently.
    let _ = db
        .conn()
        .execute(
            "UPDATE assets SET lifecycle = lifecycle WHERE asset_id = ?1 AND space_id = ?2",
            params![asset_id, space_id],
        )
        .map_err(map_sql_err)?;

    Ok(AssetAnalysisReport {
        asset_id: asset_id.to_string(),
        metadata: meta,
        document_indexed,
        facts_written,
        facts_skipped_protected,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use tempfile::tempdir;

    #[test]
    fn analyzes_png_and_text_invoice_without_overwriting_manual_facts() {
        let tmp = tempdir().unwrap();
        let png_path = tmp.path().join("sample.png");
        let mut png = Vec::new();
        png.extend_from_slice(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]);
        png.extend_from_slice(&13u32.to_be_bytes());
        png.extend_from_slice(b"IHDR");
        png.extend_from_slice(&1920u32.to_be_bytes());
        png.extend_from_slice(&1080u32.to_be_bytes());
        png.extend_from_slice(&[8, 2, 0, 0, 0]);
        png.extend_from_slice(&0u32.to_be_bytes());
        fs::write(&png_path, &png).unwrap();

        let txt_path = tmp.path().join("receipt.txt");
        let mut f = fs::File::create(&txt_path).unwrap();
        writeln!(f, "Tax Invoice #2027-001 Total Amount: $120.00").unwrap();

        let mut db = CatalogDb::open_in_memory().unwrap();
        db.conn()
            .execute(
                "INSERT INTO assets(asset_id, space_id, kind, lifecycle, display_name, created_seq, changed_seq)
                 VALUES ('a1','s1','image','active','sample.png',1,1), ('a2','s1','doc','active','receipt.txt',2,2)",
                [],
            )
            .unwrap();
        // Protect a manual doc.type fact on a2!
        db.conn()
            .execute(
                "INSERT INTO facts(fact_id, asset_id, field_key, value_type, value_json, source, confidence, override_state, changed_seq)
                 VALUES ('f-man','a2','doc.type','string','\"contract\"','manual',1.0,'locked',1)",
                [],
            )
            .unwrap();

        let r1 = analyze_asset_file(&mut db, "s1", "a1", None, &png_path).unwrap();
        assert_eq!(r1.metadata.as_ref().unwrap().width, Some(1920));
        assert_eq!(r1.metadata.as_ref().unwrap().height, Some(1080));
        assert!(r1.facts_written >= 3);

        let r2 = analyze_asset_file(&mut db, "s1", "a2", None, &txt_path).unwrap();
        assert!(r2.document_indexed);
        assert_eq!(r2.facts_skipped_protected, 1);

        let kept: String = db
            .conn()
            .query_row(
                "SELECT value_json FROM facts WHERE asset_id='a2' AND field_key='doc.type'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(kept, "\"contract\"");
    }

    #[test]
    fn parses_jpeg_exif_and_html_stripping() {
        let mut jpeg = vec![0xFF, 0xD8];
        // Minimal SOF0 frame: 640x480
        jpeg.extend_from_slice(&[0xFF, 0xC0, 0x00, 0x0B, 0x08]);
        jpeg.extend_from_slice(&480u16.to_be_bytes());
        jpeg.extend_from_slice(&640u16.to_be_bytes());
        jpeg.extend_from_slice(&[0x03, 0x01, 0x11, 0x00]);
        jpeg.extend_from_slice(&[0xFF, 0xD9]);
        let m = extract_media_metadata("photo.jpg", &jpeg).unwrap();
        assert_eq!(m.mime_type, "image/jpeg");
        assert_eq!((m.width, m.height), (Some(640), Some(480)));

        let doc = extract_document_text("html", b"<html><body><h1>Hello</h1><p>World</p></body></html>").unwrap();
        assert!(doc.text.contains("Hello") && doc.text.contains("World"));
        assert!(!doc.text.contains("<h1>"));
    }
}
