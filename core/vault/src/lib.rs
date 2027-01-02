//! Vault cryptography and format layer (TDD v2.5 §7.1–§7.2, §7.4.4).
//!
//! - Exact `rclone crypt` compatible chunked XSalsa20-Poly1305 object bodies
//!   (`RCLONE\0\0` + 24-byte nonce0 + 65536-byte blocks with 16-byte tags).
//! - `scrypt(N=16384, r=8, p=1, dkLen=80)` fixed key derivation.
//! - HKDF-SHA256 domain-separated `K_id`, `K_meta`, `K_local` bound to `vault_id`.
//! - `blob_id = hex(HMAC-SHA256(K_id, SHA256(plaintext)))`.
//! - Metadata/event/manifest envelopes using `XChaCha20-Poly1305` with length-prefixed AAD.

use chacha20poly1305::aead::{Aead as XChaChaAead, AeadInPlace, Payload};
use chacha20poly1305::{KeyInit as XChaChaKeyInit, XChaCha20Poly1305, XNonce};
use crypto_secretbox::{Key as SBoxKey, Nonce as SBoxNonce, XSalsa20Poly1305};
use hkdf::Hkdf;
use hmac::{Hmac, Mac};
use pfs_model::canonical::{encode_length_prefixed, sha256_bytes};
use pfs_model::{sha256_hex, ErrorCode, PfsError, PfsResult, VAULT_FORMAT_VERSION};
use rand::RngCore;
use serde::{Deserialize, Serialize};
use sha2::Sha256;
use std::io::{Read, Seek, SeekFrom};

pub const RCLONE_MAGIC: &[u8; 8] = b"RCLONE\x00\x00";
pub const HEADER_SIZE: usize = 32; // 8 magic + 24 nonce0
pub const BLOCK_DATA_SIZE: usize = 65_536;
pub const BLOCK_TAG_SIZE: usize = 16;
pub const BLOCK_CIPHER_SIZE: usize = BLOCK_DATA_SIZE + BLOCK_TAG_SIZE; // 65552
pub const META_MAGIC: &[u8; 8] = b"PFSMETA1";

/// rclone crypt default salt when salt2 (password2) is empty.
pub const RCLONE_DEFAULT_SALT: [u8; 16] = [
    0xa8, 0x0d, 0xf4, 0x3a, 0x8f, 0xbd, 0x03, 0x08,
    0xa7, 0xca, 0xb8, 0x3e, 0x58, 0x1f, 0x86, 0xb1,
];

/// Fixed scrypt parameters per TDD v2.5 §7.2 (never taken from untrusted cloud metadata).
pub const SCRYPT_LOG_N: u8 = 14; // N = 16384
pub const SCRYPT_R: u32 = 8;
pub const SCRYPT_P: u32 = 1;
pub const SCRYPT_DK_LEN: usize = 80;

type HmacSha256 = Hmac<Sha256>;

/// Minimal launcher metadata (`vault.meta.json`): contains NO secrets, names, or plaintext digests.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VaultMeta {
    pub format_version: u32,
    pub vault_id: String,
    pub cipher_profile: String,
    pub metadata_cipher: String,
    pub key_epoch: String,
    pub created_at_ms: i64,
}

impl VaultMeta {
    pub fn new(vault_id: impl Into<String>, key_epoch: impl Into<String>, created_at_ms: i64) -> Self {
        Self {
            format_version: VAULT_FORMAT_VERSION,
            vault_id: vault_id.into(),
            cipher_profile: "rclone-crypt-xsalsa20poly1305-v1".into(),
            metadata_cipher: "xchacha20poly1305-v1".into(),
            key_epoch: key_epoch.into(),
            created_at_ms,
        }
    }
}

/// Derived key material for a single vault instance. Zeroed on drop and redacted in Debug output.
#[derive(Clone)]
pub struct VaultKeys {
    pub vault_id: String,
    pub key_epoch: String,
    data_key: [u8; 32],
    name_key: [u8; 32],
    name_tweak: [u8; 16],
    blob_id_key: [u8; 32],
    meta_key: [u8; 32],
    local_key: [u8; 32],
}

fn zeroize_bytes(buf: &mut [u8]) {
    for b in buf.iter_mut() {
        unsafe {
            std::ptr::write_volatile(b, 0);
        }
    }
    std::sync::atomic::compiler_fence(std::sync::atomic::Ordering::SeqCst);
}

impl Drop for VaultKeys {
    fn drop(&mut self) {
        zeroize_bytes(&mut self.data_key);
        zeroize_bytes(&mut self.name_key);
        zeroize_bytes(&mut self.name_tweak);
        zeroize_bytes(&mut self.blob_id_key);
        zeroize_bytes(&mut self.meta_key);
        zeroize_bytes(&mut self.local_key);
    }
}

impl std::fmt::Debug for VaultKeys {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("VaultKeys")
            .field("vault_id", &self.vault_id)
            .field("key_epoch", &self.key_epoch)
            .finish_non_exhaustive()
    }
}

