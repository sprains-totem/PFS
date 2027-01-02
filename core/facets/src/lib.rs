//! Local filesystem scanner (read-only), exact dedup & capacity ledger (Appendix E),
//! incremental hardlink filing engine (§3.5, R03/R03b), hardlink split detector (§8.5),
//! and multi-layer history capture/restore (§9.4, N06/N08).

pub mod dedup;
pub mod filing;
pub mod history;
pub mod scanner;
pub mod splits;

pub use dedup::{
    check_merge_permissions, commit_digest_cas, compute_exact_duplicates, mark_file_modified,
    DedupGroup, DedupReport,
};
pub use filing::{
    advance_filing_cursor, complete_filing_job, execute_filing_asset, register_filing_event,
    FilingExecutionOutcome,
};
pub use history::{capture_history_point, export_point_directory, restore_history_layers};
pub use scanner::{attach_and_scan_readonly, probe_fs_capabilities, FileIdentity, ScanSummary};
pub use splits::{detect_link_split, resolve_link_split, SplitEvidence};
