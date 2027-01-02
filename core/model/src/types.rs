use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VersionsAndFeatures {
    pub sdk_api: u32,
    pub plugin_api: u32,
    pub db_schema_version: u32,
    pub vault_format_version: u32,
    pub command_schema_min_read: u32,
    pub command_schema_max_write: u32,
    pub enabled_features: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EntryOrigin {
    Manual,
    Observed,
    Auto,
    Managed,
}

impl EntryOrigin {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Manual => "manual",
            Self::Observed => "observed",
            Self::Auto => "auto",
            Self::Managed => "managed",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BlobGenState {
    Available,
    Deleting,
    Deleted,
    Quarantined,
}

impl BlobGenState {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Available => "available",
            Self::Deleting => "deleting",
            Self::Deleted => "deleted",
            Self::Quarantined => "quarantined",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "available" => Some(Self::Available),
            "deleting" => Some(Self::Deleting),
            "deleted" => Some(Self::Deleted),
            "quarantined" => Some(Self::Quarantined),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VerificationLevel {
    Unverified,
    Stat,
    SourceTransferDigest,
    DestinationCipherReadback,
    DecryptPlaintext,
}

impl VerificationLevel {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Unverified => "unverified",
            Self::Stat => "stat",
            Self::SourceTransferDigest => "source_transfer_digest",
            Self::DestinationCipherReadback => "destination_cipher_readback",
            Self::DecryptPlaintext => "decrypt_plaintext",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "unverified" => Some(Self::Unverified),
            "stat" => Some(Self::Stat),
            "source_transfer_digest" => Some(Self::SourceTransferDigest),
            "destination_cipher_readback" => Some(Self::DestinationCipherReadback),
            "decrypt_plaintext" => Some(Self::DecryptPlaintext),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StorageRole {
    Primary,
    Replica,
    Backup,
}

impl StorageRole {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Primary => "primary",
            Self::Replica => "replica",
            Self::Backup => "backup",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JobState {
    Queued,
    Running,
    Paused,
    NeedsReview,
    Done,
    Failed,
    Cancelled,
}

impl JobState {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::Running => "running",
            Self::Paused => "paused",
            Self::NeedsReview => "needs_review",
            Self::Done => "done",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "queued" => Some(Self::Queued),
            "running" => Some(Self::Running),
            "paused" => Some(Self::Paused),
            "needs_review" => Some(Self::NeedsReview),
            "done" => Some(Self::Done),
            "failed" => Some(Self::Failed),
            "cancelled" => Some(Self::Cancelled),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GcIntentState {
    Planned,
    Fenced,
    Dispatched,
    Completed,
    Unknown,
    Quarantined,
    Cancelled,
    Purged,
}

impl GcIntentState {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Planned => "planned",
            Self::Fenced => "fenced",
            Self::Dispatched => "dispatched",
            Self::Completed => "completed",
            Self::Unknown => "unknown",
            Self::Quarantined => "quarantined",
            Self::Cancelled => "cancelled",
            Self::Purged => "purged",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GcDispatchState {
    NotDispatched,
    MayBeInFlight,
    Completed,
    Failed,
    Unknown,
    CancelledTerminal,
}

impl GcDispatchState {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::NotDispatched => "not_dispatched",
            Self::MayBeInFlight => "may_be_in_flight",
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Unknown => "unknown",
            Self::CancelledTerminal => "cancelled_terminal",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "not_dispatched" => Some(Self::NotDispatched),
            "may_be_in_flight" => Some(Self::MayBeInFlight),
            "completed" => Some(Self::Completed),
            "failed" => Some(Self::Failed),
            "unknown" => Some(Self::Unknown),
            "cancelled_terminal" => Some(Self::CancelledTerminal),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EvidenceKind {
    Refused,
    ExecutionFailed,
    Terminated,
}

impl EvidenceKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Refused => "refused",
            Self::ExecutionFailed => "execution_failed",
            Self::Terminated => "terminated",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HistoryLayer {
    Content,
    Placement,
    Semantic,
}

impl HistoryLayer {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Content => "content",
            Self::Placement => "placement",
            Self::Semantic => "semantic",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HistoryLayerState {
    Verified,
    Partial,
    Unavailable,
    Expired,
}

impl HistoryLayerState {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Verified => "verified",
            Self::Partial => "partial",
            Self::Unavailable => "unavailable",
            Self::Expired => "expired",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProtectionRole {
    Working,
    PinnedKeep,
    IndependentBackup,
    History,
    Staging,
    Conflict,
    Cache,
    Placeholder,
}

impl ProtectionRole {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Working => "working",
            Self::PinnedKeep => "pinned_keep",
            Self::IndependentBackup => "independent_backup",
            Self::History => "history",
            Self::Staging => "staging",
            Self::Conflict => "conflict",
            Self::Cache => "cache",
            Self::Placeholder => "placeholder",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FsSupport {
    Supported,
    Unavailable,
    PermissionRequired,
    Untested,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NodeCapability {
    pub browse: bool,
    pub hydrate: bool,
    pub stream: bool,
    pub create: bool,
    pub rename: bool,
    pub move_entry: bool,
    pub add_to_collection: bool,
    pub remove_from_collection: bool,
    pub edit_metadata: bool,
    pub delete_to_trash: bool,
    pub restore: bool,
    pub evict: bool,
    pub requires_app_confirmation: bool,
    pub offline_behavior: String,
}

impl NodeCapability {
    pub fn read_only_view() -> Self {
        Self {
            browse: true,
            hydrate: false,
            stream: true,
            create: false,
            rename: false,
            move_entry: false,
            add_to_collection: true,
            remove_from_collection: false,
            edit_metadata: false,
            delete_to_trash: false,
            restore: false,
            evict: false,
            requires_app_confirmation: false,
            offline_behavior: "index_only".to_string(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PredicateSpec {
    pub key: String,
    pub forward_label: String,
    pub reverse_label: String,
    pub symmetric: bool,
    pub src_types: Vec<String>,
    pub dst_types: Vec<String>,
}

pub fn builtin_predicates() -> Vec<PredicateSpec> {
    vec![
        PredicateSpec {
            key: "issued_by".into(),
            forward_label: "开具方".into(),
            reverse_label: "开具的票据".into(),
            symmetric: false,
            src_types: vec!["asset".into()],
            dst_types: vec!["org".into(), "entity".into()],
        },
        PredicateSpec {
            key: "part_of_event".into(),
            forward_label: "所属事件".into(),
            reverse_label: "事件关联内容".into(),
            symmetric: false,
            src_types: vec!["asset".into()],
            dst_types: vec!["event".into()],
        },
        PredicateSpec {
            key: "depicts_person".into(),
            forward_label: "出镜人物".into(),
            reverse_label: "出现的影像".into(),
            symmetric: false,
            src_types: vec!["asset".into()],
            dst_types: vec!["person".into()],
        },
        PredicateSpec {
            key: "shot_at".into(),
            forward_label: "拍摄地点".into(),
            reverse_label: "此地影像".into(),
            symmetric: false,
            src_types: vec!["asset".into()],
            dst_types: vec!["place".into()],
        },
        PredicateSpec {
            key: "references".into(),
            forward_label: "引用".into(),
            reverse_label: "被引用".into(),
            symmetric: false,
            src_types: vec!["asset".into()],
            dst_types: vec!["asset".into()],
        },
        PredicateSpec {
            key: "related_to".into(),
            forward_label: "相关".into(),
            reverse_label: "相关".into(),
            symmetric: true,
            src_types: vec!["asset".into(), "entity".into()],
            dst_types: vec!["asset".into(), "entity".into()],
        },
    ]
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QueryAnchor {
    pub epoch: Option<String>,
    pub seq: i64,
    pub local_scan_rev: i64,
    pub rule_rev: String,
    pub policy_rev: i64,
    pub time_bucket: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Page<T> {
    pub items: Vec<T>,
    pub next_cursor: Option<String>,
    pub anchor: Option<QueryAnchor>,
    pub partial: bool,
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AssetSummary {
    pub asset_id: String,
    pub space_id: String,
    pub kind: String,
    pub lifecycle: String,
    pub display_name: String,
    pub current_rev_id: Option<String>,
    pub created_seq: i64,
    pub changed_seq: i64,
    pub matched_fields: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Bucket {
    pub dimension: String,
    pub bucket_id: String,
    pub label: String,
    pub count: usize,
    pub is_unknown: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NodeItem {
    pub node_id: String,
    pub projection_id: Option<String>,
    pub asset_id: Option<String>,
    pub label: String,
    pub node_kind: String,
    pub count: Option<usize>,
    pub capability: NodeCapability,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExplainResult {
    pub view_id: Option<String>,
    pub asset_id: String,
    pub matched: bool,
    pub matched_facts: Vec<serde_json::Value>,
    pub unknown_fields: Vec<String>,
    pub evidence_chain: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FactState {
    pub field_key: String,
    pub status: String, // processed | not_applicable | no_value | failed | unprocessed
    pub value: Option<serde_json::Value>,
    pub source: String,
    pub confidence: Option<f64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LocationEntry {
    pub entry_id: String,
    pub parent_entry_id: Option<String>,
    pub name: String,
    pub origin: String,
    pub volume_scope: Option<String>,
    pub file_id: Option<String>,
    pub availability: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OriginsAndProtection {
    pub asset_id: String,
    pub lifecycle: String,
    pub is_managed: bool,
    pub entries: Vec<LocationEntry>,
    pub known_entry_count: usize,
    pub completeness: String,
    pub backup_covered: bool,
    pub verified_levels: Vec<String>,
    pub protection_roles: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FieldDef {
    pub key: String,
    #[serde(rename = "type")]
    pub value_type: String,
    pub cardinality: String,
    #[serde(default)]
    pub unit: Option<String>,
    pub scope: String,
    pub allowed_ops: Vec<String>,
    pub searchable: bool,
    pub sensitive: bool,
    pub version: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FieldRegistryFile {
    pub schema_version: u32,
    pub fields: Vec<FieldDef>,
}

/// Redact sensitive paths/secrets from strings before emitting logs (§15).
pub fn redact_log_text(input: &str) -> String {
    let mut out = input.to_string();
    for needle in [
        "authorization:",
        "cookie:",
        "set-cookie:",
        "bearer ",
        "password=",
        "token=",
        "x-amz-signature=",
        "x-amz-security-token=",
        "x-amz-credential=",
        "credential=",
        "secret_key=",
        "\"secret_key\":",
        "\"password\":",
        "\"bearer_token\":",
        "\"session_token\":",
    ] {
        let mut search_from = 0usize;
        while search_from < out.len() {
            let Some(rel_pos) = find_ascii_ci(&out[search_from..], needle) else {
                break;
            };
            let val_start = search_from + rel_pos + needle.len();
            let mut val_start_trimmed = val_start;
            let is_header = matches!(needle, "authorization:" | "cookie:" | "set-cookie:");
            let is_json = needle.starts_with('"');
            if is_header || is_json {
                while val_start_trimmed < out.len()
                    && matches!(out.as_bytes()[val_start_trimmed], b' ' | b'"')
                {
                    val_start_trimmed += 1;
                }
            }
            let val_end = if is_header {
                out[val_start_trimmed..]
                    .find(|c: char| matches!(c, '\r' | '\n' | ','))
                    .map(|off| val_start_trimmed + off)
                    .unwrap_or(out.len())
            } else {
                out[val_start_trimmed..]
                    .find(|c: char| c.is_whitespace() || matches!(c, '&' | ';' | ',' | '"' | '\'' | ')' | '}'))
                    .map(|off| val_start_trimmed + off)
                    .unwrap_or(out.len())
            };
            out.replace_range(val_start_trimmed..val_end, "[REDACTED]");
            search_from = val_start_trimmed + "[REDACTED]".len();
        }
    }
    out
}

fn find_ascii_ci(haystack: &str, needle_lower: &str) -> Option<usize> {
    let hb = haystack.as_bytes();
    let nb = needle_lower.as_bytes();
    if nb.is_empty() || nb.len() > hb.len() {
        return None;
    }
    for i in 0..=(hb.len() - nb.len()) {
        if hb[i..i + nb.len()]
            .iter()
            .zip(nb.iter())
            .all(|(a, b)| a.to_ascii_lowercase() == *b)
        {
            return Some(i);
        }
    }
    None
}
