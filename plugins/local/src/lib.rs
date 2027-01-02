//! Built-in local filesystem reference `StorageProvider` (TDD v2.5 §7.4.3).
//! Enforces atomic no-overwrite creation (`create_new`), fsync, exact version preconditions,
//! range reads, and strict deletion evidence tracking.

use pfs_model::{new_uuid, now_ms, sha256_hex, ErrorCode, EvidenceKind, PfsError, PfsResult, PLUGIN_API_VERSION};
use pfs_storage_contract::{
    is_weak_etag, CapabilityReport, CapabilityStatus, ConfirmedPart, CreatePolicy,
    DeclaredCapabilities, DeleteOutcome, DeletePrecondition, DeleteStatusEvidence, DeviceBinding,
    ListPage, ObjectInfo, PluginDescriptor, ProviderEvidence, QuotaInfo, RangeReadResult,
    StorageProvider, StorageTarget, UploadProgress, UploadSessionRef, WriteEvidence,
};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::Mutex;

pub const PLUGIN_ID: &str = "local";
pub const PLUGIN_VERSION: &str = "0.1.0";

pub fn descriptor() -> PluginDescriptor {
    PluginDescriptor {
        plugin_id: PLUGIN_ID.into(),
        plugin_version: PLUGIN_VERSION.into(),
        plugin_api: PLUGIN_API_VERSION,
        config_schema: 1,
        display_name: "Local Filesystem Reference".into(),
        supported_platforms: vec!["linux".into(), "macos".into(), "windows".into()],
        declared: DeclaredCapabilities {
            read: true,
            write_new: true,
            conditional_create: true,
            range_read: true,
            multipart_upload: true,
            list_parts: true,
            exact_version_delete: true,
            delete_termination_proof: true,
            server_checksum: true,
            quota: false,
        },
    }
}

#[derive(Default)]
struct LocalState {
    delete_log: BTreeMap<String, DeleteStatusEvidence>,
}

pub struct LocalStorageProvider {
    device_id: String,
    instance_id: String,
    root_identity: String,
    root_dir: PathBuf,
    config_rev: i64,
    read_only: bool,
    allow_delete: bool,
    state: Mutex<LocalState>,
}

fn sanitize_token(s: &str) -> PfsResult<String> {
    if s.is_empty()
        || !s
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
    {
        return Err(PfsError::invalid("invalid identifier token"));
    }
    Ok(s.to_string())
}

fn stream_sha256_file(path: &Path) -> PfsResult<(String, u64)> {
    let mut f = File::open(path).map_err(map_io)?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 65_536];
    let mut total = 0u64;
    loop {
        let n = f.read(&mut buf).map_err(map_io)?;
        if n == 0 {
            break;
        }
        total += n as u64;
        hasher.update(&buf[..n]);
    }
    Ok((hex::encode(hasher.finalize()), total))
}

fn unique_temp_path(dest: &Path) -> PathBuf {
    let fname = dest
        .file_name()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| "obj".into());
    dest.with_file_name(format!(".{}.tmp-{}", fname, new_uuid()))
}

impl LocalStorageProvider {
    pub fn from_binding(binding: &DeviceBinding) -> PfsResult<Self> {
        let root_path = binding
            .params
            .get("root_path")
            .ok_or_else(|| PfsError::invalid("local plugin requires 'root_path' param"))?;
        Ok(Self::new(
            binding.device_id.clone(),
            binding.instance_id.clone(),
            binding.root_identity.clone(),
            PathBuf::from(root_path),
            binding.config_rev,
            binding.read_only,
            binding.allow_delete,
        ))
    }

    pub fn new(
        device_id: String,
        instance_id: String,
        root_identity: String,
        root_dir: PathBuf,
        config_rev: i64,
        read_only: bool,
        allow_delete: bool,
    ) -> Self {
        Self {
            device_id,
            instance_id,
            root_identity,
            root_dir,
            config_rev,
            read_only,
            allow_delete,
            state: Mutex::new(LocalState::default()),
        }
    }