impl VaultKeys {
    /// Derive all vault keys from UTF-8 passphrases and vault_id per TDD v2.5 §7.2.
    pub fn derive(
        vault_id: impl Into<String>,
        key_epoch: impl Into<String>,
        passphrase: &str,
        salt2: Option<&str>,
    ) -> PfsResult<Self> {
        let vault_id = vault_id.into();
        let key_epoch = key_epoch.into();
        let salt: &[u8] = match salt2 {
            Some(s) if !s.is_empty() => s.as_bytes(),
            _ => &RCLONE_DEFAULT_SALT,
        };
        // scrypt v0.11 enforces (10..=64) on Params::len (used only by PasswordHasher),
        // while scrypt::scrypt() derives exactly dk.len() = 80 bytes per RFC 7914 / rclone crypt.
        let params = scrypt::Params::new(SCRYPT_LOG_N, SCRYPT_R, SCRYPT_P, scrypt::Params::RECOMMENDED_LEN)
            .map_err(|e| PfsError::new(ErrorCode::InternalError, e.to_string(), "Check scrypt parameters."))?;
        let mut dk = [0u8; SCRYPT_DK_LEN];
        let res = scrypt::scrypt(passphrase.as_bytes(), salt, &params, &mut dk);
        if let Err(e) = res {
            zeroize_bytes(&mut dk);
            return Err(PfsError::new(ErrorCode::InternalError, e.to_string(), "Key derivation failed."));
        }
        let keys = Self::from_scrypt_output(vault_id, key_epoch, &dk);
        zeroize_bytes(&mut dk);
        Ok(keys)
    }

    pub fn from_scrypt_output(vault_id: String, key_epoch: String, dk: &[u8; 80]) -> Self {
        let mut data_key = [0u8; 32];
        let mut name_key = [0u8; 32];
        let mut name_tweak = [0u8; 16];
        data_key.copy_from_slice(&dk[0..32]);
        name_key.copy_from_slice(&dk[32..64]);
        name_tweak.copy_from_slice(&dk[64..80]);

        let hk = Hkdf::<Sha256>::new(Some(vault_id.as_bytes()), dk);
        let mut blob_id_key = [0u8; 32];
        let mut meta_key = [0u8; 32];
        let mut local_key = [0u8; 32];
        hk.expand(b"pfs/v1/blob-id-key", &mut blob_id_key).expect("32B ok");
        hk.expand(b"pfs/v1/metadata-key", &mut meta_key).expect("32B ok");
        hk.expand(b"pfs/v1/local-catalog-key", &mut local_key).expect("32B ok");

        Self {
            vault_id,
            key_epoch,
            data_key,
            name_key,
            name_tweak,
            blob_id_key,
            meta_key,
            local_key,
        }
    }

    /// Compute the sole managed content identifier:
    /// `blob_id = hex(HMAC-SHA256(K_id, SHA256(plaintext)))`.
    pub fn compute_blob_id(&self, plaintext: &[u8]) -> String {
        let inner = sha256_bytes(plaintext);
        self.compute_blob_id_from_plain_sha256(&inner)
    }

    pub fn compute_blob_id_from_plain_sha256(&self, plain_sha256: &[u8; 32]) -> String {
        let mut mac = <HmacSha256 as Mac>::new_from_slice(&self.blob_id_key).expect("hmac key");
        mac.update(plain_sha256);
        hex::encode(mac.finalize().into_bytes())
    }

    pub fn name_key(&self) -> &[u8; 32] {
        &self.name_key
    }

    pub fn name_tweak(&self) -> &[u8; 16] {
        &self.name_tweak
    }

    pub fn local_key(&self) -> &[u8; 32] {
        &self.local_key
    }

    /// Encrypt plaintext into an exact `rclone crypt` compatible ciphertext buffer.
    pub fn encrypt_object(&self, plaintext: &[u8]) -> (Vec<u8>, [u8; 24], String) {
        let mut nonce0 = [0u8; 24];
        rand::thread_rng().fill_bytes(&mut nonce0);
        let cipher = self.encrypt_object_with_nonce(plaintext, nonce0);
        let digest = sha256_hex(&cipher);
        (cipher, nonce0, digest)
    }

    /// Deterministic encryption for golden vectors and resumable replay from a frozen input.
    pub fn encrypt_object_with_nonce(&self, plaintext: &[u8], nonce0: [u8; 24]) -> Vec<u8> {
        let total = cipher_size_for_plain(plaintext.len() as u64) as usize;
        let mut out = Vec::with_capacity(total);
        out.extend_from_slice(RCLONE_MAGIC);
        out.extend_from_slice(&nonce0);

        let key = SBoxKey::from_slice(&self.data_key);
        let box_cipher = XSalsa20Poly1305::new(key);

        for (idx, chunk) in plaintext.chunks(BLOCK_DATA_SIZE).enumerate() {
            let block_nonce = add_nonce_le(&nonce0, idx as u64);
            let nonce = SBoxNonce::from_slice(&block_nonce);
            let encrypted = box_cipher
                .encrypt(nonce, chunk)
                .expect("XSalsa20-Poly1305 encryption cannot fail");
            out.extend_from_slice(&encrypted);
        }
        debug_assert_eq!(out.len(), total);
        out
    }

    /// Decrypt and verify an entire object body, enforcing magic, exact size, and optional expected nonce0.
    pub fn decrypt_object(
        &self,
        ciphertext: &[u8],
        expected_nonce0: Option<&[u8; 24]>,
    ) -> PfsResult<Vec<u8>> {
        let (nonce0, plain_len) = parse_and_validate_header(ciphertext, expected_nonce0)?;
        let key = SBoxKey::from_slice(&self.data_key);
        let box_cipher = XSalsa20Poly1305::new(key);

        let mut out = Vec::with_capacity(plain_len as usize);
        let payload = &ciphertext[HEADER_SIZE..];
        for (idx, block) in payload.chunks(BLOCK_CIPHER_SIZE).enumerate() {
            let block_nonce = add_nonce_le(&nonce0, idx as u64);
            let plain = box_cipher
                .decrypt(SBoxNonce::from_slice(&block_nonce), block)
                .map_err(|_| {
                    PfsError::integrity(format!("object block {} authentication failed", idx))
                })?;
            out.extend_from_slice(&plain);
        }
        Ok(out)
    }

