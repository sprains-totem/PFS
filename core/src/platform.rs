//! Platform-specific checks for regular files and private local state.
#[cfg(windows)]
mod windows;

use anyhow::{Result, ensure};
#[cfg(unix)]
use std::fs;
use std::{
    fs::{File, Metadata, OpenOptions},
    path::Path,
};

pub const ARCHIVE_LINKS: bool = cfg!(any(target_os = "macos", target_os = "linux"));
pub const DURABLE_STORAGE_WRITES: bool = cfg!(unix);
pub const SYNC_JOURNAL: bool = cfg!(unix);

pub fn is_link(m: &Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        m.file_attributes() & 0x400 != 0 // FILE_ATTRIBUTE_REPARSE_POINT
    }
    #[cfg(unix)]
    m.file_type().is_symlink()
}

pub fn canonical(path: &Path) -> Result<std::path::PathBuf> {
    #[cfg(windows)]
    windows::check_path(path)?;
    Ok(path.canonicalize()?)
}

pub fn identity_at(path: &Path) -> Result<String> {
    #[cfg(windows)]
    return windows::identity(&windows::open_info(path)?);
    #[cfg(unix)]
    Ok(crate::identity(&fs::metadata(path)?))
}

pub fn open_read(path: &Path) -> Result<File> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        Ok(OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(path)?)
    }
    #[cfg(windows)]
    {
        windows::check_path(path)?;
        let mut o = OpenOptions::new();
        windows::checked_options(o.read(true));
        Ok(o.open(path)?)
    }
}

pub fn open_state(path: &Path, create: bool) -> Result<File> {
    let mut o = OpenOptions::new();
    o.read(true).write(true).create(create).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        o.mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    #[cfg(windows)]
    {
        windows::check_path(path)?;
        windows::require_private(&windows::open_info(
            path.parent()
                .ok_or_else(|| anyhow::anyhow!("INVALID_PATH"))?,
        )?)?;
        windows::checked_options(&mut o);
        if path.try_exists()? {
            windows::require_private(&windows::open_info(path)?)?;
        }
    }
    let file = o.open(path)?;
    ensure!(
        file.metadata()?.is_file() && !is_link(&file.metadata()?),
        "NOT_REGULAR"
    );
    #[cfg(windows)]
    {
        windows::require_private(&file)?;
        ensure!(windows::stamp(&file)?.links == 1, "UNSAFE_STATE_FILE");
    }
    Ok(file)
}

/// On Unix callers can independently require file ownership as well as mode.
pub fn private_access(path: &Path, require_owner: bool) -> Result<bool> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let m = fs::symlink_metadata(path)?;
        Ok(!is_link(&m)
            && m.mode() & 0o077 == 0
            && (!require_owner || m.uid() == unsafe { libc::geteuid() }))
    }
    #[cfg(windows)]
    {
        let _ = require_owner;
        Ok(windows::require_private(&windows::open_info(path)?).is_ok())
    }
}

#[cfg(windows)]
pub fn private_access_handle(file: &File) -> Result<bool> {
    Ok(windows::require_private(file).is_ok())
}

#[cfg(windows)]
pub(super) use windows::{check_path, create_private_tree, persist, stamp};

pub fn sync_dir(path: &Path) -> Result<()> {
    #[cfg(unix)]
    return Ok(File::open(path)?.sync_all()?);
    // Windows cannot flush a directory through FlushFileBuffers. Calls that
    // need directory ordering before remote writes are disabled there.
    #[cfg(windows)]
    {
        let _ = path;
        anyhow::bail!("UNSUPPORTED_DURABLE_DIRECTORY_SYNC")
    }
}

pub fn default_catalog_home() -> Result<std::path::PathBuf> {
    use anyhow::Context;
    #[cfg(windows)]
    return Ok(std::path::PathBuf::from(
        std::env::var_os("LOCALAPPDATA").context("HOME_REQUIRED")?,
    )
    .join("PFS"));
    #[cfg(target_os = "macos")]
    return Ok(
        std::path::PathBuf::from(std::env::var_os("HOME").context("HOME_REQUIRED")?)
            .join("Library/Application Support/PFS"),
    );
    #[cfg(not(any(target_os = "macos", windows)))]
    {
        let base = match std::env::var_os("XDG_DATA_HOME").filter(|v| Path::new(v).is_absolute()) {
            Some(path) => std::path::PathBuf::from(path),
            None => std::path::PathBuf::from(std::env::var_os("HOME").context("HOME_REQUIRED")?)
                .join(".local/share"),
        };
        Ok(base.join("PFS"))
    }
}