    fn safe_join(&self, locator: &str) -> PfsResult<PathBuf> {
        if locator.is_empty() || locator.starts_with('/') || locator.starts_with('\\') || locator.contains('\0') {
            return Err(PfsError::invalid("invalid object locator"));
        }
        let rel = Path::new(locator);
        let mut cur = self.root_dir.clone();
        for c in rel.components() {
            match c {
                Component::Normal(seg) => {
                    cur.push(seg);
                    if let Ok(meta) = fs::symlink_metadata(&cur) {
                        if meta.file_type().is_symlink() {
                            return Err(PfsError::new(
                                ErrorCode::PermissionRequired,
                                "symlink traversal rejected in local storage locator",
                                "Use regular paths inside the authorized storage root.",
                            ));
                        }
                    }
                }
                _ => {
                    return Err(PfsError::invalid(
                        "locator must not contain parent or root traversal",
                    ));
                }
            }
        }
        if let (Ok(canon_root), Ok(canon_parent)) = (
            fs::canonicalize(&self.root_dir),
            cur.parent().map(fs::canonicalize).unwrap_or_else(|| fs::canonicalize(&self.root_dir)),
        ) {
            if !canon_parent.starts_with(&canon_root) {
                return Err(PfsError::new(
                    ErrorCode::PermissionRequired,
                    "resolved path escapes local storage root",
                    "Do not link outside the configured storage directory.",
                ));
            }
        }
        Ok(cur)
    }

    fn multipart_dir(&self, session_id: &str) -> PfsResult<PathBuf> {
        let sid = sanitize_token(session_id)?;
        Ok(self.root_dir.join(".pfs-multipart").join(sid))
    }

    fn file_info(locator: &str, path: &Path) -> PfsResult<Option<ObjectInfo>> {
        let meta = match fs::symlink_metadata(path) {
            Ok(m) => m,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(map_io(e)),
        };
        if meta.file_type().is_symlink() || !meta.is_file() {
            return Ok(None);
        }
        let (digest, size_bytes) = stream_sha256_file(path)?;
        let modified = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_millis() as i64);
        Ok(Some(ObjectInfo {
            locator: locator.to_string(),
            size_bytes,
            version_id: Some(format!("sha256:{}", digest)),
            etag: Some(format!("\"{}\"", digest)),
            is_weak_etag: false,
            server_sha256: Some(digest),
            last_modified_ms: modified,
        }))
    }

    fn collect_paths(base: &Path, cur: &Path, prefix: &str, out: &mut Vec<(String, PathBuf)>) -> PfsResult<()> {
        if !cur.exists() {
            return Ok(());
        }
        let mut entries: Vec<_> = fs::read_dir(cur)
            .map_err(map_io)?
            .collect::<Result<Vec<_>, _>>()
            .map_err(map_io)?;
        entries.sort_by_key(|e| e.file_name());
        for entry in entries {
            let name = entry.file_name().to_string_lossy().to_string();
            if name == ".pfs-multipart" || name == ".pfs-probe" {
                continue;
            }
            let p = entry.path();
            let meta = fs::symlink_metadata(&p).map_err(map_io)?;
            if meta.file_type().is_symlink() {
                continue;
            }
            if meta.is_dir() {
                Self::collect_paths(base, &p, prefix, out)?;
            } else if meta.is_file() {
                let rel = p
                    .strip_prefix(base)
                    .map_err(|_| PfsError::new(ErrorCode::InternalError, "strip prefix failed", "Retry."))?
                    .to_string_lossy()
                    .replace('\\', "/");
                if rel.starts_with(prefix) {
                    out.push((rel, p));
                }
            }
        }
        Ok(())
    }

    fn publish_temp_no_overwrite(tmp: &Path, dest: &Path) -> PfsResult<()> {
        match fs::hard_link(tmp, dest) {
            Ok(()) => {
                let _ = fs::remove_file(tmp);
                sync_parent_dir(dest);
                Ok(())
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                let _ = fs::remove_file(tmp);
                Err(map_io(e))
            }
            Err(e) => {
                let _ = fs::remove_file(tmp);
                Err(map_io(e))
            }
        }
    }

    fn record_refused(&self, request_id: &str, proof: String) {
        self.state.lock().unwrap().delete_log.insert(
            request_id.to_string(),
            DeleteStatusEvidence::ExecutionFailedNoEffect {
                delete_request_id: request_id.to_string(),
                evidence_kind: EvidenceKind::Refused,
                proof_json: proof,
                observed_at_ms: now_ms(),
            },
        );
    }
}

