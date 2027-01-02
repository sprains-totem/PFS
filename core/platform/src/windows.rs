//! Windows (Win32) OS implementations for `pfs-platform`.
//!
//! Uses `windows-sys` for:
//! - `GetFileInformationByHandle` (`dwVolumeSerialNumber`, 64-bit `nFileIndexHigh/Low`, `nNumberOfLinks`)
//! - `GetVolumeInformationW` (`NTFS`/`ReFS` vs `FAT32`/`exFAT`)
//! - `GetNamedSecurityInfoW` + `ConvertSecurityDescriptorToStringSecurityDescriptorW` (D15 SDDL check)
//! - `SHFileOperationW` (`FO_DELETE | FOF_ALLOWUNDO` Recycle Bin)
//! - `CredWriteW` / `CredReadW` / `CredDeleteW` (Credential Manager)

use crate::{FileStatIdentity, FsProbeInfo};
use pfs_model::{ErrorCode, FsSupport, PfsError, PfsResult};
use std::ffi::OsStr;
use std::fs::File;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::io::AsRawHandle;
use std::path::Path;
use windows_sys::Win32::Foundation::{CloseHandle, LocalFree, FALSE, FILETIME, INVALID_HANDLE_VALUE};
use windows_sys::Win32::Security::Authorization::{
    ConvertSecurityDescriptorToStringSecurityDescriptorW, GetNamedSecurityInfoW, SE_FILE_OBJECT,
};
use windows_sys::Win32::Security::{
    DACL_SECURITY_INFORMATION, OWNER_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR,
};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, GetFileInformationByHandle, GetVolumeInformationW, BY_HANDLE_FILE_INFORMATION,
    FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_READ_ATTRIBUTES,
    FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
};

fn to_wide_null(s: &OsStr) -> Vec<u16> {
    s.encode_wide().chain(std::iter::once(0)).collect()
}

fn filetime_to_unix_ns(ft: FILETIME) -> i64 {
    let ticks = ((ft.dwHighDateTime as u64) << 32) | (ft.dwLowDateTime as u64);
    // Windows epoch (1601-01-01) to Unix epoch (1970-01-01) offset in 100ns ticks.
    const EPOCH_DIFF: u64 = 116_444_736_000_000_000;
    if ticks >= EPOCH_DIFF {
        ((ticks - EPOCH_DIFF) as i64).saturating_mul(100)
    } else {
        0
    }
}

pub fn read_file_identity(path: &Path) -> PfsResult<FileStatIdentity> {
    let wide = to_wide_null(path.as_os_str());
    let handle = unsafe {
        CreateFileW(
            wide.as_ptr(),
            FILE_READ_ATTRIBUTES,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            std::ptr::null(),
            OPEN_EXISTING,
            FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT,
            std::ptr::null_mut(),
        )
    };
    if handle == INVALID_HANDLE_VALUE {
        return Err(PfsError::new(
            ErrorCode::SourceOffline,
            format!("CreateFileW failed: {}", std::io::Error::last_os_error()),
            "Verify source volume is mounted and readable.",
        ));
    }
    let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
    let ok = unsafe { GetFileInformationByHandle(handle, &mut info) };
    unsafe { CloseHandle(handle) };
    if ok == FALSE {
        return Err(PfsError::new(
            ErrorCode::SourceOffline,
            format!(
                "GetFileInformationByHandle failed: {}",
                std::io::Error::last_os_error()
            ),
            "Verify source volume supports file identity queries.",
        ));
    }
    let file_index = ((info.nFileIndexHigh as u64) << 32) | (info.nFileIndexLow as u64);
    let size_bytes = ((info.nFileSizeHigh as u64) << 32) | (info.nFileSizeLow as u64);
    let created_ns = filetime_to_unix_ns(info.ftCreationTime);
    let mtime_ns = filetime_to_unix_ns(info.ftLastWriteTime);
    Ok(FileStatIdentity {
        volume_scope: format!("vol:{:08x}", info.dwVolumeSerialNumber),
        file_id: format!("idx:{:016x}", file_index),
        incarnation: if created_ns > 0 {
            format!("bt:{}", created_ns)
        } else {
            "stable".to_string()
        },
        size_bytes,
        allocated_bytes: None,
        mtime_ns,
        nlink: info.nNumberOfLinks as u64,
    })
}

