//! Bounded v1 encrypted bundles for manual exchange. Possession of the shared
//! encryption key does not grant publishing authority or attest freshness.
use super::{Commit, Genesis, Position, Request};
use crate::{Stamp, digest, publish, sync_format};
use anyhow::{Result, ensure};
use chacha20poly1305::{
    XChaCha20Poly1305, XNonce,
    aead::{Aead, KeyInit, OsRng, Payload, rand_core::RngCore},
};
use serde::{Deserialize, Serialize};
use std::{
    io::{Read, Write},
    path::Path,
};
use zeroize::Zeroizing;

const KEY_PREFIX: &[u8] = b"pfs-sync-key-v1:";
const NONCE_SIZE: usize = sync_format::HEADER_SIZE - sync_format::MAGIC.len();

pub struct Key(Zeroizing<[u8; 32]>);
impl Key {
    pub fn generate(path: &Path) -> Result<()> {
        let mut raw = Zeroizing::new([0u8; 32]);
        OsRng
            .try_fill_bytes(&mut raw[..])
            .map_err(|_| anyhow::anyhow!("RANDOM_UNAVAILABLE"))?;
        publish(path, |file| {
            file.write_all(KEY_PREFIX)?;
            file.write_all(&raw[..])?;
            Ok(())
        })
    }

    pub fn load(path: &Path) -> Result<Self> {
        let path = input_path(path)?;
        let stamp = Stamp::at(&path)?;
        ensure!(
            stamp.links == 1
                && stamp.size == (KEY_PREFIX.len() + 32) as u64
                && crate::platform::private_access(&path, true)?,
            "INVALID_SYNC_KEY"
        );
        let mut file = stamp.open(&path)?;
        #[cfg(windows)]
        ensure!(
            crate::platform::private_access_handle(&file)?,
            "INVALID_SYNC_KEY"
        );
        stamp.check(&path, &file)?;
        let mut bytes = Zeroizing::new(vec![0; KEY_PREFIX.len() + 32]);
        file.read_exact(&mut bytes)?;
        stamp.check(&path, &file)?;
        ensure!(bytes.starts_with(KEY_PREFIX), "INVALID_SYNC_KEY");
        let mut raw = Zeroizing::new([0u8; 32]);
        raw.copy_from_slice(&bytes[KEY_PREFIX.len()..]);
        Ok(Self(raw))
    }

    pub(super) fn worker_local_binding(&self) -> String {
        let mut input = Zeroizing::new(b"pfs-worker-local-key-v1:".to_vec());
        input.extend_from_slice(&self.0[..]);
        digest(&*input)
    }

    fn cipher(&self) -> XChaCha20Poly1305 {
        XChaCha20Poly1305::new((&*self.0).into())
    }
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
#[allow(clippy::large_enum_variant)]
pub enum Bundle {
    Genesis {
        genesis: Genesis,
    },
    Request {
        request: Request,
    },
    Commits {
        after: Position,
        commits: Vec<Commit>,
    },
}

impl Bundle {
    fn validate(&self) -> Result<()> {
        match self {
            Self::Genesis { genesis } => genesis.validate(),
            Self::Request { request } => request.validate_envelope(request.space_id),
            Self::Commits { after, commits } => {
                let first = commits
                    .first()
                    .ok_or_else(|| anyhow::anyhow!("INVALID_SYNC_BATCH"))?;
                super::batch_positions(after, commits, first.space_id)?;
                Ok(())
            }
        }
    }

    pub fn seal(&self, key: &Key, path: &Path) -> Result<String> {
        self.validate()?;
        let plain = Zeroizing::new(serde_json::to_vec(self)?);
        ensure!(
            (plain.len() + sync_format::HEADER_SIZE + 16) as u64 <= sync_format::MAX_PACKAGE,
            "INVALID_SYNC_PACKAGE_SIZE"
        );
        let mut bytes = Vec::with_capacity(sync_format::HEADER_SIZE + plain.len() + 16);
        bytes.extend_from_slice(sync_format::MAGIC);
        let mut nonce = [0u8; NONCE_SIZE];
        OsRng
            .try_fill_bytes(&mut nonce)
            .map_err(|_| anyhow::anyhow!("RANDOM_UNAVAILABLE"))?;
        bytes.extend_from_slice(&nonce);
        let sealed = key
            .cipher()
            .encrypt(
                &XNonce::from(nonce),
                Payload {
                    msg: &plain,
                    aad: &bytes,
                },
            )
            .map_err(|_| anyhow::anyhow!("SYNC_ENCRYPT_FAILED"))?;
        bytes.extend_from_slice(&sealed);
        publish(path, |f| Ok(f.write_all(&bytes)?))?;
        Ok(digest(bytes))
    }

    pub fn open(key: &Key, path: &Path) -> Result<Self> {
        Ok(Self::read(key, path, None, sync_format::MAX_PACKAGE)?.0)
    }

    /// Require the ciphertext identity received from the intended sender,
    /// independently of any untrusted package listing.
    pub fn open_pinned(key: &Key, path: &Path, package: &str) -> Result<Self> {
        sync_format::object_key(package)?;
        Ok(Self::read(key, path, Some(package), sync_format::MAX_PACKAGE)?.0)
    }

    pub(super) fn read(
        key: &Key,
        path: &Path,
        package: Option<&str>,
        budget: u64,
    ) -> Result<(Self, String, u64)> {
        let path = input_path(path)?;
        let stamp = Stamp::at(&path)?;
        ensure!(stamp.size <= budget, "INVALID_SYNC_PACKAGE_SIZE");
        let mut file = stamp.open(&path)?;
        sync_format::check_envelope(&mut file, stamp.size)?;
        let mut bytes = Vec::with_capacity(stamp.size as usize);
        bytes.extend_from_slice(sync_format::MAGIC);
        (&mut file)
            .take(stamp.size - sync_format::MAGIC.len() as u64 + 1)
            .read_to_end(&mut bytes)?;
        stamp.check(&path, &file)?;
        ensure!(
            bytes.len() as u64 == stamp.size,
            "INVALID_SYNC_PACKAGE_SIZE"
        );
        let fingerprint = digest(&bytes);
        ensure!(
            package.is_none_or(|expected| fingerprint == expected),
            "SYNC_PACKAGE_DIGEST_MISMATCH"
        );
        let (aad, sealed) = bytes.split_at(sync_format::HEADER_SIZE);
        let plain = Zeroizing::new(
            key.cipher()
                .decrypt(
                    XNonce::from_slice(&aad[sync_format::MAGIC.len()..]),
                    Payload { msg: sealed, aad },
                )
                .map_err(|_| anyhow::anyhow!("SYNC_PACKAGE_AUTH_FAILED"))?,
        );
        let bundle: Self = serde_json::from_slice(&plain)?;
        bundle.validate()?;
        Ok((bundle, fingerprint, stamp.size))
    }
}

pub(super) fn input_path(path: &Path) -> Result<std::path::PathBuf> {
    Ok(path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
        .canonicalize()?
        .join(
            path.file_name()
                .ok_or_else(|| anyhow::anyhow!("INVALID_SYNC_FILE"))?,
        ))
}
