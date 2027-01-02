//! Unix/POSIX (Linux, macOS, Android) OS implementations for `pfs-platform`.

use crate::{FileStatIdentity, FsProbeInfo};
use pfs_model::{ErrorCode, FsSupport, PfsError, PfsResult};
use std::collections::BTreeMap;
use std::ffi::CString;
use std::fs::{self, File};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::Path;

pub fn read_file_identity(path: &Path) -> PfsResult<FileStatIdentity> {
    let meta = fs::symlink_metadata(path).map_err(|e| {
        PfsError::new(
            ErrorCode::SourceOffline,
            format!("stat failed: {}", e),
            "Verify source volume is mounted and readable.",
        )
    })?;
    let mtime_ns = (meta.mtime())
        .saturating_mul(1_000_000_000)
        .saturating_add(meta.mtime_nsec());
    // Do NOT use ctime for incarnation: creating a hardlink or chmod updates ctime on POSIX!
    let incarnation = meta
        .created()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| format!("bt:{}", d.as_nanos()))
        .unwrap_or_else(|| "stable".to_string());
    Ok(FileStatIdentity {
        volume_scope: format!("dev:{}", meta.dev()),
        file_id: format!("ino:{}", meta.ino()),
        incarnation,
        size_bytes: meta.len(),
        allocated_bytes: Some(meta.blocks().saturating_mul(512)),
        mtime_ns,
        nlink: meta.nlink(),
    })
}

pub fn same_file_identity(a: &Path, b: &Path) -> bool {
    if let (Ok(ma), Ok(mb)) = (fs::symlink_metadata(a), fs::symlink_metadata(b)) {
        ma.dev() == mb.dev() && ma.ino() == mb.ino()
    } else {
        false
    }
}

pub fn file_stat_sig(f: &File) -> PfsResult<(u64, u64, u64, i64, i64)> {
    let m = f
        .metadata()
        .map_err(|e| PfsError::new(ErrorCode::SourceOffline, e.to_string(), "Retry."))?;
    Ok((m.dev(), m.ino(), m.len(), m.mtime(), m.mtime_nsec()))
}

/// D15 permission/ownership/mode + extended attribute (including POSIX ACL xattrs) parity check.
pub fn check_merge_permissions(a: &Path, b: &Path) -> PfsResult<bool> {
    let ma = fs::symlink_metadata(a)
        .map_err(|e| PfsError::new(ErrorCode::PermissionRequired, e.to_string(), "Skip merge."))?;
    let mb = fs::symlink_metadata(b)
        .map_err(|e| PfsError::new(ErrorCode::PermissionRequired, e.to_string(), "Skip merge."))?;
    if ma.uid() != mb.uid() || ma.gid() != mb.gid() || (ma.mode() & 0o7777) != (mb.mode() & 0o7777)
    {
        return Ok(false);
    }
    let xa = match read_xattrs(a) {
        Ok(m) => m,
        Err(_) => return Ok(false), // fail closed if xattrs/ACLs cannot be verified
    };
    let xb = match read_xattrs(b) {
        Ok(m) => m,
        Err(_) => return Ok(false),
    };
    Ok(xa == xb)
}

#[cfg(any(target_os = "linux", target_os = "android"))]
fn read_xattrs(path: &Path) -> Result<BTreeMap<Vec<u8>, Vec<u8>>, std::io::Error> {
    let cpath = CString::new(path.as_os_str().as_bytes())
        .map_err(|_| std::io::Error::new(std::io::ErrorKind::InvalidInput, "NUL in path"))?;
    let list_len = unsafe { libc::llistxattr(cpath.as_ptr(), std::ptr::null_mut(), 0) };
    if list_len < 0 {
        let err = std::io::Error::last_os_error();
        if matches!(err.raw_os_error(), Some(libc::ENOTSUP) | Some(libc::ENOSYS)) {
            return Ok(BTreeMap::new());
        }
        return Err(err);
    }
    if list_len == 0 {
        return Ok(BTreeMap::new());
    }
    let mut name_buf = vec![0u8; list_len as usize];
    let got = unsafe {
        libc::llistxattr(
            cpath.as_ptr(),
            name_buf.as_mut_ptr() as *mut libc::c_char,
            name_buf.len(),
        )
    };
    if got < 0 {
        return Err(std::io::Error::last_os_error());
    }
    let mut out = BTreeMap::new();
    for name in name_buf[..got as usize].split(|&b| b == 0) {
        if name.is_empty() {
            continue;
        }
        let cname = CString::new(name)
            .map_err(|_| std::io::Error::new(std::io::ErrorKind::InvalidInput, "NUL in xattr"))?;
        let val_len =
            unsafe { libc::lgetxattr(cpath.as_ptr(), cname.as_ptr(), std::ptr::null_mut(), 0) };
        if val_len < 0 {
            let err = std::io::Error::last_os_error();
            if matches!(err.raw_os_error(), Some(libc::ENODATA)) {
                continue;
            }
            return Err(err);
        }
        let mut val = vec![0u8; val_len as usize];
        if val_len > 0 {
            let vgot = unsafe {
                libc::lgetxattr(
                    cpath.as_ptr(),
                    cname.as_ptr(),
                    val.as_mut_ptr() as *mut libc::c_void,
                    val.len(),
                )
            };
            if vgot < 0 {
                return Err(std::io::Error::last_os_error());
            }
            val.truncate(vgot as usize);
        }
        out.insert(name.to_vec(), val);
    }
    Ok(out)
}

