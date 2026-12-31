//! Native NTFS identity and private-path checks. All security descriptors and
//! variable-size buffers live through the corresponding Win32 call.
use super::{Result, ensure};
use crate::Stamp;
use std::{
    ffi::{OsStr, c_void},
    fs::{self, File, OpenOptions},
    io,
    mem::{MaybeUninit, size_of},
    os::windows::{
        ffi::OsStrExt,
        fs::{MetadataExt, OpenOptionsExt},
        io::AsRawHandle,
    },
    path::{Component, Path, PathBuf, Prefix},
    ptr::null_mut,
};

type Handle = *mut c_void;
type Sid = *mut c_void;
const READ_CONTROL: u32 = 0x0002_0000;
const SHARE_READ_WRITE_DELETE: u32 = 7;
const OPEN_REPARSE_POINT: u32 = 0x0020_0000;
const BACKUP_SEMANTICS: u32 = 0x0200_0000;
const FILE_READ_ATTRIBUTES: u32 = 0x80;
const FILE_ATTR_REPARSE: u32 = 0x400;
const FILE_ATTR_OFFLINE: u32 = 0x1000;
const FILE_ATTR_RECALL_OPEN: u32 = 0x40000;
const FILE_ATTR_RECALL_DATA: u32 = 0x400000;
const EPOCH_OFFSET: i64 = 116_444_736_000_000_000;

#[repr(C)]
#[derive(PartialEq, Eq)]
struct FileId {
    volume: u64,
    id: [u8; 16],
}
#[repr(C)]
struct Basic {
    created: i64,
    accessed: i64,
    written: i64,
    changed: i64,
    attributes: u32,
}
#[repr(C)]
struct Standard {
    allocation: i64,
    length: i64,
    links: u32,
    deleted: u8,
    directory: u8,
}
#[repr(C)]
struct SecurityAttributes {
    length: u32,
    descriptor: *mut c_void,
    inherit: i32,
}
#[repr(C)]
struct SidAndAttributes {
    sid: Sid,
    attributes: u32,
}
#[repr(C)]
struct Acl {
    revision: u8,
    reserved: u8,
    size: u16,
    count: u16,
    reserved2: u16,
}
#[repr(C)]
struct AccessAce {
    kind: u8,
    flags: u8,
    size: u16,
    mask: u32,
    sid: u32,
}

#[link(name = "kernel32")]
unsafe extern "system" {
    fn GetCurrentProcess() -> Handle;
    fn CloseHandle(handle: Handle) -> i32;
    fn LocalFree(memory: *mut c_void) -> *mut c_void;
    fn GetFileType(handle: Handle) -> u32;
    fn GetFileInformationByHandleEx(handle: Handle, class: i32, info: *mut c_void, len: u32)
    -> i32;
    fn GetVolumeInformationByHandleW(
        handle: Handle,
        volume: *mut u16,
        volume_size: u32,
        serial: *mut u32,
        component_size: *mut u32,
        flags: *mut u32,
        names: *mut u16,
        names_size: u32,
    ) -> i32;
    fn GetDriveTypeW(root: *const u16) -> u32;
    fn CreateDirectoryW(path: *const u16, attrs: *mut SecurityAttributes) -> i32;
    fn MoveFileExW(old: *const u16, new: *const u16, flags: u32) -> i32;
}
#[link(name = "advapi32")]
unsafe extern "system" {
    fn OpenProcessToken(process: Handle, access: u32, token: *mut Handle) -> i32;
    fn GetTokenInformation(
        token: Handle,
        class: i32,
        result: *mut c_void,
        len: u32,
        needed: *mut u32,
    ) -> i32;
    fn ConvertSidToStringSidW(sid: Sid, result: *mut *mut u16) -> i32;
    fn ConvertStringSecurityDescriptorToSecurityDescriptorW(
        sddl: *const u16,
        revision: u32,
        descriptor: *mut *mut c_void,
        len: *mut u32,
    ) -> i32;
    fn GetSecurityInfo(
        handle: Handle,
        obj: i32,
        fields: u32,
        owner: *mut Sid,
        group: *mut Sid,
        dacl: *mut *mut Acl,
        sacl: *mut *mut Acl,
        descriptor: *mut *mut c_void,
    ) -> u32;
    fn EqualSid(a: Sid, b: Sid) -> i32;
    fn IsValidSid(sid: Sid) -> i32;
    fn IsWellKnownSid(sid: Sid, kind: i32) -> i32;
    fn GetLengthSid(sid: Sid) -> u32;
    fn GetAce(acl: *const Acl, index: u32, ace: *mut *mut c_void) -> i32;
}

