//! Pure domain model for PFS (Personal Data Space) per TDD v2.5.
//! Contains zero UI, network, platform, SQLite, or AI dependencies.

pub mod canonical;
pub mod command;
pub mod error;
pub mod naming;
pub mod query;
pub mod types;

pub use canonical::{canonical_json, sha256_hex};
pub use command::{
    compute_request_digest, EntryPayload, OperationCommand, OperationState, ReceiptKind,
    ReceiptStatus, DecisionSource,
};
pub use error::{ErrorCode, PfsError, PfsResult};
pub use naming::{chinese_bigrams, disambiguate_filename, normalize_name_key, sanitize_filename};
pub use query::{
    validate_query_ast, CalendarMode, CalendarSpec, FacetDimension, QueryAst, QueryNode,
    QueryPredicate, QueryPredicateOp, QueryScope, MAX_PAGE_SIZE,
};
pub use types::*;

pub const SDK_API_VERSION: u32 = 1;
pub const PLUGIN_API_VERSION: u32 = 1;
pub const DB_SCHEMA_VERSION: u32 = 25;
pub const VAULT_FORMAT_VERSION: u32 = 1;
pub const COMMAND_SCHEMA_CURRENT: u32 = 2;
pub const PAYLOAD_SCHEMA_CURRENT: u32 = 2;

pub fn new_uuid() -> String {
    uuid::Uuid::new_v4().to_string()
}

pub fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}
