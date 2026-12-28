//! PFS Core. One SQLite writer per local space, no background service required.
use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File, Metadata, OpenOptions},
    io::{Read, Write},
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
    time::UNIX_EPOCH,
};

#[cfg(feature = "catalog")]
mod archive;
#[cfg(feature = "catalog")]
mod archive_queue;
#[cfg(feature = "catalog")]
mod catalog;
#[cfg(feature = "catalog")]
mod link_scope;
#[cfg(feature = "catalog")]
mod query;
#[cfg(feature = "catalog")]
pub use catalog::*;
#[cfg(feature = "catalog")]
pub use query::*;
pub mod grants;
pub use grants::kind;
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
pub fn identity(m: &Metadata) -> String {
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
    pub fn from(m: &Metadata) -> Result<Self> {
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
        Self::from(&fs::symlink_metadata(p)?)
    }
    pub fn check(&self, p: &Path, f: &File) -> Result<()> {
        ensure!(
            Self::from(&f.metadata()?)? == *self
                && Self::at(p)? == *self
                && fs::canonicalize(p)? == p,
            "STALE_PLAN"
        );
        Ok(())
    }
    pub fn open(&self, p: &Path) -> Result<File> {
        let f = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(p)?;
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
    let mut dest = root.to_owned();
    for component in relative.components() {
        dest.push(component);
        match fs::symlink_metadata(&dest) {
            Ok(m) => ensure!(!m.file_type().is_symlink(), "LINK_BLOCKED"),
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
    let mut tmp = tempfile::NamedTempFile::new_in(parent)?;
    write(tmp.as_file_mut())?;
    tmp.flush()?;
    tmp.as_file().sync_all()?;
    tmp.persist_noclobber(path).map_err(|e| e.error)?;
    File::open(parent)?.sync_all()?;
    Ok(())
}
pub fn private_dir(p: &Path) -> Result<PathBuf> {
    use std::os::unix::fs::DirBuilderExt;
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(p)?;
    ensure!(fs::symlink_metadata(p)?.is_dir(), "INVALID_ROOT");
    Ok(p.canonicalize()?)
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
