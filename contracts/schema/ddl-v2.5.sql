PRAGMA foreign_keys = ON;

CREATE TABLE IF NOT EXISTS spaces (
  space_id TEXT PRIMARY KEY,
  vault_id TEXT,
  schema_version INTEGER NOT NULL,
  created_at_ms INTEGER NOT NULL,
  lifecycle TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS sources (
  source_id TEXT PRIMARY KEY,
  space_id TEXT NOT NULL,
  kind TEXT NOT NULL,
  display_name TEXT NOT NULL,
  grant_ref TEXT,
  status TEXT NOT NULL,
  scan_rev INTEGER NOT NULL DEFAULT 0,
  last_complete_scan_ms INTEGER
);

CREATE TABLE IF NOT EXISTS source_observations (
  source_id TEXT NOT NULL,
  origin_id TEXT NOT NULL,
  incarnation TEXT NOT NULL,
  asset_id TEXT,
  parent_origin_id TEXT,
  relative_path TEXT,
  name TEXT NOT NULL,
  kind TEXT NOT NULL,
  size_bytes INTEGER,
  mtime_ns INTEGER,
  file_id TEXT,
  content_state TEXT NOT NULL,
  observed_scan_rev INTEGER NOT NULL,
  PRIMARY KEY(source_id, origin_id, incarnation)
);

CREATE TABLE IF NOT EXISTS assets (
  asset_id TEXT PRIMARY KEY,
  space_id TEXT NOT NULL,
  kind TEXT NOT NULL,
  lifecycle TEXT NOT NULL,
  display_name TEXT NOT NULL,
  current_rev_id TEXT,
  created_seq INTEGER NOT NULL,
  changed_seq INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS asset_revisions (
  rev_id TEXT PRIMARY KEY,
  asset_id TEXT NOT NULL,
  blob_id TEXT,
  parent_rev_id TEXT,
  source_observation TEXT,
  created_by TEXT NOT NULL,
  created_at_ms INTEGER NOT NULL,
  state TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS blobs (
  blob_id TEXT PRIMARY KEY,
  space_id TEXT NOT NULL,
  plain_size INTEGER NOT NULL,
  cipher_profile TEXT NOT NULL,
  key_epoch TEXT NOT NULL,
  created_seq INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS blob_generations (
  generation_id TEXT PRIMARY KEY,
  blob_id TEXT NOT NULL,
  nonce0 BLOB NOT NULL,
  cipher_size INTEGER NOT NULL,
  cipher_digest TEXT NOT NULL,
  state TEXT NOT NULL CHECK(state IN ('available','deleting','deleted','quarantined')),
  created_seq INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS storage_instances (
  instance_id TEXT PRIMARY KEY,
  space_id TEXT NOT NULL REFERENCES spaces(space_id),
  plugin_id TEXT NOT NULL,
  root_identity TEXT NOT NULL,
  display_name TEXT NOT NULL,
  failure_domain TEXT,
  state TEXT NOT NULL CHECK(state IN ('active','paused','retired')),
  UNIQUE(space_id, plugin_id, root_identity),
  UNIQUE(space_id, instance_id)
);

CREATE TABLE IF NOT EXISTS storage_roles (
  space_id TEXT NOT NULL,
  vault_id TEXT NOT NULL,
  instance_id TEXT NOT NULL,
  role TEXT NOT NULL CHECK(role IN ('primary','replica','backup')),
  PRIMARY KEY(space_id, vault_id, instance_id),
  FOREIGN KEY(space_id, instance_id) REFERENCES storage_instances(space_id, instance_id)
);
CREATE UNIQUE INDEX IF NOT EXISTS uq_primary_storage ON storage_roles(space_id, vault_id) WHERE role='primary';

CREATE TABLE IF NOT EXISTS storage_plugins (
  device_id TEXT NOT NULL,
  plugin_id TEXT NOT NULL,
  plugin_version TEXT NOT NULL,
  plugin_api INTEGER NOT NULL,
  config_schema INTEGER NOT NULL,
  manifest_json TEXT NOT NULL,
  enabled INTEGER NOT NULL CHECK(enabled IN (0,1)),
  PRIMARY KEY(device_id, plugin_id)
);

CREATE TABLE IF NOT EXISTS storage_bindings (
  device_id TEXT NOT NULL,
  instance_id TEXT NOT NULL REFERENCES storage_instances(instance_id),
  config_ref TEXT NOT NULL,
  credential_ref TEXT,
  config_rev INTEGER NOT NULL CHECK(config_rev>=0),
  state TEXT NOT NULL CHECK(state IN ('ready','needs_auth','paused','needs_review')),
  PRIMARY KEY(device_id, instance_id)
);

CREATE TABLE IF NOT EXISTS storage_capabilities (
  device_id TEXT NOT NULL,
  instance_id TEXT NOT NULL,
  config_rev INTEGER NOT NULL,
  plugin_version TEXT NOT NULL,
  observed_at_ms INTEGER NOT NULL,
  expires_at_ms INTEGER NOT NULL,
  report_json TEXT NOT NULL,
  CHECK(expires_at_ms > observed_at_ms),
  PRIMARY KEY(device_id, instance_id, config_rev, plugin_version),
  FOREIGN KEY(device_id, instance_id) REFERENCES storage_bindings(device_id, instance_id)
);

CREATE TABLE IF NOT EXISTS object_replicas (
  blob_id TEXT NOT NULL,
  generation_id TEXT NOT NULL,
  instance_id TEXT NOT NULL REFERENCES storage_instances(instance_id),
  locator TEXT NOT NULL,
  target_version TEXT,
  verification_level TEXT NOT NULL,
  status TEXT NOT NULL,
  cipher_digest TEXT,
  verified_at_ms INTEGER,
  failure_domain TEXT,
  PRIMARY KEY(generation_id, instance_id)
);

CREATE TABLE IF NOT EXISTS entries (
  entry_id TEXT PRIMARY KEY,
  space_id TEXT NOT NULL,
  parent_entry_id TEXT,
  asset_id TEXT,
  name TEXT NOT NULL,
  entry_kind TEXT NOT NULL,
  name_rev INTEGER NOT NULL DEFAULT 0,
  parent_rev INTEGER NOT NULL DEFAULT 0,
  lifecycle TEXT NOT NULL,
  namespace_id TEXT NOT NULL,
  name_key TEXT NOT NULL,
  origin TEXT NOT NULL CHECK(origin IN ('manual','observed','auto','managed'))
);

CREATE TABLE IF NOT EXISTS collections (
  collection_id TEXT PRIMARY KEY,
  space_id TEXT NOT NULL,
  name TEXT NOT NULL,
  kind TEXT NOT NULL,
  changed_seq INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS collection_members (
  collection_id TEXT NOT NULL,
  asset_id TEXT NOT NULL,
  present INTEGER NOT NULL CHECK(present IN (0,1)),
  changed_seq INTEGER NOT NULL,
  PRIMARY KEY(collection_id, asset_id)
);

CREATE TABLE IF NOT EXISTS labels (
  label_id TEXT PRIMARY KEY,
  space_id TEXT NOT NULL,
  namespace TEXT NOT NULL,
  name TEXT NOT NULL,
  provenance TEXT NOT NULL,
  changed_seq INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS asset_labels (
  asset_id TEXT NOT NULL,
  label_id TEXT NOT NULL,
  present INTEGER NOT NULL CHECK(present IN (0,1)),
  changed_seq INTEGER NOT NULL,
  PRIMARY KEY(asset_id, label_id)
);

CREATE TABLE IF NOT EXISTS facts (
  fact_id TEXT PRIMARY KEY,
  asset_id TEXT NOT NULL,
  revision_id TEXT,
  field_key TEXT NOT NULL,
  value_type TEXT NOT NULL,
  value_json TEXT NOT NULL,
  source TEXT NOT NULL,
  confidence REAL,
  override_state TEXT NOT NULL,
  analyzer_version TEXT,
  changed_seq INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS views (
  view_id TEXT PRIMARY KEY,
  space_id TEXT NOT NULL,
  name TEXT NOT NULL,
  query_ast_json TEXT NOT NULL,
  rule_rev TEXT NOT NULL,
  scope TEXT NOT NULL,
  mode TEXT NOT NULL,
  changed_seq INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS operations (
  op_id TEXT PRIMARY KEY,
  space_id TEXT NOT NULL,
  actor_device TEXT NOT NULL,
  command_schema INTEGER NOT NULL,
  payload_schema INTEGER NOT NULL,
  entity TEXT NOT NULL,
  entity_id TEXT NOT NULL,
  kind TEXT NOT NULL,
  legacy_base_rev INTEGER,
  expected_name_rev INTEGER,
  expected_parent_rev INTEGER,
  request_json TEXT NOT NULL,
  payload_json TEXT NOT NULL,
  state TEXT NOT NULL CHECK(state IN
    ('accepted_local','pending_publish','committed_local','committed_remote','conflict','rejected','needs_review')),
  terminal_source TEXT CHECK(terminal_source IN ('local','publisher')),
  applied_epoch TEXT,
  applied_seq INTEGER,
  CHECK((applied_epoch IS NULL) = (applied_seq IS NULL)),
  CHECK((state IN ('accepted_local','pending_publish','needs_review')
      AND terminal_source IS NULL AND applied_epoch IS NULL)
    OR (state='committed_local' AND terminal_source='local' AND applied_epoch IS NULL)
    OR (state='committed_remote' AND terminal_source='publisher' AND applied_epoch IS NOT NULL)
    OR (state IN ('conflict','rejected') AND
      ((terminal_source='local' AND applied_epoch IS NULL) OR
       (terminal_source='publisher' AND applied_epoch IS NOT NULL)))),
  UNIQUE(space_id, applied_seq)
);

CREATE TABLE IF NOT EXISTS publisher_state (
  space_id TEXT PRIMARY KEY,
  epoch TEXT NOT NULL,
  publisher_device_id TEXT NOT NULL,
  publisher_host_id TEXT NOT NULL,
  last_seq INTEGER NOT NULL CHECK(last_seq>=0),
  trusted_commit_hash TEXT NOT NULL,
  state TEXT NOT NULL CHECK(state IN ('active','read_only','needs_review')),
  changed_at_ms INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS tombstones (
  tombstone_id TEXT PRIMARY KEY,
  entity TEXT NOT NULL,
  entity_id TEXT NOT NULL,
  deleted_ver TEXT NOT NULL,
  retention_until_ms INTEGER,
  state TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS gc_intents (
  intent_id TEXT PRIMARY KEY,
  blob_id TEXT NOT NULL,
  generation_id TEXT NOT NULL,
  policy_json TEXT NOT NULL,
  target_versions_json TEXT NOT NULL,
  target_count INTEGER NOT NULL CHECK(target_count>0),
  eligibility_state TEXT NOT NULL CHECK(eligibility_state IN ('checking','eligible','cancelled')),
  state TEXT NOT NULL CHECK(state IN ('planned','fenced','dispatched','completed','unknown','quarantined','cancelled','purged')),
  changed_seq INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS gc_provider_targets (
  intent_id TEXT NOT NULL REFERENCES gc_intents(intent_id),
  instance_id TEXT NOT NULL REFERENCES storage_instances(instance_id),
  locator TEXT NOT NULL,
  target_version TEXT NOT NULL,
  attempt_id TEXT NOT NULL,
  delete_request_id TEXT,
  dispatch_state TEXT NOT NULL CHECK(dispatch_state IN
    ('not_dispatched','may_be_in_flight','completed','failed','unknown','cancelled_terminal')),
  evidence_kind TEXT CHECK(evidence_kind IN ('refused','execution_failed','terminated')),
  termination_proof_json TEXT,
  reverified_digest TEXT,
  reverified_at_ms INTEGER,
  PRIMARY KEY(intent_id, instance_id, locator, target_version),
  CHECK(dispatch_state NOT IN ('failed','cancelled_terminal') OR
    (evidence_kind IS NOT NULL AND termination_proof_json IS NOT NULL
     AND length(trim(termination_proof_json))>0 AND
     ((dispatch_state='failed' AND evidence_kind IN ('refused','execution_failed')) OR
      (dispatch_state='cancelled_terminal' AND evidence_kind='terminated'
       AND reverified_digest IS NOT NULL AND reverified_at_ms IS NOT NULL))))
);

CREATE TRIGGER IF NOT EXISTS gc_intent_must_start_nonterminal
BEFORE INSERT ON gc_intents
WHEN NEW.state IN ('cancelled','purged')
BEGIN
  SELECT RAISE(ABORT,'GC intent must be created before reaching a terminal state');
END;

CREATE TRIGGER IF NOT EXISTS gc_cancel_requires_terminated_targets
BEFORE UPDATE OF state ON gc_intents
WHEN NEW.state='cancelled'
 AND (NEW.target_count!=(SELECT count(*) FROM gc_provider_targets WHERE intent_id=NEW.intent_id)
   OR EXISTS (SELECT 1 FROM gc_provider_targets t WHERE t.intent_id=NEW.intent_id
             AND (t.dispatch_state NOT IN ('not_dispatched','failed','cancelled_terminal')
               OR (t.dispatch_state='failed' AND
                   (t.reverified_digest IS NULL OR t.reverified_at_ms IS NULL)))))
BEGIN
  SELECT RAISE(ABORT,'cannot cancel GC intent while a remote delete may still be in flight');
END;

CREATE TRIGGER IF NOT EXISTS gc_targets_block_terminal_intent_insert
BEFORE INSERT ON gc_provider_targets
WHEN EXISTS (SELECT 1 FROM gc_intents g WHERE g.intent_id=NEW.intent_id
             AND g.state IN ('cancelled','purged'))
BEGIN
  SELECT RAISE(ABORT,'cannot add a target to a terminal GC intent');
END;

CREATE TRIGGER IF NOT EXISTS gc_targets_block_terminal_intent_update
BEFORE UPDATE ON gc_provider_targets
WHEN NEW.intent_id!=OLD.intent_id OR NEW.instance_id!=OLD.instance_id OR NEW.locator!=OLD.locator
  OR NEW.target_version!=OLD.target_version OR NEW.attempt_id!=OLD.attempt_id
  OR (OLD.dispatch_state!='not_dispatched' AND NEW.dispatch_state='not_dispatched')
  OR EXISTS (SELECT 1 FROM gc_intents g WHERE g.intent_id=OLD.intent_id
             AND g.state IN ('cancelled','purged'))
BEGIN
  SELECT RAISE(ABORT,'cannot modify a target of a terminal GC intent');
END;

CREATE TRIGGER IF NOT EXISTS gc_keep_target_evidence
BEFORE DELETE ON gc_provider_targets
BEGIN
  SELECT RAISE(ABORT,'retain GC target evidence');
END;

CREATE TRIGGER IF NOT EXISTS gc_plan_fixed
BEFORE UPDATE OF target_count, target_versions_json, blob_id, generation_id ON gc_intents
BEGIN
  SELECT RAISE(ABORT,'GC target plan is immutable');
END;

CREATE TRIGGER IF NOT EXISTS gc_purge_requires_completed_targets
BEFORE UPDATE OF state ON gc_intents
WHEN NEW.state='purged'
 AND (NEW.target_count!=(SELECT count(*) FROM gc_provider_targets WHERE intent_id=NEW.intent_id)
   OR EXISTS (SELECT 1 FROM gc_provider_targets t WHERE t.intent_id=NEW.intent_id
             AND t.dispatch_state!='completed'))
BEGIN
  SELECT RAISE(ABORT,'cannot purge a GC intent before every target is deleted');
END;

CREATE TRIGGER IF NOT EXISTS gc_terminal_intent_immutable
BEFORE UPDATE OF state ON gc_intents
WHEN OLD.state IN ('cancelled','purged') AND NEW.state!=OLD.state
BEGIN
  SELECT RAISE(ABORT,'terminal GC intent state is immutable');
END;

CREATE TABLE IF NOT EXISTS backups (
  backup_id TEXT PRIMARY KEY,
  kind TEXT NOT NULL,
  instance_id TEXT REFERENCES storage_instances(instance_id),
  snapshot_ref TEXT NOT NULL,
  retention_json TEXT NOT NULL,
  independent_failure_domain INTEGER NOT NULL,
  verified_at_ms INTEGER
);

CREATE UNIQUE INDEX IF NOT EXISTS uq_directory_name ON entries(space_id, namespace_id, parent_entry_id, name_key)
  WHERE parent_entry_id IS NOT NULL AND lifecycle='active';
CREATE INDEX IF NOT EXISTS idx_entry_asset ON entries(asset_id, lifecycle, parent_entry_id, entry_id);

CREATE TABLE IF NOT EXISTS local_bindings (
  entry_id TEXT PRIMARY KEY REFERENCES entries(entry_id),
  volume_scope TEXT NOT NULL,
  file_id TEXT NOT NULL,
  incarnation TEXT,
  observed_seq INTEGER NOT NULL,
  availability TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_file_record ON local_bindings(volume_scope, file_id, incarnation);

CREATE VIEW IF NOT EXISTS local_entries AS
  SELECT e.entry_id, e.asset_id, e.parent_entry_id, e.name, e.origin,
         b.volume_scope, b.file_id, b.incarnation, b.availability, b.observed_seq
  FROM entries e JOIN local_bindings b USING(entry_id) WHERE e.lifecycle='active';

CREATE TABLE IF NOT EXISTS entity_edges (
  edge_id TEXT PRIMARY KEY,
  src_type TEXT NOT NULL,
  src_id TEXT NOT NULL,
  predicate TEXT NOT NULL,
  dst_type TEXT NOT NULL,
  dst_id TEXT NOT NULL,
  provenance TEXT NOT NULL,
  status TEXT NOT NULL,
  version_ref TEXT,
  changed_seq INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_edge_out ON entity_edges(src_type, src_id, predicate, dst_type, dst_id);
CREATE INDEX IF NOT EXISTS idx_edge_in ON entity_edges(dst_type, dst_id, predicate, src_type, src_id);

CREATE TABLE IF NOT EXISTS filing_cursors (
  device_id TEXT NOT NULL,
  root_id TEXT NOT NULL,
  rule_id TEXT NOT NULL,
  last_fact_seq INTEGER NOT NULL,
  checkpoint_id TEXT NOT NULL,
  policy TEXT NOT NULL,
  PRIMARY KEY(device_id, root_id, rule_id)
);

CREATE TABLE IF NOT EXISTS filing_state (
  device_id TEXT NOT NULL,
  root_id TEXT NOT NULL,
  rule_id TEXT NOT NULL,
  asset_id TEXT NOT NULL,
  emitted_buckets_json TEXT NOT NULL,
  checkpoint_id TEXT NOT NULL,
  state_rev INTEGER NOT NULL DEFAULT 0,
  last_success_fact_seq INTEGER NOT NULL,
  state TEXT NOT NULL CHECK(state IN ('active','needs_review','paused')),
  changed_at_ms INTEGER NOT NULL,
  PRIMARY KEY(device_id, root_id, rule_id, asset_id)
);

CREATE TABLE IF NOT EXISTS jobs (
  job_id TEXT PRIMARY KEY,
  kind TEXT NOT NULL,
  dedup_key TEXT NOT NULL,
  instance_id TEXT REFERENCES storage_instances(instance_id),
  binding_rev INTEGER,
  input_rev TEXT NOT NULL,
  payload_json TEXT NOT NULL,
  checkpoint_json TEXT,
  state TEXT NOT NULL CHECK(state IN
    ('queued','running','paused','needs_review','done','failed','cancelled')),
  CHECK((instance_id IS NULL) = (binding_rev IS NULL)),
  UNIQUE(kind, dedup_key, input_rev)
);

CREATE TABLE IF NOT EXISTS filing_events (
  device_id TEXT NOT NULL,
  root_id TEXT NOT NULL,
  rule_id TEXT NOT NULL,
  fact_seq INTEGER NOT NULL,
  job_count INTEGER NOT NULL CHECK(job_count>=0),
  sealed INTEGER NOT NULL CHECK(sealed IN (0,1)),
  PRIMARY KEY(device_id, root_id, rule_id, fact_seq)
);

CREATE TABLE IF NOT EXISTS filing_event_jobs (
  device_id TEXT NOT NULL,
  root_id TEXT NOT NULL,
  rule_id TEXT NOT NULL,
  fact_seq INTEGER NOT NULL,
  job_id TEXT NOT NULL REFERENCES jobs(job_id),
  PRIMARY KEY(device_id, root_id, rule_id, fact_seq, job_id),
  FOREIGN KEY(device_id, root_id, rule_id, fact_seq)
    REFERENCES filing_events(device_id, root_id, rule_id, fact_seq)
);

CREATE TABLE IF NOT EXISTS file_digests (
  volume_scope TEXT NOT NULL,
  file_id TEXT NOT NULL,
  incarnation TEXT NOT NULL,
  scan_gen INTEGER NOT NULL,
  content_rev INTEGER NOT NULL,
  size_bytes INTEGER NOT NULL CHECK(size_bytes>=0),
  plain_sha256 TEXT,
  verified_at_ms INTEGER,
  state TEXT NOT NULL CHECK(state IN ('pending','verified','unavailable')),
  CHECK(state!='verified' OR (plain_sha256 IS NOT NULL AND length(plain_sha256)=64
    AND verified_at_ms IS NOT NULL)),
  PRIMARY KEY(volume_scope, file_id, incarnation)
);
CREATE INDEX IF NOT EXISTS idx_equal_content ON file_digests(size_bytes, plain_sha256) WHERE state='verified';

CREATE INDEX IF NOT EXISTS idx_children ON entries(parent_entry_id, lifecycle, name, entry_id);
CREATE INDEX IF NOT EXISTS idx_member_asset ON collection_members(asset_id, present, collection_id);
CREATE INDEX IF NOT EXISTS idx_fact_lookup ON facts(field_key, asset_id, changed_seq);
CREATE INDEX IF NOT EXISTS idx_revision_blob ON asset_revisions(blob_id, asset_id);

CREATE TABLE IF NOT EXISTS asset_relations (
  group_id TEXT NOT NULL,
  role TEXT NOT NULL,
  asset_id TEXT NOT NULL,
  PRIMARY KEY(group_id, role, asset_id)
);

CREATE TABLE IF NOT EXISTS entities (
  entity_id TEXT PRIMARY KEY,
  kind TEXT NOT NULL,
  display_name TEXT NOT NULL,
  redirect_id TEXT,
  changed_seq INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS operation_receipts (
  receipt_id TEXT PRIMARY KEY,
  op_id TEXT NOT NULL REFERENCES operations(op_id),
  space_id TEXT NOT NULL,
  request_digest TEXT NOT NULL,
  receipt_kind TEXT NOT NULL CHECK(receipt_kind IN ('local_acceptance','terminal')),
  status TEXT NOT NULL CHECK(status IN
    ('accepted_local','pending_publish','committed_local','committed_remote','conflict','rejected','needs_review')),
  decision_source TEXT CHECK(decision_source IN ('local','publisher')),
  decision_epoch TEXT,
  decision_seq INTEGER,
  result_json TEXT NOT NULL,
  UNIQUE(op_id, receipt_kind),
  UNIQUE(space_id, decision_seq),
  UNIQUE(space_id, decision_epoch, decision_seq),
  CHECK((receipt_kind='local_acceptance' AND decision_source IS NULL
      AND decision_epoch IS NULL AND decision_seq IS NULL
      AND status IN ('accepted_local','pending_publish','needs_review'))
    OR (receipt_kind='terminal' AND status IN ('committed_local','conflict','rejected')
      AND decision_source='local' AND decision_epoch IS NULL AND decision_seq IS NULL)
    OR (receipt_kind='terminal' AND status IN ('committed_remote','conflict','rejected')
      AND decision_source='publisher'
      AND decision_epoch IS NOT NULL AND decision_seq IS NOT NULL))
);

CREATE TABLE IF NOT EXISTS history_points (
  point_id TEXT PRIMARY KEY,
  parent_point_id TEXT REFERENCES history_points(point_id),
  started_at_ms INTEGER NOT NULL,
  finished_at_ms INTEGER,
  scope_json TEXT NOT NULL,
  consistency TEXT NOT NULL,
  state TEXT NOT NULL,
  pinned INTEGER NOT NULL DEFAULT 0 CHECK(pinned IN (0,1))
);

CREATE TABLE IF NOT EXISTS history_layers (
  point_id TEXT NOT NULL REFERENCES history_points(point_id),
  root_id TEXT NOT NULL,
  layer TEXT NOT NULL CHECK(layer IN ('content','placement','semantic')),
  state TEXT NOT NULL CHECK(state IN ('verified','partial','unavailable','expired')),
  backend TEXT NOT NULL,
  manifest_ref TEXT,
  manifest_digest TEXT,
  cutoff_seq INTEGER,
  captured_at_ms INTEGER NOT NULL,
  PRIMARY KEY(point_id, root_id, layer)
);

CREATE TABLE IF NOT EXISTS link_splits (
  split_id TEXT PRIMARY KEY,
  asset_id TEXT NOT NULL,
  entry_id TEXT NOT NULL,
  before_ref TEXT,
  after_ref TEXT,
  evidence_json TEXT NOT NULL,
  decision TEXT,
  state TEXT NOT NULL,
  progress_json TEXT NOT NULL
);

-- Derived/extension tables for sync commit chains, backup manifests, field registry, and FTS5.
CREATE TABLE IF NOT EXISTS field_registry (
  field_key TEXT PRIMARY KEY,
  value_type TEXT NOT NULL,
  cardinality TEXT NOT NULL CHECK(cardinality IN ('single','multi')),
  unit TEXT,
  scope TEXT NOT NULL,
  allowed_ops_json TEXT NOT NULL,
  searchable INTEGER NOT NULL CHECK(searchable IN (0,1)),
  sensitive INTEGER NOT NULL CHECK(sensitive IN (0,1)),
  version INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS sync_commits (
  space_id TEXT NOT NULL,
  epoch TEXT NOT NULL,
  seq INTEGER NOT NULL,
  commit_hash TEXT NOT NULL,
  parent_hash TEXT,
  snapshot_ref TEXT,
  snapshot_seq INTEGER NOT NULL,
  segments_json TEXT NOT NULL,
  inventory_ref TEXT NOT NULL,
  receipts_ref TEXT NOT NULL,
  created_at_ms INTEGER NOT NULL,
  PRIMARY KEY(space_id, epoch, seq),
  UNIQUE(space_id, seq)
);

CREATE TABLE IF NOT EXISTS backup_manifests (
  backup_id TEXT PRIMARY KEY REFERENCES backups(backup_id),
  space_id TEXT NOT NULL,
  commit_epoch TEXT NOT NULL,
  commit_seq INTEGER NOT NULL,
  commit_hash TEXT NOT NULL,
  manifest_json TEXT NOT NULL,
  completed INTEGER NOT NULL CHECK(completed IN (0,1)),
  completed_at_ms INTEGER
);

CREATE TABLE IF NOT EXISTS file_protections (
  volume_scope TEXT NOT NULL,
  file_id TEXT NOT NULL,
  incarnation TEXT NOT NULL,
  role TEXT NOT NULL CHECK(role IN ('working','pinned_keep','independent_backup','history','staging','conflict','cache','placeholder')),
  reason TEXT,
  PRIMARY KEY(volume_scope, file_id, incarnation, role)
);

CREATE TABLE IF NOT EXISTS filing_exceptions (
  device_id TEXT NOT NULL,
  root_id TEXT NOT NULL,
  rule_id TEXT NOT NULL,
  scope_kind TEXT NOT NULL CHECK(scope_kind IN ('rule','bucket','asset_bucket')),
  target_id TEXT NOT NULL,
  created_at_ms INTEGER NOT NULL,
  PRIMARY KEY(device_id, root_id, rule_id, scope_kind, target_id)
);

CREATE TABLE IF NOT EXISTS command_plans (
  plan_id TEXT PRIMARY KEY,
  space_id TEXT NOT NULL,
  intent_json TEXT NOT NULL,
  expected_revs_json TEXT NOT NULL,
  effects_json TEXT NOT NULL,
  blockers_json TEXT NOT NULL,
  expires_at_ms INTEGER NOT NULL,
  consumed INTEGER NOT NULL DEFAULT 0 CHECK(consumed IN (0,1))
);

CREATE TABLE IF NOT EXISTS local_counters (
  name TEXT PRIMARY KEY,
  val INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS search_docs (
  asset_id TEXT PRIMARY KEY,
  space_id TEXT NOT NULL,
  title TEXT NOT NULL,
  body TEXT NOT NULL,
  bigrams TEXT NOT NULL
);
CREATE VIRTUAL TABLE IF NOT EXISTS search_fts USING fts5(
  asset_id UNINDEXED,
  title,
  body,
  bigrams,
  tokenize='unicode61'
);
