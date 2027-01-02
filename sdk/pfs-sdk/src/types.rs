//! Feature-independent SDK DTO types for TDD v2.5 §6.3 and FFI bindings.
//!
//! These structs remain stable across `base`, `vault`, `filing`, `publisher`,
//! `backup`, and `full` builds so disabled features still expose the full
//! language-neutral interface and return `ErrorCode::FeatureDisabled` cleanly.

use pfs_model::{JobState, PfsError};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SdkConfig {
    pub space_id: String,
    pub device_id: String,
    pub host_id: String,
    pub db_path: Option<PathBuf>,
    pub space_dir: Option<PathBuf>,
    pub vault_id: Option<String>,
    pub staging_dir: Option<PathBuf>,
    pub acquire_writer_lock: bool,
}

impl SdkConfig {
    pub fn in_memory(space_id: impl Into<String>, device_id: impl Into<String>) -> Self {
        let device_id = device_id.into();
        let host_id = format!("host-{}", device_id);
        Self {
            space_id: space_id.into(),
            device_id,
            host_id,
            db_path: None,
            space_dir: None,
            vault_id: None,
            staging_dir: None,
            acquire_writer_lock: false,
        }
    }

    pub fn persistent(
        db_path: PathBuf,
        space_id: impl Into<String>,
        device_id: impl Into<String>,
    ) -> Self {
        let device_id = device_id.into();
        let host_id = format!("host-{}", device_id);
        let space_dir = db_path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .map(PathBuf::from);
        Self {
            space_id: space_id.into(),
            device_id,
            host_id,
            db_path: Some(db_path),
            space_dir,
            vault_id: None,
            staging_dir: None,
            acquire_writer_lock: false,
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SdkDeclaredCapabilities {
    pub read: bool,
    pub write_new: bool,
    pub conditional_create: bool,
    pub range_read: bool,
    pub multipart_upload: bool,
    pub list_parts: bool,
    pub exact_version_delete: bool,
    pub delete_termination_proof: bool,
    pub server_checksum: bool,
    pub quota: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SdkPluginDescriptor {
    pub plugin_id: String,
    pub plugin_version: String,
    pub plugin_api: u32,
    pub config_schema: u32,
    pub display_name: String,
    pub supported_platforms: Vec<String>,
    pub declared: SdkDeclaredCapabilities,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SdkCapabilityStatus {
    Available,
    Unsupported,
    Unauthorized,
    Unverified,
    Expired,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SdkCapabilityReport {
    pub device_id: String,
    pub instance_id: String,
    pub plugin_id: String,
    pub plugin_version: String,
    pub config_rev: i64,
    pub observed_at_ms: i64,
    pub expires_at_ms: i64,
    pub range_read: SdkCapabilityStatus,
    pub conditional_create: SdkCapabilityStatus,
    pub multipart_upload: SdkCapabilityStatus,
    pub list_parts: SdkCapabilityStatus,
    pub readback_verify: SdkCapabilityStatus,
    pub exact_version_delete: SdkCapabilityStatus,
    pub delete_termination_proof: SdkCapabilityStatus,
    pub quota: SdkCapabilityStatus,
    pub safe_for_publish: bool,
    pub safe_for_gc: bool,
    pub warnings: Vec<String>,
    pub test_artifacts: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SdkStorageInstanceState {
    pub instance_id: String,
    pub space_id: String,
    pub plugin_id: String,
    pub display_name: String,
    pub role: Option<String>,
    pub failure_domain: Option<String>,
    pub root_identity: String,
    pub state: String,
    pub binding_state: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProbeConsent {
    pub scope: String,
    pub allow_write_test: bool,
}

impl ProbeConsent {
    pub fn read_only(scope: impl Into<String>) -> Self {
        Self {
            scope: scope.into(),
            allow_write_test: false,
        }
    }

    pub fn with_write_test(scope: impl Into<String>) -> Self {
        Self {
            scope: scope.into(),
            allow_write_test: true,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SourceGrant {
    #[serde(alias = "sourceId")]
    pub source_id: String,
    #[serde(default, alias = "kind")]
    pub source_kind: String,
    #[serde(alias = "displayName")]
    pub display_name: String,
    #[serde(default, alias = "treeUriOrBucket")]
    pub grant_ref: String,
    #[serde(default)]
    pub root_path: Option<PathBuf>,
    #[serde(default = "default_true", alias = "isReadOnly")]
    pub read_only: bool,
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScanOptions {
    #[serde(default, alias = "followSymlinks")]
    pub follow_symlinks: bool,
    #[serde(default = "default_true")]
    pub recursive: bool,
    #[serde(default = "default_true", alias = "readOnly")]
    pub read_only: bool,
    /// When true and `grant.root_path` is provided, immediately execute a local POSIX scan
    /// (requires `filing` feature). When false, registers the source and enqueues a durable job.
    #[serde(default)]
    pub execute_local_scan: bool,
}

impl Default for ScanOptions {
    fn default() -> Self {
        Self {
            follow_symlinks: false,
            recursive: true,
            read_only: true,
            execute_local_scan: false,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SdkScanSummary {
    pub source_id: String,
    pub scan_rev: i64,
    pub files_seen: usize,
    pub unique_inodes: usize,
    pub skipped_symlinks: usize,
    pub skipped_errors: usize,
    pub missing_marked: usize,
    pub complete: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScanJobResult {
    pub job_id: String,
    pub source_id: String,
    pub state: JobState,
    pub summary: Option<SdkScanSummary>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ExpectedRevs {
    pub base_rev: Option<i64>,
    pub expected_name_rev: Option<i64>,
    pub expected_parent_rev: Option<i64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReadPurpose {
    Preview,
    Thumbnail,
    Stream,
    Export,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReadHandle {
    pub handle_id: String,
    pub asset_id: String,
    pub rev_id: Option<String>,
    pub blob_id: Option<String>,
    pub generation_id: Option<String>,
    pub instance_id: Option<String>,
    pub total_plain_bytes: u64,
    pub served_from_cache: bool,
    pub purpose: ReadPurpose,
    pub closed: bool,
}

/// Thread-safe cooperative cancellation token propagated into content reads (§6.3).
#[derive(Debug, Clone, Default)]
pub struct CancelToken {
    cancelled: Arc<AtomicBool>,
}

impl CancelToken {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::SeqCst);
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::SeqCst)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ContentReadResult {
    pub bytes: Vec<u8>,
    pub eof: bool,
    pub is_partial_slice: bool,
    pub degraded_full_download: bool,
    pub from_cache: bool,
    pub total_plain_bytes: u64,
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JobInfo {
    pub job_id: String,
    pub kind: String,
    pub dedup_key: String,
    pub instance_id: Option<String>,
    pub binding_rev: Option<i64>,
    pub input_rev: String,
    pub payload_json: String,
    pub checkpoint_json: Option<String>,
    pub state: JobState,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RestoreTarget {
    pub vault_id: String,
    pub scope: String,
    #[serde(default)]
    pub allow_partial: bool,
    #[serde(default)]
    pub export_dir: Option<PathBuf>,
    #[serde(default)]
    pub expected_plain_digests: Option<BTreeMap<String, String>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SdkRecoveryItemIssue {
    pub category: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub asset_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rev_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blob_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub generation_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_instance_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub locator: Option<String>,
    pub detail: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SdkRecoveryCounts {
    pub expected_assets: usize,
    pub found_assets: usize,
    pub recovered_assets: usize,
    pub expected_revisions: usize,
    pub found_revisions: usize,
    pub recovered_revisions: usize,
    pub expected_blobs: usize,
    pub found_blobs: usize,
    pub recovered_blobs: usize,
    pub expected_collections: usize,
    pub recovered_collections: usize,
    pub expected_views: usize,
    pub recovered_views: usize,
    pub expected_facts: usize,
    pub recovered_facts: usize,
    pub expected_events: usize,
    pub replayed_events: usize,
}

/// Complete accounting report aligned with TDD v2.5 §9.2 (`RecoveryReport`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IntegrityReport {
    pub space_id: String,
    pub vault_id: String,
    pub tool_version: String,
    pub allow_partial: bool,
    pub complete: bool,
    pub counts: SdkRecoveryCounts,
    pub missing_objects: Vec<SdkRecoveryItemIssue>,
    pub duplicate_objects: Vec<SdkRecoveryItemIssue>,
    pub verification_failures: Vec<SdkRecoveryItemIssue>,
    pub unresolved_conflicts: Vec<SdkRecoveryItemIssue>,
    pub disconnected_sources: Vec<SdkRecoveryItemIssue>,
    pub unknown_fields: Vec<SdkRecoveryItemIssue>,
    pub permission_errors: Vec<SdkRecoveryItemIssue>,
    pub skipped_reasons: Vec<String>,
}

impl IntegrityReport {
    pub fn total_issues(&self) -> usize {
        self.missing_objects.len()
            + self.duplicate_objects.len()
            + self.verification_failures.len()
            + self.unresolved_conflicts.len()
            + self.disconnected_sources.len()
            + self.unknown_fields.len()
            + self.permission_errors.len()
    }

    pub fn to_json(&self) -> String {
        serde_json::to_string_pretty(self).unwrap_or_else(|_| "{}".into())
    }

    pub fn to_human_summary(&self) -> String {
        let status = if self.complete {
            "COMPLETE"
        } else if self.allow_partial {
            "PARTIAL (allow_partial=true)"
        } else {
            "INCOMPLETE (FAILED)"
        };
        let mut out = format!(
            "Recovery Report [{}] space={} vault={} tool={}\n\
             assets={}/{}/{} revisions={}/{}/{} blobs={}/{}/{} collections={}/{} views={}/{} facts={}/{} events={}/{}\n\
             issues: total={} (missing={}, duplicate={}, verify_fail={}, conflicts={}, disconnected_sources={}, unknown_fields={}, permission={})",
            status,
            self.space_id,
            self.vault_id,
            self.tool_version,
            self.counts.recovered_assets,
            self.counts.found_assets,
            self.counts.expected_assets,
            self.counts.recovered_revisions,
            self.counts.found_revisions,
            self.counts.expected_revisions,
            self.counts.recovered_blobs,
            self.counts.found_blobs,
            self.counts.expected_blobs,
            self.counts.recovered_collections,
            self.counts.expected_collections,
            self.counts.recovered_views,
            self.counts.expected_views,
            self.counts.recovered_facts,
            self.counts.expected_facts,
            self.counts.replayed_events,
            self.counts.expected_events,
            self.total_issues(),
            self.missing_objects.len(),
            self.duplicate_objects.len(),
            self.verification_failures.len(),
            self.unresolved_conflicts.len(),
            self.disconnected_sources.len(),
            self.unknown_fields.len(),
            self.permission_errors.len(),
        );
        for (label, list) in [
            ("missing", &self.missing_objects),
            ("duplicate", &self.duplicate_objects),
            ("verify_fail", &self.verification_failures),
            ("conflict", &self.unresolved_conflicts),
            ("disconnected_source", &self.disconnected_sources),
            ("unknown_field", &self.unknown_fields),
            ("permission", &self.permission_errors),
        ] {
            for item in list {
                out.push_str(&format!(
                    "\n  - [{}] asset={:?} rev={:?} blob={:?} provider={:?} locator={:?}: {}",
                    label,
                    item.asset_id,
                    item.rev_id,
                    item.blob_id,
                    item.provider_instance_id,
                    item.locator,
                    item.detail
                ));
            }
        }
        out
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RestorePlan {
    pub plan_id: String,
    pub root_id: String,
    pub space_id: String,
    pub vault_id: String,
    pub scope: String,
    pub allow_partial: bool,
    pub report: IntegrityReport,
}

#[derive(Debug, Clone)]
pub struct RestoreVerificationError {
    pub error: PfsError,
    pub report: Option<IntegrityReport>,
}

impl std::fmt::Display for RestoreVerificationError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if let Some(ref rep) = self.report {
            write!(f, "{}", rep.to_human_summary())
        } else {
            write!(f, "{}", self.error)
        }
    }
}

impl std::error::Error for RestoreVerificationError {}

impl From<PfsError> for RestoreVerificationError {
    fn from(error: PfsError) -> Self {
        Self {
            error,
            report: None,
        }
    }
}

impl From<RestoreVerificationError> for PfsError {
    fn from(val: RestoreVerificationError) -> Self {
        val.error
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExportedFileRecord {
    pub asset_id: String,
    pub rev_id: String,
    pub blob_id: String,
    pub exported_rel_path: String,
    pub plain_size: u64,
    pub plain_sha256: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExportRecoveryResult {
    pub export_dir: String,
    pub catalog_export_path: String,
    pub report_path: String,
    pub checksums_path: String,
    pub exported_files: Vec<ExportedFileRecord>,
    pub report: IntegrityReport,
}

#[cfg(feature = "vault")]
impl From<pfs_storage_contract::DeclaredCapabilities> for SdkDeclaredCapabilities {
    fn from(v: pfs_storage_contract::DeclaredCapabilities) -> Self {
        Self {
            read: v.read,
            write_new: v.write_new,
            conditional_create: v.conditional_create,
            range_read: v.range_read,
            multipart_upload: v.multipart_upload,
            list_parts: v.list_parts,
            exact_version_delete: v.exact_version_delete,
            delete_termination_proof: v.delete_termination_proof,
            server_checksum: v.server_checksum,
            quota: v.quota,
        }
    }
}

#[cfg(feature = "vault")]
impl From<pfs_storage_contract::PluginDescriptor> for SdkPluginDescriptor {
    fn from(v: pfs_storage_contract::PluginDescriptor) -> Self {
        Self {
            plugin_id: v.plugin_id,
            plugin_version: v.plugin_version,
            plugin_api: v.plugin_api,
            config_schema: v.config_schema,
            display_name: v.display_name,
            supported_platforms: v.supported_platforms,
            declared: v.declared.into(),
        }
    }
}

#[cfg(feature = "vault")]
impl From<pfs_storage_contract::CapabilityStatus> for SdkCapabilityStatus {
    fn from(v: pfs_storage_contract::CapabilityStatus) -> Self {
        match v {
            pfs_storage_contract::CapabilityStatus::Available => Self::Available,
            pfs_storage_contract::CapabilityStatus::Unsupported => Self::Unsupported,
            pfs_storage_contract::CapabilityStatus::Unauthorized => Self::Unauthorized,
            pfs_storage_contract::CapabilityStatus::Unverified => Self::Unverified,
            pfs_storage_contract::CapabilityStatus::Expired => Self::Expired,
        }
    }
}

#[cfg(feature = "vault")]
impl From<pfs_storage_contract::CapabilityReport> for SdkCapabilityReport {
    fn from(v: pfs_storage_contract::CapabilityReport) -> Self {
        Self {
            device_id: v.device_id,
            instance_id: v.instance_id,
            plugin_id: v.plugin_id,
            plugin_version: v.plugin_version,
            config_rev: v.config_rev,
            observed_at_ms: v.observed_at_ms,
            expires_at_ms: v.expires_at_ms,
            range_read: v.range_read.into(),
            conditional_create: v.conditional_create.into(),
            multipart_upload: v.multipart_upload.into(),
            list_parts: v.list_parts.into(),
            readback_verify: v.readback_verify.into(),
            exact_version_delete: v.exact_version_delete.into(),
            delete_termination_proof: v.delete_termination_proof.into(),
            quota: v.quota.into(),
            safe_for_publish: v.safe_for_publish,
            safe_for_gc: v.safe_for_gc,
            warnings: v.warnings,
            test_artifacts: v.test_artifacts,
        }
    }
}

#[cfg(feature = "filing")]
impl From<pfs_facets::ScanSummary> for SdkScanSummary {
    fn from(v: pfs_facets::ScanSummary) -> Self {
        Self {
            source_id: v.source_id,
            scan_rev: v.scan_rev,
            files_seen: v.files_seen,
            unique_inodes: v.unique_inodes,
            skipped_symlinks: v.skipped_symlinks,
            skipped_errors: v.skipped_errors,
            missing_marked: v.missing_marked,
            complete: v.complete,
        }
    }
}

#[cfg(feature = "vault")]
impl From<pfs_transfer::RecoveryItemIssue> for SdkRecoveryItemIssue {
    fn from(v: pfs_transfer::RecoveryItemIssue) -> Self {
        Self {
            category: v.category,
            asset_id: v.asset_id,
            rev_id: v.rev_id,
            blob_id: v.blob_id,
            generation_id: v.generation_id,
            provider_instance_id: v.provider_instance_id,
            locator: v.locator,
            detail: v.detail,
        }
    }
}

#[cfg(feature = "vault")]
impl From<pfs_transfer::RecoveryCounts> for SdkRecoveryCounts {
    fn from(v: pfs_transfer::RecoveryCounts) -> Self {
        Self {
            expected_assets: v.expected_assets,
            found_assets: v.found_assets,
            recovered_assets: v.recovered_assets,
            expected_revisions: v.expected_revisions,
            found_revisions: v.found_revisions,
            recovered_revisions: v.recovered_revisions,
            expected_blobs: v.expected_blobs,
            found_blobs: v.found_blobs,
            recovered_blobs: v.recovered_blobs,
            expected_collections: v.expected_collections,
            recovered_collections: v.recovered_collections,
            expected_views: v.expected_views,
            recovered_views: v.recovered_views,
            expected_facts: v.expected_facts,
            recovered_facts: v.recovered_facts,
            expected_events: v.expected_events,
            replayed_events: v.replayed_events,
        }
    }
}

#[cfg(feature = "vault")]
impl From<pfs_transfer::RecoveryReport> for IntegrityReport {
    fn from(v: pfs_transfer::RecoveryReport) -> Self {
        Self {
            space_id: v.space_id,
            vault_id: v.vault_id,
            tool_version: v.tool_version,
            allow_partial: v.allow_partial,
            complete: v.complete,
            counts: v.counts.into(),
            missing_objects: v.missing_objects.into_iter().map(Into::into).collect(),
            duplicate_objects: v.duplicate_objects.into_iter().map(Into::into).collect(),
            verification_failures: v.verification_failures.into_iter().map(Into::into).collect(),
            unresolved_conflicts: v.unresolved_conflicts.into_iter().map(Into::into).collect(),
            disconnected_sources: v.disconnected_sources.into_iter().map(Into::into).collect(),
            unknown_fields: v.unknown_fields.into_iter().map(Into::into).collect(),
            permission_errors: v.permission_errors.into_iter().map(Into::into).collect(),
            skipped_reasons: v.skipped_reasons,
        }
    }
}
