//! Resumable upload/download orchestrator with durable `jobs` checkpoints and
//! strict `VerificationLevel` progression (TDD v2.5 §7.2–§7.4.4, S01–S04).

use crate::staging::{object_locator, parse_nonce0_hex, StagingArea};
use pfs_catalog::{map_sql_err, CatalogDb};
use pfs_model::{
    canonical_json, now_ms, sha256_hex, ErrorCode, JobState, PfsError, PfsResult,
    VerificationLevel,
};
use pfs_storage_contract::{
    ConfirmedPart, CreatePolicy, StorageProvider, StorageTarget, UploadSessionRef,
};
use pfs_vault::{VaultKeys, BLOCK_CIPHER_SIZE, BLOCK_DATA_SIZE, HEADER_SIZE, RCLONE_MAGIC};
use serde::{Deserialize, Serialize};
use std::io::{self, Read, Seek, SeekFrom};

pub const DEFAULT_MULTIPART_SIZE: usize = 5 * 1024 * 1024; // 5 MiB

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TransferContext {
    pub space_id: String,
    pub scope: String,
    pub device_id: String,
    pub binding_rev: i64,
    pub failure_domain: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TransferCheckpoint {
    pub instance_id: String,
    pub root_identity: String,
    pub blob_id: String,
    pub generation_id: String,
    pub locator: String,
    pub plain_sha256: String,
    pub plain_size: u64,
    pub nonce0_hex: String,
    pub cipher_size: u64,
    pub cipher_sha256: String,
    pub upload_session: Option<UploadSessionRef>,
    pub confirmed_offset: u64,
    pub confirmed_parts: Vec<ConfirmedPart>,
    pub target_version: Option<String>,
    pub verification_level: VerificationLevel,
    pub conditional_enforced: bool,
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TransferResult {
    pub job_id: String,
    pub blob_id: String,
    pub generation_id: String,
    pub instance_id: String,
    pub locator: String,
    pub target_version: Option<String>,
    pub cipher_size: u64,
    pub cipher_sha256: String,
    pub plain_sha256: String,
    pub nonce0_hex: String,
    pub verification_level: VerificationLevel,
    pub conditional_enforced: bool,
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReplicaVerification {
    pub generation_id: String,
    pub instance_id: String,
    pub locator: String,
    pub target_version: Option<String>,
    pub verification_level: VerificationLevel,
    pub cipher_sha256: Option<String>,
    pub verified_at_ms: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DownloadResult {
    pub bytes: Vec<u8>,
    pub degraded_full_download: bool,
    pub warnings: Vec<String>,
}

/// Ensure a generation is not fenced/quarantined/deleted before reusing its replica slot (R01c).
fn assert_replica_writable(
    db: &CatalogDb,
    generation_id: &str,
    instance_id: &str,
) -> PfsResult<()> {
    use rusqlite::OptionalExtension;
    let gen_state: Option<String> = db
        .conn()
        .query_row(
            "SELECT state FROM blob_generations WHERE generation_id = ?1",
            [generation_id],
            |r| r.get(0),
        )
        .optional()
        .map_err(map_sql_err)?;
    if let Some(st) = gen_state {
        if st != "available" {
            return Err(PfsError::rev_conflict(format!(
                "generation '{}' is '{}' and must not be overwritten or reused; allocate a new generation_id (R01c)",
                generation_id, st
            )));
        }
    }
    let rep_status: Option<String> = db
        .conn()
        .query_row(
            "SELECT status FROM object_replicas WHERE generation_id = ?1 AND instance_id = ?2",
            [generation_id, instance_id],
            |r| r.get(0),
        )
        .optional()
        .map_err(map_sql_err)?;
    if let Some(st) = rep_status {
        if matches!(st.as_str(), "quarantined" | "deleted") {
            return Err(PfsError::rev_conflict(format!(
                "replica ({}, {}) is '{}'; use a new generation_id and locator (R01c)",
                generation_id, instance_id, st
            )));
        }
    }
    Ok(())
}

fn upsert_replica_progress(
    db: &CatalogDb,
    blob_id: &str,
    generation_id: &str,
    instance_id: &str,
    locator: &str,
    target_version: Option<&str>,
    level: VerificationLevel,
    status: &str,
    cipher_digest: Option<&str>,
    failure_domain: Option<&str>,
) -> PfsResult<()> {
    let now = now_ms();
    db.conn()
        .execute(
            "INSERT INTO object_replicas
             (blob_id, generation_id, instance_id, locator, target_version, verification_level,
              status, cipher_digest, verified_at_ms, failure_domain)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
             ON CONFLICT(generation_id, instance_id) DO UPDATE SET
               target_version = COALESCE(?5, object_replicas.target_version),
               verification_level = ?6,
               status = ?7,
               cipher_digest = COALESCE(?8, object_replicas.cipher_digest),
               verified_at_ms = ?9",
            rusqlite::params![
                blob_id,
                generation_id,
                instance_id,
                locator,
                target_version,
                level.as_str(),
                status,
                cipher_digest,
                now,
                failure_domain,
            ],
        )
        .map_err(map_sql_err)?;
    Ok(())
}

fn compute_contiguous_bytes(parts: &[ConfirmedPart]) -> u64 {
    let mut sorted = parts.to_vec();
    sorted.sort_by_key(|p| p.part_number);
    let mut expected = 1u32;
    let mut contiguous = 0u64;
    for p in sorted {
        if p.part_number == expected {
            contiguous += p.size_bytes;
            expected += 1;
        } else {
            break;
        }
    }
    contiguous
}

/// Stage, encrypt, upload (single-shot or resumable multipart), and verify a blob generation.
///
/// Tracks durable checkpoints inside the shared `jobs` table and strictly advances
/// `VerificationLevel`:
/// `SourceTransferDigest` -> `Stat` -> `DestinationCipherReadback` -> `DecryptPlaintext`.
#[allow(clippy::too_many_arguments)]
pub fn upload_blob_resumable(
    db: &CatalogDb,
    ctx: &TransferContext,
    provider: &dyn StorageProvider,
    keys: &VaultKeys,
    staging: &StagingArea,
    generation_id: &str,
    plaintext: &[u8],
    nonce0: Option<[u8; 24]>,
    part_size: usize,
    allow_multipart: bool,
    verify_decrypt_after: bool,
) -> PfsResult<TransferResult> {
    let instance_id = provider.instance_id();
    let root_identity = provider.root_identity();
    let blob_id = keys.compute_blob_id(plaintext);
    let plain_sha256 = sha256_hex(plaintext);
    let dedup_key = format!("{}:{}:{}", instance_id, blob_id, generation_id);

    assert_replica_writable(db, generation_id, instance_id)?;

    let job_payload = serde_json::json!({
        "instance_id": instance_id,
        "blob_id": blob_id,
        "generation_id": generation_id,
        "scope": ctx.scope,
    })
    .to_string();
    let job_id = db.enqueue_job(
        "upload_blob",
        &dedup_key,
        Some(instance_id),
        Some(ctx.binding_rev),
        &plain_sha256,
        &job_payload,
    )?;

    let (job_state, existing_cp_json) = db.get_job_state(&job_id)?;
    let mut cp: TransferCheckpoint = if let Some(cp_json) = existing_cp_json {
        let loaded: TransferCheckpoint = serde_json::from_str(&cp_json).map_err(|e| {
            PfsError::integrity(format!("corrupt transfer checkpoint JSON: {}", e))
        })?;
        // S01 guard: never redirect an old checkpoint onto a different instance or root!
        if loaded.instance_id != instance_id || loaded.root_identity != root_identity {
            return Err(PfsError::rev_conflict(
                "transfer checkpoint belongs to a different instance_id or root_identity (S01)",
            ));
        }
        // §7.4.4 guard: if source bytes changed since checkpoint, abort resume and demand new generation!
        if loaded.plain_sha256 != plain_sha256 || loaded.plain_size != plaintext.len() as u64 {
            let _ = db.update_job_state(&job_id, JobState::NeedsReview.as_str(), None);
            return Err(PfsError::rev_conflict(
                "source input changed since transfer checkpoint; create a new job, generation, and nonce",
            ));
        }
        loaded
    } else {
        let (staged, _) = staging.stage_encrypted(keys, generation_id, plaintext, nonce0)?;
        let locator = object_locator(&ctx.scope, &blob_id, generation_id);
        let init_cp = TransferCheckpoint {
            instance_id: instance_id.to_string(),
            root_identity: root_identity.to_string(),
            blob_id: blob_id.clone(),
            generation_id: generation_id.to_string(),
            locator,
            plain_sha256: plain_sha256.clone(),
            plain_size: plaintext.len() as u64,
            nonce0_hex: staged.nonce0_hex,
            cipher_size: staged.cipher_size,
            cipher_sha256: staged.cipher_sha256,
            upload_session: None,
            confirmed_offset: 0,
            confirmed_parts: Vec::new(),
            target_version: None,
            verification_level: VerificationLevel::Unverified,
            conditional_enforced: false,
            warnings: Vec::new(),
        };
        db.update_job_state(&job_id, JobState::Running.as_str(), Some(&canonical_json(&init_cp)))?;
        init_cp
    };

    if job_state == JobState::Done.as_str()
        && cp.verification_level
            >= if verify_decrypt_after {
                VerificationLevel::DecryptPlaintext
            } else {
                VerificationLevel::DestinationCipherReadback
            }
    {
        return Ok(TransferResult {
            job_id,
            blob_id: cp.blob_id,
            generation_id: cp.generation_id,
            instance_id: cp.instance_id,
            locator: cp.locator,
            target_version: cp.target_version,
            cipher_size: cp.cipher_size,
            cipher_sha256: cp.cipher_sha256,
            plain_sha256: cp.plain_sha256,
            nonce0_hex: cp.nonce0_hex,
            verification_level: cp.verification_level,
            conditional_enforced: cp.conditional_enforced,
            warnings: cp.warnings,
        });
    }

    let n0 = parse_nonce0_hex(&cp.nonce0_hex)?;
    let ciphertext = match staging.load_verified(generation_id, &cp.cipher_sha256) {
        Ok(bytes) => bytes,
        Err(_) => {
            // Re-stage deterministically from frozen plaintext & original nonce0.
            let (_, bytes) = staging.stage_encrypted(keys, generation_id, plaintext, Some(n0))?;
            if sha256_hex(&bytes) != cp.cipher_sha256 {
                let _ = db.update_job_state(&job_id, JobState::NeedsReview.as_str(), None);
                return Err(PfsError::integrity(
                    "re-staged ciphertext does not match frozen checkpoint digest",
                ));
            }
            bytes
        }
    };

    // Persist blob and generation rows safely (`available`) without publishing any Asset (§7.3).
    db.conn()
        .execute(
            "INSERT OR IGNORE INTO blobs
             (blob_id, space_id, plain_size, cipher_profile, key_epoch, created_seq)
             VALUES (?1, ?2, ?3, 'rclone-crypt-xsalsa20poly1305-v1', ?4, 0)",
            rusqlite::params![blob_id, ctx.space_id, plaintext.len() as i64, keys.key_epoch],
        )
        .map_err(map_sql_err)?;
    db.conn()
        .execute(
            "INSERT OR IGNORE INTO blob_generations
             (generation_id, blob_id, nonce0, cipher_size, cipher_digest, state, created_seq)
             VALUES (?1, ?2, ?3, ?4, ?5, 'available', 0)",
            rusqlite::params![
                generation_id,
                blob_id,
                n0.as_slice(),
                cp.cipher_size as i64,
                cp.cipher_sha256,
            ],
        )
        .map_err(map_sql_err)?;

    let target = StorageTarget {
        instance_id: instance_id.to_string(),
        scope: ctx.scope.clone(),
        locator: cp.locator.clone(),
        expected_version: cp.target_version.clone(),
    };

    // Upload step (skip if already uploaded and at least `Stat` / `SourceTransferDigest`).
    if cp.target_version.is_none()
        && cp.verification_level < VerificationLevel::SourceTransferDigest
    {
        let caps = provider.capabilities();
        let eff_part_size = part_size.max(1);
        let write_ev = if allow_multipart
            && caps.multipart_upload
            && ciphertext.len() > eff_part_size
        {
            let session = match cp.upload_session.clone() {
                Some(s) => s,
                None => {
                    let s = provider.start_upload(&target)?;
                    cp.upload_session = Some(s.clone());
                    db.update_job_state(
                        &job_id,
                        JobState::Running.as_str(),
                        Some(&canonical_json(&cp)),
                    )?;
                    s
                }
            };
            // Reconcile confirmed parts (never sum non-contiguous parts as contiguous offset!).
            let (session, progress) = match provider.resume_upload(&session) {
                Ok(p) => (session, p),
                Err(_) => {
                    let s = provider.start_upload(&target)?;
                    cp.upload_session = Some(s.clone());
                    cp.confirmed_parts.clear();
                    cp.confirmed_offset = 0;
                    db.update_job_state(
                        &job_id,
                        JobState::Running.as_str(),
                        Some(&canonical_json(&cp)),
                    )?;
                    let p = provider.resume_upload(&s)?;
                    (s, p)
                }
            };
            let mut confirmed_map: std::collections::BTreeMap<u32, ConfirmedPart> = progress
                .confirmed_parts
                .into_iter()
                .map(|p| (p.part_number, p))
                .collect();
            for (idx, chunk) in ciphertext.chunks(eff_part_size).enumerate() {
                let part_num = (idx + 1) as u32;
                if confirmed_map.contains_key(&part_num) {
                    continue;
                }
                let part = provider.write_part(&session, part_num, chunk)?;
                confirmed_map.insert(part_num, part);
                let mut list: Vec<ConfirmedPart> = confirmed_map.values().cloned().collect();
                list.sort_by_key(|p| p.part_number);
                cp.confirmed_offset = compute_contiguous_bytes(&list);
                cp.confirmed_parts = list;
                db.update_job_state(
                    &job_id,
                    JobState::Running.as_str(),
                    Some(&canonical_json(&cp)),
                )?;
            }
            let mut final_parts: Vec<ConfirmedPart> = confirmed_map.into_values().collect();
            final_parts.sort_by_key(|p| p.part_number);
            provider.finish_upload(&session, &final_parts)?
        } else {
            provider.upload(&target, &ciphertext, CreatePolicy::CreateNewOnly)?
        };

        // Validate transfer digest if provider returned one.
        let has_transfer_digest = if let Some(ref srv_digest) = write_ev.cipher_sha256 {
            if srv_digest != &cp.cipher_sha256 {
                let _ = db.update_job_state(&job_id, JobState::NeedsReview.as_str(), None);
                return Err(PfsError::integrity(
                    "provider write evidence cipher_sha256 does not match staged digest",
                ));
            }
            true
        } else {
            false
        };
        if write_ev.size_bytes != cp.cipher_size {
            let _ = db.update_job_state(&job_id, JobState::NeedsReview.as_str(), None);
            return Err(PfsError::integrity(format!(
                "provider write size {} != expected {}",
                write_ev.size_bytes, cp.cipher_size
            )));
        }
        cp.conditional_enforced = write_ev.conditional_enforced;
        if !write_ev.conditional_enforced {
            cp.warnings.push(
                "provider did not enforce CreateNewOnly conditional write; do not mark safe for publish".into(),
            );
        }
        if write_ev.is_weak_etag {
            cp.warnings.push(
                "provider returned weak ETag; conditional GC delete must remain disabled".into(),
            );
        }
        cp.target_version = write_ev.version_id;
        cp.confirmed_offset = cp.cipher_size;
        if has_transfer_digest {
            cp.verification_level = VerificationLevel::SourceTransferDigest;
        }
        upsert_replica_progress(
            db,
            &blob_id,
            generation_id,
            instance_id,
            &cp.locator,
            cp.target_version.as_deref(),
            cp.verification_level,
            "staging",
            if has_transfer_digest {
                Some(&cp.cipher_sha256)
            } else {
                None
            },
            ctx.failure_domain.as_deref(),
        )?;
        db.update_job_state(&job_id, JobState::Running.as_str(), Some(&canonical_json(&cp)))?;
    }

    // Strict VerificationLevel progression: Stat -> DestinationCipherReadback -> DecryptPlaintext
    let verify_target = StorageTarget {
        expected_version: cp.target_version.clone(),
        ..target
    };
    let stat_info = provider
        .stat(&verify_target)?
        .ok_or_else(|| PfsError::not_found("uploaded object missing during stat verification"))?;
    if stat_info.size_bytes != cp.cipher_size {
        let _ = db.update_job_state(&job_id, JobState::NeedsReview.as_str(), None);
        return Err(PfsError::integrity(format!(
            "stat size {} != expected cipher_size {}",
            stat_info.size_bytes, cp.cipher_size
        )));
    }
    if cp.target_version.is_none() {
        cp.target_version = stat_info.version_id;
    }
    if cp.verification_level < VerificationLevel::Stat {
        cp.verification_level = VerificationLevel::Stat;
    }
    // Note: keep SourceTransferDigest vs Stat recorded truthfully; readback advances beyond both.
    let readback = provider.read(&StorageTarget {
        expected_version: cp.target_version.clone(),
        ..verify_target.clone()
    })?;
    if readback.len() as u64 != cp.cipher_size || sha256_hex(&readback) != cp.cipher_sha256 {
        let _ = db.update_job_state(&job_id, JobState::NeedsReview.as_str(), None);
        upsert_replica_progress(
            db,
            &blob_id,
            generation_id,
            instance_id,
            &cp.locator,
            cp.target_version.as_deref(),
            VerificationLevel::Stat,
            "quarantined",
            Some(&cp.cipher_sha256),
            ctx.failure_domain.as_deref(),
        )?;
        return Err(PfsError::integrity(
            "destination ciphertext readback digest/length mismatch",
        ));
    }
    cp.verification_level = VerificationLevel::DestinationCipherReadback;
    upsert_replica_progress(
        db,
        &blob_id,
        generation_id,
        instance_id,
        &cp.locator,
        cp.target_version.as_deref(),
        cp.verification_level,
        "healthy",
        Some(&cp.cipher_sha256),
        ctx.failure_domain.as_deref(),
    )?;
    db.update_job_state(&job_id, JobState::Running.as_str(), Some(&canonical_json(&cp)))?;

    if verify_decrypt_after {
        let decrypted = keys.decrypt_object(&readback, Some(&n0))?;
        let dec_sha = sha256_hex(&decrypted);
        if decrypted.len() as u64 != cp.plain_size || dec_sha != cp.plain_sha256 {
            let _ = db.update_job_state(&job_id, JobState::NeedsReview.as_str(), None);
            return Err(PfsError::integrity(
                "decrypted plaintext digest/length mismatch after upload",
            ));
        }
        cp.verification_level = VerificationLevel::DecryptPlaintext;
        upsert_replica_progress(
            db,
            &blob_id,
            generation_id,
            instance_id,
            &cp.locator,
            cp.target_version.as_deref(),
            cp.verification_level,
            "healthy",
            Some(&cp.cipher_sha256),
            ctx.failure_domain.as_deref(),
        )?;
    }

    db.update_job_state(&job_id, JobState::Done.as_str(), Some(&canonical_json(&cp)))?;
    let _ = staging.remove(generation_id);

    Ok(TransferResult {
        job_id,
        blob_id: cp.blob_id,
        generation_id: cp.generation_id,
        instance_id: cp.instance_id,
        locator: cp.locator,
        target_version: cp.target_version,
        cipher_size: cp.cipher_size,
        cipher_sha256: cp.cipher_sha256,
        plain_sha256: cp.plain_sha256,
        nonce0_hex: cp.nonce0_hex,
        verification_level: cp.verification_level,
        conditional_enforced: cp.conditional_enforced,
        warnings: cp.warnings,
    })
}

/// Explicitly verify an existing remote replica to at least `requested_level` and update
/// `object_replicas` with the verified evidence (§7.3).
#[allow(clippy::too_many_arguments)]
pub fn verify_replica(
    db: &CatalogDb,
    provider: &dyn StorageProvider,
    keys: &VaultKeys,
    blob_id: &str,
    generation_id: &str,
    target: &StorageTarget,
    expected_cipher_size: u64,
    expected_cipher_sha256: &str,
    expected_nonce0: &[u8; 24],
    expected_plain_sha256: Option<&str>,
    requested_level: VerificationLevel,
) -> PfsResult<ReplicaVerification> {
    if requested_level == VerificationLevel::SourceTransferDigest {
        return Err(PfsError::invalid(
            "source_transfer_digest can only be recorded during active upload transfer",
        ));
    }
    let info = provider
        .stat(target)?
        .ok_or_else(|| PfsError::not_found("replica missing on storage provider"))?;
    if info.size_bytes != expected_cipher_size {
        return Err(PfsError::integrity(format!(
            "replica stat size {} != expected {}",
            info.size_bytes, expected_cipher_size
        )));
    }
    let mut achieved = VerificationLevel::Stat;
    let mut verified_digest = None;

    if requested_level >= VerificationLevel::DestinationCipherReadback {
        let rt = StorageTarget {
            expected_version: target.expected_version.clone().or_else(|| info.version_id.clone()),
            ..target.clone()
        };
        let bytes = provider.read(&rt)?;
        let digest = sha256_hex(&bytes);
        if bytes.len() as u64 != expected_cipher_size || digest != expected_cipher_sha256 {
            return Err(PfsError::integrity(
                "replica ciphertext readback digest/length mismatch",
            ));
        }
        achieved = VerificationLevel::DestinationCipherReadback;
        verified_digest = Some(digest);

        if requested_level >= VerificationLevel::DecryptPlaintext {
            let plain = keys.decrypt_object(&bytes, Some(expected_nonce0))?;
            if let Some(exp_plain) = expected_plain_sha256 {
                if sha256_hex(&plain) != exp_plain {
                    return Err(PfsError::integrity(
                        "replica decrypted plaintext digest mismatch",
                    ));
                }
            }
            if keys.compute_blob_id(&plain) != blob_id {
                return Err(PfsError::integrity(
                    "replica decrypted plaintext HMAC does not match blob_id",
                ));
            }
            achieved = VerificationLevel::DecryptPlaintext;
        }
    }

    let now = now_ms();
    let eff_ver = target.expected_version.as_deref().or(info.version_id.as_deref());
    upsert_replica_progress(
        db,
        blob_id,
        generation_id,
        provider.instance_id(),
        &target.locator,
        eff_ver,
        achieved,
        if achieved >= VerificationLevel::DestinationCipherReadback {
            "healthy"
        } else {
            "staging"
        },
        verified_digest.as_deref(),
        None,
    )?;

    Ok(ReplicaVerification {
        generation_id: generation_id.to_string(),
        instance_id: provider.instance_id().to_string(),
        locator: target.locator.clone(),
        target_version: eff_ver.map(str::to_string),
        verification_level: achieved,
        cipher_sha256: verified_digest,
        verified_at_ms: now,
    })
}

/// Sparse virtual reader adapting a header + covering block slice into `Read + Seek`
/// so `pfs-vault::VaultKeys::decrypt_range` validates nonces/tags with zero extra deps.
struct SparseRangeReader<'a> {
    header: &'a [u8],
    blocks_start_offset: u64,
    blocks: &'a [u8],
    pos: u64,
}

impl Read for SparseRangeReader<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.pos < HEADER_SIZE as u64 {
            let off = self.pos as usize;
            let avail = self.header.len().saturating_sub(off);
            let n = buf.len().min(avail);
            buf[..n].copy_from_slice(&self.header[off..off + n]);
            self.pos += n as u64;
            return Ok(n);
        }
        if self.pos >= self.blocks_start_offset {
            let off = (self.pos - self.blocks_start_offset) as usize;
            if off >= self.blocks.len() {
                return Ok(0);
            }
            let n = buf.len().min(self.blocks.len() - off);
            buf[..n].copy_from_slice(&self.blocks[off..off + n]);
            self.pos += n as u64;
            return Ok(n);
        }
        Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "requested offset outside fetched range slice",
        ))
    }
}