fn sync_parent_dir(path: &Path) {
    if let Some(parent) = path.parent() {
        if let Ok(d) = File::open(parent) {
            let _ = d.sync_all();
        }
    }
}

fn map_io(err: std::io::Error) -> PfsError {
    match err.kind() {
        std::io::ErrorKind::NotFound => PfsError::not_found("object not found"),
        std::io::ErrorKind::PermissionDenied => PfsError::new(
            ErrorCode::PermissionRequired,
            "local storage permission denied",
            "Re-authorize storage directory.",
        ),
        std::io::ErrorKind::AlreadyExists => PfsError::new(
            ErrorCode::RevConflict,
            "target object already exists (CreateNewOnly enforced)",
            "Use a fresh immutable locator.",
        ),
        std::io::ErrorKind::StorageFull => PfsError::new(
            ErrorCode::Quota,
            "local storage disk full",
            "Free disk space and retry.",
        ),
        _ => PfsError::new(ErrorCode::StorageError, err.to_string(), "Check disk health and retry."),
    }
}

impl StorageProvider for LocalStorageProvider {
    fn descriptor(&self) -> PluginDescriptor {
        descriptor()
    }

    fn instance_id(&self) -> &str {
        &self.instance_id
    }

    fn root_identity(&self) -> &str {
        &self.root_identity
    }

    fn capabilities(&self) -> DeclaredCapabilities {
        descriptor().declared
    }

