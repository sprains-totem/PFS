# Vision & VLM Analyzer (`pfs.analyzer.vision`)

- **Phase Ordering**: **Phase 3/4 (P4 visual similarity & VLM captioning; P5 optional semantic vector embeddings — runs after `metadata`)**
- **Default State**: **OFF** — explicit user opt-in REQUIRED even for local execution (§12.1)
- **Implementation Status**: `planned` (contract specification only; runtime not yet shipped)
- **Protocol Contract**: [../../contracts/analyzer-protocol-v1.json](../../contracts/analyzer-protocol-v1.json)
- **Field Registry**: [../../contracts/field-registry.json](../../contracts/field-registry.json)

## Responsibilities

Optional visual understanding and similarity analysis:
- Perceptual similarity hashes / visual embeddings for grouping similar photos, burst shots, and derivative media (read-only grouping per Appendix E.6 — never auto-deletes)
- Optional VLM scene descriptions and candidate semantic tags
- Optional vector embedding generation (P5 deferred; not a v1 threshold)

## Input / Output Contract

- **Inputs**: Frozen `InputDescriptor` (`local_path_readonly`, `blob_ref`, or `thumbnail_ref`), explicit `consent_grant_id`, `model_id`, `model_version`, `model_license`, and `resource_budget` (`allow_metered_network: false` by default).
- **Outputs** (`AnalyzerOutputEnvelope`):
  - `fact_candidate` items marked `override_state: "suggested"` (never impersonating human labels; clearly badged as AI suggestions)
  - Optional `text_segment` for generated captions (`fts_indexable` only when user enables caption search, with provenance shown in UI)
  - Optional `embedding_candidate` carrying required metadata: `model_id`, `model_version`, `dimension`, `quantization`, `distance_metric`, `sensitivity_class`, and `explainability_source`
  - Missing consent returns `status = "blocked_consent"` with zero bytes read or sent.

## Stale-on-Revision & Override Precedence

- Strictly fenced to `assets.current_rev_id == output.revision_id`.
- A new revision marks prior descriptions, tags, and visual embeddings `stale` and excludes them from current facet/similarity queries.
- Human-authored tags/descriptions and `rejected` AI tags always take precedence; reruns never overwrite or resurrect rejected suggestions.
- Batch applying AI tags requires previewing sample matches and impact counts before committing.

## Privacy Boundaries

- Images, video frames, thumbnails, captions, and visual embeddings carry **`private_content`** sensitivity (and may reveal location/biometric/financial info).
- **Pre-enable disclosure REQUIRED**: model source/license, compute/RAM/disk budget, storage path, deletion path, and exact privacy scope.
- **Zero remote model egress without explicit consent**: never send images, thumbnails, frames, captions, EXIF/GPS, filenames, paths, or reversible hashes to any remote VLM/embedding API unless a valid, scoped, revocable `consent_grant_id` explicitly permits that endpoint and sensitivity class.
- Derived vector indexes are local-only, never silently uploaded, and support complete deletion/rebuild when changing models or disabling the feature.
- Natural-language query assistance (if paired with an LLM) emits a candidate Query AST for user preview and confirmation only; unmappable clauses stay `pending_confirmation` (§12.2).