impl Seek for SparseRangeReader<'_> {
    fn seek(&mut self, style: SeekFrom) -> io::Result<u64> {
        let next = match style {
            SeekFrom::Start(p) => p,
            SeekFrom::Current(delta) => {
                if delta >= 0 {
                    self.pos.saturating_add(delta as u64)
                } else {
                    self.pos.saturating_sub(delta.unsigned_abs())
                }
            }
            SeekFrom::End(_) => {
                return Err(io::Error::new(
                    io::ErrorKind::Unsupported,
                    "SeekFrom::End unsupported on sparse range reader",
                ));
            }
        };
        self.pos = next;
        Ok(self.pos)
    }
}

/// Download and decrypt `[offset, offset + length)` using genuine HTTP/provider Range slices
/// when supported, enforcing S03/M02 consent before degrading to full-object download.
#[allow(clippy::too_many_arguments)]
pub fn download_blob_range_or_full(
    provider: &dyn StorageProvider,
    keys: &VaultKeys,
    target: &StorageTarget,
    expected_nonce0: &[u8; 24],
    total_cipher_len: u64,
    offset: u64,
    length: u64,
    allow_full_download_fallback: bool,
) -> PfsResult<DownloadResult> {
    let mut warnings = Vec::new();
    let plain_len = pfs_vault::plain_size_from_cipher(total_cipher_len)?;
    if length == 0 || offset >= plain_len {
        return Ok(DownloadResult {
            bytes: Vec::new(),
            degraded_full_download: false,
            warnings,
        });
    }
    let take = length.min(plain_len - offset);
    let end = offset
        .checked_add(take)
        .ok_or_else(|| PfsError::invalid("range overflow"))?;
    let first_block = offset / (BLOCK_DATA_SIZE as u64);
    let last_block = (end - 1) / (BLOCK_DATA_SIZE as u64);
    let blocks_start = (HEADER_SIZE as u64) + first_block * (BLOCK_CIPHER_SIZE as u64);
    let blocks_end = ((HEADER_SIZE as u64) + (last_block + 1) * (BLOCK_CIPHER_SIZE as u64))
        .min(total_cipher_len);

    if provider.capabilities().range_read {
        let hdr_res = provider.read_range(target, 0, HEADER_SIZE as u64)?;
        if !hdr_res.is_partial_slice {
            if !allow_full_download_fallback {
                return Err(PfsError::new(
                    ErrorCode::FeatureDisabled,
                    "provider returned full body instead of partial Range slice (S03/M02)",
                    "Obtain user consent before falling back to full-object download.",
                ));
            }
            if hdr_res.bytes.len() as u64 != total_cipher_len {
                return Err(PfsError::integrity(format!(
                    "full-object fallback length {} != expected total_cipher_len {}",
                    hdr_res.bytes.len(),
                    total_cipher_len
                )));
            }
            warnings.push(
                "provider ignored Range header and returned full object; decrypted after consent".into(),
            );
            let mut cursor = std::io::Cursor::new(&hdr_res.bytes);
            let bytes = keys.decrypt_range(
                &mut cursor,
                total_cipher_len,
                Some(expected_nonce0),
                offset,
                take,
            )?;
            return Ok(DownloadResult {
                bytes,
                degraded_full_download: true,
                warnings,
            });
        }
        if hdr_res.bytes.len() != HEADER_SIZE || &hdr_res.bytes[0..8] != RCLONE_MAGIC {
            return Err(PfsError::integrity("invalid rclone crypt header in range read"));
        }
        let blk_res = provider.read_range(target, blocks_start, blocks_end - blocks_start)?;
        if !blk_res.is_partial_slice {
            if !allow_full_download_fallback {
                return Err(PfsError::new(
                    ErrorCode::FeatureDisabled,
                    "provider ignored Range header on block fetch (S03/M02)",
                    "Obtain user consent before falling back to full-object download.",
                ));
            }
            if blk_res.bytes.len() as u64 != total_cipher_len {
                return Err(PfsError::integrity(format!(
                    "full-object fallback length {} != expected total_cipher_len {}",
                    blk_res.bytes.len(),
                    total_cipher_len
                )));
            }
            warnings.push("provider returned full object on block range fetch".into());
            let mut cursor = std::io::Cursor::new(&blk_res.bytes);
            let bytes = keys.decrypt_range(
                &mut cursor,
                total_cipher_len,
                Some(expected_nonce0),
                offset,
                take,
            )?;
            return Ok(DownloadResult {
                bytes,
                degraded_full_download: true,
                warnings,
            });
        }
        let mut reader = SparseRangeReader {
            header: &hdr_res.bytes,
            blocks_start_offset: blocks_start,
            blocks: &blk_res.bytes,
            pos: 0,
        };
        let bytes = keys.decrypt_range(
            &mut reader,
            total_cipher_len,
            Some(expected_nonce0),
            offset,
            take,
        )?;
        return Ok(DownloadResult {
            bytes,
            degraded_full_download: false,
            warnings,
        });
    }

    if !allow_full_download_fallback {
        return Err(PfsError::new(
            ErrorCode::FeatureDisabled,
            "provider does not support range_read; full download requires explicit consent (M02)",
            "Enable allow_full_download_fallback after confirming data/storage budget.",
        ));
    }
    warnings.push("provider lacks range_read; downloaded full ciphertext object".into());
    let full = provider.read(target)?;
    let mut cursor = std::io::Cursor::new(&full);
    let bytes = keys.decrypt_range(
        &mut cursor,
        full.len() as u64,
        Some(expected_nonce0),
        offset,
        take,
    )?;
    Ok(DownloadResult {
        bytes,
        degraded_full_download: true,
        warnings,
    })
}
