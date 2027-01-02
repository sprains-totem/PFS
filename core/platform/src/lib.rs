//! Cross-platform OS abstraction layer for Personal Data Space (TDD v2.5 §11, §7.3, D15).
//!
//! Provides honest, platform-native implementations across Linux, macOS, Windows, and Android:
//! - Stable file identity (POSIX `dev`/`ino`/birth-time, never `ctime`; Win32 `BY_HANDLE_FILE_INFORMATION`)
//! - Filesystem capability probing (`statfs` / `GetVolumeInformationW`)
//! - D15 permission + ACL/xattr/SDDL parity checks before local hardlink merges
//! - Safe system trash (FreeDesktop Trash 1.0, macOS `~/.Trash`, Windows Recycle Bin, Android fallback)
//! - Secret store (`FileEncryptedSecretStore`, `secret-tool`, Keychain CLI, Win32 CredMan)
//! - Dynamic 12-flag node capabilities per TDD v2.5 §11.5
//! - Overflow-safe Linux `inotify` watcher converting `IN_Q_OVERFLOW` into rescan triggers (§11.4)

pub mod capabilities;
pub mod secrets;
pub mod trash;
#[cfg(unix)]
pub mod unix;
pub mod watcher;
#[cfg(windows)]
pub mod windows;

use pfs_model::{FsSupport, PfsResult};
use serde::{Deserialize, Serialize};
use std::fs::File;
use std::path::Path;

pub use capabilities::{compute_node_capabilities, NodeCapabilities, NodeCapabilityContext, OfflineBehavior};
pub use secrets::{
    default_secret_store, FileEncryptedSecretStore, SecretStore,
};
pub use trash::{move_to_system_trash, TrashOutcome};
pub use watcher::{FsWatcher, WatchEvent};

/// Cross-platform runtime identity for capability reporting and diagnostics.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PlatformInfo {
    pub os: String,
    pub arch: String,
    pub family: String,
    pub trash_backend: String,
    pub secret_backend: String,
    pub hardlink_api: String,
    pub watcher_backend: String,
    pub acl_check_backend: String,
    pub is_mobile: bool,
}

pub fn platform_info() -> PlatformInfo {
    let os = std::env::consts::OS.to_string();
    let arch = std::env::consts::ARCH.to_string();
    let family = std::env::consts::FAMILY.to_string();

    #[cfg(target_os = "linux")]
    let (trash_backend, secret_backend, hardlink_api, watcher_backend, acl_check_backend, is_mobile) =
        ("freedesktop-trash-1.0", "secret-tool-or-file-encrypted", "posix-statfs-hardlink", "linux-inotify", "posix-mode-uid-gid-xattr", false);

    #[cfg(target_os = "macos")]
    let (trash_backend, secret_backend, hardlink_api, watcher_backend, acl_check_backend, is_mobile) =
        ("macos-home-trash", "macos-keychain-or-file-encrypted", "posix-statfs-hardlink", "poll-rescan", "posix-mode-uid-gid-xattr", false);

    #[cfg(target_os = "windows")]
    let (trash_backend, secret_backend, hardlink_api, watcher_backend, acl_check_backend, is_mobile) =
        ("win32-recycle-bin", "win32-credman-or-file-encrypted", "win32-ntfs-file-index", "poll-rescan", "win32-attrs-sddl-dacl", false);

    #[cfg(target_os = "android")]
    let (trash_backend, secret_backend, hardlink_api, watcher_backend, acl_check_backend, is_mobile) =
        ("manual-guidance-only", "android-keystore-external", "unsupported-on-mobile", "mediastore-saf-observer", "posix-mode-uid-gid-xattr", true);

    #[cfg(not(any(
        target_os = "linux",
        target_os = "macos",
        target_os = "windows",
        target_os = "android"
    )))]
    let (trash_backend, secret_backend, hardlink_api, watcher_backend, acl_check_backend, is_mobile) =
        ("manual-guidance-only", "file-encrypted", "fallback-unknown", "poll-rescan", "unsupported-fail-closed", false);

    PlatformInfo {
        os,
        arch,
        family,
        trash_backend: trash_backend.into(),
        secret_backend: secret_backend.into(),
        hardlink_api: hardlink_api.into(),
        watcher_backend: watcher_backend.into(),
        acl_check_backend: acl_check_backend.into(),
        is_mobile,
    }
}

