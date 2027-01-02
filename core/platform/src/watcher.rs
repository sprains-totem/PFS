//! Overflow-safe filesystem watcher (TDD v2.5 §11.4).
//!
//! On Linux, uses pure-`libc` `inotify_init1(IN_NONBLOCK | IN_CLOEXEC)` and explicitly maps
//! `IN_Q_OVERFLOW` into `WatchEvent::OverflowRescanRequired` so missed events never silently
//! leave the catalog stale.

use pfs_model::{ErrorCode, PfsError, PfsResult};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum WatchEvent {
    Created(PathBuf),
    Modified(PathBuf),
    Removed(PathBuf),
    Moved(PathBuf),
    /// Queue overflowed or OS cannot guarantee event completeness; caller MUST trigger rescan.
    OverflowRescanRequired,
}

#[cfg(target_os = "linux")]
mod imp {
    use super::*;
    use std::collections::BTreeMap;
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;

    pub struct FsWatcher {
        fd: libc::c_int,
        watches: BTreeMap<libc::c_int, PathBuf>,
    }

    impl FsWatcher {
        pub fn new() -> PfsResult<Self> {
            let fd = unsafe { libc::inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC) };
            if fd < 0 {
                return Err(PfsError::new(
                    ErrorCode::StorageError,
                    format!("inotify_init1 failed: {}", std::io::Error::last_os_error()),
                    "Fall back to periodic directory scan.",
                ));
            }
            Ok(Self {
                fd,
                watches: BTreeMap::new(),
            })
        }

        pub fn watch_dir(&mut self, dir: &Path) -> PfsResult<()> {
            let cpath = CString::new(dir.as_os_str().as_bytes())
                .map_err(|_| PfsError::invalid("watch path contains NUL byte"))?;
            let mask = libc::IN_CREATE
                | libc::IN_MODIFY
                | libc::IN_CLOSE_WRITE
                | libc::IN_DELETE
                | libc::IN_MOVED_FROM
                | libc::IN_MOVED_TO
                | libc::IN_ATTRIB;
            let wd = unsafe { libc::inotify_add_watch(self.fd, cpath.as_ptr(), mask) };
            if wd < 0 {
                return Err(PfsError::new(
                    ErrorCode::StorageError,
                    format!(
                        "inotify_add_watch('{}') failed: {}",
                        dir.display(),
                        std::io::Error::last_os_error()
                    ),
                    "Verify directory exists and inotify watch limits.",
                ));
            }
            self.watches.insert(wd, dir.to_path_buf());
            Ok(())
        }

        pub fn poll_events(&self) -> PfsResult<Vec<WatchEvent>> {
            let mut buf = [0u8; 8192];
            let n = unsafe {
                libc::read(
                    self.fd,
                    buf.as_mut_ptr() as *mut libc::c_void,
                    buf.len(),
                )
            };
            if n < 0 {
                let err = std::io::Error::last_os_error();
                if err.raw_os_error() == Some(libc::EAGAIN)
                    || err.raw_os_error() == Some(libc::EWOULDBLOCK)
                {
                    return Ok(Vec::new());
                }
                return Err(PfsError::new(
                    ErrorCode::StorageError,
                    format!("inotify read failed: {}", err),
                    "Trigger full directory rescan.",
                ));
            }
            let total = n as usize;
            let header_sz = std::mem::size_of::<libc::inotify_event>();
            let mut off = 0usize;
            let mut events = Vec::new();
            while off + header_sz <= total {
                let ev = unsafe {
                    std::ptr::read_unaligned(buf.as_ptr().add(off) as *const libc::inotify_event)
                };
                off += header_sz;
                let name_len = ev.len as usize;
                let name_bytes = if off + name_len <= total {
                    let slice = &buf[off..off + name_len];
                    off += name_len;
                    let nul = slice.iter().position(|&b| b == 0).unwrap_or(slice.len());
                    &slice[..nul]
                } else {
                    events.push(WatchEvent::OverflowRescanRequired);
                    break;
                };

                if ev.mask & libc::IN_Q_OVERFLOW != 0 {
                    events.push(WatchEvent::OverflowRescanRequired);
                    continue;
                }
                let base = self.watches.get(&ev.wd).cloned().unwrap_or_default();
                let path = if name_bytes.is_empty() {
                    base
                } else {
                    base.join(std::ffi::OsStr::from_bytes(name_bytes))
                };
                if ev.mask & libc::IN_CREATE != 0 {
                    events.push(WatchEvent::Created(path));
                } else if ev.mask & (libc::IN_DELETE | libc::IN_MOVED_FROM) != 0 {
                    events.push(WatchEvent::Removed(path));
                } else if ev.mask & libc::IN_MOVED_TO != 0 {
                    events.push(WatchEvent::Moved(path));
                } else {
                    events.push(WatchEvent::Modified(path));
                }
            }
            Ok(events)
        }
    }

    impl Drop for FsWatcher {
        fn drop(&mut self) {
            unsafe {
                libc::close(self.fd);
            }
        }
    }
}

#[cfg(not(target_os = "linux"))]
mod imp {
    use super::*;

    pub struct FsWatcher;

    impl FsWatcher {
        pub fn new() -> PfsResult<Self> {
            Err(PfsError::new(
                ErrorCode::FeatureDisabled,
                "OS-native inotify watcher is only available on Linux",
                "Use periodic directory rescan on this platform.",
            ))
        }

        pub fn watch_dir(&mut self, _dir: &Path) -> PfsResult<()> {
            Err(PfsError::new(
                ErrorCode::FeatureDisabled,
                "OS-native watcher unavailable",
                "Use periodic directory rescan.",
            ))
        }

        pub fn poll_events(&self) -> PfsResult<Vec<WatchEvent>> {
            Ok(vec![WatchEvent::OverflowRescanRequired])
        }
    }
}

pub use imp::FsWatcher;
