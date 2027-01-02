/**
 * Typed domain contract matching Rust crates (`core/model`, `core/facets`,
 * `storage/contract`), `contracts/command-schemas-v2.json`, and TDD v2.5.
 */

export type ThemeMode = 'light' | 'dark';

export type SpaceSection =
  | 'origin'
  | 'facets'
  | 'collections'
  | 'views'
  | 'albums'
  | 'inbox'
  | 'trash';

export type GovernanceSection = 'dedup' | 'splits' | 'receipts' | 'storage';

export type NavSection = SpaceSection | GovernanceSection;

export type ViewLayout = 'list' | 'grid' | 'timeline';

export type AssetKind = 'image' | 'video' | 'document' | 'audio' | 'archive';

export type LifecycleState = 'active' | 'trashed';

export type EntryOrigin = 'manual' | 'observed' | 'auto' | 'managed';

export type SourceAvailability = 'online' | 'offline' | 'denied' | 'incomplete';

export type OperationState =
  | 'accepted_local'
  | 'pending_publish'
  | 'committed_local'
  | 'committed_remote'
  | 'conflict'
  | 'rejected'
  | 'needs_review';

export type ReceiptKind = 'local_acceptance' | 'terminal';

export type DecisionSource = 'local' | 'publisher';

export type VerificationLevel =
  | 'unverified'
  | 'stat'
  | 'source_transfer_digest'
  | 'destination_cipher_readback'
  | 'decrypt_plaintext';

export type FactStatus =
  | 'processed'
  | 'not_applicable'
  | 'no_value'
  | 'failed'
  | 'unprocessed';

export type FactSource =
  | 'manual'
  | 'confirmed_extract'
  | 'file_metadata'
  | 'ai_suggestion'
  | 'fallback';

export type StorageRole = 'primary' | 'replica' | 'backup';

export type CapabilityStatus =
  | 'available'
  | 'unsupported'
  | 'unauthorized'
  | 'unverified'
  | 'expired';

export type HistoryLayer = 'content' | 'placement' | 'semantic';

export type HistoryLayerState = 'verified' | 'partial' | 'unavailable' | 'expired';

export type ProtectionRole =
  | 'working'
  | 'pinned_keep'
  | 'independent_backup'
  | 'history'
  | 'staging'
  | 'conflict'
  | 'cache'
  | 'placeholder';

export type SplitKind = 'inplace_write' | 'temp_replace_split' | 'unchanged';

export type SplitResolutionDecision =
  | 'adopt_b_as_new_version'
  | 'fork_b_independent_asset'
  | 'restore_a_keep_b'
  | 'defer';

export type FacetDimensionKey =
  | 'person.id'
  | 'photo.place'
  | 'core.year'
  | 'core.month'
  | 'core.kind'
  | 'collection.id';

export interface QueryAnchor {
  epoch: string | null;
  seq: number;
  local_scan_rev: number;
  rule_rev: string;
  policy_rev: number;
  time_bucket: string;
}

export interface LocationEntry {
  entry_id: string;
  parent_entry_id: string | null;
  display_path: string;
  name: string;
  origin: EntryOrigin;
  volume_scope: string | null;
  file_id: string | null;
  nlink_observed: number | null;
  availability: SourceAvailability;
  name_rev: number;
  parent_rev: number;
  disambiguated_from?: string;
  is_primary_display?: boolean;
}

export interface FactState {
  field_key: string;
  label: string;
  status: FactStatus;
  value: string | string[] | number | boolean | null;
  source: FactSource;
  confidence: number | null;
  note?: string;
}

export interface PredicateSpec {
  key: string;
  forward_label: string;
  reverse_label: string;
  symmetric: boolean;
}

export interface EntityEdgeView {
  edge_id: string;
  src_type: 'asset' | 'person' | 'place' | 'event' | 'org';
  src_id: string;
  src_label: string;
  predicate: string;
  dst_type: 'asset' | 'person' | 'place' | 'event' | 'org';
  dst_id: string;
  dst_label: string;
  category: 'association' | 'reference';
  source: FactSource;
  confirmed: boolean;
  rev_hint?: string;
  caveat?: string;
}