#[cfg(target_os = "macos")]
fn read_xattrs(path: &Path) -> Result<BTreeMap<Vec<u8>, Vec<u8>>, std::io::Error> {
    let cpath = CString::new(path.as_os_str().as_bytes())
        .map_err(|_| std::io::Error::new(std::io::ErrorKind::InvalidInput, "NUL in path"))?;
    let list_len =
        unsafe { libc::listxattr(cpath.as_ptr(), std::ptr::null_mut(), 0, libc::XATTR_NOFOLLOW) };
    if list_len < 0 {
        let err = std::io::Error::last_os_error();
        if matches!(
            err.raw_os_error(),
            Some(libc::ENOTSUP) | Some(libc::EOPNOTSUPP) | Some(libc::ENOSYS)
        ) {
            return Ok(BTreeMap::new());
        }
        return Err(err);
    }
    if list_len == 0 {
        return Ok(BTreeMap::new());
    }
    let mut name_buf = vec![0u8; list_len as usize];
    let got = unsafe {
        libc::listxattr(
            cpath.as_ptr(),
            name_buf.as_mut_ptr() as *mut libc::c_char,
            name_buf.len(),
            libc::XATTR_NOFOLLOW,
        )
    };
    if got < 0 {
        return Err(std::io::Error::last_os_error());
    }
    let mut out = BTreeMap::new();
    for name in name_buf[..got as usize].split(|&b| b == 0) {
        if name.is_empty() {
            continue;
        }
        let cname = CString::new(name)
            .map_err(|_| std::io::Error::new(std::io::ErrorKind::InvalidInput, "NUL in xattr"))?;
        let val_len = unsafe {
            libc::getxattr(
                cpath.as_ptr(),
                cname.as_ptr(),
                std::ptr::null_mut(),
                0,
                0,
                libc::XATTR_NOFOLLOW,
            )
        };
        if val_len < 0 {
            let err = std::io::Error::last_os_error();
            if matches!(err.raw_os_error(), Some(libc::ENOATTR)) {
                continue;
            }
            return Err(err);
        }
        let mut val = vec![0u8; val_len as usize];
        if val_len > 0 {
            let vgot = unsafe {
                libc::getxattr(
                    cpath.as_ptr(),
                    cname.as_ptr(),
                    val.as_mut_ptr() as *mut libc::c_void,
                    val.len(),
                    0,
                    libc::XATTR_NOFOLLOW,
                )
            };
            if vgot < 0 {
                return Err(std::io::Error::last_os_error());
            }
            val.truncate(vgot as usize);
        }
        out.insert(name.to_vec(), val);
    }
    Ok(out)
}

#[cfg(not(any(target_os = "linux", target_os = "android", target_os = "macos")))]
fn read_xattrs(_path: &Path) -> Result<BTreeMap<Vec<u8>, Vec<u8>>, std::io::Error> {
    Ok(BTreeMap::new())
}