    /// Decrypt a validated range `[offset, offset + length)` using only covering authenticated blocks (§7.2).
    pub fn decrypt_range<R: Read + Seek>(
        &self,
        reader: &mut R,
        total_cipher_len: u64,
        expected_nonce0: Option<&[u8; 24]>,
        offset: u64,
        length: u64,
    ) -> PfsResult<Vec<u8>> {
        let plain_len = plain_size_from_cipher(total_cipher_len)?;
        let mut header = [0u8; HEADER_SIZE];
        reader.seek(SeekFrom::Start(0)).map_err(io_integrity)?;
        reader.read_exact(&mut header).map_err(io_integrity)?;
        if &header[0..8] != RCLONE_MAGIC {
            return Err(PfsError::integrity("invalid rclone crypt magic header"));
        }
        let mut nonce0 = [0u8; 24];
        nonce0.copy_from_slice(&header[8..32]);
        if let Some(exp) = expected_nonce0 {
            if &nonce0 != exp {
                return Err(PfsError::integrity("object nonce0 mismatch (possible generation mix)"));
            }
        }
        if length == 0 || offset >= plain_len {
            return Ok(Vec::new());
        }
        let take = length.min(plain_len - offset);
        let end = offset.checked_add(take).ok_or_else(|| PfsError::invalid("range overflow"))?;
        let first_block = offset / (BLOCK_DATA_SIZE as u64);
        let last_block = (end - 1) / (BLOCK_DATA_SIZE as u64);

        let key = SBoxKey::from_slice(&self.data_key);
        let box_cipher = XSalsa20Poly1305::new(key);

        let mut out = Vec::with_capacity(take as usize);
        let mut buf = vec![0u8; BLOCK_CIPHER_SIZE];
        for blk_idx in first_block..=last_block {
            let cipher_off = (HEADER_SIZE as u64) + blk_idx * (BLOCK_CIPHER_SIZE as u64);
            let remaining_cipher = total_cipher_len - cipher_off;
            let read_len = remaining_cipher.min(BLOCK_CIPHER_SIZE as u64) as usize;
            if read_len <= BLOCK_TAG_SIZE {
                return Err(PfsError::integrity("truncated ciphertext block"));
            }
            reader.seek(SeekFrom::Start(cipher_off)).map_err(io_integrity)?;
            reader.read_exact(&mut buf[..read_len]).map_err(io_integrity)?;

            let block_nonce = add_nonce_le(&nonce0, blk_idx);
            let plain_block = box_cipher
                .decrypt(SBoxNonce::from_slice(&block_nonce), &buf[..read_len])
                .map_err(|_| {
                    PfsError::integrity(format!("block {} authentication failed during range read", blk_idx))
                })?;

            let block_start = blk_idx * (BLOCK_DATA_SIZE as u64);
            let slice_start = offset.saturating_sub(block_start) as usize;
            let slice_end = (end - block_start).min(plain_block.len() as u64) as usize;
            out.extend_from_slice(&plain_block[slice_start..slice_end]);
        }
        Ok(out)
    }

    /// Recompute ciphertext slice starting from arbitrary confirmed offset `O` (§7.4.4).
    pub fn encrypt_resume_tail(
        &self,
        plaintext: &[u8],
        nonce0: [u8; 24],
        confirmed_offset: u64,
    ) -> PfsResult<ResumeStep> {
        let total = cipher_size_for_plain(plaintext.len() as u64);
        if confirmed_offset > total {
            return Err(PfsError::integrity(format!(
                "resume offset {} exceeds expected ciphertext size {}",
                confirmed_offset, total
            )));
        }
        if confirmed_offset == total {
            return Ok(ResumeStep::VerifyReadback);
        }
        let mut tail = Vec::new();
        let start_block = if confirmed_offset < HEADER_SIZE as u64 {
            let mut header = [0u8; HEADER_SIZE];
            header[0..8].copy_from_slice(RCLONE_MAGIC);
            header[8..32].copy_from_slice(&nonce0);
            tail.extend_from_slice(&header[confirmed_offset as usize..]);
            0usize
        } else {
            ((confirmed_offset - HEADER_SIZE as u64) / (BLOCK_CIPHER_SIZE as u64)) as usize
        };
        let skip_in_first_block = if confirmed_offset < HEADER_SIZE as u64 {
            0usize
        } else {
            ((confirmed_offset - HEADER_SIZE as u64) % (BLOCK_CIPHER_SIZE as u64)) as usize
        };

        let key = SBoxKey::from_slice(&self.data_key);
        let box_cipher = XSalsa20Poly1305::new(key);
        for (i, chunk) in plaintext.chunks(BLOCK_DATA_SIZE).enumerate().skip(start_block) {
            let block_nonce = add_nonce_le(&nonce0, i as u64);
            let ct = box_cipher
                .encrypt(SBoxNonce::from_slice(&block_nonce), chunk)
                .expect("encrypt block");
            if i == start_block && skip_in_first_block > 0 {
                tail.extend_from_slice(&ct[skip_in_first_block..]);
            } else {
                tail.extend_from_slice(&ct);
            }
        }
        Ok(ResumeStep::UploadTail {
            start_offset: confirmed_offset,
            bytes: tail,
        })
    }