    fn probe(&self, scope: &str, allow_write_test: bool) -> PfsResult<CapabilityReport> {
        let now = now_ms();
        let mut warnings = Vec::new();
        let mut test_artifacts = Vec::new();

        if !self.root_dir.exists() {
            return Err(PfsError::new(
                ErrorCode::SourceOffline,
                "local storage root directory does not exist",
                "Reconnect volume or verify root_path.",
            ));
        }

        let mut cond_create = CapabilityStatus::Unverified;
        let mut readback = CapabilityStatus::Unverified;
        let mut range_read = CapabilityStatus::Unverified;
        let mut exact_del = if self.allow_delete && !self.read_only {
            CapabilityStatus::Unverified
        } else {
            CapabilityStatus::Unauthorized
        };

        if allow_write_test && !self.read_only {
            let safe_scope: String = scope
                .chars()
                .map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '_' })
                .collect();
            let probe_loc = format!(".pfs-probe/{}/{}.tmp", safe_scope, new_uuid());
            let probe_path = self.root_dir.join(&probe_loc);
            if let Some(p) = probe_path.parent() {
                fs::create_dir_all(p).map_err(map_io)?;
            }
            let sample = b"pfs-local-probe-payload-0123456789";
            let mut f = OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&probe_path)
                .map_err(map_io)?;
            if let Err(e) = f.write_all(sample).and_then(|_| f.sync_all()) {
                drop(f);
                let _ = fs::remove_file(&probe_path);
                return Err(map_io(e));
            }
            drop(f);

            // Verify CreateNewOnly rejects overwrite
            match OpenOptions::new().write(true).create_new(true).open(&probe_path) {
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                    cond_create = CapabilityStatus::Available;
                }
                _ => {
                    cond_create = CapabilityStatus::Unsupported;
                    warnings.push("create_new did not enforce atomic uniqueness".into());
                }
            }
            // Verify readback & range read
            let read_res = (|| -> std::io::Result<(Vec<u8>, [u8; 5])> {
                let mut rf = File::open(&probe_path)?;
                let mut full = Vec::new();
                rf.read_to_end(&mut full)?;
                rf.seek(SeekFrom::Start(4))?;
                let mut slice = [0u8; 5];
                rf.read_exact(&mut slice)?;
                Ok((full, slice))
            })();
            match read_res {
                Ok((full, slice)) => {
                    readback = if full == sample {
                        CapabilityStatus::Available
                    } else {
                        CapabilityStatus::Unsupported
                    };
                    range_read = if &slice == b"local" {
                        CapabilityStatus::Available
                    } else {
                        CapabilityStatus::Unsupported
                    };
                }
                Err(e) => {
                    let _ = fs::remove_file(&probe_path);
                    return Err(map_io(e));
                }
            }

            if self.allow_delete {
                if fs::remove_file(&probe_path).is_ok() {
                    sync_parent_dir(&probe_path);
                    exact_del = CapabilityStatus::Available;
                } else {
                    test_artifacts.push(probe_loc);
                }
            } else {
                test_artifacts.push(probe_loc);
            }
        } else if self.read_only {
            warnings.push("binding is read-only; write tests skipped".into());
        }

        let safe_for_publish = !self.read_only
            && cond_create == CapabilityStatus::Available
            && readback == CapabilityStatus::Available;
        let safe_for_gc = !self.read_only
            && self.allow_delete
            && exact_del == CapabilityStatus::Available;

        Ok(CapabilityReport {
            device_id: self.device_id.clone(),
            instance_id: self.instance_id.clone(),
            plugin_id: PLUGIN_ID.into(),
            plugin_version: PLUGIN_VERSION.into(),
            config_rev: self.config_rev,
            observed_at_ms: now,
            expires_at_ms: now + 3_600_000,
            range_read,
            conditional_create: cond_create,
            multipart_upload: if self.read_only {
                CapabilityStatus::Unauthorized
            } else {
                CapabilityStatus::Available
            },
            list_parts: CapabilityStatus::Available,
            readback_verify: readback,
            exact_version_delete: exact_del,
            delete_termination_proof: exact_del,
            quota: CapabilityStatus::Unsupported,
            safe_for_publish,
            safe_for_gc,
            warnings,
            test_artifacts,
        })
    }

    fn stat(&self, target: &StorageTarget) -> PfsResult<Option<ObjectInfo>> {
        let path = self.safe_join(&target.locator)?;
        Self::file_info(&target.locator, &path)
    }

    fn list_page(&self, prefix: &str, cursor: Option<&str>, limit: usize) -> PfsResult<ListPage> {
        let mut all = Vec::new();
        Self::collect_paths(&self.root_dir, &self.root_dir, prefix, &mut all)?;
        all.sort_by(|a, b| a.0.cmp(&b.0));

        let start = cursor
            .and_then(|c| c.parse::<usize>().ok())
            .unwrap_or(0)
            .min(all.len());
        let page_lim = limit.max(1);
        let end = (start + page_lim).min(all.len());
        let mut items = Vec::with_capacity(end - start);
        for (rel, path) in &all[start..end] {
            if let Some(info) = Self::file_info(rel, path)? {
                items.push(info);
            }
        }
        let truncated = end < all.len();
        let next_cursor = if truncated { Some(end.to_string()) } else { None };
        Ok(ListPage {
            items,
            next_cursor,
            truncated,
        })
    }

    fn read(&self, target: &StorageTarget) -> PfsResult<Vec<u8>> {
        let path = self.safe_join(&target.locator)?;
        let bytes = fs::read(&path).map_err(map_io)?;
        if let Some(exp) = &target.expected_version {
            let actual = format!("sha256:{}", sha256_hex(&bytes));
            if &actual != exp {
                return Err(PfsError::rev_conflict("object version changed on local backend"));
            }
        }
        Ok(bytes)
    }

    fn read_range(
        &self,
        target: &StorageTarget,
        offset: u64,
        length: u64,
    ) -> PfsResult<RangeReadResult> {
        let path = self.safe_join(&target.locator)?;
        if let Some(exp) = &target.expected_version {
            let (digest, _) = stream_sha256_file(&path)?;
            if format!("sha256:{}", digest) != *exp {
                return Err(PfsError::rev_conflict("object version changed before range read"));
            }
        }
        let mut f = File::open(&path).map_err(map_io)?;
        let total = f.metadata().map_err(map_io)?.len();
        if length == 0 || offset >= total {
            return Ok(RangeReadResult {
                bytes: Vec::new(),
                is_partial_slice: true,
                total_size: Some(total),
            });
        }
        let take = length.min(total - offset);
        f.seek(SeekFrom::Start(offset)).map_err(map_io)?;
        let mut buf = vec![0u8; take as usize];
        f.read_exact(&mut buf).map_err(map_io)?;
        Ok(RangeReadResult {
            bytes: buf,
            is_partial_slice: true,
            total_size: Some(total),
        })
    }

    fn upload(
        &self,
        target: &StorageTarget,
        bytes: &[u8],
        policy: CreatePolicy,
    ) -> PfsResult<WriteEvidence> {
        if self.read_only {
            return Err(PfsError::new(
                ErrorCode::PermissionRequired,
                "binding is read-only",
                "Grant write permission to enable upload.",
            ));
        }
        let dest = self.safe_join(&target.locator)?;
        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent).map_err(map_io)?;
        }

        let tmp = unique_temp_path(&dest);
        let mut f = OpenOptions::new().write(true).create_new(true).open(&tmp).map_err(map_io)?;
        if let Err(e) = f.write_all(bytes).and_then(|_| f.sync_all()) {
            drop(f);
            let _ = fs::remove_file(&tmp);
            return Err(map_io(e));
        }
        drop(f);

        if policy == CreatePolicy::IfMatch {
            let exp = target
                .expected_version
                .as_deref()
                .ok_or_else(|| {
                    let _ = fs::remove_file(&tmp);
                    PfsError::invalid("IfMatch requires expected_version")
                })?;
            let current = match Self::file_info(&target.locator, &dest) {
                Ok(Some(i)) => i,
                Ok(None) => {
                    let _ = fs::remove_file(&tmp);
                    return Err(PfsError::not_found("IfMatch target missing"));
                }
                Err(e) => {
                    let _ = fs::remove_file(&tmp);
                    return Err(e);
                }
            };
            if current.version_id.as_deref() != Some(exp) {
                let _ = fs::remove_file(&tmp);
                return Err(PfsError::rev_conflict("IfMatch precondition failed"));
            }
            if let Err(e) = fs::rename(&tmp, &dest) {
                let _ = fs::remove_file(&tmp);
                return Err(map_io(e));
            }
            sync_parent_dir(&dest);
        } else {
            Self::publish_temp_no_overwrite(&tmp, &dest)?;
        }

        let digest = sha256_hex(bytes);
        Ok(WriteEvidence {
            locator: target.locator.clone(),
            size_bytes: bytes.len() as u64,
            version_id: Some(format!("sha256:{}", digest)),
            etag: Some(format!("\"{}\"", digest)),
            is_weak_etag: false,
            cipher_sha256: Some(digest),
            conditional_enforced: true,
        })
    }

    fn start_upload(&self, target: &StorageTarget) -> PfsResult<UploadSessionRef> {
        if self.read_only {
            return Err(PfsError::new(
                ErrorCode::PermissionRequired,
                "binding is read-only",
                "Grant write permission.",
            ));
        }
        let _ = self.safe_join(&target.locator)?;
        let session_id = new_uuid();
        fs::create_dir_all(self.multipart_dir(&session_id)?).map_err(map_io)?;
        Ok(UploadSessionRef {
            session_id,
            locator: target.locator.clone(),
            instance_id: self.instance_id.clone(),
        })
    }

    fn resume_upload(&self, session: &UploadSessionRef) -> PfsResult<UploadProgress> {
        let dir = self.multipart_dir(&session.session_id)?;
        if !dir.exists() {
            return Err(PfsError::not_found("upload session not found"));
        }
        let mut parts = Vec::new();
        for entry in fs::read_dir(&dir).map_err(map_io)? {
            let entry = entry.map_err(map_io)?;
            let name = entry.file_name().to_string_lossy().to_string();
            if let Some(num_str) = name.strip_prefix("part-").and_then(|s| s.strip_suffix(".bin")) {
                if let Ok(num) = num_str.parse::<u32>() {
                    let (etag, size_bytes) = stream_sha256_file(&entry.path())?;
                    parts.push(ConfirmedPart {
                        part_number: num,
                        size_bytes,
                        etag,
                    });
                }
            }
        }
        parts.sort_by_key(|p| p.part_number);
        let mut contiguous = 0u64;
        let mut expected_num = 1u32;
        for p in &parts {
            if p.part_number == expected_num {
                contiguous += p.size_bytes;
                expected_num += 1;
            } else {
                break;
            }
        }
        Ok(UploadProgress {
            session: session.clone(),
            confirmed_parts: parts,
            contiguous_bytes: contiguous,
        })
    }

    fn write_part(
        &self,
        session: &UploadSessionRef,
        part_number: u32,
        bytes: &[u8],
    ) -> PfsResult<ConfirmedPart> {
        if self.read_only {
            return Err(PfsError::new(
                ErrorCode::PermissionRequired,
                "binding is read-only",
                "Grant write permission.",
            ));
        }
        if part_number == 0 {
            return Err(PfsError::invalid("part_number must be >= 1"));
        }
        let dir = self.multipart_dir(&session.session_id)?;
        if !dir.exists() {
            return Err(PfsError::not_found("upload session not found"));
        }
        let path = dir.join(format!("part-{:06}.bin", part_number));
        let mut f = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .open(&path)
            .map_err(map_io)?;
        f.write_all(bytes).map_err(map_io)?;
        f.sync_all().map_err(map_io)?;
        Ok(ConfirmedPart {
            part_number,
            size_bytes: bytes.len() as u64,
            etag: sha256_hex(bytes),
        })
    }

    fn finish_upload(
        &self,
        session: &UploadSessionRef,
        parts: &[ConfirmedPart],
    ) -> PfsResult<WriteEvidence> {
        if self.read_only {
            return Err(PfsError::new(
                ErrorCode::PermissionRequired,
                "binding is read-only",
                "Grant write permission.",
            ));
        }
        if parts.is_empty() {
            return Err(PfsError::invalid("cannot finish multipart upload with zero parts"));
        }
        let dest = self.safe_join(&session.locator)?;
        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent).map_err(map_io)?;
        }
        let dir = self.multipart_dir(&session.session_id)?;
        let mut sorted = parts.to_vec();
        sorted.sort_by_key(|p| p.part_number);
        for (idx, p) in sorted.iter().enumerate() {
            let expected = (idx as u32) + 1;
            if p.part_number != expected {
                return Err(PfsError::invalid(format!(
                    "multipart parts must be contiguous 1..=N without duplicates (expected {}, got {})",
                    expected, p.part_number
                )));
            }
        }

        // Stream parts directly into a temp file without loading the entire object into RAM.
        let tmp = unique_temp_path(&dest);
        let mut out = OpenOptions::new().write(true).create_new(true).open(&tmp).map_err(map_io)?;
        let mut full_hasher = Sha256::new();
        let mut total_bytes = 0u64;
        let mut buf = [0u8; 65_536];
        for p in &sorted {
            let pp = dir.join(format!("part-{:06}.bin", p.part_number));
            let mut pf = match File::open(&pp) {
                Ok(f) => f,
                Err(e) => {
                    drop(out);
                    let _ = fs::remove_file(&tmp);
                    return Err(map_io(e));
                }
            };
            let mut part_hasher = Sha256::new();
            let mut part_len = 0u64;
            loop {
                let n = match pf.read(&mut buf) {
                    Ok(n) => n,
                    Err(e) => {
                        drop(out);
                        let _ = fs::remove_file(&tmp);
                        return Err(map_io(e));
                    }
                };
                if n == 0 {
                    break;
                }
                part_hasher.update(&buf[..n]);
                full_hasher.update(&buf[..n]);
                if let Err(e) = out.write_all(&buf[..n]) {
                    drop(out);
                    let _ = fs::remove_file(&tmp);
                    return Err(map_io(e));
                }
                part_len += n as u64;
            }
            if part_len != p.size_bytes || hex::encode(part_hasher.finalize()) != p.etag {
                drop(out);
                let _ = fs::remove_file(&tmp);
                return Err(PfsError::integrity("multipart part digest or size mismatch"));
            }
            total_bytes += part_len;
        }
        if let Err(e) = out.sync_all() {
            drop(out);
            let _ = fs::remove_file(&tmp);
            return Err(map_io(e));
        }
        drop(out);

        Self::publish_temp_no_overwrite(&tmp, &dest)?;
        let _ = fs::remove_dir_all(&dir);
        let digest = hex::encode(full_hasher.finalize());
        Ok(WriteEvidence {
            locator: session.locator.clone(),
            size_bytes: total_bytes,
            version_id: Some(format!("sha256:{}", digest)),
            etag: Some(format!("\"{}\"", digest)),
            is_weak_etag: false,
            cipher_sha256: Some(digest),
            conditional_enforced: true,
        })
    }

    fn verify(&self, target: &StorageTarget) -> PfsResult<ProviderEvidence> {
        let info = self
            .stat(target)?
            .ok_or_else(|| PfsError::not_found("object not found during verify"))?;
        Ok(ProviderEvidence {
            info,
            raw_request_id: Some(format!("local-{}", new_uuid())),
        })
    }

    fn delete_exact(
        &self,
        target: &StorageTarget,
        precondition: &DeletePrecondition,
        request_id: &str,
    ) -> PfsResult<DeleteOutcome> {
        if !self.allow_delete || self.read_only {
            let proof = serde_json::json!({
                "reason": "binding forbids delete",
                "instance_id": self.instance_id,
                "request_id": request_id,
                "observed_at_ms": now_ms(),
            })
            .to_string();
            self.record_refused(request_id, proof.clone());
            return Ok(DeleteOutcome::Refused {
                delete_request_id: request_id.to_string(),
                evidence_kind: EvidenceKind::Refused,
                proof_json: proof,
            });
        }
        if is_weak_etag(precondition.expected_etag.as_deref()) && !precondition.allow_weak_etag {
            let proof = serde_json::json!({
                "reason": "weak ETag rejected",
                "request_id": request_id,
                "observed_at_ms": now_ms(),
            })
            .to_string();
            self.record_refused(request_id, proof.clone());
            return Ok(DeleteOutcome::Refused {
                delete_request_id: request_id.to_string(),
                evidence_kind: EvidenceKind::Refused,
                proof_json: proof,
            });
        }
        let path = self.safe_join(&target.locator)?;
        let info = match Self::file_info(&target.locator, &path)? {
            Some(i) => i,
            None => {
                let proof = serde_json::json!({
                    "reason": "exact object already absent",
                    "request_id": request_id,
                    "observed_at_ms": now_ms(),
                })
                .to_string();
                self.record_refused(request_id, proof.clone());
                return Ok(DeleteOutcome::Refused {
                    delete_request_id: request_id.to_string(),
                    evidence_kind: EvidenceKind::Refused,
                    proof_json: proof,
                });
            }
        };
        if info.version_id.as_deref() != Some(precondition.expected_version.as_str()) {
            let proof = serde_json::json!({
                "reason": "version mismatch; delete refused before execution",
                "expected": precondition.expected_version,
                "actual": info.version_id,
                "request_id": request_id,
                "observed_at_ms": now_ms(),
            })
            .to_string();
            self.record_refused(request_id, proof.clone());
            return Ok(DeleteOutcome::Refused {
                delete_request_id: request_id.to_string(),
                evidence_kind: EvidenceKind::Refused,
                proof_json: proof,
            });
        }
        if let Some(exp_etag) = &precondition.expected_etag {
            if info.etag.as_deref() != Some(exp_etag.as_str()) {
                let proof = serde_json::json!({
                    "reason": "etag mismatch; delete refused before execution",
                    "request_id": request_id,
                    "observed_at_ms": now_ms(),
                })
                .to_string();
                self.record_refused(request_id, proof.clone());
                return Ok(DeleteOutcome::Refused {
                    delete_request_id: request_id.to_string(),
                    evidence_kind: EvidenceKind::Refused,
                    proof_json: proof,
                });
            }
        }
        fs::remove_file(&path).map_err(map_io)?;
        sync_parent_dir(&path);
        self.state.lock().unwrap().delete_log.insert(
            request_id.to_string(),
            DeleteStatusEvidence::Completed {
                delete_request_id: request_id.to_string(),
                observed_at_ms: now_ms(),
            },
        );
        Ok(DeleteOutcome::Completed {
            delete_request_id: request_id.to_string(),
            target_version: precondition.expected_version.clone(),
        })
    }

    fn delete_status(&self, request_id: &str) -> PfsResult<DeleteStatusEvidence> {
        Ok(self
            .state
            .lock()
            .unwrap()
            .delete_log
            .get(request_id)
            .cloned()
            .unwrap_or_else(|| DeleteStatusEvidence::StillInFlightOrUnknown {
                delete_request_id: request_id.to_string(),
                reason: "no record for delete_request_id".into(),
            }))
    }

    fn cancel_delete(&self, request_id: &str) -> PfsResult<DeleteStatusEvidence> {
        // Local deletes execute synchronously; if never recorded, cannot prove termination.
        self.delete_status(request_id)
    }

    fn quota(&self) -> PfsResult<QuotaInfo> {
        Ok(QuotaInfo {
            total_bytes: None,
            used_bytes: None,
            available_bytes: None,
        })
    }

    fn close(&self) -> PfsResult<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_root(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("pfs-local-test-{}-{}", tag, new_uuid()));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn local_provider_basic_lifecycle_and_safety() {
        let root = temp_root("basic");
        let p = LocalStorageProvider::new("d1".into(), "i1".into(), root.to_string_lossy().into(), root.clone(), 0, false, true);
        let rep = p.probe("scope/a", true).unwrap();
        assert!(rep.safe_for_publish);
        assert!(rep.safe_for_gc);

        let t = StorageTarget { instance_id: "i1".into(), scope: "s".into(), locator: "objs/a.bin".into(), expected_version: None };
        let ev = p.upload(&t, b"0123456789abcdef", CreatePolicy::CreateNewOnly).unwrap();
        assert!(p.upload(&t, b"overwrite", CreatePolicy::CreateNewOnly).is_err());
        let r = p.read_range(&t, 4, 6).unwrap();
        assert!(r.is_partial_slice);
        assert_eq!(r.bytes, b"456789");

        // Traversal & session_id sanitization
        assert!(p.stat(&StorageTarget { locator: "../escape".into(), ..t.clone() }).is_err());
        assert!(p.resume_upload(&UploadSessionRef { session_id: "../../etc".into(), locator: "x".into(), instance_id: "i1".into() }).is_err());

        // Multipart streaming finish
        let mt = StorageTarget { locator: "objs/mp.bin".into(), ..t.clone() };
        let sess = p.start_upload(&mt).unwrap();
        let p2 = p.write_part(&sess, 2, b"BB").unwrap();
        let p1 = p.write_part(&sess, 1, b"AAA").unwrap();
        assert_eq!(p.resume_upload(&sess).unwrap().contiguous_bytes, 5);
        p.finish_upload(&sess, &[p2, p1]).unwrap();
        assert_eq!(p.read(&mt).unwrap(), b"AAABB");

        // Absent delete recorded in delete_status
        let miss = StorageTarget { locator: "objs/missing.bin".into(), ..t.clone() };
        let dout = p.delete_exact(&miss, &DeletePrecondition { expected_version: "sha256:0".into(), expected_etag: None, allow_weak_etag: false }, "req-miss").unwrap();
        assert!(matches!(dout, DeleteOutcome::Refused { .. }));
        assert!(matches!(p.delete_status("req-miss").unwrap(), DeleteStatusEvidence::ExecutionFailedNoEffect { .. }));

        // Exact delete succeeds
        let ok = p.delete_exact(&t, &DeletePrecondition { expected_version: ev.version_id.unwrap(), expected_etag: ev.etag, allow_weak_etag: false }, "req-ok").unwrap();
        assert!(matches!(ok, DeleteOutcome::Completed { .. }));

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn local_readonly_probe_disables_gc_and_publish() {
        let root = temp_root("ro");
        let p = LocalStorageProvider::new("d1".into(), "i1".into(), root.to_string_lossy().into(), root.clone(), 0, true, true);
        let rep = p.probe("s", true).unwrap();
        assert!(!rep.safe_for_publish);
        assert!(!rep.safe_for_gc);
        let _ = fs::remove_dir_all(&root);
    }
}
