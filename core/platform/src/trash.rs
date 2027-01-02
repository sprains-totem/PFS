//! Safe system Trash implementation (TDD v2.5 §7.3).
//!
//! NEVER permanently deletes a source file (`fs::remove_file`). On any unsupported platform,
//! cross-device move (`EXDEV`), or missing Trash directory, returns `ManualGuidanceRequired`.

use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum TrashOutcome {
    MovedToTrash {
        original_path: PathBuf,
        trash_path: Option<PathBuf>,
        backend: String,
    },
    ManualGuidanceRequired {
        original_path: PathBuf,
        reason: String,
    },
}

/// Move `path` safely to the OS Trash / Recycle Bin, falling back cleanly to manual guidance.
pub fn move_to_system_trash(path: &Path) -> TrashOutcome {
    if !path.exists() {
        return TrashOutcome::ManualGuidanceRequired {
            original_path: path.to_path_buf(),
            reason: "Source file does not exist or is offline.".into(),
        };
    }

    #[cfg(target_os = "linux")]
    {
        linux_freedesktop_trash(path)
    }

    #[cfg(target_os = "macos")]
    {
        macos_home_trash(path)
    }

    #[cfg(target_os = "windows")]
    {
        match crate::windows::move_to_recycle_bin(path) {
            Ok(()) => TrashOutcome::MovedToTrash {
                original_path: path.to_path_buf(),
                trash_path: None,
                backend: "win32-recycle-bin".into(),
            },
            Err(e) => TrashOutcome::ManualGuidanceRequired {
                original_path: path.to_path_buf(),
                reason: e.message,
            },
        }
    }

    #[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
    {
        TrashOutcome::ManualGuidanceRequired {
            original_path: path.to_path_buf(),
            reason: "System trash unavailable on this platform; remove manually after confirming backup.".into(),
        }
    }
}

#[cfg(target_os = "linux")]
fn percent_encode_trash_path(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for b in raw.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'/' | b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{:02X}", b));
        }
    }
    out
}

#[cfg(target_os = "linux")]
fn linux_freedesktop_trash(path: &Path) -> TrashOutcome {
    use std::fs::{self, OpenOptions};
    use std::io::Write;

    let trash_root = std::env::var_os("XDG_DATA_HOME")
        .map(|v| PathBuf::from(v).join("Trash"))
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/share/Trash")));
    let Some(root) = trash_root else {
        return TrashOutcome::ManualGuidanceRequired {
            original_path: path.to_path_buf(),
            reason: "Neither XDG_DATA_HOME nor HOME is set.".into(),
        };
    };
    let files_dir = root.join("files");
    let info_dir = root.join("info");
    if fs::create_dir_all(&files_dir).is_err() || fs::create_dir_all(&info_dir).is_err() {
        return TrashOutcome::ManualGuidanceRequired {
            original_path: path.to_path_buf(),
            reason: "Cannot create FreeDesktop Trash directories.".into(),
        };
    }
    let abs = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let base_name = abs
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("pfs-item");
    let unique = format!("{}-{}", base_name, &uuid::Uuid::new_v4().to_string()[..8]);
    let dest_file = files_dir.join(&unique);
    let info_file = info_dir.join(format!("{}.trashinfo", unique));

    let mut f = match OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&info_file)
    {
        Ok(f) => f,
        Err(e) => {
            return TrashOutcome::ManualGuidanceRequired {
                original_path: path.to_path_buf(),
                reason: format!("Cannot create .trashinfo: {}", e),
            };
        }
    };
    let deletion_date = chrono::Local::now().format("%Y-%m-%dT%H:%M:%S").to_string();
    let payload = format!(
        "[Trash Info]\nPath={}\nDeletionDate={}\n",
        percent_encode_trash_path(&abs.to_string_lossy()),
        deletion_date
    );
    if f.write_all(payload.as_bytes()).is_err() {
        let _ = fs::remove_file(&info_file);
        return TrashOutcome::ManualGuidanceRequired {
            original_path: path.to_path_buf(),
            reason: "Failed to write .trashinfo metadata.".into(),
        };
    }
    drop(f);

    match fs::rename(path, &dest_file) {
        Ok(()) => TrashOutcome::MovedToTrash {
            original_path: path.to_path_buf(),
            trash_path: Some(dest_file),
            backend: "freedesktop-trash-1.0".into(),
        },
        Err(e) => {
            // Clean up orphan .trashinfo on EXDEV or rename failure; never fall back to delete!
            let _ = fs::remove_file(&info_file);
            TrashOutcome::ManualGuidanceRequired {
                original_path: path.to_path_buf(),
                reason: format!("Rename into Trash failed ({}); remove manually.", e),
            }
        }
    }
}

#[cfg(target_os = "macos")]
fn macos_home_trash(path: &Path) -> TrashOutcome {
    let Some(home) = std::env::var_os("HOME") else {
        return TrashOutcome::ManualGuidanceRequired {
            original_path: path.to_path_buf(),
            reason: "HOME is not set.".into(),
        };
    };
    let trash_dir = PathBuf::from(home).join(".Trash");
    if !trash_dir.is_dir() {
        return TrashOutcome::ManualGuidanceRequired {
            original_path: path.to_path_buf(),
            reason: "~/.Trash is unavailable.".into(),
        };
    }
    let base_name = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("pfs-item");
    let dest = trash_dir.join(format!("{}-{}", base_name, &uuid::Uuid::new_v4().to_string()[..8]));
    match std::fs::rename(path, &dest) {
        Ok(()) => TrashOutcome::MovedToTrash {
            original_path: path.to_path_buf(),
            trash_path: Some(dest),
            backend: "macos-home-trash".into(),
        },
        Err(e) => TrashOutcome::ManualGuidanceRequired {
            original_path: path.to_path_buf(),
            reason: format!("Move to ~/.Trash failed ({}); remove manually.", e),
        },
    }
}