    /// Streaming encryption into exact `rclone crypt` format without per-block allocations.
    /// Returns `(cipher_size, plain_sha256_hex, cipher_sha256_hex)`.
    pub fn encrypt_object_stream<R: Read, W: std::io::Write>(
        &self,
        reader: &mut R,
        writer: &mut W,
        nonce0: [u8; 24],
    ) -> PfsResult<(u64, String, String)> {
        use sha2::Digest;
        let mut plain_hasher = Sha256::new();
        let mut cipher_hasher = Sha256::new();

        let mut header = [0u8; HEADER_SIZE];
        header[0..8].copy_from_slice(RCLONE_MAGIC);
        header[8..32].copy_from_slice(&nonce0);
        writer.write_all(&header).map_err(io_integrity)?;
        cipher_hasher.update(&header);

        let key = SBoxKey::from_slice(&self.data_key);
        let box_cipher = XSalsa20Poly1305::new(key);
        // Single reusable 65552-byte buffer: [0..16] tag, [16..16+filled] plaintext->ciphertext.
        let mut buf = vec![0u8; BLOCK_CIPHER_SIZE];
        let mut idx = 0u64;
        let mut cipher_len = HEADER_SIZE as u64;

        loop {
            let mut filled = 0usize;
            while filled < BLOCK_DATA_SIZE {
                let n = reader
                    .read(&mut buf[BLOCK_TAG_SIZE + filled..BLOCK_TAG_SIZE + BLOCK_DATA_SIZE])
                    .map_err(io_integrity)?;
                if n == 0 {
                    break;
                }
                filled += n;
            }
            if filled == 0 {
                break;
            }
            let data_end = BLOCK_TAG_SIZE + filled;
            plain_hasher.update(&buf[BLOCK_TAG_SIZE..data_end]);
            let block_nonce = add_nonce_le(&nonce0, idx);
            let tag = box_cipher
                .encrypt_in_place_detached(
                    SBoxNonce::from_slice(&block_nonce),
                    b"",
                    &mut buf[BLOCK_TAG_SIZE..data_end],
                )
                .expect("XSalsa20-Poly1305 encryption cannot fail");
            buf[..BLOCK_TAG_SIZE].copy_from_slice(tag.as_slice());
            writer.write_all(&buf[..data_end]).map_err(io_integrity)?;
            cipher_hasher.update(&buf[..data_end]);
            cipher_len = cipher_len
                .checked_add(data_end as u64)
                .ok_or_else(|| PfsError::invalid("ciphertext length overflow"))?;
            idx += 1;
            if filled < BLOCK_DATA_SIZE {
                break;
            }
        }
        zeroize_bytes(&mut buf);
        Ok((
            cipher_len,
            hex::encode(plain_hasher.finalize()),
            hex::encode(cipher_hasher.finalize()),
        ))
    }

    /// Streaming decryption & full-object verification without per-block allocations.
    /// Returns `(plain_size, plain_sha256_hex)`.
    pub fn decrypt_object_stream<R: Read, W: std::io::Write>(
        &self,
        reader: &mut R,
        writer: &mut W,
        expected_nonce0: Option<&[u8; 24]>,
    ) -> PfsResult<(u64, String)> {
        use sha2::Digest;
        let mut header = [0u8; HEADER_SIZE];
        reader.read_exact(&mut header).map_err(io_integrity)?;
        if &header[0..8] != RCLONE_MAGIC {
            return Err(PfsError::integrity("invalid rclone crypt magic header"));
        }
        let mut nonce0 = [0u8; 24];
        nonce0.copy_from_slice(&header[8..32]);
        if let Some(exp) = expected_nonce0 {
            if &nonce0 != exp {
                return Err(PfsError::integrity("nonce0 does not match expected generation"));
            }
        }
        let key = SBoxKey::from_slice(&self.data_key);
        let box_cipher = XSalsa20Poly1305::new(key);
        let mut buf = vec![0u8; BLOCK_CIPHER_SIZE];
        let mut plain_hasher = Sha256::new();
        let mut plain_len = 0u64;
        let mut idx = 0u64;

        loop {
            let mut filled = 0usize;
            while filled < BLOCK_CIPHER_SIZE {
                let n = match reader.read(&mut buf[filled..]) {
                    Ok(n) => n,
                    Err(e) => {
                        zeroize_bytes(&mut buf);
                        return Err(io_integrity(e));
                    }
                };
                if n == 0 {
                    break;
                }
                filled += n;
            }
            if filled == 0 {
                break;
            }
            if filled <= BLOCK_TAG_SIZE {
                zeroize_bytes(&mut buf);
                return Err(PfsError::integrity("ciphertext ends with invalid partial block/tag"));
            }
            let block_nonce = add_nonce_le(&nonce0, idx);
            let mut tag = [0u8; BLOCK_TAG_SIZE];
            tag.copy_from_slice(&buf[..BLOCK_TAG_SIZE]);
            if box_cipher
                .decrypt_in_place_detached(
                    SBoxNonce::from_slice(&block_nonce),
                    b"",
                    &mut buf[BLOCK_TAG_SIZE..filled],
                    crypto_secretbox::Tag::from_slice(&tag),
                )
                .is_err()
            {
                zeroize_bytes(&mut buf);
                return Err(PfsError::integrity(format!("object block {} authentication failed", idx)));
            }
            let plain = &buf[BLOCK_TAG_SIZE..filled];
            plain_hasher.update(plain);
            if let Err(e) = writer.write_all(plain) {
                zeroize_bytes(&mut buf);
                return Err(io_integrity(e));
            }
            plain_len += plain.len() as u64;
            idx += 1;
            if filled < BLOCK_CIPHER_SIZE {
                break;
            }
        }
        zeroize_bytes(&mut buf);
        Ok((plain_len, hex::encode(plain_hasher.finalize())))
    }

