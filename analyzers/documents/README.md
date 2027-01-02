# Documents Analyzer (`pfs.analyzer.documents`)

- **Phase Ordering**: **Phase 2 (P0/P4 — runs after `metadata`; triggers `ocr` fallback only for image/scanned PDF pages with no embedded text)**
- **Default State**: Disabled / opt-in local (`execution_mode = "local_only"`)
- **Implementation Status**: `planned` (contract specification only; runtime not yet shipped)
- **Protocol Contract**: [../../contracts/analyzer-protocol-v1.json](../../contracts/analyzer-protocol-v1.json)
- **Field Registry**: [../../contracts/field-registry.json](../../contracts/field-registry.json)

## Responsibilities

Extracts embedded text and structured document signals without modifying source files:
- Plain text / Markdown / CSV / HTML text extraction
- PDF embedded text layer extraction (flags image-only pages for optional `ocr` phase)
- Office formats (DOCX / XLSX / PPTX / ODF) text extraction
- Candidate invoice metadata extraction (`doc.invoice.amount_minor`, `doc.issued_on`, proposed `issued_by` entity edge)

## Input / Output Contract

- **Inputs**: Frozen `InputDescriptor` (`local_path_readonly` or `blob_ref`) gated by `metadata`-detected MIME type and `resource_budget` (`max_duration_ms`, `max_memory_mb`, `max_input_bytes`).
- **Outputs** (`AnalyzerOutputEnvelope`):
  - `text_segment` items (`fts_indexable = true`) feeding local SQLite FTS5 Chinese bigram + optional tokenizer index (rebuildable, never uploaded unencrypted).
  - Registry facts: `doc.invoice.amount_minor` (`iso4217_minor`, `sensitive_financial`), `doc.issued_on` (`calendar_date`).
  - Optional edge candidates: `issued_by` (`status: "suggested"`).
  - Deterministic text extraction uses `override_state: "none"`; heuristic invoice amount/date parsing uses `override_state: "suggested"`.
  - Unsupported encrypted/corrupt documents return `FactStatus::Failed` (keeping the file intact and searchable by structural metadata).

## Stale-on-Revision & Override Precedence

- Strictly fenced to `assets.current_rev_id == output.revision_id`; stale outputs are discarded from live FTS5 and facet indexes.
- Human corrections to `doc.invoice.amount_minor`, `doc.issued_on`, or `workflow.reimbursed` are never overwritten or deleted on rerun.
- Batch-applying extracted invoice suggestions requires a preview of sample items and impact count.

## Privacy Boundaries

- **Strictly `local_only` by default.** Document plaintext and financial fields carry `private_content` / `sensitive_financial` classification.
- Without an explicit, scoped `consent_grant_id`, **no** raw text, extracted snippets, invoice numbers, amounts, filenames, or reversible digests may leave the device.
- FTS5 index is local-only and excluded from unencrypted cloud sync. Logs redact document content, paths, and financial fields (§15).
- Derived text and FTS5 tables can be deleted and rebuilt cleanly from authoritative revisions.
