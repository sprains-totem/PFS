//! NTFS sharing and hard-link publication are not yet authorized.
use crate::Stamp;
use anyhow::{Result, bail};
use std::{
    ffi::{CStr, CString},
    fs::File,
    path::Path,
};

pub(crate) fn open_dir(_: &Path) -> Result<File> {
    bail!("UNSUPPORTED_ARCHIVE_LINKS")
}
pub(crate) fn boundary_stamp(_: &File) -> Result<String> {
    bail!("UNSUPPORTED_ARCHIVE_LINKS")
}
pub(crate) fn check_roots(_: &Path, _: &str, _: &Path) -> Result<(File, File)> {
    bail!("UNSUPPORTED_ARCHIVE_LINKS")
}
pub(crate) fn check_link(_: &File, _: &Path, _: &Path, _: &Stamp) -> Result<(File, File)> {
    bail!("UNSUPPORTED_ARCHIVE_LINKS")
}
pub(crate) fn component(_: &Path) -> Result<CString> {
    bail!("UNSUPPORTED_ARCHIVE_LINKS")
}
pub(crate) fn create_child(_: &File, _: &Path, _: &CStr) -> Result<()> {
    bail!("UNSUPPORTED_ARCHIVE_LINKS")
}
pub(crate) fn hard_link(_: &File, _: &Path, _: &File, _: &Path) -> Result<()> {
    bail!("UNSUPPORTED_ARCHIVE_LINKS")
}
pub(crate) fn file_identity(_: &File) -> Result<String> {
    bail!("UNSUPPORTED_ARCHIVE_LINKS")
}
