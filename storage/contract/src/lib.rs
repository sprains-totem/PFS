//! Unified StorageProvider contract aligned with TDD v2.5 §7.4.

use pfs_model::{EvidenceKind, PfsResult};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PluginDescriptor {
    pub plugin_id: String,
    pub plugin_version: String,
    pub plugin_api: u32,
    pub config_schema: u32,
    pub display_name: String,
    pub supported_platforms: Vec<String>,
    pub declared: DeclaredCapabilities,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct DeclaredCapabilities {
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

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CapabilityStatus {
    Available,
    Unsupported,
    Unauthorized,
    Unverified,
    Expired,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CapabilityReport {
    pub device_id: String,
    pub instance_id: String,
    pub plugin_id: String,
    pub plugin_version: String,
    pub config_rev: i64,
    pub observed_at_ms: i64,
    pub expires_at_ms: i64,
    pub range_read: CapabilityStatus,
    pub conditional_create: CapabilityStatus,
    pub multipart_upload: CapabilityStatus,
    pub list_parts: CapabilityStatus,
    pub readback_verify: CapabilityStatus,
    pub exact_version_delete: CapabilityStatus,
    pub delete_termination_proof: CapabilityStatus,
    pub quota: CapabilityStatus,
    pub safe_for_publish: bool,
    pub safe_for_gc: bool,
    pub warnings: Vec<String>,
    pub test_artifacts: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DeviceBinding {
    pub device_id: String,
    pub instance_id: String,
    pub plugin_id: String,
    pub root_identity: String,
    pub config_rev: i64,
    pub read_only: bool,
    pub allow_delete: bool,
    pub params: BTreeMap<String, String>,
    /// Secret credential reference (never logged in plain output).
    #[serde(default)]
    pub credential_secret: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StorageTarget {
    pub instance_id: String,
    pub scope: String,
    pub locator: String,
    pub expected_version: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ObjectInfo {
    pub locator: String,
    pub size_bytes: u64,
    pub version_id: Option<String>,
    pub etag: Option<String>,
    pub is_weak_etag: bool,
    pub server_sha256: Option<String>,
    pub last_modified_ms: Option<i64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ListPage {
    pub items: Vec<ObjectInfo>,
    pub next_cursor: Option<String>,
    pub truncated: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CreatePolicy {
    /// Fail if object already exists (immutable create-only publish).
    CreateNewOnly,
    /// Only allowed when an exact precondition version/etag matches.
    IfMatch,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WriteEvidence {
    pub locator: String,
    pub size_bytes: u64,
    pub version_id: Option<String>,
    pub etag: Option<String>,
    pub is_weak_etag: bool,
    pub cipher_sha256: Option<String>,
    pub conditional_enforced: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UploadSessionRef {
    pub session_id: String,
    pub locator: String,
    pub instance_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ConfirmedPart {
    pub part_number: u32,
    pub size_bytes: u64,
    pub etag: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UploadProgress {
    pub session: UploadSessionRef,
    pub confirmed_parts: Vec<ConfirmedPart>,
    pub contiguous_bytes: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProviderEvidence {
    pub info: ObjectInfo,
    pub raw_request_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DeletePrecondition {
    pub expected_version: String,
    pub expected_etag: Option<String>,
    pub allow_weak_etag: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum DeleteOutcome {
    Completed {
        delete_request_id: String,
        target_version: String,
    },
    /// ONLY permitted when the provider proves the request did NOT take effect and will NOT execute late.
    Refused {
        delete_request_id: String,
        evidence_kind: EvidenceKind,
        proof_json: String,
    },
    /// Generic failure, timeout, dropped connection, or accepted-but-unproven cancel.
    Unknown {
        delete_request_id: Option<String>,
        reason: String,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum DeleteStatusEvidence {
    Completed {
        delete_request_id: String,
        observed_at_ms: i64,
    },
    CancelledTerminal {
        delete_request_id: String,
        proof_json: String,
        observed_at_ms: i64,
    },
    ExecutionFailedNoEffect {
        delete_request_id: String,
        evidence_kind: EvidenceKind,
        proof_json: String,
        observed_at_ms: i64,
    },
    StillInFlightOrUnknown {
        delete_request_id: String,
        reason: String,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QuotaInfo {
    pub total_bytes: Option<u64>,
    pub used_bytes: Option<u64>,
    pub available_bytes: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RangeReadResult {
    pub bytes: Vec<u8>,
    /// True only if server returned genuine partial slice (HTTP 206 + matching Content-Range).
    pub is_partial_slice: bool,
    pub total_size: Option<u64>,
}

/// Core trait implemented by `local`, `s3`, `webdav`, and fault-injecting test doubles.
pub trait StorageProvider: Send + Sync {
    fn descriptor(&self) -> PluginDescriptor;
    fn instance_id(&self) -> &str;
    fn root_identity(&self) -> &str;
    fn capabilities(&self) -> DeclaredCapabilities;
    fn probe(&self, scope: &str, allow_write_test: bool) -> PfsResult<CapabilityReport>;

    fn stat(&self, target: &StorageTarget) -> PfsResult<Option<ObjectInfo>>;
    fn list_page(&self, prefix: &str, cursor: Option<&str>, limit: usize) -> PfsResult<ListPage>;

    fn read(&self, target: &StorageTarget) -> PfsResult<Vec<u8>>;
    fn read_range(
        &self,
        target: &StorageTarget,
        offset: u64,
        length: u64,
    ) -> PfsResult<RangeReadResult>;

    fn upload(
        &self,
        target: &StorageTarget,
        bytes: &[u8],
        policy: CreatePolicy,
    ) -> PfsResult<WriteEvidence>;

    fn start_upload(&self, target: &StorageTarget) -> PfsResult<UploadSessionRef>;
    fn resume_upload(&self, session: &UploadSessionRef) -> PfsResult<UploadProgress>;
    fn write_part(
        &self,
        session: &UploadSessionRef,
        part_number: u32,
        bytes: &[u8],
    ) -> PfsResult<ConfirmedPart>;
    fn finish_upload(
        &self,
        session: &UploadSessionRef,
        parts: &[ConfirmedPart],
    ) -> PfsResult<WriteEvidence>;

    fn verify(&self, target: &StorageTarget) -> PfsResult<ProviderEvidence>;

    fn delete_exact(
        &self,
        target: &StorageTarget,
        precondition: &DeletePrecondition,
        request_id: &str,
    ) -> PfsResult<DeleteOutcome>;
    fn delete_status(&self, request_id: &str) -> PfsResult<DeleteStatusEvidence>;
    fn cancel_delete(&self, request_id: &str) -> PfsResult<DeleteStatusEvidence>;

    fn quota(&self) -> PfsResult<QuotaInfo>;
    fn close(&self) -> PfsResult<()>;
}

/// Detect weak HTTP ETags (`W/"..."`), which must NEVER authorize conditional GC deletes (§7.4.3).
pub fn is_weak_etag(etag: Option<&str>) -> bool {
    match etag {
        Some(e) => e.trim_start().starts_with("W/") || e.trim_start().starts_with("w/"),
        None => false,
    }
}

/// Helper to check whether two roots overlap (aliases or nested prefixes cannot form independent failure domains).
pub fn roots_overlap(a: &str, b: &str) -> bool {
    let na = a.trim_end_matches('/');
    let nb = b.trim_end_matches('/');
    na == nb || na.starts_with(&format!("{}/", nb)) || nb.starts_with(&format!("{}/", na))
}
