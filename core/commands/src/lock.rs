//! Single-owner local advisory writer lock (`W01`, ADR 0001).
//!
//! Uses `fs2` exclusive file lock on `<space_dir>/.pfs-writer.lock` so Desktop
//! and local Worker cannot concurrently consume the same local write queue.

use fs2::FileExt;
use pfs_model::{now_ms, ErrorCode, PfsError, PfsResult};
use std::fs::{File, OpenOptions};
use std::io::{Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

pub const WRITER_LOCK_FILENAME: &str = ".pfs-writer.lock";

/// Exclusive advisory lock handle released automatically on drop.
#[derive(Debug)]
pub struct WriterLock {
    file: File,
    path: PathBuf,
    owner_id: String,
    released: bool,
}

impl WriterLock {
    /// Acquire the single-owner queue lock for `space_dir` without blocking.
    pub fn acquire(space_dir: &Path, owner_id: impl Into<String>) -> PfsResult<Self> {
        let owner_id = owner_id.into();
        if owner_id.trim().is_empty() {
            return Err(PfsError::invalid("writer lock owner_id must not be empty"));
        }
        std::fs::create_dir_all(space_dir).map_err(|e| {
            PfsError::new(
                ErrorCode::StorageError,
                format!("failed to prepare space directory for writer lock: {}", e),
                "Check directory permissions.",
            )
        })?;
        let path = space_dir.join(WRITER_LOCK_FILENAME);
        let mut file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&path)
            .map_err(|e| {
                PfsError::new(
                    ErrorCode::StorageError,
                    format!("failed to open writer lock file: {}", e),
                    "Check directory permissions.",
                )
            })?;

        if let Err(err) = file.try_lock_exclusive() {
            return Err(PfsError::new(
                ErrorCode::RevConflict,
                format!("single-owner writer lock already held ({})", err),
                "Stop the competing Desktop or Worker process before writing to this queue.",
            ));
        }

        // Persist minimal lock owner metadata (no credentials or user file paths).
        let meta = serde_json::json!({
            "owner_id": owner_id,
            "pid": std::process::id(),
            "acquired_at_ms": now_ms(),
        });
        let _ = file.set_len(0);
        let _ = file.seek(SeekFrom::Start(0));
        let _ = file.write_all(meta.to_string().as_bytes());
        let _ = file.sync_all();

        Ok(Self {
            file,
            path,
            owner_id,
            released: false,
        })
    }

    pub fn owner_id(&self) -> &str {
        &self.owner_id
    }

    pub fn lock_path(&self) -> &Path {
        &self.path
    }

    /// Explicitly release the lock, reporting any underlying unlock error.
    pub fn release(mut self) -> PfsResult<()> {
        self.released = true;
        self.file.unlock().map_err(|e| {
            PfsError::new(
                ErrorCode::StorageError,
                format!("failed to release writer lock: {}", e),
                "Inspect filesystem state.",
            )
        })
    }
}

impl Drop for WriterLock {
    fn drop(&mut self) {
        if !self.released {
            let _ = self.file.unlock();
        }
    }
}

/// Probe whether `space_dir`'s writer lock is currently held by another owner.
pub fn is_writer_lock_held(space_dir: &Path) -> bool {
    let path = space_dir.join(WRITER_LOCK_FILENAME);
    let Ok(file) = OpenOptions::new().read(true).write(true).open(&path) else {
        return false;
    };
    if file.try_lock_exclusive().is_ok() {
        let _ = file.unlock();
        false
    } else {
        true
    }
}
