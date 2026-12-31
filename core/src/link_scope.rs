//! Conservative local hard-link policy. Refuse ambiguous ACLs and sharing changes.
use crate::{Stamp, identity};
use anyhow::{Context, Result, ensure};
use std::{
    ffi::{CStr, CString},
    fs::{File, Metadata, OpenOptions},
    io,
    os::{
        fd::AsRawFd,
        unix::{
            ffi::OsStrExt,
            fs::{MetadataExt, OpenOptionsExt},
        },
    },
    path::Path,
};

#[cfg(target_os = "macos")]
fn reject_acl(file: &File, directory: bool) -> Result<()> {
    use std::ffi::c_void;
    unsafe extern "C" {
        fn acl_get_fd_np(fd: libc::c_int, kind: libc::c_int) -> *mut c_void;
        fn acl_free(acl: *mut c_void) -> libc::c_int;
    }
    // Darwin returns ENOENT for a file with no extended ACL.
    const ACL_TYPE_EXTENDED: libc::c_int = 0x100;
    let _ = directory;
    let acl = unsafe { acl_get_fd_np(file.as_raw_fd(), ACL_TYPE_EXTENDED) };
    if !acl.is_null() {
        unsafe { acl_free(acl) };
        anyhow::bail!("UNSUPPORTED_ACL");
    }
    let last = io::Error::last_os_error();
    ensure!(last.raw_os_error() == Some(libc::ENOENT), "ACL_UNAVAILABLE");
    Ok(())
}

#[cfg(target_os = "linux")]
fn reject_acl(file: &File, directory: bool) -> Result<()> {
    for attr in [c"system.posix_acl_access", c"system.posix_acl_default"] {
        if !directory && attr == c"system.posix_acl_default" {
            continue;
        }
        let n =
            unsafe { libc::fgetxattr(file.as_raw_fd(), attr.as_ptr(), std::ptr::null_mut(), 0) };
        ensure!(n < 0, "UNSUPPORTED_ACL");
        ensure!(
            io::Error::last_os_error().raw_os_error() == Some(libc::ENODATA),
            "ACL_UNAVAILABLE"
        );
    }
    Ok(())
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn reject_acl(_: &File, _: bool) -> Result<()> {
    anyhow::bail!("ACL_UNAVAILABLE");
}

fn local_volume(file: &File) -> Result<()> {
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    {
        let mut stats = std::mem::MaybeUninit::<libc::statfs>::zeroed();
        ensure!(
            unsafe { libc::fstatfs(file.as_raw_fd(), stats.as_mut_ptr()) } == 0,
            "FILESYSTEM_UNAVAILABLE"
        );
        let stats = unsafe { stats.assume_init() };
        #[cfg(target_os = "macos")]
        ensure!(
            stats.f_flags & libc::MNT_LOCAL as u32 != 0
                && stats.f_flags & libc::MNT_IGNORE_OWNERSHIP as u32 == 0,
            "UNSUPPORTED_FILESYSTEM"
        );
        #[cfg(target_os = "linux")]
        ensure!(
            matches!(
                stats.f_type as u64,
                0xef53 | 0x9123683e | 0x58465342 | 0x1021994 | 0x794c7630
            ),
            "UNSUPPORTED_FILESYSTEM"
        );
        Ok(())
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        let _ = file;
        anyhow::bail!("UNSUPPORTED_FILESYSTEM")
    }
}

#[derive(PartialEq, Eq)]
struct Boundary(u64, u32, u32, u32);

fn boundary(file: &File, directory: bool) -> Result<Boundary> {
    let m = file.metadata()?;
    ensure!(
        if directory { m.is_dir() } else { m.is_file() },
        "PERMISSION_REQUIRED"
    );
    ensure!(
        m.uid() == unsafe { libc::geteuid() } && m.mode() & 0o7022 == 0,
        "SHARING_BOUNDARY_CHANGED"
    );
    reject_acl(file, directory)?;
    Ok(Boundary(m.dev(), m.uid(), m.gid(), m.mode() & 0o777))
}

pub(crate) fn open_dir(p: &Path) -> Result<File> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(p)
        .context("DIRECTORY_UNAVAILABLE")?;
    let actual = file.metadata()?;
    ensure!(
        p.canonicalize()? == p && identity(&actual) == identity(&std::fs::symlink_metadata(p)?),
        "ROOT_CHANGED"
    );
    Ok(file)
}