    /// Encrypt metadata/manifest/event payload using XChaCha20-Poly1305 with bound AAD (§7.2).
    pub fn encrypt_metadata(
        &self,
        object_type: &str,
        object_id: &str,
        plaintext: &[u8],
    ) -> PfsResult<Vec<u8>> {
        let mut nonce = [0u8; 24];
        rand::thread_rng().fill_bytes(&mut nonce);
        let aad = meta_aad(VAULT_FORMAT_VERSION, &self.vault_id, object_type, object_id);
        let cipher = XChaCha20Poly1305::new_from_slice(&self.meta_key)
            .map_err(|_| PfsError::new(ErrorCode::InternalError, "bad meta key", "Check key derivation."))?;
        let ct = cipher
            .encrypt(XNonce::from_slice(&nonce), Payload { msg: plaintext, aad: &aad })
            .map_err(|_| PfsError::new(ErrorCode::InternalError, "metadata encrypt failed", "Retry."))?;
        let mut out = Vec::with_capacity(8 + 24 + ct.len());
        out.extend_from_slice(META_MAGIC);
        out.extend_from_slice(&nonce);
        out.extend_from_slice(&ct);
        Ok(out)
    }

    /// Decrypt metadata/manifest/event payload, verifying AAD binding (rejects swapped object_id/type/vault).
    pub fn decrypt_metadata(
        &self,
        object_type: &str,
        object_id: &str,
        envelope: &[u8],
    ) -> PfsResult<Vec<u8>> {
        if envelope.len() < 8 + 24 + 16 || &envelope[0..8] != META_MAGIC {
            return Err(PfsError::integrity("invalid metadata envelope magic or length"));
        }
        let nonce = &envelope[8..32];
        let ct = &envelope[32..];
        let aad = meta_aad(VAULT_FORMAT_VERSION, &self.vault_id, object_type, object_id);
        let cipher = XChaCha20Poly1305::new_from_slice(&self.meta_key)
            .map_err(|_| PfsError::new(ErrorCode::InternalError, "bad meta key", "Check key derivation."))?;
        cipher
            .decrypt(XNonce::from_slice(nonce), Payload { msg: ct, aad: &aad })
            .map_err(|_| PfsError::integrity("metadata authentication or AAD binding failed"))
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum ResumeStep {
    UploadTail { start_offset: u64, bytes: Vec<u8> },
    VerifyReadback,
}

/// Encrypted generation manifest stored separately from `rclone crypt` object bodies (§7.2).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GenerationManifest {
    pub format_version: u32,
    pub vault_id: String,
    pub object_type: String,
    pub object_id: String,
    pub blob_id: String,
    pub generation_id: String,
    pub key_epoch: String,
    pub plain_size: u64,
    pub plain_sha256: String,
    pub cipher_size: u64,
    pub cipher_sha256: String,
    pub nonce0_hex: String,
    pub created_seq: i64,
}

/// Exact ciphertext size formula from TDD v2.5 §7.2: `32 + L + 16 * ceil(L / 65536)`.
pub fn cipher_size_for_plain(plain_len: u64) -> u64 {
    cipher_size_for_plain_checked(plain_len).expect("plaintext length overflows ciphertext size")
}

/// Checked ciphertext size calculation rejecting u64 overflow.
pub fn cipher_size_for_plain_checked(plain_len: u64) -> PfsResult<u64> {
    let blocks = if plain_len == 0 {
        0u64
    } else {
        (plain_len - 1) / (BLOCK_DATA_SIZE as u64) + 1
    };
    let tags = blocks
        .checked_mul(BLOCK_TAG_SIZE as u64)
        .ok_or_else(|| PfsError::invalid("plaintext length overflow"))?;
    (HEADER_SIZE as u64)
        .checked_add(plain_len)
        .and_then(|v| v.checked_add(tags))
        .ok_or_else(|| PfsError::invalid("plaintext length overflow"))
}

/// Invert ciphertext length to plaintext length, rejecting impossible truncated lengths.
pub fn plain_size_from_cipher(cipher_len: u64) -> PfsResult<u64> {
    if cipher_len < HEADER_SIZE as u64 {
        return Err(PfsError::integrity("ciphertext shorter than 32-byte header"));
    }
    let body = cipher_len - HEADER_SIZE as u64;
    if body == 0 {
        return Ok(0);
    }
    let full_blocks = body / (BLOCK_CIPHER_SIZE as u64);
    let rem = body % (BLOCK_CIPHER_SIZE as u64);
    if rem > 0 && rem <= BLOCK_TAG_SIZE as u64 {
        return Err(PfsError::integrity("ciphertext ends with invalid partial block/tag"));
    }
    let rem_plain = if rem == 0 {
        0
    } else {
        rem - BLOCK_TAG_SIZE as u64
    };
    Ok(full_blocks * (BLOCK_DATA_SIZE as u64) + rem_plain)
}

fn parse_and_validate_header(
    ciphertext: &[u8],
    expected_nonce0: Option<&[u8; 24]>,
) -> PfsResult<([u8; 24], u64)> {
    let plain_len = plain_size_from_cipher(ciphertext.len() as u64)?;
    if &ciphertext[0..8] != RCLONE_MAGIC {
        return Err(PfsError::integrity("invalid rclone crypt magic header"));
    }
    let mut nonce0 = [0u8; 24];
    nonce0.copy_from_slice(&ciphertext[8..32]);
    if let Some(exp) = expected_nonce0 {
        if &nonce0 != exp {
            return Err(PfsError::integrity("nonce0 does not match expected generation"));
        }
    }
    Ok((nonce0, plain_len))
}

/// Increment a 24-byte nonce as a little-endian unsigned integer by `delta`.
pub fn add_nonce_le(nonce0: &[u8; 24], mut delta: u64) -> [u8; 24] {
    let mut out = *nonce0;
    let mut carry = 0u16;
    for byte in out.iter_mut() {
        let add = (delta & 0xff) as u16;
        delta >>= 8;
        let sum = (*byte as u16) + add + carry;
        *byte = (sum & 0xff) as u8;
        carry = sum >> 8;
        if delta == 0 && carry == 0 {
            break;
        }
    }
    out
}

fn meta_aad(format_version: u32, vault_id: &str, object_type: &str, object_id: &str) -> Vec<u8> {
    let ver = format_version.to_be_bytes();
    encode_length_prefixed(&[
        &ver,
        vault_id.as_bytes(),
        object_type.as_bytes(),
        object_id.as_bytes(),
    ])
}

fn io_integrity(err: std::io::Error) -> PfsError {
    PfsError::integrity(format!("unexpected read error while decrypting: {}", err))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn empty_and_block_boundaries_roundtrip() {
        let keys = VaultKeys::derive("vault-a", "ep1", "strong-passphrase-123", None).unwrap();
        for len in [0usize, 1, 65_535, 65_536, 65_537, 131_072, 140_000] {
            let plain: Vec<u8> = (0..len).map(|i| (i % 251) as u8).collect();
            let (ct, nonce0, _) = keys.encrypt_object(&plain);
            assert_eq!(ct.len() as u64, cipher_size_for_plain(len as u64));
            if len == 0 {
                assert_eq!(ct.len(), 32);
            }
            let dec = keys.decrypt_object(&ct, Some(&nonce0)).unwrap();
            assert_eq!(dec, plain);

            // Wrong nonce rejected
            let mut bad_nonce = nonce0;
            bad_nonce[0] ^= 1;
            assert!(keys.decrypt_object(&ct, Some(&bad_nonce)).is_err());

            // Truncated ciphertext rejected
            if ct.len() > 33 {
                assert!(keys.decrypt_object(&ct[..ct.len() - 1], Some(&nonce0)).is_err());
            }
        }
    }

    #[test]
    fn range_read_and_resume_math_exact() {
        let keys = VaultKeys::derive("vault-r", "ep1", "secret-pw", Some("salt2")).unwrap();
        let plain: Vec<u8> = (0..150_000).map(|i| ((i * 37) % 256) as u8).collect();
        let (ct, nonce0, _) = keys.encrypt_object(&plain);
        let mut cursor = Cursor::new(&ct);

        // Cross-block range read
        let slice = keys
            .decrypt_range(&mut cursor, ct.len() as u64, Some(&nonce0), 65_500, 100)
            .unwrap();
        assert_eq!(slice, plain[65_500..65_600]);

        // Past EOF & zero len return empty
        assert!(keys
            .decrypt_range(&mut cursor, ct.len() as u64, Some(&nonce0), 150_000, 10)
            .unwrap()
            .is_empty());
        assert!(keys
            .decrypt_range(&mut cursor, ct.len() as u64, Some(&nonce0), 10, 0)
            .unwrap()
            .is_empty());

        // Partial tail clipped safely
        let tail = keys
            .decrypt_range(&mut cursor, ct.len() as u64, Some(&nonce0), 149_990, 500)
            .unwrap();
        assert_eq!(tail, plain[149_990..]);

        // Resume offset < 32, mid-block, exact end, past end
        for off in [0u64, 15, 32, 1000, 65_584, 70_000, ct.len() as u64 - 1] {
            match keys.encrypt_resume_tail(&plain, nonce0, off).unwrap() {
                ResumeStep::UploadTail { start_offset, bytes } => {
                    assert_eq!(start_offset, off);
                    assert_eq!(bytes, ct[off as usize..]);
                }
                ResumeStep::VerifyReadback => panic!("unexpected verify"),
            }
        }
        assert_eq!(
            keys.encrypt_resume_tail(&plain, nonce0, ct.len() as u64).unwrap(),
            ResumeStep::VerifyReadback
        );
        assert!(keys.encrypt_resume_tail(&plain, nonce0, ct.len() as u64 + 1).is_err());
    }

    #[test]
    fn blob_id_isolated_per_vault_and_metadata_aad_bound() {
        let k1 = VaultKeys::derive("vault-1", "ep1", "same-pass", None).unwrap();
        let k2 = VaultKeys::derive("vault-2", "ep1", "same-pass", None).unwrap();
        let data = b"identical plaintext bytes";
        assert_eq!(k1.compute_blob_id(data).len(), 64);
        assert_ne!(k1.compute_blob_id(data), k2.compute_blob_id(data));

        let env = k1.encrypt_metadata("manifest", "obj-1", b"{\"ok\":true}").unwrap();
        assert_eq!(k1.decrypt_metadata("manifest", "obj-1", &env).unwrap(), b"{\"ok\":true}");
        // Swapping object_id, object_type, or vault fails AAD
        assert!(k1.decrypt_metadata("manifest", "obj-2", &env).is_err());
        assert!(k1.decrypt_metadata("event", "obj-1", &env).is_err());
        assert!(k2.decrypt_metadata("manifest", "obj-1", &env).is_err());
    }

    #[test]
    fn nonce_le_carry_and_streaming_parity_and_debug_redacted() {
        let mut n = [0u8; 24];
        n[0] = 0xff;
        n[1] = 0xff;
        let next = add_nonce_le(&n, 1);
        assert_eq!(next[0], 0);
        assert_eq!(next[1], 0);
        assert_eq!(next[2], 1);

        assert!(cipher_size_for_plain_checked(u64::MAX).is_err());

        let keys = VaultKeys::derive("vault-s", "ep1", "stream-pass", None).unwrap();
        assert!(!format!("{:?}", keys).contains("data_key"));

        // Golden scrypt + rclone default salt determinism check
        let keys_again = VaultKeys::derive("vault-s", "ep1", "stream-pass", None).unwrap();
        let plain: Vec<u8> = (0..131_075).map(|i| (i % 247) as u8).collect();
        let nonce0 = [7u8; 24];
        let mem_ct = keys.encrypt_object_with_nonce(&plain, nonce0);
        let mut stream_ct = Vec::new();
        let (clen, psha, csha) = keys_again
            .encrypt_object_stream(&mut Cursor::new(&plain), &mut stream_ct, nonce0)
            .unwrap();
        assert_eq!(clen, mem_ct.len() as u64);
        assert_eq!(stream_ct, mem_ct);
        assert_eq!(psha, sha256_hex(&plain));
        assert_eq!(csha, sha256_hex(&mem_ct));

        let mut dec = Vec::new();
        let (dlen, dsha) = keys
            .decrypt_object_stream(&mut Cursor::new(&stream_ct), &mut dec, Some(&nonce0))
            .unwrap();
        assert_eq!(dlen, plain.len() as u64);
        assert_eq!(dsha, psha);
        assert_eq!(dec, plain);

        // Verify rclone crypt NaCl secretbox layout: 32B header + 16B tag prepended before ciphertext body
        let (empty_ct, _, _) = keys.encrypt_object(&[]);
        assert_eq!(empty_ct.len(), 32);
        assert_eq!(&empty_ct[0..8], RCLONE_MAGIC);
    }

    #[test]
    fn golden_crypto_vectors_v1_match_libsodium() {
        let raw = include_str!("../../../fixtures/vectors/crypto-vectors-v1.json");
        let doc: serde_json::Value = serde_json::from_str(raw).unwrap();

        // 1. Key derivation vectors (default salt, custom salt2, cross-vault isolation)
        let kds = doc["key_derivation_vectors"].as_array().unwrap();
        let va = &kds[0];
        let ka = VaultKeys::derive(
            va["vault_id"].as_str().unwrap(),
            va["key_epoch"].as_str().unwrap(),
            va["passphrase_utf8"].as_str().unwrap(),
            va["salt2_utf8"].as_str(),
        )
        .unwrap();
        assert_eq!(hex::encode(ka.data_key), va["rclone_data_key_hex"].as_str().unwrap());
        assert_eq!(hex::encode(ka.name_key), va["rclone_name_key_hex"].as_str().unwrap());
        assert_eq!(hex::encode(ka.name_tweak), va["rclone_name_tweak_hex"].as_str().unwrap());
        assert_eq!(hex::encode(ka.blob_id_key), va["hkdf_blob_id_key_hex"].as_str().unwrap());
        assert_eq!(hex::encode(ka.meta_key), va["hkdf_meta_key_hex"].as_str().unwrap());
        assert_eq!(hex::encode(ka.local_key), va["hkdf_local_key_hex"].as_str().unwrap());

        let vb = &kds[1];
        let kb = VaultKeys::derive(
            vb["vault_id"].as_str().unwrap(),
            vb["key_epoch"].as_str().unwrap(),
            vb["passphrase_utf8"].as_str().unwrap(),
            vb["salt2_utf8"].as_str(),
        )
        .unwrap();
        assert_eq!(hex::encode(kb.data_key), vb["rclone_data_key_hex"].as_str().unwrap());
        assert_eq!(hex::encode(kb.blob_id_key), vb["hkdf_blob_id_key_hex"].as_str().unwrap());
        assert_eq!(hex::encode(kb.meta_key), vb["hkdf_meta_key_hex"].as_str().unwrap());
        assert_eq!(hex::encode(kb.local_key), vb["hkdf_local_key_hex"].as_str().unwrap());

        let vc = &kds[2];
        let kc = VaultKeys::derive(
            vc["vault_id"].as_str().unwrap(),
            vc["key_epoch"].as_str().unwrap(),
            vc["passphrase_utf8"].as_str().unwrap(),
            vc["salt2_utf8"].as_str(),
        )
        .unwrap();
        assert_eq!(hex::encode(kc.blob_id_key), vc["hkdf_blob_id_key_hex"].as_str().unwrap());
        assert_ne!(ka.blob_id_key, kc.blob_id_key);

        // 2. Nonce increment carry vectors
        for nv in doc["nonce_increment_vectors"].as_array().unwrap() {
            let n0: [u8; 24] = hex::decode(nv["nonce0_hex"].as_str().unwrap())
                .unwrap()
                .try_into()
                .unwrap();
            let delta = nv["delta"].as_u64().unwrap();
            assert_eq!(
                hex::encode(add_nonce_le(&n0, delta)),
                nv["expected_hex"].as_str().unwrap()
            );
        }

        // 3. Object body encryption, blob_id isolation, exact ciphertext SHA-256, prefix/suffix
        let mut ct_140000 = Vec::new();
        let mut nonce0_140000 = [0u8; 24];
        let mut plain_140000 = Vec::new();
        for ov in doc["object_body_vectors"].as_array().unwrap() {
            let len = ov["plaintext_length"].as_u64().unwrap() as usize;
            let plain: Vec<u8> = (0..len).map(|i| (i % 251) as u8).collect();
            let n0: [u8; 24] = hex::decode(ov["nonce0_hex"].as_str().unwrap())
                .unwrap()
                .try_into()
                .unwrap();
            assert_eq!(sha256_hex(&plain), ov["plaintext_sha256"].as_str().unwrap());
            assert_eq!(ka.compute_blob_id(&plain), ov["blob_id_vault_a"].as_str().unwrap());
            assert_eq!(
                kc.compute_blob_id(&plain),
                ov["blob_id_vault_c_same_passphrase"].as_str().unwrap()
            );
            let ct = ka.encrypt_object_with_nonce(&plain, n0);
            assert_eq!(ct.len() as u64, ov["expected_cipher_size"].as_u64().unwrap());
            assert_eq!(sha256_hex(&ct), ov["ciphertext_sha256"].as_str().unwrap());
            if let Some(full_hex) = ov.get("ciphertext_hex").and_then(|v| v.as_str()) {
                assert_eq!(hex::encode(&ct), full_hex);
            }
            if let Some(pref) = ov.get("ciphertext_header_and_prefix_64_hex").and_then(|v| v.as_str()) {
                assert_eq!(hex::encode(&ct[..64]), pref);
            }
            if let Some(suff) = ov.get("ciphertext_suffix_32_hex").and_then(|v| v.as_str()) {
                assert_eq!(hex::encode(&ct[ct.len() - 32..]), suff);
            }
            assert_eq!(ka.decrypt_object(&ct, Some(&n0)).unwrap(), plain);
            if len == 140_000 {
                ct_140000 = ct;
                nonce0_140000 = n0;
                plain_140000 = plain;
            }
        }

        // 4. Range read vectors on len_140000
        let mut cursor = Cursor::new(&ct_140000);
        for rv in doc["range_read_vectors_for_len_140000"].as_array().unwrap() {
            let off = rv["offset"].as_u64().unwrap();
            let len = rv["length"].as_u64().unwrap();
            let got = ka
                .decrypt_range(&mut cursor, ct_140000.len() as u64, Some(&nonce0_140000), off, len)
                .unwrap();
            assert_eq!(got.len() as u64, rv["expected_returned_length"].as_u64().unwrap());
            assert_eq!(sha256_hex(&got), rv["expected_plaintext_sha256"].as_str().unwrap());
            assert_eq!(hex::encode(&got), rv["expected_plaintext_hex"].as_str().unwrap());
        }

        // 5. Resume offset vectors on len_140000
        for case in doc["resume_offset_vectors_for_len_140000"]["cases"].as_array().unwrap() {
            let off = case["confirmed_offset"].as_u64().unwrap();
            match case["action"].as_str().unwrap() {
                "upload_tail" => match ka.encrypt_resume_tail(&plain_140000, nonce0_140000, off).unwrap() {
                    ResumeStep::UploadTail { start_offset, bytes } => {
                        assert_eq!(start_offset, off);
                        assert_eq!(bytes.len() as u64, case["tail_length"].as_u64().unwrap());
                        assert_eq!(sha256_hex(&bytes), case["tail_sha256"].as_str().unwrap());
                    }
                    ResumeStep::VerifyReadback => panic!("expected UploadTail"),
                },
                "verify_readback" => {
                    assert_eq!(
                        ka.encrypt_resume_tail(&plain_140000, nonce0_140000, off).unwrap(),
                        ResumeStep::VerifyReadback
                    );
                }
                "error" => {
                    let err = ka.encrypt_resume_tail(&plain_140000, nonce0_140000, off).unwrap_err();
                    assert_eq!(err.code, ErrorCode::IntegrityFailed);
                }
                other => panic!("unexpected resume action: {}", other),
            }
        }

        // 6. Metadata envelope AAD vector
        let mv = &doc["metadata_envelope_vector"];
        let aad = meta_aad(
            mv["format_version"].as_u64().unwrap() as u32,
            mv["vault_id"].as_str().unwrap(),
            mv["object_type"].as_str().unwrap(),
            mv["object_id"].as_str().unwrap(),
        );
        assert_eq!(hex::encode(&aad), mv["aad_hex"].as_str().unwrap());
        let env = hex::decode(mv["envelope_hex"].as_str().unwrap()).unwrap();
        let dec_meta = ka
            .decrypt_metadata(
                mv["object_type"].as_str().unwrap(),
                mv["object_id"].as_str().unwrap(),
                &env,
            )
            .unwrap();
        assert_eq!(hex::encode(&dec_meta), mv["plaintext_hex"].as_str().unwrap());
        assert!(ka.decrypt_metadata("event", mv["object_id"].as_str().unwrap(), &env).is_err());
        assert!(ka.decrypt_metadata("manifest", "other-id", &env).is_err());
        assert!(kc.decrypt_metadata("manifest", mv["object_id"].as_str().unwrap(), &env).is_err());

        // 7. Negative object length checks
        for bad_len in [31usize, 33, 48, 65_594] {
            let mut buf = vec![0u8; bad_len];
            if bad_len >= 8 {
                buf[0..8].copy_from_slice(RCLONE_MAGIC);
            }
            assert_eq!(
                ka.decrypt_object(&buf, None).unwrap_err().code,
                ErrorCode::IntegrityFailed
            );
        }
    }
}