/// Cross-platform stable file identity record.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FileStatIdentity {
    pub volume_scope: String,
    pub file_id: String,
    pub incarnation: String,
    pub size_bytes: u64,
    pub allocated_bytes: Option<u64>,
    pub mtime_ns: i64,
    pub nlink: u64,
}

/// Filesystem capability probe report.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FsProbeInfo {
    pub root: String,
    pub fs_type: String,
    pub available_bytes: Option<u64>,
    pub hardlink: FsSupport,
    pub reverse_lookup: FsSupport,
    pub notes: String,
}

/// Read stable OS file identity without following symlinks.
pub fn read_file_identity(path: &Path) -> PfsResult<FileStatIdentity> {
    #[cfg(unix)]
    {
        unix::read_file_identity(path)
    }
    #[cfg(windows)]
    {
        windows::read_file_identity(path)
    }
    #[cfg(not(any(unix, windows)))]
    {
        let meta = std::fs::symlink_metadata(path).map_err(|e| {
            pfs_model::PfsError::new(pfs_model::ErrorCode::SourceOffline, e.to_string(), "Verify source availability.")
        })?;
        let mtime_ns = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_nanos() as i64)
            .unwrap_or(0);
        let path_hash = pfs_model::sha256_hex(path.to_string_lossy().as_bytes());
        Ok(FileStatIdentity {
            volume_scope: "vol:unknown".into(),
            file_id: format!("path:{}", &path_hash[..24]),
            incarnation: "stable".into(),
            size_bytes: meta.len(),
            allocated_bytes: None,
            mtime_ns,
            nlink: 1,
        })
    }
}

/// Return true if `a` and `b` refer to the exact same underlying file inode / NTFS file index.
pub fn same_file_identity(a: &Path, b: &Path) -> bool {
    #[cfg(unix)]
    {
        unix::same_file_identity(a, b)
    }
    #[cfg(windows)]
    {
        windows::same_file_identity(a, b)
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = (a, b);
        false
    }
}

/// Return stability signature `(volume_id, file_id, size_bytes, mtime_secs, mtime_nsec)`
/// for detecting concurrent modification during streaming reads.
pub fn file_stat_sig(f: &File) -> PfsResult<(u64, u64, u64, i64, i64)> {
    #[cfg(unix)]
    {
        unix::file_stat_sig(f)
    }
    #[cfg(windows)]
    {
        windows::file_stat_sig(f)
    }
    #[cfg(not(any(unix, windows)))]
    {
        let m = f.metadata().map_err(|e| {
            pfs_model::PfsError::new(pfs_model::ErrorCode::SourceOffline, e.to_string(), "Retry.")
        })?;
        let mt = m
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0);
        Ok((0, 0, m.len(), mt, 0))
    }
}

/// D15 permission/ownership/ACL/xattr parity check before any local hardlink merge.
/// Fails closed (`Ok(false)`) whenever attributes cannot be verified.
pub fn check_merge_permissions(a: &Path, b: &Path) -> PfsResult<bool> {
    #[cfg(unix)]
    {
        unix::check_merge_permissions(a, b)
    }
    #[cfg(windows)]
    {
        windows::check_merge_permissions(a, b)
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = (a, b);
        Ok(false)
    }
}

