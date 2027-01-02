# Metadata Analyzer (`pfs.analyzer.metadata`)

- **Phase Ordering**: **Phase 1 (P0 baseline — runs first, before documents/OCR/face/vision)**
- **Default State**: Enabled locally (`execution_mode = "local_only"`)
- **Implementation Status**: `planned` (contract specification only; runtime not yet shipped)
- **Protocol Contract**: [../../contracts/analyzer-protocol-v1.json](../../contracts/analyzer-protocol-v1.json)
- **Field Registry**: [../../contracts/field-registry.json](../../contracts/field-registry.json)

## Responsibilities

Deterministic, lightweight header/metadata inspection:
- Magic-byte MIME/file-type sniffing (never trusting extension alone)
- Basic media metadata: dimensions, duration, orientation, codec, byte size
- EXIF / XMP / IPTC timestamps (`DateTimeOriginal` -> `core.when`, `core.month`) and optional GPS/location tags (`photo.place`)
- Outputs `FactStatus` cleanly (`processed`, `not_applicable`, `no_value`, `failed`, `unprocessed`)

## Input / Output Contract

- **Inputs**: Frozen `InputDescriptor` (`local_path_readonly` or `blob_ref`, header byte range when possible to avoid full-file reads on large media).
- **Outputs** (`AnalyzerOutputEnvelope` with `asset_id, revision_id, analyzer_id, version, inputs, outputs, confidence, warnings, created_seq`):
  - Registry fields: `core.kind`, `core.when`, `core.month`, `core.ext`, `core.size_bytes`, `photo.place` (proposed sensitive location fact)
  - Optional proposed extension keys (clearly experimental until registered): `ext.media.width`, `ext.media.height`, `ext.media.duration_ms`, `ext.exif.camera_model`
  - `override_state`: `"none"` (deterministic parser)
  - `source`: `"analyzer:pfs.analyzer.metadata"`
  - `confidence`: `1.0` for exact structural fields, lower or `null` for heuristic timestamp fallbacks

## Stale-on-Revision & Override Precedence

- Commits **only** when `assets.current_rev_id == output.revision_id`.
- A new revision marks prior revision-scoped metadata facts `stale`; asset-scoped human overrides (e.g., manual `core.when` correction) remain untouched.
- Human `override` / `locked` / `rejected` facts take absolute precedence over reruns.

## Privacy Boundaries

- **Strictly `local_only` by default.**
- Exact GPS coordinates and location names carry `sensitivity_class: "sensitive_location"` (matching `photo.place.sensitive = true` in `field-registry.json`).
- **Never** send GPS coordinates, filenames, paths, EXIF serial numbers, or reversible hashes to any remote model without an explicit scoped `consent_grant_id`.
- Default logs redact file paths, filenames, and GPS coordinates (§15).
- Parsing failures never block import or browsing; record `status = "failed"` and keep the asset intact.
