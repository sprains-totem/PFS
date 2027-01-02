//! Encrypted local staging and opaque object locator helpers (TDD v2.5 §7.2–§7.4.4).

use pfs_model::{sha256_hex, ErrorCode, PfsError, PfsResult};
use pfs_vault::{cipher_size_for_plain, ResumeStep, VaultKeys};
use rand::RngCore;
use serde::{Deserialize, Serialize};
use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};

/// Compute an opaque, content-de-semanticized object locator unique per `(blob_id, generation_id)`.
/// Ensures new generations never reuse an old fenced/quarantined locator (§7.2, R01c).
pub fn object_locator(scope: &str, blob_id: &str, generation_id: &str) -> String {
    let bucket: String = blob_id.chars().take(2).collect();
    let prefix = scope.trim_end_matches('/');
    if prefix.is_empty() {
        format!("vault/objects/{}/{}-{}.bin", bucket, blob_id, generation_id)
    } else {
        format!(
            "{}/vault/objects/{}/{}-{}.bin",
            prefix, bucket, blob_id, generation_id
        )
    }
}

/// Encrypted object frozen in local staging awaiting upload and verification.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StagedObject {
    pub blob_id: String,
    pub generation_id: String,
    pub nonce0_hex: String,
    pub plain_size: u64,
    pub plain_sha256: String,
    pub cipher_size: u64,
    pub cipher_sha256: String,
    pub staging_path: PathBuf,
}

/// Manages crash-safe local staging files (written via tmp + `sync_all` + atomic rename).
pub struct StagingArea {
    root: PathBuf,
}

impl StagingArea {
    pub fn new(root: impl Into<PathBuf>) -> PfsResult<Self> {
        let root = root.into();
        fs::create_dir_all(&root).map_err(|e| {
            PfsError::new(
                ErrorCode::StorageError,
                format!("failed to create staging directory: {}", e),
                "Check directory permissions and free disk space.",
            )
        })?;
        Ok(Self { root })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Validate `generation_id` against path traversal before constructing staging paths.
    pub fn try_path_for(&self, generation_id: &str) -> PfsResult<PathBuf> {
        if generation_id.trim().is_empty()
            || generation_id == "."
            || generation_id == ".."
            || generation_id.contains("..")
            || generation_id.contains('/')
            || generation_id.contains('\\')
            || generation_id.contains('\0')
        {
            return Err(PfsError::invalid(
                "generation_id contains invalid path characters",
            ));
        }
        Ok(self.root.join(format!("{}.staging", generation_id)))
    }

    pub fn path_for(&self, generation_id: &str) -> PathBuf {
        self.root.join(format!("{}.staging", generation_id))
    }

    /// Encrypt `plaintext` using `keys` and persist the frozen ciphertext atomically in staging.
    /// If `nonce0` is `None`, generates a fresh cryptographic random 24-byte nonce0.
    pub fn stage_encrypted(
        &self,
        keys: &VaultKeys,
        generation_id: &str,
        plaintext: &[u8],
        nonce0: Option<[u8; 24]>,
    ) -> PfsResult<(StagedObject, Vec<u8>)> {
        let staging_path = self.try_path_for(generation_id)?;
        let blob_id = keys.compute_blob_id(plaintext);
        let plain_sha256 = sha256_hex(plaintext);
        let n0 = match nonce0 {
            Some(n) => n,
            None => {
                let mut n = [0u8; 24];
                rand::thread_rng().fill_bytes(&mut n);
                n
            }
        };
        let ciphertext = keys.encrypt_object_with_nonce(plaintext, n0);
        debug_assert_eq!(
            ciphertext.len() as u64,
            cipher_size_for_plain(plaintext.len() as u64)
        );
        let cipher_sha256 = sha256_hex(&ciphertext);
        let tmp_path = self.root.join(format!("{}.staging.tmp", generation_id));
        {
            let mut file = File::create(&tmp_path).map_err(|e| {
                PfsError::new(
                    ErrorCode::StorageError,
                    format!("failed to create staging temp file: {}", e),
                    "Check free disk space and permissions.",
                )
            })?;
            file.write_all(&ciphertext).map_err(|e| {
                PfsError::new(
                    ErrorCode::StorageError,
                    format!("failed to write staged ciphertext: {}", e),
                    "Check free disk space.",
                )
            })?;
            file.sync_all().map_err(|e| {
                PfsError::new(
                    ErrorCode::StorageError,
                    format!("failed to fsync staged ciphertext: {}", e),
                    "Check storage device health.",
                )
            })?;
        }
        fs::rename(&tmp_path, &staging_path).map_err(|e| {
            PfsError::new(
                ErrorCode::StorageError,
                format!("failed to finalize staging file: {}", e),
                "Check directory permissions.",
            )
        })?;
        Ok((
            StagedObject {
                blob_id,
                generation_id: generation_id.to_string(),
                nonce0_hex: hex::encode(n0),
                plain_size: plaintext.len() as u64,
                plain_sha256,
                cipher_size: ciphertext.len() as u64,
                cipher_sha256,
                staging_path,
            },
            ciphertext,
        ))
    }

    /// Load and integrity-check a previously staged ciphertext against `expected_cipher_sha256`.
    pub fn load_verified(&self, generation_id: &str, expected_cipher_sha256: &str) -> PfsResult<Vec<u8>> {
        let path = self.try_path_for(generation_id)?;
        let bytes = fs::read(&path).map_err(|e| {
            PfsError::new(
                ErrorCode::NotFound,
                format!("staged object missing: {}", e),
                "Re-stage from frozen source input with a new generation if source changed.",
            )
        })?;
        let actual = sha256_hex(&bytes);
        if actual != expected_cipher_sha256 {
            return Err(PfsError::integrity(format!(
                "staged ciphertext digest mismatch for generation '{}'",
                generation_id
            )));
        }
        Ok(bytes)
    }

    /// Remove staging file only after remote verification has succeeded.
    pub fn remove(&self, generation_id: &str) -> PfsResult<()> {
        let path = self.try_path_for(generation_id)?;
        if path.exists() {
            fs::remove_file(&path).map_err(|e| {
                PfsError::new(
                    ErrorCode::StorageError,
                    format!("failed to remove staging file: {}", e),
                    "Retry cleanup later.",
                )
            })?;
        }
        Ok(())
    }
}

/// Parse a 24-byte `nonce0` from a 48-character hex string.
pub fn parse_nonce0_hex(hex_str: &str) -> PfsResult<[u8; 24]> {
    let raw = hex::decode(hex_str).map_err(|e| {
        PfsError::integrity(format!("invalid nonce0 hex encoding: {}", e))
    })?;
    if raw.len() != 24 {
        return Err(PfsError::integrity(format!(
            "invalid nonce0 byte length {} (expected 24)",
            raw.len()
        )));
    }
    let mut out = [0u8; 24];
    out.copy_from_slice(&raw);
    Ok(out)
}

/// Delegate resume-tail ciphertext computation to `pfs-vault` (§7.4.4).
pub fn resume_upload_from_offset(
    keys: &VaultKeys,
    plaintext: &[u8],
    nonce0: [u8; 24],
    confirmed_offset: u64,
) -> PfsResult<ResumeStep> {
    keys.encrypt_resume_tail(plaintext, nonce0, confirmed_offset)
}
