//! PFS Core. One SQLite writer per local space, no background service required.
use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File},
    io::{Read, Write},
    path::{Path, PathBuf},
    time::UNIX_EPOCH,
};

#[cfg(feature = "catalog")]
mod archive;
#[cfg(feature = "catalog")]
mod archive_queue;
#[cfg(feature = "catalog")]
mod catalog;
#[cfg(all(feature = "catalog", unix))]
mod link_scope;
#[cfg(all(feature = "catalog", windows))]
#[path = "link_scope_disabled.rs"]
mod link_scope;
#[cfg(feature = "catalog")]
mod query;
#[cfg(feature = "catalog")]
pub use catalog::*;
#[cfg(feature = "catalog")]
pub use query::*;
pub mod grants;
pub use grants::kind;
pub mod platform;
pub mod protocol;
#[cfg(feature = "catalog")]
pub mod sync;
pub mod sync_format;
#[cfg(feature = "vault")]
pub mod vault;

pub fn id() -> String {
    uuid::Uuid::new_v4().to_string()
}
pub fn now() -> i64 {
    UNIX_EPOCH.elapsed().unwrap_or_default().as_millis() as i64
}
pub fn digest(bytes: impl AsRef<[u8]>) -> String {
    hex::encode(Sha256::digest(bytes))
}
pub fn text(p: &Path) -> Result<&str> {
    p.to_str()
        .ok_or_else(|| anyhow::anyhow!("UNSUPPORTED_PATH"))
}
#[cfg(unix)]
pub fn identity(m: &fs::Metadata) -> String {
    use std::os::unix::fs::MetadataExt;
    let birth = m
        .created()
        .ok()
        .and_then(|d| d.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    format!("{}:{}:{}", m.dev(), m.ino(), birth)
}
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Stamp {
    pub key: String,
    pub size: u64,
    pub changed: String,
    pub links: u64,
    pub modified: i64,
}
impl Stamp {
    #[cfg(unix)]
    pub fn from(m: &fs::Metadata) -> Result<Self> {
        use std::os::unix::fs::MetadataExt;
        ensure!(m.is_file(), "NOT_REGULAR");
        #[cfg(target_os = "macos")]
        {
            use std::os::macos::fs::MetadataExt;
            ensure!(m.st_flags() & 0x40000000 == 0, "DATALESS");
        }
        Ok(Self {
            key: identity(m),
            size: m.len(),
            changed: format!(
                "{}:{}:{}:{}",
                m.mtime(),
                m.mtime_nsec(),
                m.ctime(),
                m.ctime_nsec()
            ),
            links: m.nlink(),
            modified: m.mtime(),
        })
    }
    pub fn at(p: &Path) -> Result<Self> {
        #[cfg(unix)]
        return Self::from(&fs::symlink_metadata(p)?);
        #[cfg(windows)]
        platform::stamp(&platform::open_read(p)?)
    }
    pub fn from_file(f: &File) -> Result<Self> {
        #[cfg(unix)]
        return Self::from(&f.metadata()?);
        #[cfg(windows)]
        platform::stamp(f)
    }
    pub fn check(&self, p: &Path, f: &File) -> Result<()> {
        ensure!(
            Self::from_file(f)? == *self && Self::at(p)? == *self && fs::canonicalize(p)? == p,
            "STALE_PLAN"
        );
        Ok(())
    }
    pub fn open(&self, p: &Path) -> Result<File> {
        let f = platform::open_read(p)?;
        self.check(p, &f)?;
        Ok(f)
    }
}
pub fn full_hash(
    mut r: impl Read,
    mut progress: impl FnMut() -> Result<()>,
) -> Result<(u64, String)> {
    let mut h = Sha256::new();
    let mut buf = vec![0; 256 * 1024];
    let mut len = 0;
    loop {
        progress()?;
        let n = r.read(&mut buf)?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
        len += n as u64;
    }
    Ok((len, hex::encode(h.finalize())))
}
pub fn safe_child(root: &Path, relative: &Path) -> Result<PathBuf> {
    ensure!(
        relative.components().next().is_some()
            && relative
                .components()
                .all(|c| matches!(c, std::path::Component::Normal(_))),
        "INVALID_PATH"
    );
    #[cfg(windows)]
    platform::check_path(&root.join(relative))?;
    let mut dest = root.to_owned();
    for component in relative.components() {
        dest.push(component);
        match fs::symlink_metadata(&dest) {
            Ok(m) => ensure!(!platform::is_link(&m), "LINK_BLOCKED"),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
    }
    Ok(dest)
}
pub fn publish(path: &Path, write: impl FnOnce(&mut File) -> Result<()>) -> Result<()> {
    let parent = path
        .parent()
        .ok_or_else(|| anyhow::anyhow!("INVALID_PATH"))?;
    #[cfg(windows)]
    ensure!(
        platform::private_access(parent, true)?,
        "INSECURE_WINDOWS_ACL"
    );
    let mut tmp = tempfile::NamedTempFile::new_in(parent)?;
    #[cfg(windows)]
    ensure!(
        platform::private_access(tmp.path(), true)?,
        "INSECURE_WINDOWS_ACL"
    );
    write(tmp.as_file_mut())?;
    tmp.flush()?;
    tmp.as_file().sync_all()?;
    persist_new(tmp, path)
}
pub fn persist_new(tmp: tempfile::NamedTempFile, path: &Path) -> Result<()> {
    #[cfg(windows)]
    return platform::persist(tmp, path);
    #[cfg(unix)]
    {
        tmp.persist_noclobber(path).map_err(|e| e.error)?;
        platform::sync_dir(
            path.parent()
                .ok_or_else(|| anyhow::anyhow!("INVALID_PATH"))?,
        )
    }
}
#[cfg(unix)]
pub fn private_dir(p: &Path) -> Result<PathBuf> {
    use std::os::unix::fs::DirBuilderExt;
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(p)?;
    ensure!(fs::symlink_metadata(p)?.is_dir(), "INVALID_ROOT");
    Ok(p.canonicalize()?)
}

#[cfg(windows)]
pub fn private_dir(p: &Path) -> Result<PathBuf> {
    platform::create_private_tree(p)
}

/// Release an acquired flock explicitly after the catalog closes. A child
/// forked by a different thread may briefly inherit the file description
/// before close-on-exec runs, which can otherwise extend the lock's lifetime.
#[cfg(feature = "catalog")]
struct OwnerLock(File);
#[cfg(feature = "catalog")]
impl Drop for OwnerLock {
    fn drop(&mut self) {
        let _ = fs2::FileExt::unlock(&self.0);
    }
}