export interface AssetRecord {
  asset_id: string;
  space_id: string;
  kind: AssetKind;
  lifecycle: LifecycleState;
  display_name: string;
  disambiguated_name?: string;
  size_bytes: number;
  mime_label: string;
  when_iso: string;
  year: string;
  month: string;
  is_managed: boolean;
  current_rev_id: string | null;
  blob_id: string | null;
  shared_blob_with?: string[];
  backup_covered: boolean;
  backup_instance_label?: string;
  verification_level: VerificationLevel;
  operation_state: OperationState;
  protection_roles: ProtectionRole[];
  source_root_id: string;
  source_availability: SourceAvailability;
  entries: LocationEntry[];
  collection_ids: string[];
  labels: string[];
  facts: FactState[];
  persons: string[]; // confirmed person IDs
  place: string | null; // photo.place ONLY (never inferred from collection!)
  place_status: FactStatus;
  person_status: FactStatus;
  month_status: FactStatus;
  kind_status: FactStatus;
  thumb_variant: 'westlake' | 'video-lake' | 'invoice' | 'contract' | 'sheet' | 'notes' | 'scan' | 'draft' | 'raw' | 'inbox-photo';
  duplicate_group_id?: string;
  similar_count?: number;
  inbox_import_id?: string;
  inbox_stage?: 'staged' | 'hashing' | 'uploading' | 'awaiting_receipt';
  trashed_at?: string;
  trash_reason?: string;
  summary_note?: string;
}

export interface OriginRoot {
  root_id: string;
  label: string;
  path: string;
  mode: 'in_place_readonly' | 'managed_tree';
  availability: SourceAvailability;
  last_scan_at: string;
  volume_scope: string;
  file_count: number;
  note: string;
}

export interface CollectionItem {
  collection_id: string;
  title: string;
  description: string;
  is_album: boolean;
  synced: boolean;
  local_only_count: number;
}

export interface SavedViewItem {
  view_id: string;
  title: string;
  rule_rev: string;
  scope: 'local' | 'managed';
  description: string;
  ast: Record<string, unknown>;
  asset_ids: string[];
  unknown_note: string;
  analyzers_needed: string[];
}

export interface FacetSelection {
  dimension: FacetDimensionKey;
  value: string; // '__UNKNOWN__' for unknown bucket
  label: string;
  is_unknown: boolean;
}

export interface FacetBucket {
  dimension: FacetDimensionKey;
  bucket_id: string;
  label: string;
  count: number;
  is_unknown: boolean;
  unknown_breakdown?: Partial<Record<Exclude<FactStatus, 'processed'>, number>>;
}

export interface OperationCommand {
  op_id: string;
  space_id: string;
  actor_device: string;
  command_schema: 1 | 2;
  payload_schema: 1 | 2;
  entity: string;
  entity_id: string;
  kind: string;
  base_rev?: number;
  expected_name_rev?: number;
  expected_parent_rev?: number;
  payload: Record<string, unknown>;
}

export interface CommandReceiptRecord {
  op_id: string;
  title: string;
  kind: string;
  command_schema: 1 | 2;
  entity_id: string;
  asset_id?: string;
  actor_device: string;
  request_digest: string;
  receipt_kind: ReceiptKind;
  decision_source: DecisionSource | null;
  state: OperationState;
  backup_covered?: boolean;
  epoch: string | null;
  seq: number | null;
  expected_name_rev?: number;
  expected_parent_rev?: number;
  base_rev?: number;
  created_at: string;
  detail: string;
  error_code?: string;
  conflict_pair?: {
    field: string;
    ours: string;
    theirs: string;
    remote_device: string;
    remote_seq: number;
  };
  command_json: OperationCommand;
}

export interface DedupFileRecord {
  record_id: string;
  volume_scope: string;
  file_id: string;
  incarnation: string;
  size_bytes: number;
  entries: string[];
  role: 'working' | 'independent_backup' | 'history';
  is_pinned_keep: boolean;
  verified: boolean;
  online: boolean;
  partial_selection: boolean;
  display_note: string;
}

