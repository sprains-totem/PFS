# Face & Person Analyzer (`pfs.analyzer.face`)

- **Phase Ordering**: **Phase 3 (P4 — runs only after `metadata` confirms image/video media AND explicit user opt-in is active)**
- **Default State**: **OFF** — explicit user opt-in REQUIRED even for local execution (§12.1)
- **Implementation Status**: `planned` (contract specification only; runtime not yet shipped)
- **Protocol Contract**: [../../contracts/analyzer-protocol-v1.json](../../contracts/analyzer-protocol-v1.json)
- **Field Registry**: [../../contracts/field-registry.json](../../contracts/field-registry.json)

## Responsibilities

Optional biometric face detection, clustering, and person-entity linking:
- Detects face regions (`evidence_span.bbox` / `timestamp_ms`) on consented local images/video frames
- Groups visually similar faces into unnamed candidate clusters
- Proposes `depicts_person` edges (`entity_edges`) and `person.id` facts **strictly as suggestions** — never silently naming or merging people

## Input / Output Contract

- **Inputs**: Frozen `InputDescriptor` (`local_path_readonly` or `blob_ref`, `sensitivity_class: "sensitive_biometric"`), explicit `consent_grant_id`, `model_id`, `model_version`, `model_license`, and `resource_budget`.
- **Outputs** (`AnalyzerOutputEnvelope`):
  - `entity_edge_candidate`: `predicate: "depicts_person"`, `status: "suggested"`, `confidence: 0.0..=1.0`, `provenance: "analyzer:pfs.analyzer.face"`
  - `fact_candidate`: `field_key: "person.id"`, `override_state: "suggested"` (never `"confirmed"` without user action)
  - Optional `embedding_candidate`: face embedding with declared `model_id`, `dimension`, `quantization`, `distance_metric`, `sensitivity_class: "sensitive_biometric"`, and `explainability_source`
  - Missing consent returns `status = "blocked_consent"` with zero processing.

## Stale-on-Revision & Override Precedence

- Strictly fenced to `assets.current_rev_id == output.revision_id`.
- A new revision invalidates prior bounding boxes and marks prior analyzer-sourced `depicts_person` edges stale.
- **Human identity precedence**:
  - Confirmed person assignments (`confirmed` / `override` / `locked`) are never overwritten by reclustering or model upgrades.
  - Rejected face matches (`override_state: "rejected"`) write a rejection tombstone keyed by `(asset_id, depicts_person, person_id)` so reruns cannot resurrect a misidentification.
- Batch confirming cluster labels requires previewing sample faces and affected asset counts first.

## Privacy Boundaries (Highest Sensitivity)

- Classified as **`sensitive_biometric`** (`person.id.sensitive = true` in `field-registry.json`).
- **Pre-enable disclosure REQUIRED**: must inform user of exact model name/license, local CPU/GPU/RAM/disk usage, derived storage location, retention, deletion method, and privacy scope before activation.
- **Remote egress strictly forbidden by default**: face crops, full images, face embeddings, person names, and reversible digests MUST NEVER leave the device without a dedicated, scoped, revocable `consent_grant_id` naming the remote endpoint.
- Disabling/deleting the face analyzer offers one-click purge of derived face crops, clusters, and embeddings without affecting original files or manually named metadata.
- Default logs never emit face coordinates, person names, or embedding payloads.