fn wide(s: &OsStr) -> Vec<u16> {
    s.encode_wide().chain(Some(0)).collect()
}
fn result(ok: i32) -> io::Result<()> {
    if ok == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}
struct Local(*mut c_void);
impl Drop for Local {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe { LocalFree(self.0) };
        }
    }
}
struct Token(Handle);
impl Drop for Token {
    fn drop(&mut self) {
        unsafe { CloseHandle(self.0) };
    }
}
struct User(Vec<usize>);
impl User {
    fn current() -> Result<Self> {
        let mut token = Token(null_mut());
        result(unsafe { OpenProcessToken(GetCurrentProcess(), 8, &mut token.0) })?;
        let mut bytes = 0;
        unsafe { GetTokenInformation(token.0, 1, null_mut(), 0, &mut bytes) };
        ensure!(
            (size_of::<SidAndAttributes>() as u32..=4096).contains(&bytes),
            "WINDOWS_TOKEN_UNAVAILABLE"
        );
        let mut buffer = vec![0usize; (bytes as usize).div_ceil(size_of::<usize>())];
        result(unsafe {
            GetTokenInformation(token.0, 1, buffer.as_mut_ptr().cast(), bytes, &mut bytes)
        })?;
        let user = Self(buffer);
        ensure!(
            unsafe { IsValidSid(user.sid()) } != 0,
            "WINDOWS_TOKEN_UNAVAILABLE"
        );
        Ok(user)
    }
    fn sid(&self) -> Sid {
        // The token query returns TOKEN_USER, starting with SID_AND_ATTRIBUTES.
        unsafe { (*(self.0.as_ptr().cast::<SidAndAttributes>())).sid }
    }
    fn sid_string(&self) -> Result<String> {
        let mut ptr = null_mut();
        result(unsafe { ConvertSidToStringSidW(self.sid(), &mut ptr) })?;
        let guard = Local(ptr.cast());
        let len = (0..2048)
            .find(|&i| unsafe { *ptr.add(i) } == 0)
            .ok_or_else(|| anyhow::anyhow!("WINDOWS_TOKEN_UNAVAILABLE"))?;
        let s = String::from_utf16(unsafe { std::slice::from_raw_parts(ptr, len) })?;
        drop(guard);
        Ok(s)
    }
}

pub(crate) fn checked_options(options: &mut OpenOptions) -> &mut OpenOptions {
    options
        .custom_flags(OPEN_REPARSE_POINT)
        .share_mode(SHARE_READ_WRITE_DELETE)
}

fn check_component(name: &OsStr) -> Result<()> {
    let s = name
        .to_str()
        .ok_or_else(|| anyhow::anyhow!("INVALID_PATH"))?;
    ensure!(
        !s.ends_with(['.', ' '])
            && !s
                .chars()
                .any(|c| c.is_control() || "<>:\"/\\|?*".contains(c)),
        "INVALID_PATH"
    );
    let first = s
        .split('.')
        .next()
        .unwrap_or_default()
        .trim_end()
        .to_ascii_uppercase();
    ensure!(
        !matches!(
            first.as_str(),
            "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
        ) && !["COM", "LPT"]
            .iter()
            .any(|p| first.strip_prefix(p).is_some_and(|tail| matches!(
                tail,
                "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
            ))),
        "INVALID_PATH"
    );
    Ok(())
}