export interface DedupGroupView {
  group_id: string;
  label: string;
  size_bytes: number;
  plain_sha256: string;
  records: DedupFileRecord[];
  similar_note?: string;
  actual_reclaimable_bytes: number | null;
  reclaim_unknown_reason: string;
}

export interface LinkSplitRecord {
  split_id: string;
  asset_id: string;
  title: string;
  kind: SplitKind;
  state: 'pending_review' | 'resolved';
  decision: SplitResolutionDecision | null;
  detected_at: string;
  edited_entry: string;
  untouched_entries: string[];
  before: {
    file_id: string;
    rev_label: string;
    sha256: string;
    size_bytes: number;
    modified_at: string;
  };
  after: {
    file_id: string;
    rev_label: string;
    sha256: string;
    size_bytes: number;
    modified_at: string;
  };
  diff_summary: string;
  selected_paths?: string[];
}

export interface HistoryLayerStatus {
  layer: HistoryLayer;
  state: HistoryLayerState;
  backend: string;
  cutoff_seq: number;
  detail: string;
  diff_items: {
    change: 'add' | 'overwrite' | 'remove' | 'missing' | 'hardlink';
    path_or_label: string;
    detail: string;
  }[];
}

export interface HistoryPointView {
  point_id: string;
  parent_point_id: string | null;
  label: string;
  captured_at: string;
  consistency: 'single_root_best_effort' | 'atomic_verified' | 'partial_multi_volume';
  pinned: boolean;
  covered_roots: string[];
  layers: Record<HistoryLayer, HistoryLayerStatus>;
  caveat?: string;
}

export interface StorageInstanceView {
  instance_id: string;
  display_name: string;
  plugin_id: 'local' | 's3' | 'webdav';
  plugin_version: string;
  role: StorageRole;
  failure_domain: string;
  root_identity: string;
  endpoint_summary: string;
  config_rev: number;
  observed_at: string;
  expires_at: string;
  read_only: boolean;
  allow_delete: boolean;
  counts_as_independent_backup: boolean;
  overlap_warning?: string;
  quota_label: string;
  safe_for_publish: boolean;
  safe_for_gc: boolean;
  capabilities: {
    range_read: CapabilityStatus;
    conditional_create: CapabilityStatus;
    multipart_upload: CapabilityStatus;
    list_parts: CapabilityStatus;
    readback_verify: CapabilityStatus;
    exact_version_delete: CapabilityStatus;
    delete_termination_proof: CapabilityStatus;
    quota: CapabilityStatus;
  };
  warnings: string[];
  test_artifacts: string[];
}

export interface RuntimeStatus {
  mode: 'mock' | 'tauri-live';
  shellLabel: string;
  sdkApi: number;
  pluginApi: number;
  dbSchemaVersion: number;
  reason: string;
}

export interface CommandPreviewInput {
  title: string;
  kind: string;
  entity: string;
  entity_id: string;
  asset_id?: string;
  command_schema: 1 | 2;
  payload: Record<string, unknown>;
  expected_name_rev?: number;
  expected_parent_rev?: number;
  base_rev?: number;
  is_managed: boolean;
  scope_summary: string;
  affected_count: number;
  consequence_text: string;
  simulate_outcome?: 'auto' | 'conflict' | 'needs_review';
}

export interface WorkspaceSnapshot {
  space_id: string;
  space_name: string;
  anchor: QueryAnchor;
  origin_roots: OriginRoot[];
  collections: CollectionItem[];
  saved_views: SavedViewItem[];
  assets: AssetRecord[];
  edges: EntityEdgeView[];
  predicates: PredicateSpec[];
  receipts: CommandReceiptRecord[];
  dedup_groups: DedupGroupView[];
  dedup_stats: {
    total_full_reads: number;
    total_prefilter_reads: number;
    skipped_unique_size_files: number;
    hardlink_collapsed_entries: number;
  };
  link_splits: LinkSplitRecord[];
  history_points: HistoryPointView[];
  storage_instances: StorageInstanceView[];
}
