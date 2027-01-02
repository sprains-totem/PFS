# OCR Analyzer (`pfs.analyzer.ocr`)

- **Phase Ordering**: **Phase 2 (P0/P4 — runs after `metadata` and `documents`; targets images, screenshots, receipts, and PDF pages lacking embedded text)**
- **Default State**: Disabled / user opt-in (`execution_mode = "local_only"` by default)
- **Implementation Status**: `planned` (contract specification only; runtime not yet shipped)
- **Protocol Contract**: [../../contracts/analyzer-protocol-v1.json](../../contracts/analyzer-protocol-v1.json)
- **Field Registry**: [../../contracts/field-registry.json](../../contracts/field-registry.json)

## Responsibilities

Optional text recognition on raster images and scanned documents:
- Language-aware OCR (e.g., `zh-CN`, `en` via `locale_hints`)
- Outputs recognized text segments with bounding-box `evidence_span` (`page`, `bbox`) and per-segment confidence
- Never replaces embedded PDF text produced deterministically by `documents` when present

## Input / Output Contract

- **Inputs**: Frozen `InputDescriptor` (`local_path_readonly`, `blob_ref`, or `thumbnail_ref` with page range), `model_id` / `model_version`, `locale_hints`, and `resource_budget`.
- **Outputs** (`AnalyzerOutputEnvelope`):
  - `text_segment` items (`field_key: "ext.ocr.text"`, `fts_indexable: true`, `confidence: 0.0..=1.0`, `evidence_span`)
  - Optional `fact_candidate` items marked `override_state: "suggested"` (e.g., receipt `doc.invoice.amount_minor` / `doc.issued_on`)
  - Records explicit `warnings` for low-confidence or truncated pages; never fabricates text for blank images (`no_value`) or unsupported codecs (`not_applicable`).

## Stale-on-Revision & Override Precedence

- Output commits only if `assets.current_rev_id == output.revision_id`.
- A new revision marks prior OCR results `stale` and removes them from active FTS5 search.
- Human-corrected OCR text or receipt values (`override` / `locked` / `rejected`) always outrank OCR reruns; rejected suggestions are tombstoned.
- Batch-applying OCR-derived tags or invoice fields requires previewing sample matches and impact counts first.

## Privacy Boundaries

- OCR text often contains personal IDs, addresses, receipts, medical notes, and private messages (`private_content` / `sensitive_financial`).
- **Strictly `local_only` by default.** Zero images, thumbnails, OCR text, bounding boxes, filenames, or reversible digests may be sent to any remote OCR API without an explicit, scoped, revocable `consent_grant_id`.
- Default error logs **never** include OCR text, prompts, or raw model responses (§15).
- Local OCR text stored in derived catalog/FTS5 is rebuildable and protected by platform encryption/backup exclusions (§7.1).