pub(crate) fn check_path(path: &Path) -> Result<PathBuf> {
    let full = std::path::absolute(path)?;
    let mut parts = full.components();
    let Some(Component::Prefix(pfx)) = parts.next() else {
        anyhow::bail!("LOCAL_NTFS_REQUIRED");
    };
    let (Prefix::Disk(drive) | Prefix::VerbatimDisk(drive)) = pfx.kind() else {
        anyhow::bail!("LOCAL_NTFS_REQUIRED");
    };
    ensure!(
        parts.next() == Some(Component::RootDir),
        "LOCAL_NTFS_REQUIRED"
    );
    let mount = [u16::from(drive), b':' as u16, b'\\' as u16, 0];
    ensure!(
        unsafe { GetDriveTypeW(mount.as_ptr()) } == 3,
        "LOCAL_NTFS_REQUIRED"
    );
    let mut prefix = PathBuf::from(pfx.as_os_str());
    prefix.push(r"\");
    for component in parts {
        let Component::Normal(name) = component else {
            anyhow::bail!("INVALID_PATH");
        };
        check_component(name)?;
        prefix.push(name);
        match fs::symlink_metadata(&prefix) {
            Ok(m) => ensure!(m.file_attributes() & FILE_ATTR_REPARSE == 0, "LINK_BLOCKED"),
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
    }
    Ok(full)
}

fn info<T>(file: &File, class: i32) -> Result<T> {
    let mut data = MaybeUninit::<T>::zeroed();
    result(unsafe {
        GetFileInformationByHandleEx(
            file.as_raw_handle(),
            class,
            data.as_mut_ptr().cast(),
            size_of::<T>() as u32,
        )
    })?;
    Ok(unsafe { data.assume_init() })
}

pub(crate) fn open_info(path: &Path) -> Result<File> {
    check_path(path)?;
    let file = OpenOptions::new()
        .access_mode(FILE_READ_ATTRIBUTES | READ_CONTROL)
        .custom_flags(OPEN_REPARSE_POINT | BACKUP_SEMANTICS)
        .share_mode(SHARE_READ_WRITE_DELETE)
        .open(path)?;
    check_local_handle(&file)?;
    Ok(file)
}

fn check_local_handle(file: &File) -> Result<()> {
    ensure!(
        unsafe { GetFileType(file.as_raw_handle()) } == 1,
        "LOCAL_NTFS_REQUIRED"
    );
    let mut filesystem = [0u16; 32];
    result(unsafe {
        GetVolumeInformationByHandleW(
            file.as_raw_handle(),
            null_mut(),
            0,
            null_mut(),
            null_mut(),
            null_mut(),
            filesystem.as_mut_ptr(),
            filesystem.len() as u32,
        )
    })?;
    ensure!(
        filesystem.starts_with(&[78, 84, 70, 83, 0]),
        "LOCAL_NTFS_REQUIRED"
    );
    let b: Basic = info(file, 0)?;
    ensure!(b.attributes & FILE_ATTR_REPARSE == 0, "LINK_BLOCKED");
    ensure!(
        b.attributes & (FILE_ATTR_OFFLINE | FILE_ATTR_RECALL_OPEN | FILE_ATTR_RECALL_DATA) == 0,
        "DATALESS"
    );
    Ok(())
}

fn file_identity(file: &File, basic: &Basic) -> Result<String> {
    let id: FileId = info(file, 18)?; // FileIdInfo
    ensure!(
        basic.created > 0 && id.id.iter().any(|&b| b != 0),
        "WINDOWS_ID_UNAVAILABLE"
    );
    Ok(format!(
        "ntfs:{:016x}:{}:{}",
        id.volume,
        hex::encode(id.id),
        basic.created
    ))
}

pub(crate) fn identity(file: &File) -> Result<String> {
    let b: Basic = info(file, 0)?;
    file_identity(file, &b)
}

pub(crate) fn stamp(file: &File) -> Result<Stamp> {
    check_local_handle(file)?;
    let b: Basic = info(file, 0)?; // FileBasicInfo
    let s: Standard = info(file, 1)?; // FileStandardInfo
    ensure!(
        s.directory == 0 && s.deleted == 0 && s.links > 0 && s.length >= 0,
        "NOT_REGULAR"
    );
    ensure!(b.written > 0 && b.changed > 0, "WINDOWS_STAMP_UNAVAILABLE");
    Ok(Stamp {
        key: file_identity(file, &b)?,
        size: s.length as u64,
        changed: format!("{}:{}", b.written, b.changed),
        links: u64::from(s.links),
        modified: (b.written - EPOCH_OFFSET).div_euclid(10_000_000),
    })
}

pub(crate) fn require_private(file: &File) -> Result<()> {
    check_local_handle(file)?;
    let user = User::current()?;
    let mut owner = null_mut();
    let mut dacl = null_mut();
    let mut descriptor = Local(null_mut());
    let status = unsafe {
        GetSecurityInfo(
            file.as_raw_handle(),
            1,
            5,
            &mut owner,
            null_mut(),
            &mut dacl,
            null_mut(),
            &mut descriptor.0,
        )
    };
    if status != 0 {
        return Err(io::Error::from_raw_os_error(status as i32).into());
    }
    ensure!(
        !owner.is_null() && unsafe { EqualSid(owner, user.sid()) } != 0 && !dacl.is_null(),
        "INSECURE_WINDOWS_ACL"
    );
    let count = unsafe { (*dacl).count };
    ensure!((1..=256).contains(&count), "INSECURE_WINDOWS_ACL");
    for i in 0..count {
        let mut raw = null_mut();
        result(unsafe { GetAce(dacl, u32::from(i), &mut raw) })?;
        let ace = raw.cast::<AccessAce>();
        // Only simple allow and deny ACEs have this layout. Unknown object
        // ACEs and callback ACEs fail closed instead of guessing their effect.
        ensure!(!ace.is_null(), "INSECURE_WINDOWS_ACL");
        let (kind, size) = unsafe { ((*ace).kind, usize::from((*ace).size)) };
        ensure!(kind <= 1 && size >= 16, "INSECURE_WINDOWS_ACL");
        let sid = unsafe { std::ptr::addr_of_mut!((*ace).sid).cast() };
        ensure!(
            unsafe { IsValidSid(sid) } != 0 && unsafe { GetLengthSid(sid) } as usize <= size - 8,
            "INSECURE_WINDOWS_ACL"
        );
        if kind == 0 && unsafe { (*ace).mask } != 0 {
            // SYSTEM and built-in administrators already have OS-level
            // authority over the account. No other principal may have access.
            ensure!(
                unsafe { EqualSid(sid, user.sid()) } != 0
                    || unsafe { IsWellKnownSid(sid, 22) } != 0
                    || unsafe { IsWellKnownSid(sid, 26) } != 0,
                "INSECURE_WINDOWS_ACL"
            );
        }
    }
    Ok(())
}

pub(crate) fn create_private_tree(path: &Path) -> Result<PathBuf> {
    let full = check_path(path)?;
    let mut missing = Vec::new();
    for p in full.ancestors() {
        match fs::symlink_metadata(p) {
            Ok(m) => {
                ensure!(m.is_dir() && !super::is_link(&m), "INVALID_ROOT");
                break;
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => missing.push(p),
            Err(e) => return Err(e.into()),
        }
    }
    if !missing.is_empty() {
        let user = User::current()?.sid_string()?;
        let sddl = wide(OsStr::new(&format!(
            "O:{user}D:P(A;OICI;FA;;;{user})(A;OICI;FA;;;SY)"
        )));
        let mut descriptor = Local(null_mut());
        result(unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                sddl.as_ptr(),
                1,
                &mut descriptor.0,
                null_mut(),
            )
        })?;
        let mut attrs = SecurityAttributes {
            length: size_of::<SecurityAttributes>() as u32,
            descriptor: descriptor.0,
            inherit: 0,
        };
        for p in missing.into_iter().rev() {
            check_path(p)?;
            if let Err(e) =
                result(unsafe { CreateDirectoryW(wide(p.as_os_str()).as_ptr(), &mut attrs) })
                && e.kind() != io::ErrorKind::AlreadyExists
            {
                return Err(e.into());
            }
            require_private(&open_info(p)?)?;
        }
    }
    require_private(&open_info(&full)?)?;
    Ok(full.canonicalize()?)
}

pub(crate) fn persist(temp: tempfile::NamedTempFile, path: &Path) -> Result<()> {
    check_path(path)?;
    let source = temp.path().to_path_buf();
    // MOVEFILE_WRITE_THROUGH, even for a same-volume move. No replacement,
    // cross-volume copy or directory substitution is permitted.
    require_private(temp.as_file())?;
    require_private(&open_info(
        path.parent()
            .ok_or_else(|| anyhow::anyhow!("INVALID_PATH"))?,
    )?)?;
    // NTFS can tunnel the deleted destination's creation time onto the
    // renamed file. The open handle keeps its volume and FileId stable even
    // in that case. Never accept a different file, including a path swap.
    let expected: FileId = info(temp.as_file(), 18)?;
    ensure!(stamp(temp.as_file())?.links == 1, "UNSAFE_STATE_FILE");
    result(unsafe {
        MoveFileExW(
            wide(source.as_os_str()).as_ptr(),
            wide(path.as_os_str()).as_ptr(),
            8,
        )
    })?;
    let actual = open_info(path)?;
    let current = stamp(temp.as_file())?;
    ensure!(
        info::<FileId>(&actual, 18)? == expected
            && current.links == 1
            && stamp(&actual)? == current,
        "STALE_PLAN"
    );
    require_private(&actual)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn publish_after_same_name_deletion_preserves_live_file_identity() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let parent = create_private_tree(&temp.path().join("private"))?;
        let dest = parent.join("manifest.bin");
        for i in 0..3u8 {
            let mut stage = tempfile::NamedTempFile::new_in(&parent)?;
            stage.write_all(&[i; 64])?;
            stage.as_file().sync_all()?;
            let live = stage.as_file().try_clone()?;
            let expected: FileId = info(&live, 18)?;
            persist(stage, &dest)?;
            let published = open_info(&dest)?;
            assert!(info::<FileId>(&published, 18)? == expected);
            assert_eq!(stamp(&live)?, stamp(&published)?);
            assert!(crate::publish(&dest, |_| Ok(())).is_err());
            assert_eq!(fs::read(&dest)?, [i; 64]);
            drop(published);
            drop(live);
            fs::remove_file(&dest)?;
        }
        Ok(())
    }
}
