use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Structured domain error codes aligned with TDD v2.5 §6.3.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum ErrorCode {
    SourceOffline,
    PermissionRequired,
    ReadOnlyView,
    AmbiguousAction,
    RevConflict,
    UnsupportedCommandSchema,
    RuleUnavailable,
    CursorExpired,
    Quota,
    RetryLater,
    IntegrityFailed,
    ForkDetected,
    IncompleteBackup,
    StalePlan,
    InvalidInput,
    NotFound,
    FeatureDisabled,
    StorageError,
    InternalError,
}

impl ErrorCode {
    pub fn is_retryable(&self) -> bool {
        matches!(self, ErrorCode::RetryLater | ErrorCode::SourceOffline)
    }
}

/// Structured, redacted error returned across core, SDK, plugins, and CLI hosts.
#[derive(Debug, Clone, Error, Serialize, Deserialize)]
#[error("{code:?}: {message}")]
pub struct PfsError {
    pub code: ErrorCode,
    pub message: String,
    pub retryable: bool,
    pub next_step: String,
    pub op_id: Option<String>,
}

impl PfsError {
    pub fn new(code: ErrorCode, message: impl Into<String>, next_step: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            retryable: code.is_retryable(),
            next_step: next_step.into(),
            op_id: None,
        }
    }

    pub fn with_op_id(mut self, op_id: impl Into<String>) -> Self {
        self.op_id = Some(op_id.into());
        self
    }

    pub fn with_retryable(mut self, retryable: bool) -> Self {
        self.retryable = retryable;
        self
    }

    pub fn invalid(msg: impl Into<String>) -> Self {
        Self::new(ErrorCode::InvalidInput, msg, "Fix request parameters and retry.")
    }

    pub fn not_found(msg: impl Into<String>) -> Self {
        Self::new(ErrorCode::NotFound, msg, "Verify identifier exists in current scope.")
    }

    pub fn rev_conflict(msg: impl Into<String>) -> Self {
        Self::new(
            ErrorCode::RevConflict,
            msg,
            "Reload current revision, review diff, and resubmit.",
        )
    }

    pub fn unsupported_schema(msg: impl Into<String>) -> Self {
        Self::new(
            ErrorCode::UnsupportedCommandSchema,
            msg,
            "Upgrade client or resubmit using command_schema=2.",
        )
    }

    pub fn integrity(msg: impl Into<String>) -> Self {
        Self::new(
            ErrorCode::IntegrityFailed,
            msg,
            "Stop writes for this object and inspect backup/replica evidence.",
        )
    }

    pub fn internal(msg: impl Into<String>) -> Self {
        Self::new(
            ErrorCode::InternalError,
            msg,
            "Inspect logs and retry operation.",
        )
    }

    pub fn fork_detected(msg: impl Into<String>) -> Self {
        Self::new(
            ErrorCode::ForkDetected,
            msg,
            "Freeze publishing and GC; perform manual fork audit before resuming.",
        )
    }
}

pub type PfsResult<T> = Result<T, PfsError>;