pub(crate) fn boundary_stamp(file: &File) -> Result<String> {
    local_volume(file)?;
    let Boundary(dev, uid, gid, mode) = boundary(file, true)?;
    ensure!(mode & 0o700 == 0o700, "PERMISSION_REQUIRED");
    Ok(format!("{dev}:{uid}:{gid}:{mode}"))
}

pub(crate) fn check_roots(source: &Path, expected: &str, target: &Path) -> Result<(File, File)> {
    let source_dir = open_dir(source).context("SOURCE_OFFLINE")?;
    let target_dir = open_dir(target)?;
    let a = source_dir.metadata()?;
    let b = target_dir.metadata()?;
    ensure!(identity(&a) == expected, "SOURCE_ROOT_CHANGED");
    ensure!(a.dev() == b.dev(), "CROSS_VOLUME");
    check_paths(source, &source_dir, target, &target_dir)?;
    Ok((source_dir, target_dir))
}

// Examine both paths below their common ancestor. A restrictive directory on one
// side can be a sharing boundary even when both leaf directories have equal modes.
fn check_paths(src: &Path, source_dir: &File, dst: &Path, target_dir: &File) -> Result<()> {
    let common = src
        .ancestors()
        .find(|p| dst.starts_with(p))
        .context("INVALID_DESTINATION")?;
    ensure!(common != src && common != dst, "SOURCE_OVERLAP");
    let expected = boundary(target_dir, true)?;
    ensure!(
        expected == boundary(source_dir, true)?,
        "SHARING_BOUNDARY_CHANGED"
    );
    for leaf in [src, dst] {
        for dir in leaf.ancestors().skip(1).take_while(|p| *p != common) {
            ensure!(
                boundary(&open_dir(dir)?, true)? == expected,
                "SHARING_BOUNDARY_CHANGED"
            );
        }
    }
    Ok(())
}

pub(crate) fn check_link(
    file: &File,
    src: &Path,
    dst: &Path,
    stamp: &Stamp,
) -> Result<(File, File)> {
    let parent = src.parent().context("INVALID_PATH")?;
    let from = open_dir(parent)?;
    let to = open_dir(dst)?;
    ensure!(
        file.metadata()?.dev() == to.metadata()?.dev(),
        "CROSS_VOLUME"
    );
    local_volume(&to)?;
    let Boundary(dev, uid, gid, _) = boundary(&to, true)?;
    let Boundary(file_dev, file_uid, file_gid, mode) = boundary(file, false)?;
    ensure!(
        (dev, uid, gid) == (file_dev, file_uid, file_gid) && mode & 0o400 != 0,
        "SHARING_BOUNDARY_CHANGED"
    );
    check_paths(parent, &from, dst, &to)?;
    stamp.check(src, file)?;
    Ok((from, to))
}

pub(crate) fn component(path: &Path) -> Result<CString> {
    Ok(CString::new(
        path.file_name().context("INVALID_PATH")?.as_bytes(),
    )?)
}

fn same_directory(a: &File, b: &Metadata) -> Result<()> {
    ensure!(identity(&a.metadata()?) == identity(b), "ROOT_CHANGED");
    Ok(())
}

pub(crate) fn create_child(parent: &File, root: &Path, name: &CStr) -> Result<()> {
    same_directory(parent, &std::fs::symlink_metadata(root)?)?;
    let mode = parent.metadata()?.mode() & 0o777;
    if unsafe { libc::mkdirat(parent.as_raw_fd(), name.as_ptr(), mode as libc::mode_t) } != 0 {
        return Err(io::Error::last_os_error().into());
    }
    parent.sync_all()?;
    Ok(())
}

pub(crate) fn hard_link(from: &File, src: &Path, to: &File, dest: &Path) -> Result<()> {
    same_directory(
        from,
        &std::fs::symlink_metadata(src.parent().context("INVALID_PATH")?)?,
    )?;
    same_directory(
        to,
        &std::fs::symlink_metadata(dest.parent().context("INVALID_PATH")?)?,
    )?;
    let old = component(src)?;
    let new = component(dest)?;
    // linkat does not overwrite an entry or follow a symbolic source link.
    if unsafe {
        libc::linkat(
            from.as_raw_fd(),
            old.as_ptr(),
            to.as_raw_fd(),
            new.as_ptr(),
            0,
        )
    } != 0
    {
        return Err(io::Error::last_os_error().into());
    }
    to.sync_all()?;
    Ok(())
}

pub(crate) fn file_identity(file: &File) -> Result<String> {
    Ok(identity(&file.metadata()?))
}