#[cfg(any(target_os = "linux", target_os = "android"))]
pub fn probe_fs_info(root: &Path) -> FsProbeInfo {
    let cpath = match CString::new(root.as_os_str().as_bytes()) {
        Ok(c) => c,
        Err(_) => {
            return FsProbeInfo {
                root: root.to_string_lossy().into_owned(),
                fs_type: "unknown".into(),
                available_bytes: None,
                hardlink: FsSupport::Untested,
                reverse_lookup: FsSupport::Untested,
                notes: "Invalid root path (NUL byte).".into(),
            };
        }
    };
    let mut stat: libc::statfs = unsafe { std::mem::zeroed() };
    let rc = unsafe { libc::statfs(cpath.as_ptr(), &mut stat) };
    if rc != 0 {
        return FsProbeInfo {
            root: root.to_string_lossy().into_owned(),
            fs_type: "unknown".into(),
            available_bytes: None,
            hardlink: FsSupport::Untested,
            reverse_lookup: FsSupport::Untested,
            notes: format!("statfs failed: {}", std::io::Error::last_os_error()),
        };
    }
    let f_type = stat.f_type as u64;
    let fs_type = match f_type {
        0xEF53 => "ext4",
        0x9123683E => "btrfs",
        0x58465342 => "xfs",
        0x2FC12FC1 => "zfs",
        0x01021994 => "tmpfs",
        0x794C7630 => "overlay",
        0x65735546 => "fuse",
        0x4D44 => "vfat",
        0x2011BAB0 => "exfat",
        0x6969 => "nfs",
        0xFF534D42 | 0xFE534D42 => "smb",
        _ => "posix-other",
    }
    .to_string();
    let hardlink = match fs_type.as_str() {
        "vfat" | "exfat" => FsSupport::Unavailable,
        "ext4" | "btrfs" | "xfs" | "zfs" | "tmpfs" | "overlay" => FsSupport::Supported,
        _ => FsSupport::Untested,
    };
    let avail = (stat.f_bavail as u64).saturating_mul(stat.f_bsize as u64);
    FsProbeInfo {
        root: root.to_string_lossy().into_owned(),
        fs_type,
        available_bytes: Some(avail),
        hardlink,
        reverse_lookup: FsSupport::Untested,
        notes: "Linux/Android statfs probe; reverse hardlink lookup never assumed without privileged API.".into(),
    }
}

#[cfg(target_os = "macos")]
pub fn probe_fs_info(root: &Path) -> FsProbeInfo {
    let cpath = match CString::new(root.as_os_str().as_bytes()) {
        Ok(c) => c,
        Err(_) => {
            return FsProbeInfo {
                root: root.to_string_lossy().into_owned(),
                fs_type: "unknown".into(),
                available_bytes: None,
                hardlink: FsSupport::Untested,
                reverse_lookup: FsSupport::Untested,
                notes: "Invalid root path (NUL byte).".into(),
            };
        }
    };
    let mut stat: libc::statfs = unsafe { std::mem::zeroed() };
    let rc = unsafe { libc::statfs(cpath.as_ptr(), &mut stat) };
    if rc != 0 {
        return FsProbeInfo {
            root: root.to_string_lossy().into_owned(),
            fs_type: "unknown".into(),
            available_bytes: None,
            hardlink: FsSupport::Untested,
            reverse_lookup: FsSupport::Untested,
            notes: format!("statfs failed: {}", std::io::Error::last_os_error()),
        };
    }
    let fs_type = unsafe {
        std::ffi::CStr::from_ptr(stat.f_fstypename.as_ptr())
            .to_string_lossy()
            .into_owned()
    };
    let hardlink = match fs_type.as_str() {
        "msdos" | "exfat" => FsSupport::Unavailable,
        "apfs" | "hfs" => FsSupport::Supported,
        _ => FsSupport::Untested,
    };
    let avail = (stat.f_bavail as u64).saturating_mul(stat.f_bsize as u64);
    FsProbeInfo {
        root: root.to_string_lossy().into_owned(),
        fs_type,
        available_bytes: Some(avail),
        hardlink,
        reverse_lookup: FsSupport::Untested,
        notes: "macOS statfs probe; APFS clones/snapshots never treated as independent failure domains.".into(),
    }
}

#[cfg(not(any(target_os = "linux", target_os = "android", target_os = "macos")))]
pub fn probe_fs_info(root: &Path) -> FsProbeInfo {
    FsProbeInfo {
        root: root.to_string_lossy().into_owned(),
        fs_type: "unix-other".into(),
        available_bytes: None,
        hardlink: FsSupport::Untested,
        reverse_lookup: FsSupport::Untested,
        notes: "Generic Unix fallback probe.".into(),
    }
}
