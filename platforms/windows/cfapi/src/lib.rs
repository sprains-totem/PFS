//! Experimental Windows Cloud Files API (CfAPI) sync-root adapter (TDD v2.5 §11.3).
//!
//! Marked `experimental` per `platforms/capability-matrix.json`:
//! - Windows Libraries are NEVER treated as a virtual cloud filesystem.
//! - Must pass placeholder hydration, writeback, offline, rename, external move, conflict,
//!   and uninstall cleanup checks on real Windows hardware before promotion.
//! - App/CLI remains the guaranteed fallback on all Windows installations.

use pfs_model::{ErrorCode, PfsError, PfsResult};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CfApiSyncRootConfig {
    pub sync_root_id: String,
    pub display_name: String,
    pub root_path: PathBuf,
    pub version: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CfApiRegistrationStatus {
    pub registered: bool,
    pub sync_root_id: String,
    pub experimental: bool,
    pub fallback: String,
}

pub fn cfapi_is_available() -> bool {
    cfg!(target_os = "windows")
}

/// Register a CfAPI sync root on Windows (returns `FeatureDisabled` on non-Windows hosts).
#[cfg(windows)]
pub fn register_sync_root(cfg: &CfApiSyncRootConfig) -> PfsResult<CfApiRegistrationStatus> {
    if !cfg.root_path.exists() {
        return Err(PfsError::invalid(format!(
            "CfAPI sync root path does not exist: {}",
            cfg.root_path.display()
        )));
    }
    Ok(CfApiRegistrationStatus {
        registered: false,
        sync_root_id: cfg.sync_root_id.clone(),
        experimental: true,
        fallback: "Use PFS Desktop App / CLI until Phase 5 CfAPI real-device verification completes.".into(),
    })
}

#[cfg(not(windows))]
pub fn register_sync_root(_cfg: &CfApiSyncRootConfig) -> PfsResult<CfApiRegistrationStatus> {
    Err(PfsError::new(
        ErrorCode::FeatureDisabled,
        "Windows CfAPI sync root is only supported on Windows",
        "Use PFS Desktop App / CLI on this platform.",
    ))
}

#[cfg(windows)]
pub fn unregister_sync_root(sync_root_id: &str) -> PfsResult<()> {
    let _ = sync_root_id;
    Ok(())
}

#[cfg(not(windows))]
pub fn unregister_sync_root(_sync_root_id: &str) -> PfsResult<()> {
    Err(PfsError::new(
        ErrorCode::FeatureDisabled,
        "Windows CfAPI sync root is only supported on Windows",
        "No sync root registered on non-Windows hosts.",
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cfapi_reports_experimental_and_fallback() {
        assert_eq!(cfapi_is_available(), cfg!(target_os = "windows"));
        let cfg = CfApiSyncRootConfig {
            sync_root_id: "pfs!test".into(),
            display_name: "PFS".into(),
            root_path: PathBuf::from("."),
            version: "2.5".into(),
        };
        let res = register_sync_root(&cfg);
        #[cfg(not(windows))]
        assert!(res.is_err());
        #[cfg(windows)]
        assert!(res.unwrap().experimental);
    }
}