/// Probe filesystem type, available space, and hardlink/reverse-lookup support.
pub fn probe_fs_info(root: &Path) -> FsProbeInfo {
    #[cfg(unix)]
    {
        unix::probe_fs_info(root)
    }
    #[cfg(windows)]
    {
        windows::probe_fs_info(root)
    }
    #[cfg(not(any(unix, windows)))]
    {
        FsProbeInfo {
            root: root.to_string_lossy().into_owned(),
            fs_type: "unknown".into(),
            available_bytes: None,
            hardlink: FsSupport::Untested,
            reverse_lookup: FsSupport::Untested,
            notes: "Platform does not expose filesystem probe API.".into(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::tempdir;

    #[test]
    fn platform_identity_hardlink_and_probe() {
        let info = platform_info();
        assert!(!info.os.is_empty());
        assert!(!info.arch.is_empty());

        let tmp = tempdir().unwrap();
        let a = tmp.path().join("a.bin");
        let b = tmp.path().join("b.bin");
        fs::write(&a, b"hello-platform").unwrap();
        fs::hard_link(&a, &b).unwrap();

        let id_a = read_file_identity(&a).unwrap();
        let id_b = read_file_identity(&b).unwrap();
        assert_eq!(id_a.volume_scope, id_b.volume_scope);
        assert_eq!(id_a.file_id, id_b.file_id);
        assert!(same_file_identity(&a, &b));
        assert!(id_a.nlink >= 2);
        assert_ne!(id_a.incarnation, "");

        let probe = probe_fs_info(tmp.path());
        assert!(!probe.fs_type.is_empty());
        assert_eq!(probe.reverse_lookup, FsSupport::Untested);

        assert!(check_merge_permissions(&a, &b).unwrap());
    }

    #[test]
    fn d15_mode_mismatch_blocks_merge() {
        let tmp = tempdir().unwrap();
        let a = tmp.path().join("a.txt");
        let b = tmp.path().join("b.txt");
        fs::write(&a, b"same").unwrap();
        fs::write(&b, b"same").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&a, fs::Permissions::from_mode(0o644)).unwrap();
            fs::set_permissions(&b, fs::Permissions::from_mode(0o600)).unwrap();
            assert!(!check_merge_permissions(&a, &b).unwrap());
            fs::set_permissions(&b, fs::Permissions::from_mode(0o644)).unwrap();
            assert!(check_merge_permissions(&a, &b).unwrap());
        }
    }

    #[test]
    fn capabilities_reflect_readonly_and_offline() {
        let caps_ro = compute_node_capabilities(&NodeCapabilityContext {
            is_managed: true,
            is_readonly_view: true,
            source_online: true,
            is_granted: true,
            is_mobile: false,
            has_local_cache: true,
            is_unique_unsynced: false,
            is_pinned: false,
        });
        assert!(caps_ro.browse);
        assert!(!caps_ro.create);
        assert!(!caps_ro.rename);
        assert!(!caps_ro.move_entry);

        let caps_off = compute_node_capabilities(&NodeCapabilityContext {
            is_managed: true,
            is_readonly_view: false,
            source_online: false,
            is_granted: true,
            is_mobile: false,
            has_local_cache: false,
            is_unique_unsynced: true,
            is_pinned: false,
        });
        assert!(!caps_off.stream);
        assert!(!caps_off.evict);
        assert_eq!(caps_off.offline_behavior, OfflineBehavior::IndexOnly);
    }

    #[test]
    fn encrypted_secret_store_roundtrip() {
        let tmp = tempdir().unwrap();
        let store = FileEncryptedSecretStore::new(tmp.path().join("secrets.json"), "master-pass-123");
        assert!(store.get("s3-main").unwrap().is_none());
        store.set("s3-main", "super-secret-value").unwrap();
        let raw = fs::read_to_string(tmp.path().join("secrets.json")).unwrap();
        assert!(!raw.contains("super-secret-value"));
        assert_eq!(store.get("s3-main").unwrap().as_deref(), Some("super-secret-value"));
        store.delete("s3-main").unwrap();
        assert!(store.get("s3-main").unwrap().is_none());
    }
}
