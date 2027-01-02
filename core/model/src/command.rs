use crate::canonical::{canonical_json, sha256_hex};
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Canonical command envelope supporting v1 legacy and v2 dual-revision rules (§8.1).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OperationCommand {
    pub op_id: String,
    pub space_id: String,
    pub actor_device: String,
    pub command_schema: u32,
    pub entity: String,
    pub entity_id: String,
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_rev: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_name_rev: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_parent_rev: Option<i64>,
    pub payload_schema: u32,
    pub payload: Value,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EntryPayload {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_entry_id: Option<String>,
}

/// Compute immutable canonical `request_digest` covering all result-affecting fields (§8.1).
/// Excludes transient retry timestamps, session handles, and temp paths.
pub fn compute_request_digest(cmd: &OperationCommand) -> String {
    let digest_obj = serde_json::json!({
        "op_id": cmd.op_id,
        "space_id": cmd.space_id,
        "actor_device": cmd.actor_device,
        "command_schema": cmd.command_schema,
        "payload_schema": cmd.payload_schema,
        "entity": cmd.entity,
        "entity_id": cmd.entity_id,
        "kind": cmd.kind,
        "base_rev": cmd.base_rev,
        "expected_name_rev": cmd.expected_name_rev,
        "expected_parent_rev": cmd.expected_parent_rev,
        "payload": cmd.payload,
    });
    sha256_hex(canonical_json(&digest_obj).as_bytes())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OperationState {
    AcceptedLocal,
    PendingPublish,
    CommittedLocal,
    CommittedRemote,
    Conflict,
    Rejected,
    NeedsReview,
}

impl OperationState {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::AcceptedLocal => "accepted_local",
            Self::PendingPublish => "pending_publish",
            Self::CommittedLocal => "committed_local",
            Self::CommittedRemote => "committed_remote",
            Self::Conflict => "conflict",
            Self::Rejected => "rejected",
            Self::NeedsReview => "needs_review",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "accepted_local" => Some(Self::AcceptedLocal),
            "pending_publish" => Some(Self::PendingPublish),
            "committed_local" => Some(Self::CommittedLocal),
            "committed_remote" => Some(Self::CommittedRemote),
            "conflict" => Some(Self::Conflict),
            "rejected" => Some(Self::Rejected),
            "needs_review" => Some(Self::NeedsReview),
            _ => None,
        }
    }

    pub fn is_terminal(&self) -> bool {
        matches!(
            self,
            Self::CommittedLocal | Self::CommittedRemote | Self::Conflict | Self::Rejected
        )
    }

    pub fn is_synced_success(&self) -> bool {
        matches!(self, Self::CommittedRemote)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReceiptKind {
    LocalAcceptance,
    Terminal,
}

impl ReceiptKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::LocalAcceptance => "local_acceptance",
            Self::Terminal => "terminal",
        }
    }
}

pub type ReceiptStatus = OperationState;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DecisionSource {
    Local,
    Publisher,
}

impl DecisionSource {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Local => "local",
            Self::Publisher => "publisher",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "local" => Some(Self::Local),
            "publisher" => Some(Self::Publisher),
            _ => None,
        }
    }
}