pub fn same_file_identity(a: &Path, b: &Path) -> bool {
    match (read_file_identity(a), read_file_identity(b)) {
        (Ok(ia), Ok(ib)) => ia.volume_scope == ib.volume_scope && ia.file_id == ib.file_id,
        _ => false,
    }
}

pub fn file_stat_sig(f: &File) -> PfsResult<(u64, u64, u64, i64, i64)> {
    let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
    let ok = unsafe { GetFileInformationByHandle(f.as_raw_handle(), &mut info) };
    if ok == FALSE {
        return Err(PfsError::new(
            ErrorCode::SourceOffline,
            format!(
                "GetFileInformationByHandle failed: {}",
                std::io::Error::last_os_error()
            ),
            "Retry.",
        ));
    }
    let file_index = ((info.nFileIndexHigh as u64) << 32) | (info.nFileIndexLow as u64);
    let size_bytes = ((info.nFileSizeHigh as u64) << 32) | (info.nFileSizeLow as u64);
    let mtime_ns = filetime_to_unix_ns(info.ftLastWriteTime);
    Ok((
        info.dwVolumeSerialNumber as u64,
        file_index,
        size_bytes,
        mtime_ns / 1_000_000_000,
        mtime_ns % 1_000_000_000,
    ))
}

fn read_sddl(path: &Path) -> Option<String> {
    let wide = to_wide_null(path.as_os_str());
    let mut sd: PSECURITY_DESCRIPTOR = std::ptr::null_mut();
    let status = unsafe {
        GetNamedSecurityInfoW(
            wide.as_ptr(),
            SE_FILE_OBJECT,
            OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &mut sd,
        )
    };
    if status != 0 || sd.is_null() {
        return None;
    }
    let mut sddl_ptr: *mut u16 = std::ptr::null_mut();
    let mut sddl_len: u32 = 0;
    let ok = unsafe {
        ConvertSecurityDescriptorToStringSecurityDescriptorW(
            sd,
            1, // SDDL_REVISION_1
            OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
            &mut sddl_ptr,
            &mut sddl_len,
        )
    };
    let result = if ok != FALSE && !sddl_ptr.is_null() {
        let slice = unsafe { std::slice::from_raw_parts(sddl_ptr, sddl_len as usize) };
        let end = slice.iter().position(|&c| c == 0).unwrap_or(slice.len());
        let s = String::from_utf16_lossy(&slice[..end]);
        unsafe { LocalFree(sddl_ptr as *mut _) };
        Some(s)
    } else {
        None
    };
    unsafe { LocalFree(sd as *mut _) };
    result
}

/// D15 permission parity on Windows: compares owner+DACL SDDL strings (fail closed on error).
pub fn check_merge_permissions(a: &Path, b: &Path) -> PfsResult<bool> {
    match (read_sddl(a), read_sddl(b)) {
        (Some(sa), Some(sb)) => Ok(sa == sb),
        _ => Ok(false),
    }
}

pub fn probe_fs_info(root: &Path) -> FsProbeInfo {
    let mut root_str = root.to_string_lossy().into_owned();
    if !root_str.ends_with('\\') && !root_str.ends_with('/') {
        root_str.push('\\');
    }
    let wide = to_wide_null(OsStr::new(&root_str));
    let mut fs_name = [0u16; 64];
    let ok = unsafe {
        GetVolumeInformationW(
            wide.as_ptr(),
            std::ptr::null_mut(),
            0,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            fs_name.as_mut_ptr(),
            fs_name.len() as u32,
        )
    };
    let fs_type = if ok != FALSE {
        let end = fs_name
            .iter()
            .position(|&c| c == 0)
            .unwrap_or(fs_name.len());
        String::from_utf16_lossy(&fs_name[..end])
    } else {
        "unknown".into()
    };
    let hardlink = match fs_type.to_ascii_uppercase().as_str() {
        "NTFS" | "REFS" => FsSupport::Supported,
        "FAT" | "FAT32" | "EXFAT" => FsSupport::Unavailable,
        _ => FsSupport::Untested,
    };
    FsProbeInfo {
        root: root.to_string_lossy().into_owned(),
        fs_type,
        available_bytes: None,
        hardlink,
        reverse_lookup: FsSupport::Untested,
        notes: "Windows GetVolumeInformationW probe; CfAPI sync root remains experimental.".into(),
    }
}

