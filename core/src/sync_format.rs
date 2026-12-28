//! Opaque envelope metadata shared with transports that hold no journal keys.
use anyhow::{Result, ensure};
use std::io::Read;

pub const MAGIC: &[u8; 8] = b"PFSSY\0\0\x01";
pub const HEADER_SIZE: usize = MAGIC.len() + 24;
pub const MAX_PACKAGE: u64 = 64 * 1024 * 1024;
pub const MIN_PACKAGE: u64 = HEADER_SIZE as u64 + 16 + 2;

pub fn check_envelope(mut stream: impl Read, len: u64) -> Result<()> {
    ensure!(
        (MIN_PACKAGE..=MAX_PACKAGE).contains(&len),
        "INVALID_SYNC_PACKAGE_SIZE"
    );
    let mut actual = [0; MAGIC.len()];
    stream.read_exact(&mut actual)?;
    ensure!(&actual == MAGIC, "UNSUPPORTED_SYNC_PACKAGE");
    Ok(())
}

pub fn object_key(fingerprint: &str) -> Result<String> {
    ensure!(
        fingerprint.len() == 64
            && fingerprint
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)),
        "INVALID_SYNC_PACKAGE_ID"
    );
    Ok(format!("sync-v1/{fingerprint}.bin"))
}