/// Move a file to the Windows Recycle Bin using `SHFileOperationW`.
pub fn move_to_recycle_bin(path: &Path) -> PfsResult<()> {
    use windows_sys::Win32::UI::Shell::{
        SHFileOperationW, FOF_ALLOWUNDO, FOF_NOCONFIRMATION, FOF_NOERRORUI, FOF_SILENT, FO_DELETE,
        SHFILEOPSTRUCTW,
    };
    // SHFILEOPSTRUCTW requires a double-NUL-terminated UTF-16 path string.
    let mut from: Vec<u16> = path.as_os_str().encode_wide().collect();
    from.push(0);
    from.push(0);
    let mut op = SHFILEOPSTRUCTW {
        hwnd: std::ptr::null_mut(),
        wFunc: FO_DELETE,
        pFrom: from.as_ptr(),
        pTo: std::ptr::null(),
        fFlags: (FOF_ALLOWUNDO | FOF_NOCONFIRMATION | FOF_NOERRORUI | FOF_SILENT) as u16,
        fAnyOperationsAborted: FALSE,
        hNameMappings: std::ptr::null_mut(),
        lpszProgressTitle: std::ptr::null(),
    };
    let rc = unsafe { SHFileOperationW(&mut op) };
    if rc != 0 || op.fAnyOperationsAborted != FALSE {
        return Err(PfsError::new(
            ErrorCode::StorageError,
            format!("SHFileOperationW failed with code {}", rc),
            "Move the source file to Recycle Bin manually.",
        ));
    }
    Ok(())
}

/// Store a generic secret in Windows Credential Manager (`CredWriteW`).
pub fn credman_set(target: &str, secret: &str) -> PfsResult<()> {
    use windows_sys::Win32::Security::Credentials::{
        CredWriteW, CREDENTIALW, CRED_PERSIST_LOCAL_MACHINE, CRED_TYPE_GENERIC,
    };
    let mut target_w = to_wide_null(OsStr::new(target));
    let mut blob = secret.as_bytes().to_vec();
    let cred = CREDENTIALW {
        Flags: 0,
        Type: CRED_TYPE_GENERIC,
        TargetName: target_w.as_mut_ptr(),
        Comment: std::ptr::null_mut(),
        LastWritten: FILETIME {
            dwLowDateTime: 0,
            dwHighDateTime: 0,
        },
        CredentialBlobSize: blob.len() as u32,
        CredentialBlob: blob.as_mut_ptr(),
        Persist: CRED_PERSIST_LOCAL_MACHINE,
        AttributeCount: 0,
        Attributes: std::ptr::null_mut(),
        TargetAlias: std::ptr::null_mut(),
        UserName: std::ptr::null_mut(),
    };
    let ok = unsafe { CredWriteW(&cred, 0) };
    if ok == FALSE {
        return Err(PfsError::new(
            ErrorCode::PermissionRequired,
            format!("CredWriteW failed: {}", std::io::Error::last_os_error()),
            "Use FileEncryptedSecretStore fallback or check Credential Manager permissions.",
        ));
    }
    Ok(())
}

/// Read a generic secret from Windows Credential Manager (`CredReadW`).
pub fn credman_get(target: &str) -> PfsResult<Option<String>> {
    use windows_sys::Win32::Security::Credentials::{
        CredFree, CredReadW, CREDENTIALW, CRED_TYPE_GENERIC,
    };
    let target_w = to_wide_null(OsStr::new(target));
    let mut pcred: *mut CREDENTIALW = std::ptr::null_mut();
    let ok = unsafe { CredReadW(target_w.as_ptr(), CRED_TYPE_GENERIC, 0, &mut pcred) };
    if ok == FALSE || pcred.is_null() {
        return Ok(None);
    }
    let val = unsafe {
        let cred = &*pcred;
        let slice = std::slice::from_raw_parts(cred.CredentialBlob, cred.CredentialBlobSize as usize);
        let s = String::from_utf8_lossy(slice).into_owned();
        CredFree(pcred as *mut _);
        s
    };
    Ok(Some(val))
}

/// Delete a generic secret from Windows Credential Manager (`CredDeleteW`).
pub fn credman_delete(target: &str) -> PfsResult<()> {
    use windows_sys::Win32::Security::Credentials::{CredDeleteW, CRED_TYPE_GENERIC};
    let target_w = to_wide_null(OsStr::new(target));
    let _ = unsafe { CredDeleteW(target_w.as_ptr(), CRED_TYPE_GENERIC, 0) };
    Ok(())
}
